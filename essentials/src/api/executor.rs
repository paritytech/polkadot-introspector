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
	api::{
		api_client::{ApiClient, ApiClientMode, ClientError, HeaderStream, build_online_client},
		decode::DecodedDispute,
	},
	chain_events::CandidateEvent,
	constants::MAX_MSG_QUEUE_SIZE,
	types::{
		AccountId32, BlockNumber, ClaimQueue, CoreOccupied, H256, Header, HrmpChannel, InboundOutBoundHrmpChannels,
		InherentData, QueuedKeys, Slot, Timestamp, ValidatorIndex,
	},
	utils::{Retry, RetryOptions},
};
use color_eyre::eyre::eyre;
use log::error;
use polkadot_introspector_priority_channel::{
	Receiver as PriorityReceiver, SendError as PrioritySendError, Sender as PrioritySender, channel,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use thiserror::Error;
use tokio::sync::{
	broadcast::Sender as BroadcastSender,
	oneshot::{Sender as OneshotSender, error::RecvError as OneshotRecvError},
};

enum ExecutorMessage {
	Close,
	Rpc(OneshotSender<Response>, Request),
}

#[derive(Debug, Clone)]
pub enum Request {
	GetBlockTimestamp(H256),
	GetHead(Option<H256>),
	GetBlockNumber(Option<H256>),
	GetBlockHash(Option<BlockNumber>),
	GetCandidateEvents(H256),
	GetDisputes(H256),
	ExtractParaInherent(Option<H256>),
	GetClaimQueue(H256),
	GetOccupiedCores(H256),
	GetBackingGroups(H256),
	GetSessionIndex(H256),
	GetSessionAccountKeys(u32, Option<H256>),
	GetSessionQueuedKeys(Option<H256>),
	GetInboundOutBoundHrmpChannels(H256, Vec<u32>),
	GetSessionIndexNow,
	GetBestBlockSubscription,
	GetFinalizedBlockSubscription,
	GetChainName,
	GetBabeRandomness(H256),
	GetBabeAuthorithies(H256),
	GetBabeCurrentSlot(H256),
	GetBabeKeyOwner(H256, [u8; 32]),
}

/// Response types for APIs.
#[derive(Debug)]
enum Response {
	/// A timestamp.
	Timestamp(Timestamp),
	/// A block header.
	MaybeHead(Option<Header>),
	/// A full block.
	BlockNumber(BlockNumber),
	/// A block hash.
	MaybeBlockHash(Option<H256>),
	/// Candidate (backed/included/timed-out) events for a block.
	CandidateEvents(Vec<CandidateEvent>),
	/// Recent disputes for a block.
	Disputes(Vec<DecodedDispute>),
	/// `ParaInherent` data.
	ParaInherentData(InherentData),
	/// Claim queue for parachains.
	ClaimQueue(ClaimQueue),
	/// List of the occupied availability cores.
	OccupiedCores(Vec<CoreOccupied>),
	/// Backing validator groups.
	BackingGroups(Vec<Vec<ValidatorIndex>>),
	/// Returns a session index
	SessionIndex(u32),
	/// Session keys
	SessionAccountKeys(Option<Vec<AccountId32>>),
	/// Session queued keys.
	SessionQueuedKeys(Option<QueuedKeys>),
	/// HRMP channels for given parachain (e.g. who are sending messages to us)
	InboundOutBoundHrmpChannels(InboundOutBoundHrmpChannels),
	/// Chain subscription
	ChainSubscription(HeaderStream),
	/// Chain name
	ChainName(String),
	/// Babe randomness
	BabeRandomness([u8; 32]),
	/// Babe authorithies
	BabeAuthorithies(Vec<([u8; 32], u64)>),
	/// Babe current slot
	BabeCurrentSlot(Option<Slot>),
	/// Babe key owner
	BabeKeyOwner(Option<AccountId32>),
}

#[derive(Debug, Error)]
pub enum RequestExecutorError {
	#[error("Cannot build a RPC client for {0}")]
	ClientBuildFailed(String),
	#[error("Client for url {0} not found")]
	ClientNotFound(String),
	#[error("client error: {0}")]
	ClientError(String),
	#[error("retriable client error: {0}")]
	RetriableError(String),
	#[error("connection lost: {0}")]
	ConnectionLost(String),
	#[error("client connection timeout")]
	Timeout,
	#[error("Send failed: {0}")]
	PrioritySendError(#[from] PrioritySendError),
	#[error("Recv failed: {0}")]
	OneshotRecvError(#[from] OneshotRecvError),
	#[error("Unexpected response for request {0:?}")]
	UnexpectedResponse(Request),
}

impl From<ClientError> for RequestExecutorError {
	fn from(err: ClientError) -> Self {
		use jsonrpsee::core::ClientError as WsError;
		use subxt_rpcs::Error as RpcError;

		// A closed connection needs a reconnect; RPC errors and timeouts are retriable.
		match &err {
			ClientError::Rpc(e) => match e.as_ref() {
				RpcError::DisconnectedWillReconnect(_) => Self::ConnectionLost(err.to_string()),
				RpcError::User(_) => Self::RetriableError(err.to_string()),
				RpcError::Client(inner) => match inner.downcast_ref::<WsError>() {
					Some(WsError::Transport(_) | WsError::RestartNeeded(_)) => Self::ConnectionLost(err.to_string()),
					Some(WsError::RequestTimeout) => Self::RetriableError(err.to_string()),
					Some(_) => Self::ClientError(err.to_string()),
					// subxt-rpcs passes smoldot errors on as plain messages. Reconnecting is not
					// supported in light mode, so a dropped background task is fatal.
					None if inner.to_string().contains(LIGHT_TASK_DROPPED) => Self::ClientError(format!(
						"light client background task was dropped; reconnecting is not supported: {err}"
					)),
					None => Self::RetriableError(err.to_string()),
				},
				_ => Self::ClientError(err.to_string()),
			},
			ClientError::Other(_) => Self::ClientError(err.to_string()),
		}
	}
}

/// How subxt-rpcs reports `LightClientRpcError::BackgroundTaskDropped`.
const LIGHT_TASK_DROPPED: &str = "background task was dropped";

impl RequestExecutorError {
	pub fn should_retry(&self) -> bool {
		matches!(self, Self::RetriableError(_) | Self::ConnectionLost(_))
	}

	fn needs_reconnect(&self) -> bool {
		matches!(self, Self::ConnectionLost(_))
	}
}

struct RequestExecutorBackend {
	url: String,
	mode: ApiClientMode,
	client: ApiClient,
	retry: RetryOptions,
}

impl RequestExecutorBackend {
	async fn build(
		retry: RetryOptions,
		url: String,
		mode: ApiClientMode,
	) -> color_eyre::Result<Self, RequestExecutorError> {
		let client = build_online_client(&url, mode).await.map_err(|err| {
			error!("[{}] RpcClient error: {:?}", url, err);
			RequestExecutorError::ClientBuildFailed(url.clone())
		})?;

		Ok(RequestExecutorBackend { url, mode, client, retry })
	}

	/// On failure the old client is kept and the next retry tries again.
	async fn reconnect(&mut self) {
		match build_online_client(&self.url, self.mode).await {
			Ok(client) => self.client = client,
			Err(err) => error!("[{}] Reconnect failed: {:?}", self.url, err),
		}
	}

	async fn run(&mut self, from_frontend: PriorityReceiver<ExecutorMessage>) -> color_eyre::Result<()> {
		loop {
			match from_frontend.recv().await? {
				ExecutorMessage::Close => return Ok(()),
				ExecutorMessage::Rpc(tx, request) => {
					match self.execute_request(&request).await {
						Ok(response) => {
							// Not critical, skip it and process next request
							if let Err(e) = tx.send(response) {
								error!("Cannot send response back: {:?}", e);
							}
						},
						// Critical, after a few retries RPC client was not able to process the request
						Err(e) => return Err(eyre!("Cannot process the request {:?}: {:?}", request, e)),
					};
				},
			}
		}
	}

	async fn execute_request(&mut self, request: &Request) -> color_eyre::Result<Response, RequestExecutorError> {
		let mut retry = Retry::new(&self.retry);
		loop {
			match self.match_request(request.to_owned()).await {
				Ok(v) => return Ok(v),
				Err(e) => {
					if !e.should_retry() {
						return Err(e)
					}
					if (retry.sleep().await).is_err() {
						return Err(RequestExecutorError::Timeout)
					}
					if e.needs_reconnect() {
						self.reconnect().await;
					}
				},
			}
		}
	}

	async fn match_request(&self, request: Request) -> color_eyre::Result<Response, RequestExecutorError> {
		use Request::*;
		use Response::*;
		let client = &self.client;
		let response = match request {
			GetBlockTimestamp(hash) => Timestamp(client.get_block_ts(hash).await?.unwrap_or_default()),
			GetHead(maybe_hash) => MaybeHead(client.get_head(maybe_hash).await?),
			GetBlockNumber(maybe_hash) => BlockNumber(client.get_block_number(maybe_hash).await?),
			GetBlockHash(maybe_block_number) => MaybeBlockHash(client.legacy_get_block_hash(maybe_block_number).await?),
			GetChainName => ChainName(client.legacy_get_chain_name().await?),
			GetCandidateEvents(hash) => CandidateEvents(client.get_candidate_events(hash).await?),
			GetDisputes(hash) => Disputes(client.get_disputes(hash).await?),
			ExtractParaInherent(maybe_hash) => ParaInherentData(client.extract_parainherent(maybe_hash).await?),
			GetClaimQueue(hash) => ClaimQueue(client.get_claim_queue(hash).await?),
			GetOccupiedCores(hash) => OccupiedCores(client.get_occupied_cores(hash).await?),
			GetBackingGroups(hash) => BackingGroups(client.get_backing_groups(hash).await?),
			GetSessionIndex(hash) => SessionIndex(client.get_session_index(hash).await?),
			GetSessionAccountKeys(session_index, maybe_hash) =>
				SessionAccountKeys(client.get_session_account_keys(session_index, maybe_hash).await?),
			GetSessionQueuedKeys(at) => SessionQueuedKeys(client.get_session_queued_keys(at).await?),
			GetSessionIndexNow => SessionIndex(client.get_session_index_now().await?),
			GetInboundOutBoundHrmpChannels(hash, para_ids) =>
				InboundOutBoundHrmpChannels(client.get_inbound_outbound_hrmp_channels(hash, para_ids).await?),
			GetBestBlockSubscription => ChainSubscription(client.stream_best_block_headers().await?),
			GetFinalizedBlockSubscription => ChainSubscription(client.stream_finalized_block_headers().await?),
			GetBabeRandomness(hash) => BabeRandomness(client.get_babe_randomness(hash).await?),
			GetBabeAuthorithies(hash) => BabeAuthorithies(client.get_babe_authorities(hash).await?),
			GetBabeCurrentSlot(hash) => BabeCurrentSlot(client.get_babe_current_slot(hash).await?),
			GetBabeKeyOwner(hash, key) => BabeKeyOwner(client.get_babe_key_owner(hash, &key).await?),
		};

		Ok(response)
	}
}

pub trait RequestExecutorNodes {
	fn unique_nodes(&self) -> HashSet<String>;
}

impl RequestExecutorNodes for Vec<String> {
	fn unique_nodes(&self) -> HashSet<String> {
		self.iter().cloned().collect()
	}
}

impl RequestExecutorNodes for String {
	fn unique_nodes(&self) -> HashSet<String> {
		std::iter::once(self).cloned().collect()
	}
}

impl RequestExecutorNodes for &str {
	fn unique_nodes(&self) -> HashSet<String> {
		std::iter::once(self.to_string()).collect()
	}
}

#[derive(Clone)]
pub struct RequestExecutor {
	clients: HashMap<String, PrioritySender<ExecutorMessage>>,
}

macro_rules! wrap_backend_call {
	($self:expr, $url:expr, $request_ty:ident, $response_ty:ident) => {
		if let Some(to_backend) = $self.clients.get_mut($url) {
			let (tx, rx) = tokio::sync::oneshot::channel::<Response>();
			let request = Request::$request_ty;
			to_backend.send(ExecutorMessage::Rpc(tx, Request::$request_ty)).await?;
			match rx.await? {
				Response::$response_ty(res) => Ok(res),
				response => {
					error!("Unexpected request-response pair: {:?} {:?}", request, response);
					Err(RequestExecutorError::UnexpectedResponse(request))
				},
			}
		} else {
			Err(RequestExecutorError::ClientNotFound($url.into()))
		}
	};
	($self:expr, $url:expr, $request_ty:ident, $response_ty:ident, $($arg:expr),*) => {
		if let Some(to_backend) = $self.clients.get_mut($url) {
			let (tx, rx) = tokio::sync::oneshot::channel::<Response>();
			let request = Request::$request_ty($($arg),*);
			to_backend.send(ExecutorMessage::Rpc(tx, request.clone())).await?;
			match rx.await? {
				Response::$response_ty(res) => Ok(res),
				response => {
					error!("Unexpected request-response pair: {:?} {:?}", request, response);
					Err(RequestExecutorError::UnexpectedResponse(request))
				},
			}
		} else {
			Err(RequestExecutorError::ClientNotFound($url.into()))
		}
	};
}

impl RequestExecutor {
	/// Creates new RPC executor
	pub async fn build(
		nodes: impl RequestExecutorNodes,
		api_client_mode: ApiClientMode,
		retry: &RetryOptions,
		shutdown_tx: &BroadcastSender<()>,
	) -> color_eyre::Result<RequestExecutor, RequestExecutorError> {
		let mut clients = HashMap::new();
		for node in nodes.unique_nodes() {
			let (to_backend, from_frontend) = channel(MAX_MSG_QUEUE_SIZE);
			let mut backend = RequestExecutorBackend::build(retry.clone(), node.clone(), api_client_mode).await?;
			let _ = clients.insert(node, to_backend);
			let shutdown_tx = shutdown_tx.clone();
			tokio::spawn(async move {
				if let Err(e) = backend.run(from_frontend).await {
					error!("Request Executor Backend failed to run, closing the application: {:?}", e);
					let _ = shutdown_tx.send(());
				}
			});
		}

		Ok(RequestExecutor { clients })
	}

	/// Closes all RPC clients
	pub async fn close(&mut self) {
		for to_backend in self.clients.values_mut() {
			let _ = to_backend.send(ExecutorMessage::Close).await;
		}
	}

	pub async fn get_block_timestamp(
		&mut self,
		url: &str,
		hash: H256,
	) -> color_eyre::Result<Timestamp, RequestExecutorError> {
		wrap_backend_call!(self, url, GetBlockTimestamp, Timestamp, hash)
	}

	pub async fn get_block_head(
		&mut self,
		url: &str,
		maybe_hash: Option<H256>,
	) -> color_eyre::Result<Option<Header>, RequestExecutorError> {
		wrap_backend_call!(self, url, GetHead, MaybeHead, maybe_hash)
	}

	pub async fn get_block_number(
		&mut self,
		url: &str,
		maybe_hash: Option<H256>,
	) -> color_eyre::Result<BlockNumber, RequestExecutorError> {
		wrap_backend_call!(self, url, GetBlockNumber, BlockNumber, maybe_hash)
	}

	pub async fn get_block_hash(
		&mut self,
		url: &str,
		maybe_block_number: Option<BlockNumber>,
	) -> color_eyre::Result<Option<H256>, RequestExecutorError> {
		wrap_backend_call!(self, url, GetBlockHash, MaybeBlockHash, maybe_block_number)
	}

	pub async fn get_chain_name(&mut self, url: &str) -> color_eyre::Result<String, RequestExecutorError> {
		wrap_backend_call!(self, url, GetChainName, ChainName)
	}

	pub async fn get_candidate_events(
		&mut self,
		url: &str,
		hash: H256,
	) -> color_eyre::Result<Vec<CandidateEvent>, RequestExecutorError> {
		wrap_backend_call!(self, url, GetCandidateEvents, CandidateEvents, hash)
	}

	pub async fn get_disputes(
		&mut self,
		url: &str,
		hash: H256,
	) -> color_eyre::Result<Vec<DecodedDispute>, RequestExecutorError> {
		wrap_backend_call!(self, url, GetDisputes, Disputes, hash)
	}

	pub async fn extract_parainherent_data(
		&mut self,
		url: &str,
		maybe_hash: Option<H256>,
	) -> color_eyre::Result<InherentData, RequestExecutorError> {
		wrap_backend_call!(self, url, ExtractParaInherent, ParaInherentData, maybe_hash)
	}

	pub async fn get_claim_queue(
		&mut self,
		url: &str,
		hash: H256,
	) -> color_eyre::Result<ClaimQueue, RequestExecutorError> {
		wrap_backend_call!(self, url, GetClaimQueue, ClaimQueue, hash)
	}

	pub async fn get_occupied_cores(
		&mut self,
		url: &str,
		hash: H256,
	) -> color_eyre::Result<Vec<CoreOccupied>, RequestExecutorError> {
		wrap_backend_call!(self, url, GetOccupiedCores, OccupiedCores, hash)
	}

	pub async fn get_backing_groups(
		&mut self,
		url: &str,
		hash: H256,
	) -> color_eyre::Result<Vec<Vec<ValidatorIndex>>, RequestExecutorError> {
		wrap_backend_call!(self, url, GetBackingGroups, BackingGroups, hash)
	}

	pub async fn get_session_index(&mut self, url: &str, hash: H256) -> color_eyre::Result<u32, RequestExecutorError> {
		wrap_backend_call!(self, url, GetSessionIndex, SessionIndex, hash)
	}

	pub async fn get_session_index_now(&mut self, url: &str) -> color_eyre::Result<u32, RequestExecutorError> {
		wrap_backend_call!(self, url, GetSessionIndexNow, SessionIndex)
	}

	pub async fn get_session_account_keys(
		&mut self,
		url: &str,
		session_index: u32,
		maybe_hash: Option<H256>,
	) -> color_eyre::Result<Option<Vec<AccountId32>>, RequestExecutorError> {
		wrap_backend_call!(self, url, GetSessionAccountKeys, SessionAccountKeys, session_index, maybe_hash)
	}

	pub async fn get_session_queued_keys(
		&mut self,
		url: &str,
		at: Option<H256>,
	) -> color_eyre::Result<Option<QueuedKeys>, RequestExecutorError> {
		wrap_backend_call!(self, url, GetSessionQueuedKeys, SessionQueuedKeys, at)
	}

	pub async fn get_inbound_outbound_hrmp_channels(
		&mut self,
		url: &str,
		hash: H256,
		para_ids: Vec<u32>,
	) -> color_eyre::Result<Vec<(u32, BTreeMap<u32, HrmpChannel>, BTreeMap<u32, HrmpChannel>)>, RequestExecutorError>
	{
		wrap_backend_call!(self, url, GetInboundOutBoundHrmpChannels, InboundOutBoundHrmpChannels, hash, para_ids)
	}

	pub async fn get_best_block_subscription(
		&mut self,
		url: &str,
	) -> color_eyre::Result<HeaderStream, RequestExecutorError> {
		wrap_backend_call!(self, url, GetBestBlockSubscription, ChainSubscription)
	}

	pub async fn get_finalized_block_subscription(
		&mut self,
		url: &str,
	) -> color_eyre::Result<HeaderStream, RequestExecutorError> {
		wrap_backend_call!(self, url, GetFinalizedBlockSubscription, ChainSubscription)
	}

	pub async fn get_babe_randomness(
		&mut self,
		url: &str,
		hash: H256,
	) -> color_eyre::Result<[u8; 32], RequestExecutorError> {
		wrap_backend_call!(self, url, GetBabeRandomness, BabeRandomness, hash)
	}

	pub async fn get_babe_authorities(
		&mut self,
		url: &str,
		hash: H256,
	) -> color_eyre::Result<Vec<([u8; 32], u64)>, RequestExecutorError> {
		wrap_backend_call!(self, url, GetBabeAuthorithies, BabeAuthorithies, hash)
	}

	pub async fn get_babe_current_slot(
		&mut self,
		url: &str,
		hash: H256,
	) -> color_eyre::Result<Option<Slot>, RequestExecutorError> {
		wrap_backend_call!(self, url, GetBabeCurrentSlot, BabeCurrentSlot, hash)
	}

	pub async fn get_babe_key_owner(
		&mut self,
		url: &str,
		hash: H256,
		key: [u8; 32],
	) -> color_eyre::Result<Option<AccountId32>, RequestExecutorError> {
		wrap_backend_call!(self, url, GetBabeKeyOwner, BabeKeyOwner, hash, key)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use jsonrpsee::{core::ClientError as RpcError, types::ErrorObject};
	use std::sync::Arc;
	use subxt_lightclient::LightClientRpcError;

	#[test]
	fn client_errors_are_classified() {
		let ws = |e: RpcError| RequestExecutorError::from(ClientError::from(subxt_rpcs::Error::from(e)));
		assert!(matches!(ws(RpcError::Transport("closed".into())), RequestExecutorError::ConnectionLost(_)));
		assert!(matches!(
			ws(RpcError::RestartNeeded(Arc::new(RpcError::RequestTimeout))),
			RequestExecutorError::ConnectionLost(_)
		));
		assert!(matches!(ws(RpcError::RequestTimeout), RequestExecutorError::RetriableError(_)));
		assert!(matches!(
			ws(RpcError::Call(ErrorObject::owned(1, "boom", None::<()>))),
			RequestExecutorError::RetriableError(_)
		));
		assert!(matches!(ClientError::Other("bad data".into()).into(), RequestExecutorError::ClientError(_)));

		let light = |e: LightClientRpcError| RequestExecutorError::from(ClientError::from(subxt_rpcs::Error::from(e)));
		let smoldot = light(LightClientRpcError::SmoldotError("boom".into()));
		assert!(matches!(smoldot, RequestExecutorError::RetriableError(_)));
		let dropped = light(LightClientRpcError::BackgroundTaskDropped);
		assert!(matches!(dropped, RequestExecutorError::ClientError(_)) && !dropped.should_retry());
	}
}
