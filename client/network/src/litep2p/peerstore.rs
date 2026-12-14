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

//! `Peerstore` implementation for `litep2p`.
//!
//! `Peerstore` is responsible for storing information about remote peers
//! such as their addresses, reputations, supported protocols etc.

use crate::{
	peer_store::{PeerStoreProvider, ProtocolHandle},
	service::{metrics::PeerStoreMetrics, traits::PeerStore},
	ObservedRole, ReputationChange,
};

use futures_timer::Delay;
use parking_lot::Mutex;
use prometheus_endpoint::Registry;

use sc_network_types::PeerId;

use std::{
	collections::{HashMap, HashSet},
	sync::Arc,
	time::{Duration, Instant},
};

/// Logging target for the file.
const LOG_TARGET: &str = "sub-libp2p::peerstore";

/// We don't accept nodes whose reputation is under this value.
pub const BANNED_THRESHOLD: i32 = 71 * (i32::MIN / 100);

/// Relative decrement of a reputation value that is applied every second. I.e., for inverse
/// decrement of 200 we decrease absolute value of the reputation by 1/200.
///
/// This corresponds to a factor of `k = 0.995`, where k = 1 - 1 / INVERSE_DECREMENT.
///
/// It takes ~ `ln(0.5) / ln(k)` seconds to reduce the reputation by half, or 138.63 seconds for the
/// values above.
///
/// In this setup:
/// - `i32::MAX` becomes 0 in exactly 3544 seconds, or approximately 59 minutes
/// - `i32::MIN` escapes the banned threshold in 69 seconds
const INVERSE_DECREMENT: i32 = 200;

/// Amount of time between the moment we last updated the [`PeerStore`] entry and the moment we
/// remove it, once the reputation value reaches 0.
const FORGET_AFTER: Duration = Duration::from_secs(3600);

/// Number of peers that are known only by their peer ID at which [`evict_discovered_peers`]
/// starts forgetting them.
///
/// Such peers are reported by remote nodes, e.g. in responses to Kademlia queries, so without a
/// limit a remote could grow the [`PeerStore`] for as long as the entries are remembered. The
/// limit matches the number of idle peers `litep2p` remembers addresses for: a peer it has
/// forgotten cannot be dialed.
const MAX_DISCOVERED_PEERS: usize = 4096;

/// Number of such peers left after an eviction. Evicting in batches amortizes the scan in
/// [`evict_discovered_peers`].
const DISCOVERED_PEERS_LOW_WATER: usize = MAX_DISCOVERED_PEERS - MAX_DISCOVERED_PEERS / 8;

/// Number of peers with a reputation or a role at which [`evict_encountered_peers`] starts
/// forgetting them.
///
/// A peer gets these by connecting to the local node, e.g. a role when its notification
/// substream opens and a reputation when it closes, so without a limit a remote that keeps
/// connecting with fresh peer IDs could grow the [`PeerStore`] for as long as the entries are
/// remembered.
const MAX_ENCOUNTERED_PEERS: usize = 4096;

/// Number of such peers left after an eviction. Evicting in batches amortizes the scan in
/// [`evict_encountered_peers`].
const ENCOUNTERED_PEERS_LOW_WATER: usize = MAX_ENCOUNTERED_PEERS - MAX_ENCOUNTERED_PEERS / 8;

/// Peer information.
#[derive(Debug, Clone, Copy)]
struct PeerInfo {
	/// Reputation of the peer.
	reputation: i32,

	/// Instant when the peer was last updated.
	last_updated: Instant,

	/// Role of the peer, if known.
	role: Option<ObservedRole>,
}

impl Default for PeerInfo {
	fn default() -> Self {
		Self { reputation: 0i32, last_updated: Instant::now(), role: None }
	}
}

impl PeerInfo {
	fn is_banned(&self) -> bool {
		self.reputation < BANNED_THRESHOLD
	}

