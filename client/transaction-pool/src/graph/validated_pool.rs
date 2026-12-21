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

use crate::{
	common::{
		sliding_stat::SyncDurationSlidingStats, tracing_log_xt::log_xt_trace, STAT_SLIDING_WINDOW,
	},
	insert_and_log_throttled_sync, LOG_TARGET,
};
use futures::channel::mpsc::{channel, Sender};
use indexmap::IndexMap;
use parking_lot::{Mutex, RwLock};
use sc_transaction_pool_api::{error, PoolStatus, ReadyTransactions, TransactionPriority};
use sp_blockchain::HashAndNumber;
use sp_runtime::{
	traits::SaturatedConversion,
	transaction_validity::{TransactionTag as Tag, ValidTransaction},
};
use std::{
	collections::{HashMap, HashSet},
	sync::Arc,
	time::{Duration, Instant},
};
use tracing::{debug, trace, warn, Level};

use super::{
	base_pool::{self as base, PruneStatus},
	listener::EventHandler,
	pool::{
		BlockHash, ChainApi, EventStream, ExtrinsicFor, ExtrinsicHash, Options, TransactionFor,
	},
	rotator::PoolRotator,
	watcher::Watcher,
};

/// Pre-validated transaction. Validated pool only accepts transactions wrapped in this enum.
#[derive(Debug)]
pub enum ValidatedTransaction<Hash, Ex, Error> {
	/// Transaction that has been validated successfully.
	Valid(base::Transaction<Hash, Ex>),
	/// Transaction that is invalid.
	Invalid(Hash, Error),
	/// Transaction which validity can't be determined.
	///
	/// We're notifying watchers about failure, if 'unknown' transaction is submitted.
	Unknown(Hash, Error),
}

impl<Hash, Ex, Error> ValidatedTransaction<Hash, Ex, Error> {
	/// Consume validity result, transaction data and produce ValidTransaction.
	pub fn valid_at(
		at: u64,
		hash: Hash,
		source: base::TimedTransactionSource,
		data: Ex,
		bytes: usize,
		validity: ValidTransaction,
	) -> Self {
		Self::Valid(base::Transaction {
			data,
			bytes,
			hash,
			source,
			priority: validity.priority,
			requires: validity.requires,
			provides: validity.provides,
			propagate: validity.propagate,
			valid_till: at.saturated_into::<u64>().saturating_add(validity.longevity),
		})
	}

	/// Returns priority for valid transaction, None if transaction is not valid.
	pub fn priority(&self) -> Option<TransactionPriority> {
		match self {
			ValidatedTransaction::Valid(base::Transaction { priority, .. }) => Some(*priority),
			_ => None,
		}
	}
}

/// A type of validated transaction stored in the validated pool.
pub type ValidatedTransactionFor<B> =
	ValidatedTransaction<ExtrinsicHash<B>, ExtrinsicFor<B>, <B as ChainApi>::Error>;

/// A type alias representing ValidatedPool event dispatcher for given ChainApi type.
pub type EventDispatcher<B, L> = super::listener::EventDispatcher<ExtrinsicHash<B>, B, L>;

/// A closure that returns true if the local node is a validator that can author blocks.
#[derive(Clone)]
pub struct IsValidator(Arc<Box<dyn Fn() -> bool + Send + Sync>>);

impl From<bool> for IsValidator {
	fn from(is_validator: bool) -> Self {
		Self(Arc::new(Box::new(move || is_validator)))
	}
}

impl From<Box<dyn Fn() -> bool + Send + Sync>> for IsValidator {
	fn from(is_validator: Box<dyn Fn() -> bool + Send + Sync>) -> Self {
		Self(Arc::new(is_validator))
	}
}

/// Represents the result of `submit` or `submit_and_watch` operations.
pub struct BaseSubmitOutcome<B: ChainApi, W> {
	/// The hash of the submitted transaction.
	hash: ExtrinsicHash<B>,
	/// A transaction watcher. This is `Some` for `submit_and_watch` and `None` for `submit`.
	watcher: Option<W>,

	/// The priority of the transaction. Defaults to None if unknown.
	priority: Option<TransactionPriority>,
}

/// Type alias to outcome of submission to `ValidatedPool`.
pub type ValidatedPoolSubmitOutcome<B> =
	BaseSubmitOutcome<B, Watcher<ExtrinsicHash<B>, ExtrinsicHash<B>>>;

impl<B: ChainApi, W> BaseSubmitOutcome<B, W> {
	/// Creates a new instance with given hash and priority.
	pub fn new(hash: ExtrinsicHash<B>, priority: Option<TransactionPriority>) -> Self {
		Self { hash, priority, watcher: None }
	}

	/// Sets the transaction watcher.
	pub fn with_watcher(mut self, watcher: W) -> Self {
		self.watcher = Some(watcher);
		self
	}

	/// Provides priority of submitted transaction.
	pub fn priority(&self) -> Option<TransactionPriority> {
		self.priority
	}

