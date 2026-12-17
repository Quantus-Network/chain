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

use std::{collections::HashMap, fmt::Debug, hash};

use linked_hash_map::LinkedHashMap;
use tracing::trace;

use super::{watcher, BlockHash, ChainApi, ExtrinsicHash};

static LOG_TARGET: &str = "txpool::watcher";

/// The `EventHandler` trait provides a mechanism for clients to respond to various
/// transaction-related events. It offers a set of callback methods that are invoked by the
/// transaction pool's event dispatcher to notify about changes in the status of transactions.
///
/// This trait can be implemented by any component that needs to respond to transaction lifecycle
/// events, enabling custom logic and handling of these events.
pub trait EventHandler<C: ChainApi> {
	/// Called when a transaction is broadcasted.
	fn broadcasted(&self, _hash: ExtrinsicHash<C>, _peers: Vec<String>) {}

	/// Called when a transaction is ready for execution.
	fn ready(&self, _tx: ExtrinsicHash<C>) {}

	/// Called when a transaction is deemed to be executable in the future.
	fn future(&self, _tx: ExtrinsicHash<C>) {}

	/// Called when transaction pool limits result in a transaction being affected.
	fn limits_enforced(&self, _tx: ExtrinsicHash<C>) {}

	/// Called when a transaction is replaced by another.
	fn usurped(&self, _tx: ExtrinsicHash<C>, _by: ExtrinsicHash<C>) {}

	/// Called when a transaction is dropped from the pool.
	fn dropped(&self, _tx: ExtrinsicHash<C>) {}

	/// Called when a transaction is found to be invalid.
	fn invalid(&self, _tx: ExtrinsicHash<C>) {}

	/// Called when a transaction was pruned from the pool due to its presence in imported block.
	fn pruned(&self, _tx: ExtrinsicHash<C>, _block_hash: BlockHash<C>, _tx_index: usize) {}

	/// Called when a transaction is retracted from inclusion in a block.
	fn retracted(&self, _tx: ExtrinsicHash<C>, _block_hash: BlockHash<C>) {}

	/// Called when a transaction has not been finalized within a timeout period.
	fn finality_timeout(&self, _tx: ExtrinsicHash<C>, _hash: BlockHash<C>) {}

	/// Called when a transaction is finalized in a block.
	fn finalized(&self, _tx: ExtrinsicHash<C>, _block_hash: BlockHash<C>, _tx_index: usize) {}
}

impl<C: ChainApi> EventHandler<C> for () {}

/// The `EventDispatcher` struct is responsible for dispatching transaction-related events from the
/// validated pool to interested observers and an optional event handler. It acts as the primary
/// liaison between the transaction pool and clients that are monitoring transaction statuses.
pub struct EventDispatcher<H: hash::Hash + Eq, C: ChainApi, L: EventHandler<C>> {
	/// Map containing per-transaction sinks for emitting transaction status events.
	watchers: HashMap<H, watcher::Sender<H, BlockHash<C>>>,
	finality_watchers: LinkedHashMap<ExtrinsicHash<C>, Vec<H>>,

	/// Optional event handler (listener) that will be notified about all transactions status
	/// changes from the pool.
	event_handler: Option<L>,
}

/// Maximum number of blocks awaiting finality at any time.
const MAX_FINALITY_WATCHERS: usize = 512;

impl<H: hash::Hash + Eq + Debug, C: ChainApi, L: EventHandler<C>> Default
	for EventDispatcher<H, C, L>
{
	fn default() -> Self {
		Self {
			watchers: Default::default(),
			finality_watchers: Default::default(),
			event_handler: None,
		}
	}
}

impl<C: ChainApi, L: EventHandler<C>> EventDispatcher<ExtrinsicHash<C>, C, L> {
	/// Creates a new instance with provided event handler.
	pub fn new_with_event_handler(event_handler: Option<L>) -> Self {
		Self { event_handler, ..Default::default() }
	}

	fn fire<F>(&mut self, hash: &ExtrinsicHash<C>, fun: F)
	where
		F: FnOnce(&mut watcher::Sender<ExtrinsicHash<C>, ExtrinsicHash<C>>),
	{
		let clean = if let Some(h) = self.watchers.get_mut(hash) {
			fun(h);
			h.is_done()
		} else {
			false
		};

		if clean {
			self.watchers.remove(hash);
		}
	}

	/// Creates a new watcher for given verified extrinsic.
	///
	/// The watcher can be used to subscribe to life-cycle events of that extrinsic.
	pub fn create_watcher(
		&mut self,
		hash: ExtrinsicHash<C>,
	) -> watcher::Watcher<ExtrinsicHash<C>, ExtrinsicHash<C>> {
		let sender = self.watchers.entry(hash).or_insert_with(watcher::Sender::default);
		sender.new_watcher(hash)
	}

