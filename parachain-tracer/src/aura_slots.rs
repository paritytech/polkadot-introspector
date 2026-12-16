// Copyright 2026 Parity Technologies (UK) Ltd.
// This file is part of polkadot-introspector.
//
// polkadot-introspector is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// polkadot-introspector is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU General Public License for more details.
//
// You should have received a copy of the GNU General Public License
// along with polkadot-introspector.  If not, see <http://www.gnu.org/licenses/>.

//! Tracks the Aura slots of a parachain and reports the slots with no blocks or too few blocks,
//! with the owner of each slot. It never names the cause.
//!
//! One task per parachain processes every block in order. It gets the head data of backed and
//! included candidates from the tracer and fetches the blocks between included heads from a node of
//! the parachain, so a candidate with several blocks counts each of them.

use crate::prometheus::PrometheusMetrics;
use crossterm::style::Stylize;
use itertools::Itertools;
use log::{Level, error, log, warn};
use polkadot_introspector_essentials::{
	api::{
		api_client::{ApiClientMode, ClientError, OnlineApiClient, build_online_client},
		decode::{aura_slot, decode_aura_head, has_aura_authorities_change, has_runtime_upgrade},
	},
	chain_events::SubxtCandidateEventType,
	types::{AccountId32, H256, Header, Slot, hash_of},
};
use std::{
	collections::{BTreeMap, BTreeSet},
	fmt,
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
	time::Duration,
};
use thiserror::Error;
use tokio::{
	sync::{mpsc, watch},
	task::JoinHandle,
};

/// Capacity of the queue of heads from the tracer to the task, in relay blocks.
const QUEUE_CAPACITY: usize = 128;
/// First delay before a failed request is retried. It doubles with each failure up to `MAX_RETRY_DELAY`.
const FIRST_RETRY_DELAY: Duration = Duration::from_secs(1);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(60);

/// Failed requests in a row after which a historical run stops tracking.
const HISTORICAL_RETRY_LIMIT: u32 = 5;

/// Retries a request that failed with `NodeError::Other`, with a growing delay, while `Retries`
/// allows it. Any other result is returned.
macro_rules! retry {
	($self:ident, $what:expr, $read:expr) => {{
		let mut delay = FIRST_RETRY_DELAY;
		let mut failures = 0;
		loop {
			match $read.await {
				Err(NodeError::Other(e)) if $self.retries.allowed(failures) => {
					warn!(
						"parachain {}: cannot read {} from the parachain node, retrying in {:?}: {}",
						$self.para_id, $what, delay, e
					);
					failures += 1;
					$self.retries.wait(delay).await;
					delay = (delay * 2).min(MAX_RETRY_DELAY);
				},
				result => break result,
			}
		}
	}};
}

/// Decides whether a failed request is tried again.
pub(crate) struct Retries {
	/// Failures in a row after which a request is given up. `None` for no limit.
	limit: Option<u32>,
	/// Set once the tracer finished. From then on no request is retried, so the task ends soon.
	closing: watch::Receiver<bool>,
}

impl Retries {
	fn allowed(&self, failures: u32) -> bool {
		!self.is_closing() && self.limit.is_none_or(|limit| failures < limit)
	}

	fn is_closing(&self) -> bool {
		// A dropped sender means the tracer is gone
		*self.closing.borrow() || self.closing.has_changed().is_err()
	}

	/// Waits for the delay, or less if the tracer finishes meanwhile.
	async fn wait(&mut self, delay: Duration) {
		tokio::select! {
			_ = tokio::time::sleep(delay) => {},
			_ = self.closing.wait_for(|closing| *closing) => {},
		}
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MissedSlotKind {
	/// No block of the slot was included.
	Missed,
	/// Fewer blocks of the slot were included than expected.
	Short,
	/// A block of the slot was backed and never included.
	Dropped,
}

impl MissedSlotKind {
	pub const ALL: [MissedSlotKind; 3] = [MissedSlotKind::Missed, MissedSlotKind::Short, MissedSlotKind::Dropped];

	/// Value of the `kind` label in Prometheus. Dashboards depend on it, so it does not follow `Display`.
	pub const fn metric_label(self) -> &'static str {
		match self {
			MissedSlotKind::Missed => "missed",
			MissedSlotKind::Short => "short",
			MissedSlotKind::Dropped => "dropped",
		}
	}
}

impl fmt::Display for MissedSlotKind {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		f.write_str(match self {
			MissedSlotKind::Missed => "missed",
			MissedSlotKind::Short => "short",
			MissedSlotKind::Dropped => "dropped",
		})
	}
}

/// An Aura slot that a block of a later slot closed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClosedSlot {
	pub slot: Slot,
	/// The session validator at position `slot % list length`.
	pub owner: AccountId32,
	/// Included blocks of the slot.
	pub built: u32,
	pub expected: u32,
	/// Set when the slot has fewer blocks than expected.
	pub kind: Option<MissedSlotKind>,
}

impl ClosedSlot {
	pub fn missing_blocks(&self) -> u32 {
		self.expected.saturating_sub(self.built)
	}
}

/// Errors of the parachain node, by what the tracking does with them.
#[derive(Debug, Error)]
pub(crate) enum NodeError {
	/// The node has pruned the state of the block.
	#[error("{0}")]
	Pruned(String),
	/// The runtime has no such API.
	#[error("{0}")]
	NoApi(String),
	/// A response that does not decode or lacks data. A retry would give the same.
	#[error("{0}")]
	Invalid(String),
	/// Anything else, e.g. a broken connection. Only this one is retried.
	#[error("{0}")]
	Other(String),
}

impl From<ClientError> for NodeError {
	fn from(value: ClientError) -> Self {
		let message = value.to_string();

		match value {
			ClientError::Other(_) => NodeError::Invalid(message),
			ClientError::Rpc(_) => classify_rpc_message(message),
		}
	}
}

fn classify_rpc_message(message: String) -> NodeError {
	if message.contains("State already discarded") {
		NodeError::Pruned(message)
	} else if message.contains("Exported method") && message.contains("is not found") {
		NodeError::NoApi(message)
	} else {
		NodeError::Other(message)
	}
}

