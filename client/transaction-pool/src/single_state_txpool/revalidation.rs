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

//! Pool periodic revalidation.

use crate::graph::{
	BlockHash, ChainApi, ExtrinsicHash, TransactionFor, ValidateTransactionPriority,
	ValidatedTransaction, ValidatedTransactionFor,
};
use futures::prelude::*;
use indexmap::IndexMap;
use parking_lot::Mutex;
use sc_utils::mpsc::{tracing_unbounded, TracingUnboundedReceiver, TracingUnboundedSender};
use sp_blockchain::HashAndNumber;
use sp_runtime::{
	generic::BlockId,
	traits::SaturatedConversion,
	transaction_validity::{TransactionValidity, TransactionValidityError},
};
use std::{
	collections::{BTreeMap, HashMap, HashSet},
	pin::Pin,
	sync::Arc,
	time::Duration,
};
use tracing::{debug, trace, warn};

const BACKGROUND_REVALIDATION_INTERVAL: Duration = Duration::from_millis(200);

const BACKGROUND_REVALIDATION_BATCH_SIZE: usize = 20;

const LOG_TARGET: &str = "txpool::revalidation";

type Pool<Api> = crate::graph::Pool<Api, ()>;

/// The best block that the pool has finished maintaining, at which revalidation runs, or `None`
/// while the pool is maintaining a block.
type BestBlock<Api> = Arc<Mutex<Option<BlockHash<Api>>>>;

/// Payload from queue to worker.
struct WorkerPayload<Api: ChainApi> {
	at: BlockHash<Api>,
	transactions: Vec<ExtrinsicHash<Api>>,
}

/// Async revalidation worker.
///
/// Implements future and can be spawned in place or in background.
struct RevalidationWorker<Api: ChainApi> {
	api: Arc<Api>,
	pool: Arc<Pool<Api>>,
	best_block: BestBlock<Api>,
	block_ordered: BTreeMap<BlockHash<Api>, HashSet<ExtrinsicHash<Api>>>,
	members: HashMap<ExtrinsicHash<Api>, BlockHash<Api>>,
}

impl<Api: ChainApi> Unpin for RevalidationWorker<Api> {}

fn record_revalidation_result<Api: ChainApi>(
	api: &Api,
	at: &HashAndNumber<Api::Block>,
	tx_hash: ExtrinsicHash<Api>,
	ext: TransactionFor<Api>,
	validation_result: Result<TransactionValidity, Api::Error>,
	invalid_hashes: &mut Vec<ExtrinsicHash<Api>>,
	revalidated: &mut IndexMap<ExtrinsicHash<Api>, ValidatedTransactionFor<Api>>,
) {
	match validation_result {
		Ok(Err(TransactionValidityError::Invalid(error))) => {
			trace!(
				target: LOG_TARGET,
				?tx_hash,
				?error,
				"Revalidation: invalid."
			);
			invalid_hashes.push(tx_hash);
		},
		Ok(Err(TransactionValidityError::Unknown(error))) => {
			// skipping unknown, they might be pushed by valid or invalid transaction
			// when latter resubmitted.
			trace!(
				target: LOG_TARGET,
				?tx_hash,
				?error,
				"Unknown during revalidation."
			);
		},
		Ok(Ok(validity)) => {
			let at_number = at.number.saturated_into::<u64>();
			let valid_till = at_number.saturating_add(validity.longevity);
			if ext.priority == validity.priority &&
				ext.valid_till == valid_till &&
				ext.requires == validity.requires &&
				ext.provides == validity.provides &&
				ext.propagate == validity.propagate
			{
				return;
			}
			revalidated.insert(
				tx_hash,
				ValidatedTransaction::valid_at(
					at_number,
					tx_hash,
					ext.source.clone(),
					ext.data.clone(),
					api.hash_and_length(&ext.data).1,
					validity,
				),
			);
		},
		Err(error) => {
			trace!(
				target: LOG_TARGET,
				?tx_hash,
				?error,
				"Removing due to error during revalidation."
			);
			invalid_hashes.push(tx_hash);
		},
	}
}

