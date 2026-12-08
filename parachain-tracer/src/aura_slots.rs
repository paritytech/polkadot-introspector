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

//! Finds missed and short Aura slots of a parachain from the head data of included candidates.
//!
//! Findings are blamed on the collator unless the relay chain or a para stall explains them. The
//! collator is named via the parachain RPC, if given.

use log::warn;
use polkadot_introspector_essentials::{
	api::{
		api_client::ApiClientMode,
		decode::decode_aura_head,
		executor::{RequestExecutor, RequestExecutorError},
	},
	chain_events::SubxtCandidateEventType,
	types::{AccountId32, H256, Slot, Timestamp},
	utils::RetryOptions,
};
use std::{
	collections::{BTreeMap, BTreeSet, VecDeque},
	fmt,
	time::Duration,
};
use tokio::{sync::broadcast, task::JoinHandle};

/// Time limit for naming collators per relay block.
const COLLATOR_BUDGET: Duration = Duration::from_secs(3);
/// Relay blocks to wait after a parachain RPC failure. Doubles with each failure in a row.
const RPC_COOLDOWN_BLOCKS: u64 = 10;
/// Max number of doublings: 640 relay blocks, about an hour.
const RPC_COOLDOWN_MAX_DOUBLINGS: u32 = 6;
/// Slots kept behind the last included one. A larger jump restarts tracking.
const SLOT_HISTORY: u64 = 1024;
/// Missed or short slots in a row that count as a para stall.
const STALL_SLOTS: u64 = 3;
/// Relay slots before a session change whose para slots are excused.
const SESSION_CHANGE_RELAY_SLOTS: u64 = 4;
/// Number of recent slots used to estimate blocks per slot.
const BLOCKS_PER_SLOT_WINDOW: usize = 32;
/// Slots needed before short slots are reported.
const BLOCKS_PER_SLOT_MIN_SAMPLES: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum MissedSlotKind {
	/// No block of the slot was included.
	Missed,
	/// Fewer blocks of the slot were included than usual.
	Short,
}

impl fmt::Display for MissedSlotKind {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		f.write_str(match self {
			MissedSlotKind::Missed => "missed",
			MissedSlotKind::Short => "short",
		})
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum MissCause {
	/// Nothing else explains it, so the slot's collator is blamed.
	Collator,
	/// The relay chain missed a slot, changed the session or timed out a candidate.
	Relay,
	/// The para missed several slots in a row.
	Stall,
}

impl fmt::Display for MissCause {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		f.write_str(match self {
			MissCause::Collator => "collator",
			MissCause::Relay => "relay",
			MissCause::Stall => "stall",
		})
	}
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MissedAuraSlot {
	pub slot: Slot,
	pub kind: MissedSlotKind,
	/// Included blocks of the slot.
	pub blocks: u32,
	/// Blocks the para usually builds per slot, if known.
	pub expected: Option<u32>,
	pub cause: MissCause,
	/// SS58 address of the owner of the slot's Aura key, or of the key if it has no owner. Only set
	/// for slots blamed on the collator when a parachain endpoint is given.
	pub collator: Option<String>,
}

/// A finding and the parachain block whose state holds the slot's author.
type Finding = (MissedAuraSlot, H256);

/// An included parachain block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Included {
	slot: Slot,
	number: u32,
	hash: H256,
}

/// Per-para state to find missed Aura slots.
#[derive(Default)]
pub struct AuraSlotTracker {
	/// The included block with the highest number.
	last: Option<Included>,
	/// Number and hash of the last included block before the slot of `last`.
	base: Option<(u32, H256)>,
	/// Slots that have a backed, included or timed-out block.
	authored: BTreeSet<Slot>,
	/// Slots whose findings are caused by the relay chain.
	excused: BTreeSet<Slot>,
	/// A candidate timed out since the last included block.
	timed_out: bool,
	/// Block counts of recently settled slots.
	blocks_per_slot: VecDeque<u32>,
	/// Short slots in a row.
	short_run: u64,
	/// Highest relay slot seen.
	last_relay_slot: Option<Slot>,
	/// Relay chain slot duration, derived from block timestamp and slot.
	relay_slot_ms: Option<u64>,
	/// Parachain Aura slot duration, derived from head data.
	slot_duration_ms: Option<u64>,
	/// Parachain RPC used to name collators.
	rpc: Option<CollatorRpc>,
}