/// Reads of the tracking from a parachain node.
pub(crate) trait ParaNode {
	/// Sets up the connection, to find a wrong endpoint before the first block.
	async fn connect(&mut self) -> Result<(), NodeError>;
	async fn header(&mut self, hash: H256) -> Result<Option<Header>, NodeError>;
	/// `Session::Validators`: the collators, in the order of the Aura authorities.
	async fn validators(&mut self, at: H256) -> Result<Vec<AccountId32>, NodeError>;
	/// Aura slot duration in ms.
	async fn slot_duration(&mut self, at: H256) -> Result<u64, NodeError>;
	/// Target blocks per relay chain slot. A runtime without the API, e.g. of a system parachain, is
	/// expected to build one block per slot, so it gets no short slots.
	async fn target_block_rate(&mut self, at: H256) -> Result<u32, NodeError>;
}

/// A parachain node over its own RPC connection, apart from the relay chain executor. A broken
/// connection is set up again at the next request.
pub(crate) struct RpcNode {
	url: String,
	client: Option<OnlineApiClient>,
}

impl RpcNode {
	pub(crate) fn new(url: String) -> Self {
		Self { url, client: None }
	}

	async fn client(&mut self) -> Result<&OnlineApiClient, NodeError> {
		if self.client.is_none() {
			let client = build_online_client(&self.url, ApiClientMode::RPC)
				.await
				.map_err(NodeError::Other)?;
			self.client = Some(client);
		}
		Ok(self.client.as_ref().expect("set above; qed"))
	}

	fn error(&mut self, e: ClientError) -> NodeError {
		let error = e.into();
		if matches!(error, NodeError::Other(_)) {
			// Set up the connection again in case it broke
			self.client = None;
		}
		error
	}
}

impl ParaNode for RpcNode {
	async fn connect(&mut self) -> Result<(), NodeError> {
		self.client().await.map(|_| ())
	}

	async fn header(&mut self, hash: H256) -> Result<Option<Header>, NodeError> {
		let result = self.client().await?.get_head(Some(hash)).await;
		result.map_err(|e| self.error(e))
	}

	async fn validators(&mut self, at: H256) -> Result<Vec<AccountId32>, NodeError> {
		let result = self.client().await?.get_session_validators(at).await;
		Ok(result.map_err(|e| self.error(e))?.unwrap_or_default())
	}

	async fn slot_duration(&mut self, at: H256) -> Result<u64, NodeError> {
		let result = self.client().await?.get_aura_slot_duration(at).await;
		result.map_err(|e| self.error(e))
	}

	async fn target_block_rate(&mut self, at: H256) -> Result<u32, NodeError> {
		let result = self.client().await?.get_target_block_rate(at).await;
		result.map_err(|e| self.error(e))
	}
}

/// Why the tracking of a parachain stops for the run.
#[derive(Debug, PartialEq, Eq, Error)]
#[error("{0}")]
pub(crate) struct Stop(String);

/// Runtime values of the parachain the expected block count comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Params {
	slot_duration_ms: u64,
	/// `None` for a runtime without the `TargetBlockRate` API.
	target_block_rate: Option<u32>,
}

/// The slot of the last processed block.
#[derive(Debug)]
struct OpenSlot {
	slot: Slot,
	/// Unset for the open slot at start or restart, which gives no finding and no owner count.
	counted: bool,
	owner: Option<AccountId32>,
	/// Hashes of the included blocks of the slot.
	blocks: BTreeSet<H256>,
}

/// Counts the blocks of each Aura slot of a parachain.
pub(crate) struct SlotTracker<N> {
	node: N,
	para_id: u32,
	relay_slot_ms: u64,
	retries: Retries,
	/// Set once tracking started for the first time, which shows that the node is one of this parachain.
	checked: bool,
	/// Failed starts in a row before the first successful one.
	start_failures: u32,
	/// Set once a head that is not a header with an Aura slot was logged.
	warned_custom_head: bool,
	params: Option<Params>,
	/// Session validators in the order of the slots: slot `n` belongs to the one at `n % length`.
	owners: Vec<AccountId32>,
	/// Session validators read after an Aura authorities change, applied from the next block.
	next_owners: Option<Vec<AccountId32>>,
	/// Number and hash of the last processed block. `None` until tracking starts or after a restart.
	last: Option<(u32, H256)>,
	open: Option<OpenSlot>,
	/// Hashes of backed blocks by slot, for the slots not closed yet.
	backed: BTreeMap<Slot, BTreeSet<H256>>,
	/// Slots closed since the last call to `take_closed`.
	closed: Vec<ClosedSlot>,
	/// Session validators read since the last call to `take_new_owners`.
	new_owners: Vec<AccountId32>,
}

impl<N: ParaNode> SlotTracker<N> {
	pub(crate) fn new(node: N, para_id: u32, relay_slot_ms: u64, retries: Retries) -> Self {
		Self {
			node,
			para_id,
			relay_slot_ms,
			retries,
			checked: false,
			start_failures: 0,
			warned_custom_head: false,
			params: None,
			owners: Vec::new(),
			next_owners: None,
			last: None,
			open: None,
			backed: BTreeMap::new(),
			closed: Vec::new(),
			new_owners: Vec::new(),
		}
	}

	/// Collators that own slots from now on, to report before their first closed slot.
	pub(crate) fn take_new_owners(&mut self) -> Vec<AccountId32> {
		std::mem::take(&mut self.new_owners)
	}

	pub(crate) fn take_closed(&mut self) -> Vec<ClosedSlot> {
		std::mem::take(&mut self.closed)
	}

	/// Blocks per slot: `TargetBlockRate × Aura slot duration / relay slot duration`, or one for a
	/// runtime without the API.
	fn expected(&self) -> u32 {
		let Some(params) = self.params else { return 1 };
		params.target_block_rate.map_or(1, |rate| {
			(u64::from(rate) * params.slot_duration_ms / self.relay_slot_ms.max(1))
				.try_into()
				.unwrap_or(u32::MAX)
		})
	}

	fn owner(&self, slot: Slot) -> Option<AccountId32> {
		(!self.owners.is_empty()).then(|| self.owners[(slot % self.owners.len() as u64) as usize])
	}

	/// A count of zero gives no findings at all, which looks like a healthy parachain.
	fn warn_if_nothing_expected(&self) {
		if let Some(params) = self.params &&
			self.expected() == 0
		{
			warn!(
				"parachain {}: no blocks are expected in an Aura slot, so no slot gets a finding: target block rate \
				 {:?}, Aura slot {} ms, relay slot {} ms",
				self.para_id, params.target_block_rate, params.slot_duration_ms, self.relay_slot_ms
			);
		}
	}

