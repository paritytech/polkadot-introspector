// Copyright 2024 Parity Technologies (UK) Ltd.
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

//! Metadata-free decoders for the chain data the tools read.
//!
//! Each decoder reads the leading fields we use, positionally, and ignores the rest. This tolerates
//! fields appended in a runtime upgrade but fails loud on a field inserted-before or retyped, so a
//! layout change never yields a silently wrong value. Decoders are free functions kept independent
//! of the transport, so a later transport refactor deletes call sites rather than rewriting logic.

use crate::{
	chain_events::{SubxtCandidateEvent, SubxtCandidateEventType},
	types::{
		AccountId32, AvailabilityBitfield, ClaimQueue, CoreOccupied, DigestItem, DisputeStatement, DisputeStatementSet,
		H256, Header, InherentData, PolkadotHash, SubxtHrmpChannel, ValidatorIndex, hash_of,
	},
};
use bitvec::{order::Lsb0, vec::BitVec};
use color_eyre::{Result, eyre::eyre};
use parity_scale_codec::{Compact, Decode, DecodeAll, Encode};
use sp_core_hashing::{twox_64, twox_128};

/// SCALE-encoded size of a `CandidateDescriptor`. Stable across descriptor versions: V1's fields
/// are re-interpreted, never resized.
const CANDIDATE_DESCRIPTOR_SIZE: usize = 292;
/// SCALE-encoded size of a `CandidateReceipt`: `CandidateDescriptor` (292 bytes) plus the
/// `commitments_hash` (32 bytes). The size is stable across descriptor versions (V1's fields are
/// re-interpreted, never resized), so decoding this fixed window handles every version alike.
const CANDIDATE_RECEIPT_SIZE: usize = CANDIDATE_DESCRIPTOR_SIZE + 32;
/// Bytes of the receipt after `para_id` (`u32`) and `relay_parent` (`H256`), kept opaque.
const RECEIPT_TAIL_SIZE: usize = CANDIDATE_RECEIPT_SIZE - 4 - 32;

/// A `CandidateReceipt` decoded only as far as the fields we use. `para_id` and `relay_parent` lead
/// every descriptor version; the remaining bytes are opaque and re-encoded solely to recompute the
/// candidate hash. Fixing the tail length makes a resized receipt fail to decode rather than pass.
#[derive(Encode, Decode)]
struct RawCandidateReceipt {
	para_id: u32,
	relay_parent: [u8; 32],
	tail: [u8; RECEIPT_TAIL_SIZE],
}

/// One element of the `ParachainHost_candidate_events` result:
/// `(CandidateReceipt, HeadData, CoreIndex[, GroupIndex])`, keyed by the same variant indices the
/// runtime uses. `HeadData` (`Vec<u8>`), `CoreIndex` and `GroupIndex` (`u32`) are decoded through
/// their SCALE shapes so codec advances past them; `HeadData` and `CoreIndex` are kept.
#[derive(Decode)]
enum RawCandidateEvent {
	#[codec(index = 0)]
	Backed(RawCandidateReceipt, Vec<u8>, u32, u32),
	#[codec(index = 1)]
	Included(RawCandidateReceipt, Vec<u8>, u32, u32),
	#[codec(index = 2)]
	TimedOut(RawCandidateReceipt, Vec<u8>, u32),
}

/// Decodes the SCALE-encoded result of the `ParachainHost_candidate_events` runtime call into the
/// candidate events the tools track. Codec drives the traversal (vec length, variant tags, the
/// variable-length `HeadData`); `decode_all` fails loud on any trailing bytes or unknown variant,
/// and the candidate hash is `blake2_256` of the re-encoded receipt, as the runtime computes it.
pub fn decode_candidate_events(bytes: &[u8]) -> Result<Vec<SubxtCandidateEvent>> {
	let raw = Vec::<RawCandidateEvent>::decode_all(&mut &bytes[..])
		.map_err(|e| eyre!("candidate_events: cannot decode: {e}"))?;

	Ok(raw
		.into_iter()
		.map(|event| {
			let (receipt, event_type, head_data, core_idx) = match event {
				RawCandidateEvent::Backed(receipt, head, core, _group) =>
					(receipt, SubxtCandidateEventType::Backed, head, core),
				RawCandidateEvent::Included(receipt, head, core, _group) =>
					(receipt, SubxtCandidateEventType::Included, head, core),
				RawCandidateEvent::TimedOut(receipt, head, core) =>
					(receipt, SubxtCandidateEventType::TimedOut, head, core),
			};
			SubxtCandidateEvent {
				candidate_hash: hash_of(&receipt),
				relay_parent: H256::from(receipt.relay_parent),
				parachain_id: receipt.para_id,
				event_type,
				core_idx,
				head_data,
			}
		})
		.collect())
}

/// One recent dispute from the `ParachainHost_disputes` runtime call, decoded only as far as the
/// fields the tools use: `(SessionIndex, CandidateHash, DisputeState)`. The per-side lists are the
/// indices of the set bits of the two validator bitsets. `validator_count` is the bitset length, i.e.
/// the session's validator-set size, which the supermajority rule needs. `start` / `concluded_at` give
/// the relay block the dispute was recorded and (if any) concluded at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedDispute {
	pub session: u32,
	pub candidate_hash: PolkadotHash,
	pub validators_for: Vec<u32>,
	pub validators_against: Vec<u32>,
	pub validator_count: u32,
	pub start: u32,
	pub concluded_at: Option<u32>,
}

impl DecodedDispute {
	/// Whether the votes for the candidate reached the supermajority, i.e. it concluded valid.
	pub fn concluded_for(&self) -> bool {
		self.reached_supermajority(&self.validators_for)
	}

	/// Whether the votes against the candidate reached the supermajority, i.e. it concluded invalid.
	pub fn concluded_against(&self) -> bool {
		self.reached_supermajority(&self.validators_against)
	}

	/// An empty validator set concludes nothing, although its threshold of 0 is trivially reached.
	fn reached_supermajority(&self, votes: &[u32]) -> bool {
		self.validator_count > 0 && votes.len() >= supermajority_threshold(self.validator_count) as usize
	}
}

/// The number of votes a side needs to conclude a dispute among `n` validators, as
/// `supermajority_threshold` in `polkadot-primitives`:
/// <https://github.com/paritytech/polkadot-sdk/blob/polkadot-stable2412/polkadot/primitives/src/v8/mod.rs>
pub fn supermajority_threshold(n: u32) -> u32 {
	n - n.saturating_sub(1) / 3
}

/// One element of the `ParachainHost_disputes` result: `SessionIndex ++ CandidateHash ++
/// DisputeState`, where `DisputeState` is `validators_for ++ validators_against ++ start ++
/// concluded_at` — the two bitsets come first, so their variable length is consumed before the
/// fixed `start` / `concluded_at` fields.
#[derive(Decode)]
struct RawDispute {
	session: u32,
	candidate_hash: [u8; 32],
	validators_for: BitVec<u8, Lsb0>,
	validators_against: BitVec<u8, Lsb0>,
	start: u32,
	concluded_at: Option<u32>,
}

/// Decodes the SCALE-encoded result of the `ParachainHost_disputes` runtime call. Codec drives the
/// traversal and `decode_all` fails loud on truncation or trailing bytes, so a layout change never
/// yields a silently wrong value.
pub fn decode_disputes(bytes: &[u8]) -> Result<Vec<DecodedDispute>> {
	let raw = Vec::<RawDispute>::decode_all(&mut &bytes[..]).map_err(|e| eyre!("disputes: cannot decode: {e}"))?;

	raw.into_iter()
		.map(|dispute| {
			// The pallet sizes both bitsets to the session's validator set, so differing lengths mean
			// the layout was misread.
			if dispute.validators_for.len() != dispute.validators_against.len() {
				return Err(eyre!(
					"disputes: bitset lengths differ for candidate {:?}: for {}, against {}",
					H256::from(dispute.candidate_hash),
					dispute.validators_for.len(),
					dispute.validators_against.len()
				));
			}
			Ok(DecodedDispute {
				session: dispute.session,
				candidate_hash: H256::from(dispute.candidate_hash),
				validators_for: dispute.validators_for.iter_ones().map(|i| i as u32).collect(),
				validators_against: dispute.validators_against.iter_ones().map(|i| i as u32).collect(),
				validator_count: dispute.validators_for.len() as u32,
				start: dispute.start,
				concluded_at: dispute.concluded_at,
			})
		})
		.collect()
}