	/// Reclaim watcher map state after a `Watcher` was dropped without a lifecycle event.
	///
	/// `submit_and_watch` registers a watcher before import; if import fails
	/// (`AlreadyImported`, `TooLowPriority`, …) the returned `Watcher` is dropped while
	/// its sender would otherwise remain until a later `fire`. Prune closed receivers
	/// and remove the map entry when nothing remains — without notifying any still-live
	/// watchers for the same hash.
	pub fn reclaim_closed_watcher(&mut self, hash: &ExtrinsicHash<C>) {
		let remove = if let Some(sender) = self.watchers.get_mut(hash) {
			sender.prune_closed();
			sender.is_done()
		} else {
			false
		};
		if remove {
			self.watchers.remove(hash);
		}
	}

	/// Notify the listeners about the extrinsic broadcast.
	pub fn broadcasted(&mut self, tx_hash: &ExtrinsicHash<C>, peers: Vec<String>) {
		trace!(
			target: LOG_TARGET,
			?tx_hash,
			"Broadcasted."
		);
		self.fire(tx_hash, |watcher| watcher.broadcast(peers.clone()));
		self.event_handler.as_ref().map(|l| l.broadcasted(*tx_hash, peers));
	}

	/// New transaction was added to the ready pool or promoted from the future pool.
	pub fn ready(&mut self, tx: &ExtrinsicHash<C>, old: Option<&ExtrinsicHash<C>>) {
		trace!(
			target: LOG_TARGET,
			tx_hash = ?*tx,
			replaced_with = ?old,
			"Ready."
		);
		self.fire(tx, |watcher| watcher.ready());
		if let Some(old) = old {
			self.fire(old, |watcher| watcher.usurped(*tx));
		}

		self.event_handler.as_ref().map(|l| l.ready(*tx));
	}

	/// New transaction was added to the future pool.
	pub fn future(&mut self, tx_hash: &ExtrinsicHash<C>) {
		trace!(
			target: LOG_TARGET,
			?tx_hash,
			"Future."
		);
		self.fire(tx_hash, |watcher| watcher.future());

		self.event_handler.as_ref().map(|l| l.future(*tx_hash));
	}

	/// Transaction was dropped from the pool because of enforcing the limit.
	pub fn limits_enforced(&mut self, tx_hash: &ExtrinsicHash<C>) {
		trace!(
			target: LOG_TARGET,
			?tx_hash,
			"Dropped (limits enforced)."
		);
		self.fire(tx_hash, |watcher| watcher.limit_enforced());

		self.event_handler.as_ref().map(|l| l.limits_enforced(*tx_hash));
	}

	/// Transaction was replaced with other extrinsic.
	pub fn usurped(&mut self, tx: &ExtrinsicHash<C>, by: &ExtrinsicHash<C>) {
		trace!(
			target: LOG_TARGET,
			tx_hash = ?tx,
			?by,
			"Dropped (replaced)."
		);
		self.fire(tx, |watcher| watcher.usurped(*by));

		self.event_handler.as_ref().map(|l| l.usurped(*tx, *by));
	}

	/// Transaction was dropped from the pool because of the failure during the resubmission of
	/// revalidate transactions or failure during pruning tags.
	pub fn dropped(&mut self, tx_hash: &ExtrinsicHash<C>) {
		trace!(
			target: LOG_TARGET,
			   ?tx_hash,
			"Dropped."
		);
		self.fire(tx_hash, |watcher| watcher.dropped());
		self.event_handler.as_ref().map(|l| l.dropped(*tx_hash));
	}

	/// Transaction was removed as invalid.
	pub fn invalid(&mut self, tx_hash: &ExtrinsicHash<C>) {
		trace!(
			target: LOG_TARGET,
			?tx_hash,
			"Extrinsic invalid."
		);
		self.fire(tx_hash, |watcher| watcher.invalid());
		self.event_handler.as_ref().map(|l| l.invalid(*tx_hash));
	}

	/// Transaction was pruned from the pool.
	pub fn pruned(&mut self, block_hash: BlockHash<C>, tx_hash: &ExtrinsicHash<C>) {
		trace!(
			target: LOG_TARGET,
			?tx_hash,
			?block_hash,
			"Pruned at."
		);
		// Get the transactions included in the given block hash.
		let txs = self.finality_watchers.entry(block_hash).or_insert(vec![]);
		txs.push(*tx_hash);
		// Current transaction is the last one included.
		let tx_index = txs.len() - 1;

		self.fire(tx_hash, |watcher| watcher.in_block(block_hash, tx_index));
		self.event_handler.as_ref().map(|l| l.pruned(*tx_hash, block_hash, tx_index));

		while self.finality_watchers.len() > MAX_FINALITY_WATCHERS {
			if let Some((hash, txs)) = self.finality_watchers.pop_front() {
				for tx in txs {
					self.fire(&tx, |watcher| watcher.finality_timeout(hash));
					// Use the evicted block hash (`hash`), not the block currently being pruned.
					self.event_handler.as_ref().map(|l| l.finality_timeout(tx, hash));
				}
			}
		}
	}