	/// Provides hash of submitted transaction.
	pub fn hash(&self) -> ExtrinsicHash<B> {
		self.hash
	}

	/// Takes the watcher if present. Should only be called on outcomes of `submit_and_watch`.
	pub fn take_watcher(&mut self) -> Option<W> {
		self.watcher.take()
	}
}

/// Pool that deals with validated transactions.
pub struct ValidatedPool<B: ChainApi, L: EventHandler<B>> {
	api: Arc<B>,
	is_validator: IsValidator,
	options: Options,
	event_dispatcher: RwLock<EventDispatcher<B, L>>,
	pub(crate) pool: RwLock<base::BasePool<ExtrinsicHash<B>, ExtrinsicFor<B>>>,
	import_notification_sinks: Mutex<Vec<Sender<ExtrinsicHash<B>>>>,
	rotator: PoolRotator<ExtrinsicHash<B>>,
	enforce_limits_stats: SyncDurationSlidingStats,
}

impl<B: ChainApi, L: EventHandler<B>> ValidatedPool<B, L> {
	/// Create a new transaction pool with statically sized rotator.
	pub fn new_with_staticly_sized_rotator(
		options: Options,
		is_validator: IsValidator,
		api: Arc<B>,
	) -> Self {
		let ban_time = options.ban_time;
		Self::new_with_rotator(options, is_validator, api, PoolRotator::new(ban_time), None)
	}

	/// Create a new transaction pool.
	pub fn new(options: Options, is_validator: IsValidator, api: Arc<B>) -> Self {
		let ban_time = options.ban_time;
		let total_count = options.total_count();
		Self::new_with_rotator(
			options,
			is_validator,
			api,
			PoolRotator::new_with_expected_size(ban_time, total_count),
			None,
		)
	}

	/// Create a new transaction pool with given event handler.
	pub fn new_with_event_handler(
		options: Options,
		is_validator: IsValidator,
		api: Arc<B>,
		event_handler: L,
	) -> Self {
		let ban_time = options.ban_time;
		let total_count = options.total_count();
		Self::new_with_rotator(
			options,
			is_validator,
			api,
			PoolRotator::new_with_expected_size(ban_time, total_count),
			Some(event_handler),
		)
	}

	fn new_with_rotator(
		options: Options,
		is_validator: IsValidator,
		api: Arc<B>,
		rotator: PoolRotator<ExtrinsicHash<B>>,
		event_handler: Option<L>,
	) -> Self {
		let base_pool = base::BasePool::new(options.reject_future_transactions);
		Self {
			is_validator,
			options,
			event_dispatcher: RwLock::new(EventDispatcher::new_with_event_handler(event_handler)),
			api,
			pool: RwLock::new(base_pool),
			import_notification_sinks: Default::default(),
			rotator,
			enforce_limits_stats: SyncDurationSlidingStats::new(Duration::from_secs(
				STAT_SLIDING_WINDOW,
			)),
		}
	}

	/// Returns the pool configuration options.
	pub fn options(&self) -> &Options {
		&self.options
	}

	/// Bans given set of hashes.
	pub fn ban(&self, now: &Instant, hashes: impl IntoIterator<Item = ExtrinsicHash<B>>) {
		self.rotator.ban(now, hashes)
	}

	/// Returns true if transaction with given hash is currently banned from the pool.
	pub fn is_banned(&self, hash: &ExtrinsicHash<B>) -> bool {
		self.rotator.is_banned(hash)
	}

	/// A fast check before doing any further processing of a transaction, like validation.
	///
	/// If `ignore_banned` is `true`, it will not check if the transaction is banned.
	///
	/// It checks if the transaction is already imported or banned. If so, it returns an error.
	pub fn check_is_known(
		&self,
		tx_hash: &ExtrinsicHash<B>,
		ignore_banned: bool,
	) -> Result<(), B::Error> {
		if !ignore_banned && self.is_banned(tx_hash) {
			Err(error::Error::TemporarilyBanned.into())
		} else if self.pool.read().is_imported(tx_hash) {
			Err(error::Error::AlreadyImported(Box::new(*tx_hash)).into())
		} else {
			Ok(())
		}
	}

	/// Imports a bunch of pre-validated transactions to the pool.
	pub fn submit(
		&self,
		txs: impl IntoIterator<Item = ValidatedTransactionFor<B>>,
	) -> Vec<Result<ValidatedPoolSubmitOutcome<B>, B::Error>> {
		let results = txs
			.into_iter()
			.map(|validated_tx| self.submit_one(validated_tx))
			.collect::<Vec<_>>();

		// only enforce limits if there is at least one imported transaction
		let removed = if results.iter().any(|res| res.is_ok()) {
			let start = Instant::now();
			let removed = self.enforce_limits();
			insert_and_log_throttled_sync!(
				Level::DEBUG,
				target:"txpool",
				prefix:"enforce_limits_stats",
				self.enforce_limits_stats,
				start.elapsed().into()
			);
			removed
		} else {
			Default::default()
		};

		results
			.into_iter()
			.map(|res| match res {
				Ok(outcome) if removed.contains(&outcome.hash) =>
					Err(error::Error::ImmediatelyDropped.into()),
				other => other,
			})
			.collect()
	}