/// `polkadot_primitives::ScheduledCore`. Only decoded to advance the cursor; fields go unread.
#[derive(Decode)]
#[allow(dead_code)]
struct RawScheduledCore {
	para_id: u32,
	collator: Option<[u8; 32]>,
}

/// `polkadot_primitives::OccupiedCore`, decoded in full only to advance the cursor past an occupied
/// core — the tools keep just the `CoreState` variant. `candidate_descriptor` is the fixed 292-byte
/// `CandidateDescriptorV2` window (see [`CANDIDATE_DESCRIPTOR_SIZE`]); pinning its length makes a
/// resized descriptor fail to decode rather than silently desync the surrounding vector.
#[derive(Decode)]
#[allow(dead_code)]
struct RawOccupiedCore {
	next_up_on_available: Option<RawScheduledCore>,
	occupied_since: u32,
	time_out_at: u32,
	next_up_on_time_out: Option<RawScheduledCore>,
	availability: BitVec<u8, Lsb0>,
	group_responsible: u32,
	candidate_hash: [u8; 32],
	candidate_descriptor: [u8; CANDIDATE_DESCRIPTOR_SIZE],
}

/// One element of the `ParachainHost_availability_cores` result, keyed by the runtime's own variant
/// indices. Payloads are decoded through their SCALE shapes so the cursor advances; only the variant
/// is kept.
#[derive(Decode)]
#[allow(dead_code)] // payloads are decoded to advance the cursor, then discarded; only the tag is read
enum RawCoreState {
	#[codec(index = 0)]
	Occupied(Box<RawOccupiedCore>),
	#[codec(index = 1)]
	Scheduled(RawScheduledCore),
	#[codec(index = 2)]
	Free,
}

/// Decodes the SCALE-encoded result of the `ParachainHost_availability_cores` runtime call into the
/// per-core states the tools track, preserving order (cores are addressed by index). Codec drives
/// the traversal and `decode_all` fails loud on trailing bytes or an unknown variant.
pub fn decode_availability_cores(bytes: &[u8]) -> Result<Vec<CoreOccupied>> {
	let raw = Vec::<RawCoreState>::decode_all(&mut &bytes[..])
		.map_err(|e| eyre!("availability_cores: cannot decode: {e}"))?;

	Ok(raw
		.into_iter()
		.map(|core| match core {
			RawCoreState::Occupied(_) => CoreOccupied::Occupied,
			RawCoreState::Scheduled(_) => CoreOccupied::Scheduled,
			RawCoreState::Free => CoreOccupied::Free,
		})
		.collect())
}

/// Decodes the SCALE-encoded result of the `ParachainHost_claim_queue` runtime call. The runtime
/// returns `BTreeMap<CoreIndex, VecDeque<Id>>`, whose wire format — a compact entry count followed by
/// key-sorted `(u32, Vec<u32>)` pairs — matches [`ClaimQueue`] directly, so codec decodes it whole.
/// `decode_all` fails loud on trailing bytes. Order follows the map's key order (by core index).
pub fn decode_claim_queue(bytes: &[u8]) -> Result<ClaimQueue> {
	Vec::<(u32, Vec<u32>)>::decode_all(&mut &bytes[..]).map_err(|e| eyre!("claim_queue: cannot decode: {e}"))
}

/// Decodes the SCALE-encoded result of the `ParachainHost_validator_groups` runtime call. The call
/// returns `(Vec<Vec<ValidatorIndex>>, GroupRotationInfo)`; only the groups are kept, and each
/// `ValidatorIndex` / `GroupRotationInfo` field is a transparent `u32`. `decode_all` drives the
/// traversal and fails loud on trailing bytes. Group order is preserved (groups are indexed).
pub fn decode_validator_groups(bytes: &[u8]) -> Result<Vec<Vec<u32>>> {
	// `GroupRotationInfo` is `(session_start_block, group_rotation_frequency, now)`, all `u32`.
	let (groups, _rotation) = <(Vec<Vec<u32>>, (u32, u32, u32))>::decode_all(&mut &bytes[..])
		.map_err(|e| eyre!("validator_groups: cannot decode: {e}"))?;
	Ok(groups)
}

/// Decodes the SCALE-encoded result of the `ParachainHost_session_index_for_child` runtime call: a
/// bare `SessionIndex` (`u32`). `decode_all` fails loud on trailing bytes.
pub fn decode_session_index(bytes: &[u8]) -> Result<u32> {
	u32::decode_all(&mut &bytes[..]).map_err(|e| eyre!("session_index: cannot decode: {e}"))
}

/// Builds the key prefix shared by every entry of a storage item: `twox_128(pallet) ++
/// twox_128(storage)`. For a `StorageValue` this is the whole key.
fn storage_prefix(pallet: &[u8], storage: &[u8]) -> Vec<u8> {
	let mut key = Vec::with_capacity(32);
	key.extend_from_slice(&twox_128(pallet));
	key.extend_from_slice(&twox_128(storage));
	key
}

/// Builds the storage key for `ParaSessionInfo::AccountKeys[session_index]`. The map uses the
/// `Identity` hasher (the session index is sequential, not attacker-controlled), so the key is the
/// SCALE-encoded index appended raw to the `twox_128` pallet/storage prefix — no per-key hash.
pub fn para_session_account_keys_key(session_index: u32) -> Vec<u8> {
	let mut key = storage_prefix(b"ParaSessionInfo", b"AccountKeys");
	key.extend_from_slice(&session_index.encode());
	key
}

/// Decodes the value stored at `ParaSessionInfo::AccountKeys[session_index]`: the session's validator
/// stash accounts (`Vec<AccountId32>`), indexed by validator index. `decode_all` fails loud on
/// trailing bytes.
pub fn decode_account_keys(bytes: &[u8]) -> Result<Vec<AccountId32>> {
	Vec::<AccountId32>::decode_all(&mut &bytes[..]).map_err(|e| eyre!("account_keys: cannot decode: {e}"))
}

/// The fields of the `BabeApi_current_epoch` result the tools use: the epoch `randomness` and the
/// `(authority public key, weight)` list. `epoch_index`, `start_slot` and `duration` precede them and
/// are skipped; `config` (and anything appended later) trails `randomness` and is ignored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedBabeEpoch {
	pub authorities: Vec<([u8; 32], u64)>,
	pub randomness: [u8; 32],
}

/// Babe's `Epoch` decoded only as far as the fields the tools use; the leading three fields are
/// decoded to advance the cursor.
#[derive(Decode)]
#[allow(dead_code)]
struct RawBabeEpoch {
	epoch_index: u64,
	start_slot: u64,
	duration: u64,
	authorities: Vec<([u8; 32], u64)>,
	randomness: [u8; 32],
}

/// Decodes the SCALE-encoded result of the `BabeApi_current_epoch` runtime call. `Epoch` is
/// `epoch_index ++ start_slot ++ duration ++ authorities ++ randomness ++ config`; we read positionally
/// through `randomness` (plain `decode`, not `decode_all`) and ignore the trailing `config`, so fields
/// appended in an upgrade are tolerated. Fails loud if the bytes are too short for the fields we read.
pub fn decode_babe_epoch(bytes: &[u8]) -> Result<DecodedBabeEpoch> {
	let raw = RawBabeEpoch::decode(&mut &bytes[..]).map_err(|e| eyre!("babe epoch: cannot decode: {e}"))?;
	Ok(DecodedBabeEpoch { authorities: raw.authorities, randomness: raw.randomness })
}