/// Validates the ready transactions of `batch` at `at`. Returns the hashes of those that are
/// not valid there, and those whose validity changed there.
async fn validate_batch<Api: ChainApi>(
	pool: &Pool<Api>,
	api: &Api,
	at: &HashAndNumber<Api::Block>,
	batch: impl IntoIterator<Item = ExtrinsicHash<Api>>,
	priority: ValidateTransactionPriority,
) -> (Vec<ExtrinsicHash<Api>>, IndexMap<ExtrinsicHash<Api>, ValidatedTransactionFor<Api>>) {
	let mut invalid_hashes = Vec::new();
	let mut revalidated = IndexMap::new();

	let validation_results = futures::future::join_all(batch.into_iter().filter_map(|ext_hash| {
		pool.validated_pool().ready_by_hash(&ext_hash).map(|ext| {
			api.validate_transaction(at.hash, ext.source.clone().into(), ext.data.clone(), priority)
				.map(move |validation_result| (validation_result, ext_hash, ext))
		})
	}))
	.await;

	for (validation_result, tx_hash, ext) in validation_results {
		record_revalidation_result(
			api,
			at,
			tx_hash,
			ext,
			validation_result,
			&mut invalid_hashes,
			&mut revalidated,
		);
	}

	(invalid_hashes, revalidated)
}

/// Revalidate a batch of transactions sequentially at the lowest validation priority.
///
/// Running sequentially at [`ValidateTransactionPriority::Revalidated`] ensures background
/// revalidation occupies at most one shared validation worker, yields to new submissions and
/// maintenance between transactions, and aborts immediately when the pool maintains a new block.
async fn batch_revalidate<Api: ChainApi>(
	pool: Arc<Pool<Api>>,
	api: Arc<Api>,
	best_block: &Mutex<Option<BlockHash<Api>>>,
	batch: impl IntoIterator<Item = ExtrinsicHash<Api>>,
) {
	let Some(at) = *best_block.lock() else {
		trace!(target: LOG_TARGET, "Revalidation skipped: pool is maintaining a block.");
		return;
	};

	// This conversion should work. Otherwise, for unknown block the revalidation shall be skipped,
	// all the transactions will be kept in the validated pool, and can be scheduled for
	// revalidation with the next request.
	let block_number = match api.block_id_to_number(&BlockId::Hash(at)) {
		Ok(Some(n)) => n,
		Ok(None) => {
			trace!(
				target: LOG_TARGET,
				?at,
				"Revalidation skipped: could not get block number"
			);
			return;
		},
		Err(error) => {
			trace!(
				target: LOG_TARGET,
				?at,
				?error,
				"Revalidation skipped."
			);
			return;
		},
	};

	let at_hash_and_number = HashAndNumber { hash: at, number: block_number };
	let mut invalid_hashes = Vec::new();
	let mut revalidated = IndexMap::new();

	for ext_hash in batch {
		if *best_block.lock() != Some(at) {
			trace!(target: LOG_TARGET, ?at, "Revalidation aborted: pool maintained a block.");
			return;
		}

		let Some(ext) = pool.validated_pool().ready_by_hash(&ext_hash) else {
			continue;
		};

		let validation_result = api
			.validate_transaction(
				at,
				ext.source.clone().into(),
				ext.data.clone(),
				ValidateTransactionPriority::Revalidated,
			)
			.await;

		record_revalidation_result(
			api.as_ref(),
			&at_hash_and_number,
			ext_hash,
			ext,
			validation_result,
			&mut invalid_hashes,
			&mut revalidated,
		);
	}

	// Holding the lock keeps the pool from maintaining a block while the results are applied.
	let best_block = best_block.lock();
	if *best_block != Some(at) {
		trace!(target: LOG_TARGET, ?at, "Revalidation dropped: pool maintained a block.");
		return;
	}

	if !invalid_hashes.is_empty() {
		pool.validated_pool().remove_invalid(&invalid_hashes);
	}
	if !revalidated.is_empty() {
		pool.resubmit(revalidated);
	}
}

impl<Api: ChainApi> RevalidationWorker<Api> {
	fn new(api: Arc<Api>, pool: Arc<Pool<Api>>, best_block: BestBlock<Api>) -> Self {
		Self {
			api,
			pool,
			best_block,
			block_ordered: Default::default(),
			members: Default::default(),
		}
	}