	/// Submit single pre-validated transaction to the pool.
	///
	/// A transaction that is not imported gets no event here. Only the caller knows whether it
	/// was in the pool before, with a watcher that awaits a final status.
	fn submit_one(
		&self,
		tx: ValidatedTransactionFor<B>,
	) -> Result<ValidatedPoolSubmitOutcome<B>, B::Error> {
		match tx {
			ValidatedTransaction::Valid(tx) => {
				let priority = tx.priority;
				trace!(
					target: LOG_TARGET,
					tx_hash = ?tx.hash,
					"ValidatedPool::submit_one"
				);
				if !tx.propagate && !(self.is_validator.0)() {
					return Err(error::Error::Unactionable.into());
				}

				let imported = self.pool.write().import(tx)?;

				if let base::Imported::Ready { ref hash, .. } = imported {
					let sinks = &mut self.import_notification_sinks.lock();
					sinks.retain_mut(|sink| match sink.try_send(*hash) {
						Ok(()) => true,
						Err(e) =>
							if e.is_full() {
								warn!(
									target: LOG_TARGET,
									tx_hash = ?hash,
									"Trying to notify an import but the channel is full"
								);
								true
							} else {
								false
							},
					});
				}

				let mut event_dispatcher = self.event_dispatcher.write();
				fire_events(&mut *event_dispatcher, &imported);
				Ok(ValidatedPoolSubmitOutcome::new(*imported.hash(), Some(priority)))
			},
			ValidatedTransaction::Invalid(tx_hash, error) => {
				trace!(
					target: LOG_TARGET,
					?tx_hash,
					?error,
					"ValidatedPool::submit_one invalid"
				);
				Err(self.ban_if_newly_invalid(tx_hash, error))
			},
			ValidatedTransaction::Unknown(tx_hash, error) => {
				trace!(
					target: LOG_TARGET,
					?tx_hash,
					?error,
					"ValidatedPool::submit_one unknown"
				);
				Err(error)
			},
		}
	}

	fn enforce_limits(&self) -> HashSet<ExtrinsicHash<B>> {
		let status = self.pool.read().status();
		let ready_limit = &self.options.ready;
		let future_limit = &self.options.future;

		if ready_limit.is_exceeded(status.ready, status.ready_bytes) ||
			future_limit.is_exceeded(status.future, status.future_bytes)
		{
			trace!(
				target: LOG_TARGET,
				ready_count = ready_limit.count,
				ready_kb = ready_limit.total_bytes / 1024,
				future_count = future_limit.count,
				future_kb = future_limit.total_bytes / 1024,
				"Enforcing limits"
			);

			// clean up the pool
			let removed = {
				let mut pool = self.pool.write();
				let removed = pool
					.enforce_limits(ready_limit, future_limit)
					.into_iter()
					.map(|x| x.hash)
					.collect::<HashSet<_>>();
				// ban all removed transactions
				self.rotator.ban(&Instant::now(), removed.iter().copied());
				removed
			};
			if !removed.is_empty() {
				trace!(
					target: LOG_TARGET,
					dropped_count = removed.len(),
					"Enforcing limits"
				);
			}

			// run notifications
			let mut event_dispatcher = self.event_dispatcher.write();
			for h in &removed {
				event_dispatcher.limits_enforced(h);
			}

			removed
		} else {
			Default::default()
		}
	}

	/// Import a single extrinsic and starts to watch their progress in the pool.
	pub fn submit_and_watch(
		&self,
		tx: ValidatedTransactionFor<B>,
	) -> Result<ValidatedPoolSubmitOutcome<B>, B::Error> {
		match tx {
			ValidatedTransaction::Valid(tx) => {
				let hash = self.api.hash_and_length(&tx.data).0;
				let watcher = self.create_watcher(hash);
				let mut results = self.submit(std::iter::once(ValidatedTransaction::Valid(tx)));
				// We submitted exactly one transaction, so we get exactly one result
				match results.pop() {
					Some(Ok(outcome)) => Ok(outcome.with_watcher(watcher)),
					Some(Err(err)) => {
						// Import failed after `create_watcher`. Drop the unused watcher and
						// reclaim its map entry / closed sender — otherwise eventless
						// failures (AlreadyImported, TooLowPriority, …) leak permanently
						// because cleanup only happens inside `fire`.
						drop(watcher);
						self.event_dispatcher.write().reclaim_closed_watcher(&hash);
						Err(err)
					},
					None => {
						drop(watcher);
						self.event_dispatcher.write().reclaim_closed_watcher(&hash);
						Err(sc_transaction_pool_api::error::Error::InvalidBlockId(
							"submit returned no results".into(),
						)
						.into())
					},
				}
			},
			ValidatedTransaction::Invalid(hash, err) => Err(self.ban_if_newly_invalid(hash, err)),
			ValidatedTransaction::Unknown(_, err) => Err(err),
		}
	}