/// Builds the storage key for the `Babe::CurrentSlot` value. It is a `StorageValue`, so the key is the
/// bare `twox_128` pallet/storage prefix with no per-key hash.
pub fn babe_current_slot_key() -> Vec<u8> {
	storage_prefix(b"Babe", b"CurrentSlot")
}

/// Decodes the `Slot` (`u64`) stored at `Babe::CurrentSlot`. `decode_all` fails loud on trailing bytes.
pub fn decode_slot(bytes: &[u8]) -> Result<u64> {
	u64::decode_all(&mut &bytes[..]).map_err(|e| eyre!("slot: cannot decode: {e}"))
}

/// Engine id of Aura digest items.
const AURA_ENGINE_ID: [u8; 4] = *b"aura";
/// Index of `AuthoritiesChange` in the Aura `ConsensusLog`.
const AURA_AUTHORITIES_CHANGE: u8 = 1;

/// Decodes parachain head data as a Cumulus header and returns it with its Aura slot. Returns `None`
/// for custom head data or headers without an Aura slot.
pub fn decode_aura_head(head_data: &[u8]) -> Option<(Header, u64)> {
	let header = Header::decode_all(&mut &head_data[..]).ok()?;
	let slot = aura_slot(&header)?;
	Some((header, slot))
}

/// Returns the Aura slot of a parachain header, from its pre-runtime digest.
pub fn aura_slot(header: &Header) -> Option<u64> {
	header.digest.logs.iter().find_map(|item| match item {
		DigestItem::PreRuntime(AURA_ENGINE_ID, data) => u64::decode_all(&mut &data[..]).ok(),
		_ => None,
	})
}

/// Returns whether a parachain header carries an Aura `AuthoritiesChange` consensus log.
pub fn has_aura_authorities_change(header: &Header) -> bool {
	header.digest.logs.iter().any(
		|item| matches!(item, DigestItem::Consensus(AURA_ENGINE_ID, data) if data.first() == Some(&AURA_AUTHORITIES_CHANGE)),
	)
}

/// Returns whether a header carries a runtime upgrade.
pub fn has_runtime_upgrade(header: &Header) -> bool {
	header.digest.logs.contains(&DigestItem::RuntimeEnvironmentUpdated)
}

/// Builds the storage key for the `Session::Validators` value. It is a `StorageValue`, so the key is
/// the bare `twox_128` pallet/storage prefix with no per-key hash.
pub fn session_validators_key() -> Vec<u8> {
	storage_prefix(b"Session", b"Validators")
}

/// Decodes `Session::Validators`: a vector of account ids.
pub fn decode_session_validators(bytes: &[u8]) -> Result<Vec<AccountId32>> {
	Vec::<AccountId32>::decode_all(&mut &bytes[..]).map_err(|e| eyre!("session_validators: cannot decode: {e}"))
}

/// Decodes the slot duration in ms from the `BabeApi_configuration` result. `slot_duration` is its
/// first field, and the rest is ignored.
pub fn decode_babe_slot_duration(bytes: &[u8]) -> Result<u64> {
	u64::decode(&mut &bytes[..]).map_err(|e| eyre!("babe_configuration: cannot decode: {e}"))
}

/// Decodes the `AuraApi_slot_duration` result: the slot duration in ms.
pub fn decode_aura_slot_duration(bytes: &[u8]) -> Result<u64> {
	u64::decode_all(&mut &bytes[..]).map_err(|e| eyre!("aura_slot_duration: cannot decode: {e}"))
}

/// Decodes the `TargetBlockRate_target_block_rate` result: the target blocks per relay chain slot.
pub fn decode_target_block_rate(bytes: &[u8]) -> Result<u32> {
	u32::decode_all(&mut &bytes[..]).map_err(|e| eyre!("target_block_rate: cannot decode: {e}"))
}

/// Builds the storage key for the `Timestamp::Now` value. It is a `StorageValue`, so the key is the
/// bare `twox_128` pallet/storage prefix with no per-key hash.
pub fn timestamp_now_key() -> Vec<u8> {
	storage_prefix(b"Timestamp", b"Now")
}

/// Decodes the millisecond timestamp (`u64`) stored at `Timestamp::Now`. `decode_all` fails loud on
/// trailing bytes.
pub fn decode_timestamp(bytes: &[u8]) -> Result<u64> {
	u64::decode_all(&mut &bytes[..]).map_err(|e| eyre!("timestamp: cannot decode: {e}"))
}

/// Builds a storage key for a `Twox64Concat` map entry: `twox_128(pallet) ++ twox_128(storage) ++
/// twox_64(encoded_key) ++ encoded_key`. The concatenated raw key lets the value be found and, if
/// needed, the key recovered from the storage trie.
fn twox64_concat_key(pallet: &[u8], storage: &[u8], encoded_key: &[u8]) -> Vec<u8> {
	let mut key = storage_prefix(pallet, storage);
	key.extend_from_slice(&twox_64(encoded_key));
	key.extend_from_slice(encoded_key);
	key
}

/// Storage key for `Hrmp::HrmpEgressChannelsIndex[para_id]` (a `Twox64Concat` map keyed by `ParaId`).
pub fn hrmp_egress_channels_index_key(para_id: u32) -> Vec<u8> {
	twox64_concat_key(b"Hrmp", b"HrmpEgressChannelsIndex", &para_id.encode())
}

/// Storage key for `Hrmp::HrmpChannelDigests[para_id]` (a `Twox64Concat` map keyed by `ParaId`).
pub fn hrmp_channel_digests_key(para_id: u32) -> Vec<u8> {
	twox64_concat_key(b"Hrmp", b"HrmpChannelDigests", &para_id.encode())
}

/// Storage key for `Hrmp::HrmpChannels[(sender, recipient)]` (a `Twox64Concat` map keyed by
/// `HrmpChannelId`, which encodes as `sender ++ recipient`).
pub fn hrmp_channels_key(sender: u32, recipient: u32) -> Vec<u8> {
	twox64_concat_key(b"Hrmp", b"HrmpChannels", &(sender, recipient).encode())
}

/// Decodes a `Vec<ParaId>` (each `ParaId` a transparent `u32`), as stored at
/// `HrmpEgressChannelsIndex`. `decode_all` fails loud on trailing bytes.
pub fn decode_para_ids(bytes: &[u8]) -> Result<Vec<u32>> {
	Vec::<u32>::decode_all(&mut &bytes[..]).map_err(|e| eyre!("para_ids: cannot decode: {e}"))
}

/// Decodes `HrmpChannelDigests` values: `Vec<(BlockNumber, Vec<ParaId>)>`, all transparent `u32`s.
/// `decode_all` fails loud on trailing bytes.
pub fn decode_hrmp_channel_digests(bytes: &[u8]) -> Result<Vec<(u32, Vec<u32>)>> {
	Vec::<(u32, Vec<u32>)>::decode_all(&mut &bytes[..]).map_err(|e| eyre!("hrmp_channel_digests: cannot decode: {e}"))
}

/// `SessionKeys` decoded only to advance the cursor and pull out `authority_discovery` (the one key
/// the tools read). The order matches the runtime's `impl_opaque_keys!`: five sr25519/ed25519 keys
/// (`[u8; 32]`) followed by the ECDSA `beefy` key (`[u8; 33]`), 193 bytes total. Pinning each length
/// makes a resized or reordered key set fail to decode rather than silently shift the field.
#[derive(Decode)]
#[allow(dead_code)] // only `authority_discovery` is read; the rest advance the cursor
struct RawSessionKeys {
	grandpa: [u8; 32],
	babe: [u8; 32],
	para_validator: [u8; 32],
	para_assignment: [u8; 32],
	authority_discovery: [u8; 32],
	beefy: [u8; 33],
}

/// Builds the storage key for the `Session::QueuedKeys` value (a `StorageValue`, so the key is the
/// bare `twox_128` pallet/storage prefix with no per-key hash).
pub fn queued_keys_key() -> Vec<u8> {
	storage_prefix(b"Session", b"QueuedKeys")
}

