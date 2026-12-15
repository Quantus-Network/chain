// Copyright 2023 litep2p developers
//
// Permission is hereby granted, free of charge, to any person obtaining a
// copy of this software and associated documentation files (the "Software"),
// to deal in the Software without restriction, including without limitation
// the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the
// Software is furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in
// all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS
// OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING
// FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
// DEALINGS IN THE SOFTWARE.

use crate::{
	transport::manager::{address::AddressStore, peer_state::PeerState},
	PeerId,
};

use std::collections::HashMap;

/// Number of idle, unpinned peers at which [`evict_idle_peers`] starts forgetting them.
///
/// A peer is idle when it is neither connected nor being dialed. Addresses of such peers come
/// from untrusted sources (Kademlia, Identify, mDNS), so without a limit a remote could grow the
/// peer map without bound.
pub(crate) const MAX_IDLE_PEERS: usize = 4096;

/// Number of idle peers left after an eviction. Evicting in batches amortizes the scan in
/// [`evict_idle_peers`].
const IDLE_PEERS_LOW_WATER: usize = MAX_IDLE_PEERS - MAX_IDLE_PEERS / 8;

/// Supported protocols.
#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq)]
pub enum SupportedTransport {
	/// TCP.
	Tcp,

	/// WebSocket
	#[cfg(feature = "websocket")]
	WebSocket,
}

/// Peer context.
#[derive(Debug)]
pub struct PeerContext {
	/// Peer state.
	pub state: PeerState,

	/// Known addresses of peer.
	pub addresses: AddressStore,

	/// Whether the embedder asked for this peer to stay dialable (reserved and boot nodes).
	///
	/// Pinned peers are never evicted while idle.
	pub pinned: bool,
}

impl PeerContext {
	/// Whether the peer may be forgotten: it is not pinned and it is idle, i.e. neither connected
	/// nor being dialed.
	pub(crate) fn is_evictable(&self) -> bool {
		!self.pinned && matches!(self.state, PeerState::Disconnected { dial_record: None })
	}
}

impl Default for PeerContext {
	fn default() -> Self {
		Self {
			state: PeerState::Disconnected { dial_record: None },
			addresses: AddressStore::new(),
			pinned: false,
		}
	}
}

/// Make room for one more idle peer by evicting idle, unpinned peers once [`MAX_IDLE_PEERS`] of
/// them are tracked.
///
/// Which peers are evicted is arbitrary. Connected, dialing and pinned peers are never evicted.
pub(crate) fn evict_idle_peers(peers: &mut HashMap<PeerId, PeerContext>) {
	// Idle peers are a subset of the map, so the scan is only needed once the map is this big.
	if peers.len() < MAX_IDLE_PEERS {
		return;
	}

	let idle = peers.values().filter(|context| context.is_evictable()).count();
	if idle < MAX_IDLE_PEERS {
		return;
	}

	let mut excess = idle - IDLE_PEERS_LOW_WATER;
	peers.retain(|_, context| {
		if excess > 0 && context.is_evictable() {
			excess -= 1;
			false
		} else {
			true
		}
	});
}

/// Apply the idle peer limits after `peer` may have become evictable.
///
/// An idle, unpinned peer that holds no address can never be dialed, so it is dropped right away.
/// A peer with addresses is kept, but only within the idle peer limit.
pub(crate) fn limit_idle_peers(peers: &mut HashMap<PeerId, PeerContext>, peer: &PeerId) {
	let undialable = peers
		.get(peer)
		.is_some_and(|context| context.is_evictable() && context.addresses.is_empty());

	if undialable {
		peers.remove(peer);
	} else {
		evict_idle_peers(peers);
	}
}
