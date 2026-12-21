// This file is part of Substrate.

// Copyright (C) Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: GPL-3.0-or-later WITH Classpath-exception-2.0

// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU General Public License for more details.

// You should have received a copy of the GNU General Public License
// along with this program. If not, see <https://www.gnu.org/licenses/>.

//! Contains the state of the chain synchronization process
//!
//! At any given point in time, a running node tries as much as possible to be at the head of the
//! chain. This module handles the logic of which blocks to request from remotes, and processing
//! responses. It yields blocks to check and potentially move to the database.
//!
//! # Usage
//!
//! The `ChainSync` struct maintains the state of the block requests. Whenever something happens on
//! the network, or whenever a block has been successfully verified, call the appropriate method in
//! order to update it.

use crate::{
	block_relay_protocol::{BlockDownloader, BlockResponseError},
	block_request_handler::{
		MAX_BLOCKS_IN_RESPONSE, MAX_ENCODED_HEADER_SIZE, MAX_EXTRINSICS_PER_BLOCK,
		MAX_HEADER_DIGEST_ITEMS,
	},
	blocks::BlockCollection,
	schema::v1::{StateRequest, StateResponse},
	service::network::NetworkServiceHandle,
	strategy::{
		disconnected_peers::DisconnectedPeers,
		future_blocks::FutureBlockPeers,
		state_sync::{ImportResult, StateSync, StateSyncProvider},
		StrategyKey, SyncingAction, SyncingStrategy,
	},
	types::{BadPeer, SyncState, SyncStatus},
	LOG_TARGET,
};

use codec::Encode;
use futures::{channel::oneshot, FutureExt};
use log::{debug, error, info, trace, warn};
use prometheus_endpoint::{register, Gauge, PrometheusError, Registry, U64};
use prost::Message;
use sc_client_api::{blockchain::BlockGap, BlockBackend, ProofProvider};
use sc_consensus::{BlockImportError, BlockImportStatus, IncomingBlock};
use sc_network::{
	request_responses::{OutboundFailure, RequestFailure},
	IfDisconnected, ProtocolName,
};
use sc_network_common::sync::message::{
	BlockAnnounce, BlockAttributes, BlockData, BlockRequest, BlockResponse, Direction, FromBlock,
};
use sc_network_types::PeerId;
use sp_arithmetic::traits::Saturating;
use sp_blockchain::{Error as ClientError, HeaderBackend, HeaderMetadata};
use sp_consensus::{BlockOrigin, BlockStatus};
use sp_consensus_qpow::{FutureBlock, InvalidBlock};
use sp_core::storage::StateVersion;
use sp_runtime::traits::{
	Block as BlockT, CheckedAdd, CheckedSub, Hash as HashT, Header as HeaderT, NumberFor, One,
	SaturatedConversion, Zero,
};

use std::{
	any::Any,
	collections::{HashMap, HashSet},
	ops::Range,
	sync::Arc,
	time::Instant,
};

#[cfg(all(test, feature = "substrate-test"))]
mod test;

/// Maximum blocks to store in the import queue.
const MAX_IMPORTING_BLOCKS: usize = 2048;

/// `true` when block import failed with the marker error `T`.
///
/// Block import uses [`InvalidBlock`] and [`FutureBlock`] to say that the block caused the
/// failure. Any other error is a failure of this node.
fn import_failed_with<T: std::error::Error + 'static>(error: &sp_consensus::Error) -> bool {
	matches!(error, sp_consensus::Error::Other(inner) if inner.is::<T>())
}

/// Maximum number of fork targets recorded from a single peer's block announcements.
///
/// A fork target lives until the block is queued, falls below finality or is known, and
/// every pass of `block_requests()` looks each one up. An honest peer has at most a few
/// unknown forks within reach at a time, so the cap costs nothing in practice, while a
/// peer announcing fabricated forks can no longer grow the map for as long as it stays
/// connected.
const MAX_FORK_TARGETS_PER_PEER: usize = 32;

/// Maximum hashes in the routes of all fork targets together, 2 MiB of them.
///
/// One route may be as long as finality is behind its target, and every peer may announce
/// `MAX_FORK_TARGETS_PER_PEER` targets. Beyond the maximum, the peer whose targets hold the
/// most hashes loses one.
const MAX_FORK_ROUTE_BLOCKS: usize = 1 << 16;

/// Maximum blocks to download ahead of any gap.
const MAX_DOWNLOAD_AHEAD: u32 = 2048;

/// Maximum blocks to look backwards. The gap is the difference between the highest block and the
/// common block of a node.
const MAX_BLOCKS_TO_LOOK_BACKWARDS: u32 = MAX_DOWNLOAD_AHEAD / 2;

/// Pick the state to sync as the latest finalized number minus this.
const STATE_SYNC_FINALITY_THRESHOLD: u32 = 8;

/// We use a heuristic that with a high likelihood, by the time
/// `MAJOR_SYNC_BLOCKS` have been imported we'll be on the same
/// chain as (or at least closer to) the peer so we want to delay
/// the ancestor search to not waste time doing that when we are
/// so far behind.
const MAJOR_SYNC_BLOCKS: u8 = 5;

fn catch_up_request_is_gated<N: Ord>(
	major_syncing: bool,
	peer_best: N,
	local_best: N,
	request_in_flight: bool,
	can_shrink_timeout: bool,
) -> bool {
	can_shrink_timeout || (major_syncing && request_in_flight && peer_best > local_best)
}

/// Mirrors Bitcoin's IBD philosophy: only locally-held blocks (the import
/// backlog) can label the node as major-syncing; peer height claims never do.
/// Authoring does not depend on this state at all, so a forged claim (or an
/// unverified queue burst) can at worst tweak notification batching and
/// download scheduling for a few seconds.
fn block_import_origin(gap: bool, normal_sync: bool, major_syncing: bool) -> BlockOrigin {
	if gap || (normal_sync && major_syncing) {
		BlockOrigin::NetworkInitialSync
	} else {
		BlockOrigin::NetworkBroadcast
	}
}

mod rep {
	use sc_network::ReputationChange as Rep;
	/// Reputation change when a peer sent us a message that led to a
	/// database read error.
	pub const BLOCKCHAIN_READ_ERROR: Rep = Rep::new(-(1 << 16), "DB Error");

	/// Reputation change when a peer sent us a status message with a different
	/// genesis than us.
	pub const GENESIS_MISMATCH: Rep = Rep::new(i32::MIN, "Genesis mismatch");

	/// Reputation change for peers which send us a block with an incomplete header.
	pub const INCOMPLETE_HEADER: Rep = Rep::new(-(1 << 20), "Incomplete header");

	/// Reputation change for peers which send us a block which we fail to verify.
	pub const VERIFICATION_FAIL: Rep = Rep::new(-(1 << 29), "Block verification failed");

	/// Reputation change for peers which send us a known bad block.
	pub const BAD_BLOCK: Rep = Rep::new(-(1 << 29), "Bad block");

	/// Peer did not provide us with advertised block data.
	pub const NO_BLOCK: Rep = Rep::new(-(1 << 29), "No requested block data");

	/// Reputation change for peers which send us non-requested block data.
	pub const NOT_REQUESTED: Rep = Rep::new(-(1 << 29), "Not requested block data");

	/// Reputation change when a peer sent us invalid ancestry result.
	pub const UNKNOWN_ANCESTOR: Rep = Rep::new(-(1 << 16), "DB Error");

	/// Peer response data does not have requested bits.
	pub const BAD_RESPONSE: Rep = Rep::new(-(1 << 12), "Incomplete response");

	/// We received a message that failed to decode.
	pub const BAD_MESSAGE: Rep = Rep::new(-(1 << 12), "Bad message");
}

struct Metrics {
	queued_blocks: Gauge<U64>,
	fork_targets: Gauge<U64>,
}

impl Metrics {
	fn register(r: &Registry) -> Result<Self, PrometheusError> {
		Ok(Self {
			queued_blocks: {
				let g =
					Gauge::new("substrate_sync_queued_blocks", "Number of blocks in import queue")?;
				register(g, r)?
			},
			fork_targets: {
				let g = Gauge::new("substrate_sync_fork_targets", "Number of fork sync targets")?;
				register(g, r)?
			},
		})
	}
}

#[derive(Debug, Clone)]
enum AllowedRequests {
	Some(HashSet<PeerId>),
	All,
}

impl AllowedRequests {
	fn add(&mut self, id: &PeerId) {
		if let Self::Some(ref mut set) = self {
			set.insert(*id);
		}
	}

	fn take(&mut self) -> Self {
		std::mem::take(self)
	}

	fn set_all(&mut self) {
		*self = Self::All;
	}

	fn contains(&self, id: &PeerId) -> bool {
		match self {
			Self::Some(set) => set.contains(id),
			Self::All => true,
		}
	}

	fn is_empty(&self) -> bool {
		match self {
			Self::Some(set) => set.is_empty(),
			Self::All => false,
		}
	}

	fn clear(&mut self) {
		std::mem::take(self);
	}
}

impl Default for AllowedRequests {
	fn default() -> Self {
		Self::Some(HashSet::default())
	}
}

struct GapSync<B: BlockT> {
	blocks: BlockCollection<B>,
	best_queued_number: NumberFor<B>,
	target: NumberFor<B>,
}

/// Sync operation mode.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ChainSyncMode {
	/// Full block download and verification.
	Full,
	/// Download blocks and the latest state.
	LightState {
		/// Skip state proof download and verification.
		skip_proofs: bool,
		/// Download indexed transactions for recent blocks.
		storage_chain_mode: bool,
	},
}

/// All the data we have about a Peer that we are trying to sync with
#[derive(Debug, Clone)]
pub(crate) struct PeerSync<B: BlockT> {
	/// Peer id of this peer.
	pub peer_id: PeerId,
	/// The common number is the block number that is a common point of
	/// ancestry for both our chains (as far as we know).
	pub common_number: NumberFor<B>,
	/// The hash of the best block that we've seen for this peer.
	pub best_hash: B::Hash,
	/// The number of the best block that we've seen for this peer.
	pub best_number: NumberFor<B>,
	/// The state of syncing this peer is in for us, generally categories
	/// into `Available` or "busy" with something as defined by `PeerSyncState`.
	pub state: PeerSyncState<B>,
	/// Blocks asked for by the peer's request in flight, or none if it asks for headers only.
	pub blocks_requested: u32,
	/// Blocks to ask this peer for at a time: at most half of a request for blocks that timed
	/// out, or as many as it sent when it cut the blocks of a fork short, growing back by one
	/// per fully answered range request up to the configured maximum.
	pub blocks_per_request: u32,
	/// Blocks of this peer connected to nothing we have, so `common_number` is not to be
	/// trusted: the peer is sent to ancestor search as soon as it is available.
	pub needs_ancestor_search: bool,
}

impl<B: BlockT> PeerSync<B> {
	/// Update the `common_number` iff `new_common > common_number`.
	fn update_common_number(&mut self, new_common: NumberFor<B>) {
		if self.common_number < new_common {
			trace!(
				target: LOG_TARGET,
				"Updating peer {} common number from={} => to={}.",
				self.peer_id,
				self.common_number,
				new_common,
			);
			self.common_number = new_common;
		}
	}
}

struct ForkTarget<B: BlockT> {
	number: NumberFor<B>,
	peers: HashSet<PeerId>,
	/// Hashes of the blocks leading up to the target, lowest first and the target last, as
	/// far down as they are known.
	///
	/// While we do not have the first block, the headers below it are requested and their
	/// hashes put in front. Once we have it, the blocks above it are requested lowest first,
	/// each leaving the route as it is queued for import, so no block ever waits for its
	/// parent.
	///
	/// `MAX_FORK_ROUTE_BLOCKS` counts hashes, so the route gives back the memory of the
	/// hashes that leave it.
	route: Vec<B::Hash>,
}

impl<B: BlockT> ForkTarget<B> {
	fn new(hash: B::Hash, number: NumberFor<B>, parent_hash: Option<B::Hash>) -> Self {
		Self {
			number,
			peers: Default::default(),
			route: parent_hash.into_iter().chain([hash]).collect(),
		}
	}

	/// Hash and number of the block the route starts at.
	///
	/// The number is counted down from the target's, not read from a header nobody has
	/// verified, so a route never has more blocks than lie between its target and finality.
	fn base(&self) -> (B::Hash, NumberFor<B>) {
		let above_base: NumberFor<B> = (self.route.len() as u32 - 1).into();
		(self.route[0], self.number.saturating_sub(above_base))
	}

	/// Puts `hashes`, lowest first, in place of the block the route starts at.
	fn extend_route_down(&mut self, hashes: impl IntoIterator<Item = B::Hash>) {
		self.route.splice(..1, hashes);
		self.route.shrink_to_fit();
	}

	/// Makes the route start `blocks` higher.
	fn raise_route_start(&mut self, blocks: usize) {
		self.route.drain(..blocks);
		self.route.shrink_to_fit();
	}
}

/// What sync keeps about a block while the import queue has it.
struct QueuedBlock<B: BlockT> {
	/// The peer that supplied the block. `BlockImportError::Other` does not carry a peer id.
	origin: Option<PeerId>,
	/// The fork target that queueing the block completed. It is the only record that the
	/// block was wanted, so it is put back when the block has to be requested again.
	fork_target: Option<ForkTarget<B>>,
}

/// The state of syncing between a Peer and ourselves.
///
/// Generally two categories, "busy" or `Available`. If busy, the enum
/// defines what we are busy with.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum PeerSyncState<B: BlockT> {
	/// Available for sync requests.
	Available,
	/// Searching for ancestors the Peer has in common with us.
	AncestorSearch { start: NumberFor<B>, current: NumberFor<B>, state: AncestorSearchState<B> },
	/// Actively downloading new blocks, starting from the given Number.
	DownloadingNew(NumberFor<B>),
	/// Downloading a stale block with given Hash. Stale means that it is a
	/// block with a number that is lower than our best number. It might be
	/// from a fork and not necessarily already imported.
	DownloadingStale(B::Hash),
	/// Downloading state.
	DownloadingState,
	/// Actively downloading block history below the synced tip.
	DownloadingGap(NumberFor<B>),
}

impl<B: BlockT> PeerSyncState<B> {
	pub fn is_available(&self) -> bool {
		matches!(self, Self::Available)
	}
}

/// The main data structure which contains all the state for a chains
/// active syncing strategy.
pub struct ChainSync<B: BlockT, Client> {
	/// Chain client.
	client: Arc<Client>,
	/// The active peers that we are using to sync and their PeerSync status
	peers: HashMap<PeerId, PeerSync<B>>,
	disconnected_peers: DisconnectedPeers,
	future_block_peers: FutureBlockPeers,
	/// A `BlockCollection` of blocks that are being downloaded from peers
	blocks: BlockCollection<B>,
	/// The best block number in our queue of blocks to import
	best_queued_number: NumberFor<B>,
	/// The best block hash in our queue of blocks to import
	best_queued_hash: B::Hash,
	/// Current mode (full/light)
	mode: ChainSyncMode,
	/// Blocks that have been downloaded and are queued for import, by hash.
	queue_blocks: HashMap<B::Hash, QueuedBlock<B>>,
	/// A pending attempt to start the state sync.
	///
	/// The initiation of state sync may be deferred in cases where other conditions
	/// are not yet met when the finalized block notification is received, such as
	/// when `queue_blocks` is not empty or there are no peers. This field holds the
	/// necessary information to attempt the state sync at a later point when
	/// conditions are satisfied.
	pending_state_sync_attempt: Option<(B::Hash, NumberFor<B>, bool)>,
	/// Fork sync targets.
	fork_targets: HashMap<B::Hash, ForkTarget<B>>,
	/// A set of peers for which there might be potential block requests
	allowed_requests: AllowedRequests,
	/// Maximum number of peers to ask the same blocks in parallel.
	max_parallel_downloads: u32,
	/// Maximum blocks per request.
	max_blocks_per_request: u32,
	/// Protocol name used to send out state requests
	state_request_protocol_name: ProtocolName,
	/// Total number of downloaded blocks.
	downloaded_blocks: usize,
	/// State sync in progress, if any.
	state_sync: Option<StateSync<B, Client>>,
	/// Enable importing existing blocks. This is used after the state download to
	/// catch up to the latest state while re-importing blocks.
	import_existing: bool,
	/// Block downloader
	block_downloader: Arc<dyn BlockDownloader<B>>,
	/// Gap download process.
	gap_sync: Option<GapSync<B>>,
	/// Pending actions.
	actions: Vec<SyncingAction<B>>,
	/// Prometheus metrics.
	metrics: Option<Metrics>,
}