	fn prepare_batch(&mut self) -> Vec<ExtrinsicHash<Api>> {
		let mut queued_exts = Vec::with_capacity(BACKGROUND_REVALIDATION_BATCH_SIZE);
		let validated_pool = self.pool.validated_pool();

		while queued_exts.len() < BACKGROUND_REVALIDATION_BATCH_SIZE {
			let Some(first_block) = self.block_ordered.keys().next().cloned() else {
				break;
			};
			let mut block_drained = false;
			if let Some(extrinsics) = self.block_ordered.get_mut(&first_block) {
				let remaining = BACKGROUND_REVALIDATION_BATCH_SIZE - queued_exts.len();
				let popped = extrinsics.iter().take(remaining).cloned().collect::<Vec<_>>();
				if popped.len() == extrinsics.len() {
					block_drained = true;
				} else {
					for hash in &popped {
						extrinsics.remove(hash);
					}
				}
				for hash in popped {
					self.members.remove(&hash);
					if validated_pool.ready_by_hash(&hash).is_some() {
						queued_exts.push(hash);
					}
				}
			}

			if block_drained {
				self.block_ordered.remove(&first_block);
			}
		}

		queued_exts
	}

	fn len(&self) -> usize {
		self.block_ordered.iter().map(|b| b.1.len()).sum()
	}

	fn push(&mut self, worker_payload: WorkerPayload<Api>) {
		// we don't add something that already scheduled for revalidation
		let transactions = worker_payload.transactions;
		let block_number = worker_payload.at;

		for tx_hash in transactions {
			// we don't add something that already scheduled for revalidation
			if self.members.contains_key(&tx_hash) {
				trace!(
					target: LOG_TARGET,
					?tx_hash,
					"Skipped adding for revalidation: Already there."
				);

				continue;
			}

			self.block_ordered
				.entry(block_number)
				.and_modify(|value| {
					value.insert(tx_hash);
				})
				.or_insert_with(|| {
					let mut bt = HashSet::new();
					bt.insert(tx_hash);
					bt
				});
			self.members.insert(tx_hash, block_number);
		}
	}

	/// Background worker main loop.
	///
	/// It does two things: periodically tries to process some transactions
	/// from the queue and also accepts messages to enqueue some more
	/// transactions from the pool.
	pub async fn run(
		mut self,
		from_queue: TracingUnboundedReceiver<WorkerPayload<Api>>,
		interval: Duration,
	) {
		let interval_fut = futures_timer::Delay::new(interval);
		let from_queue = from_queue.fuse();
		futures::pin_mut!(interval_fut, from_queue);
		let this = &mut self;

		loop {
			futures::select! {
				// Using `fuse()` in here is okay, because we reset the interval when it has fired.
				_ = (&mut interval_fut).fuse() => {
					if this.best_block.lock().is_some() {
						let next_batch = this.prepare_batch();
						let batch_len = next_batch.len();

						if batch_len > 0 {
							batch_revalidate(
								this.pool.clone(),
								this.api.clone(),
								&this.best_block,
								next_batch,
							)
							.await;
						}

						if batch_len > 0 || this.len() > 0 {
							trace!(
								target: LOG_TARGET,
								batch_len,
								queue_len = this.len(),
								"Revalidated transactions. Left in the queue for revalidation."
							);
						}
					}

					interval_fut.reset(interval);
				},
				workload = from_queue.next() => {
					match workload {
						Some(worker_payload) => {
							let at = worker_payload.at;
							this.push(worker_payload);

							if this.members.len() > 0 {
								trace!(
									target: LOG_TARGET,
									?at,
									transactions = ?this.members,
									"Updated revalidation queue."
								);
							}

							continue;
						},
						// R.I.P. worker!
						None => break,
					}
				}
			}
		}
	}
}

/// Revalidation queue.
///
/// Can be configured background (`new_background`)
/// or immediate (just `new`).
pub struct RevalidationQueue<Api: ChainApi> {
	pool: Arc<Pool<Api>>,
	api: Arc<Api>,
	best_block: BestBlock<Api>,
	background: Option<TracingUnboundedSender<WorkerPayload<Api>>>,
}