	/// Bans a transaction rejected during submission unless it was already banned or imported.
	fn ban_if_newly_invalid(&self, tx_hash: ExtrinsicHash<B>, error: B::Error) -> B::Error {
		match error::IntoPoolError::into_pool_error(error) {
			Ok(err @ (error::Error::TemporarilyBanned | error::Error::AlreadyImported(_))) =>
				err.into(),
			Ok(err) => {
				self.rotator.ban(&Instant::now(), std::iter::once(tx_hash));
				err.into()
			},
			Err(err) => {
				self.rotator.ban(&Instant::now(), std::iter::once(tx_hash));
				err
			},
		}
	}

	/// Creates a new watcher for given extrinsic.
	pub fn create_watcher(
		&self,
		tx_hash: ExtrinsicHash<B>,
	) -> Watcher<ExtrinsicHash<B>, ExtrinsicHash<B>> {
		self.event_dispatcher.write().create_watcher(tx_hash)
	}

	/// Provides a list of hashes for all watched transactions in the pool.
	pub fn watched_transactions(&self) -> Vec<ExtrinsicHash<B>> {
		self.event_dispatcher.read().watched_transactions().map(Clone::clone).collect()
	}

	/// Resubmits revalidated transactions back to the pool.
	///
	/// Removes and then submits passed transactions and all dependent transactions.
	/// Transactions that are missing from the pool are not submitted.
	pub fn resubmit(
		&self,
		mut updated_transactions: IndexMap<ExtrinsicHash<B>, ValidatedTransactionFor<B>>,
	) {
		#[derive(Debug, Clone, Copy, PartialEq)]
		enum Status {
			Future,
			Ready,
			Failed,
			Dropped,
		}

		let (mut initial_statuses, final_statuses) = {
			let mut pool = self.pool.write();

			// remove all passed transactions from the ready/future queues
			// (this may remove additional transactions as well)
			//
			// for every transaction that has an entry in the `updated_transactions`,
			// we store updated validation result in txs_to_resubmit
			// for every transaction that has no entry in the `updated_transactions`,
			// we store last validation result (i.e. the pool entry) in txs_to_resubmit
			let mut initial_statuses = HashMap::new();
			let mut txs_to_resubmit = Vec::with_capacity(updated_transactions.len());
			while !updated_transactions.is_empty() {
				// Get the next hash - the while condition guarantees this exists
				let Some(hash) = updated_transactions.keys().next().cloned() else {
					break;
				};

				// note we are not considering tx with hash invalid here - we just want
				// to remove it along with dependent transactions and `remove_subtree()`
				// does exactly what we need
				let removed = pool.remove_subtree(&[hash]);
				for removed_tx in removed {
					let removed_hash = removed_tx.hash;
					let updated_transaction = updated_transactions.shift_remove(&removed_hash);
					let tx_to_resubmit = if let Some(updated_tx) = updated_transaction {
						updated_tx
					} else {
						// in most cases we'll end up in successful `try_unwrap`, but if not
						// we still need to reinsert transaction back to the pool => duplicate call
						let transaction = match Arc::try_unwrap(removed_tx) {
							Ok(transaction) => transaction,
							Err(transaction) => transaction.duplicate(),
						};
						ValidatedTransaction::Valid(transaction)
					};

					initial_statuses.insert(removed_hash, Status::Ready);
					txs_to_resubmit.push((removed_hash, tx_to_resubmit));
				}
				// make sure to remove the hash even if it's not present in the pool anymore.
				updated_transactions.shift_remove(&hash);
			}

			// if we're rejecting future transactions, then insertion order matters here:
			// if tx1 depends on tx2, then if tx1 is inserted before tx2, then it goes
			// to the future queue and gets rejected immediately
			// => let's temporary stop rejection and clear future queue before return
			pool.with_futures_enabled(|pool, reject_future_transactions| {
				// now resubmit all removed transactions back to the pool
				let mut final_statuses = HashMap::new();
				for (tx_hash, tx_to_resubmit) in txs_to_resubmit {
					match tx_to_resubmit {
						ValidatedTransaction::Valid(tx) => match pool.import(tx) {
							Ok(imported) => match imported {
								base::Imported::Ready { promoted, failed, removed, .. } => {
									final_statuses.insert(tx_hash, Status::Ready);
									for hash in promoted {
										final_statuses.insert(hash, Status::Ready);
									}
									for hash in failed {
										final_statuses.insert(hash, Status::Failed);
									}
									for tx in removed {
										final_statuses.insert(tx.hash, Status::Dropped);
									}
								},
								base::Imported::Future { .. } => {
									final_statuses.insert(tx_hash, Status::Future);
								},
							},
							Err(error) => {
								// we do not want to fail if single transaction import has failed
								// nor we do want to propagate this error, because it could tx
								// unknown to caller => let's just notify listeners (and issue debug
								// message)
								warn!(
									target: LOG_TARGET,
									?tx_hash,
									%error,
									"Removing invalid transaction from update"
								);
								final_statuses.insert(tx_hash, Status::Failed);
							},
						},
						ValidatedTransaction::Invalid(_, _) |
						ValidatedTransaction::Unknown(_, _) => {
							final_statuses.insert(tx_hash, Status::Failed);
						},
					}
				}

				// if the pool is configured to reject future transactions, let's clear the future
				// queue, updating final statuses as required
				if reject_future_transactions {
					for future_tx in pool.clear_future() {
						final_statuses.insert(future_tx.hash, Status::Dropped);
					}
				}

				(initial_statuses, final_statuses)
			})
		};

		// and now let's notify listeners about status changes
		let mut event_dispatcher = self.event_dispatcher.write();
		for (hash, final_status) in final_statuses {
			let initial_status = initial_statuses.remove(&hash);
			if initial_status.is_none() || Some(final_status) != initial_status {
				match final_status {
					Status::Future => event_dispatcher.future(&hash),
					Status::Ready => event_dispatcher.ready(&hash, None),
					Status::Dropped => event_dispatcher.dropped(&hash),
					Status::Failed => event_dispatcher.invalid(&hash),
				}
			}
		}
	}