impl<B, Client> SyncingStrategy<B> for ChainSync<B, Client>
where
	B: BlockT,
	Client: HeaderBackend<B>
		+ BlockBackend<B>
		+ HeaderMetadata<B, Error = sp_blockchain::Error>
		+ ProofProvider<B>
		+ Send
		+ Sync
		+ 'static,
{
	fn add_peer(&mut self, peer_id: PeerId, best_hash: B::Hash, best_number: NumberFor<B>) {
		match self.add_peer_inner(peer_id, best_hash, best_number) {
			Ok(Some(request)) => {
				let action = self.create_block_request_action(peer_id, request);
				self.actions.push(action);
			},
			Ok(None) => {},
			Err(bad_peer) => self.actions.push(SyncingAction::DropPeer(bad_peer)),
		}
	}

	fn remove_peer(&mut self, peer_id: &PeerId) {
		self.blocks.clear_peer(peer_id);
		if let Some(gap_sync) = &mut self.gap_sync {
			gap_sync.blocks.clear_peer(peer_id);
		}

		if let Some(state) = self.peers.remove(peer_id) {
			if !state.state.is_available() {
				if let Some(bad_peer) =
					self.disconnected_peers.on_disconnect_during_request(*peer_id)
				{
					self.actions.push(SyncingAction::DropPeer(bad_peer));
				}
			}
		}

		self.allowed_requests.set_all();
		self.fork_targets.retain(|_, target| {
			target.peers.remove(peer_id);
			!target.peers.is_empty()
		});
		if let Some(metrics) = &self.metrics {
			metrics.fork_targets.set(self.fork_targets.len().try_into().unwrap_or(u64::MAX));
		}

		let blocks = self.ready_blocks();

		if !blocks.is_empty() {
			self.validate_and_queue_blocks(blocks, false, true);
		}
	}

	fn on_validated_block_announce(
		&mut self,
		is_best: bool,
		peer_id: PeerId,
		announce: &BlockAnnounce<B::Header>,
	) -> Option<(B::Hash, NumberFor<B>)> {
		let number = *announce.header.number();
		let hash = announce.header.hash();
		let parent_status =
			self.block_status(announce.header.parent_hash()).unwrap_or(BlockStatus::Unknown);
		let known_parent = parent_status != BlockStatus::Unknown;
		let ancient_parent = parent_status == BlockStatus::InChainPruned;

		let known = self.is_known(&hash);
		let is_major_syncing = self.is_major_syncing();
		let peer = if let Some(peer) = self.peers.get_mut(&peer_id) {
			peer
		} else {
			error!(target: LOG_TARGET, "💔 Called `on_validated_block_announce` with a bad peer ID {peer_id}");
			return Some((hash, number));
		};

		if let PeerSyncState::AncestorSearch { .. } = peer.state {
			trace!(target: LOG_TARGET, "Peer {} is in the ancestor search state.", peer_id);
			return None;
		}

		let continues_known_fork =
			known || known_parent || announce.header.parent_hash() == &peer.best_hash;

		let peer_info = is_best.then(|| {
			// update their best block
			peer.best_number = number;
			peer.best_hash = hash;

			(hash, number)
		});

		// If the announced block is the best they have and is not ahead of us, our common number
		// is either one further ahead or it's the one they just announced, if we know about it.
		if is_best {
			let best_queued_number = self.best_queued_number;

			if known && best_queued_number >= number {
				peer.update_common_number(number);
			} else if announce.header.parent_hash() == &self.best_queued_hash ||
				known_parent && best_queued_number >= number
			{
				peer.update_common_number(number.saturating_sub(One::one()));
			}

			if !continues_known_fork && !is_major_syncing {
				let current = number.min(best_queued_number);
				peer.common_number = peer.common_number.min(self.client.info().finalized_number);
				let old_state = std::mem::replace(
					&mut peer.state,
					PeerSyncState::AncestorSearch {
						current,
						start: best_queued_number,
						state: AncestorSearchState::ExponentialBackoff(One::one()),
					},
				);
				self.cancel_peer_request(peer_id, old_state);

				let request = ancestry_request::<B>(current);
				let action = self.create_block_request_action(peer_id, request);
				self.actions.push(action);

				return peer_info;
			}
		}
		self.allowed_requests.add(&peer_id);

		// known block case
		if known || self.is_already_downloading(&hash) {
			trace!(target: LOG_TARGET, "Known block announce from {}: {}", peer_id, hash);
			if self.fork_targets.contains_key(&hash) {
				self.add_fork_target(peer_id, hash, number, Some(*announce.header.parent_hash()));
			}
			return peer_info
		}

		if ancient_parent {
			trace!(
				target: LOG_TARGET,
				"Ignored ancient block announced from {}: {} {:?}",
				peer_id,
				hash,
				announce.header,
			);
			return peer_info
		}

		if self.status().state == SyncState::Idle {
			// `fork_sync_request()` never requests a fork this far ahead, so recording it
			// would only cost a lookup per pass until the peer disconnects. Blocks that far
			// ahead are reached through normal sync instead.
			if !fork_within_reach::<B>(number, self.best_queued_number, self.max_blocks_per_request)
			{
				trace!(
					target: LOG_TARGET,
					"Ignored far-future block announced from {}: {} {:?}",
					peer_id,
					hash,
					announce.summary(),
				);
				return peer_info
			}

			self.add_fork_target(peer_id, hash, number, Some(*announce.header.parent_hash()));
		}

		peer_info
	}

	// The implementation is similar to `on_validated_block_announce` with unknown parent hash.
	fn set_sync_fork_request(
		&mut self,
		mut peers: Vec<PeerId>,
		hash: &B::Hash,
		number: NumberFor<B>,
	) {
		if peers.is_empty() {
			peers = self
				.peers
				.iter()
				// Only request blocks from peers who are ahead or on a par.
				.filter(|(_, peer)| peer.best_number >= number)
				.map(|(id, _)| *id)
				.collect();

			debug!(
				target: LOG_TARGET,
				"Explicit sync request for block {hash:?} with no peers specified. \
				Syncing from these peers {peers:?} instead.",
			);
		} else {
			debug!(
				target: LOG_TARGET,
				"Explicit sync request for block {hash:?} with {peers:?}",
			);
		}

		if self.is_known(hash) {
			debug!(target: LOG_TARGET, "Refusing to sync known hash {hash:?}");
			return
		}

		trace!(target: LOG_TARGET, "Downloading requested old fork {hash:?}");
		for peer_id in &peers {
			if let Some(peer) = self.peers.get_mut(peer_id) {
				if let PeerSyncState::AncestorSearch { .. } = peer.state {
					continue
				}

				if number > peer.best_number {
					peer.best_number = number;
					peer.best_hash = *hash;
				}
				self.allowed_requests.add(peer_id);
			}
		}

		self.fork_targets
			.entry(*hash)
			.or_insert_with(|| {
				if let Some(metrics) = &self.metrics {
					metrics.fork_targets.inc();
				}

				ForkTarget::new(*hash, number, None)
			})
			.peers
			.extend(peers);
	}

	fn on_generic_response(
		&mut self,
		peer_id: &PeerId,
		key: StrategyKey,
		protocol_name: ProtocolName,
		response: Box<dyn Any + Send>,
	) {
		if Self::STRATEGY_KEY != key {
			warn!(
				target: LOG_TARGET,
				"Unexpected generic response strategy key {key:?}, protocol {protocol_name}",
			);
			debug_assert!(false);
			return;
		}

		if protocol_name == self.state_request_protocol_name {
			let Ok(response) = response.downcast::<Vec<u8>>() else {
				warn!(target: LOG_TARGET, "Failed to downcast state response");
				debug_assert!(false);
				return;
			};

			if let Err(bad_peer) = self.on_state_data(&peer_id, &response) {
				self.actions.push(SyncingAction::DropPeer(bad_peer));
			}
		} else if &protocol_name == self.block_downloader.protocol_name() {
			let Ok(response) = response
				.downcast::<(BlockRequest<B>, Result<Vec<BlockData<B>>, BlockResponseError>)>()
			else {
				warn!(target: LOG_TARGET, "Failed to downcast block response");
				debug_assert!(false);
				return;
			};

			let (request, response) = *response;
			let blocks = match response {
				Ok(blocks) => blocks,
				Err(BlockResponseError::DecodeFailed(e)) => {
					debug!(
						target: LOG_TARGET,
						"Failed to decode block response from peer {:?}: {:?}.",
						peer_id,
						e
					);
					self.actions.push(SyncingAction::DropPeer(BadPeer(*peer_id, rep::BAD_MESSAGE)));
					return;
				},
				Err(BlockResponseError::ExtractionFailed(e)) => {
					debug!(
						target: LOG_TARGET,
						"Failed to extract blocks from peer response {:?}: {:?}.",
						peer_id,
						e
					);
					self.actions.push(SyncingAction::DropPeer(BadPeer(*peer_id, rep::BAD_MESSAGE)));
					return;
				},
			};

			if let Err(bad_peer) = self.on_block_response(peer_id, key, request, blocks) {
				self.actions.push(SyncingAction::DropPeer(bad_peer));
			}
		} else {
			warn!(
				target: LOG_TARGET,
				"Unexpected generic response protocol {protocol_name}, strategy key \
				{key:?}",
			);
			debug_assert!(false);
		}
	}

	fn on_blocks_processed(
		&mut self,
		imported: usize,
		count: usize,
		results: Vec<(Result<BlockImportStatus<NumberFor<B>>, BlockImportError>, B::Hash)>,
	) {
		trace!(target: LOG_TARGET, "Imported {imported} of {count}");

		let mut has_error = false;
		let mut from_the_future = false;
		let mut queued_blocks = Vec::with_capacity(results.len());
		for (_, hash) in &results {
			let queued = self.queue_blocks.remove(hash);
			if queued.is_some() {
				if let Some(metrics) = &self.metrics {
					metrics.queued_blocks.dec();
				}
			}
			queued_blocks.push(queued);
			self.blocks.clear_queued(hash);
			if let Some(gap_sync) = &mut self.gap_sync {
				gap_sync.blocks.clear_queued(hash);
			}
		}
		for ((result, hash), queued) in results.into_iter().zip(queued_blocks) {
			let (origin, fork_target) =
				queued.map_or((None, None), |queued| (queued.origin, queued.fork_target));

			// A block from the future passes later, and the queue does not try the blocks
			// behind it. Sync restarts from what the peers advertise as their best block,
			// which does not lead back to a block on another fork.
			if !has_error {
				from_the_future = matches!(
					&result,
					Err(BlockImportError::Other(error)) if import_failed_with::<FutureBlock>(error)
				);
			}
			// While the block was queued, its target was out of reach of `remove_peer` and
			// did not count towards the cap of its peers.
			if let Some(fork_target) = fork_target.filter(|_| from_the_future) {
				for peer_id in fork_target.peers {
					if self.peers.contains_key(&peer_id) {
						self.add_fork_target(peer_id, hash, fork_target.number, None);
					}
				}
			}

			if has_error {
				continue
			}

			has_error |= result.is_err();

			match result {
				Ok(BlockImportStatus::ImportedKnown(number, peer_id)) => {
					if let Some(peer) = peer_id {
						self.update_peer_common_number(&peer, number);
					}
					self.complete_gap_if_target(number);
				},
				Ok(BlockImportStatus::ImportedUnknown(number, _, peer_id)) => {
					if let Some(peer) = peer_id {
						self.update_peer_common_number(&peer, number);
					}
					let state_sync_complete =
						self.state_sync.as_ref().map_or(false, |s| s.target_hash() == hash);
					if state_sync_complete {
						info!(
							target: LOG_TARGET,
							"State sync is complete ({} MiB), restarting block sync.",
							self.state_sync.as_ref().map_or(0, |s| s.progress().size / (1024 * 1024)),
						);
						self.state_sync = None;
						self.mode = ChainSyncMode::Full;
						self.restart();
					}

					self.complete_gap_if_target(number);
				},
				Err(BlockImportError::IncompleteHeader(peer_id)) =>
					if let Some(peer) = peer_id {
						warn!(
							target: LOG_TARGET,
							"💔 Peer sent block with incomplete header to import",
						);
						self.actions
							.push(SyncingAction::DropPeer(BadPeer(peer, rep::INCOMPLETE_HEADER)));
						self.restart();
					},
				Err(BlockImportError::VerificationFailed(peer_id, e)) => {
					let extra_message = peer_id
						.map_or_else(|| "".into(), |peer| format!(" received from ({peer})"));

					warn!(
						target: LOG_TARGET,
						"💔 Verification failed for block {hash:?}{extra_message}: {e:?}",
					);

					if let Some(peer) = peer_id {
						self.actions
							.push(SyncingAction::DropPeer(BadPeer(peer, rep::VERIFICATION_FAIL)));
					}

					self.restart();
				},
				Err(BlockImportError::BadBlock(peer_id)) => {
					if let Some(peer) = peer_id {
						warn!(
							target: LOG_TARGET,
							"💔 Block {hash:?} received from peer {peer} has been blacklisted",
						);
						self.actions.push(SyncingAction::DropPeer(BadPeer(peer, rep::BAD_BLOCK)));
					}
					self.restart();
				},
				Err(BlockImportError::MissingState) => {
					// This may happen if the chain we were requesting upon has been discarded
					// in the meantime because other chain has been finalized.
					// Don't mark it as bad as it still may be synced if explicitly requested.
					trace!(target: LOG_TARGET, "Obsolete block {hash:?}");
				},
				// A missing parent is a normal race: the parent may still be in flight. Do not
				// penalise the peer.
				Err(BlockImportError::UnknownParent) => {
					warn!(target: LOG_TARGET, "💔 Error importing block {hash:?}: unknown parent");
					self.state_sync = None;
					self.restart();
				},
				// `Other` carries no peer. Drop the sender only when import reported the block
				// itself as invalid. A block from the future passes later, so its sender stays
				// connected and is asked again after a pause. A failure of this node is retried
				// at once.
				Err(BlockImportError::Other(error)) => {
					warn!(target: LOG_TARGET, "💔 Error importing block {hash:?}: {error}");
					if let Some(peer) = origin {
						if import_failed_with::<InvalidBlock>(&error) {
							self.actions
								.push(SyncingAction::DropPeer(BadPeer(peer, rep::BAD_BLOCK)));
						} else if import_failed_with::<FutureBlock>(&error) {
							let pause = self.future_block_peers.pause(peer, Instant::now());
							debug!(
								target: LOG_TARGET,
								"Not requesting blocks from {peer} for {pause:?}",
							);
						}
					}
					self.state_sync = None;
					self.restart();
				},
				Err(BlockImportError::Cancelled) => {},
			};
		}

		self.allowed_requests.set_all();
	}

	fn on_block_finalized(&mut self, hash: &B::Hash, number: NumberFor<B>) {
		if let ChainSyncMode::LightState { skip_proofs, .. } = &self.mode {
			if self.state_sync.is_none() {
				if !self.peers.is_empty() && self.queue_blocks.is_empty() {
					self.attempt_state_sync(*hash, number, *skip_proofs);
				} else {
					self.pending_state_sync_attempt.replace((*hash, number, *skip_proofs));
				}
			}
		}
	}

	fn update_chain_info(&mut self, best_hash: &B::Hash, best_number: NumberFor<B>) {
		self.on_block_queued(best_hash, best_number);
	}

	fn is_major_syncing(&self) -> bool {
		self.status().state.is_major_syncing()
	}

	fn is_peer_drop_gated(&self, peer_id: &PeerId, failure: &RequestFailure) -> bool {
		let best_block = self.client.info().best_number;
		let major_syncing = self.is_major_syncing();
		let is_timeout = matches!(failure, RequestFailure::Network(OutboundFailure::Timeout));
		self.peers.get(peer_id).is_some_and(|peer| {
			let can_shrink_timeout = is_timeout &&
				peer.blocks_requested > 1 &&
				matches!(
					peer.state,
					PeerSyncState::DownloadingNew(_) |
						PeerSyncState::DownloadingGap(_) |
						PeerSyncState::DownloadingStale(_)
				);
			catch_up_request_is_gated(
				major_syncing,
				peer.best_number,
				best_block,
				!peer.state.is_available(),
				can_shrink_timeout,
			)
		})
	}

	fn num_peers(&self) -> usize {
		self.peers.len()
	}

	fn status(&self) -> SyncStatus<B> {
		// Only the local import backlog (blocks we actually hold) can put the
		// node into a major-sync state; peer height claims never do.
		let sync_state = if self.has_download_catch_up_work() {
			SyncState::Importing { target: self.best_queued_number }
		} else {
			SyncState::Idle
		};
		// `best_seen_block` is display/monitoring only (informant, RPC
		// `system_syncState`, `sync_target` metric): the median of
		// peer-claimed heights, clamped to our own best. A forged claim can
		// at worst skew a dashboard; it never feeds authoring, import-origin,
		// or peer-drop decisions.
		let best_seen_block = self.median_claimed_height().map(|claimed| {
			claimed.max(match sync_state {
				SyncState::Downloading { target } | SyncState::Importing { target } => target,
				SyncState::Idle => self.best_queued_number,
			})
		});

		SyncStatus {
			state: sync_state,
			best_seen_block,
			num_peers: self.peers.len() as u32,
			queued_blocks: self.queue_blocks.len() as u32,
			state_sync: self.state_sync.as_ref().map(|s| s.progress()),
			gap_sync: self.gap_sync.as_ref().map(|gap_sync| gap_sync.best_queued_number),
		}
	}

	fn on_request_failed(&mut self, peer_id: &PeerId, failure: &RequestFailure) {
		self.allowed_requests.set_all();
		let Some(peer) = self.peers.get_mut(peer_id) else {
			debug!(target: LOG_TARGET, "Request failed for unknown peer {peer_id:?}: {failure:?}");
			return;
		};
		debug!(target: LOG_TARGET, "Request failed for peer {:?} in state {:?}: {:?}", peer_id, peer.state, failure);
		if matches!(failure, RequestFailure::Network(OutboundFailure::Timeout)) &&
			peer.blocks_requested > 0 &&
			matches!(
				peer.state,
				PeerSyncState::DownloadingNew(_) |
					PeerSyncState::DownloadingGap(_) |
					PeerSyncState::DownloadingStale(_)
			) {
			peer.blocks_per_request = peer.blocks_per_request.min(peer.blocks_requested / 2).max(1);
			debug!(
				target: LOG_TARGET,
				"Request for {} blocks to {peer_id} timed out, asking it for at most {} blocks",
				peer.blocks_requested,
				peer.blocks_per_request,
			);
		}
		match peer.state {
			PeerSyncState::DownloadingNew(_) => {
				peer.state = PeerSyncState::Available;
				self.blocks.clear_peer_download(peer_id);
			},
			PeerSyncState::DownloadingGap(_) => {
				peer.state = PeerSyncState::Available;
				if let Some(gap) = &mut self.gap_sync {
					gap.blocks.clear_peer_download(peer_id);
				}
			},
			PeerSyncState::DownloadingStale(_) => {
				peer.state = PeerSyncState::Available;
			},
			// A search starts with `common_number` lowered to genesis or the finalized block and
			// only its completion raises it again, so the peer must keep searching rather than
			// become available for block requests from that bound.
			PeerSyncState::AncestorSearch { current, .. } => {
				let action =
					self.create_block_request_action(*peer_id, ancestry_request::<B>(current));
				self.actions.push(action);
			},
			PeerSyncState::DownloadingState | PeerSyncState::Available => {},
		}
	}

	fn num_downloaded_blocks(&self) -> usize {
		self.downloaded_blocks
	}

	fn num_sync_requests(&self) -> usize {
		self.fork_targets
			.values()
			.filter(|f| f.number <= self.best_queued_number)
			.count()
	}

	fn actions(
		&mut self,
		network_service: &NetworkServiceHandle,
	) -> Result<Vec<SyncingAction<B>>, ClientError> {
		if !self.peers.is_empty() && self.queue_blocks.is_empty() {
			if let Some((hash, number, skip_proofs)) = self.pending_state_sync_attempt.take() {
				self.attempt_state_sync(hash, number, skip_proofs);
			}
		}

		let block_requests = self
			.block_requests()
			.into_iter()
			.map(|(peer_id, request)| {
				debug!(
					target: LOG_TARGET,
					"Scheduling block request to {:?}: fields={:?}, from={:?}, dir={:?}, max={:?}",
					peer_id, request.fields, request.from, request.direction, request.max,
				);
				self.create_block_request_action(peer_id, request)
			})
			.collect::<Vec<_>>();
		self.actions.extend(block_requests);

		let state_request = self.state_request().into_iter().map(|(peer_id, request)| {
			trace!(
				target: LOG_TARGET,
				"Created `StrategyRequest` to {peer_id}.",
			);

			let (tx, rx) = oneshot::channel();

			network_service.start_request(
				peer_id,
				self.state_request_protocol_name.clone(),
				request.encode_to_vec(),
				tx,
				IfDisconnected::ImmediateError,
			);

			SyncingAction::StartRequest {
				peer_id,
				key: Self::STRATEGY_KEY,
				request: async move {
					Ok(rx.await?.and_then(|(response, protocol_name)| {
						Ok((Box::new(response) as Box<dyn Any + Send>, protocol_name))
					}))
				}
				.boxed(),
				remove_obsolete: false,
			}
		});
		self.actions.extend(state_request);

		Ok(std::mem::take(&mut self.actions))
	}
}