impl<Api: ChainApi> RevalidationQueue<Api>
where
	Api: 'static,
{
	/// New revalidation queue without background worker.
	pub fn new(api: Arc<Api>, pool: Arc<Pool<Api>>) -> Self {
		Self { api, pool, best_block: Default::default(), background: None }
	}

	/// New revalidation queue with background worker.
	pub fn new_with_interval(
		api: Arc<Api>,
		pool: Arc<Pool<Api>>,
		interval: Duration,
		best_block: BlockHash<Api>,
	) -> (Self, Pin<Box<dyn Future<Output = ()> + Send>>) {
		let (to_worker, from_queue) = tracing_unbounded("mpsc_revalidation_queue", 100_000);

		let best_block = Arc::new(Mutex::new(Some(best_block)));
		let worker = RevalidationWorker::new(api.clone(), pool.clone(), best_block.clone());

		let queue = Self { api, pool, best_block, background: Some(to_worker) };

		(queue, worker.run(from_queue, interval).boxed())
	}

	/// New revalidation queue with background worker.
	pub fn new_background(
		api: Arc<Api>,
		pool: Arc<Pool<Api>>,
		best_block: BlockHash<Api>,
	) -> (Self, Pin<Box<dyn Future<Output = ()> + Send>>) {
		Self::new_with_interval(api, pool, BACKGROUND_REVALIDATION_INTERVAL, best_block)
	}

	/// Stops revalidation, and drops the results of a batch that is being validated, until
	/// [`Self::revalidate_later`] resumes it. The pool calls this before it maintains a block.
	pub fn suspend(&self) {
		*self.best_block.lock() = None;
	}

	/// Revalidates the ready transactions at `at`, a block that the pool reached without pruning
	/// the blocks before it. One of those blocks may include a transaction that is not valid at
	/// `at`, so the pool drops such a transaction instead of reporting it as invalid, and does
	/// not ban it.
	pub async fn revalidate_unpruned(&self, at: &HashAndNumber<Api::Block>) {
		let validated_pool = self.pool.validated_pool();
		let ready = validated_pool.ready_hashes();
		// The pool is not ready for block authoring before this ends.
		let priority = ValidateTransactionPriority::Maintained;
		let (outdated, revalidated) =
			validate_batch(&self.pool, &self.api, at, ready, priority).await;

		// Resubmitted first, a transaction keeps no dependency on one that a block has included.
		if !revalidated.is_empty() {
			self.pool.resubmit(revalidated);
		}
		if !outdated.is_empty() {
			validated_pool.remove_subtree(&outdated, false, |event_dispatcher, tx_hash| {
				event_dispatcher.dropped(&tx_hash)
			});
		}
	}

	/// Queue some transaction for later revalidation at `at`, the block that the pool has
	/// finished maintaining.
	///
	/// If queue configured with background worker, this will return immediately.
	/// If queue configured without background worker, this will resolve after
	/// revalidation is actually done.
	pub async fn revalidate_later(
		&self,
		at: BlockHash<Api>,
		transactions: Vec<ExtrinsicHash<Api>>,
	) {
		if transactions.len() > 0 {
			debug!(
				target: LOG_TARGET,
				transaction_count = transactions.len(),
				"Sent transactions to revalidation queue."
			);
		}

		*self.best_block.lock() = Some(at);

		if let Some(ref to_worker) = self.background {
			if let Err(error) = to_worker.unbounded_send(WorkerPayload { at, transactions }) {
				warn!(
					target: LOG_TARGET,
					?error,
					"Failed to update background worker."
				);
			}
		} else {
			debug!(
				target: LOG_TARGET,
				"Batch revalidate direct call."
			);
			let pool = self.pool.clone();
			let api = self.api.clone();
			batch_revalidate(pool, api, &self.best_block, transactions).await
		}
	}
}

#[cfg(all(test, feature = "test-helpers"))]
mod tests {
	use super::*;
	use crate::{
		common::tests::{uxt, TestApi},
		graph::Pool,
		TimedTransactionSource,
	};
	use futures::executor::block_on;
	use substrate_test_runtime::{AccountId, Transfer, H256};
	use substrate_test_runtime_client::Sr25519Keyring::{Alice, Bob};