	/// For each extrinsic, returns tags that it provides (if known), or None (if it is unknown).
	pub fn extrinsics_tags(&self, hashes: &[ExtrinsicHash<B>]) -> Vec<Option<Vec<Tag>>> {
		self.pool
			.read()
			.by_hashes(hashes)
			.into_iter()
			.map(|existing_in_pool| {
				existing_in_pool.map(|transaction| transaction.provides.to_vec())
			})
			.collect()
	}

	/// Get ready transaction by hash
	pub fn ready_by_hash(&self, hash: &ExtrinsicHash<B>) -> Option<TransactionFor<B>> {
		self.pool.read().ready_by_hash(hash)
	}

	/// Prunes ready transactions that provide given list of tags.
	pub fn prune_tags(
		&self,
		tags: impl IntoIterator<Item = Tag>,
	) -> PruneStatus<ExtrinsicHash<B>, ExtrinsicFor<B>> {
		// Perform tag-based pruning in the base pool
		let status = self.pool.write().prune_tags(tags);
		// Notify event listeners of all transactions
		// that were promoted to `Ready` or were dropped.
		{
			let mut event_dispatcher = self.event_dispatcher.write();
			for promoted in &status.promoted {
				fire_events(&mut *event_dispatcher, promoted);
			}
			for f in &status.failed {
				event_dispatcher.dropped(f);
			}
		}

		status
	}

	/// Resubmit transactions that have been revalidated after prune_tags call.
	pub fn resubmit_pruned(
		&self,
		at: &HashAndNumber<B::Block>,
		known_imported_hashes: impl IntoIterator<Item = ExtrinsicHash<B>> + Clone,
		pruned_hashes: Vec<ExtrinsicHash<B>>,
		pruned_xts: Vec<ValidatedTransactionFor<B>>,
	) {
		debug_assert_eq!(pruned_hashes.len(), pruned_xts.len());

		// Resubmit pruned transactions back to the pool. Tag-based pruning may over-prune
		// (removing dependents in the subtree), so still-valid collateral txs need to be
		// re-added.
		let results = self.submit(pruned_xts);

		let known_imported: HashSet<_> = known_imported_hashes.clone().into_iter().collect();

		// Pruned transactions that did not return to the pool and are absent from the block body
		// have left the pool for good; `submit` only bans them, so notify their watchers here.
		let left_pool = {
			let pool = self.pool.read();
			results
				.into_iter()
				.zip(pruned_hashes)
				.filter(|(_, hash)| !known_imported.contains(hash) && !pool.is_imported(hash))
				.collect::<Vec<_>>()
		};
		{
			let mut event_dispatcher = self.event_dispatcher.write();
			for (result, hash) in left_pool {
				let invalid = matches!(
					result.map_err(error::IntoPoolError::into_pool_error),
					Err(Ok(error::Error::InvalidTransaction(_)))
				);
				if invalid {
					event_dispatcher.invalid(&hash);
				} else {
					event_dispatcher.dropped(&hash);
				}
			}
		}

		// Fire `pruned` (InBlock) notifications only for `known_imported_hashes` — the
		// hashes of extrinsics actually present in the imported block body.
		self.fire_pruned(at, known_imported_hashes.into_iter());

		// perform regular cleanup of old transactions in the pool
		// and update temporary bans.
		self.clear_stale(at);
	}

	/// Fire notifications for pruned transactions.
	pub fn fire_pruned(
		&self,
		at: &HashAndNumber<B::Block>,
		hashes: impl Iterator<Item = ExtrinsicHash<B>>,
	) {
		let mut event_dispatcher = self.event_dispatcher.write();
		let mut set = HashSet::with_capacity(hashes.size_hint().0);
		for h in hashes {
			// `hashes` has possibly duplicate hashes.
			// we'd like to send out the `InBlock` notification only once.
			if !set.contains(&h) {
				event_dispatcher.pruned(at.hash, &h);
				set.insert(h);
			}
		}
	}