	/// The block this transaction was included in has been retracted. Returns the transactions
	/// of the block that awaited finality.
	pub fn retracted(&mut self, block_hash: BlockHash<C>) -> Vec<ExtrinsicHash<C>> {
		let hashes = self.finality_watchers.remove(&block_hash).unwrap_or_default();
		for hash in &hashes {
			self.fire(hash, |watcher| watcher.retracted(block_hash));
			self.event_handler.as_ref().map(|l| l.retracted(*hash, block_hash));
		}
		hashes
	}

	/// Notify all watchers that transactions have been finalized
	pub fn finalized(&mut self, block_hash: BlockHash<C>) {
		if let Some(hashes) = self.finality_watchers.remove(&block_hash) {
			for (tx_index, tx_hash) in hashes.into_iter().enumerate() {
				trace!(
					target: LOG_TARGET,
					?tx_hash,
					?block_hash,
					"Sent finalization event."
				);
				self.fire(&tx_hash, |watcher| watcher.finalized(block_hash, tx_index));
				self.event_handler.as_ref().map(|l| l.finalized(tx_hash, block_hash, tx_index));
			}
		}
	}

	/// Provides hashes of all watched transactions.
	pub fn watched_transactions(&self) -> impl Iterator<Item = &ExtrinsicHash<C>> {
		self.watchers.keys()
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::common::mock_api::MockChainApi;
	use sp_core::H256;
	use std::{cell::RefCell, rc::Rc};

	type Dispatcher = EventDispatcher<H256, MockChainApi, ()>;

	/// Records `finality_timeout` notifications for assertion.
	struct RecordingFinalityHandler {
		timeouts: Rc<RefCell<Vec<(H256, H256)>>>,
	}

	impl EventHandler<MockChainApi> for RecordingFinalityHandler {
		fn finality_timeout(&self, tx: ExtrinsicHash<MockChainApi>, hash: BlockHash<MockChainApi>) {
			self.timeouts.borrow_mut().push((tx, hash));
		}
	}

	#[test]
	fn finality_timeout_event_handler_uses_evicted_block_hash() {
		let timeouts = Rc::new(RefCell::new(Vec::new()));
		let mut dispatcher = EventDispatcher::<H256, MockChainApi, _>::new_with_event_handler(
			Some(RecordingFinalityHandler { timeouts: timeouts.clone() }),
		);

		// Fill past the finality-watcher limit so the oldest block is evicted with a timeout.
		for i in 0..=MAX_FINALITY_WATCHERS {
			let block = H256::from_low_u64_be(i as u64);
			let tx = H256::from_low_u64_be(10_000 + i as u64);
			let _watcher = dispatcher.create_watcher(tx);
			dispatcher.pruned(block, &tx);
		}

		let events = timeouts.borrow();
		assert_eq!(events.len(), 1, "exactly one eviction timeout expected, got {events:?}");
		let (tx, timed_out_block) = events[0];
		assert_eq!(tx, H256::from_low_u64_be(10_000));
		assert_eq!(
			timed_out_block,
			H256::from_low_u64_be(0),
			"handler must report the evicted block, not the block currently being pruned"
		);
	}

	#[test]
	fn reclaim_closed_watcher_removes_orphaned_entry() {
		let mut dispatcher = Dispatcher::default();
		let hash = H256::repeat_byte(0x11);

		let watcher = dispatcher.create_watcher(hash);
		assert_eq!(dispatcher.watched_transactions().count(), 1);

		// Mimic submit_and_watch error path: Watcher dropped, no lifecycle event fired.
		drop(watcher);
		assert_eq!(
			dispatcher.watched_transactions().count(),
			1,
			"without reclaim, closed watcher still occupies the map"
		);

		dispatcher.reclaim_closed_watcher(&hash);
		assert_eq!(dispatcher.watched_transactions().count(), 0);
	}

	#[test]
	fn reclaim_closed_watcher_keeps_live_watchers() {
		let mut dispatcher = Dispatcher::default();
		let hash = H256::repeat_byte(0x22);

		let live = dispatcher.create_watcher(hash);
		let orphan = dispatcher.create_watcher(hash);
		drop(orphan);

		dispatcher.reclaim_closed_watcher(&hash);
		assert_eq!(dispatcher.watched_transactions().count(), 1);
		assert_eq!(live.hash(), &hash);

		// Live watcher must still receive events after reclaim.
		dispatcher.ready(&hash, None);
		drop(live);
	}
}