	/// Restarts tracking from the next included block. The slots in between get no finding.
	pub(crate) fn restart(&mut self, reason: &str, level: Level) {
		if self.last.is_some() {
			log!(level, "parachain {}: restarting Aura slot tracking: {}", self.para_id, reason);
		}
		self.last = None;
		self.open = None;
		self.backed.clear();
	}

	/// Processes the candidate heads of one relay block.
	pub(crate) async fn process(&mut self, heads: &[(SubxtCandidateEventType, Vec<u8>)]) -> Result<(), Stop> {
		let mut included = Vec::new();
		for (event_type, head) in heads {
			// Paras with custom head data are skipped
			let Some((header, slot)) = decode_aura_head(head) else {
				if !self.warned_custom_head {
					self.warned_custom_head = true;
					warn!(
						"parachain {}: head data is not a header with an Aura slot and is skipped, as is any later one",
						self.para_id
					);
				}
				continue
			};
			match event_type {
				SubxtCandidateEventType::Backed =>
					if self.last.is_none_or(|(number, _)| header.number > number) {
						self.backed.entry(slot).or_default().insert(hash_of(&header));
					},
				SubxtCandidateEventType::Included => included.push(header),
				SubxtCandidateEventType::TimedOut => {},
			}
		}
		included.sort_by_key(|header| header.number);
		for header in included {
			self.on_included(header).await?;
		}
		Ok(())
	}

	async fn on_included(&mut self, head: Header) -> Result<(), Stop> {
		let Some((last_number, last_hash)) = self.last else { return self.start(head).await };
		if head.number <= last_number {
			// Already processed, e.g. re-sent by a relay fork
			return Ok(())
		}

		// A candidate can carry several blocks: fetch them back to the last processed one
		let mut chain = vec![head];
		loop {
			let oldest = chain.last().expect("not empty; qed");
			if oldest.number == last_number + 1 {
				break
			}
			let (parent, number) = (oldest.parent_hash, oldest.number - 1);
			match retry!(self, "header", self.node.header(parent)) {
				Ok(Some(header)) if header.number == number => chain.push(header),
				Ok(_) | Err(NodeError::Pruned(_)) => break,
				Err(e) => return Err(Stop(format!("cannot read header {parent:?}: {e}"))),
			}
		}
		let oldest = chain.last().expect("not empty; qed");
		if oldest.number != last_number + 1 || oldest.parent_hash != last_hash {
			self.restart("the parent hashes do not reach the last processed block", Level::Warn);
			return self.start(chain.swap_remove(0)).await
		}

		let head = chain[0].clone();
		for header in chain.into_iter().rev() {
			if !self.on_block(header).await? {
				// Restart from the included block
				return self.start(head).await
			}
		}
		Ok(())
	}

	/// Starts tracking from an included block. Until the first start succeeds, a failed request is not
	/// retried: the next included block tries again, so a node that is down does not hold up the queue.
	/// Later starts retry, and skip the block if the node pruned its state.
	async fn start(&mut self, head: Header) -> Result<(), Stop> {
		let hash = hash_of(&head);
		let Some(slot) = aura_slot(&head) else { return Ok(()) };
		let read = if self.checked {
			self.read_state(hash).await
		} else {
			match self.node.header(hash).await {
				Ok(Some(_)) => self.read_state_once(hash).await,
				Ok(None) => return Err(Stop(format!("the node has no block {hash:?}: not a node of this parachain?"))),
				Err(e) => Err(e),
			}
		};
		let (params, owners) = match read {
			Ok(read) => read,
			Err(NodeError::Pruned(e)) if self.checked => {
				warn!(
					"parachain {}: cannot start Aura slot tracking at {hash:?}, trying the next block: {e}",
					self.para_id
				);
				return Ok(())
			},
			Err(NodeError::Other(e)) if !self.checked && self.retries.allowed(self.start_failures) => {
				self.start_failures += 1;
				warn!(
					"parachain {}: cannot start Aura slot tracking at {hash:?}, trying the next block: {e}",
					self.para_id
				);
				return Ok(())
			},
			Err(e) => return Err(Stop(format!("cannot start at {hash:?}: {e}"))),
		};
		if owners.is_empty() {
			return Err(Stop(format!("no session validators at {hash:?}")))
		}
		self.checked = true;
		self.start_failures = 0;
		if self.params.replace(params) != Some(params) {
			self.warn_if_nothing_expected();
		}
		self.new_owners.extend(&owners);
		self.owners = owners;
		self.next_owners = None;
		self.last = Some((head.number, hash));
		self.open = Some(OpenSlot { slot, counted: false, owner: None, blocks: BTreeSet::from([hash]) });
		self.backed = self.backed.split_off(&slot);
		Ok(())
	}

	/// Counts a block that follows the last processed one. Returns `false` if tracking restarted.
	async fn on_block(&mut self, header: Header) -> Result<bool, Stop> {
		let hash = hash_of(&header);
		let Some(slot) = aura_slot(&header) else {
			self.restart("a block without an Aura slot", Level::Warn);
			return Ok(false)
		};
		// The old set built the block with the change, the new one builds the blocks after it
		if let Some(owners) = self.next_owners.take() {
			self.owners = owners;
		}
		match self.open.take() {
			Some(mut open) if slot == open.slot => {
				open.blocks.insert(hash);
				self.open = Some(open);
			},
			Some(open) if slot > open.slot => {
				let from = open.slot + 1;
				self.close(open);
				for empty in from..slot {
					self.close_empty(empty);
				}
				self.backed = self.backed.split_off(&slot);
				let owner = self.owner(slot);
				self.open = Some(OpenSlot { slot, counted: true, owner, blocks: BTreeSet::from([hash]) });
			},
			_ => {
				self.restart("the Aura slot went back", Level::Warn);
				return Ok(false)
			},
		}
		self.last = Some((header.number, hash));

		if has_runtime_upgrade(&header) {
			let params = match self.read_params(hash).await {
				Ok(params) => params,
				Err(NodeError::Pruned(_)) => {
					self.restart("the node has pruned the state after a runtime upgrade", Level::Warn);
					return Ok(false)
				},
				Err(e) => return Err(Stop(format!("cannot read the runtime values at {hash:?}: {e}"))),
			};
			let old = self.params.replace(params);
			if old != Some(params) {
				self.warn_if_nothing_expected();
			}
			if old.is_some_and(|old| old.slot_duration_ms != params.slot_duration_ms) {
				self.restart("the Aura slot duration changed", Level::Warn);
				return Ok(false)
			}
		}
		if has_aura_authorities_change(&header) {
			match retry!(self, "session validators", self.node.validators(hash)) {
				Ok(owners) if !owners.is_empty() => {
					self.new_owners.extend(&owners);
					self.next_owners = Some(owners);
				},
				Ok(_) => return Err(Stop(format!("no session validators at {hash:?}"))),
				Err(NodeError::Pruned(_)) => {
					self.restart("the node has pruned the state with the collator list", Level::Warn);
					return Ok(false)
				},
				Err(e) => return Err(Stop(format!("cannot read the session validators at {hash:?}: {e}"))),
			}
		}
		Ok(true)
	}