	/// Removes stale transactions from the pool.
	///
	/// Stale transactions are transaction beyond their longevity period.
	/// Note this function does not remove transactions that are already included in the chain.
	/// See `prune_tags` if you want this.
	pub fn clear_stale(&self, at: &HashAndNumber<B::Block>) {
		let HashAndNumber { number, .. } = *at;
		let number = number.saturated_into::<u64>();
		let now = Instant::now();
		let to_remove = {
			self.ready()
				.filter(|tx| self.rotator.ban_if_stale(&now, number, tx))
				.map(|tx| tx.hash)
				.collect::<Vec<_>>()
		};
		let futures_to_remove: Vec<ExtrinsicHash<B>> = {
			let p = self.pool.read();
			let mut hashes = Vec::new();
			for tx in p.futures() {
				if self.rotator.ban_if_stale(&now, number, tx) {
					hashes.push(tx.hash);
				}
			}
			hashes
		};
		debug!(
			target:LOG_TARGET,
			to_remove_len=to_remove.len(),
			futures_to_remove_len=futures_to_remove.len(),
			"clear_stale"
		);
		// removing old transactions
		self.remove_invalid(&to_remove);
		self.remove_invalid(&futures_to_remove);
		// clear banned transactions timeouts
		self.rotator.clear_timeouts(&now);
	}

	/// Get api reference.
	pub fn api(&self) -> &B {
		&self.api
	}

	/// Return an event stream of notifications for when transactions are imported to the pool.
	///
	/// Consumers of this stream should use the `ready` method to actually get the
	/// pending transactions in the right order.
	pub fn import_notification_stream(&self) -> EventStream<ExtrinsicHash<B>> {
		const CHANNEL_BUFFER_SIZE: usize = 1024;

		let (sink, stream) = channel(CHANNEL_BUFFER_SIZE);
		self.import_notification_sinks.lock().push(sink);
		stream
	}

	/// Invoked when extrinsics are broadcasted.
	pub fn on_broadcasted(&self, propagated: HashMap<ExtrinsicHash<B>, Vec<String>>) {
		let mut event_dispatcher = self.event_dispatcher.write();
		for (hash, peers) in propagated.into_iter() {
			event_dispatcher.broadcasted(&hash, peers);
		}
	}

	/// Remove a subtree of transactions from the pool and mark them invalid.
	///
	/// The transactions passed as an argument will be additionally banned
	/// to prevent them from entering the pool right away.
	/// Note this is not the case for the dependent transactions - those may
	/// still be valid so we want to be able to re-import them.
	///
	/// For every removed transaction an Invalid event is triggered.
	///
	/// Returns the list of actually removed transactions, which may include transactions dependent
	/// on provided set.
	pub fn remove_invalid(&self, hashes: &[ExtrinsicHash<B>]) -> Vec<TransactionFor<B>> {
		// early exit in case there is no invalid transactions.
		if hashes.is_empty() {
			return vec![];
		}

		let invalid = self.remove_subtree(hashes, true, |listener, removed_tx_hash| {
			listener.invalid(&removed_tx_hash);
		});

		trace!(
			target: LOG_TARGET,
			removed_count = hashes.len(),
			invalid_count = invalid.len(),
			"Removed invalid transactions"
		);
		log_xt_trace!(target: LOG_TARGET, invalid.iter().map(|t| t.hash), "Removed invalid transaction");

		invalid
	}

	/// Get an iterator for ready transactions ordered by priority
	pub fn ready(&self) -> impl ReadyTransactions<Item = TransactionFor<B>> + Send {
		self.pool.read().ready()
	}

	/// Returns a Vec of hashes and extrinsics in the future pool.
	pub fn futures(&self) -> Vec<(ExtrinsicHash<B>, ExtrinsicFor<B>)> {
		self.pool.read().futures().map(|tx| (tx.hash, tx.data.clone())).collect()
	}

	/// Returns pool status.
	pub fn status(&self) -> PoolStatus {
		self.pool.read().status()
	}

	/// Notify all watchers that transactions in the block with hash have been finalized
	pub async fn on_block_finalized(&self, block_hash: BlockHash<B>) -> Result<(), B::Error> {
		trace!(
			target: LOG_TARGET,
			?block_hash,
			"Attempting to notify watchers of finalization"
		);
		self.event_dispatcher.write().finalized(block_hash);
		Ok(())
	}

	/// Notify the event_dispatcher of retracted blocks. Returns the transactions of the block
	/// that awaited finality.
	pub fn on_block_retracted(&self, block_hash: BlockHash<B>) -> Vec<ExtrinsicHash<B>> {
		self.event_dispatcher.write().retracted(block_hash)
	}

	/// Notify the event_dispatcher that those of `hashes` that are not in the pool are dropped.
	pub fn on_dropped(&self, hashes: impl IntoIterator<Item = ExtrinsicHash<B>>) {
		let dropped = {
			let pool = self.pool.read();
			hashes.into_iter().filter(|hash| !pool.is_imported(hash)).collect::<Vec<_>>()
		};
		let mut event_dispatcher = self.event_dispatcher.write();
		for hash in dropped {
			event_dispatcher.dropped(&hash);
		}
	}

