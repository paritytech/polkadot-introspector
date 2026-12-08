// Copyright 2023 Parity Technologies (UK) Ltd.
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

use crate::{
	aura_slots::MissedAuraSlot,
	utils::{extract_misbehaving_validators, extract_validator_addresses, extract_votes, format_ts},
};
use color_eyre::owo_colors::OwoColorize;
use crossterm::style::Stylize;
use parity_scale_codec::{Decode, Encode};
use polkadot_introspector_essentials::{
	chain_events::SubxtDisputeResult,
	types::{AccountId32, BlockNumber, DisputeStatementSet, H256, SubxtHrmpChannel, Timestamp},
};
use std::{
	collections::HashMap,
	fmt::{self, Display, Formatter, Write},
	time::Duration,
};

/// Used to track forks of the relay chain
#[derive(Debug, Clone)]
pub struct ForkTracker {
	#[allow(dead_code)]
	pub(crate) relay_hash: H256,
	#[allow(dead_code)]
	pub(crate) relay_number: u32,
	pub(crate) backed_candidate: Option<H256>,
	pub(crate) included_candidate: Option<H256>,
}

/// An outcome for a dispute
#[derive(Encode, Decode, Debug, Clone, Default)]
pub struct DisputesTracker {
	/// Disputed candidate
	pub candidate: H256,
	/// The real outcome
	pub outcome: SubxtDisputeResult,
	/// Number of validators voted that a candidate is valid
	pub voted_for: u32,
	/// Number of validators voted that a candidate is invalid
	pub voted_against: u32,
	/// A vector of validators initiateds the dispute (index + identify)
	pub initiators: Vec<(u32, String)>,
	/// A vector of validators voted against supermajority (index + identify)
	pub misbehaving_validators: Vec<(u32, String)>,
	/// Dispute conclusion time: how many blocks have passed since DisputeInitiated event
	pub resolve_time: u32,
	/// Session index
	pub session_index: u32,
}

impl DisputesTracker {
	pub fn new(
		dispute_info: &DisputeStatementSet,
		outcome: SubxtDisputeResult,
		initiated: u32,
		initiator_indices: Vec<u32>,
		concluded: u32,
		session_info: Option<&Vec<AccountId32>>,
		initiators_session_info: Option<&Vec<AccountId32>>,
	) -> Self {
		let candidate = dispute_info.candidate_hash;
		let (voted_for, voted_against) = extract_votes(dispute_info);
		let initiators = extract_validator_addresses(initiators_session_info, initiator_indices);
		let misbehaving_validators =
			extract_misbehaving_validators(session_info, dispute_info, outcome == SubxtDisputeResult::Valid);
		let resolve_time = concluded.saturating_sub(initiated);

		Self {
			outcome,
			candidate,
			voted_for,
			voted_against,
			initiators,
			misbehaving_validators,
			resolve_time,
			session_index: dispute_info.session,
		}
	}
}