impl<B, Client> ChainSync<B, Client>
where
	B: BlockT,
	Client: HeaderBackend<B>
		+ BlockBackend<B>
		+ HeaderMetadata<B, Error = sp_blockchain::Error>
		+ ProofProvider<B>
		+ Send
		+ Sync
		+ 'static,
{
	/// Strategy key used by chain sync.
	pub const STRATEGY_KEY: StrategyKey = StrategyKey::new("ChainSync");

	/// Create a new instance.
	pub fn new(
		mode: ChainSyncMode,
		client: Arc<Client>,
		max_parallel_downloads: u32,
		max_blocks_per_request: u32,
		state_request_protocol_name: ProtocolName,
		block_downloader: Arc<dyn BlockDownloader<B>>,
		metrics_registry: Option<&Registry>,
		initial_peers: impl Iterator<Item = (PeerId, B::Hash, NumberFor<B>)>,
	) -> Result<Self, ClientError> {
		let mut sync = Self {
			client,
			peers: HashMap::new(),
			disconnected_peers: DisconnectedPeers::new(),
			future_block_peers: FutureBlockPeers::new(),
			blocks: BlockCollection::new(),
			best_queued_hash: Default::default(),
			best_queued_number: Zero::zero(),
			mode,
			queue_blocks: Default::default(),
			pending_state_sync_attempt: None,
			fork_targets: Default::default(),
			allowed_requests: Default::default(),
			max_parallel_downloads,
			max_blocks_per_request,
			state_request_protocol_name,
			downloaded_blocks: 0,
			state_sync: None,
			import_existing: false,
			block_downloader,
			gap_sync: None,
			actions: Vec::new(),
			metrics: metrics_registry.and_then(|r| match Metrics::register(r) {
				Ok(metrics) => Some(metrics),
				Err(err) => {
					log::error!(
						target: LOG_TARGET,
						"Failed to register `ChainSync` metrics {err:?}",
					);
					None
				},
			}),
		};

		sync.reset_sync_start_point()?;
		initial_peers.for_each(|(peer_id, best_hash, best_number)| {
			sync.add_peer(peer_id, best_hash, best_number);
		});

		Ok(sync)
	}

	fn has_download_catch_up_work(&self) -> bool {
		self.best_queued_number.saturating_sub(self.client.info().best_number) >
			MAJOR_SYNC_BLOCKS.into()
	}

	/// Median of the heights our peers claim in their handshakes and
	/// announcements. Unverified by construction — for display and monitoring
	/// only, never for gating.
	fn median_claimed_height(&self) -> Option<NumberFor<B>> {
		let mut claims: Vec<_> = self.peers.values().map(|peer| peer.best_number).collect();
		if claims.is_empty() {
			return None;
		}
		let mid = claims.len() / 2;
		let (_, median, _) = claims.select_nth_unstable(mid);
		Some(*median)
	}

	/// Complete the gap sync if the target number is reached and there is a gap.
	fn complete_gap_if_target(&mut self, number: NumberFor<B>) {
		let gap_sync_complete = self.gap_sync.as_ref().map_or(false, |s| s.target == number);
		if gap_sync_complete {
			info!(
				target: LOG_TARGET,
				"Block history download is complete."
			);
			self.gap_sync = None;
		}
	}

	#[must_use]
	fn add_peer_inner(
		&mut self,
		peer_id: PeerId,
		best_hash: B::Hash,
		best_number: NumberFor<B>,
	) -> Result<Option<BlockRequest<B>>, BadPeer> {
		// There is nothing sync can get from the node that has no blockchain data.
		match self.block_status(&best_hash) {
			Err(e) => {
				debug!(target: LOG_TARGET, "Error reading blockchain: {e}");
				Err(BadPeer(peer_id, rep::BLOCKCHAIN_READ_ERROR))
			},
			Ok(BlockStatus::KnownBad) => {
				info!(
					"💔 New peer {peer_id} with known bad best block {best_hash} ({best_number})."
				);
				Err(BadPeer(peer_id, rep::BAD_BLOCK))
			},
			Ok(BlockStatus::Unknown) => {
				if best_number.is_zero() {
					info!(
						"💔 New peer {} with unknown genesis hash {} ({}).",
						peer_id, best_hash, best_number,
					);
					return Err(BadPeer(peer_id, rep::GENESIS_MISMATCH));
				}

				// If there are more than `MAJOR_SYNC_BLOCKS` in the import queue then we have
				// enough to do in the import queue that it's not worth kicking off
				// an ancestor search, which is what we do in the next match case below.
				if self.queue_blocks.len() > MAJOR_SYNC_BLOCKS as usize {
					debug!(
						target: LOG_TARGET,
						"New peer {} with unknown best hash {} ({}), assuming common block.",
						peer_id,
						self.best_queued_hash,
						self.best_queued_number
					);
					self.peers.insert(
						peer_id,
						PeerSync {
							peer_id,
							common_number: self.best_queued_number,
							best_hash,
							best_number,
							state: PeerSyncState::Available,
							blocks_requested: 0,
							blocks_per_request: self.max_blocks_per_request,
							needs_ancestor_search: false,
						},
					);
					return Ok(None);
				}

				// If we are at genesis, just start downloading.
				let (state, req) = if self.best_queued_number.is_zero() {
					debug!(
						target: LOG_TARGET,
						"New peer {peer_id} with best hash {best_hash} ({best_number}).",
					);

					(PeerSyncState::Available, None)
				} else {
					let common_best = std::cmp::min(self.best_queued_number, best_number);

					debug!(
						target: LOG_TARGET,
						"New peer {} with unknown best hash {} ({}), searching for common ancestor.",
						peer_id,
						best_hash,
						best_number
					);

					(
						PeerSyncState::AncestorSearch {
							current: common_best,
							start: self.best_queued_number,
							state: AncestorSearchState::ExponentialBackoff(One::one()),
						},
						Some(ancestry_request::<B>(common_best)),
					)
				};

				self.allowed_requests.add(&peer_id);
				self.peers.insert(
					peer_id,
					PeerSync {
						peer_id,
						common_number: Zero::zero(),
						best_hash,
						best_number,
						state,
						blocks_requested: 0,
						blocks_per_request: self.max_blocks_per_request,
						needs_ancestor_search: false,
					},
				);

				Ok(req)
			},
			Ok(BlockStatus::Queued) |
			Ok(BlockStatus::InChainWithState) |
			Ok(BlockStatus::InChainPruned) => {
				debug!(
					target: LOG_TARGET,
					"New peer {peer_id} with known best hash {best_hash} ({best_number}).",
				);
				self.peers.insert(
					peer_id,
					PeerSync {
						peer_id,
						common_number: std::cmp::min(self.best_queued_number, best_number),
						best_hash,
						best_number,
						state: PeerSyncState::Available,
						blocks_requested: 0,
						blocks_per_request: self.max_blocks_per_request,
						needs_ancestor_search: false,
					},
				);
				self.allowed_requests.add(&peer_id);
				Ok(None)
			},
		}
	}

	fn cancel_peer_request(&mut self, peer_id: PeerId, old_state: PeerSyncState<B>) {
		match old_state {
			PeerSyncState::Available => return,
			PeerSyncState::DownloadingNew(_) => self.blocks.clear_peer_download(&peer_id),
			PeerSyncState::DownloadingGap(_) =>
				if let Some(gap) = &mut self.gap_sync {
					gap.blocks.clear_peer_download(&peer_id);
				},
			PeerSyncState::DownloadingState |
			PeerSyncState::DownloadingStale(_) |
			PeerSyncState::AncestorSearch { .. } => {},
		}
		self.actions
			.push(SyncingAction::CancelRequest { peer_id, key: Self::STRATEGY_KEY });
		self.allowed_requests.set_all();
	}

	fn create_block_request_action(
		&mut self,
		peer_id: PeerId,
		request: BlockRequest<B>,
	) -> SyncingAction<B> {
		let downloader = self.block_downloader.clone();
		if let Some((low, high)) = self.compute_request_range_u64(&request) {
			debug!(target: LOG_TARGET, "➡️ Sent block request to {}: {}..{}", peer_id, low, high);
		}

		SyncingAction::StartRequest {
			peer_id,
			key: Self::STRATEGY_KEY,
			request: async move {
				Ok(downloader.download_blocks(peer_id, request.clone()).await?.and_then(
					|(response, protocol_name)| {
						let decoded_response =
							downloader.block_response_into_blocks(&request, response);
						let result = Box::new((request, decoded_response)) as Box<dyn Any + Send>;
						Ok((result, protocol_name))
					},
				))
			}
			.boxed(),
			// Sending block request implies dropping obsolete pending response as we are not
			// interested in it anymore.
			remove_obsolete: true,
		}
	}

	/// Submit a block response for processing.
	#[must_use]
	fn on_block_data(
		&mut self,
		peer_id: &PeerId,
		request: Option<BlockRequest<B>>,
		response: BlockResponse<B>,
	) -> Result<(), BadPeer> {
		self.downloaded_blocks += response.blocks.len();
		let mut gap = false;
		let mut normal_sync = false;
		let mut blocks = response.blocks;

		if log::log_enabled!(target: LOG_TARGET, log::Level::Debug) {
			if let Some((low, high)) = self.compute_blocks_range_u64(&blocks) {
				debug!(target: LOG_TARGET, "⬅️ Received blocks from {}: {}..{}", peer_id, low, high);
			} else if let Some(req) = &request {
				if let Some((low, high)) = self.compute_request_range_u64(req) {
					debug!(target: LOG_TARGET, "⬅️ Received blocks from {} (range estimated from request): {}..{}", peer_id, low, high);
				}
			}
		}
		let new_blocks: Vec<IncomingBlock<B>> = if let Some(peer) = self.peers.get_mut(peer_id) {
			if request.as_ref().map_or(false, |r| r.direction == Direction::Descending) {
				trace!(target: LOG_TARGET, "Reversing incoming block list");
				blocks.reverse()
			}
			self.allowed_requests.add(peer_id);
			if let Some(request) = request {
				// A full answer to a range request shows the link carries that much within
				// the timeout; the next request may ask for one block more.
				let answered_in_full = blocks.len() >= peer.blocks_requested as usize;
				match &mut peer.state {
					PeerSyncState::DownloadingNew(range_start) => {
						let range_start = *range_start;
						let max_blocks = request.max;
						normal_sync = true;
						self.blocks.clear_peer_download(peer_id);
						peer.state = PeerSyncState::Available;
						if let Some(start_block) =
							validate_blocks::<B>(&blocks, peer_id, Some(request))?
						{
							ensure_response_within_request::<B>(
								start_block,
								blocks.len(),
								range_start,
								max_blocks,
								peer_id,
							)?;
							self.blocks.insert(start_block, blocks, *peer_id);
						}
						if answered_in_full {
							peer.blocks_per_request =
								(peer.blocks_per_request + 1).min(self.max_blocks_per_request);
						}
						self.ready_blocks()
					},
					PeerSyncState::DownloadingGap(range_start) => {
						let range_start = *range_start;
						let max_blocks = request.max;
						peer.state = PeerSyncState::Available;
						if let Some(gap_sync) = &mut self.gap_sync {
							gap_sync.blocks.clear_peer_download(peer_id);
							if let Some(start_block) =
								validate_blocks::<B>(&blocks, peer_id, Some(request))?
							{
								ensure_response_within_request::<B>(
									start_block,
									blocks.len(),
									range_start,
									max_blocks,
									peer_id,
								)?;
								gap_sync.blocks.insert(start_block, blocks, *peer_id);
							}
							if answered_in_full {
								peer.blocks_per_request =
									(peer.blocks_per_request + 1).min(self.max_blocks_per_request);
							}
							gap = true;
							let (ready, disconnected_peer) = gap_sync
								.blocks
								.ready_blocks(gap_sync.best_queued_number + One::one(), |hash| {
									is_known(&*self.client, &self.queue_blocks, hash)
								});
							let blocks: Vec<_> = ready
								.into_iter()
								.map(|block_data| IncomingBlock {
									hash: block_data.block.hash,
									header: block_data.block.header,
									body: block_data.block.body,
									indexed_body: block_data.block.indexed_body,
									justifications: None,
									origin: block_data.origin,
									allow_missing_state: true,
									import_existing: self.import_existing,
									skip_execution: true,
									state: None,
								})
								.collect();
							debug!(
								target: LOG_TARGET,
								"Drained {} gap blocks from {}",
								blocks.len(),
								gap_sync.best_queued_number,
							);
							if let Some(peer_id) = disconnected_peer {
								self.schedule_ancestor_search(peer_id);
							}
							blocks
						} else {
							debug!(target: LOG_TARGET, "Unexpected gap block response from {peer_id}");
							return Err(BadPeer(*peer_id, rep::NO_BLOCK));
						}
					},
					PeerSyncState::DownloadingStale(fork_hash) => {
						let fork_hash = *fork_hash;
						peer.state = PeerSyncState::Available;
						if blocks.is_empty() {
							debug!(target: LOG_TARGET, "Empty block response from {peer_id}");
							return Err(BadPeer(*peer_id, rep::NO_BLOCK));
						}
						let extends_route = request.fields == BlockAttributes::HEADER;
						let requested = request.max;
						validate_blocks::<B>(&blocks, peer_id, Some(request))?;
						let is_known =
							|hash: &B::Hash| is_known(&*self.client, &self.queue_blocks, hash);
						let highest = blocks.last().map(|b| b.hash);
						let target = self.fork_targets.get_mut(&fork_hash);
						if extends_route {
							// Two peers may be asked for the same headers, so a response only
							// joins the route if it ends at the block the route starts at.
							if let Some(target) =
								target.filter(|target| target.route.first() == highest.as_ref())
							{
								// The route starts at the highest block we have.
								let missing = blocks
									.iter()
									.rposition(|b| is_known(&b.hash))
									.map_or(0, |have| have + 1);
								if let Some(lowest) =
									blocks.get(missing).and_then(|b| b.header.as_ref())
								{
									target.extend_route_down(
										std::iter::once(*lowest.parent_hash())
											.chain(blocks[missing..].iter().map(|b| b.hash)),
									);
									self.limit_fork_routes();
								}
							}
							return Ok(());
						}
						let connects = blocks
							.first()
							.and_then(|b| b.header.as_ref())
							.is_none_or(|header| is_known(header.parent_hash()));
						if !connects {
							// The peer cut its response short at the size limit, and the
							// blocks it left out are the ones that extend a block we have.
							if Some(blocks.len() as u32) < requested {
								peer.blocks_per_request = blocks.len() as u32;
							}
							debug!(
								target: LOG_TARGET,
								"Dropped blocks of fork {fork_hash:?} from {peer_id} that connect to nothing we have",
							);
							return Ok(());
						}
						// The route now starts at the highest block queued.
						if let Some(target) = target {
							let queued =
								target.route.iter().position(|hash| Some(*hash) == highest);
							target.raise_route_start(queued.unwrap_or(0));
						}
						blocks
							.into_iter()
							.map(|b| IncomingBlock {
								hash: b.hash,
								header: b.header,
								body: b.body,
								indexed_body: None,
								justifications: None,
								origin: Some(*peer_id),
								allow_missing_state: true,
								import_existing: self.import_existing,
								skip_execution: self.skip_execution(),
								state: None,
							})
							.collect()
					},
					PeerSyncState::AncestorSearch { current, start, state } => {
						let matching_hash = match (blocks.get(0), self.client.hash(*current)) {
							(Some(block), Ok(maybe_our_block_hash)) => {
								trace!(
									target: LOG_TARGET,
									"Got ancestry block #{} ({}) from peer {}",
									current,
									block.hash,
									peer_id,
								);
								maybe_our_block_hash.filter(|x| x == &block.hash)
							},
							(None, _) => {
								debug!(
									target: LOG_TARGET,
									"Invalid response when searching for ancestor from {peer_id}",
								);
								return Err(BadPeer(*peer_id, rep::UNKNOWN_ANCESTOR));
							},
							(_, Err(e)) => {
								info!(
									target: LOG_TARGET,
									"❌ Error answering legitimate blockchain query: {e}",
								);
								return Err(BadPeer(*peer_id, rep::BLOCKCHAIN_READ_ERROR));
							},
						};
						if matching_hash.is_some() {
							if *start < self.best_queued_number &&
								self.best_queued_number <= peer.best_number
							{
								// We've made progress on this chain since the search was started.
								// Opportunistically set common number to updated number
								// instead of the one that started the search.
								trace!(
									target: LOG_TARGET,
									"Ancestry search: opportunistically updating peer {} common number from={} => to={}.",
									*peer_id,
									peer.common_number,
									self.best_queued_number,
								);
								peer.common_number = self.best_queued_number;
							} else if peer.common_number < *current {
								trace!(
									target: LOG_TARGET,
									"Ancestry search: updating peer {} common number from={} => to={}.",
									*peer_id,
									peer.common_number,
									*current,
								);
								peer.common_number = *current;
							}
						}
						if matching_hash.is_none() && current.is_zero() {
							trace!(
								target: LOG_TARGET,
								"Ancestry search: genesis mismatch for peer {peer_id}",
							);
							return Err(BadPeer(*peer_id, rep::GENESIS_MISMATCH));
						}
						if let Some((next_state, next_num)) =
							handle_ancestor_search_state(state, *current, matching_hash.is_some())
						{
							peer.state = PeerSyncState::AncestorSearch {
								current: next_num,
								start: *start,
								state: next_state,
							};
							let request = ancestry_request::<B>(next_num);
							let action = self.create_block_request_action(*peer_id, request);
							self.actions.push(action);
							return Ok(());
						} else {
							// Ancestry search is complete. Check if peer is on a stale fork unknown
							// to us and add it to sync targets if necessary.
							trace!(
								target: LOG_TARGET,
								"Ancestry search complete. Ours={} ({}), Theirs={} ({}), Common={:?} ({})",
								self.best_queued_hash,
								self.best_queued_number,
								peer.best_hash,
								peer.best_number,
								matching_hash,
								peer.common_number,
							);
							let (fork_hash, fork_number) = (peer.best_hash, peer.best_number);
							let on_stale_fork = peer.common_number < fork_number &&
								fork_number < self.best_queued_number;
							peer.state = PeerSyncState::Available;
							if on_stale_fork {
								self.add_fork_target(*peer_id, fork_hash, fork_number, None);
							}
							return Ok(());
						}
					},
					PeerSyncState::Available | PeerSyncState::DownloadingState => Vec::new(),
				}
			} else {
				// When request.is_none() this is a block announcement. Just accept blocks.
				validate_blocks::<B>(&blocks, peer_id, None)?;
				blocks
					.into_iter()
					.map(|b| IncomingBlock {
						hash: b.hash,
						header: b.header,
						body: b.body,
						indexed_body: None,
						justifications: None,
						origin: Some(*peer_id),
						allow_missing_state: true,
						import_existing: false,
						skip_execution: true,
						state: None,
					})
					.collect()
			}
		} else {
			// We don't know of this peer, so we also did not request anything from it.
			return Err(BadPeer(*peer_id, rep::NOT_REQUESTED));
		};

		self.validate_and_queue_blocks(new_blocks, gap, normal_sync);

		Ok(())
	}

	fn on_block_response(
		&mut self,
		peer_id: &PeerId,
		key: StrategyKey,
		request: BlockRequest<B>,
		blocks: Vec<BlockData<B>>,
	) -> Result<(), BadPeer> {
		if key != Self::STRATEGY_KEY {
			error!(
				target: LOG_TARGET,
				"`on_block_response()` called with unexpected key {key:?} for chain sync",
			);
			debug_assert!(false);
		}
		let block_response = BlockResponse::<B> { id: request.id, blocks };

		let blocks_range = || match (
			block_response
				.blocks
				.first()
				.and_then(|b| b.header.as_ref().map(|h| h.number())),
			block_response.blocks.last().and_then(|b| b.header.as_ref().map(|h| h.number())),
		) {
			(Some(first), Some(last)) if first != last => format!(" ({}..{})", first, last),
			(Some(first), Some(_)) => format!(" ({})", first),
			_ => Default::default(),
		};
		trace!(
			target: LOG_TARGET,
			"BlockResponse {} from {} with {} blocks {}",
			block_response.id,
			peer_id,
			block_response.blocks.len(),
			blocks_range(),
		);

		self.on_block_data(peer_id, Some(request), block_response)
	}

	fn required_block_attributes(&self) -> BlockAttributes {
		match self.mode {
			ChainSyncMode::Full | ChainSyncMode::LightState { storage_chain_mode: false, .. } =>
				BlockAttributes::HEADER | BlockAttributes::BODY,
			ChainSyncMode::LightState { storage_chain_mode: true, .. } =>
				BlockAttributes::HEADER | BlockAttributes::INDEXED_BODY,
		}
	}

	fn skip_execution(&self) -> bool {
		match self.mode {
			ChainSyncMode::Full => false,
			ChainSyncMode::LightState { .. } => true,
		}
	}

	fn validate_and_queue_blocks(
		&mut self,
		mut new_blocks: Vec<IncomingBlock<B>>,
		gap: bool,
		normal_sync: bool,
	) {
		let orig_len = new_blocks.len();
		new_blocks.retain(|b| !self.queue_blocks.contains_key(&b.hash));
		if new_blocks.len() != orig_len {
			debug!(
				target: LOG_TARGET,
				"Ignoring {} blocks that are already queued",
				orig_len - new_blocks.len(),
			);
		}

		let last = new_blocks.last().and_then(|b| b.header.as_ref().map(|h| (b.hash, *h.number())));
		let fork_target = last.and_then(|(hash, number)| {
			self.on_block_queued(&hash, number).map(|target| (hash, target))
		});

		// Computed after `on_block_queued` so the batch itself counts toward
		// the import backlog; otherwise every batch of a smooth catch-up
		// (where imports keep pace with downloads) would be labeled
		// `NetworkBroadcast` and emit per-block import notifications.
		let origin = block_import_origin(gap, normal_sync, self.status().state.is_major_syncing());
		trace!(
			target: LOG_TARGET,
			"Accepted {} blocks ({:?}) with origin {:?}",
			new_blocks.len(),
			new_blocks.last().map(|b| b.hash),
			origin,
		);
		self.queue_blocks.extend(
			new_blocks
				.iter()
				.map(|b| (b.hash, QueuedBlock { origin: b.origin, fork_target: None })),
		);
		if let Some((hash, target)) = fork_target {
			if let Some(queued) = self.queue_blocks.get_mut(&hash) {
				queued.fork_target = Some(target);
			}
		}
		if let Some(metrics) = &self.metrics {
			metrics
				.queued_blocks
				.set(self.queue_blocks.len().try_into().unwrap_or(u64::MAX));
		}

		self.actions.push(SyncingAction::ImportBlocks { origin, blocks: new_blocks })
	}

	fn update_peer_common_number(&mut self, peer_id: &PeerId, new_common: NumberFor<B>) {
		if let Some(peer) = self.peers.get_mut(peer_id) {
			peer.update_common_number(new_common);
		}
	}

	/// Number of fork targets `peer_id` is a source for.
	///
	/// Linear in the map, which [`MAX_FORK_TARGETS_PER_PEER`] keeps proportional to the
	/// number of peers with live forks.
	fn fork_targets_announced_by(&self, peer_id: &PeerId) -> usize {
		self.fork_targets
			.values()
			.filter(|target| target.peers.contains(peer_id))
			.count()
	}

	/// Make `peer_id` a source of the fork target `hash`, creating the target if needed,
	/// unless the peer already sources [`MAX_FORK_TARGETS_PER_PEER`] of them.
	///
	/// This is the only way a peer becomes a source of a target through the network, and
	/// targets without sources are removed on disconnect, so the map holds at most
	/// `MAX_FORK_TARGETS_PER_PEER` entries per connected peer plus explicit local requests.
	fn add_fork_target(
		&mut self,
		peer_id: PeerId,
		hash: B::Hash,
		number: NumberFor<B>,
		parent_hash: Option<B::Hash>,
	) {
		if self.fork_targets_announced_by(&peer_id) >= MAX_FORK_TARGETS_PER_PEER {
			debug!(
				target: LOG_TARGET,
				"Ignored fork {} (#{}) from {}, peer already has {} fork targets",
				hash,
				number,
				peer_id,
				MAX_FORK_TARGETS_PER_PEER,
			);
			return
		}

		trace!(target: LOG_TARGET, "Added fork target {} (#{}) for {}", hash, number, peer_id);
		self.fork_targets
			.entry(hash)
			.or_insert_with(|| {
				if let Some(metrics) = &self.metrics {
					metrics.fork_targets.inc();
				}

				ForkTarget::new(hash, number, parent_hash)
			})
			.peers
			.insert(peer_id);
	}

	/// Hashes in the routes of all fork targets.
	fn fork_route_blocks(&self) -> usize {
		self.fork_targets.values().map(|target| target.route.len()).sum()
	}

	/// Brings the routes back within `MAX_FORK_ROUTE_BLOCKS`: the peer whose forks hold the
	/// most hashes stops being a source of its longest one, and a fork left without a source
	/// is given up.
	///
	/// A peer thus answers only for the forks it announced: none of them is given up while
	/// those of another peer hold more hashes.
	fn limit_fork_routes(&mut self) {
		while self.fork_route_blocks() > MAX_FORK_ROUTE_BLOCKS {
			let mut route_blocks_of_peers = HashMap::<PeerId, usize>::new();
			for target in self.fork_targets.values() {
				for peer_id in &target.peers {
					*route_blocks_of_peers.entry(*peer_id).or_default() += target.route.len();
				}
			}
			let Some((peer_id, _)) =
				route_blocks_of_peers.into_iter().max_by_key(|(_, blocks)| *blocks)
			else {
				break
			};
			let Some((&hash, target)) = self
				.fork_targets
				.iter_mut()
				.filter(|(_, target)| target.peers.contains(&peer_id))
				.max_by_key(|(_, target)| target.route.len())
			else {
				break
			};
			debug!(
				target: LOG_TARGET,
				"No longer downloading fork #{} with a route of {} blocks from {peer_id}",
				target.number,
				target.route.len(),
			);
			target.peers.remove(&peer_id);
			if target.peers.is_empty() {
				self.fork_targets.remove(&hash);
				if let Some(metrics) = &self.metrics {
					metrics.fork_targets.dec();
				}
			}
		}
	}

	/// Called when a block has been queued for import.
	///
	/// Updates our internal state for best queued block and then goes
	/// through all peers to update our view of their state as well.
	///
	/// Returns the fork target the block completed, if it was one.
	fn on_block_queued(&mut self, hash: &B::Hash, number: NumberFor<B>) -> Option<ForkTarget<B>> {
		// Only the peers and the number of a queued target are used again, so it does not
		// keep the route.
		let fork_target = self
			.fork_targets
			.remove(hash)
			.map(|target| ForkTarget { route: vec![*hash], ..target });
		if fork_target.is_some() {
			if let Some(metrics) = &self.metrics {
				metrics.fork_targets.dec();
			}
			trace!(target: LOG_TARGET, "Completed fork sync {hash:?}");
		}
		if let Some(gap_sync) = &mut self.gap_sync {
			if number > gap_sync.best_queued_number && number <= gap_sync.target {
				gap_sync.best_queued_number = number;
				gap_sync.blocks.set_next_ready_block(number + One::one());
			}
		}
		if number > self.best_queued_number {
			self.best_queued_number = number;
			self.best_queued_hash = *hash;
			self.blocks.set_next_ready_block(number + One::one());
			// Update common blocks
			for (n, peer) in self.peers.iter_mut() {
				if let PeerSyncState::AncestorSearch { .. } = peer.state {
					// Wait for ancestry search to complete first.
					continue;
				}
				let new_common_number =
					if peer.best_number >= number { number } else { peer.best_number };
				trace!(
					target: LOG_TARGET,
					"Updating peer {} info, ours={}, common={}->{}, their best={}",
					n,
					number,
					peer.common_number,
					new_common_number,
					peer.best_number,
				);
				peer.common_number = new_common_number;
			}
		}
		self.allowed_requests.set_all();
		fork_target
	}

	/// Restart the sync process. This will reset all pending block requests and return an iterator
	/// of new block requests to make to peers.
	fn restart(&mut self) {
		self.blocks.clear();
		if let Err(e) = self.reset_sync_start_point() {
			warn!(target: LOG_TARGET, "💔  Unable to restart sync: {e}");
		}
		self.allowed_requests.set_all();
		debug!(
			target: LOG_TARGET,
			"Restarted with {} ({})",
			self.best_queued_number,
			self.best_queued_hash,
		);
		let old_peers = std::mem::take(&mut self.peers);

		old_peers.into_iter().for_each(|(peer_id, peer_sync)| {
			match peer_sync.state {
				PeerSyncState::Available => {
					self.add_peer(peer_id, peer_sync.best_hash, peer_sync.best_number);
				},
				PeerSyncState::AncestorSearch { .. } |
				PeerSyncState::DownloadingNew(_) |
				PeerSyncState::DownloadingStale(_) |
				PeerSyncState::DownloadingGap(_) |
				PeerSyncState::DownloadingState => {
					// Cancel a request first, as `add_peer` may generate a new request.
					self.actions
						.push(SyncingAction::CancelRequest { peer_id, key: Self::STRATEGY_KEY });
					self.add_peer(peer_id, peer_sync.best_hash, peer_sync.best_number);
				},
			}
		});
	}

	/// Find a block to start sync from. If we sync with state, that's the latest block we have
	/// state for.
	fn reset_sync_start_point(&mut self) -> Result<(), ClientError> {
		let info = self.client.info();
		debug!(target: LOG_TARGET, "Restarting sync with client info {info:?}");

		if matches!(self.mode, ChainSyncMode::LightState { .. }) && info.finalized_state.is_some() {
			warn!(
				target: LOG_TARGET,
				"Can't use fast sync mode with a partially synced database. Reverting to full sync mode."
			);
			self.mode = ChainSyncMode::Full;
		}

		self.import_existing = false;
		self.best_queued_hash = info.best_hash;
		self.best_queued_number = info.best_number;

		if self.mode == ChainSyncMode::Full &&
			self.client.block_status(info.best_hash)? != BlockStatus::InChainWithState
		{
			self.import_existing = true;
			// Latest state is missing, start with the last finalized state or genesis instead.
			if let Some((hash, number)) = info.finalized_state {
				debug!(target: LOG_TARGET, "Starting from finalized state #{number}");
				self.best_queued_hash = hash;
				self.best_queued_number = number;
			} else {
				debug!(target: LOG_TARGET, "Restarting from genesis");
				self.best_queued_hash = Default::default();
				self.best_queued_number = Zero::zero();
			}
		}

		self.blocks.set_next_ready_block(self.best_queued_number + One::one());

		let old_gap = self.gap_sync.take().map(|g| (g.best_queued_number, g.target));
		if let Some(BlockGap { start, end, .. }) = info.block_gap {
			debug!(target: LOG_TARGET, "Starting gap sync #{start} - #{end} (old gap best and target: {old_gap:?})");
			let mut blocks = BlockCollection::new();
			blocks.set_next_ready_block(start);
			self.gap_sync =
				Some(GapSync { best_queued_number: start - One::one(), target: end, blocks });
		}
		trace!(
			target: LOG_TARGET,
			"Restarted sync at #{} ({:?})",
			self.best_queued_number,
			self.best_queued_hash,
		);
		Ok(())
	}

	/// What is the status of the block corresponding to the given hash?
	fn block_status(&self, hash: &B::Hash) -> Result<BlockStatus, ClientError> {
		if self.queue_blocks.contains_key(hash) {
			return Ok(BlockStatus::Queued);
		}
		self.client.block_status(*hash)
	}

	/// Is the block corresponding to the given hash known?
	fn is_known(&self, hash: &B::Hash) -> bool {
		is_known(&*self.client, &self.queue_blocks, hash)
	}

	/// Is any peer downloading the given hash?
	fn is_already_downloading(&self, hash: &B::Hash) -> bool {
		self.peers
			.iter()
			.any(|(_, p)| p.state == PeerSyncState::DownloadingStale(*hash))
	}

	/// The downloaded blocks ready for import. A peer whose blocks connect to nothing we have
	/// is sent back to ancestor search.
	fn ready_blocks(&mut self) -> Vec<IncomingBlock<B>> {
		let (ready, disconnected_peer) =
			self.blocks.ready_blocks(self.best_queued_number + One::one(), |hash| {
				is_known(&*self.client, &self.queue_blocks, hash)
			});
		if let Some(peer_id) = disconnected_peer {
			self.schedule_ancestor_search(peer_id);
		}
		ready
			.into_iter()
			.map(|block_data| IncomingBlock {
				hash: block_data.block.hash,
				header: block_data.block.header,
				body: block_data.block.body,
				indexed_body: block_data.block.indexed_body,
				justifications: None,
				origin: block_data.origin,
				allow_missing_state: true,
				import_existing: self.import_existing,
				skip_execution: self.skip_execution(),
				state: None,
			})
			.collect()
	}

	/// Have `peer_id` look again for the last block it has in common with us. The search
	/// starts in `block_requests()` once the peer is available, because the request it may
	/// have in flight is not for the blocks that connected to nothing.
	fn schedule_ancestor_search(&mut self, peer_id: PeerId) {
		if let Some(peer) = self.peers.get_mut(&peer_id) {
			peer.needs_ancestor_search = true;
			self.allowed_requests.add(&peer_id);
		}
	}

	/// Get block requests scheduled by sync to be sent out.
	fn block_requests(&mut self) -> Vec<(PeerId, BlockRequest<B>)> {
		if self.allowed_requests.is_empty() || self.state_sync.is_some() {
			return Vec::new();
		}

		if self.queue_blocks.len() > MAX_IMPORTING_BLOCKS {
			trace!(target: LOG_TARGET, "Too many blocks in the queue.");
			return Vec::new();
		}
		let transport_catch_up = self.has_download_catch_up_work();
		let attrs = self.required_block_attributes();
		let blocks = &mut self.blocks;
		let fork_targets = &mut self.fork_targets;
		let last_finalized =
			std::cmp::min(self.best_queued_number, self.client.info().finalized_number);
		let best_queued = self.best_queued_number;
		let client = &self.client;
		let queue_blocks = &self.queue_blocks;
		let check_block = |hash: &B::Hash| {
			if queue_blocks.contains_key(hash) {
				BlockStatus::Queued
			} else {
				client.block_status(*hash).unwrap_or(BlockStatus::Unknown)
			}
		};
		let metrics = self.metrics.as_ref();
		let mut fork_targets_pruned = false;
		let allowed_requests = self.allowed_requests.clone();
		let max_parallel = if transport_catch_up { 1 } else { self.max_parallel_downloads };
		let max_blocks_per_request = self.max_blocks_per_request;
		let gap_sync = &mut self.gap_sync;
		let disconnected_peers = &mut self.disconnected_peers;
		let future_block_peers = &self.future_block_peers;
		let now = Instant::now();
		let requests = self
			.peers
			.iter_mut()
			.filter_map(move |(&id, peer)| {
				if !peer.state.is_available() {
					debug!(target: LOG_TARGET, "Skipping {:?}: state not available: {:?}", id, peer.state);
					return None;
				}
				if !allowed_requests.contains(&id) {
					debug!(target: LOG_TARGET, "Skipping {:?}: not in allowed_requests", id);
					return None;
				}
				if !disconnected_peers.is_peer_available(&id) {
					debug!(target: LOG_TARGET, "Skipping {:?}: backed off due to recent disconnect", id);
					return None;
				}
				if !peer.state.is_available() ||
					!allowed_requests.contains(&id) ||
					!disconnected_peers.is_peer_available(&id)
				{
					return None;
				}
				if future_block_peers.is_paused(&id, now) {
					debug!(target: LOG_TARGET, "Skipping {:?}: it sent a block from the future", id);
					return None;
				}

				// If our best queued is more than `MAX_BLOCKS_TO_LOOK_BACKWARDS` blocks away from
				// the common number, the peer best number is higher than our best queued and the
				// common number is smaller than the last finalized block number, we should do an
				// ancestor search to find a better common block. If the queue is full we wait till
				// all blocks are imported though.
				let common_number_too_far_behind = best_queued.saturating_sub(peer.common_number) >
					MAX_BLOCKS_TO_LOOK_BACKWARDS.into() &&
					best_queued < peer.best_number &&
					peer.common_number < last_finalized &&
					queue_blocks.len() <= MAJOR_SYNC_BLOCKS as usize;
				if peer.needs_ancestor_search || common_number_too_far_behind {
					debug!(
						target: LOG_TARGET,
						"Peer {:?} common block {} is wrong or too far behind of our best {}. Starting ancestry search.",
						id,
						peer.common_number,
						best_queued,
					);
					peer.needs_ancestor_search = false;
					// The search only ever raises the common number.
					peer.common_number = peer.common_number.min(last_finalized);
					let current = std::cmp::min(peer.best_number, best_queued);
					peer.state = PeerSyncState::AncestorSearch {
						current,
						start: best_queued,
						state: AncestorSearchState::ExponentialBackoff(One::one()),
					};
					Some((id, ancestry_request::<B>(current)))
				} else if let Some((range, req)) = peer_block_request(
					&id,
					peer,
					blocks,
					attrs,
					max_parallel,
					peer.blocks_per_request,
					last_finalized,
					best_queued,
				) {
					peer.state = PeerSyncState::DownloadingNew(range.start);
					peer.blocks_requested = req.max.unwrap_or(0);
					debug!(
						target: LOG_TARGET,
						"New block request for {}, (best:{}, common:{}) {:?}",
						id,
						peer.best_number,
						peer.common_number,
						req,
					);
					Some((id, req))
				} else if let Some((hash, req)) = {
					if !fork_targets_pruned {
						prune_fork_targets(fork_targets, last_finalized, &check_block, metrics);
						fork_targets_pruned = true;
					}
					fork_sync_request(
						&id,
						fork_targets,
						best_queued,
						last_finalized,
						attrs,
						&check_block,
						max_blocks_per_request,
						peer.blocks_per_request,
					)
				} {
					trace!(target: LOG_TARGET, "Downloading fork {hash:?} from {id}");
					peer.state = PeerSyncState::DownloadingStale(hash);
					peer.blocks_requested =
						req.max.filter(|_| req.fields != BlockAttributes::HEADER).unwrap_or(0);
					Some((id, req))
				} else if let Some((range, req)) = gap_sync.as_mut().and_then(|sync| {
					peer_gap_block_request(
						&id,
						peer,
						&mut sync.blocks,
						attrs,
						sync.target,
						sync.best_queued_number,
						peer.blocks_per_request,
					)
				}) {
					peer.state = PeerSyncState::DownloadingGap(range.start);
					peer.blocks_requested = req.max.unwrap_or(0);
					debug!(
						target: LOG_TARGET,
						"New gap block request for {}, (best:{}, common:{}) {:?}",
						id,
						peer.best_number,
						peer.common_number,
						req,
					);
					Some((id, req))
				} else {
					debug!(target: LOG_TARGET, "No request produced for {:?}", id);
					None
				}
			})
			.collect::<Vec<_>>();

		// Clear the allowed_requests state when sending new block requests
		// to prevent multiple inflight block requests from being issued.
		if !requests.is_empty() {
			self.allowed_requests.take();
			// No event puts a paused peer back when its pause ends, so it stays allowed.
			for peer_id in self.peers.keys() {
				if self.future_block_peers.is_paused(peer_id, now) {
					self.allowed_requests.add(peer_id);
				}
			}
		}

		requests
	}

	/// Get a state request scheduled by sync to be sent out (if any).
	fn state_request(&mut self) -> Option<(PeerId, StateRequest)> {
		if self.allowed_requests.is_empty() {
			return None;
		}
		if self.state_sync.is_some() &&
			self.peers.iter().any(|(_, peer)| peer.state == PeerSyncState::DownloadingState)
		{
			// Only one pending state request is allowed.
			return None;
		}
		if let Some(sync) = &self.state_sync {
			if sync.is_complete() {
				return None;
			}

			for (id, peer) in self.peers.iter_mut() {
				if peer.state.is_available() &&
					peer.common_number >= sync.target_number() &&
					self.disconnected_peers.is_peer_available(&id)
				{
					peer.state = PeerSyncState::DownloadingState;
					let request = sync.next_request();
					trace!(target: LOG_TARGET, "New StateRequest for {}: {:?}", id, request);
					self.allowed_requests.clear();
					return Some((*id, request));
				}
			}
		}
		None
	}

	#[must_use]
	fn on_state_data(&mut self, peer_id: &PeerId, response: &[u8]) -> Result<(), BadPeer> {
		let response = match StateResponse::decode(response) {
			Ok(response) => response,
			Err(error) => {
				debug!(
					target: LOG_TARGET,
					"Failed to decode state response from peer {peer_id:?}: {error:?}.",
				);

				return Err(BadPeer(*peer_id, rep::BAD_RESPONSE));
			},
		};

		if let Some(peer) = self.peers.get_mut(peer_id) {
			if let PeerSyncState::DownloadingState = peer.state {
				peer.state = PeerSyncState::Available;
				self.allowed_requests.set_all();
			}
		}
		let import_result = if let Some(sync) = &mut self.state_sync {
			debug!(
				target: LOG_TARGET,
				"Importing state data from {} with {} keys, {} proof nodes.",
				peer_id,
				response.entries.len(),
				response.proof.len(),
			);
			sync.import(response)
		} else {
			debug!(target: LOG_TARGET, "Ignored obsolete state response from {peer_id}");
			return Err(BadPeer(*peer_id, rep::NOT_REQUESTED));
		};

		match import_result {
			ImportResult::Import(hash, header, state, body, justifications) => {
				let origin = BlockOrigin::NetworkInitialSync;
				let block = IncomingBlock {
					hash,
					header: Some(header),
					body,
					indexed_body: None,
					justifications,
					origin: None,
					allow_missing_state: true,
					import_existing: true,
					skip_execution: self.skip_execution(),
					state: Some(state),
				};
				debug!(target: LOG_TARGET, "State download is complete. Import is queued");
				self.actions.push(SyncingAction::ImportBlocks { origin, blocks: vec![block] });
				Ok(())
			},
			ImportResult::Continue => Ok(()),
			ImportResult::BadResponse => {
				debug!(target: LOG_TARGET, "Bad state data received from {peer_id}");
				Err(BadPeer(*peer_id, rep::BAD_BLOCK))
			},
		}
	}

	fn attempt_state_sync(
		&mut self,
		finalized_hash: B::Hash,
		finalized_number: NumberFor<B>,
		skip_proofs: bool,
	) {
		let mut heads: Vec<_> = self.peers.values().map(|peer| peer.best_number).collect();
		heads.sort();
		let median = heads[heads.len() / 2];
		if finalized_number + STATE_SYNC_FINALITY_THRESHOLD.saturated_into() >= median {
			if let Ok(Some(header)) = self.client.header(finalized_hash) {
				log::debug!(
					target: LOG_TARGET,
					"Starting state sync for #{finalized_number} ({finalized_hash})",
				);
				self.state_sync =
					Some(StateSync::new(self.client.clone(), header, None, None, skip_proofs));
				self.allowed_requests.set_all();
			} else {
				log::error!(
					target: LOG_TARGET,
					"Failed to start state sync: header for finalized block \
					  #{finalized_number} ({finalized_hash}) is not available",
				);
				debug_assert!(false);
			}
		}
	}

	fn compute_request_range_u64(&self, req: &BlockRequest<B>) -> Option<(u64, u64)> {
		let max = req.max?;
		let start_num = match req.from {
			FromBlock::Number(n) => n.saturated_into::<u64>(),
			FromBlock::Hash(h) =>
				self.client.number(h).ok().flatten().map(|n| n.saturated_into::<u64>())?,
		};
		let span = max.saturating_sub(1) as u64;
		match req.direction {
			Direction::Descending => Some((start_num.saturating_sub(span), start_num)),
			Direction::Ascending => Some((start_num, start_num.saturating_add(span))),
		}
	}

	fn compute_blocks_range_u64(&self, blocks: &Vec<BlockData<B>>) -> Option<(u64, u64)> {
		let mut min_n: Option<u64> = None;
		let mut max_n: Option<u64> = None;
		for b in blocks.iter() {
			if let Some(h) = &b.header {
				let n = (*h.number()).saturated_into::<u64>();
				min_n = Some(min_n.map_or(n, |x| x.min(n)));
				max_n = Some(max_n.map_or(n, |x| x.max(n)));
			}
		}
		match (min_n, max_n) {
			(Some(lo), Some(hi)) => Some((lo, hi)),
			_ => None,
		}
	}

	#[cfg(all(test, feature = "substrate-test"))]
	#[must_use]
	fn take_actions(&mut self) -> impl Iterator<Item = SyncingAction<B>> {
		std::mem::take(&mut self.actions).into_iter()
	}
}