	/// Whether nothing is known about the peer other than that it exists, in which case
	/// forgetting it only removes it from the candidates for outgoing connections.
	fn is_only_discovered(&self) -> bool {
		self.reputation == 0 && self.role.is_none()
	}

	fn add_reputation(&mut self, increment: i32) {
		self.reputation = self.reputation.saturating_add(increment);
		self.bump_last_updated();
	}

	fn decay_reputation(&mut self, seconds_passed: u64) {
		// Note that decaying the reputation value happens "on its own",
		// so we don't do `bump_last_updated()`.
		for _ in 0..seconds_passed {
			let mut diff = self.reputation / INVERSE_DECREMENT;
			if diff == 0 && self.reputation < 0 {
				diff = -1;
			} else if diff == 0 && self.reputation > 0 {
				diff = 1;
			}

			self.reputation = self.reputation.saturating_sub(diff);

			if self.reputation == 0 {
				break
			}
		}
	}

	fn bump_last_updated(&mut self) {
		self.last_updated = Instant::now();
	}
}

/// Forget `excess` of the peers that `evictable` selects, or all of them if there are fewer.
/// Which ones are forgotten is arbitrary.
fn evict_peers(
	peers: &mut HashMap<PeerId, PeerInfo>,
	excess: &mut usize,
	evictable: impl Fn(&PeerInfo) -> bool,
) {
	peers.retain(|_, info| {
		if *excess > 0 && evictable(info) {
			*excess -= 1;
			false
		} else {
			true
		}
	});
}

/// Make room for one more discovered peer by evicting peers that are only discovered, once
/// [`MAX_DISCOVERED_PEERS`] of them are known.
///
/// Which peers are evicted is arbitrary. Peers with a reputation or a role have a limit of their
/// own, see [`evict_encountered_peers`], and are not evicted here.
fn evict_discovered_peers(peers: &mut HashMap<PeerId, PeerInfo>) {
	// Discovered peers are a subset of the map, so the scan is only needed once the map is this
	// big.
	if peers.len() < MAX_DISCOVERED_PEERS {
		return
	}

	let discovered = peers.values().filter(|info| info.is_only_discovered()).count();
	if discovered < MAX_DISCOVERED_PEERS {
		return
	}

	let mut excess = discovered - DISCOVERED_PEERS_LOW_WATER;
	evict_peers(peers, &mut excess, PeerInfo::is_only_discovered);
}

/// Make room for one more peer with a reputation or a role by evicting such peers, once
/// [`MAX_ENCOUNTERED_PEERS`] of them are known.
///
/// Banned peers are evicted last, otherwise which peers are evicted is arbitrary. An evicted peer
/// starts over without a reputation. Peers that are only discovered are the candidates for
/// outgoing connections and are not evicted here.
fn evict_encountered_peers(peers: &mut HashMap<PeerId, PeerInfo>) {
	if peers.len() < MAX_ENCOUNTERED_PEERS {
		return
	}

	let encountered = peers.values().filter(|info| !info.is_only_discovered()).count();
	if encountered < MAX_ENCOUNTERED_PEERS {
		return
	}

	let mut excess = encountered - ENCOUNTERED_PEERS_LOW_WATER;
	evict_peers(peers, &mut excess, |info| !info.is_only_discovered() && !info.is_banned());
	evict_peers(peers, &mut excess, PeerInfo::is_banned);
}

#[derive(Debug, Default)]
pub struct PeerstoreHandleInner {
	peers: HashMap<PeerId, PeerInfo>,
	protocols: Vec<Arc<dyn ProtocolHandle>>,
	metrics: Option<PeerStoreMetrics>,
}

impl PeerstoreHandleInner {
	/// Entry of a peer that is about to get a reputation or a role. Room is made for the peer
	/// if it has neither so far.
	fn encountered_peer(&mut self, peer: PeerId) -> &mut PeerInfo {
		if self.peers.get(&peer).map_or(true, PeerInfo::is_only_discovered) {
			evict_encountered_peers(&mut self.peers);
		}

		self.peers.entry(peer).or_default()
	}
}