	fn close(&mut self, open: OpenSlot) {
		let (true, Some(owner)) = (open.counted, open.owner) else { return };
		let built = open.blocks.len() as u32;
		let expected = self.expected();
		let kind = if built >= expected {
			None
		} else if self
			.backed
			.get(&open.slot)
			.is_some_and(|backed| backed.iter().any(|hash| !open.blocks.contains(hash)))
		{
			Some(MissedSlotKind::Dropped)
		} else if built == 0 {
			Some(MissedSlotKind::Missed)
		} else {
			Some(MissedSlotKind::Short)
		};
		self.closed.push(ClosedSlot { slot: open.slot, owner, built, expected, kind });
	}

	fn close_empty(&mut self, slot: Slot) {
		let Some(owner) = self.owner(slot) else { return };
		let expected = self.expected();
		let kind = if expected == 0 {
			None
		} else if self.backed.contains_key(&slot) {
			Some(MissedSlotKind::Dropped)
		} else {
			Some(MissedSlotKind::Missed)
		};
		self.closed.push(ClosedSlot { slot, owner, built: 0, expected, kind });
	}

	async fn read_params(&mut self, at: H256) -> Result<Params, NodeError> {
		let slot_duration_ms = retry!(self, "Aura slot duration", self.node.slot_duration(at))?;
		let target_block_rate = match retry!(self, "target block rate", self.node.target_block_rate(at)) {
			Ok(rate) => Some(rate),
			Err(NodeError::NoApi(_)) => None,
			Err(e) => return Err(e),
		};
		Ok(Params { slot_duration_ms, target_block_rate })
	}

	async fn read_state(&mut self, at: H256) -> Result<(Params, Vec<AccountId32>), NodeError> {
		let params = self.read_params(at).await?;
		let owners = retry!(self, "session validators", self.node.validators(at))?;
		Ok((params, owners))
	}

	/// Reads the state at start without retries.
	async fn read_state_once(&mut self, at: H256) -> Result<(Params, Vec<AccountId32>), NodeError> {
		let slot_duration_ms = self.node.slot_duration(at).await?;
		let target_block_rate = match self.node.target_block_rate(at).await {
			Ok(rate) => Some(rate),
			Err(NodeError::NoApi(_)) => None,
			Err(e) => return Err(e),
		};
		let owners = self.node.validators(at).await?;
		Ok((Params { slot_duration_ms, target_block_rate }, owners))
	}
}

/// What reaches the task through the queue.
pub(crate) enum SlotMessage {
	/// Head data of the candidate events of the parachain in one relay block.
	Heads(Vec<(SubxtCandidateEventType, Vec<u8>)>),
	/// A relay session changed.
	SessionChange,
}

/// How the tracer runs, which sets what the task does with a full queue and a failing node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RunMode {
	/// A full queue drops the queued heads and restarts tracking. Failed requests are retried without a limit.
	Live,
	/// The tracer waits for room in the queue. Failed requests are retried `HISTORICAL_RETRY_LIMIT` times.
	Historical,
}

/// Where the findings go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FindingsOutput {
	/// Printed to the terminal.
	Cli,
	/// Logged as warnings.
	Log,
}

/// The tracer side of the task of one parachain.
pub(crate) struct CollatorSlots {
	para_id: u32,
	tx: mpsc::Sender<SlotMessage>,
	/// Set when the live tracer found the queue full.
	overflow: Arc<AtomicBool>,
	mode: RunMode,
	/// Tells the task that the tracer finished.
	closing: watch::Sender<bool>,
	task: JoinHandle<CollatorSummary>,
}

impl CollatorSlots {
	pub(crate) fn spawn(
		para_id: u32,
		url: String,
		relay_slot_ms: u64,
		mode: RunMode,
		output: FindingsOutput,
		metrics: impl PrometheusMetrics + Send + 'static,
	) -> Self {
		let (tx, rx) = mpsc::channel(QUEUE_CAPACITY);
		let (closing, closing_rx) = watch::channel(false);
		let overflow = Arc::new(AtomicBool::new(false));
		let limit = match mode {
			RunMode::Live => None,
			RunMode::Historical => Some(HISTORICAL_RETRY_LIMIT),
		};
		let retries = Retries { limit, closing: closing_rx };
		let tracker = SlotTracker::new(RpcNode::new(url), para_id, relay_slot_ms, retries);
		let task = tokio::spawn(run(tracker, rx, overflow.clone(), para_id, output, metrics));
		Self { para_id, tx, overflow, mode, closing, task }
	}

	pub(crate) async fn send(&self, message: SlotMessage) {
		// Nothing to do if the task stopped
		match self.mode {
			RunMode::Historical => {
				let _ = self.tx.send(message).await;
			},
			RunMode::Live =>
				if let Err(mpsc::error::TrySendError::Full(_)) = self.tx.try_send(message) {
					self.overflow.store(true, Ordering::Relaxed);
				},
		}
	}

	/// Lets the task process the queued heads and returns its summary. From now on the task does not
	/// retry a failed request, so a node that is down cannot hold up the exit.
	pub(crate) async fn finish(self) -> Option<CollatorSummary> {
		let Self { para_id, tx, closing, task, .. } = self;
		let _ = closing.send(true);
		drop(tx);
		match task.await {
			Ok(summary) => Some(summary),
			Err(e) => {
				error!("parachain {}: the Aura slot task failed, its summary is lost: {}", para_id, e);
				None
			},
		}
	}
}