/// Reads Aura authorities and their owners from a parachain node. A slow or failing node delays the
/// tracer by at most `COLLATOR_BUDGET` per relay block and is skipped for a while after a failure.
struct CollatorRpc {
	url: String,
	retry: RetryOptions,
	ss58_prefix: u16,
	/// Separate executor, so a failing parachain node can't stop the tracer.
	executor: Option<RequestExecutor>,
	/// Connection being set up in the background.
	connecting: Option<JoinHandle<Result<RequestExecutor, RequestExecutorError>>>,
	/// Authorities and the parachain block they were read at.
	authorities: Option<(H256, Vec<[u8; 32]>)>,
	/// Failures in a row.
	failures: u32,
	/// Relay blocks left before the node is asked again. Counted in blocks so it works in historical
	/// mode.
	cooldown: u64,
}

impl CollatorRpc {
	fn new(url: String, retry: RetryOptions, ss58_prefix: u16) -> Self {
		Self { url, retry, ss58_prefix, executor: None, connecting: None, authorities: None, failures: 0, cooldown: 0 }
	}

	/// Names the collators of findings blamed on them. Called once per relay block.
	async fn name(&mut self, findings: &mut [Finding]) {
		if self.cooldown > 0 {
			self.cooldown -= 1;
			return
		}
		if !self.connect().await {
			return
		}
		let deadline = tokio::time::Instant::now() + COLLATOR_BUDGET;
		for (missed, at) in findings.iter_mut().filter(|(missed, _)| missed.cause == MissCause::Collator) {
			match tokio::time::timeout_at(deadline, self.collator(missed.slot, *at)).await {
				Ok(Ok(collator)) => {
					missed.collator = collator;
					self.failures = 0;
				},
				Ok(Err(e)) => return self.fail(format!("{:?}", e)).await,
				Err(_) => return self.fail("timed out".to_string()).await,
			}
		}
	}

	/// Returns whether the executor is ready, starting a background connection if not.
	async fn connect(&mut self) -> bool {
		if self.executor.is_some() {
			return true
		}
		let Some(connecting) = self.connecting.take_if(|connecting| connecting.is_finished()) else {
			if self.connecting.is_none() {
				let (url, retry) = (self.url.clone(), self.retry.clone());
				self.connecting = Some(tokio::spawn(async move {
					// Nobody listens: a failing parachain node must not shut down the tracer
					let (shutdown_tx, _) = broadcast::channel(1);
					RequestExecutor::build(url, ApiClientMode::RPC, &retry, &shutdown_tx).await
				}));
			}
			return false
		};
		match connecting.await {
			Ok(Ok(executor)) => self.executor = Some(executor),
			Ok(Err(e)) => self.fail(format!("cannot connect: {:?}", e)).await,
			Err(e) => self.fail(format!("cannot connect: {:?}", e)).await,
		}
		self.executor.is_some()
	}

	async fn collator(&mut self, slot: Slot, at: H256) -> color_eyre::Result<Option<String>> {
		let executor = self.executor.as_mut().expect("connected by the caller; qed");
		if self.authorities.as_ref().is_none_or(|(hash, _)| *hash != at) {
			self.authorities = Some((at, executor.get_aura_authorities(&self.url, at).await?));
		}
		let authorities = &self.authorities.as_ref().expect("read above; qed").1;
		let Some(key) = aura_author(slot, authorities).copied() else { return Ok(None) };
		let owner = executor.get_session_key_owner(&self.url, at, *b"aura", key).await?;
		Ok(Some(owner.unwrap_or(AccountId32(key)).to_ss58(self.ss58_prefix)))
	}

	/// Drops the connection and backs off.
	async fn fail(&mut self, error: String) {
		self.failures += 1;
		self.cooldown = RPC_COOLDOWN_BLOCKS << (self.failures - 1).min(RPC_COOLDOWN_MAX_DOUBLINGS);
		warn!("cannot name collators from {}: {}; not asking it for {} relay blocks", self.url, error, self.cooldown);
		if let Some(mut executor) = self.executor.take() {
			// Close explicitly so a still-running backend doesn't log an error
			let _ = tokio::time::timeout(Duration::from_secs(1), executor.close()).await;
		}
		self.authorities = None;
	}
}