	#[test]
	fn revalidation_queue_works() {
		let api = Arc::new(TestApi::default());
		let pool = Arc::new(Pool::new_with_staticly_sized_rotator(
			Default::default(),
			true.into(),
			api.clone(),
		));
		let queue = Arc::new(RevalidationQueue::new(api.clone(), pool.clone()));

		let uxt = uxt(Transfer {
			from: Alice.into(),
			to: AccountId::from_h256(H256::from_low_u64_be(2)),
			amount: 5,
			nonce: 0,
		});

		let han_of_block0 = api.expect_hash_and_number(0);

		let uxt_hash = block_on(pool.submit_one(
			&han_of_block0,
			TimedTransactionSource::new_external(false),
			uxt.clone().into(),
		))
		.expect("Should be valid")
		.hash();

		block_on(queue.revalidate_later(han_of_block0.hash, vec![uxt_hash]));

		// revalidated in sync offload 2nd time
		assert_eq!(api.validation_requests().len(), 2);
		// number of ready
		assert_eq!(pool.validated_pool().status().ready, 1);
	}

	#[test]
	fn revalidation_queue_skips_revalidation_for_unknown_block_hash() {
		let api = Arc::new(TestApi::default());
		let pool = Arc::new(Pool::new_with_staticly_sized_rotator(
			Default::default(),
			true.into(),
			api.clone(),
		));
		let queue = Arc::new(RevalidationQueue::new(api.clone(), pool.clone()));

		let uxt0 = uxt(Transfer {
			from: Alice.into(),
			to: AccountId::from_h256(H256::from_low_u64_be(2)),
			amount: 5,
			nonce: 0,
		});
		let uxt1 = uxt(Transfer {
			from: Bob.into(),
			to: AccountId::from_h256(H256::from_low_u64_be(2)),
			amount: 4,
			nonce: 1,
		});

		let han_of_block0 = api.expect_hash_and_number(0);
		let unknown_block = H256::repeat_byte(0x13);

		let source = TimedTransactionSource::new_external(false);
		let uxt_hashes = block_on(pool.submit_at(
			&han_of_block0,
			vec![(source.clone(), uxt0.into()), (source, uxt1.into())],
			ValidateTransactionPriority::Submitted,
		))
		.into_iter()
		.map(|r| r.expect("Should be valid").hash())
		.collect::<Vec<_>>();

		assert_eq!(api.validation_requests().len(), 2);
		assert_eq!(pool.validated_pool().status().ready, 2);

		// revalidation works fine for block 0:
		block_on(queue.revalidate_later(han_of_block0.hash, uxt_hashes.clone()));
		assert_eq!(api.validation_requests().len(), 4);
		assert_eq!(pool.validated_pool().status().ready, 2);

		// revalidation shall be skipped for unknown block:
		block_on(queue.revalidate_later(unknown_block, uxt_hashes));
		// no revalidation shall be done
		assert_eq!(api.validation_requests().len(), 4);
		// number of ready shall not change
		assert_eq!(pool.validated_pool().status().ready, 2);
	}

	#[test]
	fn prepare_batch_is_bounded_regardless_of_queue_size() {
		let api = Arc::new(TestApi::default());
		let pool = Arc::new(Pool::new_with_staticly_sized_rotator(
			Default::default(),
			true.into(),
			api.clone(),
		));
		let han_of_block0 = api.expect_hash_and_number(0);

		let total = BACKGROUND_REVALIDATION_BATCH_SIZE * 5;
		let txs = (0..total).map(|nonce| {
			let tx = uxt(Transfer {
				from: Alice.into(),
				to: AccountId::from_h256(H256::from_low_u64_be(2)),
				amount: 1,
				nonce: nonce as u64,
			});
			(TimedTransactionSource::new_external(false), tx.into())
		});
		let hashes =
			block_on(pool.submit_at(&han_of_block0, txs, ValidateTransactionPriority::Submitted))
				.into_iter()
				.map(|r| r.expect("Should be valid").hash())
				.collect::<Vec<_>>();

		let best_block = Arc::new(Mutex::new(Some(han_of_block0.hash)));
		let mut worker = RevalidationWorker::new(api, pool, best_block);
		worker.push(WorkerPayload { at: han_of_block0.hash, transactions: hashes });

		let batch = worker.prepare_batch();
		assert_eq!(batch.len(), BACKGROUND_REVALIDATION_BATCH_SIZE);
		assert_eq!(worker.len(), total - BACKGROUND_REVALIDATION_BATCH_SIZE);
	}
}