/// The task of one parachain. It runs until the tracer drops its side of the queue and the queue is empty.
async fn run<N: ParaNode>(
	mut tracker: SlotTracker<N>,
	mut rx: mpsc::Receiver<SlotMessage>,
	overflow: Arc<AtomicBool>,
	para_id: u32,
	output: FindingsOutput,
	metrics: impl PrometheusMetrics,
) -> CollatorSummary {
	if let Err(e) = tracker.node.connect().await {
		error!(
			"parachain {}: cannot connect to the parachain node, Aura slot tracking starts once it answers: {}",
			para_id, e
		);
	}
	let mut summary = CollatorSummary::default();
	while let Some(message) = rx.recv().await {
		if overflow.swap(false, Ordering::Relaxed) {
			while rx.try_recv().is_ok() {}
			tracker.restart("the queue of heads overflowed", Level::Warn);
			continue
		}
		let result = match message {
			SlotMessage::Heads(heads) => tracker.process(&heads).await,
			SlotMessage::SessionChange => {
				// Every session has one, so it is not worth a warning
				tracker.restart("a relay session change", Level::Info);
				Ok(())
			},
		};
		// A collator that builds nothing has to be on the charts too
		let new_owners = tracker.take_new_owners();
		if !new_owners.is_empty() {
			metrics.init_collator_counters(&new_owners, para_id);
		}
		let closed = tracker.take_closed();
		for slot in &closed {
			metrics.on_collator_slot(slot, para_id);
			summary.add(slot);
		}
		for line in finding_lines(para_id, &closed, output == FindingsOutput::Cli) {
			match output {
				FindingsOutput::Cli => println!("{}", line),
				FindingsOutput::Log => warn!("{}", line),
			}
		}
		if let Err(stop) = result {
			error!("Aura slot tracking of parachain {} stops for this run: {}", para_id, stop);
			break
		}
	}
	summary
}