	/// Removes a transaction subtree from the pool, starting from the given transaction hash.
	///
	/// This function traverses the dependency graph of transactions and removes the specified
	/// transaction along with all its descendant transactions from the pool.
	///
	/// The root transactions will be banned from re-entrering the pool if `ban_transactions` is
	/// true. Descendant transactions may be re-submitted to the pool if required.
	///
	/// A `event_disaptcher_action` callback function is invoked for every transaction that is
	/// removed, providing a reference to the pool's event dispatcher and the hash of the removed
	/// transaction. This allows to trigger the required events.
	///
	/// Returns a vector containing the hashes of all removed transactions, including the root
	/// transaction specified by `tx_hash`.
	pub fn remove_subtree<F>(
		&self,
		hashes: &[ExtrinsicHash<B>],
		ban_transactions: bool,
		event_dispatcher_action: F,
	) -> Vec<TransactionFor<B>>
	where
		F: Fn(&mut EventDispatcher<B, L>, ExtrinsicHash<B>),
	{
		// temporarily ban removed transactions if requested
		if ban_transactions {
			self.rotator.ban(&Instant::now(), hashes.iter().cloned());
		};
		let removed = self.pool.write().remove_subtree(hashes);

		removed
			.into_iter()
			.map(|tx| {
				let removed_tx_hash = tx.hash;
				let mut event_dispatcher = self.event_dispatcher.write();
				event_dispatcher_action(&mut *event_dispatcher, removed_tx_hash);
				tx.clone()
			})
			.collect::<Vec<_>>()
	}
}