impl AuraSlotTracker {
	pub fn with_rpc(url: String, retry: RetryOptions, ss58_prefix: u16) -> Self {
		Self { rpc: Some(CollatorRpc::new(url, retry, ss58_prefix)), ..Default::default() }
	}

	/// Processes the candidate heads of one relay block. `new_session` is set when a relay session
	/// change happened since the previous block.
	pub async fn process(
		&mut self,
		heads: &[(SubxtCandidateEventType, Vec<u8>)],
		relay_ts: Timestamp,
		relay_slot: Option<Slot>,
		new_session: bool,
	) -> Vec<MissedAuraSlot> {
		let mut findings = self.find_missed(heads, relay_ts, relay_slot, new_session);
		if let Some(rpc) = self.rpc.as_mut() {
			rpc.name(&mut findings).await;
		}
		findings.into_iter().map(|(missed, _)| missed).collect()
	}

	fn find_missed(
		&mut self,
		heads: &[(SubxtCandidateEventType, Vec<u8>)],
		relay_ts: Timestamp,
		relay_slot: Option<Slot>,
		new_session: bool,
	) -> Vec<Finding> {
		if let Some(relay_slot) = relay_slot.filter(|slot| *slot > 0) {
			// BABE slot = timestamp / duration; rounding absorbs small differences
			self.relay_slot_ms = Some((relay_ts + relay_slot / 2) / relay_slot)
				.filter(|ms| *ms > 0)
				.or(self.relay_slot_ms);
		}
		let mut included = Vec::new();
		for (event_type, head) in heads {
			// Paras with custom head data are skipped
			let Some((hash, number, slot)) = decode_aura_head(head) else { continue };
			self.authored.insert(slot);
			// Re-derived on every head in case a runtime upgrade changes it
			self.slot_duration_ms = derive_slot_duration(relay_ts, slot).or(self.slot_duration_ms);
			match event_type {
				SubxtCandidateEventType::Included => included.push(Included { slot, number, hash }),
				// Ignore it if a later block was already included, e.g. when a fork re-sends it
				SubxtCandidateEventType::TimedOut =>
					if self.last.is_none_or(|last| number > last.number) {
						self.timed_out = true
					},
				SubxtCandidateEventType::Backed => {},
			}
		}

		if let Some(relay_slot) = relay_slot {
			if let Some(last_relay_slot) = self.last_relay_slot &&
				relay_slot > last_relay_slot.saturating_add(1) &&
				relay_slot - last_relay_slot <= SLOT_HISTORY
			{
				self.excuse_relay_slots(last_relay_slot + 1, relay_slot - 1);
			}
			if new_session {
				self.excuse_relay_slots(relay_slot.saturating_sub(SESSION_CHANGE_RELAY_SLOTS), relay_slot);
			}
			self.last_relay_slot = Some(self.last_relay_slot.map_or(relay_slot, |last| last.max(relay_slot)));
		}

		// Duplicates from relay forks are skipped below
		included.sort_by_key(|head| head.number);
		let mut missed = Vec::new();
		for head in included {
			let Some(last) = self.last else {
				self.last = Some(head);
				continue
			};
			if head.number <= last.number {
				// Already seen, e.g. on another fork
				continue
			}
			if head.slot.abs_diff(last.slot) > SLOT_HISTORY {
				// A changed slot duration, a long stall or a bogus slot: restart from this block
				warn!("Aura slot jumped from {} to {}, not reporting the gap", last.slot, head.slot);
				self.restart(head);
				continue
			}
			if head.slot <= last.slot {
				// Same slot: another block of it. A lower slot is invalid and ignored
				if head.slot == last.slot {
					self.last = Some(head);
				}
				continue
			}
			if std::mem::take(&mut self.timed_out) {
				// The relay chain dropped a candidate, so the slots until this block are excused
				for slot in last.slot..=head.slot {
					self.excused.insert(slot);
				}
			}
			missed.extend(self.settle(last));
			// Slots that were backed but not included split the gap into separate runs
			let gap: Vec<_> = (last.slot + 1..head.slot)
				.filter(|slot| !self.authored.contains(slot))
				.collect();
			let expected = self.expected_blocks();
			for run in gap.chunk_by(|a, b| a + 1 == *b) {
				for &slot in run {
					let cause = if self.excused.contains(&slot) {
						MissCause::Relay
					} else if run.len() as u64 >= STALL_SLOTS {
						MissCause::Stall
					} else {
						MissCause::Collator
					};
					let kind = MissedSlotKind::Missed;
					missed.push((MissedAuraSlot { slot, kind, blocks: 0, expected, cause, collator: None }, last.hash));
				}
			}
			self.base = Some((last.number, last.hash));
			self.last = Some(head);
		}

		if let Some(last) = self.last {
			let keep_from = last.slot.saturating_sub(SLOT_HISTORY);
			self.authored = self.authored.split_off(&keep_from);
			self.excused = self.excused.split_off(&keep_from);
		}
		missed
	}