/// Request the ancestry for a block. Sends a request for the header of the given block number.
/// Used during ancestry search.
fn ancestry_request<B: BlockT>(block: NumberFor<B>) -> BlockRequest<B> {
	BlockRequest::<B> {
		id: 0,
		fields: BlockAttributes::HEADER,
		from: FromBlock::Number(block),
		direction: Direction::Ascending,
		max: Some(1),
	}
}

/// The ancestor search state expresses which algorithm, and its stateful parameters, we are using
/// to try to find an ancestor block
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum AncestorSearchState<B: BlockT> {
	/// Use exponential backoff to find an ancestor, then switch to binary search.
	/// We keep track of the exponent.
	ExponentialBackoff(NumberFor<B>),
	/// Using binary search to find the best ancestor.
	/// We keep track of left and right bounds.
	BinarySearch(NumberFor<B>, NumberFor<B>),
}

/// This function handles the ancestor search strategy used. The goal is to find a common point
/// that both our chains agree on that is as close to the tip as possible.
/// The way this works is we first have an exponential backoff strategy, where we try to step
/// forward until we find a block hash mismatch. The size of the step doubles each step we take.
///
/// When we've found a block hash mismatch we then fall back to a binary search between the two
/// last known points to find the common block closest to the tip.
fn handle_ancestor_search_state<B: BlockT>(
	state: &AncestorSearchState<B>,
	curr_block_num: NumberFor<B>,
	block_hash_match: bool,
) -> Option<(AncestorSearchState<B>, NumberFor<B>)> {
	let two = <NumberFor<B>>::one() + <NumberFor<B>>::one();
	match state {
		AncestorSearchState::ExponentialBackoff(next_distance_to_tip) => {
			let next_distance_to_tip = *next_distance_to_tip;
			if block_hash_match && next_distance_to_tip == One::one() {
				// We found the ancestor in the first step so there is no need to execute binary
				// search.
				return None;
			}
			if block_hash_match {
				let left = curr_block_num;
				let right = left + next_distance_to_tip / two;
				let middle = left + (right - left) / two;
				Some((AncestorSearchState::BinarySearch(left, right), middle))
			} else {
				let next_block_num =
					curr_block_num.checked_sub(&next_distance_to_tip).unwrap_or_else(Zero::zero);
				let next_distance_to_tip = next_distance_to_tip * two;
				Some((
					AncestorSearchState::ExponentialBackoff(next_distance_to_tip),
					next_block_num,
				))
			}
		},
		AncestorSearchState::BinarySearch(mut left, mut right) => {
			if left >= curr_block_num {
				return None;
			}
			if block_hash_match {
				left = curr_block_num;
			} else {
				right = curr_block_num;
			}
			assert!(right >= left);
			let middle = left + (right - left) / two;
			if middle == curr_block_num {
				None
			} else {
				Some((AncestorSearchState::BinarySearch(left, right), middle))
			}
		},
	}
}

/// Get a new block request for the peer if any.
fn peer_block_request<B: BlockT>(
	id: &PeerId,
	peer: &PeerSync<B>,
	blocks: &mut BlockCollection<B>,
	attrs: BlockAttributes,
	max_parallel_downloads: u32,
	max_blocks_per_request: u32,
	finalized: NumberFor<B>,
	best_num: NumberFor<B>,
) -> Option<(Range<NumberFor<B>>, BlockRequest<B>)> {
	if best_num >= peer.best_number {
		// Will be downloaded as alternative fork instead.
		return None;
	} else if peer.common_number < finalized {
		trace!(
			target: LOG_TARGET,
			"Requesting pre-finalized chain from {:?}, common={}, finalized={}, peer best={}, our best={}",
			id, peer.common_number, finalized, peer.best_number, best_num,
		);
	}
	let range = blocks.needed_blocks(
		*id,
		max_blocks_per_request,
		peer.best_number,
		peer.common_number,
		max_parallel_downloads,
		MAX_DOWNLOAD_AHEAD,
	)?;

	// The end is not part of the range.
	let last = range.end.saturating_sub(One::one());

	let from = if peer.best_number == last {
		FromBlock::Hash(peer.best_hash)
	} else {
		FromBlock::Number(last)
	};

	let request = BlockRequest::<B> {
		id: 0,
		fields: attrs,
		from,
		direction: Direction::Descending,
		max: Some((range.end - range.start).saturated_into::<u32>()),
	};

	Some((range, request))
}

/// Get a new block request for the peer if any.
fn peer_gap_block_request<B: BlockT>(
	id: &PeerId,
	peer: &PeerSync<B>,
	blocks: &mut BlockCollection<B>,
	attrs: BlockAttributes,
	target: NumberFor<B>,
	common_number: NumberFor<B>,
	max_blocks_per_request: u32,
) -> Option<(Range<NumberFor<B>>, BlockRequest<B>)> {
	let range = blocks.needed_blocks(
		*id,
		max_blocks_per_request,
		std::cmp::min(peer.best_number, target),
		common_number,
		1,
		MAX_DOWNLOAD_AHEAD,
	)?;

	// The end is not part of the range.
	let last = range.end.saturating_sub(One::one());
	let from = FromBlock::Number(last);

	let request = BlockRequest::<B> {
		id: 0,
		fields: attrs,
		from,
		direction: Direction::Descending,
		max: Some((range.end - range.start).saturated_into::<u32>()),
	};
	Some((range, request))
}

/// Whether we have the block, in the chain or queued for import.
fn is_known<B: BlockT, Client: BlockBackend<B>>(
	client: &Client,
	queue_blocks: &HashMap<B::Hash, QueuedBlock<B>>,
	hash: &B::Hash,
) -> bool {
	queue_blocks.contains_key(hash) ||
		client.block_status(*hash).is_ok_and(|status| status != BlockStatus::Unknown)
}

/// Get pending fork sync targets for a peer.
///
/// While we do not have the block the route of a fork starts at, the headers below it are
/// requested, back to finality or as many as a response carries. Once we have it, the lowest
/// `blocks_per_request` blocks of the route are requested. They extend a block we have and
/// are imported as they arrive: importing a block with its parent unknown restarts sync.
fn fork_sync_request<B: BlockT>(
	id: &PeerId,
	fork_targets: &HashMap<B::Hash, ForkTarget<B>>,
	best_num: NumberFor<B>,
	finalized: NumberFor<B>,
	attributes: BlockAttributes,
	check_block: impl Fn(&B::Hash) -> BlockStatus,
	max_blocks_per_request: u32,
	blocks_per_request: u32,
) -> Option<(B::Hash, BlockRequest<B>)> {
	let (hash, target) = fork_targets.iter().find(|(_, target)| {
		target.peers.contains(id) &&
			fork_within_reach::<B>(target.number, best_num, max_blocks_per_request)
	})?;
	let (base, number) = target.base();
	let (from, fields, count) = if check_block(&base) == BlockStatus::Unknown {
		let headers = (number - finalized).saturated_into::<u32>();
		(base, BlockAttributes::HEADER, headers.min(MAX_BLOCKS_IN_RESPONSE as u32))
	} else {
		let blocks = (target.route.len() - 1).min(blocks_per_request as usize);
		(target.route[blocks], attributes, blocks as u32)
	};
	trace!(
		target: LOG_TARGET,
		"Downloading requested fork {hash:?} from {id}, {count} blocks",
	);
	Some((
		*hash,
		BlockRequest::<B> {
			id: 0,
			fields,
			from: FromBlock::Hash(from),
			direction: Direction::Descending,
			max: Some(count),
		},
	))
}

