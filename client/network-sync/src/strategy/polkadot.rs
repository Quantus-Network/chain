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

//! [`PolkadotSyncingStrategy`] is a proxy between [`crate::engine::SyncingEngine`]
//! and [`ChainSync`], the one syncing algorithm this node runs.

use crate::{
	block_relay_protocol::BlockDownloader,
	block_request_handler::MAX_BLOCKS_IN_RESPONSE,
	service::network::NetworkServiceHandle,
	strategy::{
		chain_sync::{ChainSync, ChainSyncMode},
		StrategyKey, SyncingAction, SyncingStrategy,
	},
	types::SyncStatus,
	LOG_TARGET,
};
use log::{debug, info};
use prometheus_endpoint::Registry;
use sc_client_api::{BlockBackend, ProofProvider};
use sc_consensus::{BlockImportError, BlockImportStatus};
use sc_network::{request_responses::RequestFailure, ProtocolName};
use sc_network_common::sync::{message::BlockAnnounce, SyncMode};
use sc_network_types::PeerId;
use sp_blockchain::{Error as ClientError, HeaderBackend, HeaderMetadata};
use sp_runtime::traits::{Block as BlockT, NumberFor};
use std::{any::Any, sync::Arc};

/// Corresponding `ChainSync` mode.
fn chain_sync_mode(sync_mode: SyncMode) -> ChainSyncMode {
	match sync_mode {
		SyncMode::Full | SyncMode::Warp => ChainSyncMode::Full,
		SyncMode::LightState { skip_proofs, storage_chain_mode } =>
			ChainSyncMode::LightState { skip_proofs, storage_chain_mode },
	}
}

/// Syncing configuration containing data for [`PolkadotSyncingStrategy`].
#[derive(Clone, Debug)]
pub struct PolkadotSyncingStrategyConfig<Block>
where
	Block: BlockT,
{
	/// Syncing mode.
	pub mode: SyncMode,
	/// The number of parallel downloads to guard against slow peers.
	pub max_parallel_downloads: u32,
	/// Maximum number of blocks to request.
	pub max_blocks_per_request: u32,
	/// Prometheus metrics registry.
	pub metrics_registry: Option<Registry>,
	/// Protocol name used to send out state requests
	pub state_request_protocol_name: ProtocolName,
	/// Block downloader
	pub block_downloader: Arc<dyn BlockDownloader<Block>>,
}

/// Proxy to the syncing strategy.
pub struct PolkadotSyncingStrategy<B: BlockT, Client> {
	chain_sync: ChainSync<B, Client>,
	peer_drop_threshold: u32,
	disable_major_sync_gating: bool,
}

impl<B: BlockT, Client> SyncingStrategy<B> for PolkadotSyncingStrategy<B, Client>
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
		self.chain_sync.add_peer(peer_id, best_hash, best_number);
	}

	fn remove_peer(&mut self, peer_id: &PeerId) {
		self.chain_sync.remove_peer(peer_id);
	}

	fn on_request_failed(&mut self, peer_id: &PeerId, failure: &RequestFailure) {
		self.chain_sync.on_request_failed(peer_id, failure);
	}

	fn on_validated_block_announce(
		&mut self,
		is_best: bool,
		peer_id: PeerId,
		announce: &BlockAnnounce<B::Header>,
	) -> Option<(B::Hash, NumberFor<B>)> {
		self.chain_sync.on_validated_block_announce(is_best, peer_id, announce)
	}

	fn set_sync_fork_request(&mut self, peers: Vec<PeerId>, hash: &B::Hash, number: NumberFor<B>) {
		self.chain_sync.set_sync_fork_request(peers, hash, number);
	}

	fn request_justification(&mut self, hash: &B::Hash, number: NumberFor<B>) {
		self.chain_sync.request_justification(hash, number);
	}

	fn clear_justification_requests(&mut self) {
		self.chain_sync.clear_justification_requests();
	}

	fn on_justification_import(&mut self, hash: B::Hash, number: NumberFor<B>, success: bool) {
		self.chain_sync.on_justification_import(hash, number, success);
	}

	fn on_generic_response(
		&mut self,
		peer_id: &PeerId,
		key: StrategyKey,
		protocol_name: ProtocolName,
		response: Box<dyn Any + Send>,
	) {
		self.chain_sync.on_generic_response(peer_id, key, protocol_name, response);
	}

	fn on_blocks_processed(
		&mut self,
		imported: usize,
		count: usize,
		results: Vec<(Result<BlockImportStatus<NumberFor<B>>, BlockImportError>, B::Hash)>,
	) {
		self.chain_sync.on_blocks_processed(imported, count, results);
	}

	fn on_block_finalized(&mut self, hash: &B::Hash, number: NumberFor<B>) {
		self.chain_sync.on_block_finalized(hash, number);
	}

	fn update_chain_info(&mut self, best_hash: &B::Hash, best_number: NumberFor<B>) {
		self.chain_sync.update_chain_info(best_hash, best_number);
	}

	fn is_major_syncing(&self) -> bool {
		self.chain_sync.status().state.is_major_syncing()
	}

	fn is_peer_drop_gated(&self, peer_id: &PeerId) -> bool {
		self.chain_sync.is_peer_drop_gated(peer_id)
	}

	fn num_peers(&self) -> usize {
		self.chain_sync.num_peers()
	}

	fn status(&self) -> SyncStatus<B> {
		self.chain_sync.status()
	}

	fn num_downloaded_blocks(&self) -> usize {
		self.chain_sync.num_downloaded_blocks()
	}

	fn num_sync_requests(&self) -> usize {
		self.chain_sync.num_sync_requests()
	}

	fn peer_drop_threshold(&self) -> u32 {
		self.peer_drop_threshold
	}

	fn disable_major_sync_gating(&self) -> bool {
		self.disable_major_sync_gating
	}

	fn set_peer_drop_threshold(&mut self, value: u32) {
		self.peer_drop_threshold = value;
	}

	fn set_disable_major_sync_gating(&mut self, disable: bool) {
		self.disable_major_sync_gating = disable;
		debug!(
			target: LOG_TARGET,
			"Strategy config updated: peer_drop_threshold={}, disable_major_sync_gating={}",
			self.peer_drop_threshold,
			self.disable_major_sync_gating
		);
	}

	fn actions(
		&mut self,
		network_service: &NetworkServiceHandle,
	) -> Result<Vec<SyncingAction<B>>, ClientError> {
		self.chain_sync.actions(network_service)
	}
}

impl<B: BlockT, Client> PolkadotSyncingStrategy<B, Client>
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
	/// Initialize a new syncing strategy.
	pub fn new(
		mut config: PolkadotSyncingStrategyConfig<B>,
		client: Arc<Client>,
	) -> Result<Self, ClientError> {
		if config.max_blocks_per_request > MAX_BLOCKS_IN_RESPONSE as u32 {
			info!(
				target: LOG_TARGET,
				"clamping maximum blocks per request to {MAX_BLOCKS_IN_RESPONSE}",
			);
			config.max_blocks_per_request = MAX_BLOCKS_IN_RESPONSE as u32;
		}

		let chain_sync = ChainSync::new(
			chain_sync_mode(config.mode),
			client,
			config.max_parallel_downloads,
			config.max_blocks_per_request,
			config.state_request_protocol_name,
			config.block_downloader,
			config.metrics_registry.as_ref(),
			std::iter::empty(),
		)?;
		Ok(Self { chain_sync, peer_drop_threshold: 20, disable_major_sync_gating: false })
	}
}