	/// Counts the blocks in the slot of `last`, now that a later slot has a block.
	fn settle(&mut self, last: Included) -> Option<Finding> {
		// Nothing to count from for the first slot
		let (base_number, base_hash) = self.base?;
		let blocks = last.number - base_number;
		let expected = self.expected_blocks();
		if self.blocks_per_slot.len() == BLOCKS_PER_SLOT_WINDOW {
			self.blocks_per_slot.pop_front();
		}
		self.blocks_per_slot.push_back(blocks);
		let Some(expected) = expected.filter(|expected| blocks < *expected) else {
			self.short_run = 0;
			return None
		};
		self.short_run += 1;
		let cause = if self.excused.contains(&last.slot) {
			MissCause::Relay
		} else if self.short_run >= STALL_SLOTS {
			MissCause::Stall
		} else {
			MissCause::Collator
		};
		let missed = MissedAuraSlot {
			slot: last.slot,
			kind: MissedSlotKind::Short,
			blocks,
			expected: Some(expected),
			cause,
			collator: None,
		};
		Some((missed, base_hash))
	}

	/// Usual blocks per slot: the most common recent count (larger wins a tie), if it covers at least
	/// half of the samples.
	fn expected_blocks(&self) -> Option<u32> {
		if self.blocks_per_slot.len() < BLOCKS_PER_SLOT_MIN_SAMPLES {
			return None
		}
		let mut counts = BTreeMap::new();
		for blocks in &self.blocks_per_slot {
			*counts.entry(*blocks).or_insert(0usize) += 1;
		}
		let (blocks, count) = counts.into_iter().max_by_key(|(blocks, count)| (*count, *blocks))?;
		(count * 2 >= self.blocks_per_slot.len()).then_some(blocks)
	}

	/// Excuses the para slots that overlap relay slots `first..=last`.
	fn excuse_relay_slots(&mut self, first: Slot, last: Slot) {
		let (Some(relay_slot_ms), Some(slot_duration_ms)) = (self.relay_slot_ms, self.slot_duration_ms) else { return };
		let from = first.saturating_mul(relay_slot_ms) / slot_duration_ms;
		let to = last.saturating_add(1).saturating_mul(relay_slot_ms).saturating_sub(1) / slot_duration_ms;
		// Bounded even when nothing has been included yet
		let limit = self.last.map_or(from, |last| last.slot).saturating_add(SLOT_HISTORY);
		for slot in from..=to.min(limit) {
			self.excused.insert(slot);
		}
	}

	fn restart(&mut self, head: Included) {
		self.last = Some(head);
		self.base = None;
		self.excused.clear();
		self.timed_out = false;
		self.blocks_per_slot.clear();
		self.short_run = 0;
	}
}

/// Aura rule: the author of slot `N` is `authorities[N % authorities.len()]`.
fn aura_author(slot: Slot, authorities: &[[u8; 32]]) -> Option<&[u8; 32]> {
	if authorities.is_empty() { None } else { authorities.get((slot % authorities.len() as u64) as usize) }
}

/// Derives the parachain slot duration in ms from a relay timestamp and an Aura slot of about the
/// same time. Rounding absorbs the few relay slots between them.
fn derive_slot_duration(relay_ts: Timestamp, para_slot: Slot) -> Option<u64> {
	if para_slot == 0 {
		return None
	}
	Some((relay_ts + para_slot / 2) / para_slot).filter(|ms| *ms > 0)
}

#[cfg(test)]
mod tests {
	use super::*;
	use SubxtCandidateEventType::*;
	use parity_scale_codec::Encode;
	use polkadot_introspector_essentials::types::{Digest, DigestItem, Header, header_hash};