#[derive(Debug, Clone, Default)]
pub struct PeerstoreHandle(Arc<Mutex<PeerstoreHandleInner>>);

impl PeerstoreHandle {
	/// Constructs a new [`PeerstoreHandle`].
	fn new(
		peers: HashMap<PeerId, PeerInfo>,
		protocols: Vec<Arc<dyn ProtocolHandle>>,
		metrics: Option<PeerStoreMetrics>,
	) -> Self {
		Self(Arc::new(Mutex::new(PeerstoreHandleInner { peers, protocols, metrics })))
	}

	/// Add known peer to [`Peerstore`].
	pub fn add_known_peer(&self, peer: PeerId) {
		let mut lock = self.0.lock();

		if !lock.peers.contains_key(&peer) {
			evict_discovered_peers(&mut lock.peers);
		}
		lock.peers
			.insert(peer, PeerInfo { reputation: 0i32, last_updated: Instant::now(), role: None });
	}

	pub fn peer_count(&self) -> usize {
		self.0.lock().peers.len()
	}

	fn progress_time(&self, seconds_passed: u64) {
		if seconds_passed == 0 {
			return
		}

		let mut lock = self.0.lock();

		// Drive reputation values towards 0.
		lock.peers
			.iter_mut()
			.for_each(|(_, info)| info.decay_reputation(seconds_passed));

		// Retain only entries with non-zero reputation values or not expired ones.
		let now = Instant::now();
		let mut num_banned_peers = 0;
		lock.peers.retain(|_, info| {
			if info.is_banned() {
				num_banned_peers += 1;
			}
			info.reputation != 0 || info.last_updated + FORGET_AFTER > now
		});

		// A peer whose reputation decayed to zero may be only discovered from now on.
		evict_discovered_peers(&mut lock.peers);

		if let Some(metrics) = &lock.metrics {
			metrics.num_discovered.set(lock.peers.len() as u64);
			metrics.num_banned_peers.set(num_banned_peers);
		}
	}
}

impl PeerStoreProvider for PeerstoreHandle {
	fn is_banned(&self, peer: &PeerId) -> bool {
		self.0.lock().peers.get(peer).map_or(false, |info| info.is_banned())
	}

	/// Register a protocol handle to disconnect peers whose reputation drops below the threshold.
	fn register_protocol(&self, protocol_handle: Arc<dyn ProtocolHandle>) {
		self.0.lock().protocols.push(protocol_handle);
	}

	/// Report peer disconnection for reputation adjustment.
	fn report_disconnect(&self, _peer: PeerId) {
		unimplemented!();
	}

	/// Adjust peer reputation.
	fn report_peer(&self, peer_id: PeerId, change: ReputationChange) {
		let mut lock = self.0.lock();
		let peer_info = lock.encountered_peer(peer_id);
		let was_banned = peer_info.is_banned();
		peer_info.add_reputation(change.value);
		let peer_reputation = peer_info.reputation;

		log::trace!(
			target: LOG_TARGET,
			"Report {}: {:+} to {}. Reason: {}.",
			peer_id,
			change.value,
			peer_reputation,
			change.reason,
		);

		if !peer_info.is_banned() {
			if was_banned {
				log::info!(
					target: LOG_TARGET,
					"Peer {} is now unbanned: {:+} to {}. Reason: {}.",
					peer_id,
					change.value,
					peer_reputation,
					change.reason,
				);
			}
			return;
		}

		// Peer is currently banned, disconnect it from all protocols.
		lock.protocols.iter().for_each(|handle| handle.disconnect_peer(peer_id.into()));

		// The peer is banned for the first time.
		if !was_banned {
			log::warn!(
				target: LOG_TARGET,
				"Report {}: {:+} to {}. Reason: {}. Banned, disconnecting.",
				peer_id,
				change.value,
				peer_reputation,
				change.reason,
			);
			return;
		}

		// The peer was already banned and it got another negative report.
		// This may happen during a batch report.
		if change.value < 0 {
			log::debug!(
				target: LOG_TARGET,
				"Report {}: {:+} to {}. Reason: {}. Misbehaved during the ban threshold.",
				peer_id,
				change.value,
				peer_reputation,
				change.reason,
			);
		}
	}