/// Drop fork targets whose block we already have, or whose route reaches the height of our
/// finalized block at a block we do not have: such a fork does not descend from our finalized
/// chain.
///
/// Every surviving target costs a `check_block` lookup, so `block_requests()` runs this at
/// most once per pass, and only once a peer gets as far as requesting a fork.
fn prune_fork_targets<B: BlockT>(
	fork_targets: &mut HashMap<B::Hash, ForkTarget<B>>,
	finalized: NumberFor<B>,
	check_block: impl Fn(&B::Hash) -> BlockStatus,
	metrics: Option<&Metrics>,
) {
	fork_targets.retain(|hash, target| {
		// Finality may have passed the start of the route, which then starts at its height.
		let below_finality: usize = finalized.saturating_sub(target.base().1).saturated_into();
		target.raise_route_start(below_finality.min(target.route.len() - 1));
		let (base, number) = target.base();
		if number < finalized || number == finalized && check_block(&base) == BlockStatus::Unknown {
			trace!(
				target: LOG_TARGET,
				"Removed expired fork sync request {:?} (#{})",
				hash,
				target.number,
			);
			return false;
		}
		if check_block(hash) != BlockStatus::Unknown {
			trace!(
				target: LOG_TARGET,
				"Removed obsolete fork sync request {:?} (#{})",
				hash,
				target.number,
			);
			return false;
		}
		true
	});
	if let Some(metrics) = metrics {
		metrics.fork_targets.set(fork_targets.len().try_into().unwrap_or(u64::MAX));
	}
}

/// Whether a fork at `number` is behind, or not too far ahead of, our best queued block.
///
/// Forks further ahead are not requested from `fork_targets`; they are downloaded in full
/// sync mode instead.
fn fork_within_reach<B: BlockT>(
	number: NumberFor<B>,
	best_queued: NumberFor<B>,
	max_blocks_per_request: u32,
) -> bool {
	number <= best_queued || (number - best_queued).saturated_into::<u32>() < max_blocks_per_request
}

/// `true` when `body` is the extrinsic list committed by `header.extrinsics_root`.
///
/// The runtime that built the block chose the trie layout of the root from its
/// `system_version` (`RuntimeVersion::extrinsics_root_state_version`), which sync does not
/// know. A body is accepted under either layout, so a runtime upgrade that changes the layout
/// does not make every node refuse every block. A body that matches only under the layout the
/// runtime does not use fails when the block is executed.
pub(crate) fn extrinsics_match_header<Block: BlockT>(
	header: &Block::Header,
	body: &[Block::Extrinsic],
) -> bool {
	[StateVersion::V0, StateVersion::V1].into_iter().any(|layout| {
		let root = <<Block::Header as HeaderT>::Hashing as HashT>::ordered_trie_root(
			body.iter().map(Encode::encode).collect(),
			layout,
		);
		header.extrinsics_root() == &root
	})
}

/// Computes the SCALE-encoded size of `digest` without allocating.
///
/// `sp-runtime`'s `DigestItem::encode` allocates when called via `Header::encoded_size`, so
/// checking this first rejects oversized digests before any hashing or heap allocation.
fn digest_encoded_size(digest: &sp_runtime::generic::Digest) -> usize {
	let Ok(item_count) = u32::try_from(digest.logs.len()) else {
		return usize::MAX;
	};
	let mut size = codec::Compact(item_count).encoded_size();
	for item in &digest.logs {
		let item_size = match item {
			sp_runtime::generic::DigestItem::Other(data) => {
				let Ok(length) = u32::try_from(data.len()) else {
					return usize::MAX;
				};
				1usize
					.saturating_add(codec::Compact(length).encoded_size())
					.saturating_add(data.len())
			},
			sp_runtime::generic::DigestItem::Consensus(_, data) |
			sp_runtime::generic::DigestItem::Seal(_, data) |
			sp_runtime::generic::DigestItem::PreRuntime(_, data) => {
				let Ok(length) = u32::try_from(data.len()) else {
					return usize::MAX;
				};
				5usize
					.saturating_add(codec::Compact(length).encoded_size())
					.saturating_add(data.len())
			},
			sp_runtime::generic::DigestItem::RuntimeEnvironmentUpdated => 1,
		};
		size = size.saturating_add(item_size);
	}
	size
}

/// Validate that the given `blocks` are correct.
/// Returns the number of the first block in the sequence.
///
/// It is expected that `blocks` are in ascending order.
pub fn validate_blocks<Block: BlockT>(
	blocks: &Vec<BlockData<Block>>,
	peer_id: &PeerId,
	request: Option<BlockRequest<Block>>,
) -> Result<Option<NumberFor<Block>>, BadPeer> {
	if let Some(request) = &request {
		if Some(blocks.len() as _) > request.max {
			debug!(
				target: LOG_TARGET,
				"Received more blocks than requested from {}. Expected in maximum {:?}, got {}.",
				peer_id,
				request.max,
				blocks.len(),
			);

			return Err(BadPeer(*peer_id, rep::NOT_REQUESTED));
		}
	}

	for b in blocks {
		if let Some(header) = &b.header {
			let digest_items = header.digest().logs.len();
			let digest_bytes = digest_encoded_size(header.digest());
			if digest_items > MAX_HEADER_DIGEST_ITEMS ||
				digest_bytes > MAX_ENCODED_HEADER_SIZE ||
				header.encoded_size() > MAX_ENCODED_HEADER_SIZE
			{
				debug!(
					target: LOG_TARGET,
					"Oversized header received from {} ({} digest bytes, {} digest items).",
					peer_id,
					digest_bytes,
					digest_items,
				);
				return Err(BadPeer(*peer_id, rep::BAD_BLOCK));
			}
		}
	}

	if let Some(request) = request {
		let block_header =
			if request.direction == Direction::Descending { blocks.last() } else { blocks.first() }
				.and_then(|b| b.header.as_ref());

		let expected_block = block_header.as_ref().map_or(false, |h| match request.from {
			FromBlock::Hash(hash) => h.hash() == hash,
			FromBlock::Number(n) => h.number() == &n,
		});

		if !expected_block {
			debug!(
				target: LOG_TARGET,
				"Received block that was not requested. Requested {:?}, got {:?}.",
				request.from,
				block_header,
			);

			return Err(BadPeer(*peer_id, rep::NOT_REQUESTED));
		}

		if request.fields.contains(BlockAttributes::HEADER) &&
			blocks.iter().any(|b| b.header.is_none())
		{
			trace!(
				target: LOG_TARGET,
				"Missing requested header for a block in response from {peer_id}.",
			);

			return Err(BadPeer(*peer_id, rep::BAD_RESPONSE));
		}

		if request.fields.contains(BlockAttributes::BODY) && blocks.iter().any(|b| b.body.is_none())
		{
			trace!(
				target: LOG_TARGET,
				"Missing requested body for a block in response from {peer_id}.",
			);

			return Err(BadPeer(*peer_id, rep::BAD_RESPONSE));
		}

		// Callers put `blocks` in ascending order before validating (descending responses are
		// reversed), so every block must directly extend the one before it. Without this the
		// peer could attach arbitrary blocks below the one block checked above.
		for pair in blocks.windows(2) {
			let (Some(prev), Some(next)) = (pair[0].header.as_ref(), pair[1].header.as_ref())
			else {
				continue
			};

			if prev.number().checked_add(&One::one()) != Some(*next.number()) ||
				*next.parent_hash() != prev.hash()
			{
				debug!(
					target: LOG_TARGET,
					"Non-contiguous blocks in response from {}: block {} ({:?}) does not extend block {} ({:?}).",
					peer_id,
					next.number(),
					next.hash(),
					prev.number(),
					prev.hash(),
				);

				return Err(BadPeer(*peer_id, rep::BAD_BLOCK));
			}
		}
	}

	for b in blocks {
		if let Some(header) = &b.header {
			let hash = header.hash();
			if hash != b.hash {
				debug!(
					target: LOG_TARGET,
					"Bad header received from {}. Expected hash {:?}, got {:?}",
					peer_id,
					b.hash,
					hash,
				);
				return Err(BadPeer(*peer_id, rep::BAD_BLOCK));
			}
			if let Some(body) = &b.body {
				if body.len() > MAX_EXTRINSICS_PER_BLOCK {
					debug!(
						target: LOG_TARGET,
						"Oversized body received from {} ({} extrinsics).",
						peer_id,
						body.len(),
					);
					return Err(BadPeer(*peer_id, rep::BAD_BLOCK));
				}
				if !extrinsics_match_header::<Block>(header, body) {
					debug!(
						target: LOG_TARGET,
						"Body from {peer_id} does not match the header extrinsics root of {hash:?}.",
					);
					return Err(BadPeer(*peer_id, rep::BAD_BLOCK));
				}
			}
		}
	}

	Ok(blocks.first().and_then(|b| b.header.as_ref()).map(|h| *h.number()))
}

/// Ensure a validated response is filed inside the block range that was requested from the peer.
///
/// `validate_blocks` pins the block at `request.from`, but when the request is by hash the number
/// of that block comes from the peer. Checking the derived start against the requested range keeps
/// a peer from filing a response under an arbitrary number that would never be imported or freed.
fn ensure_response_within_request<B: BlockT>(
	start_block: NumberFor<B>,
	len: usize,
	range_start: NumberFor<B>,
	max_blocks: Option<u32>,
	peer_id: &PeerId,
) -> Result<(), BadPeer> {
	let len: NumberFor<B> = (len as u32).into();
	let range_end = max_blocks.map(|max| range_start.saturating_add(max.into()));
	let response_end = start_block.saturating_add(len);

	if start_block < range_start || range_end.map_or(false, |end| response_end > end) {
		debug!(
			target: LOG_TARGET,
			"Block response from {} outside requested range: got {}..{}, requested {}..{:?}.",
			peer_id,
			start_block,
			response_end,
			range_start,
			range_end,
		);

		return Err(BadPeer(*peer_id, rep::NOT_REQUESTED));
	}

	Ok(())
}

#[cfg(test)]
pub(crate) mod security_tests {
	use super::*;
	use crate::mock::MockBlockDownloader;
	use sc_client_api::{ChildInfo, CompactProof, StorageProof};
	use sc_consensus::{
		BasicQueue, BlockCheckParams, BlockImport, BlockImportParams, ImportQueue, ImportResult,
		Link, Verifier,
	};
	use sp_blockchain::{CachedHeaderMetadata, Info};
	use sp_core::H256;
	use sp_runtime::{
		testing::{Block as RawBlock, MockCallU64, TestXt},
		traits::BlakeTwo256,
	};
	use sp_state_machine::{KeyValueStates, KeyValueStorageLevel};
	use std::{
		collections::VecDeque,
		sync::atomic::{AtomicUsize, Ordering},
	};

	type TestBlock = RawBlock<TestXt<MockCallU64, ()>>;

	/// A client stuck at genesis, so anything the sync strategy could learn
	/// about being behind can only come from peer claims.
	struct GenesisClient {
		genesis: <TestBlock as BlockT>::Header,
		best_number: u64,
		finalized_number: u64,
		/// `block_status` lookups, each a database read in production.
		block_status_calls: AtomicUsize,
	}

	impl GenesisClient {
		fn new() -> Self {
			Self {
				best_number: 0,
				finalized_number: 0,
				block_status_calls: AtomicUsize::new(0),
				genesis: <<TestBlock as BlockT>::Header as HeaderT>::new(
					0,
					Default::default(),
					Default::default(),
					Default::default(),
					Default::default(),
				),
			}
		}
	}

	impl HeaderBackend<TestBlock> for GenesisClient {
		fn header(
			&self,
			hash: H256,
		) -> sp_blockchain::Result<Option<<TestBlock as BlockT>::Header>> {
			Ok((hash == self.genesis.hash()).then(|| self.genesis.clone()))
		}

		fn info(&self) -> Info<TestBlock> {
			Info {
				best_hash: self.genesis.hash(),
				best_number: self.best_number,
				genesis_hash: self.genesis.hash(),
				finalized_hash: self.genesis.hash(),
				finalized_number: self.finalized_number,
				finalized_state: Some((self.genesis.hash(), 0)),
				number_leaves: 1,
				block_gap: None,
			}
		}

		fn status(&self, hash: H256) -> sp_blockchain::Result<sp_blockchain::BlockStatus> {
			Ok(if hash == self.genesis.hash() {
				sp_blockchain::BlockStatus::InChain
			} else {
				sp_blockchain::BlockStatus::Unknown
			})
		}

		fn number(&self, hash: H256) -> sp_blockchain::Result<Option<u64>> {
			Ok((hash == self.genesis.hash()).then_some(0))
		}

		fn hash(&self, number: u64) -> sp_blockchain::Result<Option<H256>> {
			Ok((number == 0).then(|| self.genesis.hash()))
		}
	}

	impl HeaderMetadata<TestBlock> for GenesisClient {
		type Error = ClientError;

		fn header_metadata(
			&self,
			hash: H256,
		) -> Result<CachedHeaderMetadata<TestBlock>, ClientError> {
			if hash == self.genesis.hash() {
				Ok(CachedHeaderMetadata::from(&self.genesis))
			} else {
				Err(ClientError::UnknownBlock(format!("{hash:?}")))
			}
		}

		fn insert_header_metadata(&self, _hash: H256, _metadata: CachedHeaderMetadata<TestBlock>) {}

		fn remove_header_metadata(&self, _hash: H256) {}
	}

	impl BlockBackend<TestBlock> for GenesisClient {
		fn block_body(
			&self,
			_hash: H256,
		) -> sp_blockchain::Result<Option<Vec<<TestBlock as BlockT>::Extrinsic>>> {
			Ok(None)
		}

		fn block_indexed_body(&self, _hash: H256) -> sp_blockchain::Result<Option<Vec<Vec<u8>>>> {
			Ok(None)
		}

		fn block(
			&self,
			_hash: H256,
		) -> sp_blockchain::Result<Option<sp_runtime::generic::SignedBlock<TestBlock>>> {
			Ok(None)
		}

		fn block_status(&self, hash: H256) -> sp_blockchain::Result<BlockStatus> {
			self.block_status_calls.fetch_add(1, Ordering::Relaxed);
			Ok(if hash == self.genesis.hash() {
				BlockStatus::InChainWithState
			} else {
				BlockStatus::Unknown
			})
		}

		fn justifications(
			&self,
			_hash: H256,
		) -> sp_blockchain::Result<Option<sp_runtime::Justifications>> {
			Ok(None)
		}

		fn block_hash(&self, number: u64) -> sp_blockchain::Result<Option<H256>> {
			Ok((number == 0).then(|| self.genesis.hash()))
		}

		fn indexed_transaction(&self, _hash: H256) -> sp_blockchain::Result<Option<Vec<u8>>> {
			Ok(None)
		}

		fn requires_full_sync(&self) -> bool {
			false
		}
	}

	impl ProofProvider<TestBlock> for GenesisClient {
		fn read_proof(
			&self,
			_hash: H256,
			_keys: &mut dyn Iterator<Item = &[u8]>,
		) -> sp_blockchain::Result<StorageProof> {
			unimplemented!()
		}

		fn read_child_proof(
			&self,
			_hash: H256,
			_child_info: &ChildInfo,
			_keys: &mut dyn Iterator<Item = &[u8]>,
		) -> sp_blockchain::Result<StorageProof> {
			unimplemented!()
		}

		fn execution_proof(
			&self,
			_hash: H256,
			_method: &str,
			_call_data: &[u8],
		) -> sp_blockchain::Result<(Vec<u8>, StorageProof)> {
			unimplemented!()
		}

		fn read_proof_collection(
			&self,
			_hash: H256,
			_start_keys: &[Vec<u8>],
			_size_limit: usize,
		) -> sp_blockchain::Result<(CompactProof, u32)> {
			unimplemented!()
		}

		fn storage_collection(
			&self,
			_hash: H256,
			_start_key: &[Vec<u8>],
			_size_limit: usize,
		) -> sp_blockchain::Result<Vec<(KeyValueStorageLevel, bool)>> {
			unimplemented!()
		}

		fn verify_range_proof(
			&self,
			_root: H256,
			_proof: CompactProof,
			_start_keys: &[Vec<u8>],
		) -> sp_blockchain::Result<(KeyValueStates, usize)> {
			unimplemented!()
		}
	}

	fn chain_sync(
		client: GenesisClient,
		max_parallel_downloads: u32,
	) -> ChainSync<TestBlock, GenesisClient> {
		ChainSync::new(
			ChainSyncMode::Full,
			Arc::new(client),
			max_parallel_downloads,
			64,
			ProtocolName::Static(""),
			Arc::new(MockBlockDownloader::new()),
			None,
			std::iter::empty(),
		)
		.unwrap()
	}

	/// Active regression for the forged-handshake report: peers claiming an
	/// arbitrarily high best block must never flip the node into major sync;
	/// only the local import backlog can (Bitcoin-style IBD).
	#[test]
	fn forged_handshake_height_does_not_trigger_major_sync() {
		let mut sync = chain_sync(GenesisClient::new(), 1);

		for _ in 0..3 {
			sync.add_peer(PeerId::random(), H256::random(), 1_000_000);
		}

		assert_eq!(sync.peers.len(), 3, "forged peers must still be registered");
		assert!(!sync.is_major_syncing());
		assert_eq!(sync.status().state, SyncState::Idle);
		// The claim IS allowed to surface in the display/monitoring field;
		// the security property is that gating state above stays untouched.
		assert_eq!(sync.status().best_seen_block, Some(1_000_000));
	}

	/// The median keeps a single liar from dominating the displayed target.
	#[test]
	fn displayed_height_is_the_median_peer_claim() {
		let mut sync = chain_sync(GenesisClient::new(), 1);

		assert_eq!(sync.median_claimed_height(), None);
		sync.add_peer(PeerId::random(), H256::random(), 10);
		sync.add_peer(PeerId::random(), H256::random(), 12);
		sync.add_peer(PeerId::random(), H256::random(), 1_000_000);
		assert_eq!(sync.median_claimed_height(), Some(12));
		assert_eq!(sync.status().best_seen_block, Some(12));
	}

	#[test]
	fn peer_drop_gating_requires_major_sync_backlog_or_shrinkable_timeout() {
		assert!(!catch_up_request_is_gated(false, 100u64, 0, true, false));
		assert!(catch_up_request_is_gated(false, 100u64, 0, true, true));
		assert!(catch_up_request_is_gated(true, 100u64, 0, true, false));
		assert!(!catch_up_request_is_gated(true, 100u64, 0, false, false));
		assert!(!catch_up_request_is_gated(true, 0u64, 0, true, false));

		let timeout = RequestFailure::Network(OutboundFailure::Timeout);
		let refused = RequestFailure::Refused;

		let mut sync = chain_sync(GenesisClient::new(), 1);
		let peer_id = PeerId::random();
		sync.add_peer(peer_id, H256::random(), 10_000);
		assert!(!sync.block_requests().is_empty());

		// During IBD bootstrap from genesis (`best_queued_number == 0`, not major-syncing yet),
		// a non-timeout failure drops immediately, while a multi-block timeout is gated so
		// `blocks_per_request` can halve down to 1 before disconnecting.
		assert!(!sync.is_peer_drop_gated(&peer_id, &refused));
		assert!(sync.is_peer_drop_gated(&peer_id, &timeout));

		// Step down 64 -> 32 -> 16 -> 8 -> 4 -> 2 -> 1; once a 1-block request times out outside
		// major sync, drop gating turns off.
		while sync.peers[&peer_id].blocks_requested > 1 {
			assert!(sync.is_peer_drop_gated(&peer_id, &timeout));
			sync.on_request_failed(&peer_id, &timeout);
			assert!(!sync.block_requests().is_empty());
		}
		assert_eq!(sync.peers[&peer_id].blocks_requested, 1);
		assert!(!sync.is_peer_drop_gated(&peer_id, &timeout));

		// With an actual major-sync import backlog, both timeout and non-timeout catch-up
		// failures use the threshold.
		sync.best_queued_number = u64::from(MAJOR_SYNC_BLOCKS) + 1;
		assert!(sync.is_peer_drop_gated(&peer_id, &timeout));
		assert!(sync.is_peer_drop_gated(&peer_id, &refused));
	}

	#[test]
	fn notifications_are_only_suppressed_during_normal_sync_backlog() {
		assert_eq!(block_import_origin(false, false, true), BlockOrigin::NetworkBroadcast);
		assert_eq!(block_import_origin(false, true, false), BlockOrigin::NetworkBroadcast);
		assert_eq!(block_import_origin(false, true, true), BlockOrigin::NetworkInitialSync);
		assert_eq!(block_import_origin(true, false, false), BlockOrigin::NetworkInitialSync);
	}

	/// A block with an empty body. The default extrinsics root of the header is not the
	/// root of an empty list, so it is set here.
	fn block_data(mut header: <TestBlock as BlockT>::Header) -> BlockData<TestBlock> {
		header.set_extrinsics_root(BlakeTwo256::ordered_trie_root(Vec::new(), StateVersion::V0));
		BlockData::<TestBlock> {
			hash: header.hash(),
			header: Some(header),
			body: Some(Vec::new()),
			indexed_body: None,
			receipt: None,
			message_queue: None,
			justification: None,
			justifications: None,
		}
	}

	fn header(number: u64, parent_hash: H256) -> <TestBlock as BlockT>::Header {
		<<TestBlock as BlockT>::Header as HeaderT>::new(
			number,
			Default::default(),
			Default::default(),
			parent_hash,
			Default::default(),
		)
	}

	/// `len` chained blocks ending at `top`, lowest first, which is how `on_block_data` orders a
	/// descending response before validating it. The lowest block extends `parent_hash`.
	pub(crate) fn chained_blocks(
		parent_hash: H256,
		top: u64,
		len: u64,
	) -> Vec<BlockData<TestBlock>> {
		let mut parent_hash = parent_hash;
		(top + 1 - len..=top)
			.map(|number| {
				let data = block_data(header(number, parent_hash));
				parent_hash = data.hash;
				data
			})
			.collect()
	}

	fn descending_request(from: u64, max: u32) -> BlockRequest<TestBlock> {
		BlockRequest::<TestBlock> {
			id: 0,
			fields: BlockAttributes::HEADER | BlockAttributes::BODY,
			from: FromBlock::Number(from),
			direction: Direction::Descending,
			max: Some(max),
		}
	}

	#[test]
	fn contiguous_response_is_filed_under_its_lowest_block() {
		let peer = PeerId::random();
		let blocks = chained_blocks(H256::random(), 10, 5);

		assert_eq!(
			validate_blocks::<TestBlock>(&blocks, &peer, Some(descending_request(10, 5))),
			Ok(Some(6)),
		);
	}