/// One line per finding. A run of empty slots of one kind makes one line.
fn finding_lines(para_id: u32, closed: &[ClosedSlot], styled: bool) -> Vec<String> {
	let findings: Vec<_> = closed.iter().filter(|slot| slot.kind.is_some()).collect();
	findings
		.chunk_by(|a, b| a.built == 0 && b.built == 0 && a.kind == b.kind && a.slot + 1 == b.slot)
		.map(|run| {
			let (first, last) = (run[0], run[run.len() - 1]);
			let kind = format!("{} AURA", first.kind.expect("filtered above; qed").to_string().to_uppercase());
			let kind = if styled { kind.bold().red().to_string() } else { kind };
			if run.len() == 1 {
				format!(
					"Parachain {}: {} slot {}, {}/{} blocks, collator {}",
					para_id, kind, first.slot, first.built, first.expected, first.owner
				)
			} else {
				format!(
					"Parachain {}: {} slots {}-{} ({} slots), 0/{} blocks each, collators {}",
					para_id,
					kind,
					first.slot,
					last.slot,
					run.len(),
					first.expected,
					run.iter().map(|slot| slot.owner).unique().join(", ")
				)
			}
		})
		.collect()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct CollatorCounts {
	owned: u32,
	missed: u32,
	short: u32,
	dropped: u32,
	missing_blocks: u64,
}

impl CollatorCounts {
	fn missing(&self) -> u32 {
		self.missed + self.short + self.dropped
	}
}

/// Slot counts per collator over the run.
#[derive(Debug, Default)]
pub(crate) struct CollatorSummary {
	collators: BTreeMap<AccountId32, CollatorCounts>,
}

impl CollatorSummary {
	fn add(&mut self, slot: &ClosedSlot) {
		let counts = self.collators.entry(slot.owner).or_default();
		counts.owned += 1;
		match slot.kind {
			Some(MissedSlotKind::Missed) => counts.missed += 1,
			Some(MissedSlotKind::Short) => counts.short += 1,
			Some(MissedSlotKind::Dropped) => counts.dropped += 1,
			None => return,
		}
		counts.missing_blocks += u64::from(slot.missing_blocks());
	}
}

impl fmt::Display for CollatorSummary {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		if self.collators.is_empty() {
			return Ok(())
		}
		let mut collators: Vec<_> = self.collators.iter().collect();
		collators.sort_by_key(|(_, counts)| std::cmp::Reverse((counts.missing(), counts.missing_blocks)));
		writeln!(f, "Collator Aura slots (owned, missed, short, dropped, missing blocks):")?;
		for (collator, counts) in collators {
			writeln!(
				f,
				"    {} {} {} {} {} {}",
				collator, counts.owned, counts.missed, counts.short, counts.dropped, counts.missing_blocks
			)?;
		}
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::prometheus::MockPrometheusMetrics;
	use SubxtCandidateEventType::*;
	use parity_scale_codec::Encode;
	use polkadot_introspector_essentials::types::{Digest, DigestItem};
	use std::collections::{HashMap, HashSet};

	const RELAY_SLOT_MS: u64 = 6000;
	const SLOT: Slot = 100;
	const PARA_ID: u32 = 1000;

	fn account(i: u8) -> AccountId32 {
		AccountId32([i; 32])
	}

	struct MockNode {
		headers: HashMap<H256, Header>,
		/// Session validators by block. Blocks not listed have `validators`
		validators_at: HashMap<H256, Vec<AccountId32>>,
		validators: Vec<AccountId32>,
		slot_duration_at: HashMap<H256, u64>,
		slot_duration: u64,
		target_block_rate: Option<u32>,
		pruned: HashSet<H256>,
		/// Every request fails
		down: bool,
	}

	impl Default for MockNode {
		fn default() -> Self {
			Self {
				headers: HashMap::new(),
				validators_at: HashMap::new(),
				validators: vec![account(0), account(1), account(2)],
				slot_duration_at: HashMap::new(),
				slot_duration: 6000,
				target_block_rate: Some(2),
				pruned: HashSet::new(),
				down: false,
			}
		}
	}

	impl MockNode {
		fn check(&self, at: H256) -> Result<(), NodeError> {
			if self.down {
				return Err(NodeError::Other("connection refused".into()))
			}
			if self.pruned.contains(&at) {
				return Err(NodeError::Pruned("State already discarded".into()))
			}
			Ok(())
		}
	}

	impl ParaNode for MockNode {
		async fn connect(&mut self) -> Result<(), NodeError> {
			if self.down {
				return Err(NodeError::Other("connection refused".into()))
			}
			Ok(())
		}

		async fn header(&mut self, hash: H256) -> Result<Option<Header>, NodeError> {
			if self.down {
				return Err(NodeError::Other("connection refused".into()))
			}
			Ok(self.headers.get(&hash).cloned())
		}

		async fn validators(&mut self, at: H256) -> Result<Vec<AccountId32>, NodeError> {
			self.check(at)?;
			Ok(self.validators_at.get(&at).unwrap_or(&self.validators).clone())
		}

		async fn slot_duration(&mut self, at: H256) -> Result<u64, NodeError> {
			self.check(at)?;
			Ok(*self.slot_duration_at.get(&at).unwrap_or(&self.slot_duration))
		}

		async fn target_block_rate(&mut self, at: H256) -> Result<u32, NodeError> {
			self.check(at)?;
			self.target_block_rate
				.ok_or_else(|| NodeError::NoApi("Exported method is not found".into()))
		}
	}

	/// A chain of parachain blocks known to the mock node.
	struct Chain {
		tracker: SlotTracker<MockNode>,
		blocks: Vec<Header>,
		/// The tracer side of `Retries`
		closing: watch::Sender<bool>,
	}

	impl Chain {
		/// A live run: no retry limit.
		fn new(node: MockNode) -> Self {
			Self::with_retry_limit(node, None)
		}

		fn with_retry_limit(node: MockNode, limit: Option<u32>) -> Self {
			let (closing, closing_rx) = watch::channel(false);
			let retries = Retries { limit, closing: closing_rx };
			Self { tracker: SlotTracker::new(node, PARA_ID, RELAY_SLOT_MS, retries), blocks: Vec::new(), closing }
		}

		/// Builds `blocks` blocks of each slot in `slots` and returns the message with the last one included.
		fn message(&mut self, slots: &[(Slot, u32)]) -> SlotMessage {
			for (slot, blocks) in slots {
				for _ in 0..*blocks {
					self.build(*slot, vec![]);
				}
			}
			SlotMessage::Heads(vec![(Included, self.blocks.last().unwrap().encode())])
		}

		/// Runs the task over the queued messages, as after `CollatorSlots::finish`.
		async fn run(
			self,
			messages: Vec<SlotMessage>,
			overflow: bool,
			metrics: MockPrometheusMetrics,
		) -> CollatorSummary {
			let (tx, rx) = mpsc::channel(QUEUE_CAPACITY);
			for message in messages {
				tx.try_send(message).ok().unwrap();
			}
			drop(tx);
			let overflow = Arc::new(AtomicBool::new(overflow));
			run(self.tracker, rx, overflow, PARA_ID, FindingsOutput::Log, metrics).await
		}

		/// Builds a block of `slot` on top of the last one and returns it.
		fn build(&mut self, slot: Slot, extra: Vec<DigestItem>) -> Header {
			let (parent_hash, number) = self.blocks.last().map_or((H256::zero(), 1), |b| (hash_of(b), b.number + 1));
			let mut logs = vec![DigestItem::PreRuntime(*b"aura", slot.encode())];
			logs.extend(extra);
			logs.push(DigestItem::Seal(*b"aura", vec![0; 64]));
			let header = Header {
				parent_hash,
				number,
				state_root: H256::zero(),
				extrinsics_root: H256::zero(),
				digest: Digest { logs },
			};
			self.tracker.node.headers.insert(hash_of(&header), header.clone());
			self.blocks.push(header.clone());
			header
		}

		/// Builds `blocks` blocks of each slot in `slots` and includes the last one.
		async fn include(&mut self, slots: &[(Slot, u32)]) -> Vec<ClosedSlot> {
			for (slot, blocks) in slots {
				for _ in 0..*blocks {
					self.build(*slot, vec![]);
				}
			}
			let head = self.blocks.last().unwrap().encode();
			self.process(&[(Included, head)]).await
		}

		async fn process(&mut self, heads: &[(SubxtCandidateEventType, Vec<u8>)]) -> Vec<ClosedSlot> {
			self.tracker.process(heads).await.unwrap();
			self.tracker.take_closed()
		}
	}

	fn closed_slot(slot: Slot, owner: u8, built: u32, expected: u32, kind: Option<MissedSlotKind>) -> ClosedSlot {
		ClosedSlot { slot, owner: account(owner), built, expected, kind }
	}

	#[tokio::test]
	async fn test_counts_every_block_between_included_heads() {
		let mut chain = Chain::new(MockNode::default());
		// The open slot at start gives nothing, even with too few blocks
		assert!(chain.include(&[(SLOT, 1)]).await.is_empty());
		// The collators are known from the start, before any of their slots closes
		assert_eq!(chain.tracker.take_new_owners(), vec![account(0), account(1), account(2)]);
		assert!(chain.tracker.take_new_owners().is_empty());
		// One candidate carries the blocks of three slots. The first is full, the second is short, and
		// the slot before the third has no block
		let closed = chain.include(&[(SLOT + 1, 2), (SLOT + 2, 1), (SLOT + 4, 1)]).await;
		assert_eq!(
			closed,
			vec![
				closed_slot(SLOT + 1, 2, 2, 2, None),
				closed_slot(SLOT + 2, 0, 1, 2, Some(MissedSlotKind::Short)),
				closed_slot(SLOT + 3, 1, 0, 2, Some(MissedSlotKind::Missed)),
			]
		);
		// The open slot is reported once a block of a later slot is included
		assert!(chain.include(&[(SLOT + 4, 1)]).await.is_empty());
		assert_eq!(chain.include(&[(SLOT + 5, 1)]).await, vec![closed_slot(SLOT + 4, 2, 2, 2, None)]);
		// Heads already processed, e.g. re-sent by a relay fork, are skipped
		let head = chain.blocks[2].encode();
		assert!(chain.process(&[(Included, head)]).await.is_empty());
	}

	#[tokio::test]
	async fn test_dropped_slots() {
		let mut chain = Chain::new(MockNode::default());
		chain.include(&[(SLOT, 1)]).await;
		// A block of slot `SLOT + 1` is backed and never included: its replacement is built later
		let dropped = Header { number: 99, ..chain.build(SLOT + 1, vec![]) };
		chain.blocks.pop();
		assert!(chain.process(&[(Backed, dropped.encode())]).await.is_empty());
		let closed = chain.include(&[(SLOT + 2, 1), (SLOT + 3, 1)]).await;
		assert_eq!(
			closed,
			vec![
				// The start slot is not counted
				closed_slot(SLOT + 1, 2, 0, 2, Some(MissedSlotKind::Dropped)),
				closed_slot(SLOT + 2, 0, 1, 2, Some(MissedSlotKind::Short)),
			]
		);

		// A backed block that is included later is no dropped one: its slot is short
		let block = chain.build(SLOT + 4, vec![]);
		assert!(chain.process(&[(Backed, block.encode())]).await.is_empty());
		let closed = chain.include(&[(SLOT + 5, 1)]).await;
		assert_eq!(
			closed,
			vec![
				closed_slot(SLOT + 3, 1, 1, 2, Some(MissedSlotKind::Short)),
				closed_slot(SLOT + 4, 2, 1, 2, Some(MissedSlotKind::Short)),
			]
		);

		// A slot with an included block and a backed one that is never included is dropped
		let dropped = Header { number: 99, ..chain.build(SLOT + 5, vec![]) };
		chain.blocks.pop();
		assert!(chain.process(&[(Backed, dropped.encode())]).await.is_empty());
		let closed = chain.include(&[(SLOT + 6, 1)]).await;
		assert_eq!(closed, vec![closed_slot(SLOT + 5, 0, 1, 2, Some(MissedSlotKind::Dropped))]);
	}

	#[tokio::test]
	async fn test_restarts() {
		let mut chain = Chain::new(MockNode::default());
		chain.include(&[(SLOT, 1)]).await;
		chain.include(&[(SLOT + 1, 2)]).await;

		// A restart: the open slot and the empty slots before the next head give nothing
		chain.tracker.restart("test", Level::Warn);
		assert!(chain.include(&[(SLOT + 2, 1), (SLOT + 4, 1)]).await.is_empty());
		assert_eq!(chain.tracker.open.as_ref().map(|open| (open.slot, open.counted)), Some((SLOT + 4, false)));
		assert_eq!(
			chain.include(&[(SLOT + 6, 2)]).await,
			vec![closed_slot(SLOT + 5, 0, 0, 2, Some(MissedSlotKind::Missed))]
		);

		// Parent hashes that do not reach the last processed block: a block the node does not have
		let unknown = chain.build(SLOT + 7, vec![]);
		chain.tracker.node.headers.remove(&hash_of(&unknown));
		assert!(chain.include(&[(SLOT + 8, 1)]).await.is_empty());
		assert_eq!(chain.tracker.open.as_ref().map(|open| (open.slot, open.counted)), Some((SLOT + 8, false)));
		assert_eq!(chain.tracker.last.map(|(number, _)| number), Some(chain.blocks.last().unwrap().number));
		assert_eq!(chain.include(&[(SLOT + 9, 2)]).await, vec![]);
		assert_eq!(chain.include(&[(SLOT + 10, 2)]).await, vec![closed_slot(SLOT + 9, 1, 2, 2, None)]);

		// A slot duration change at a runtime upgrade
		let upgrade = chain.build(SLOT + 11, vec![DigestItem::RuntimeEnvironmentUpdated]);
		chain.tracker.node.slot_duration_at.insert(hash_of(&upgrade), 12000);
		chain.tracker.node.slot_duration = 12000;
		assert_eq!(chain.include(&[(SLOT + 12, 1)]).await, vec![closed_slot(SLOT + 10, 2, 2, 2, None)]);
		assert_eq!(chain.tracker.open.as_ref().map(|open| (open.slot, open.counted)), Some((SLOT + 12, false)));
		// The expected count follows the new duration: 2 blocks per relay slot × 2 relay slots
		assert_eq!(chain.tracker.expected(), 4);
		assert!(chain.include(&[(SLOT + 13, 4)]).await.is_empty());
		assert_eq!(chain.include(&[(SLOT + 14, 1)]).await, vec![closed_slot(SLOT + 13, 2, 4, 4, None)]);
	}

	#[tokio::test]
	async fn test_owners_follow_aura_authorities_change() {
		let mut chain = Chain::new(MockNode::default());
		chain.include(&[(SLOT, 1)]).await;
		// The block with the change is still built by the old set, the empty slot after it is the new one's
		let change = chain.build(SLOT + 1, vec![DigestItem::Consensus(*b"aura", (1u8, vec![[9u8; 32]]).encode())]);
		chain
			.tracker
			.node
			.validators_at
			.insert(hash_of(&change), vec![account(7), account(8)]);
		let closed = chain.include(&[(SLOT + 3, 2)]).await;
		assert_eq!(
			closed,
			vec![
				closed_slot(SLOT + 1, 2, 1, 2, Some(MissedSlotKind::Short)),
				closed_slot(SLOT + 2, 7, 0, 2, Some(MissedSlotKind::Missed))
			]
		);
		assert_eq!(chain.include(&[(SLOT + 4, 2)]).await, vec![closed_slot(SLOT + 3, 8, 2, 2, None)]);

		// The node has pruned the state with the collator list: tracking restarts
		let change = chain.build(SLOT + 5, vec![DigestItem::Consensus(*b"aura", (1u8, vec![[9u8; 32]]).encode())]);
		chain.tracker.node.pruned.insert(hash_of(&change));
		chain.include(&[(SLOT + 6, 2)]).await;
		assert_eq!(chain.tracker.open.as_ref().map(|open| (open.slot, open.counted)), Some((SLOT + 6, false)));
	}

	#[tokio::test]
	async fn test_runtime_without_target_block_rate() {
		let mut chain = Chain::new(MockNode { target_block_rate: None, ..Default::default() });
		chain.include(&[(SLOT, 1)]).await;
		let closed = chain.include(&[(SLOT + 1, 1), (SLOT + 3, 1)]).await;
		assert_eq!(
			closed,
			vec![closed_slot(SLOT + 1, 2, 1, 1, None), closed_slot(SLOT + 2, 0, 0, 1, Some(MissedSlotKind::Missed))]
		);
	}

	#[tokio::test]
	async fn test_failed_start() {
		// A live run tries again at the next included block
		let mut chain = Chain::new(MockNode { down: true, ..Default::default() });
		assert!(chain.include(&[(SLOT, 1)]).await.is_empty());
		assert!(chain.include(&[(SLOT + 1, 2)]).await.is_empty());
		assert_eq!(chain.tracker.last, None);
		chain.tracker.node.down = false;
		assert!(chain.include(&[(SLOT + 2, 2)]).await.is_empty());
		assert_eq!(chain.tracker.open.as_ref().map(|open| (open.slot, open.counted)), Some((SLOT + 2, false)));
		assert_eq!(chain.include(&[(SLOT + 3, 1)]).await, vec![]);
		assert_eq!(
			chain.include(&[(SLOT + 4, 1)]).await,
			vec![closed_slot(SLOT + 3, 1, 1, 2, Some(MissedSlotKind::Short))]
		);

		// A historical run gives up after the limit
		let mut chain = Chain::with_retry_limit(MockNode { down: true, ..Default::default() }, Some(2));
		for _ in 0..2 {
			let head = chain.build(SLOT, vec![]).encode();
			assert!(chain.tracker.process(&[(Included, head)]).await.is_ok());
		}
		let head = chain.build(SLOT, vec![]).encode();
		assert!(chain.tracker.process(&[(Included, head)]).await.is_err());

		// A node of another chain does not have the block
		let mut chain = Chain::new(MockNode::default());
		let head = chain.build(SLOT, vec![]);
		chain.tracker.node.headers.clear();
		assert!(chain.tracker.process(&[(Included, head.encode())]).await.is_err());

		// Custom head data is skipped
		let mut chain = Chain::new(MockNode::default());
		assert!(chain.tracker.process(&[(Included, vec![1, 2, 3])]).await.is_ok());
		assert_eq!(chain.tracker.last, None);
		assert!(chain.tracker.warned_custom_head);
	}

	#[tokio::test(start_paused = true)]
	async fn test_retries_of_a_failing_node() {
		// A historical run retries up to the limit and stops
		let mut chain = Chain::with_retry_limit(MockNode::default(), Some(2));
		chain.include(&[(SLOT, 1)]).await;
		chain.tracker.node.down = true;
		chain.build(SLOT + 1, vec![]);
		let head = chain.build(SLOT + 1, vec![]).encode();
		let started = tokio::time::Instant::now();
		assert!(chain.tracker.process(&[(Included, head)]).await.is_err());
		assert_eq!(started.elapsed(), FIRST_RETRY_DELAY * 3);

		// A live run retries until the tracer finishes
		let mut chain = Chain::new(MockNode::default());
		chain.include(&[(SLOT, 1)]).await;
		chain.tracker.node.down = true;
		chain.build(SLOT + 1, vec![]);
		let head = [(Included, chain.build(SLOT + 1, vec![]).encode())];
		let closing = chain.closing.clone();
		let (result, _) = tokio::join!(chain.tracker.process(&head), async {
			tokio::time::sleep(Duration::from_secs(3600)).await;
			closing.send(true).unwrap();
		});
		assert!(result.is_err());
	}

	#[tokio::test]
	async fn test_task_processes_all_queued_heads() {
		let mut chain = Chain::new(MockNode::default());
		let messages = vec![
			chain.message(&[(SLOT, 1)]),
			chain.message(&[(SLOT + 1, 2)]),
			chain.message(&[(SLOT + 3, 2)]),
			chain.message(&[(SLOT + 4, 1)]),
		];
		let mut metrics = MockPrometheusMetrics::default();
		metrics
			.expect_init_collator_counters()
			.withf(|collators, para_id| collators.len() == 3 && *para_id == PARA_ID)
			.times(1)
			.return_const(());
		metrics.expect_on_collator_slot().times(3).return_const(());

		let summary = chain.run(messages, false, metrics).await;
		let owned = CollatorCounts { owned: 1, ..Default::default() };
		assert_eq!(summary.collators[&account(2)], owned);
		assert_eq!(summary.collators[&account(0)], CollatorCounts { missed: 1, missing_blocks: 2, ..owned });
		assert_eq!(summary.collators[&account(1)], owned);
	}

	#[tokio::test]
	async fn test_task_restarts_on_session_change_and_overflow() {
		// A relay session change: the open slot and the first slot after it give nothing
		let mut chain = Chain::new(MockNode::default());
		chain.include(&[(SLOT, 1)]).await;
		chain.include(&[(SLOT + 1, 2)]).await;
		let messages = vec![
			SlotMessage::SessionChange,
			chain.message(&[(SLOT + 2, 2)]),
			chain.message(&[(SLOT + 3, 2)]),
			chain.message(&[(SLOT + 4, 1)]),
		];
		let mut metrics = MockPrometheusMetrics::default();
		metrics.expect_init_collator_counters().return_const(());
		metrics
			.expect_on_collator_slot()
			.withf(|slot, _| slot.slot == SLOT + 3)
			.times(1)
			.return_const(());
		chain.run(messages, false, metrics).await;

		// A full queue: the queued heads are dropped
		let mut chain = Chain::new(MockNode::default());
		chain.include(&[(SLOT, 1)]).await;
		chain.include(&[(SLOT + 1, 2)]).await;
		let messages = vec![chain.message(&[(SLOT + 2, 2)]), chain.message(&[(SLOT + 3, 2)])];
		let mut metrics = MockPrometheusMetrics::default();
		metrics.expect_init_collator_counters().never();
		metrics.expect_on_collator_slot().never();
		assert!(chain.run(messages, true, metrics).await.collators.is_empty());
	}

	#[test]
	fn test_finding_lines_and_summary() {
		let slots = [
			closed_slot(SLOT, 0, 2, 2, None),
			closed_slot(SLOT + 1, 1, 1, 2, Some(MissedSlotKind::Short)),
			closed_slot(SLOT + 2, 2, 0, 2, Some(MissedSlotKind::Missed)),
			closed_slot(SLOT + 3, 0, 0, 2, Some(MissedSlotKind::Missed)),
			closed_slot(SLOT + 4, 1, 0, 2, Some(MissedSlotKind::Missed)),
			closed_slot(SLOT + 5, 2, 0, 2, Some(MissedSlotKind::Dropped)),
		];
		let lines = finding_lines(1000, &slots, false);
		assert_eq!(lines.len(), 3);
		assert!(lines[0].starts_with("Parachain 1000: SHORT AURA slot 101, 1/2 blocks"));
		assert!(lines[0].contains("slot 101, 1/2 blocks"));
		assert!(lines[1].contains("slots 102-104 (3 slots), 0/2 blocks each"));
		assert!(lines[1].contains(&format!("{}, {}, {}", account(2), account(0), account(1))));
		assert!(lines[2].contains("DROPPED"));

		let mut summary = CollatorSummary::default();
		slots.iter().for_each(|slot| summary.add(slot));
		assert_eq!(
			summary.collators[&account(0)],
			CollatorCounts { owned: 2, missed: 1, short: 0, dropped: 0, missing_blocks: 2 }
		);
		assert_eq!(
			summary.collators[&account(1)],
			CollatorCounts { owned: 2, missed: 1, short: 1, dropped: 0, missing_blocks: 3 }
		);
		assert_eq!(
			summary.collators[&account(2)],
			CollatorCounts { owned: 2, missed: 1, short: 0, dropped: 1, missing_blocks: 4 }
		);
	}
}