	/// Set peer role.
	fn set_peer_role(&self, peer: &PeerId, role: ObservedRole) {
		self.0.lock().encountered_peer(*peer).role = Some(role);
	}

	/// Get peer reputation.
	fn peer_reputation(&self, peer: &PeerId) -> i32 {
		self.0.lock().peers.get(peer).map_or(0i32, |info| info.reputation)
	}

	/// Get peer role, if available.
	fn peer_role(&self, peer: &PeerId) -> Option<ObservedRole> {
		self.0.lock().peers.get(peer).and_then(|info| info.role)
	}

	/// Get candidates with highest reputations for initiating outgoing connections.
	fn outgoing_candidates(&self, count: usize, ignored: HashSet<PeerId>) -> Vec<PeerId> {
		let handle = self.0.lock();

		let mut candidates = handle
			.peers
			.iter()
			.filter_map(|(peer, info)| {
				(!ignored.contains(&peer) && !info.is_banned()).then_some((*peer, info.reputation))
			})
			.collect::<Vec<(PeerId, _)>>();
		candidates.sort_by(|(_, a), (_, b)| b.cmp(a));
		candidates
			.into_iter()
			.take(count)
			.map(|(peer, _score)| peer)
			.collect::<Vec<_>>()
	}

	/// Add known peer.
	fn add_known_peer(&self, peer: PeerId) {
		let mut lock = self.0.lock();

		if !lock.peers.contains_key(&peer) {
			evict_discovered_peers(&mut lock.peers);
		}
		lock.peers.entry(peer).or_default().last_updated = Instant::now();
	}
}

/// `Peerstore` handle for testing.
///
/// This instance of `Peerstore` is not shared between protocols.
#[cfg(test)]
pub fn peerstore_handle_test() -> PeerstoreHandle {
	PeerstoreHandle(Arc::new(Mutex::new(Default::default())))
}

/// Peerstore implementation.
pub struct Peerstore {
	/// Handle to `Peerstore`.
	peerstore_handle: PeerstoreHandle,
}

impl Peerstore {
	/// Create new [`Peerstore`].
	pub fn new(bootnodes: Vec<PeerId>, metrics_registry: Option<Registry>) -> Self {
		let metrics = if let Some(registry) = &metrics_registry {
			PeerStoreMetrics::register(registry)
				.map_err(|err| {
					log::error!(target: LOG_TARGET, "Failed to register peer store metrics: {}", err);
					err
				})
				.ok()
		} else {
			None
		};

		let peerstore_handle = PeerstoreHandle::new(
			bootnodes.iter().map(|peer_id| (*peer_id, PeerInfo::default())).collect(),
			Vec::new(),
			metrics,
		);

		Self { peerstore_handle }
	}

	/// Get mutable reference to the underlying [`PeerstoreHandle`].
	pub fn handle(&mut self) -> &mut PeerstoreHandle {
		&mut self.peerstore_handle
	}

	/// Add known peer to [`Peerstore`].
	pub fn add_known_peer(&mut self, peer: PeerId) {
		self.peerstore_handle.add_known_peer(peer);
	}

	/// Start [`Peerstore`] event loop.
	async fn run(self) {
		let started = Instant::now();
		let mut latest_time_update = started;

		loop {
			let now = Instant::now();
			// We basically do `(now - self.latest_update).as_secs()`, except that by the way we do
			// it we know that we're not going to miss seconds because of rounding to integers.
			let seconds_passed = {
				let elapsed_latest = latest_time_update - started;
				let elapsed_now = now - started;
				latest_time_update = now;
				elapsed_now.as_secs() - elapsed_latest.as_secs()
			};

			self.peerstore_handle.progress_time(seconds_passed);
			Delay::new(Duration::from_secs(1)).await;
		}
	}
}