	const RELAY_SLOT: Slot = 290_000_000;
	const RELAY_SLOT_MS: u64 = 6000;
	const RELAY_TS: Timestamp = RELAY_SLOT * RELAY_SLOT_MS;
	/// A para with 12 second slots, two relay slots each.
	const SLOT: Slot = RELAY_SLOT / 2;

	fn header(number: u32, slot: Slot) -> Header {
		Header {
			parent_hash: H256::zero(),
			number,
			state_root: H256::zero(),
			extrinsics_root: H256::zero(),
			digest: Digest {
				logs: vec![DigestItem::PreRuntime(*b"aura", slot.encode()), DigestItem::Seal(*b"aura", vec![0; 64])],
			},
		}
	}

	fn head(event: SubxtCandidateEventType, number: u32, slot: Slot) -> (SubxtCandidateEventType, Vec<u8>) {
		(event, header(number, slot).encode())
	}

	/// Processes the heads of the relay block in relay slot `RELAY_SLOT + n`.
	fn find(
		tracker: &mut AuraSlotTracker,
		heads: &[(SubxtCandidateEventType, Vec<u8>)],
		n: u64,
	) -> Vec<(Slot, MissedSlotKind, u32, MissCause)> {
		find_in(tracker, heads, n, false)
	}

	fn find_in(
		tracker: &mut AuraSlotTracker,
		heads: &[(SubxtCandidateEventType, Vec<u8>)],
		n: u64,
		new_session: bool,
	) -> Vec<(Slot, MissedSlotKind, u32, MissCause)> {
		tracker
			.find_missed(heads, RELAY_TS + n * RELAY_SLOT_MS, Some(RELAY_SLOT + n), new_session)
			.into_iter()
			.map(|(missed, _)| (missed.slot, missed.kind, missed.blocks, missed.cause))
			.collect()
	}

	/// Includes `blocks` blocks of each of the next `slots` slots, one candidate per block, in relay
	/// slots without gaps; returns the next block number.
	fn produce(tracker: &mut AuraSlotTracker, mut number: u32, first: Slot, slots: u64, blocks: u32) -> u32 {
		for slot in first..first + slots {
			for _ in 0..blocks {
				let n = (slot - SLOT) * 2;
				assert_eq!(find(tracker, &[head(Included, number, slot)], n), vec![]);
				find(tracker, &[], n + 1);
				number += 1;
			}
		}
		number
	}

	#[test]
	fn test_aura_author() {
		let authorities = [[1; 32], [2; 32], [3; 32]];
		assert_eq!(aura_author(7, &authorities), Some(&[2; 32]));
		assert_eq!(aura_author(9, &authorities), Some(&[1; 32]));
		assert_eq!(aura_author(1, &[]), None);
	}

	#[test]
	fn test_slot_duration() {
		assert_eq!(derive_slot_duration(RELAY_TS, RELAY_SLOT / 2), Some(12000));
		assert_eq!(derive_slot_duration(RELAY_TS, RELAY_SLOT), Some(6000));
		assert_eq!(derive_slot_duration(RELAY_TS, RELAY_SLOT * 3), Some(2000));
		// The relay parent of the block is a few slots behind
		assert_eq!(derive_slot_duration(RELAY_TS + 3 * RELAY_SLOT_MS, RELAY_SLOT / 4), Some(24000));
		assert_eq!(derive_slot_duration(RELAY_TS, 0), None);

		let mut tracker = AuraSlotTracker::default();
		tracker.find_missed(&[], RELAY_SLOT * 2000 + 500, Some(RELAY_SLOT), false);
		assert_eq!(tracker.relay_slot_ms, Some(2000));
	}

	#[test]
	fn test_custom_head_data_is_skipped() {
		let mut tracker = AuraSlotTracker::default();
		assert!(find(&mut tracker, &[(Included, vec![1, 2, 3])], 0).is_empty());
		assert_eq!(tracker.last, None);
		assert_eq!(tracker.slot_duration_ms, None);
	}