	/// Only the block at `request.from` is pinned by the request. A peer must not be able to
	/// attach a block with an arbitrary number below it and have the response filed there.
	#[test]
	fn response_whose_lowest_block_is_forged_is_rejected() {
		let peer = PeerId::random();
		let mut blocks = chained_blocks(H256::random(), 10, 5);
		blocks[0] = block_data(header(1 << 31, H256::random()));

		assert_eq!(
			validate_blocks::<TestBlock>(&blocks, &peer, Some(descending_request(10, 5))),
			Err(BadPeer(peer, rep::BAD_BLOCK)),
		);
	}

	#[test]
	fn response_with_broken_parent_link_is_rejected() {
		let peer = PeerId::random();
		let mut blocks = chained_blocks(H256::random(), 10, 5);
		blocks[2] = block_data(header(8, H256::random()));

		assert_eq!(
			validate_blocks::<TestBlock>(&blocks, &peer, Some(descending_request(10, 5))),
			Err(BadPeer(peer, rep::BAD_BLOCK)),
		);
	}

	/// The contiguity check must not overflow on a peer-supplied block number at the type's
	/// maximum.
	#[test]
	fn response_with_max_block_number_is_rejected_without_panicking() {
		let peer = PeerId::random();
		let mut blocks = chained_blocks(H256::random(), 10, 5);
		blocks[0] = block_data(header(u64::MAX, H256::random()));

		assert_eq!(
			validate_blocks::<TestBlock>(&blocks, &peer, Some(descending_request(10, 5))),
			Err(BadPeer(peer, rep::BAD_BLOCK)),
		);
	}

	#[test]
	fn response_whose_body_does_not_match_extrinsics_root_is_rejected() {
		let peer = PeerId::random();
		let mut blocks = chained_blocks(H256::random(), 10, 1);
		blocks[0].body = Some(vec![TestXt::new_bare(MockCallU64(1))]);

		assert_eq!(
			validate_blocks::<TestBlock>(&blocks, &peer, Some(descending_request(10, 1))),
			Err(BadPeer(peer, rep::BAD_BLOCK)),
		);
	}

	/// The runtime chooses the trie layout of the extrinsics root, and a runtime upgrade can
	/// change it. Sync must keep accepting honest bodies across that change.
	#[test]
	fn body_is_matched_against_the_header_under_either_trie_layout() {
		type OpaqueBlock = sp_runtime::generic::Block<
			sp_runtime::generic::Header<u64, BlakeTwo256>,
			sp_runtime::OpaqueExtrinsic,
		>;
		let header_committing_to = |body: &[sp_runtime::OpaqueExtrinsic], layout| {
			let root =
				BlakeTwo256::ordered_trie_root(body.iter().map(Encode::encode).collect(), layout);
			<OpaqueBlock as BlockT>::Header::new(
				1,
				root,
				Default::default(),
				Default::default(),
				Default::default(),
			)
		};

		// The layouts only produce different roots for values of 33 bytes or more, the size
		// of any signed extrinsic.
		let body = vec![sp_runtime::OpaqueExtrinsic::from_blob(vec![7; 64])];
		let v0_header = header_committing_to(&body, StateVersion::V0);
		let v1_header = header_committing_to(&body, StateVersion::V1);
		assert_ne!(v0_header.extrinsics_root(), v1_header.extrinsics_root());

		assert!(extrinsics_match_header::<OpaqueBlock>(&v0_header, &body));
		assert!(extrinsics_match_header::<OpaqueBlock>(&v1_header, &body));

		let other_body = vec![sp_runtime::OpaqueExtrinsic::from_blob(vec![8; 64])];
		assert!(!extrinsics_match_header::<OpaqueBlock>(&v0_header, &other_body));
		assert!(!extrinsics_match_header::<OpaqueBlock>(&v1_header, &other_body));
	}

	fn idle_sync() -> (Arc<GenesisClient>, ChainSync<TestBlock, GenesisClient>) {
		let client = Arc::new(GenesisClient::new());
		let sync = ChainSync::new(
			ChainSyncMode::Full,
			client.clone(),
			1,
			64,
			ProtocolName::Static(""),
			Arc::new(MockBlockDownloader::new()),
			None,
			std::iter::empty(),
		)
		.unwrap();
		(client, sync)
	}

	struct AcceptingVerifier;

	#[async_trait::async_trait]
	impl Verifier<TestBlock> for AcceptingVerifier {
		async fn verify(
			&self,
			block: BlockImportParams<TestBlock>,
		) -> Result<BlockImportParams<TestBlock>, String> {
			Ok(block)
		}
	}

	/// Block import that passes `check_block` and fails every `import_block` with `error`.
	struct FailingImport {
		error: fn() -> sp_consensus::Error,
	}

	#[async_trait::async_trait]
	impl BlockImport<TestBlock> for FailingImport {
		type Error = sp_consensus::Error;

		async fn check_block(
			&self,
			_block: BlockCheckParams<TestBlock>,
		) -> Result<ImportResult, Self::Error> {
			Ok(ImportResult::imported(false))
		}

		async fn import_block(
			&self,
			_block: BlockImportParams<TestBlock>,
		) -> Result<ImportResult, Self::Error> {
			Err((self.error)())
		}
	}

	type ImportResults = Vec<(Result<BlockImportStatus<u64>, BlockImportError>, H256)>;

	#[derive(Default)]
	struct RecordingLink {
		processed: std::sync::Mutex<Option<(usize, usize, ImportResults)>>,
	}

	impl Link<TestBlock> for RecordingLink {
		fn blocks_processed(&self, imported: usize, count: usize, results: ImportResults) {
			*self.processed.lock().unwrap() = Some((imported, count, results));
		}
	}

	/// A peer sends block 1. The block goes through the real import queue, whose block import
	/// fails with `error`, and the queue's result is handed back to sync. Returns the peer and
	/// sync, which holds the actions it took.
	fn sync_after_failed_import(
		error: fn() -> sp_consensus::Error,
	) -> (PeerId, ChainSync<TestBlock, GenesisClient>) {
		let (client, mut sync) = idle_sync();
		let serving = PeerId::random();
		sync.add_peer(serving, client.genesis.hash(), 0);
		sync.actions.clear();

		let block = block_data(header(1, client.genesis.hash()));
		sync.on_block_data(
			&serving,
			None,
			BlockResponse::<TestBlock> { id: 0, blocks: vec![block] },
		)
		.unwrap();
		let (origin, blocks) = std::mem::take(&mut sync.actions)
			.into_iter()
			.find_map(|action| match action {
				SyncingAction::ImportBlocks { origin, blocks } => Some((origin, blocks)),
				_ => None,
			})
			.expect("the block is queued for import");

		let mut queue = BasicQueue::new(
			AcceptingVerifier,
			Box::new(FailingImport { error }),
			None,
			&sp_core::testing::TaskExecutor::new(),
			None,
		);
		queue.service().import_blocks(origin, blocks);
		let link = RecordingLink::default();
		let (imported, count, results) =
			futures::executor::block_on(futures::future::poll_fn(|cx| {
				queue.poll_actions(cx, &link);
				match link.processed.lock().unwrap().take() {
					Some(processed) => std::task::Poll::Ready(processed),
					None => std::task::Poll::Pending,
				}
			}));

		sync.on_blocks_processed(imported, count, results);
		assert!(sync.queue_blocks.is_empty());
		(serving, sync)
	}

	fn drops_a_peer(sync: &ChainSync<TestBlock, GenesisClient>) -> bool {
		sync.actions.iter().any(|action| matches!(action, SyncingAction::DropPeer(_)))
	}

	#[test]
	fn block_reported_invalid_by_import_drops_the_sender() {
		let (serving, sync) = sync_after_failed_import(|| {
			sp_consensus::Error::Other(Box::new(InvalidBlock::new("execution failed")))
		});

		assert!(sync.actions.iter().any(|action| matches!(
			action,
			SyncingAction::DropPeer(BadPeer(peer, change))
				if *peer == serving && *change == rep::BAD_BLOCK
		)));
	}

	#[test]
	fn block_from_the_future_pauses_the_sender_without_dropping_it() {
		let before = Instant::now();
		let (serving, sync) =
			sync_after_failed_import(|| sp_consensus::Error::Other(Box::new(FutureBlock)));

		assert!(!drops_a_peer(&sync));
		assert!(sync.peers.contains_key(&serving));
		assert!(sync.future_block_peers.is_paused(&serving, before));
	}

	#[test]
	fn paused_peer_is_not_asked_for_blocks() {
		let asked_for_blocks = |paused: bool| {
			let (_client, mut sync) = idle_sync();
			let serving = PeerId::random();
			sync.add_peer(serving, H256::repeat_byte(9), 1);
			if paused {
				// Repeat until the pause is far longer than this test can take.
				for _ in 0..6 {
					sync.future_block_peers.pause(serving, Instant::now());
				}
			}
			sync.block_requests().iter().any(|(peer, _)| *peer == serving)
		};

		assert!(asked_for_blocks(false));
		assert!(!asked_for_blocks(true));
	}

	#[test]
	fn local_import_failure_does_not_drop_the_sender() {
		let before = Instant::now();
		let (serving, sync) =
			sync_after_failed_import(|| sp_consensus::Error::ClientImport("database error".into()));

		assert!(!drops_a_peer(&sync));
		assert!(!sync.future_block_peers.is_paused(&serving, before));
	}

	/// `Other` is also what `?` makes of any boxed error. Only the marker types name the block.
	#[test]
	fn unrelated_boxed_import_error_does_not_drop_the_sender() {
		let before = Instant::now();
		let (serving, sync) = sync_after_failed_import(|| {
			sp_consensus::Error::Other("inherent data provider failed".into())
		});

		assert!(!drops_a_peer(&sync));
		assert!(!sync.future_block_peers.is_paused(&serving, before));
	}

	#[test]
	fn unknown_parent_does_not_drop_the_sender() {
		let (client, mut sync) = idle_sync();
		let genesis = client.genesis.hash();
		let serving = PeerId::random();
		sync.add_peer(serving, genesis, 0);
		let target = header(1, genesis).hash();
		sync.queue_blocks
			.insert(target, QueuedBlock { origin: Some(serving), fork_target: None });
		sync.actions.clear();

		sync.on_blocks_processed(0, 1, vec![(Err(BlockImportError::UnknownParent), target)]);

		assert!(sync.actions.iter().all(|action| !matches!(action, SyncingAction::DropPeer(_))));
	}

	fn request_for_block(
		sync: &mut ChainSync<TestBlock, GenesisClient>,
		peer: PeerId,
		hash: H256,
	) -> Option<BlockRequest<TestBlock>> {
		sync.block_requests()
			.into_iter()
			.find(|(asked, request)| *asked == peer && request.from == FromBlock::Hash(hash))
			.map(|(_, request)| request)
	}

	/// A peer announces block 1 without making it its best block, and serves it when asked.
	/// Returns sync with the block queued for import, the peer and the hash of the block.
	fn sync_with_queued_side_fork_block() -> (ChainSync<TestBlock, GenesisClient>, PeerId, H256) {
		let (client, mut sync) = idle_sync();
		let genesis = client.genesis.hash();
		let announcing = PeerId::random();
		sync.add_peer(announcing, genesis, 0);

		let block = block_data(header(1, genesis));
		let hash = block.hash;
		let header = block.header.clone().expect("the block has a header");
		let announce = BlockAnnounce { header, state: None, data: None };
		let _ = sync.on_validated_block_announce(false, announcing, &announce);

		let request = request_for_block(&mut sync, announcing, hash)
			.expect("the announced block is requested");
		sync.on_block_data(
			&announcing,
			Some(request),
			BlockResponse::<TestBlock> { id: 0, blocks: vec![block] },
		)
		.unwrap();
		assert!(sync.queue_blocks.contains_key(&hash));
		(sync, announcing, hash)
	}

	fn report_as_future_block(sync: &mut ChainSync<TestBlock, GenesisClient>, hash: H256) {
		let future_block = sp_consensus::Error::Other(Box::new(FutureBlock));
		sync.on_blocks_processed(0, 1, vec![(Err(BlockImportError::Other(future_block)), hash)]);
	}

	/// A block the peer announces without making it its best block is requested through a
	/// fork target, which is dropped once the block is queued. When the peer's best block is
	/// already known here, nothing else leads back to the announced block.
	#[test]
	fn future_block_on_a_side_fork_is_requested_again_after_the_pause() {
		let (mut sync, announcing, hash) = sync_with_queued_side_fork_block();

		report_as_future_block(&mut sync, hash);
		assert!(request_for_block(&mut sync, announcing, hash).is_none(), "the peer is paused");

		// The pause ends. No second announcement arrives.
		sync.future_block_peers = FutureBlockPeers::new();
		assert!(request_for_block(&mut sync, announcing, hash).is_some());
	}

	/// A request to another peer empties `allowed_requests`, and no event puts the paused
	/// peer back when its pause ends.
	#[test]
	fn paused_peer_is_asked_after_its_pause_although_another_peer_was_asked_meanwhile() {
		let (mut sync, paused, hash) = sync_with_queued_side_fork_block();
		report_as_future_block(&mut sync, hash);
		let other = PeerId::random();
		sync.add_peer(other, H256::repeat_byte(9), 1);

		let asked: Vec<_> = sync.block_requests().into_iter().map(|(peer, _)| peer).collect();
		assert_eq!(asked, [other]);

		sync.future_block_peers = FutureBlockPeers::new();
		assert!(request_for_block(&mut sync, paused, hash).is_some());
	}

	/// `remove_peer` does not see a fork target whose block is queued.
	#[test]
	fn fork_target_of_a_disconnected_peer_is_not_put_back() {
		let (mut sync, announcing, hash) = sync_with_queued_side_fork_block();
		sync.remove_peer(&announcing);

		report_as_future_block(&mut sync, hash);
		assert!(sync.fork_targets.is_empty());
	}

	/// Queueing a block frees the place of its fork target under the cap, and the peer can
	/// fill it again before the import result arrives.
	#[test]
	fn fork_target_is_not_put_back_beyond_the_cap_of_its_peer() {
		let (mut sync, announcing, hash) = sync_with_queued_side_fork_block();
		for _ in 0..MAX_FORK_TARGETS_PER_PEER {
			unknown_fork_announcement(&mut sync, announcing, 1);
		}

		report_as_future_block(&mut sync, hash);
		assert_eq!(sync.fork_targets.len(), MAX_FORK_TARGETS_PER_PEER);
		assert!(!sync.fork_targets.contains_key(&hash));
	}

	/// A fork target is the last block of its batch, and the queue does not try the blocks
	/// behind a failed one.
	#[test]
	fn fork_target_behind_a_future_block_is_kept() {
		let kept_after = |error: fn() -> sp_consensus::Error| {
			let (client, mut sync) = idle_sync();
			let peer = PeerId::random();
			sync.add_peer(peer, client.genesis.hash(), 0);
			let (parent, target) = (H256::repeat_byte(1), H256::repeat_byte(2));
			let mut fork_target = ForkTarget::new(target, 2, Some(parent));
			fork_target.peers.insert(peer);
			sync.queue_blocks
				.insert(parent, QueuedBlock { origin: Some(peer), fork_target: None });
			sync.queue_blocks
				.insert(target, QueuedBlock { origin: Some(peer), fork_target: Some(fork_target) });

			sync.on_blocks_processed(
				0,
				2,
				vec![
					(Err(BlockImportError::Other(error())), parent),
					(Err(BlockImportError::Cancelled), target),
				],
			);
			sync.fork_targets.contains_key(&target)
		};

		assert!(kept_after(|| sp_consensus::Error::Other(Box::new(FutureBlock))));
		assert!(!kept_after(|| {
			sp_consensus::Error::Other(Box::new(InvalidBlock::new("execution failed")))
		}));
	}

	#[test]
	fn response_must_be_filed_inside_the_requested_range() {
		let peer = PeerId::random();
		let within =
			|start, len| ensure_response_within_request::<TestBlock>(start, len, 6, Some(5), &peer);

		assert_eq!(within(6, 5), Ok(()));
		assert_eq!(within(9, 2), Ok(()));
		assert_eq!(within(5, 5), Err(BadPeer(peer, rep::NOT_REQUESTED)));
		assert_eq!(within(8, 5), Err(BadPeer(peer, rep::NOT_REQUESTED)));
		assert_eq!(within(1 << 31, 5), Err(BadPeer(peer, rep::NOT_REQUESTED)));
	}
	#[test]
	fn empty_unverified_state_response_is_rejected() {
		use crate::{
			schema::v1::StateResponse,
			strategy::state_sync::{ImportResult, StateSync, StateSyncProvider},
		};
		let client = Arc::new(GenesisClient::new());
		let mut state_sync = StateSync::<TestBlock, _>::new(
			client.clone(),
			client.genesis.clone(),
			None,
			None,
			true,
		);
		assert!(matches!(
			state_sync.import(StateResponse { entries: Vec::new(), proof: vec![1] }),
			ImportResult::BadResponse
		));
		assert!(!state_sync.is_complete());
		assert!(state_sync.next_request().start.is_empty());
	}

	#[test]
	fn unknown_fork_announcement_starts_ancestry_search() {
		let mut client = GenesisClient::new();
		client.best_number = 20;
		let mut sync = chain_sync(client, 1);
		sync.best_queued_number = 20;
		sync.best_queued_hash = H256::repeat_byte(20);
		let peer_id = PeerId::random();
		sync.add_peer(peer_id, sync.best_queued_hash, 20);
		let peer = sync.peers.get_mut(&peer_id).unwrap();
		peer.state = PeerSyncState::DownloadingNew(20);
		peer.common_number = 20;
		sync.actions.clear();
		let header = <<TestBlock as BlockT>::Header as HeaderT>::new(
			21,
			Default::default(),
			Default::default(),
			H256::repeat_byte(99),
			Default::default(),
		);
		let announce = BlockAnnounce { header, state: None, data: None };
		assert_eq!(
			sync.on_validated_block_announce(true, peer_id, &announce),
			Some((announce.header.hash(), 21)),
		);
		let peer = sync.peers.get(&peer_id).unwrap();
		assert!(matches!(peer.state, PeerSyncState::AncestorSearch { current: 20, .. }));
		assert_eq!(peer.common_number, 0);
		assert!(
			matches!(sync.actions.first(), Some(SyncingAction::CancelRequest { peer_id: id, .. }) if *id == peer_id)
		);
	}
	#[test]
	fn reset_sync_drops_a_gap_already_closed_by_the_database() {
		let mut sync = chain_sync(GenesisClient::new(), 1);
		sync.gap_sync =
			Some(GapSync { blocks: BlockCollection::new(), best_queued_number: 1, target: 10 });
		sync.reset_sync_start_point().unwrap();
		assert!(sync.gap_sync.is_none());
	}

	fn imported_blocks(sync: &ChainSync<TestBlock, GenesisClient>) -> usize {
		imported_block_numbers(sync).len()
	}

	fn announce(
		sync: &mut ChainSync<TestBlock, GenesisClient>,
		peer: PeerId,
		block: &BlockData<TestBlock>,
	) {
		let announce =
			BlockAnnounce { header: block.header.clone().unwrap(), state: None, data: None };
		let _ = sync.on_validated_block_announce(true, peer, &announce);
	}

	fn respond(
		sync: &mut ChainSync<TestBlock, GenesisClient>,
		peer: PeerId,
		blocks: &[BlockData<TestBlock>],
	) -> Result<(), BadPeer> {
		let (_, request) = sync.block_requests().pop().unwrap();
		let response =
			BlockResponse::<TestBlock> { id: 0, blocks: blocks.iter().rev().cloned().collect() };
		sync.on_block_data(&peer, Some(request), response)
	}

	/// A range whose lowest parent we do not have used to reach import, where `UnknownParent`
	/// restarted sync at no cost to the sender. The range is now dropped and the sender looks
	/// for its common block again. It is not penalised: a peer on a sibling fork sends the same.
	#[test]
	fn range_connecting_to_nothing_we_have_restarts_the_ancestor_search() {
		let (_, mut sync) = idle_sync();
		let chain = chained_blocks(H256::random(), 64, 64);
		let peer = PeerId::random();
		sync.add_peer(peer, chain[63].hash, 64);

		assert_eq!(respond(&mut sync, peer, &chain), Ok(()));
		assert_eq!(imported_blocks(&sync), 0);
		assert_eq!(request_of(sync.block_requests(), peer), ancestry_request::<TestBlock>(0));
		assert!(matches!(sync.peers[&peer].state, PeerSyncState::AncestorSearch { .. }));
		assert_eq!(sync.blocks.needed_blocks(PeerId::random(), 64, 64, 0, 1, 200), Some(1..65));
	}

	/// `upper` is on another fork than `lower`. Its blocks 65 to 128 wait for the range below
	/// them, and it is already downloading 129 to 192 when that range arrives and shows they
	/// connect to nothing. That request is not about the dropped blocks, so it is left to
	/// finish, and only then does `upper` look for its common block.
	#[test]
	fn sender_of_dropped_blocks_finishes_its_request_in_flight_before_the_ancestor_search() {
		let mut sync = chain_sync(GenesisClient::new(), 1);
		let lower_chain = chained_blocks(sync.client.genesis.hash(), 192, 192);
		let upper_chain = chained_blocks(H256::random(), 192, 192);
		let (lower, upper) = (PeerId::random(), PeerId::random());
		sync.add_peer(lower, lower_chain[191].hash, 192);
		let lower_request = request_of(sync.block_requests(), lower);
		sync.add_peer(upper, upper_chain[191].hash, 192);
		let upper_request = request_of(sync.block_requests(), upper);
		let response = capped_response(&upper_chain, &upper_request, 64);
		sync.on_block_data(&upper, Some(upper_request), response).unwrap();
		let upper_request_in_flight = request_of(sync.block_requests(), upper);
		assert_eq!(sync.peers[&upper].state, PeerSyncState::DownloadingNew(129));

		let response = capped_response(&lower_chain, &lower_request, 64);
		sync.on_block_data(&lower, Some(lower_request), response).unwrap();
		assert_eq!(imported_block_numbers(&sync), (1..=64).collect::<Vec<_>>());
		assert_eq!(sync.peers[&upper].state, PeerSyncState::DownloadingNew(129));
		assert!(!sync
			.actions
			.iter()
			.any(|action| matches!(action, SyncingAction::CancelRequest { .. })));
		// The range in flight is still `upper`'s, and the dropped one is free to download again.
		assert_eq!(sync.blocks.needed_blocks(PeerId::random(), 64, 192, 64, 1, 200), Some(65..129));

		let response = capped_response(&upper_chain, &upper_request_in_flight, 64);
		assert_eq!(sync.on_block_data(&upper, Some(upper_request_in_flight), response), Ok(()));
		assert_eq!(request_of(sync.block_requests(), upper), ancestry_request::<TestBlock>(64));
		assert!(matches!(sync.peers[&upper].state, PeerSyncState::AncestorSearch { .. }));
		assert_eq!(sync.peers[&upper].common_number, 0);
	}

