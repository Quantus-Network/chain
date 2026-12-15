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

//! Bookkeeping of the peers that are pinned in `litep2p`.

use crate::ProtocolName;

use sc_network_types::PeerId;

use std::collections::{HashMap, HashSet};

/// Peers that `litep2p` must keep dialable: boot nodes and the reserved peers of every
/// notification protocol.
///
/// `litep2p` forgets idle peers once it tracks too many of them, unless they are pinned. A pin
/// must not outlive the reservation: a protocol can reserve every peer it is connected to, so
/// peers that are never unpinned would accumulate without bound.
pub(super) struct PinnedPeers {
	boot_nodes: HashSet<PeerId>,
	reserved: HashMap<ProtocolName, HashSet<PeerId>>,
}

impl PinnedPeers {
	pub(super) fn new(
		boot_nodes: HashSet<PeerId>,
		reserved: HashMap<ProtocolName, HashSet<PeerId>>,
	) -> Self {
		Self { boot_nodes, reserved }
	}

	/// Peers that must be pinned: boot nodes and the peers that are reserved on at least one
	/// protocol.
	pub(super) fn peers(&self) -> HashSet<PeerId> {
		self.boot_nodes
			.iter()
			.chain(self.reserved.values().flatten())
			.copied()
			.collect()
	}

	/// Record `peers` as reserved on `protocol`, in addition to its current reserved peers.
	pub(super) fn add_reserved(&mut self, protocol: ProtocolName, peers: &HashSet<PeerId>) {
		self.reserved.entry(protocol).or_default().extend(peers);
	}

	/// Replace the reserved peers of `protocol` and return the peers that must be unpinned.
	pub(super) fn set_reserved(
		&mut self,
		protocol: ProtocolName,
		peers: HashSet<PeerId>,
	) -> Vec<PeerId> {
		let previous = self.reserved.insert(protocol, peers).unwrap_or_default();

		self.unpinned(previous)
	}

	/// Remove `peers` from the reserved peers of `protocol` and return the peers that must be
	/// unpinned.
	pub(super) fn remove_reserved(
		&mut self,
		protocol: &ProtocolName,
		peers: &HashSet<PeerId>,
	) -> Vec<PeerId> {
		let Some(reserved) = self.reserved.get_mut(protocol) else { return Vec::new() };
		let removed = peers.iter().filter_map(|peer| reserved.take(peer)).collect::<Vec<_>>();

		self.unpinned(removed)
	}

	/// The peers of `candidates` that are neither a boot node nor reserved on any protocol.
	fn unpinned(&self, candidates: impl IntoIterator<Item = PeerId>) -> Vec<PeerId> {
		candidates
			.into_iter()
			.filter(|peer| {
				!self.boot_nodes.contains(peer) &&
					!self.reserved.values().any(|reserved| reserved.contains(peer))
			})
			.collect()
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn sorted(mut peers: Vec<PeerId>) -> Vec<PeerId> {
		peers.sort();
		peers
	}

	#[test]
	fn peer_stays_pinned_until_no_protocol_reserves_it() {
		let (block_announces, transactions) =
			(ProtocolName::from("/block-announces/1"), ProtocolName::from("/transactions/1"));
		let peer = PeerId::random();
		let mut pinned = PinnedPeers::new(
			HashSet::new(),
			HashMap::from_iter([(block_announces.clone(), HashSet::from_iter([peer]))]),
		);
		assert_eq!(pinned.peers(), HashSet::from_iter([peer]));

		pinned.add_reserved(transactions.clone(), &HashSet::from_iter([peer]));

		assert!(pinned.remove_reserved(&block_announces, &HashSet::from_iter([peer])).is_empty());
		assert_eq!(pinned.remove_reserved(&transactions, &HashSet::from_iter([peer])), vec![peer]);
		assert!(pinned.peers().is_empty());
	}

	#[test]
	fn removing_peer_that_is_not_reserved_unpins_nothing() {
		let protocol = ProtocolName::from("/transactions/1");
		let peer = PeerId::random();
		let mut pinned = PinnedPeers::new(HashSet::new(), HashMap::new());

		assert!(pinned.remove_reserved(&protocol, &HashSet::from_iter([peer])).is_empty());

		pinned.add_reserved(protocol.clone(), &HashSet::from_iter([peer]));
		assert_eq!(pinned.remove_reserved(&protocol, &HashSet::from_iter([peer])), vec![peer]);
		assert!(pinned.remove_reserved(&protocol, &HashSet::from_iter([peer])).is_empty());
	}

	#[test]
	fn replacing_reserved_peers_unpins_the_dropped_ones() {
		let protocol = ProtocolName::from("/block-announces/1");
		let (kept, dropped, added) = (PeerId::random(), PeerId::random(), PeerId::random());
		let mut pinned = PinnedPeers::new(HashSet::new(), HashMap::new());

		assert!(pinned
			.set_reserved(protocol.clone(), HashSet::from_iter([kept, dropped]))
			.is_empty());
		assert_eq!(
			pinned.set_reserved(protocol.clone(), HashSet::from_iter([kept, added])),
			vec![dropped]
		);
		assert_eq!(pinned.peers(), HashSet::from_iter([kept, added]));
		assert_eq!(
			sorted(pinned.set_reserved(protocol, HashSet::new())),
			sorted(vec![kept, added])
		);
	}

	#[test]
	fn boot_node_is_never_unpinned() {
		let protocol = ProtocolName::from("/block-announces/1");
		let boot_node = PeerId::random();
		let mut pinned = PinnedPeers::new(HashSet::from_iter([boot_node]), HashMap::new());
		assert_eq!(pinned.peers(), HashSet::from_iter([boot_node]));

		pinned.add_reserved(protocol.clone(), &HashSet::from_iter([boot_node]));
		assert!(pinned.remove_reserved(&protocol, &HashSet::from_iter([boot_node])).is_empty());

		pinned.add_reserved(protocol.clone(), &HashSet::from_iter([boot_node]));
		assert!(pinned.set_reserved(protocol, HashSet::new()).is_empty());
		assert_eq!(pinned.peers(), HashSet::from_iter([boot_node]));
	}
}