/// Decodes `Session::QueuedKeys` (`Vec<(ValidatorId, SessionKeys)>`) into `(account,
/// authority_discovery key)` per validator — the projection the tools consume. `decode_all` fails
/// loud on trailing bytes, and the fixed `SessionKeys` layout means a wrong key set desyncs the
/// vector and is caught rather than yielding a shifted key.
pub fn decode_queued_authority_discovery_keys(bytes: &[u8]) -> Result<Vec<(AccountId32, [u8; 32])>> {
	let raw = Vec::<(AccountId32, RawSessionKeys)>::decode_all(&mut &bytes[..])
		.map_err(|e| eyre!("queued_keys: cannot decode: {e}"))?;
	Ok(raw
		.into_iter()
		.map(|(account, keys)| (account, keys.authority_discovery))
		.collect())
}

/// Builds the storage key for `Session::KeyOwner[(key_type_id, public)]`, a `Twox64Concat` map keyed
/// by `(KeyTypeId, Vec<u8>)` — the id encodes as its four raw bytes, the key as compact-length-prefixed
/// bytes.
pub fn session_key_owner_key(key_type_id: [u8; 4], public: &[u8]) -> Vec<u8> {
	twox64_concat_key(b"Session", b"KeyOwner", &(key_type_id, public.to_vec()).encode())
}

/// Decodes a single `AccountId32` value (a transparent `[u8; 32]`). `decode_all` fails loud on
/// trailing bytes.
pub fn decode_account_id(bytes: &[u8]) -> Result<AccountId32> {
	AccountId32::decode_all(&mut &bytes[..]).map_err(|e| eyre!("account_id: cannot decode: {e}"))
}

/// Decodes an `HrmpChannel` value. `SubxtHrmpChannel` mirrors the runtime struct field-for-field
/// (`max_capacity ++ max_total_size ++ max_message_size ++ msg_count ++ total_size ++ mqc_head ++
/// sender_deposit ++ recipient_deposit`), so codec decodes it directly; `decode_all` fails loud on
/// trailing bytes.
pub fn decode_hrmp_channel(bytes: &[u8]) -> Result<SubxtHrmpChannel> {
	SubxtHrmpChannel::decode_all(&mut &bytes[..]).map_err(|e| eyre!("hrmp_channel: cannot decode: {e}"))
}

/// Wire form of a `DisputeStatementSet`: `CandidateHash ++ SessionIndex ++ Vec<(DisputeStatement,
/// ValidatorIndex, ValidatorSignature)>`.
#[derive(Decode)]
struct RawDisputeStatementSet {
	candidate_hash: H256,
	session: u32,
	statements: Vec<(DisputeStatement, ValidatorIndex, [u8; 64])>,
}

/// `CandidateCommitments`, decoded only to advance past it.
#[derive(Decode)]
struct RawCommitments {
	_upward_messages: Vec<Vec<u8>>,
	/// `OutboundHrmpMessage`: recipient para id and payload.
	_horizontal_messages: Vec<(u32, Vec<u8>)>,
	_new_validation_code: Option<Vec<u8>>,
	_head_data: Vec<u8>,
	_processed_downward_messages: u32,
	_hrmp_watermark: u32,
}

/// `ValidityAttestation`: both variants carry a 64-byte signature, never read.
#[derive(Decode)]
#[allow(dead_code)]
enum RawValidityAttestation {
	#[codec(index = 1)]
	Implicit([u8; 64]),
	#[codec(index = 2)]
	Explicit([u8; 64]),
}

/// `BackedCandidate`, decoded only to advance past it: the descriptor is a fixed-size window (see
/// [`CANDIDATE_DESCRIPTOR_SIZE`]), followed by commitments, validity votes and the validator bitvec.
#[derive(Decode)]
struct RawBackedCandidate {
	_descriptor: [u8; CANDIDATE_DESCRIPTOR_SIZE],
	_commitments: RawCommitments,
	_validity_votes: Vec<RawValidityAttestation>,
	_validator_indices: BitVec<u8, Lsb0>,
}