	/// Two miners find block 1. Ours is `a1`; the peer's `b1` is imported through the fork
	/// path and wins on work, so it becomes our best while `best_queued_hash` still names
	/// `a1`. The peer's `b2` extends a block we have and must import.
	#[test]
	fn block_extending_our_best_sibling_is_imported() {
		let (client, mut sync) = idle_sync();
		let genesis = client.genesis.hash();
		let mut a1 = header(1, genesis);
		a1.set_state_root(H256::repeat_byte(0xAA));
		let a1 = block_data(a1);
		let [b1, b2] = <[_; 2]>::try_from(chained_blocks(genesis, 2, 2)).unwrap();
		let peer = PeerId::random();
		sync.add_peer(peer, genesis, 0);
		sync.update_chain_info(&a1.hash, 1);

		announce(&mut sync, peer, &b1);
		assert_eq!(respond(&mut sync, peer, std::slice::from_ref(&b1)), Ok(()));
		assert_eq!(imported_blocks(&sync), 1);
		sync.update_chain_info(&b1.hash, 1);

		announce(&mut sync, peer, &b2);
		assert_eq!(respond(&mut sync, peer, std::slice::from_ref(&b2)), Ok(()));
		assert_eq!(imported_blocks(&sync), 2);
		assert!(sync.peers[&peer].state.is_available());
	}

	/// The route of a fork is followed down to the height of our finalized block and starts
	/// at a block we do not have, so the fork does not descend from our finalized chain.
	/// Nothing of it is imported and it is no longer asked for.
	#[test]
	fn fork_not_descending_from_our_finalized_block_is_dropped() {
		let (client, mut sync) = idle_sync();
		let peer = PeerId::random();
		sync.add_peer(peer, client.genesis.hash(), 0);

		let fork = chained_blocks(H256::random(), 3, 3);
		announce_fork(&mut sync, peer, &fork[2]);
		assert!(sync.fork_targets.contains_key(&fork[2].hash));

		let (_, request) = sync.block_requests().pop().unwrap();
		assert_eq!((&request.from, request.max), (&FromBlock::Hash(fork[1].hash), Some(2)));
		let response = capped_response(&fork, &request, MAX_BLOCKS_IN_RESPONSE);
		assert_eq!(sync.on_block_data(&peer, Some(request), response), Ok(()));
		assert!(sync.block_requests().is_empty());
		assert_eq!(imported_blocks(&sync), 0);
		assert!(sync.fork_targets.is_empty());
		assert!(sync.peers[&peer].state.is_available());
	}

	/// A sync whose best block is `best`, with finality still at genesis.
	fn sync_at(best: u64) -> ChainSync<TestBlock, GenesisClient> {
		let mut client = GenesisClient::new();
		client.best_number = best;
		let mut sync = chain_sync(client, 1);
		sync.best_queued_number = best;
		sync.best_queued_hash = H256::repeat_byte(2);
		sync
	}

	fn announce_fork(
		sync: &mut ChainSync<TestBlock, GenesisClient>,
		peer: PeerId,
		tip: &BlockData<TestBlock>,
	) {
		let announce =
			BlockAnnounce { header: tip.header.clone().unwrap(), state: None, data: None };
		assert_eq!(sync.on_validated_block_announce(false, peer, &announce), None);
	}

	/// We are at #`length` and `sources` peers announce the tip of a fork of `length` blocks
	/// on our genesis. A response holds at most `cap` blocks with bodies. Returns the sync
	/// and how many blocks each request asked for.
	fn download_fork(
		length: u64,
		sources: usize,
		cap: usize,
	) -> (ChainSync<TestBlock, GenesisClient>, Vec<u32>) {
		let mut sync = sync_at(length);
		let fork = chained_blocks(sync.client.genesis.hash(), length, length);
		for _ in 0..sources {
			let peer = PeerId::random();
			sync.add_peer(peer, sync.client.genesis.hash(), 0);
			announce_fork(&mut sync, peer, &fork[fork.len() - 1]);
		}

		let mut requests = VecDeque::from(sync.block_requests());
		let mut requested = Vec::new();
		// More requests than any download here takes.
		for _ in 0..1000 {
			let Some((peer, request)) = requests.pop_front() else { break };
			requested.push(request.max.unwrap());
			let response = capped_response(&fork, &request, cap);
			sync.on_block_data(&peer, Some(request), response).unwrap();
			requests.extend(sync.block_requests());
		}
		let imported_without_body = sync.actions.iter().any(|action| {
			matches!(action, SyncingAction::ImportBlocks { blocks, .. }
				if blocks.iter().any(|block| block.body.is_none()))
		});
		assert!(!imported_without_body);
		(sync, requested)
	}

	/// The serving peer answers with at most `MAX_BLOCKS_IN_RESPONSE` blocks. The headers of
	/// a longer fork are requested in two parts, down to our genesis, and then its blocks
	/// from there up, each response imported as it arrives.
	#[test]
	fn fork_longer_than_the_block_limit_of_a_response_is_downloaded_in_parts() {
		let (sync, requested) = download_fork(200, 1, MAX_BLOCKS_IN_RESPONSE);

		assert_eq!(requested, vec![128, 71, 64, 64, 64, 8]);
		assert_eq!(imported_block_numbers(&sync), (1..=200).collect::<Vec<_>>());
		assert!(sync.fork_targets.is_empty());
	}

	/// The serving peer also ends a response at its size limit, which large blocks reach
	/// after a few of them, here seven. The response cut short does not reach a block we
	/// have and is dropped, and the peer is asked for seven blocks at a time from then on.
	#[test]
	fn fork_larger_than_the_size_limit_of_a_response_is_downloaded_in_parts() {
		let (sync, requested) = download_fork(200, 1, 7);

		assert_eq!(requested, [vec![128, 71, 64], vec![7; 28], vec![4]].concat());
		assert_eq!(imported_block_numbers(&sync), (1..=200).collect::<Vec<_>>());
		assert!(sync.fork_targets.is_empty());
	}

	/// Our best block is #99 and finality is 99 blocks behind it, one short of the depth the
	/// runtime allows a reorganization. A fork from the finalized block up to #99 has blocks
	/// so large that five fill a response, and is downloaded in twenty of them.
	#[test]
	fn fork_of_large_blocks_as_deep_as_finality_is_behind_is_downloaded() {
		let (sync, requested) = download_fork(99, 1, 5);

		assert_eq!(requested, [vec![98, 64], vec![5; 19], vec![4]].concat());
		assert_eq!(imported_block_numbers(&sync), (1..=99).collect::<Vec<_>>());
		assert!(sync.fork_targets.is_empty());
	}

	/// The headers requested back to finality pass the block the fork starts from. The blocks
	/// are requested from the highest one we have, here #3 of 10, not from finality.
	#[test]
	fn fork_is_downloaded_from_the_highest_block_we_have() {
		let mut sync = sync_at(10);
		let fork = chained_blocks(sync.client.genesis.hash(), 10, 10);
		for block in &fork[..3] {
			sync.queue_blocks
				.insert(block.hash, QueuedBlock { origin: None, fork_target: None });
		}
		let peer = PeerId::random();
		sync.add_peer(peer, sync.client.genesis.hash(), 0);
		announce_fork(&mut sync, peer, &fork[9]);

		let mut requested = Vec::new();
		while let Some((_, request)) = sync.block_requests().pop() {
			requested.push(request.max.unwrap());
			let response = capped_response(&fork, &request, MAX_BLOCKS_IN_RESPONSE);
			sync.on_block_data(&peer, Some(request), response).unwrap();
		}
		assert_eq!(requested, vec![9, 7]);
		assert_eq!(imported_block_numbers(&sync), (4..=10).collect::<Vec<_>>());
	}

	/// Two peers are asked for the same headers and the same blocks before either has
	/// answered. The second copy of the headers must not be put below the first as if it
	/// were the lower part of the route, and no block is imported twice.
	#[test]
	fn fork_downloaded_from_two_peers_is_imported_once() {
		let (sync, requested) = download_fork(200, 2, MAX_BLOCKS_IN_RESPONSE);

		assert_eq!(requested, vec![128, 128, 71, 71, 64, 64, 64, 64, 64, 64, 8, 8]);
		assert_eq!(imported_block_numbers(&sync), (1..=200).collect::<Vec<_>>());
	}

	/// Nothing has verified the headers a route is made of, so they may claim any number.
	/// The route ends where the count from its target reaches finality, however high its
	/// lowest header claims to be.
	#[test]
	fn route_is_no_longer_than_the_blocks_between_its_target_and_finality() {
		let (client, mut sync) = idle_sync();
		let peer = PeerId::random();
		sync.add_peer(peer, client.genesis.hash(), 0);
		let mut parent_hash = H256::random();
		let fork: Vec<_> = [997, 998, 999, 1000, 3]
			.into_iter()
			.map(|number| {
				let block = block_data(header(number, parent_hash));
				parent_hash = block.hash;
				block
			})
			.collect();
		announce_fork(&mut sync, peer, &fork[4]);

		let mut requested = Vec::new();
		for _ in 0..fork.len() {
			let Some((_, request)) = sync.block_requests().pop() else { break };
			requested.push(request.max.unwrap());
			let response = capped_response(&fork, &request, MAX_BLOCKS_IN_RESPONSE);
			sync.on_block_data(&peer, Some(request), response).unwrap();
		}
		assert_eq!(requested, vec![2]);
		assert!(sync.fork_targets.is_empty());
		assert_eq!(imported_blocks(&sync), 0);
	}

	/// Finality is 100,000 blocks behind, so no route ends for reaching it, and ten peers
	/// each serve the headers of a fork of their own that reaches no block we have. Their
	/// routes together never hold more than `MAX_FORK_ROUTE_BLOCKS` hashes: the fork with
	/// the longest is given up, and the others go on.
	#[test]
	fn routes_of_the_forks_of_all_peers_share_one_budget() {
		let mut sync = sync_at(100_000);
		let forks: HashMap<_, _> = (0..10)
			.map(|_| {
				let peer = PeerId::random();
				sync.add_peer(peer, sync.client.genesis.hash(), 0);
				let fork = chained_blocks(H256::random(), 100_000, 8192);
				announce_fork(&mut sync, peer, &fork[fork.len() - 1]);
				(peer, fork)
			})
			.collect();

		let mut requests = VecDeque::from(sync.block_requests());
		let mut most_hashes = 0;
		// The routes outgrow the budget with the 513th response, and the forks hold enough
		// headers for 630.
		for _ in 0..560 {
			let Some((peer, request)) = requests.pop_front() else { break };
			let response = capped_response(&forks[&peer], &request, MAX_BLOCKS_IN_RESPONSE);
			sync.on_block_data(&peer, Some(request), response).unwrap();
			most_hashes = most_hashes.max(sync.fork_route_blocks());
			requests.extend(sync.block_requests());
		}
		assert_eq!(most_hashes, MAX_FORK_ROUTE_BLOCKS - 108);
		assert_eq!(sync.fork_targets.len(), 9);
		assert_eq!(requests.len(), 9);
		assert_eq!(imported_blocks(&sync), 0);
	}

	/// A fork announced by `peers` with a route of `blocks` hashes.
	fn fork_with_route(
		sync: &mut ChainSync<TestBlock, GenesisClient>,
		peers: &[PeerId],
		blocks: usize,
	) -> H256 {
		let hash = H256::random();
		let mut target = ForkTarget::<TestBlock>::new(hash, 100_000, None);
		target.route = (1..blocks).map(|_| H256::random()).chain([hash]).collect();
		target.peers.extend(peers);
		sync.fork_targets.insert(hash, target);
		hash
	}

	/// One peer announces four forks and another a single fork with a longer route than any
	/// of them. The four hold more hashes together, so it is one of them that is given up
	/// when the routes outgrow `MAX_FORK_ROUTE_BLOCKS`.
	#[test]
	fn fork_is_given_up_by_the_peer_whose_forks_hold_the_most_hashes() {
		let mut sync = sync_at(100_000);
		let (peer_of_many, peer_of_one) = (PeerId::random(), PeerId::random());
		for _ in 0..4 {
			fork_with_route(&mut sync, &[peer_of_many], 10_000);
		}
		let longest = fork_with_route(&mut sync, &[peer_of_one], 30_000);

		sync.limit_fork_routes();
		assert_eq!(sync.fork_route_blocks(), 60_000);
		assert!(sync.fork_targets.contains_key(&longest));
	}

	/// Both peers announced the fork with the longest route, and one of them enough others
	/// to outgrow `MAX_FORK_ROUTE_BLOCKS`. That peer loses the fork, and the other goes on
	/// downloading it.
	#[test]
	fn fork_of_two_peers_stays_with_the_one_whose_forks_hold_fewer_hashes() {
		let mut sync = sync_at(100_000);
		let (peer_of_many, peer_of_one) = (PeerId::random(), PeerId::random());
		for _ in 0..4 {
			fork_with_route(&mut sync, &[peer_of_many], 10_000);
		}
		let shared = fork_with_route(&mut sync, &[peer_of_many, peer_of_one], 30_000);

		sync.limit_fork_routes();
		assert_eq!(sync.fork_route_blocks(), 60_000);
		assert_eq!(sync.fork_targets[&shared].peers, HashSet::from([peer_of_one]));
	}

	fn route_capacity(sync: &ChainSync<TestBlock, GenesisClient>) -> usize {
		sync.fork_targets.values().map(|target| target.route.capacity()).sum()
	}

	/// Two peers serve forks of 200 and 300 blocks on our genesis. Their routes grow with
	/// the headers, shrink as the blocks are queued, and one is cut where finality passes
	/// its start. `MAX_FORK_ROUTE_BLOCKS` counts the hashes of the routes, so at no point
	/// do they keep memory for more.
	#[test]
	fn routes_keep_no_memory_for_the_hashes_that_left_them() {
		let mut sync = sync_at(300);
		let chain = chained_blocks(sync.client.genesis.hash(), 300, 300);
		for tip in [200, 300] {
			let peer = PeerId::random();
			sync.add_peer(peer, sync.client.genesis.hash(), 0);
			announce_fork(&mut sync, peer, &chain[tip - 1]);
		}

		// Five responses carry the headers, and three the blocks up to #128.
		let mut requests = VecDeque::new();
		for _ in 0..8 {
			requests.extend(sync.block_requests());
			let (peer, request) = requests.pop_front().unwrap();
			let response = capped_response(&chain, &request, MAX_BLOCKS_IN_RESPONSE);
			sync.on_block_data(&peer, Some(request), response).unwrap();
			assert_eq!(route_capacity(&sync), sync.fork_route_blocks());
		}
		assert_eq!(sync.fork_targets[&chain[199].hash].base(), (chain[127].hash, 128));
		assert!(sync.fork_targets[&chain[299].hash].base().1 < 120);

		Arc::get_mut(&mut sync.client).unwrap().finalized_number = 120;
		sync.block_requests();
		assert_eq!(sync.fork_targets[&chain[299].hash].base(), (chain[119].hash, 120));
		assert_eq!(route_capacity(&sync), sync.fork_route_blocks());
	}

	/// A fork target whose block is queued by a range download still has a long route. The
	/// queued block keeps the target, to put it back if the block is from the future, but
	/// not the route.
	#[test]
	fn queued_fork_target_does_not_keep_its_route() {
		let mut sync = sync_at(100_000);
		let hash = fork_with_route(&mut sync, &[PeerId::random()], 10_000);

		let queued = sync.on_block_queued(&hash, 100_000).unwrap();
		assert_eq!(queued.route.capacity(), 1);
	}

	/// The headers of a fork are requested from its tip down, and before they reach a block
	/// we have, we finalize a block of the fork above the lowest header received. The fork
	/// descends from what we finalized, so its blocks are requested from there up.
	#[test]
	fn fork_holding_the_block_we_finalized_is_downloaded_from_there_up() {
		let mut sync = sync_at(200);
		let peer = PeerId::random();
		sync.add_peer(peer, sync.client.genesis.hash(), 0);
		let fork = chained_blocks(sync.client.genesis.hash(), 200, 200);
		announce_fork(&mut sync, peer, &fork[199]);
		let (_, request) = sync.block_requests().remove(0);
		let headers = capped_response(&fork, &request, MAX_BLOCKS_IN_RESPONSE);
		sync.on_block_data(&peer, Some(request), headers).unwrap();
		assert_eq!(sync.fork_targets[&fork[199].hash].base(), (fork[70].hash, 71));

		Arc::get_mut(&mut sync.client).unwrap().finalized_number = 100;
		sync.queue_blocks
			.insert(fork[99].hash, QueuedBlock { origin: None, fork_target: None });

		let requests = sync.block_requests();
		assert_eq!(requested_block_counts(&requests), vec![64]);
		assert_eq!(requests[0].1.from, FromBlock::Hash(fork[163].hash));
		assert!(requests[0].1.fields.contains(BlockAttributes::BODY));
	}

	/// Answers `request` like a peer that can fit only `cap` blocks with bodies in one
	/// response.
	fn capped_response(
		chain: &[BlockData<TestBlock>],
		request: &BlockRequest<TestBlock>,
		cap: usize,
	) -> BlockResponse<TestBlock> {
		let top = match request.from {
			FromBlock::Number(number) => number as usize,
			FromBlock::Hash(hash) => chain.iter().position(|b| b.hash == hash).unwrap() + 1,
		};
		let with_bodies = request.fields.contains(BlockAttributes::BODY);
		let cap = if with_bodies { cap } else { MAX_BLOCKS_IN_RESPONSE };
		let len = cap.min(request.max.unwrap() as usize);
		let blocks = chain[top - len..top]
			.iter()
			.rev()
			.cloned()
			.map(|block| BlockData::<TestBlock> {
				body: block.body.filter(|_| with_bodies),
				..block
			})
			.collect();
		BlockResponse::<TestBlock> { id: 0, blocks }
	}

	/// Two peers download blocks 1 to 64 in parallel and can only fit the top 57 in a response.
	#[test]
	fn truncated_responses_to_parallel_requests_do_not_stall_sync() {
		let mut sync = chain_sync(GenesisClient::new(), 5);
		let chain = chained_blocks(sync.client.genesis.hash(), 64, 64);
		for _ in 0..2 {
			sync.add_peer(PeerId::random(), chain[63].hash, 64);
		}

		let mut requests = VecDeque::from(sync.block_requests());
		assert_eq!(requests.len(), 2);
		for _ in 0..8 {
			let Some((peer, request)) = requests.pop_front() else { break };
			let response = capped_response(&chain, &request, 57);
			sync.on_block_data(&peer, Some(request), response).unwrap();
			requests.extend(sync.block_requests());
		}

		let imported: Vec<_> = sync
			.actions
			.iter()
			.filter_map(|action| match action {
				SyncingAction::ImportBlocks { blocks, .. } => Some(blocks),
				_ => None,
			})
			.flatten()
			.map(|block| *block.header.as_ref().unwrap().number())
			.collect();
		assert_eq!(imported, (1..=64).collect::<Vec<_>>());
	}

	/// A non-best announcement of a never-seen block, as a peer may send at any rate.
	fn unknown_fork_announcement(
		sync: &mut ChainSync<TestBlock, GenesisClient>,
		peer_id: PeerId,
		number: u64,
	) {
		let announce =
			BlockAnnounce { header: header(number, H256::random()), state: None, data: None };
		assert_eq!(sync.on_validated_block_announce(false, peer_id, &announce), None);
	}

	/// `fork_sync_request()` never requests a fork more than `max_blocks_per_request`
	/// ahead, and nothing but a disconnect would ever remove it, so it is not recorded.
	#[test]
	fn far_future_fork_announcement_is_not_recorded() {
		let mut sync = chain_sync(GenesisClient::new(), 1);
		let peer_id = PeerId::random();
		sync.add_peer(peer_id, sync.best_queued_hash, 0);

		unknown_fork_announcement(&mut sync, peer_id, 64);
		assert!(sync.fork_targets.is_empty());
		unknown_fork_announcement(&mut sync, peer_id, 1_000_000);
		assert!(sync.fork_targets.is_empty());

		unknown_fork_announcement(&mut sync, peer_id, 63);
		assert_eq!(sync.fork_targets.len(), 1);
		assert!(matches!(sync.peers[&peer_id].state, PeerSyncState::Available));
	}

	/// A peer announcing fabricated forks within reach can hold at most
	/// `MAX_FORK_TARGETS_PER_PEER` of them, without crowding out other peers' forks.
	#[test]
	fn fork_targets_from_one_peer_are_capped() {
		let mut sync = chain_sync(GenesisClient::new(), 1);
		let attacker = PeerId::random();
		let honest = PeerId::random();
		sync.add_peer(attacker, sync.best_queued_hash, 0);
		sync.add_peer(honest, sync.best_queued_hash, 0);

		for _ in 0..(MAX_FORK_TARGETS_PER_PEER * 4) {
			unknown_fork_announcement(&mut sync, attacker, 1);
		}
		assert_eq!(sync.fork_targets.len(), MAX_FORK_TARGETS_PER_PEER);
		assert_eq!(sync.fork_targets_announced_by(&attacker), MAX_FORK_TARGETS_PER_PEER);

		unknown_fork_announcement(&mut sync, honest, 1);
		assert_eq!(sync.fork_targets.len(), MAX_FORK_TARGETS_PER_PEER + 1);
		assert_eq!(sync.fork_targets_announced_by(&honest), 1);

		// A target completes, freeing a slot.
		let completed = *sync
			.fork_targets
			.iter()
			.find(|(_, target)| target.peers.contains(&attacker))
			.map(|(hash, _)| hash)
			.unwrap();
		sync.on_block_queued(&completed, 1);
		unknown_fork_announcement(&mut sync, attacker, 1);
		assert_eq!(sync.fork_targets_announced_by(&attacker), MAX_FORK_TARGETS_PER_PEER);

		sync.remove_peer(&attacker);
		assert_eq!(sync.fork_targets.len(), 1);
	}

	/// `peer_id` announces a new best block at #1 with an unknown parent, which starts an
	/// ancestor search, then answers the search (mismatch above genesis, match at genesis)
	/// until it completes and records the announced block as a stale fork.
	fn announce_best_fork_through_ancestor_search(
		sync: &mut ChainSync<TestBlock, GenesisClient>,
		peer_id: PeerId,
	) {
		let announce = BlockAnnounce { header: header(1, H256::random()), state: None, data: None };
		assert_eq!(
			sync.on_validated_block_announce(true, peer_id, &announce),
			Some((announce.header.hash(), 1)),
		);
		while let PeerSyncState::AncestorSearch { current, .. } = sync.peers[&peer_id].state {
			// Ancestry answers are header-only. `block_data` rewrites the extrinsics
			// root so an empty body matches, which would change the hash of a header
			// the client already has.
			let ours = if current == 0 {
				sync.client.genesis.clone()
			} else {
				header(current, H256::random())
			};
			let hash = ours.hash();
			sync.on_block_data(
				&peer_id,
				Some(ancestry_request::<TestBlock>(current)),
				BlockResponse::<TestBlock> {
					id: 0,
					blocks: vec![BlockData::<TestBlock> {
						hash,
						header: Some(ours),
						body: None,
						indexed_body: None,
						receipt: None,
						message_queue: None,
						justification: None,
						justifications: None,
					}],
				},
			)
			.unwrap();
		}
	}