#[async_trait::async_trait]
impl PeerStore for Peerstore {
	/// Get handle to `PeerStore`.
	fn handle(&self) -> Arc<dyn PeerStoreProvider> {
		Arc::new(self.peerstore_handle.clone())
	}

	/// Start running `PeerStore` event loop.
	async fn run(self) {
		self.run().await;
	}
}

#[cfg(test)]
mod tests {
	use super::{
		peerstore_handle_test, PeerInfo, PeerStoreProvider, Peerstore, PeerstoreHandle,
		BANNED_THRESHOLD, DISCOVERED_PEERS_LOW_WATER, ENCOUNTERED_PEERS_LOW_WATER,
		MAX_DISCOVERED_PEERS, MAX_ENCOUNTERED_PEERS,
	};
	use crate::ObservedRole;
	use sc_network_common::types::ReputationChange;
	use sc_network_types::PeerId;

	// Peers are discovered through remote nodes, e.g. in responses to Kademlia queries, which
	// can name any number of peer IDs.
	#[test]
	fn discovered_peers_are_bounded() {
		let handle = peerstore_handle_test();

		for _ in 0..2 * MAX_DISCOVERED_PEERS {
			let peer = PeerId::random();
			PeerStoreProvider::add_known_peer(&handle, peer);

			// the peer that was just discovered is a candidate for an outgoing connection
			assert!(handle.0.lock().peers.contains_key(&peer));
			assert!(handle.peer_count() <= MAX_DISCOVERED_PEERS);
		}

		let handle = peerstore_handle_test();

		for _ in 0..2 * MAX_DISCOVERED_PEERS {
			handle.add_known_peer(PeerId::random());
			assert!(handle.peer_count() <= MAX_DISCOVERED_PEERS);
		}
	}

	#[test]
	fn discovering_known_peer_evicts_nothing() {
		let handle = peerstore_handle_test();
		let peers = (0..MAX_DISCOVERED_PEERS).map(|_| PeerId::random()).collect::<Vec<_>>();

		for _ in 0..2 {
			for peer in &peers {
				PeerStoreProvider::add_known_peer(&handle, *peer);
			}
			assert_eq!(handle.peer_count(), MAX_DISCOVERED_PEERS);
		}

		PeerStoreProvider::add_known_peer(&handle, PeerId::random());
		assert_eq!(handle.peer_count(), DISCOVERED_PEERS_LOW_WATER + 1);
	}

	#[test]
	fn peers_with_reputation_or_role_are_not_evicted() {
		let handle = peerstore_handle_test();

		// which peers are evicted is arbitrary, so use enough peers to rule out luck
		let peers = (0..64)
			.map(|_| (PeerId::random(), PeerId::random(), PeerId::random()))
			.collect::<Vec<_>>();
		for (banned, reputable, synced) in &peers {
			handle.report_peer(*banned, ReputationChange::new(BANNED_THRESHOLD - 1, "test"));
			handle.report_peer(*reputable, ReputationChange::new(1, "test"));
			handle.set_peer_role(synced, ObservedRole::Full);
		}

		for _ in 0..2 * MAX_DISCOVERED_PEERS {
			PeerStoreProvider::add_known_peer(&handle, PeerId::random());
		}

		for (banned, reputable, synced) in &peers {
			assert!(handle.is_banned(banned));
			assert_eq!(handle.peer_reputation(reputable), 1);
			assert_eq!(handle.peer_role(synced), Some(ObservedRole::Full));
		}
		assert!(handle.peer_count() <= MAX_DISCOVERED_PEERS + 3 * peers.len());
	}

	fn encountered_peers(handle: &PeerstoreHandle) -> usize {
		handle.0.lock().peers.values().filter(|info| !info.is_only_discovered()).count()
	}