#[derive(Debug, Clone, Copy)]
pub struct Block {
	pub hash: H256,
	pub num: BlockNumber,
	pub ts: Timestamp,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct BlockWithoutHash {
	pub num: BlockNumber,
	pub ts: Timestamp,
}

impl From<Block> for BlockWithoutHash {
	fn from(block: Block) -> Self {
		let Block { num, ts, .. } = block;
		Self { num, ts }
	}
}

#[derive(Clone, Debug)]
/// Events related to parachain blocks from consensus perspective.
pub enum ParachainConsensusEvent {
	/// A core has been assigned to a parachain.
	CoreAssigned(u32),
	/// A candidate was backed.
	Backed(H256),
	/// A candidate was included, including availability bits
	Included(H256, u32, u32),
	/// A candidate was dropped.
	Dropped(H256),
	/// A dispute has concluded.
	Disputed(DisputesTracker),
	/// No candidate backed.
	SkippedSlot,
	/// Candidate is still not included
	PendingAvailability(H256),
	/// Candidate not available yet, including availability bits
	SlowAvailability(u32, u32),
	/// Inherent bitfield count is lower than 2/3 of expect.
	SlowBitfieldPropagation(u32, u32),
	/// New session occurred
	NewSession(u32),
	/// HRMP messages queues for inbound and outbound transfers
	MessageQueues(Vec<(u32, SubxtHrmpChannel)>, Vec<(u32, SubxtHrmpChannel)>),
	/// An Aura slot of the para got no blocks or fewer than usual
	MissedAuraSlot(MissedAuraSlot),
}

#[derive(Clone, Default)]
/// Contains information about how a parachain has progressed at a given relay
/// chain block.
pub struct ParachainProgressUpdate {
	/// Parachain id.
	pub para_id: u32,
	/// Block timestamp.
	pub timestamp: Timestamp,
	/// Previous timestamp
	pub prev_timestamp: Timestamp,
	/// Relay chain block number.
	pub block_number: BlockNumber,
	/// Relay chain block hash.
	pub block_hash: H256,
	/// Core occupation.
	pub core_occupied: HashMap<u32, bool>,
	/// Consensus events happening for the para under a relay parent.
	pub events: Vec<ParachainConsensusEvent>,
	/// If we are in the fork chain, then this flag will be `true`
	pub is_fork: bool,
	/// Finality lag (best block number - last finalized block number)
	pub finality_lag: Option<u32>,
}

impl Display for ParachainProgressUpdate {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		let mut buf = String::with_capacity(8192);
		if self.is_fork {
			writeln!(
				buf,
				"{} [#{}, fork]; parachain: {}",
				format_ts(Duration::from_millis(self.timestamp.saturating_sub(self.prev_timestamp)), self.timestamp),
				self.block_number,
				format!("{}", self.para_id).bold(),
			)?;
		} else {
			writeln!(
				buf,
				"{} [#{}]; parachain: {}",
				format_ts(Duration::from_millis(self.timestamp.saturating_sub(self.prev_timestamp)), self.timestamp),
				self.block_number,
				format!("{}", self.para_id).bold(),
			)?;
		}
		writeln!(buf, "\t🔗 Relay block hash: {} ", format!("{:?}", self.block_hash).bold())?;
		for (&core, &core_occupied) in self.core_occupied.iter() {
			writeln!(buf, "\t🥝 Availability core #{} {}", core, if core_occupied { "OCCUPIED" } else { "FREE" })?;
		}
		writeln!(
			buf,
			"\t🐌 Finality lag: {}{}",
			self.finality_lag
				.map_or_else(|| "NA".to_owned(), |lag| format!("{} blocks", lag)),
			if self.events.is_empty() { "" } else { "\n" },
		)?;
		for event in &self.events {
			write!(buf, "{}", event)?;
		}
		f.write_str(buf.as_str())
	}
}