	#[test]
	fn test_missed_slots() {
		let mut tracker = AuraSlotTracker::default();
		find(&mut tracker, &[head(Included, 1, SLOT)], 0);
		assert_eq!(tracker.slot_duration_ms, Some(12000));

		// Slot `SLOT + 2` was backed, so its collator is not blamed
		for n in 1..8 {
			find(&mut tracker, &[head(Backed, 2, SLOT + 2)], n);
		}
		let missed = tracker.find_missed(
			&[head(Included, 2, SLOT + 4)],
			RELAY_TS + 8 * RELAY_SLOT_MS,
			Some(RELAY_SLOT + 8),
			false,
		);
		let slots: Vec<_> = missed.iter().map(|(missed, at)| (missed.slot, missed.cause, *at)).collect();
		let at = header_hash(&header(1, SLOT));
		assert_eq!(slots, vec![(SLOT + 1, MissCause::Collator, at), (SLOT + 3, MissCause::Collator, at)]);

		// Several blocks of one slot in one relay block, re-sent by a relay fork, leave no gap
		let heads = [head(Included, 4, SLOT + 4), head(Included, 3, SLOT + 4)];
		assert!(find(&mut tracker, &heads, 9).is_empty());
		assert!(find(&mut tracker, &heads, 9).is_empty());
		assert_eq!(tracker.last.map(|last| (last.number, last.slot)), Some((4, SLOT + 4)));

		// Three missed slots in a row are a stall
		for n in 10..16 {
			find(&mut tracker, &[], n);
		}
		let stall = vec![
			(SLOT + 5, MissedSlotKind::Missed, 0, MissCause::Stall),
			(SLOT + 6, MissedSlotKind::Missed, 0, MissCause::Stall),
			(SLOT + 7, MissedSlotKind::Missed, 0, MissCause::Stall),
		];
		assert_eq!(find(&mut tracker, &[head(Included, 5, SLOT + 8)], 16), stall);

		// A jump larger than the history is not reported slot by slot, in either direction
		assert!(find(&mut tracker, &[head(Included, 6, SLOT + 9 + SLOT_HISTORY)], 18).is_empty());
		assert!(find(&mut tracker, &[head(Included, 7, Slot::MAX)], 18).is_empty());
		assert!(find(&mut tracker, &[head(Included, 8, SLOT + 10)], 20).is_empty());
		assert_eq!(tracker.last.map(|last| last.slot), Some(SLOT + 10));
		assert_eq!(tracker.base, None);
	}

	#[test]
	fn test_relay_causes() {
		let mut tracker = AuraSlotTracker::default();
		find(&mut tracker, &[head(Included, 1, SLOT)], 0);
		find(&mut tracker, &[], 1);

		// Relay slot 3 has no block, so para slot `SLOT + 1` is not its collator's fault
		find(&mut tracker, &[], 2);
		let missed = find(&mut tracker, &[head(Included, 2, SLOT + 2)], 4);
		assert_eq!(missed, vec![(SLOT + 1, MissedSlotKind::Missed, 0, MissCause::Relay)]);

		// Nor is a slot at a session change
		for n in 5..8 {
			find(&mut tracker, &[], n);
		}
		let missed = find(&mut tracker, &[head(Included, 3, SLOT + 4)], 8);
		assert_eq!(missed, vec![(SLOT + 3, MissedSlotKind::Missed, 0, MissCause::Collator)]);
		find(&mut tracker, &[], 9);
		find(&mut tracker, &[], 10);
		find_in(&mut tracker, &[], 11, true);
		let missed = find(&mut tracker, &[head(Included, 4, SLOT + 6)], 12);
		assert_eq!(missed, vec![(SLOT + 5, MissedSlotKind::Missed, 0, MissCause::Relay)]);

		// Nor what follows a timed-out candidate until the next included block
		for n in 13..18 {
			find(&mut tracker, &[], n);
		}
		find(&mut tracker, &[head(TimedOut, 5, SLOT + 7)], 15);
		let missed = find(&mut tracker, &[head(Included, 5, SLOT + 9)], 18);
		assert_eq!(missed, vec![(SLOT + 8, MissedSlotKind::Missed, 0, MissCause::Relay)]);
		for n in 19..22 {
			find(&mut tracker, &[], n);
		}
		let missed = find(&mut tracker, &[head(Included, 6, SLOT + 11)], 22);
		assert_eq!(missed, vec![(SLOT + 10, MissedSlotKind::Missed, 0, MissCause::Collator)]);
	}