	// A peer gets a reputation or a role by connecting to the local node, which a remote can do
	// with any number of peer IDs.
	#[test]
	fn encountered_peers_are_bounded() {
		let encounters: [fn(&PeerstoreHandle, PeerId); 3] = [
			|handle, peer| handle.report_peer(peer, ReputationChange::new(-1, "test")),
			|handle, peer| handle.set_peer_role(&peer, ObservedRole::Full),
			|handle, peer| {
				PeerStoreProvider::add_known_peer(handle, peer);
				handle.report_peer(peer, ReputationChange::new(-1, "test"));
			},
		];

		for encounter in encounters {
			let handle = peerstore_handle_test();

			for _ in 0..2 * MAX_ENCOUNTERED_PEERS {
				let peer = PeerId::random();
				encounter(&handle, peer);

				// the peer that was just encountered is remembered
				assert!(!handle.0.lock().peers.get(&peer).unwrap().is_only_discovered());
				assert!(encountered_peers(&handle) <= MAX_ENCOUNTERED_PEERS);
			}
		}
	}

	#[test]
	fn reporting_encountered_peer_evicts_nothing() {
		let handle = peerstore_handle_test();
		let peers = (0..MAX_ENCOUNTERED_PEERS).map(|_| PeerId::random()).collect::<Vec<_>>();

		for _ in 0..2 {
			for peer in &peers {
				handle.report_peer(*peer, ReputationChange::new(-1, "test"));
				handle.set_peer_role(peer, ObservedRole::Full);
			}
			assert_eq!(handle.peer_count(), MAX_ENCOUNTERED_PEERS);
		}

		handle.report_peer(PeerId::random(), ReputationChange::new(-1, "test"));
		assert_eq!(handle.peer_count(), ENCOUNTERED_PEERS_LOW_WATER + 1);
	}

	#[test]
	fn banned_peers_are_evicted_last() {
		let handle = peerstore_handle_test();
		let ban =
			|peer| handle.report_peer(peer, ReputationChange::new(BANNED_THRESHOLD - 1, "test"));

		// which peers are evicted is arbitrary, so use enough peers to rule out luck
		let banned = (0..64).map(|_| PeerId::random()).collect::<Vec<_>>();
		banned.iter().for_each(|peer| ban(*peer));

		for _ in 0..2 * MAX_ENCOUNTERED_PEERS {
			handle.report_peer(PeerId::random(), ReputationChange::new(-1, "test"));
		}
		assert!(banned.iter().all(|peer| handle.is_banned(peer)));

		// banned peers are bounded as well
		for _ in 0..2 * MAX_ENCOUNTERED_PEERS {
			ban(PeerId::random());
			assert!(handle.peer_count() <= MAX_ENCOUNTERED_PEERS);
		}
	}

	// Discovered peers are the candidates for outgoing connections. A remote must not be able to
	// replace them with peers of its choice by connecting with many peer IDs.
	#[test]
	fn encountered_peers_do_not_evict_discovered_peers() {
		let handle = peerstore_handle_test();

		let discovered = (0..64).map(|_| PeerId::random()).collect::<Vec<_>>();
		for peer in &discovered {
			PeerStoreProvider::add_known_peer(&handle, *peer);
		}

		for _ in 0..2 * MAX_ENCOUNTERED_PEERS {
			handle.report_peer(PeerId::random(), ReputationChange::new(-1, "test"));
		}

		let peers = &handle.0.lock().peers;
		assert!(discovered.iter().all(|peer| peers.contains_key(peer)));
	}

	#[test]
	fn peers_whose_reputation_decayed_are_bounded_as_discovered_peers() {
		let handle = peerstore_handle_test();

		for _ in 0..MAX_DISCOVERED_PEERS {
			PeerStoreProvider::add_known_peer(&handle, PeerId::random());
		}
		for _ in 0..MAX_ENCOUNTERED_PEERS {
			handle.report_peer(PeerId::random(), ReputationChange::new(-1, "test"));
		}
		assert_eq!(handle.peer_count(), MAX_DISCOVERED_PEERS + MAX_ENCOUNTERED_PEERS);

		handle.progress_time(1);
		assert_eq!(encountered_peers(&handle), 0);
		assert!(handle.peer_count() <= MAX_DISCOVERED_PEERS);
	}