fn fire_events<B, L, Ex>(
	event_dispatcher: &mut EventDispatcher<B, L>,
	imported: &base::Imported<ExtrinsicHash<B>, Ex>,
) where
	B: ChainApi,
	L: EventHandler<B>,
{
	match *imported {
		base::Imported::Ready { ref promoted, ref failed, ref removed, ref hash } => {
			event_dispatcher.ready(hash, None);
			failed.iter().for_each(|f| event_dispatcher.invalid(f));
			removed.iter().for_each(|r| event_dispatcher.usurped(&r.hash, hash));
			promoted.iter().for_each(|p| event_dispatcher.ready(p, None));
		},
		base::Imported::Future { ref hash } => event_dispatcher.future(hash),
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::common::mock_api::{xt, MockChainApi};
	use codec::Encode;
	use futures::executor::block_on_stream;
	use sc_transaction_pool_api::{error::Error as TxPoolError, TransactionStatus};
	use sp_core::H256;
	use sp_runtime::transaction_validity::InvalidTransaction;

	fn pool() -> ValidatedPool<MockChainApi, ()> {
		ValidatedPool::new(Options::default(), true.into(), Arc::new(MockChainApi::default()))
	}

	fn valid_tx(
		api: &MockChainApi,
		value: u64,
		priority: TransactionPriority,
		provides: Tag,
	) -> ValidatedTransactionFor<MockChainApi> {
		let data = Arc::new(xt(value));
		let (hash, bytes) = api.hash_and_length(&data);
		ValidatedTransaction::valid_at(
			0,
			hash,
			base::TimedTransactionSource::new_external(false),
			data,
			bytes,
			ValidTransaction {
				priority,
				requires: vec![],
				provides: vec![provides],
				longevity: 64,
				propagate: true,
			},
		)
	}

	/// `submit` then `submit_and_watch` of the same hash fails with AlreadyImported and
	/// must not leave an orphaned watcher map entry.
	#[test]
	fn submit_and_watch_already_imported_does_not_leak_watcher() {
		let pool = pool();
		let api = pool.api();
		let tag = 1u64.encode();
		let tx = valid_tx(api, 1, 10, tag.clone());

		assert!(pool.submit(std::iter::once(tx)).pop().unwrap().is_ok());
		assert!(pool.watched_transactions().is_empty());

		let duplicate = valid_tx(api, 1, 10, tag);
		let err = pool.submit_and_watch(duplicate).map(|_| ()).unwrap_err();
		assert!(matches!(err, TxPoolError::AlreadyImported(_)));
		assert!(
			pool.watched_transactions().is_empty(),
			"AlreadyImported after create_watcher must reclaim watcher state"
		);
	}

	/// A lower-priority conflicting replacement fails with TooLowPriority and must not
	/// leave an orphaned watcher map entry.
	#[test]
	fn submit_and_watch_too_low_priority_does_not_leak_watcher() {
		let pool = pool();
		let api = pool.api();
		// Distinct extrinsic hashes that compete for the same provides tag.
		let tag = b"shared-tag".to_vec();

		assert!(pool
			.submit(std::iter::once(valid_tx(api, 7, 100, tag.clone())))
			.pop()
			.unwrap()
			.is_ok());

		let low = valid_tx(api, 8, 1, tag);
		let err = pool.submit_and_watch(low).map(|_| ()).unwrap_err();
		assert!(matches!(err, TxPoolError::TooLowPriority { .. }));
		assert!(
			pool.watched_transactions().is_empty(),
			"TooLowPriority after create_watcher must reclaim watcher state"
		);
	}

	/// Successful submit_and_watch still registers a watcher.
	#[test]
	fn submit_and_watch_success_keeps_watcher() {
		let pool = pool();
		let api = pool.api();
		let mut outcome = pool
			.submit_and_watch(valid_tx(api, 3, 10, 3u64.encode()))
			.map_err(|e| e.to_string())
			.unwrap();
		assert!(outcome.take_watcher().is_some());
		assert_eq!(pool.watched_transactions().len(), 1);
	}

	/// A pruned transaction that fails revalidation and is absent from the block body has left
	/// the pool for good: its watcher must end with `Invalid`, while transactions from the block
	/// body get `InBlock` only.
	#[test]
	fn resubmit_pruned_reports_invalid_for_failed_transactions_absent_from_block() {
		let pool = pool();
		let api = pool.api();
		let hash_of = |value| api.hash_and_length(&xt(value)).0;
		let (in_block_hash, stale_hash) = (hash_of(1), hash_of(2));
		let [in_block_watcher, stale_watcher] = [1u64, 2].map(|value| {
			pool.submit_and_watch(valid_tx(api, value, 10, value.encode()))
				.map_err(|e| e.to_string())
				.unwrap()
				.take_watcher()
				.expect("watched submission returns a watcher")
				.into_stream()
		});
		let at = HashAndNumber { hash: H256::from_low_u64_be(1), number: 1 };

		pool.prune_tags(vec![1u64.encode(), 2u64.encode()]);
		pool.resubmit_pruned(
			&at,
			vec![in_block_hash],
			vec![in_block_hash, stale_hash],
			vec![
				ValidatedTransaction::Invalid(in_block_hash, TxPoolError::TemporarilyBanned),
				ValidatedTransaction::Invalid(
					stale_hash,
					TxPoolError::InvalidTransaction(InvalidTransaction::Stale),
				),
			],
		);

		assert_eq!(pool.watched_transactions(), vec![in_block_hash]);
		let mut in_block_events = block_on_stream(in_block_watcher);
		assert_eq!(in_block_events.next(), Some(TransactionStatus::Ready));
		assert_eq!(in_block_events.next(), Some(TransactionStatus::InBlock((at.hash, 0))));
		assert_eq!(
			block_on_stream(stale_watcher).collect::<Vec<_>>(),
			vec![TransactionStatus::Ready, TransactionStatus::Invalid]
		);
	}

	#[test]
	fn retrying_temporarily_banned_tx_does_not_renew_ban() {
		let ban_time = Duration::from_millis(80);
		let pool = ValidatedPool::<MockChainApi, ()>::new(
			Options { ban_time, ..Options::default() },
			true.into(),
			Arc::new(MockChainApi::default()),
		);
		let hash = pool.api().hash_and_length(&xt(99)).0;

		pool.ban(&Instant::now(), std::iter::once(hash));
		assert!(pool.is_banned(&hash));

		std::thread::sleep(Duration::from_millis(45));

		let watch_err = pool
			.submit_and_watch(ValidatedTransaction::Invalid(hash, TxPoolError::TemporarilyBanned))
			.map(|_| ())
			.unwrap_err();
		assert!(matches!(watch_err, TxPoolError::TemporarilyBanned));

		let submit_err = pool
			.submit(std::iter::once(ValidatedTransaction::Invalid(
				hash,
				TxPoolError::TemporarilyBanned,
			)))
			.pop()
			.unwrap()
			.map(|_| ())
			.unwrap_err();
		assert!(matches!(submit_err, TxPoolError::TemporarilyBanned));

		// Past the original 80ms expiry, but well before a renewed 80ms ban from the retries.
		std::thread::sleep(Duration::from_millis(45));
		assert!(!pool.is_banned(&hash), "retrying a banned tx must not extend its ban");
	}

	#[test]
	fn already_imported_invalid_result_does_not_ban_tx() {
		let pool = pool();
		let hash = pool.api().hash_and_length(&xt(100)).0;

		let watch_err = pool
			.submit_and_watch(ValidatedTransaction::Invalid(
				hash,
				TxPoolError::AlreadyImported(Box::new(hash)),
			))
			.map(|_| ())
			.unwrap_err();
		assert!(matches!(watch_err, TxPoolError::AlreadyImported(_)));
		assert!(!pool.is_banned(&hash));

		let submit_err = pool
			.submit(std::iter::once(ValidatedTransaction::Invalid(
				hash,
				TxPoolError::AlreadyImported(Box::new(hash)),
			)))
			.pop()
			.unwrap()
			.map(|_| ())
			.unwrap_err();
		assert!(matches!(submit_err, TxPoolError::AlreadyImported(_)));
		assert!(!pool.is_banned(&hash));
	}
}