	#[test]
	fn test_short_slots() {
		let mut tracker = AuraSlotTracker::default();
		// Warm-up: four blocks per slot; the first slot is not counted and the last is not settled
		let samples = BLOCKS_PER_SLOT_MIN_SAMPLES as u64;
		let mut number = produce(&mut tracker, 1, SLOT, 1, 1);
		number = produce(&mut tracker, number, SLOT + 1, samples, 4);
		assert_eq!(tracker.expected_blocks(), None);
		// A slot with one block more does not raise the expectation
		number = produce(&mut tracker, number, SLOT + samples + 1, 1, 5);
		number = produce(&mut tracker, number, SLOT + samples + 2, 1, 4);
		assert_eq!(tracker.expected_blocks(), Some(4));

		// Two blocks in the next slot, reported once a block of a later slot is included
		let slot = SLOT + samples + 3;
		let n = (slot - SLOT) * 2;
		find(&mut tracker, &[head(Included, number, slot), head(Included, number + 1, slot)], n);
		find(&mut tracker, &[], n + 1);
		let missed = find(&mut tracker, &[head(Included, number + 2, slot + 1)], n + 2);
		assert_eq!(missed, vec![(slot, MissedSlotKind::Short, 2, MissCause::Collator)]);

		// A short slot with a relay slot without a block is the relay chain's
		let missed = find(&mut tracker, &[head(Included, number + 3, slot + 2)], n + 4);
		assert_eq!(missed, vec![(slot + 1, MissedSlotKind::Short, 1, MissCause::Relay)]);
		// The third short slot in a row is a stall
		find(&mut tracker, &[], n + 5);
		let missed = find(&mut tracker, &[head(Included, number + 4, slot + 3)], n + 6);
		assert_eq!(missed, vec![(slot + 2, MissedSlotKind::Short, 1, MissCause::Stall)]);
		// A full slot ends the run
		let heads: Vec<_> = (5..8).map(|i| head(Included, number + i, slot + 3)).collect();
		assert!(find(&mut tracker, &heads, n + 7).is_empty());
		assert!(find(&mut tracker, &[head(Included, number + 8, slot + 4)], n + 8).is_empty());
		assert_eq!(tracker.short_run, 0);
	}

	#[test]
	fn test_timed_out_resent_by_fork() {
		let mut tracker = AuraSlotTracker::default();
		find(&mut tracker, &[head(Included, 1, SLOT)], 0);
		find(&mut tracker, &[], 1);
		// Two relay forks at the same height both time out block 2 and include its replacement
		let heads = [head(TimedOut, 2, SLOT + 1), head(Included, 2, SLOT + 1)];
		find(&mut tracker, &heads, 2);
		find(&mut tracker, &heads, 2);
		assert!(!tracker.timed_out);
		find(&mut tracker, &[], 3);
		find(&mut tracker, &[], 4);
		find(&mut tracker, &[], 5);
		let missed = find(&mut tracker, &[head(Included, 3, SLOT + 3)], 6);
		assert_eq!(missed, vec![(SLOT + 2, MissedSlotKind::Missed, 0, MissCause::Collator)]);
	}

	#[tokio::test]
	async fn test_failing_collator_rpc_backs_off() {
		let missed = MissedAuraSlot {
			slot: SLOT,
			kind: MissedSlotKind::Missed,
			blocks: 0,
			expected: None,
			cause: MissCause::Collator,
			collator: None,
		};
		let mut findings = [(missed, H256::zero())];
		// Nothing listens there
		let mut rpc = CollatorRpc::new("ws://127.0.0.1:1".to_string(), RetryOptions::default(), 42);
		for failures in 1..=8 {
			// Connects in the background without waiting for it
			rpc.name(&mut findings).await;
			assert!(rpc.connecting.is_some());
			while !rpc.connecting.as_ref().unwrap().is_finished() {
				tokio::task::yield_now().await;
			}
			rpc.name(&mut findings).await;
			assert_eq!(rpc.failures, failures);
			let cooldown = RPC_COOLDOWN_BLOCKS << (failures - 1).min(RPC_COOLDOWN_MAX_DOUBLINGS);
			assert_eq!(rpc.cooldown, cooldown);
			for _ in 0..cooldown {
				rpc.name(&mut findings).await;
			}
			assert!(rpc.connecting.is_none());
		}
		assert_eq!(findings[0].0.collator, None);
	}
}