	#[test]
	fn decaying_zero_reputation_yields_zero() {
		let mut peer_info = PeerInfo::default();
		assert_eq!(peer_info.reputation, 0);

		peer_info.decay_reputation(1);
		assert_eq!(peer_info.reputation, 0);

		peer_info.decay_reputation(100_000);
		assert_eq!(peer_info.reputation, 0);
	}

	#[test]
	fn decaying_positive_reputation_decreases_it() {
		const INITIAL_REPUTATION: i32 = 100;

		let mut peer_info = PeerInfo::default();
		peer_info.reputation = INITIAL_REPUTATION;

		peer_info.decay_reputation(1);
		assert!(peer_info.reputation >= 0);
		assert!(peer_info.reputation < INITIAL_REPUTATION);
	}

	#[test]
	fn decaying_negative_reputation_increases_it() {
		const INITIAL_REPUTATION: i32 = -100;

		let mut peer_info = PeerInfo::default();
		peer_info.reputation = INITIAL_REPUTATION;

		peer_info.decay_reputation(1);
		assert!(peer_info.reputation <= 0);
		assert!(peer_info.reputation > INITIAL_REPUTATION);
	}

	#[test]
	fn decaying_max_reputation_finally_yields_zero() {
		const INITIAL_REPUTATION: i32 = i32::MAX;
		const SECONDS: u64 = 3544;

		let mut peer_info = PeerInfo::default();
		peer_info.reputation = INITIAL_REPUTATION;

		peer_info.decay_reputation(SECONDS / 2);
		assert!(peer_info.reputation > 0);

		peer_info.decay_reputation(SECONDS / 2);
		assert_eq!(peer_info.reputation, 0);
	}

	#[test]
	fn decaying_min_reputation_finally_yields_zero() {
		const INITIAL_REPUTATION: i32 = i32::MIN;
		const SECONDS: u64 = 3544;

		let mut peer_info = PeerInfo::default();
		peer_info.reputation = INITIAL_REPUTATION;

		peer_info.decay_reputation(SECONDS / 2);
		assert!(peer_info.reputation < 0);

		peer_info.decay_reputation(SECONDS / 2);
		assert_eq!(peer_info.reputation, 0);
	}

	#[test]
	fn report_banned_peers() {
		let peer_a = sc_network_types::PeerId::random();
		let peer_b = sc_network_types::PeerId::random();
		let peer_c = sc_network_types::PeerId::random();

		let metrics_registry = prometheus_endpoint::Registry::new();
		let mut peerstore = Peerstore::new(
			vec![peer_a, peer_b, peer_c].into_iter().map(Into::into).collect(),
			Some(metrics_registry),
		);
		let metrics = peerstore.peerstore_handle.0.lock().metrics.as_ref().unwrap().clone();
		let handle = peerstore.handle();

		// Check initial state. Advance time to propagate peers.
		handle.progress_time(1);
		assert_eq!(metrics.num_discovered.get(), 3);
		assert_eq!(metrics.num_banned_peers.get(), 0);

		// Report 2 peers with a negative reputation.
		handle.report_peer(
			peer_a,
			sc_network_common::types::ReputationChange { value: i32::MIN, reason: "test".into() },
		);
		handle.report_peer(
			peer_b,
			sc_network_common::types::ReputationChange { value: i32::MIN, reason: "test".into() },
		);

		// Advance time to propagate peers.
		handle.progress_time(1);
		assert_eq!(metrics.num_discovered.get(), 3);
		assert_eq!(metrics.num_banned_peers.get(), 2);
	}
}