	/// A best-block announcement with an unknown parent bypasses the direct insertion and
	/// adds its fork target when the ancestor search completes; the same peer can repeat that
	/// cycle indefinitely, so it is bounded by the same cap.
	#[test]
	fn fork_targets_added_after_ancestor_search_are_capped() {
		let mut client = GenesisClient::new();
		client.best_number = 2;
		let mut sync = chain_sync(client, 1);
		sync.best_queued_number = 2;
		sync.best_queued_hash = H256::repeat_byte(2);
		let peer_id = PeerId::random();
		sync.add_peer(peer_id, sync.client.genesis.hash(), 0);

		for completed in 1..=(MAX_FORK_TARGETS_PER_PEER * 2) {
			announce_best_fork_through_ancestor_search(&mut sync, peer_id);
			assert!(matches!(sync.peers[&peer_id].state, PeerSyncState::Available));
			assert_eq!(sync.fork_targets.len(), completed.min(MAX_FORK_TARGETS_PER_PEER));
		}
		assert!(sync
			.fork_targets
			.values()
			.all(|target| target.number == 1 && target.route.len() == 1));
	}

	/// Announcing a fork another peer is already downloading attaches the announcer as a
	/// source. A persistent peer at its cap must not be able to keep alive targets created by
	/// a rotating accomplice, or the map would again grow beyond the connected peers' quota.
	#[test]
	fn peer_at_its_cap_cannot_adopt_forks_being_downloaded_from_others() {
		let mut client = GenesisClient::new();
		client.best_number = 2;
		let mut sync = chain_sync(client, 1);
		sync.best_queued_number = 2;
		sync.best_queued_hash = H256::repeat_byte(2);
		let genesis_hash = sync.client.genesis.hash();
		let persistent = PeerId::random();
		sync.add_peer(persistent, genesis_hash, 0);
		for _ in 0..MAX_FORK_TARGETS_PER_PEER {
			unknown_fork_announcement(&mut sync, persistent, 1);
		}

		for _ in 0..8 {
			let accomplice = PeerId::random();
			sync.add_peer(accomplice, genesis_hash, 0);
			let header = header(1, H256::random());
			let announce = BlockAnnounce { header: header.clone(), state: None, data: None };
			assert_eq!(sync.on_validated_block_announce(false, accomplice, &announce), None);
			sync.peers.get_mut(&accomplice).unwrap().state =
				PeerSyncState::DownloadingStale(header.hash());
			assert!(sync.is_already_downloading(&header.hash()));

			assert_eq!(sync.on_validated_block_announce(false, persistent, &announce), None);
			sync.remove_peer(&accomplice);
			assert_eq!(sync.fork_targets.len(), MAX_FORK_TARGETS_PER_PEER);
		}
	}

	/// Pruning the fork targets costs a database lookup per target, so it happens once per
	/// pass of `block_requests()`, not once per connected peer.
	#[test]
	fn fork_targets_are_pruned_once_per_pass() {
		let mut sync = chain_sync(GenesisClient::new(), 1);
		let announcer = PeerId::random();
		sync.add_peer(announcer, sync.best_queued_hash, 0);
		for _ in 0..24 {
			sync.add_peer(PeerId::random(), sync.best_queued_hash, 0);
		}
		for _ in 0..MAX_FORK_TARGETS_PER_PEER {
			unknown_fork_announcement(&mut sync, announcer, 2);
		}
		sync.allowed_requests.set_all();

		sync.client.block_status_calls.store(0, Ordering::Relaxed);
		let requests = sync.block_requests();

		// One request for one of the announcer's forks, whose parent is looked up as well.
		assert_eq!(requests.len(), 1);
		assert_eq!(requests[0].0, announcer);
		assert_eq!(
			sync.client.block_status_calls.load(Ordering::Relaxed),
			MAX_FORK_TARGETS_PER_PEER + 1
		);
	}

	/// `block_requests()` runs on every engine event, and an announcement from a busy peer
	/// leaves it allowed without producing a request, so pruning must not happen until some
	/// peer actually gets as far as requesting a fork.
	#[test]
	fn fork_targets_are_not_pruned_while_no_peer_can_request_them() {
		let mut sync = chain_sync(GenesisClient::new(), 1);
		let announcer = PeerId::random();
		sync.add_peer(announcer, sync.best_queued_hash, 0);
		for _ in 0..MAX_FORK_TARGETS_PER_PEER {
			unknown_fork_announcement(&mut sync, announcer, 1);
		}
		sync.peers.get_mut(&announcer).unwrap().state =
			PeerSyncState::DownloadingStale(H256::random());
		unknown_fork_announcement(&mut sync, announcer, 1);
		assert!(!sync.allowed_requests.is_empty());

		sync.client.block_status_calls.store(0, Ordering::Relaxed);
		for _ in 0..100 {
			assert!(sync.block_requests().is_empty());
		}
		assert_eq!(sync.client.block_status_calls.load(Ordering::Relaxed), 0);
	}

	/// Starting an ancestor search lowers the peer's common number to the finalized block.
	/// Abandoning the search on a failed request used to leave the peer available with that
	/// common number, so its next block request re-downloaded the chain from the finalized
	/// block, 86k blocks below our best on mainnet.
	#[test]
	fn failed_ancestry_request_is_retried_instead_of_downloading_from_the_finalized_block() {
		let mut client = GenesisClient::new();
		client.best_number = 20;
		let mut sync = chain_sync(client, 1);
		sync.best_queued_number = 20;
		sync.best_queued_hash = H256::repeat_byte(20);
		let peer_id = PeerId::random();
		sync.add_peer(peer_id, sync.best_queued_hash, 20);
		let peer = sync.peers.get_mut(&peer_id).unwrap();
		peer.state = PeerSyncState::Available;
		peer.common_number = 20;
		let announce =
			BlockAnnounce { header: header(21, H256::random()), state: None, data: None };
		assert_eq!(
			sync.on_validated_block_announce(true, peer_id, &announce),
			Some((announce.header.hash(), 21)),
		);
		assert!(matches!(sync.peers[&peer_id].state, PeerSyncState::AncestorSearch { .. }));
		assert_eq!(sync.peers[&peer_id].common_number, 0);
		sync.actions.clear();

		sync.on_request_failed(&peer_id, &RequestFailure::Refused);

		assert!(matches!(
			sync.peers[&peer_id].state,
			PeerSyncState::AncestorSearch { current: 20, .. }
		));
		assert!(
			matches!(sync.actions.as_slice(), [SyncingAction::StartRequest { peer_id: id, .. }] if *id == peer_id)
		);
		assert!(sync.block_requests().is_empty());
	}

	fn requested_block_counts(requests: &[(PeerId, BlockRequest<TestBlock>)]) -> Vec<u32> {
		requests.iter().map(|(_, request)| request.max.unwrap()).collect()
	}

	fn request_of(
		requests: Vec<(PeerId, BlockRequest<TestBlock>)>,
		peer: PeerId,
	) -> BlockRequest<TestBlock> {
		requests.into_iter().find(|(id, _)| *id == peer).unwrap().1
	}

	fn blocks_per_request(sync: &ChainSync<TestBlock, GenesisClient>, peer: &PeerId) -> u32 {
		sync.peers[peer].blocks_per_request
	}

	/// A request that times out is too big for the link to that peer; later requests to it
	/// ask for at most half of it, and every fully answered request lets them grow back by one
	/// block. Other peers are asked as before.
	#[test]
	fn timed_out_request_halves_the_peers_blocks_per_request_until_answers_grow_it_back() {
		let mut sync = chain_sync(GenesisClient::new(), 1);
		let chain = chained_blocks(sync.client.genesis.hash(), 200, 200);
		let slow = PeerId::random();
		let other = PeerId::random();
		sync.add_peer(slow, chain[199].hash, 200);
		sync.add_peer(other, chain[199].hash, 200);
		assert_eq!(requested_block_counts(&sync.block_requests()), vec![64, 64]);

		sync.on_request_failed(&slow, &RequestFailure::Network(OutboundFailure::Timeout));
		assert_eq!(blocks_per_request(&sync, &slow), 32);
		assert_eq!(blocks_per_request(&sync, &other), 64);
		sync.on_request_failed(&other, &RequestFailure::Refused);
		assert_eq!(blocks_per_request(&sync, &other), 64);

		let requests = sync.block_requests();
		assert_eq!(request_of(requests.clone(), slow).max, Some(32));
		assert_eq!(request_of(requests.clone(), other).max, Some(64));
		let request = request_of(requests, slow);
		let response = capped_response(&chain, &request, 64);
		sync.on_block_data(&slow, Some(request), response).unwrap();
		assert_eq!(blocks_per_request(&sync, &slow), 33);
		assert_eq!(requested_block_counts(&sync.block_requests()), vec![33]);
	}

	fn imported_block_numbers(sync: &ChainSync<TestBlock, GenesisClient>) -> Vec<u64> {
		sync.actions
			.iter()
			.filter_map(|action| match action {
				SyncingAction::ImportBlocks { blocks, .. } => Some(blocks),
				_ => None,
			})
			.flatten()
			.map(|block| *block.header.as_ref().unwrap().number())
			.collect()
	}

	/// Two peers downloading blocks 1 to 64 in parallel, `slow` first; `slow`'s request has
	/// timed out and been retried. Returns the chain and the two peers' outstanding requests.
	fn parallel_download_with_one_timeout(
		sync: &mut ChainSync<TestBlock, GenesisClient>,
		slow: PeerId,
		other: PeerId,
	) -> (Vec<BlockData<TestBlock>>, BlockRequest<TestBlock>, BlockRequest<TestBlock>) {
		let chain = chained_blocks(sync.client.genesis.hash(), 200, 200);
		sync.add_peer(slow, chain[199].hash, 200);
		sync.add_peer(other, chain[199].hash, 200);
		let mut requests = sync.block_requests();
		assert_eq!(requested_block_counts(&requests), vec![64, 64]);
		let other_request =
			requests.remove(requests.iter().position(|(peer, _)| *peer == other).unwrap()).1;

		sync.on_request_failed(&slow, &RequestFailure::Network(OutboundFailure::Timeout));
		let mut retries = sync.block_requests();
		assert_eq!(retries.len(), 1);
		let (_, slow_request) = retries.remove(0);
		(chain, slow_request, other_request)
	}

	/// The retry after a timeout must not pick up the other peer's 64-block range at full
	/// size, or the reduced request size would never reach the wire while the range is kept
	/// alive; it takes the top half of it as its own range. Each peer's retry is scheduled
	/// right after its own failure.
	#[test]
	fn retry_after_a_timeout_takes_only_the_top_of_a_range_another_peer_still_downloads() {
		let mut sync = chain_sync(GenesisClient::new(), 5);
		let (slow, other) = (PeerId::random(), PeerId::random());
		let (chain, slow_request, _) = parallel_download_with_one_timeout(&mut sync, slow, other);
		assert_eq!(slow_request.from, FromBlock::Number(64));
		assert_eq!(slow_request.max, Some(32));

		sync.on_request_failed(&other, &RequestFailure::Network(OutboundFailure::Timeout));
		let mut retries = sync.block_requests();
		assert_eq!(retries.len(), 1);
		let (_, other_request) = retries.remove(0);
		assert_eq!(other_request.from, FromBlock::Number(32));
		assert_eq!(other_request.max, Some(32));

		let response = capped_response(&chain, &slow_request, 64);
		sync.on_block_data(&slow, Some(slow_request), response).unwrap();
		let response = capped_response(&chain, &other_request, 64);
		sync.on_block_data(&other, Some(other_request), response).unwrap();
		assert_eq!(imported_block_numbers(&sync), (1..=64).collect::<Vec<_>>());
	}

	/// The other peer's request was made before the split, so its response covers the whole
	/// of blocks 1 to 64: all of them are imported without waiting for the slow peer, and its
	/// later answer adds nothing.
	#[test]
	fn full_response_to_a_request_made_before_its_range_was_split_is_imported_once() {
		let mut sync = chain_sync(GenesisClient::new(), 5);
		let (slow, other) = (PeerId::random(), PeerId::random());
		let (chain, slow_request, other_request) =
			parallel_download_with_one_timeout(&mut sync, slow, other);

		let response = capped_response(&chain, &other_request, 64);
		sync.on_block_data(&other, Some(other_request), response).unwrap();
		assert_eq!(imported_block_numbers(&sync), (1..=64).collect::<Vec<_>>());
		let response = capped_response(&chain, &slow_request, 64);
		sync.on_block_data(&slow, Some(slow_request), response).unwrap();
		assert_eq!(imported_block_numbers(&sync), (1..=64).collect::<Vec<_>>());
	}

	/// A peer withholding the answer to a request cropped at its best block, here a single
	/// block, throttles the requests made to it and nobody else's.
	#[test]
	fn withholding_peer_throttles_only_itself() {
		let mut sync = chain_sync(GenesisClient::new(), 1);
		let chain = chained_blocks(sync.client.genesis.hash(), 200, 200);
		let (withholding, other) = (PeerId::random(), PeerId::random());
		sync.add_peer(withholding, chain[0].hash, 1);
		assert_eq!(requested_block_counts(&sync.block_requests()), vec![1]);
		sync.add_peer(other, chain[199].hash, 200);
		assert_eq!(requested_block_counts(&sync.block_requests()), vec![64]);

		sync.on_request_failed(&withholding, &RequestFailure::Network(OutboundFailure::Timeout));
		assert_eq!(blocks_per_request(&sync, &withholding), 1);
		assert_eq!(blocks_per_request(&sync, &other), 64);
	}

	/// A gap of 48 blocks is requested whole under a limit of 64; when that times out the
	/// next request for it asks for half, so a link too slow for 48 blocks still closes it.
	#[test]
	fn cropped_gap_request_shrinks_after_a_timeout() {
		let mut sync = chain_sync(GenesisClient::new(), 1);
		let chain = chained_blocks(sync.client.genesis.hash(), 48, 48);
		sync.best_queued_number = 48;
		sync.best_queued_hash = chain[47].hash;
		sync.gap_sync =
			Some(GapSync { blocks: BlockCollection::new(), best_queued_number: 0, target: 48 });
		let peer_id = PeerId::random();
		sync.add_peer(peer_id, chain[47].hash, 48);
		let peer = sync.peers.get_mut(&peer_id).unwrap();
		peer.state = PeerSyncState::Available;
		peer.common_number = 48;
		assert_eq!(requested_block_counts(&sync.block_requests()), vec![48]);
		assert!(matches!(sync.peers[&peer_id].state, PeerSyncState::DownloadingGap(_)));

		sync.on_request_failed(&peer_id, &RequestFailure::Network(OutboundFailure::Timeout));
		assert_eq!(requested_block_counts(&sync.block_requests()), vec![24]);
	}

	/// Only a validated answer with all the blocks asked for grows the request size: a short
	/// one proves nothing about a bigger transfer and an invalid one comes from a bad peer.
	#[test]
	fn only_a_full_valid_response_grows_the_blocks_per_request() {
		let mut sync = chain_sync(GenesisClient::new(), 1);
		let chain = chained_blocks(sync.client.genesis.hash(), 200, 200);
		let peer_id = PeerId::random();
		sync.add_peer(peer_id, chain[199].hash, 200);
		sync.peers.get_mut(&peer_id).unwrap().blocks_per_request = 32;

		let (_, request) = sync.block_requests().remove(0);
		assert_eq!(request.max, Some(32));
		let mut invalid = capped_response(&chain, &request, 64);
		invalid.blocks[1].hash = H256::random();
		assert!(sync.on_block_data(&peer_id, Some(request), invalid).is_err());
		assert_eq!(blocks_per_request(&sync, &peer_id), 32);

		let (_, request) = sync.block_requests().remove(0);
		let short = capped_response(&chain, &request, 10);
		sync.on_block_data(&peer_id, Some(request), short).unwrap();
		assert_eq!(blocks_per_request(&sync, &peer_id), 32);

		let (_, request) = sync.block_requests().remove(0);
		let full = capped_response(&chain, &request, 64);
		sync.on_block_data(&peer_id, Some(request), full).unwrap();
		assert_eq!(blocks_per_request(&sync, &peer_id), 33);
	}

	/// A request for the headers of a fork is retried whole after a timeout, and its timeout
	/// says nothing about requests for blocks.
	#[test]
	fn fork_headers_request_is_retried_whole_and_leaves_the_blocks_per_request_alone() {
		let mut client = GenesisClient::new();
		client.best_number = 2;
		let mut sync = chain_sync(client, 1);
		sync.best_queued_number = 2;
		sync.best_queued_hash = H256::repeat_byte(2);
		let peer_id = PeerId::random();
		sync.add_peer(peer_id, sync.client.genesis.hash(), 0);
		unknown_fork_announcement(&mut sync, peer_id, 3);

		let requests = sync.block_requests();
		assert_eq!(requested_block_counts(&requests), vec![2]);
		assert!(matches!(sync.peers[&peer_id].state, PeerSyncState::DownloadingStale(_)));

		sync.on_request_failed(&peer_id, &RequestFailure::Network(OutboundFailure::Timeout));
		assert_eq!(blocks_per_request(&sync, &peer_id), 64);
		assert_eq!(requested_block_counts(&sync.block_requests()), vec![2]);
	}

	/// A request for the blocks of a fork that times out is too big for the link to that
	/// peer, like a range request: the next one asks for half as many.
	#[test]
	fn timed_out_request_for_the_blocks_of_a_fork_halves_the_peers_blocks_per_request() {
		let mut sync = sync_at(100);
		let peer = PeerId::random();
		sync.add_peer(peer, sync.client.genesis.hash(), 0);
		let fork = chained_blocks(sync.client.genesis.hash(), 100, 100);
		announce_fork(&mut sync, peer, &fork[99]);
		let (_, request) = sync.block_requests().remove(0);
		let headers = capped_response(&fork, &request, MAX_BLOCKS_IN_RESPONSE);
		sync.on_block_data(&peer, Some(request), headers).unwrap();
		assert_eq!(requested_block_counts(&sync.block_requests()), vec![64]);

		sync.on_request_failed(&peer, &RequestFailure::Network(OutboundFailure::Timeout));
		assert_eq!(requested_block_counts(&sync.block_requests()), vec![32]);
	}

	#[test]
	fn oversized_header_or_digest_is_rejected_in_validate_blocks() {
		let peer = PeerId::random();
		let many_digests_header = <<TestBlock as BlockT>::Header as HeaderT>::new(
			1,
			Default::default(),
			Default::default(),
			H256::zero(),
			sp_runtime::generic::Digest {
				logs: vec![
					sp_runtime::generic::DigestItem::Other(Vec::new());
					MAX_HEADER_DIGEST_ITEMS + 1
				],
			},
		);
		let blocks = vec![block_data(many_digests_header)];
		assert_eq!(
			validate_blocks::<TestBlock>(&blocks, &peer, Some(descending_request(1, 1))),
			Err(BadPeer(peer, rep::BAD_BLOCK)),
		);

		let oversized_header = <<TestBlock as BlockT>::Header as HeaderT>::new(
			1,
			Default::default(),
			Default::default(),
			H256::zero(),
			sp_runtime::generic::Digest {
				logs: vec![sp_runtime::generic::DigestItem::Other(vec![
					0u8;
					MAX_ENCODED_HEADER_SIZE
				])],
			},
		);
		let blocks = vec![block_data(oversized_header.clone())];
		assert_eq!(
			validate_blocks::<TestBlock>(&blocks, &peer, Some(descending_request(1, 1))),
			Err(BadPeer(peer, rep::BAD_BLOCK)),
		);

		// Digest/header bounds run before `h.hash()` checks `FromBlock::Hash`, so even an
		// unrelated hash request fails with `BAD_BLOCK` rather than `NOT_REQUESTED`.
		let hash_request = BlockRequest::<TestBlock> {
			id: 0,
			fields: BlockAttributes::HEADER | BlockAttributes::BODY,
			from: FromBlock::Hash(H256::random()),
			direction: Direction::Descending,
			max: Some(1),
		};
		assert_eq!(
			validate_blocks::<TestBlock>(&blocks, &peer, Some(hash_request)),
			Err(BadPeer(peer, rep::BAD_BLOCK)),
		);
		assert_eq!(
			digest_encoded_size(oversized_header.digest()),
			oversized_header.digest().encode().len(),
		);
	}

	#[test]
	fn oversized_body_is_rejected_in_validate_blocks() {
		let peer = PeerId::random();
		let mut block = block_data(header(1, H256::zero()));
		block.body = Some(vec![TestXt::new_bare(MockCallU64(1)); MAX_EXTRINSICS_PER_BLOCK + 1]);
		let blocks = vec![block];
		assert_eq!(
			validate_blocks::<TestBlock>(&blocks, &peer, Some(descending_request(1, 1))),
			Err(BadPeer(peer, rep::BAD_BLOCK)),
		);
	}

	#[test]
	fn removing_peer_frees_its_unimported_buffered_blocks() {
		let mut sync = chain_sync(GenesisClient::new(), 1);
		let chain = chained_blocks(sync.client.genesis.hash(), 128, 128);
		let holder = PeerId::random();
		let attacker = PeerId::random();

		// `holder` claims the lowest range 1..65; `attacker` gets and fills 65..129.
		sync.add_peer(holder, chain[127].hash, 128);
		assert_eq!(sync.block_requests().len(), 1);

		sync.add_peer(attacker, chain[127].hash, 128);
		let (peer, request) = sync.block_requests().remove(0);
		assert_eq!(peer, attacker);

		let response = capped_response(&chain, &request, MAX_BLOCKS_IN_RESPONSE);
		sync.on_block_data(&attacker, Some(request), response).unwrap();
		assert!(sync.blocks.peer_buffered_bytes(&attacker) > 0);
		assert!(sync.blocks.buffered_bytes() > 0);

		sync.remove_peer(&attacker);
		assert_eq!(sync.blocks.peer_buffered_bytes(&attacker), 0);
		assert_eq!(sync.blocks.buffered_bytes(), 0);
	}
}