/// Decodes a `ParaInherent` extrinsic, given its raw bytes as returned by
/// `chain_getBlock` (index #1 of the block). The extrinsic envelope is stripped: the opaque-extrinsic
/// length prefix, the version/type byte (which must be an unsigned inherent, so no signature
/// follows), and the two pallet/call index bytes, then `ParachainsInherentData` is walked in order:
/// `bitfields` (kept), `backed_candidates` (skipped), `disputes` (kept), `parent_header` (skipped). The
/// header closes the body, so requiring nothing after it anchors every section read before it.
pub fn decode_parainherent(extrinsic: &[u8]) -> Result<InherentData> {
	let mut input = extrinsic;
	// Opaque-extrinsic length prefix, which must cover exactly the rest of the bytes.
	let len = Compact::<u32>::decode(&mut input)
		.map_err(|e| eyre!("parainherent: cannot decode length prefix: {e}"))?
		.0 as usize;
	if len != input.len() {
		return Err(eyre!("parainherent: length prefix is {len} but {} bytes follow", input.len()));
	}
	// Extrinsic version/type byte: the top two bits are the type, `0b00` = bare (unsigned). An inherent
	// is always bare, so there is no signature to skip.
	let version = u8::decode(&mut input).map_err(|e| eyre!("parainherent: cannot read version byte: {e}"))?;
	if version >> 6 != 0 {
		return Err(eyre!("parainherent: expected a bare inherent, got extrinsic type byte {version:#04x}"));
	}
	// `ParaInherent::enter` pallet + call index, trusted from the fixed extrinsic position (#1).
	u8::decode(&mut input).map_err(|e| eyre!("parainherent: cannot read pallet index: {e}"))?;
	u8::decode(&mut input).map_err(|e| eyre!("parainherent: cannot read call index: {e}"))?;

	let count = Compact::<u32>::decode(&mut input)
		.map_err(|e| eyre!("parainherent: cannot decode bitfields length: {e}"))?
		.0;
	let mut bitfields = Vec::with_capacity(count as usize);
	for i in 0..count {
		bitfields.push(
			AvailabilityBitfield::decode(&mut input)
				.map_err(|e| eyre!("parainherent: cannot read bitfield {i} payload: {e}"))?,
		);
		u32::decode(&mut input).map_err(|e| eyre!("parainherent: cannot read bitfield {i} validator index: {e}"))?;
		<[u8; 64]>::decode(&mut input).map_err(|e| eyre!("parainherent: cannot read bitfield {i} signature: {e}"))?;
	}

	Vec::<RawBackedCandidate>::decode(&mut input)
		.map_err(|e| eyre!("parainherent: cannot skip backed candidates: {e}"))?;

	let disputes = Vec::<RawDisputeStatementSet>::decode(&mut input)
		.map_err(|e| eyre!("parainherent: cannot decode disputes: {e}"))?
		.into_iter()
		.map(|set| DisputeStatementSet {
			candidate_hash: set.candidate_hash,
			session: set.session,
			statements: set
				.statements
				.into_iter()
				.map(|(statement, index, _signature)| (statement, index))
				.collect(),
		})
		.collect();

	Header::decode(&mut input).map_err(|e| eyre!("parainherent: cannot skip parent header: {e}"))?;
	if !input.is_empty() {
		return Err(eyre!("parainherent: {} trailing bytes after parent header", input.len()));
	}

	Ok(InherentData { bitfields, disputes })
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::types::blake2_256_hash;
	use parity_scale_codec::Compact;

	// Builds one SCALE-encoded `CandidateEvent` with the given variant, para id, relay parent and
	// core index, mirroring `(CandidateReceipt, HeadData, CoreIndex[, GroupIndex])`.
	fn encode_event(variant: u8, para_id: u32, relay_parent: [u8; 32], core_idx: u32) -> (Vec<u8>, [u8; 324]) {
		let mut receipt = [0u8; CANDIDATE_RECEIPT_SIZE];
		receipt[..4].copy_from_slice(&para_id.to_le_bytes());
		receipt[4..36].copy_from_slice(&relay_parent);

		let mut bytes = vec![variant];
		bytes.extend_from_slice(&receipt);
		bytes.extend(vec![1u8, 2, 3].encode()); // HeadData
		bytes.extend(core_idx.encode());
		if variant != 2 {
			bytes.extend(42u32.encode()); // GroupIndex, absent for TimedOut
		}
		(bytes, receipt)
	}

	#[test]
	fn decodes_leading_fields_and_hashes_the_receipt_window() {
		let (backed, receipt0) = encode_event(0, 1000, [0xAB; 32], 5);
		let (timed_out, receipt1) = encode_event(2, 2000, [0xCD; 32], 9);

		let mut blob = Compact(2u32).encode();
		blob.extend(backed);
		blob.extend(timed_out);

		let events = decode_candidate_events(&blob).unwrap();
		assert_eq!(events.len(), 2);

		assert_eq!(events[0].parachain_id, 1000);
		assert_eq!(events[0].relay_parent, H256::from([0xAB; 32]));
		assert_eq!(events[0].core_idx, 5);
		assert_eq!(events[0].event_type, SubxtCandidateEventType::Backed);
		assert_eq!(events[0].candidate_hash, blake2_256_hash(&receipt0));
		assert_eq!(events[0].head_data, vec![1, 2, 3]);

		assert_eq!(events[1].parachain_id, 2000);
		assert_eq!(events[1].core_idx, 9);
		assert_eq!(events[1].event_type, SubxtCandidateEventType::TimedOut);
		assert_eq!(events[1].candidate_hash, blake2_256_hash(&receipt1));
		assert_eq!(events[1].head_data, vec![1, 2, 3]);
	}

	#[test]
	fn decodes_aura_slot_from_head_data() {
		let mut header = Header {
			parent_hash: H256::zero(),
			number: 7,
			state_root: H256::zero(),
			extrinsics_root: H256::zero(),
			digest: crate::types::Digest {
				logs: vec![
					DigestItem::PreRuntime(*b"aura", 123_456u64.encode()),
					DigestItem::Seal(*b"aura", vec![0; 64]),
				],
			},
		};
		assert_eq!(decode_aura_head(&header.encode()), Some((header.clone(), 123_456)));
		assert!(!has_aura_authorities_change(&header));
		assert!(!has_runtime_upgrade(&header));
		// Custom head data and headers without an Aura slot are skipped
		assert_eq!(decode_aura_head(&[1, 2, 3]), None);
		header.digest.logs.remove(0);
		assert_eq!(decode_aura_head(&header.encode()), None);
	}

	#[test]
	fn finds_aura_authorities_change_and_runtime_upgrade() {
		let mut header = Header {
			parent_hash: H256::zero(),
			number: 7,
			state_root: H256::zero(),
			extrinsics_root: H256::zero(),
			digest: crate::types::Digest { logs: vec![DigestItem::RuntimeEnvironmentUpdated] },
		};
		assert!(has_runtime_upgrade(&header));
		// `OnDisabled(3)` is not a change of the set
		header.digest.logs = vec![DigestItem::Consensus(*b"aura", (2u8, 3u32).encode())];
		assert!(!has_aura_authorities_change(&header));
		header.digest.logs = vec![DigestItem::Consensus(*b"aura", (1u8, vec![[1u8; 32]]).encode())];
		assert!(has_aura_authorities_change(&header));
		header.digest.logs = vec![DigestItem::Consensus(*b"BABE", (1u8, vec![[1u8; 32]]).encode())];
		assert!(!has_aura_authorities_change(&header));
	}

	#[test]
	fn decodes_babe_slot_duration() {
		// slot_duration, epoch_length, c, then fields the decoder ignores
		let bytes = (6000u64, 2400u64, (1u64, 4u64), Vec::<([u8; 32], u64)>::new()).encode();
		assert_eq!(decode_babe_slot_duration(&bytes).unwrap(), 6000);
		assert!(decode_babe_slot_duration(&[1, 2]).is_err());
	}

	#[test]
	fn rejects_trailing_bytes() {
		let (backed, _) = encode_event(0, 1, [0; 32], 0);
		let mut blob = Compact(1u32).encode();
		blob.extend(backed);
		blob.push(0xFF); // one byte too many
		assert!(decode_candidate_events(&blob).is_err());
	}

	#[test]
	fn rejects_truncated_receipt() {
		let mut blob = Compact(1u32).encode();
		blob.push(0); // variant, then nothing
		assert!(decode_candidate_events(&blob).is_err());
	}

	#[test]
	fn rejects_unknown_variant() {
		let (mut bogus, _) = encode_event(0, 1, [0; 32], 0);
		bogus[0] = 7; // unknown CandidateEvent variant
		let mut blob = Compact(1u32).encode();
		blob.extend(bogus);
		assert!(decode_candidate_events(&blob).is_err());
	}

	// SCALE-encodes a `BitVec<u8, Lsb0>` over the given set-bit indices: compact bit count then the
	// packed bytes, least-significant bit first.
	fn encode_bitset(set_indices: &[u32], bit_len: usize) -> Vec<u8> {
		let byte_len = bit_len.div_ceil(8);
		let mut bytes = vec![0u8; byte_len];
		for &i in set_indices {
			bytes[i as usize / 8] |= 1 << (i as usize % 8);
		}
		let mut out = Compact(bit_len as u32).encode();
		out.extend(bytes);
		out
	}

	// Encodes one `(SessionIndex, CandidateHash, DisputeState)` element.
	fn encode_dispute(
		session: u32,
		candidate_hash: [u8; 32],
		validators_for: &[u32],
		validators_against: &[u32],
		bit_len: usize,
		start: u32,
		concluded_at: Option<u32>,
	) -> Vec<u8> {
		let mut out = session.encode();
		out.extend(candidate_hash);
		out.extend(encode_bitset(validators_for, bit_len));
		out.extend(encode_bitset(validators_against, bit_len));
		out.extend(start.encode());
		out.extend(concluded_at.encode());
		out
	}

	#[test]
	fn decodes_disputes_positionally() {
		let ongoing = encode_dispute(100, [0xAA; 32], &[0, 2, 5], &[1], 8, 42, None);
		let concluded = encode_dispute(101, [0xBB; 32], &[3], &[0, 1, 2, 4], 8, 40, Some(50));

		let mut blob = Compact(2u32).encode();
		blob.extend(ongoing);
		blob.extend(concluded);

		let disputes = decode_disputes(&blob).unwrap();
		assert_eq!(disputes.len(), 2);

		assert_eq!(disputes[0].session, 100);
		assert_eq!(disputes[0].candidate_hash, H256::from([0xAA; 32]));
		assert_eq!(disputes[0].validators_for, vec![0, 2, 5]);
		assert_eq!(disputes[0].validators_against, vec![1]);
		assert_eq!(disputes[0].validator_count, 8);
		assert_eq!(disputes[0].start, 42);
		assert_eq!(disputes[0].concluded_at, None);

		assert_eq!(disputes[1].session, 101);
		assert_eq!(disputes[1].candidate_hash, H256::from([0xBB; 32]));
		assert_eq!(disputes[1].validators_against, vec![0, 1, 2, 4]);
		assert_eq!(disputes[1].concluded_at, Some(50));
	}

	#[test]
	fn decodes_empty_disputes() {
		let blob = Compact(0u32).encode();
		assert!(decode_disputes(&blob).unwrap().is_empty());
	}

	#[test]
	fn rejects_disputes_trailing_bytes() {
		let mut blob = Compact(1u32).encode();
		blob.extend(encode_dispute(1, [0; 32], &[0], &[], 8, 1, None));
		blob.push(0xFF); // one byte too many
		assert!(decode_disputes(&blob).is_err());
	}

	#[test]
	fn rejects_disputes_truncated_bitset() {
		let mut blob = Compact(1u32).encode();
		blob.extend(1u32.encode()); // session
		blob.extend([0u8; 32]); // candidate_hash
		blob.extend(Compact(64u32).encode()); // claims 64 bits, but no payload bytes follow
		assert!(decode_disputes(&blob).is_err());
	}

	#[test]
	fn rejects_disputes_bitset_length_mismatch() {
		let mut out = 1u32.encode();
		out.extend([0u8; 32]);
		out.extend(encode_bitset(&[0], 8));
		out.extend(encode_bitset(&[1], 16));
		out.extend(1u32.encode());
		out.extend(None::<u32>.encode());
		let mut blob = Compact(1u32).encode();
		blob.extend(out);
		assert!(decode_disputes(&blob).is_err());
	}

	#[test]
	fn supermajority_threshold_values() {
		let thresholds: Vec<u32> = [0, 1, 2, 3, 4, 6, 9, 10, 100]
			.into_iter()
			.map(supermajority_threshold)
			.collect();
		assert_eq!(thresholds, vec![0, 1, 2, 3, 3, 5, 7, 7, 67]);
	}

	fn tallied(validator_count: u32, votes_for: u32, votes_against: u32) -> DecodedDispute {
		DecodedDispute {
			session: 1,
			candidate_hash: H256::zero(),
			validators_for: (0..votes_for).collect(),
			validators_against: (0..votes_against).collect(),
			validator_count,
			start: 1,
			concluded_at: None,
		}
	}

	#[test]
	fn concludes_at_the_supermajority_threshold() {
		// 9 validators need 7 votes.
		let below = tallied(9, 6, 6);
		assert!(!below.concluded_for() && !below.concluded_against());
		let valid = tallied(9, 7, 2);
		assert!(valid.concluded_for() && !valid.concluded_against());
		let invalid = tallied(9, 2, 7);
		assert!(!invalid.concluded_for() && invalid.concluded_against());
		let both = tallied(9, 7, 7);
		assert!(both.concluded_for() && both.concluded_against());
	}

	#[test]
	fn empty_validator_set_concludes_nothing() {
		let empty = tallied(0, 0, 0);
		assert!(!empty.concluded_for() && !empty.concluded_against());
	}

	// Encodes a `ScheduledCore { para_id, collator: None }`.
	fn encode_scheduled_core(para_id: u32) -> Vec<u8> {
		let mut bytes = para_id.encode();
		bytes.push(0x00); // collator: None
		bytes
	}

	// Encodes an `OccupiedCore` with the given availability bit count, exercising the `availability` bitfield.
	fn encode_occupied_core(availability_bits: u32) -> Vec<u8> {
		let mut bytes = vec![0x00]; // next_up_on_available: None
		bytes.extend(10u32.encode()); // occupied_since
		bytes.extend(20u32.encode()); // time_out_at
		bytes.push(0x00); // next_up_on_time_out: None
		bytes.extend(Compact(availability_bits).encode());
		bytes.extend(vec![0xFFu8; (availability_bits as usize).div_ceil(8)]); // availability payload
		bytes.extend(7u32.encode()); // group_responsible
		bytes.extend([0xAAu8; 32]); // candidate_hash
		bytes.extend([0xBBu8; CANDIDATE_DESCRIPTOR_SIZE]); // candidate_descriptor
		bytes
	}

	#[test]
	fn decodes_core_states_in_order() {
		let mut blob = Compact(4u32).encode();
		blob.push(2); // Free
		blob.push(1);
		blob.extend(encode_scheduled_core(1000)); // Scheduled
		blob.push(0);
		blob.extend(encode_occupied_core(0)); // Occupied, empty availability
		blob.push(0);
		blob.extend(encode_occupied_core(20)); // Occupied, 20-bit availability (3 bytes)

		let cores = decode_availability_cores(&blob).unwrap();
		assert_eq!(
			cores,
			vec![CoreOccupied::Free, CoreOccupied::Scheduled, CoreOccupied::Occupied, CoreOccupied::Occupied]
		);
	}

	#[test]
	fn rejects_core_states_trailing_bytes() {
		let mut blob = Compact(1u32).encode();
		blob.push(2); // Free
		blob.push(0xFF); // one byte too many
		assert!(decode_availability_cores(&blob).is_err());
	}

	#[test]
	fn rejects_core_states_unknown_variant() {
		let mut blob = Compact(1u32).encode();
		blob.push(3); // unknown CoreState variant
		assert!(decode_availability_cores(&blob).is_err());
	}

	#[test]
	fn rejects_core_states_truncated_occupied_core() {
		let mut blob = Compact(1u32).encode();
		blob.push(0); // Occupied variant, then a truncated payload
		blob.push(0x00); // next_up_on_available: None, nothing after
		assert!(decode_availability_cores(&blob).is_err());
	}

	#[test]
	fn decodes_claim_queue() {
		// BTreeMap<CoreIndex, VecDeque<Id>> wire format: compact entry count then sorted pairs.
		let queue: Vec<(u32, Vec<u32>)> = vec![(0, vec![2004, 2000]), (1, vec![]), (2, vec![3369])];
		let blob = queue.encode();
		assert_eq!(decode_claim_queue(&blob).unwrap(), queue);
	}

	#[test]
	fn decodes_empty_claim_queue() {
		let blob = Compact(0u32).encode();
		assert!(decode_claim_queue(&blob).unwrap().is_empty());
	}

	#[test]
	fn rejects_claim_queue_trailing_bytes() {
		let mut blob = vec![(0u32, vec![1u32])].encode();
		blob.push(0xFF); // one byte too many
		assert!(decode_claim_queue(&blob).is_err());
	}

	#[test]
	fn decodes_validator_groups_and_drops_rotation_info() {
		let groups: Vec<Vec<u32>> = vec![vec![0, 1, 2], vec![3, 4], vec![]];
		let rotation = (100u32, 10u32, 105u32); // GroupRotationInfo
		let blob = (groups.clone(), rotation).encode();
		assert_eq!(decode_validator_groups(&blob).unwrap(), groups);
	}

	#[test]
	fn rejects_validator_groups_missing_rotation_info() {
		let blob = vec![vec![0u32, 1]].encode(); // groups only, no GroupRotationInfo tuple
		assert!(decode_validator_groups(&blob).is_err());
	}

	#[test]
	fn rejects_validator_groups_trailing_bytes() {
		let mut blob = (vec![vec![0u32]], (1u32, 2u32, 3u32)).encode();
		blob.push(0xFF); // one byte too many
		assert!(decode_validator_groups(&blob).is_err());
	}

	#[test]
	fn decodes_session_index() {
		assert_eq!(decode_session_index(&13391u32.encode()).unwrap(), 13391);
	}

	#[test]
	fn rejects_session_index_trailing_bytes() {
		let mut blob = 1u32.encode();
		blob.push(0xFF);
		assert!(decode_session_index(&blob).is_err());
	}

	#[test]
	fn builds_identity_account_keys_key() {
		let key = para_session_account_keys_key(13391);
		assert_eq!(key.len(), 36); // 16 (pallet) + 16 (storage) + 4 (raw u32 index, Identity hasher)
		assert_eq!(&key[..16], &twox_128(b"ParaSessionInfo"));
		assert_eq!(&key[16..32], &twox_128(b"AccountKeys"));
		assert_eq!(&key[32..], &13391u32.encode());
	}

	#[test]
	fn decodes_account_keys() {
		let accounts = vec![AccountId32::from([1u8; 32]), AccountId32::from([2u8; 32]), AccountId32::from([3u8; 32])];
		assert_eq!(decode_account_keys(&accounts.encode()).unwrap(), accounts);
	}

	#[test]
	fn rejects_account_keys_trailing_bytes() {
		let mut blob = vec![AccountId32::from([0u8; 32])].encode();
		blob.push(0xFF);
		assert!(decode_account_keys(&blob).is_err());
	}

	// Encodes a Babe `Epoch` with the given authorities and randomness, including the trailing config.
	fn encode_babe_epoch(authorities: &[([u8; 32], u64)], randomness: [u8; 32]) -> Vec<u8> {
		let mut bytes = 5u64.encode(); // epoch_index
		bytes.extend(100u64.encode()); // start_slot
		bytes.extend(600u64.encode()); // duration
		bytes.extend(authorities.to_vec().encode());
		bytes.extend(randomness);
		bytes.extend((1u64, 4u64).encode()); // config.c
		bytes.push(0u8); // config.allowed_slots
		bytes
	}

	#[test]
	fn decodes_babe_epoch_and_ignores_trailing_config() {
		let authorities = vec![([0xAAu8; 32], 1u64), ([0xBBu8; 32], 1u64)];
		let randomness = [0xCDu8; 32];
		let blob = encode_babe_epoch(&authorities, randomness);

		let epoch = decode_babe_epoch(&blob).unwrap();
		assert_eq!(epoch.authorities, authorities);
		assert_eq!(epoch.randomness, randomness);
	}

	#[test]
	fn rejects_babe_epoch_truncated_before_randomness() {
		let mut blob = 5u64.encode(); // epoch_index
		blob.extend(100u64.encode()); // start_slot
		blob.extend(600u64.encode()); // duration
		blob.extend(vec![([0u8; 32], 1u64)].encode()); // authorities, then no randomness
		assert!(decode_babe_epoch(&blob).is_err());
	}

	#[test]
	fn builds_babe_current_slot_key() {
		let key = babe_current_slot_key();
		assert_eq!(key.len(), 32);
		assert_eq!(&key[..16], &twox_128(b"Babe"));
		assert_eq!(&key[16..], &twox_128(b"CurrentSlot"));
	}

	#[test]
	fn decodes_slot() {
		assert_eq!(decode_slot(&123456789u64.encode()).unwrap(), 123456789);
	}

	#[test]
	fn rejects_slot_trailing_bytes() {
		let mut blob = 1u64.encode();
		blob.push(0xFF);
		assert!(decode_slot(&blob).is_err());
	}

	#[test]
	fn builds_timestamp_now_key() {
		let key = timestamp_now_key();
		assert_eq!(key.len(), 32);
		assert_eq!(&key[..16], &twox_128(b"Timestamp"));
		assert_eq!(&key[16..], &twox_128(b"Now"));
	}

	#[test]
	fn decodes_timestamp() {
		assert_eq!(decode_timestamp(&1_700_000_000_000u64.encode()).unwrap(), 1_700_000_000_000);
	}

	#[test]
	fn rejects_timestamp_trailing_bytes() {
		let mut blob = 1u64.encode();
		blob.push(0xFF);
		assert!(decode_timestamp(&blob).is_err());
	}

	#[test]
	fn builds_twox64_concat_hrmp_keys() {
		// ParaId-keyed map: prefix + twox_64(index) + raw index.
		let key = hrmp_egress_channels_index_key(2004);
		assert_eq!(key.len(), 16 + 16 + 8 + 4);
		assert_eq!(&key[..16], &twox_128(b"Hrmp"));
		assert_eq!(&key[16..32], &twox_128(b"HrmpEgressChannelsIndex"));
		assert_eq!(&key[32..40], &twox_64(&2004u32.encode()));
		assert_eq!(&key[40..], &2004u32.encode());

		// HrmpChannelId-keyed map: the key encodes as sender ++ recipient (8 bytes).
		let channel_key = hrmp_channels_key(2004, 2000);
		let id = (2004u32, 2000u32).encode();
		assert_eq!(channel_key.len(), 16 + 16 + 8 + 8);
		assert_eq!(&channel_key[16..32], &twox_128(b"HrmpChannels"));
		assert_eq!(&channel_key[32..40], &twox_64(&id));
		assert_eq!(&channel_key[40..], &id);
	}

	#[test]
	fn decodes_para_ids_and_digests() {
		let para_ids: Vec<u32> = vec![2004, 2000, 3369];
		assert_eq!(decode_para_ids(&para_ids.encode()).unwrap(), para_ids);

		let digests: Vec<(u32, Vec<u32>)> = vec![(100, vec![2004, 2000]), (105, vec![])];
		assert_eq!(decode_hrmp_channel_digests(&digests.encode()).unwrap(), digests);
	}

	#[test]
	fn decodes_hrmp_channel() {
		let channel = SubxtHrmpChannel {
			max_capacity: 8,
			max_total_size: 8192,
			max_message_size: 1024,
			msg_count: 3,
			total_size: 512,
			mqc_head: Some(H256::from([0x11; 32])),
			sender_deposit: 1_000_000_000_000,
			recipient_deposit: 2_000_000_000_000,
		};
		assert_eq!(decode_hrmp_channel(&channel.encode()).unwrap(), channel);
	}

	#[test]
	fn rejects_hrmp_channel_trailing_bytes() {
		let mut blob = SubxtHrmpChannel::default().encode();
		blob.push(0xFF);
		assert!(decode_hrmp_channel(&blob).is_err());
	}

	// Encodes one `SessionKeys` (5 × [u8;32] + beefy [u8;33] = 193 bytes) with a marked
	// authority_discovery key.
	fn encode_session_keys(authority_discovery: [u8; 32]) -> Vec<u8> {
		let mut bytes = Vec::with_capacity(193);
		bytes.extend([0x01u8; 32]); // grandpa
		bytes.extend([0x02u8; 32]); // babe
		bytes.extend([0x03u8; 32]); // para_validator
		bytes.extend([0x04u8; 32]); // para_assignment
		bytes.extend(authority_discovery);
		bytes.extend([0x06u8; 33]); // beefy (ecdsa, 33 bytes)
		bytes
	}

	#[test]
	fn builds_queued_keys_key() {
		let key = queued_keys_key();
		assert_eq!(key.len(), 32);
		assert_eq!(&key[..16], &twox_128(b"Session"));
		assert_eq!(&key[16..], &twox_128(b"QueuedKeys"));
	}

	#[test]
	fn decodes_queued_authority_discovery_keys() {
		let a0 = AccountId32::from([0xA0u8; 32]);
		let a1 = AccountId32::from([0xA1u8; 32]);
		let mut blob = Compact(2u32).encode();
		blob.extend(a0.encode());
		blob.extend(encode_session_keys([0xD0u8; 32]));
		blob.extend(a1.encode());
		blob.extend(encode_session_keys([0xD1u8; 32]));

		let decoded = decode_queued_authority_discovery_keys(&blob).unwrap();
		assert_eq!(decoded, vec![(a0, [0xD0u8; 32]), (a1, [0xD1u8; 32])]);
	}

	#[test]
	fn rejects_queued_keys_truncated_session_keys() {
		let mut blob = Compact(1u32).encode();
		blob.extend(AccountId32::from([0u8; 32]).encode());
		blob.extend([0u8; 160]); // only 5×32 bytes: missing the 33-byte beefy key
		assert!(decode_queued_authority_discovery_keys(&blob).is_err());
	}

	#[test]
	fn builds_key_owner_key() {
		let public = [0x07u8; 32];
		let key = session_key_owner_key(*b"babe", &public);
		let encoded_key = (*b"babe", public.to_vec()).encode();
		assert_eq!(&key[..16], &twox_128(b"Session"));
		assert_eq!(&key[16..32], &twox_128(b"KeyOwner"));
		assert_eq!(&key[32..40], &twox_64(&encoded_key));
		assert_eq!(&key[40..], &encoded_key[..]);
	}

	#[test]
	fn decodes_account_id() {
		let account = AccountId32::from([0x11u8; 32]);
		assert_eq!(decode_account_id(&account.encode()).unwrap(), account);
	}

	// A `BitVec<u8, Lsb0>` over the given bits.
	fn availability_bitfield(bits: &[bool]) -> AvailabilityBitfield {
		bits.iter().copied().collect()
	}

	// Wraps a `ParachainsInherentData` body (starting at `bitfields`) into a bare ParaInherent
	// extrinsic: length prefix + version byte + pallet/call index + body.
	fn wrap_parainherent(body: Vec<u8>) -> Vec<u8> {
		let mut inner = vec![0x04u8]; // bare extrinsic v4
		inner.push(60); // pallet index (ParaInherent) — value irrelevant, skipped positionally
		inner.push(0); // call index (enter)
		inner.extend(body);
		let mut out = Compact(inner.len() as u32).encode();
		out.extend(inner);
		out
	}

	use crate::types::{Digest, DigestItem, InvalidDisputeStatementKind, ValidDisputeStatementKind};

	// One `BackedCandidate` with a non-trivial commitments section and one explicit vote.
	fn backed_candidate() -> Vec<u8> {
		let mut out = vec![0xAAu8; CANDIDATE_DESCRIPTOR_SIZE];
		out.extend(vec![vec![1u8, 2], vec![]].encode()); // upward_messages
		out.extend(vec![(7u32, vec![9u8; 3])].encode()); // horizontal_messages
		out.extend(Some(vec![5u8; 4]).encode()); // new_validation_code
		out.extend(vec![6u8; 2].encode()); // head_data
		out.extend(3u32.encode()); // processed_downward_messages
		out.extend(11u32.encode()); // hrmp_watermark
		out.extend(Compact(1u32).encode()); // validity_votes
		out.push(2); // ValidityAttestation::Explicit
		out.extend([0x33u8; 64]);
		out.extend(availability_bitfield(&[true, false, true]).encode()); // validator_indices
		out
	}

	// The disputes of the test inherent: (candidate, session, statements).
	fn dispute_sets() -> Vec<DisputeStatementSet> {
		vec![
			DisputeStatementSet {
				candidate_hash: H256::from([1; 32]),
				session: 100,
				statements: vec![
					(
						DisputeStatement::Valid(ValidDisputeStatementKind::BackingSeconded(H256::from([0x0A; 32]))),
						ValidatorIndex(4),
					),
					(DisputeStatement::Invalid(InvalidDisputeStatementKind::Explicit), ValidatorIndex(8)),
				],
			},
			DisputeStatementSet {
				candidate_hash: H256::from([2; 32]),
				session: 101,
				statements: vec![(
					DisputeStatement::Valid(ValidDisputeStatementKind::ApprovalChecking),
					ValidatorIndex(1),
				)],
			},
		]
	}

	// The encoded body of a `ParachainsInherentData` with the offset where each section starts, so
	// negative tests can corrupt a known spot. Backed candidates are the hand-built bytes above so the
	// descriptor window is also exercised, and the header carries digest logs so skipping it is not a
	// fixed-size step.
	struct Sections {
		body: Vec<u8>,
		backed: usize,
		disputes: usize,
		parent_header: usize,
	}

	fn sections() -> Sections {
		let mut body = Compact(2u32).encode();
		for (bits, index) in [(&[true, false, true, true][..], 5u32), (&[false, false, true][..], 9)] {
			body.extend(availability_bitfield(bits).encode());
			body.extend(index.encode());
			body.extend([0x11u8; 64]);
		}

		let backed = body.len();
		body.extend(Compact(1u32).encode());
		body.extend(backed_candidate());

		let disputes = body.len();
		let sets = dispute_sets();
		body.extend(Compact(sets.len() as u32).encode());
		for set in sets {
			body.extend(set.candidate_hash.encode());
			body.extend(set.session.encode());
			body.extend(Compact(set.statements.len() as u32).encode());
			for (statement, index) in set.statements {
				body.extend(statement.encode());
				body.extend(index.encode());
				body.extend([0x44u8; 64]);
			}
		}

		let parent_header = body.len();
		let header = Header {
			parent_hash: H256::from([0x55; 32]),
			number: 1_000_000,
			state_root: H256::from([0x66; 32]),
			extrinsics_root: H256::from([0x77; 32]),
			digest: Digest {
				logs: vec![DigestItem::PreRuntime(*b"BABE", vec![1, 2, 3]), DigestItem::Seal(*b"BABE", vec![0x88; 64])],
			},
		};
		body.extend(header.encode());

		Sections { body, backed, disputes, parent_header }
	}

	// Decodes `body` wrapped into an extrinsic and returns the error it must fail with.
	fn decode_error(body: Vec<u8>) -> String {
		decode_parainherent(&wrap_parainherent(body)).unwrap_err().to_string()
	}

	#[test]
	fn decodes_parainherent() {
		let decoded = decode_parainherent(&wrap_parainherent(sections().body)).unwrap();

		let bitfields =
			vec![availability_bitfield(&[true, false, true, true]), availability_bitfield(&[false, false, true])];
		assert_eq!(decoded, InherentData { bitfields, disputes: dispute_sets() });
	}

	#[test]
	fn rejects_parainherent_signed_extrinsic() {
		let mut inner = vec![0x84u8]; // signed v4 (top bit set) — not a bare inherent
		inner.extend([0u8; 4]);
		let mut extrinsic = Compact(inner.len() as u32).encode();
		extrinsic.extend(inner);
		assert!(decode_parainherent(&extrinsic).is_err());
	}

	#[test]
	fn rejects_parainherent_truncated_bitfield() {
		let Sections { mut body, backed, .. } = sections();
		body.truncate(backed - 10); // cuts into the last bitfield's signature
		assert_eq!(
			decode_error(body),
			"parainherent: cannot read bitfield 1 signature: Not enough data to fill buffer"
		);
	}

	#[test]
	fn rejects_parainherent_resized_backed_candidate() {
		// A descriptor one byte short shifts everything after it, so decoding must fail loud.
		let Sections { mut body, backed, .. } = sections();
		body.remove(backed + 1); // first descriptor byte, after the candidate count
		assert!(decode_error(body).starts_with("parainherent: cannot skip backed candidates"));
	}

	#[test]
	fn rejects_parainherent_unknown_dispute_statement_variant() {
		// The first statement's `DisputeStatement` byte, after the set count, candidate hash, session
		// and statement count.
		let Sections { body, disputes, .. } = sections();
		let statement = disputes + 1 + 32 + 4 + 1;

		let mut unknown_statement = body.clone();
		unknown_statement[statement] = 2;
		assert!(decode_error(unknown_statement).starts_with("parainherent: cannot decode disputes"));

		let mut unknown_valid_kind = body;
		unknown_valid_kind[statement + 1] = 9;
		assert!(decode_error(unknown_valid_kind).starts_with("parainherent: cannot decode disputes"));
	}

	#[test]
	fn rejects_parainherent_truncated_dispute() {
		let Sections { mut body, parent_header, .. } = sections();
		body.truncate(parent_header - 10); // cuts into the last statement's signature
		assert!(decode_error(body).starts_with("parainherent: cannot decode disputes"));
	}

	#[test]
	fn rejects_parainherent_truncated_parent_header() {
		let Sections { mut body, .. } = sections();
		body.pop(); // cuts into the seal of the header's digest
		assert!(decode_error(body).starts_with("parainherent: cannot skip parent header"));
	}

	#[test]
	fn rejects_parainherent_trailing_bytes() {
		let Sections { mut body, .. } = sections();
		body.extend([0xDE, 0xAD]);
		assert_eq!(decode_error(body), "parainherent: 2 trailing bytes after parent header");
	}

	#[test]
	fn rejects_parainherent_length_mismatch() {
		let extrinsic = wrap_parainherent(sections().body);
		assert!(decode_parainherent(&extrinsic).is_ok());

		let mut padded = extrinsic.clone();
		padded.push(0);
		assert!(
			decode_parainherent(&padded)
				.unwrap_err()
				.to_string()
				.starts_with("parainherent: length prefix")
		);
		let truncated = &extrinsic[..extrinsic.len() - 1];
		assert!(
			decode_parainherent(truncated)
				.unwrap_err()
				.to_string()
				.starts_with("parainherent: length prefix")
		);
	}
}