impl Display for ParachainConsensusEvent {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		match self {
			ParachainConsensusEvent::CoreAssigned(core_id) => {
				writeln!(f, "\t- Parachain assigned to core index {}", core_id)
			},
			ParachainConsensusEvent::Backed(candidate_hash) => {
				writeln!(f, "\t- {}", "CANDIDATE BACKED".to_string().bold().green())?;
				writeln!(f, "\t  💜 Candidate hash: {} ", format!("{:?}", candidate_hash).magenta())
			},
			ParachainConsensusEvent::PendingAvailability(candidate_hash) => {
				writeln!(f, "\t- {}", "CANDIDATE PENDING AVAILABILITY".to_string().bold().green())?;
				writeln!(f, "\t  💜 Candidate hash: {} ", format!("{:?}", candidate_hash).magenta())
			},
			ParachainConsensusEvent::Included(candidate_hash, bits_available, max_bits) => {
				writeln!(f, "\t- {}", "CANDIDATE INCLUDED".to_string().bold().green())?;
				writeln!(f, "\t  💜 Candidate hash: {} ", format!("{:?}", candidate_hash).magenta())?;
				writeln!(f, "\t  🟢 Availability bits: {}/{}", bits_available, max_bits)
			},
			ParachainConsensusEvent::Dropped(candidate_hash) => {
				writeln!(f, "\t- {}", "CANDIDATE DROPPED".to_string().bold().green())?;
				writeln!(f, "\t  💜 Candidate hash: {} ", format!("{:?}", candidate_hash).magenta())
			},
			ParachainConsensusEvent::Disputed(outcome) => {
				writeln!(f, "\t- {}", "💔 Dispute tracked:".to_string().bold())?;
				write!(f, "{}", outcome)
			},
			ParachainConsensusEvent::MissedAuraSlot(missed) => {
				writeln!(
					f,
					"\t- {} {} {}, {}/{} blocks, cause: {}, collator: {}",
					format!("{} AURA SLOT", missed.kind.to_string().to_uppercase()).bold().red(),
					missed.slot,
					missed.kind,
					missed.blocks,
					missed.expected.map_or("?".to_string(), |expected| expected.to_string()),
					missed.cause,
					missed.collator.as_deref().unwrap_or("unknown")
				)
			},
			ParachainConsensusEvent::SkippedSlot => {
				writeln!(f, "\t- {}, no candidate backed", "SLOW BACKING".to_string().bold().red(),)
			},
			ParachainConsensusEvent::SlowAvailability(bits_available, max_bits) => {
				writeln!(f, "\t- {}", "SLOW AVAILABILITY".to_string().bold().yellow())?;
				writeln!(f, "\t  🟢 Availability bits: {}/{}", bits_available, max_bits)
			},
			ParachainConsensusEvent::SlowBitfieldPropagation(bitfields_count, max_bits) => {
				writeln!(
					f,
					"\t- {} bitfield count {}/{}",
					"SLOW BITFIELD PROPAGATION".to_string().dark_red(),
					bitfields_count,
					max_bits
				)
			},
			ParachainConsensusEvent::NewSession(session_index) => {
				writeln!(f, "\t- ✨ New session tracked: {}", session_index)
			},
			ParachainConsensusEvent::MessageQueues(inbound, outbound) => {
				if !inbound.is_empty() {
					let total: u32 = inbound.iter().map(|(_, channel)| channel.total_size).sum();
					writeln!(f, "\t- 👉 Inbound HRMP messages, received {} bytes in total", total)?;

					for (peer_parachain, channel) in inbound {
						if channel.total_size > 0 {
							writeln!(
								f,
								"\t\t📩 From parachain: {}, {} bytes / {} max",
								peer_parachain, channel.total_size, channel.max_message_size
							)?;
						}
					}
				}
				if !outbound.is_empty() {
					let total: u32 = inbound.iter().map(|(_, channel)| channel.total_size).sum();
					writeln!(f, "\t- 👉 Outbound HRMP messages, sent {} bytes in total", total)?;

					for (peer_parachain, channel) in outbound {
						if channel.total_size > 0 {
							writeln!(
								f,
								"\t\t📩 To parachain: {}, {} bytes / {} max",
								peer_parachain, channel.total_size, channel.max_message_size
							)?;
						}
					}
				}
				Ok(())
			},
		}
	}
}

impl Display for DisputesTracker {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		match self.outcome {
			SubxtDisputeResult::Invalid => {
				writeln!(
					f,
					"\t\t👎 Candidate: {}, resolved invalid ({}); voted for: {}; voted against: {}",
					format!("{:?}", self.candidate).dark_red(),
					self.resolve_time,
					self.voted_for,
					self.voted_against
				)?;
			},
			SubxtDisputeResult::Valid => {
				writeln!(
					f,
					"\t\t👍 Candidate: {}, resolved valid ({}); voted for: {}; voted against: {}",
					format!("{:?}", self.candidate).bright_green(),
					self.resolve_time,
					self.voted_for,
					self.voted_against
				)?;
			},
			SubxtDisputeResult::TimedOut => {
				writeln!(
					f,
					"\t\t⁉️ Candidate: {}, dispute resolution has been timed out {}; voted for: {}; voted against: {}",
					format!("{:?}", self.candidate).bright_green(),
					self.resolve_time,
					self.voted_for,
					self.voted_against
				)?;
			},
		}

		if !self.initiators.is_empty() {
			for (validator_idx, validator_address) in &self.initiators {
				writeln!(
					f,
					"\t\t\t😠 Validator initiated dispute: {}",
					format!("idx: {}, address: {}", validator_idx, validator_address).magenta(),
				)?;
			}
		}

		if !self.misbehaving_validators.is_empty() {
			for (validator_idx, validator_address) in &self.misbehaving_validators {
				writeln!(
					f,
					"\t\t\t👹 Validator voted against supermajority: {}",
					format!("idx: {}, address: {}", validator_idx, validator_address).bright_red(),
				)?;
			}
		}

		Ok(())
	}
}
