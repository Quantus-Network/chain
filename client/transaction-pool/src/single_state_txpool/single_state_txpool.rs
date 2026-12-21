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

//! Substrate transaction pool implementation.

use super::{metrics::MetricsLink as PrometheusMetrics, revalidation};
pub use crate::{
	api::FullChainApi,
	graph::{ChainApi, ValidatedTransaction},
};
use crate::{
	common::{
		enactment_state::{EnactmentAction, EnactmentState},
		error,
		tracing_log_xt::log_xt_trace,
	},
	graph::{
		self, base_pool::TimedTransactionSource, EventHandler, ExtrinsicHash, IsValidator,
		RawExtrinsicFor,
	},
	ReadyIteratorFor, ValidateTransactionPriority, LOG_TARGET,
};
use async_trait::async_trait;
use futures::{channel::oneshot, future, prelude::*, Future, FutureExt};
use parking_lot::Mutex;
use prometheus_endpoint::Registry as PrometheusRegistry;
use sc_transaction_pool_api::{
	error::Error as TxPoolError, ChainEvent, ImportNotificationStream, MaintainedTransactionPool,
	PoolStatus, TransactionFor, TransactionPool, TransactionSource, TransactionStatusStreamFor,
	TxHash, TxInvalidityReportMap,
};
use sp_blockchain::{HashAndNumber, TreeRoute};
use sp_core::traits::SpawnEssentialNamed;
use sp_runtime::{
	generic::BlockId,
	traits::{AtLeast32Bit, Block as BlockT, Header as HeaderT, NumberFor, SaturatedConversion},
	transaction_validity::{TransactionTag as Tag, TransactionValidityError},
};
use std::{
	collections::{HashMap, HashSet},
	pin::Pin,
	sync::Arc,
	time::Instant,
};
use tokio::select;
use tracing::{trace, warn};

/// Basic implementation of transaction pool that can be customized by providing PoolApi.
pub struct BasicPool<PoolApi, Block>
where
	Block: BlockT,
	PoolApi: graph::ChainApi<Block = Block>,
{
	pool: Arc<graph::Pool<PoolApi, ()>>,
	api: Arc<PoolApi>,
	revalidation_strategy: Arc<Mutex<RevalidationStrategy<NumberFor<Block>>>>,
	revalidation_queue: Arc<revalidation::RevalidationQueue<PoolApi>>,
	ready_poll: Arc<Mutex<ReadyPoll<ReadyIteratorFor<PoolApi>, Block>>>,
	metrics: PrometheusMetrics,
	enactment_state: Arc<Mutex<EnactmentState<Block>>>,
}

struct ReadyPoll<T, Block: BlockT> {
	/// The block that the pool has finished maintaining, or `None` while it maintains another.
	maintained: Option<Block::Hash>,
	pollers: Vec<(Block::Hash, oneshot::Sender<T>)>,
}

impl<T, Block: BlockT> ReadyPoll<T, Block> {
	fn new(best_block: Block::Hash) -> Self {
		Self { maintained: Some(best_block), pollers: Default::default() }
	}

	/// Marks `block` as maintained and answers the pollers that wait for it.
	fn trigger(&mut self, block: Block::Hash, iterator_factory: impl Fn() -> T) {
		self.maintained = Some(block);

		let mut idx = 0;
		while idx < self.pollers.len() {
			if self.pollers[idx].0 == block {
				let poller_sender = self.pollers.swap_remove(idx);
				trace!(
					target: LOG_TARGET,
					?block,
					"Sending ready signal."
				);
				let _ = poller_sender.1.send(iterator_factory());
			} else if self.pollers[idx].1.is_canceled() {
				// Nobody waits for it, and the pool may never maintain its block.
				self.pollers.swap_remove(idx);
			} else {
				idx += 1;
			}
		}
	}

	fn add(&mut self, block: Block::Hash) -> oneshot::Receiver<T> {
		let (sender, receiver) = oneshot::channel();
		self.pollers.push((block, sender));
		receiver
	}
}

/// Type of revalidation.
pub enum RevalidationType {
	/// Light revalidation type.
	///
	/// During maintenance, transaction pool makes periodic revalidation
	/// of all transactions depending on number of blocks or time passed.
	/// Also this kind of revalidation does not resubmit transactions from
	/// retracted blocks, since it is too expensive.
	Light,

	/// Full revalidation type.
	///
	/// During maintenance, transaction pool revalidates some fixed amount of
	/// transactions from the pool of valid transactions.
	Full,
}

impl<PoolApi, Block> BasicPool<PoolApi, Block>
where
	Block: BlockT,
	PoolApi: graph::ChainApi<Block = Block> + 'static,
{
	/// Create new basic transaction pool with provided api, for tests.
	pub fn new_test(
		pool_api: Arc<PoolApi>,
		best_block_hash: Block::Hash,
		finalized_hash: Block::Hash,
		options: graph::Options,
	) -> (Self, Pin<Box<dyn Future<Output = ()> + Send>>) {
		let pool = Arc::new(graph::Pool::new_with_staticly_sized_rotator(
			options,
			true.into(),
			pool_api.clone(),
		));
		let (revalidation_queue, background_task) = revalidation::RevalidationQueue::new_background(
			pool_api.clone(),
			pool.clone(),
			finalized_hash,
		);
		(
			Self {
				api: pool_api,
				pool,
				revalidation_queue: Arc::new(revalidation_queue),
				revalidation_strategy: Arc::new(Mutex::new(RevalidationStrategy::Always)),
				ready_poll: Arc::new(Mutex::new(ReadyPoll::new(best_block_hash))),
				metrics: Default::default(),
				enactment_state: Arc::new(Mutex::new(EnactmentState::new(
					best_block_hash,
					finalized_hash,
				))),
			},
			background_task,
		)
	}

	/// Create new basic transaction pool with provided api and custom
	/// revalidation type.
	pub fn with_revalidation_type(
		options: graph::Options,
		is_validator: IsValidator,
		pool_api: Arc<PoolApi>,
		prometheus: Option<&PrometheusRegistry>,
		revalidation_type: RevalidationType,
		spawner: impl SpawnEssentialNamed,
		best_block_hash: Block::Hash,
		finalized_hash: Block::Hash,
	) -> Self {
		let pool = Arc::new(graph::Pool::new_with_staticly_sized_rotator(
			options,
			is_validator,
			pool_api.clone(),
		));
		let (revalidation_queue, background_task) = match revalidation_type {
			RevalidationType::Light =>
				(revalidation::RevalidationQueue::new(pool_api.clone(), pool.clone()), None),
			RevalidationType::Full => {
				let (queue, background) = revalidation::RevalidationQueue::new_background(
					pool_api.clone(),
					pool.clone(),
					finalized_hash,
				);
				(queue, Some(background))
			},
		};

		if let Some(background_task) = background_task {
			spawner.spawn_essential("txpool-background", Some("transaction-pool"), background_task);
		}

		Self {
			api: pool_api,
			pool,
			revalidation_queue: Arc::new(revalidation_queue),
			revalidation_strategy: Arc::new(Mutex::new(match revalidation_type {
				RevalidationType::Light =>
					RevalidationStrategy::Light(RevalidationStatus::NotScheduled),
				RevalidationType::Full => RevalidationStrategy::Always,
			})),
			ready_poll: Arc::new(Mutex::new(ReadyPoll::new(best_block_hash))),
			metrics: PrometheusMetrics::new(prometheus),
			enactment_state: Arc::new(Mutex::new(EnactmentState::new(
				best_block_hash,
				finalized_hash,
			))),
		}
	}

	/// Gets shared reference to the underlying pool.
	pub fn pool(&self) -> &Arc<graph::Pool<PoolApi, ()>> {
		&self.pool
	}

	/// Get access to the underlying api
	pub fn api(&self) -> &PoolApi {
		&self.api
	}

	/// Returns a predicate that holds for each further transaction of a batch for as long as
	/// the pool could hold the whole batch, by count and by cumulative bytes. Taking a batch
	/// only while it holds bounds the validation work and the memory of the batch before the
	/// pool storage limits, which are enforced only after validation, can engage.
	fn admission(&self) -> impl FnMut(&RawExtrinsicFor<PoolApi>) -> bool + '_ {
		let options = self.pool.validated_pool().options();
		let max_count = options.total_count();
		let max_bytes = options.ready.total_bytes.saturating_add(options.future.total_bytes);
		let (mut count, mut bytes) = (0usize, 0usize);
		move |xt| {
			count += 1;
			bytes = bytes.saturating_add(self.api.hash_and_length(xt).1);
			count <= max_count && bytes <= max_bytes
		}
	}

	async fn ready_at_with_timeout_internal(
		&self,
		at: Block::Hash,
		timeout: std::time::Duration,
	) -> ReadyIteratorFor<PoolApi> {
		select! {
			ready = self.ready_at(at)=> ready,
			// What is ready before `at` is maintained may be in `at` or one of its ancestors.
			_ = futures_timer::Delay::new(timeout)=> Box::new(std::iter::empty())
		}
	}
}

#[async_trait]
impl<PoolApi, Block> TransactionPool for BasicPool<PoolApi, Block>
where
	Block: BlockT,
	PoolApi: 'static + graph::ChainApi<Block = Block>,
{
	type Block = PoolApi::Block;
	type Hash = graph::ExtrinsicHash<PoolApi>;
	type InPoolTransaction =
		graph::base_pool::Transaction<graph::ExtrinsicHash<PoolApi>, graph::ExtrinsicFor<PoolApi>>;
	type Error = PoolApi::Error;

	async fn submit_at(
		&self,
		at: <Self::Block as BlockT>::Hash,
		source: TransactionSource,
		xts: Vec<TransactionFor<Self>>,
	) -> Result<Vec<Result<TxHash<Self>, Self::Error>>, Self::Error> {
		let pool = self.pool.clone();

		// Pre-validation admission control: accept only as many transactions as the pool
		// could possibly hold and reject the excess up front.
		let total_count = xts.len();
		let accepted = xts
			.into_iter()
			.take_while(self.admission())
			.map(|xt| {
				(TimedTransactionSource::from_transaction_source(source, false), Arc::from(xt))
			})
			.collect::<Vec<_>>();
		let rejected_count = total_count - accepted.len();
		if rejected_count > 0 {
			warn!(
				target: LOG_TARGET,
				total_count,
				rejected_count,
				"submit_at: rejecting batch transactions exceeding pool capacity"
			);
		}

		let number = self.api.resolve_block_number(at);
		let at = HashAndNumber { hash: at, number: number? };
		let mut results = pool
			.submit_at(&at, accepted, ValidateTransactionPriority::Submitted)
			.await
			.into_iter()
			.map(|result| result.map(|outcome| outcome.hash()))
			.collect::<Vec<_>>();
		results.extend(
			std::iter::repeat_with(|| Err(TxPoolError::ImmediatelyDropped.into()))
				.take(rejected_count),
		);
		let success_count = results.iter().filter(|result| result.is_ok()).count() as u64;
		if success_count > 0 {
			self.metrics
				.report(|metrics| metrics.submitted_transactions.inc_by(success_count));
		}
		Ok(results)
	}

	async fn submit_one(
		&self,
		at: <Self::Block as BlockT>::Hash,
		source: TransactionSource,
		xt: TransactionFor<Self>,
	) -> Result<TxHash<Self>, Self::Error> {
		let pool = self.pool.clone();
		let xt = Arc::from(xt);

		let number = self.api.resolve_block_number(at);
		let at = HashAndNumber { hash: at, number: number? };
		let result = pool
			.submit_one(&at, TimedTransactionSource::from_transaction_source(source, false), xt)
			.await
			.map(|outcome| outcome.hash());
		if result.is_ok() {
			self.metrics.report(|metrics| metrics.submitted_transactions.inc());
		}
		result
	}

	async fn submit_and_watch(
		&self,
		at: <Self::Block as BlockT>::Hash,
		source: TransactionSource,
		xt: TransactionFor<Self>,
	) -> Result<Pin<Box<TransactionStatusStreamFor<Self>>>, Self::Error> {
		let pool = self.pool.clone();
		let xt = Arc::from(xt);

		let number = self.api.resolve_block_number(at);

		let at = HashAndNumber { hash: at, number: number? };
		let result = pool
			.submit_and_watch(
				&at,
				TimedTransactionSource::from_transaction_source(source, false),
				xt,
			)
			.await;
		let result = match result {
			Ok(mut outcome) => match outcome.take_watcher() {
				Some(w) => Ok(w.into_stream().boxed()),
				None => Err(TxPoolError::InvalidBlockId(
					"watcher was not set in submit_and_watch".into(),
				)
				.into()),
			},
			Err(e) => Err(e),
		};
		if result.is_ok() {
			self.metrics.report(|metrics| metrics.submitted_transactions.inc());
		}
		result
	}

	async fn report_invalid(
		&self,
		at: Option<<Self::Block as BlockT>::Hash>,
		invalid_tx_errors: TxInvalidityReportMap<TxHash<Self>>,
	) -> Vec<Arc<Self::InPoolTransaction>> {
		// A report made on top of a block says nothing about the pool once it maintains another
		// block, which the lock keeps it from doing while the report is applied.
		let ready_poll = self.ready_poll.lock();
		if at.is_some_and(|at| ready_poll.maintained != Some(at)) {
			return Vec::new();
		}
		let hashes = invalid_tx_errors.keys().map(|h| *h).collect::<Vec<_>>();
		let removed = self.pool.validated_pool().remove_invalid(&hashes);
		self.metrics
			.report(|metrics| metrics.validations_invalid.inc_by(removed.len() as u64));
		removed
	}

	fn status(&self) -> PoolStatus {
		self.pool.validated_pool().status()
	}

	fn import_notification_stream(&self) -> ImportNotificationStream<TxHash<Self>> {
		self.pool.validated_pool().import_notification_stream()
	}

	fn hash_of(&self, xt: &TransactionFor<Self>) -> TxHash<Self> {
		self.pool.hash_of(xt)
	}

	fn on_broadcasted(&self, propagations: HashMap<TxHash<Self>, Vec<String>>) {
		self.pool.validated_pool().on_broadcasted(propagations)
	}

	fn ready_transaction(&self, hash: &TxHash<Self>) -> Option<Arc<Self::InPoolTransaction>> {
		self.pool.validated_pool().ready_by_hash(hash)
	}

	async fn ready_at(&self, at: <Self::Block as BlockT>::Hash) -> ReadyIteratorFor<PoolApi> {
		if self.api.resolve_block_number(at).is_err() {
			return Box::new(std::iter::empty()) as Box<_>;
		}

		let status = self.status();
		// If there are no transactions in the pool, it is fine to return early.
		//
		// There could be transaction being added because of some re-org happening at the relevant
		// block, but this is relative unlikely.
		if status.ready == 0 && status.future == 0 {
			return Box::new(std::iter::empty()) as Box<_>;
		}

		let result = {
			let mut ready_poll = self.ready_poll.lock();
			if ready_poll.maintained == Some(at) {
				trace!(
					target: LOG_TARGET,
					?at,
					"Transaction pool already processed block."
				);
				let iterator: ReadyIteratorFor<PoolApi> =
					Box::new(self.pool.validated_pool().ready());
				return iterator;
			}
			ready_poll.add(at)
		};

		result
			.map(|received| {
				received.unwrap_or_else(|error| {
					warn!(target: LOG_TARGET,  ?error, "Error receiving pending set.");
					Box::new(std::iter::empty())
				})
			})
			.await
	}

	fn ready(&self) -> ReadyIteratorFor<PoolApi> {
		Box::new(self.pool.validated_pool().ready())
	}

	fn futures(&self) -> Vec<Self::InPoolTransaction> {
		let pool = self.pool.validated_pool().pool.read();
		pool.futures().cloned().collect::<Vec<_>>()
	}

	async fn ready_at_with_timeout(
		&self,
		at: <Self::Block as BlockT>::Hash,
		timeout: std::time::Duration,
	) -> ReadyIteratorFor<PoolApi> {
		self.ready_at_with_timeout_internal(at, timeout).await
	}
}

impl<Block, Client> BasicPool<FullChainApi<Client, Block>, Block>
where
	Block: BlockT,
	Client: sp_api::ProvideRuntimeApi<Block>
		+ sc_client_api::BlockBackend<Block>
		+ sc_client_api::blockchain::HeaderBackend<Block>
		+ sp_runtime::traits::BlockIdTo<Block>
		+ sc_client_api::ExecutorProvider<Block>
		+ sc_client_api::UsageProvider<Block>
		+ sp_blockchain::HeaderMetadata<Block, Error = sp_blockchain::Error>
		+ Send
		+ Sync
		+ 'static,
	Client::Api: sp_transaction_pool::runtime_api::TaggedTransactionQueue<Block>,
{
	/// Create new basic transaction pool for a full node with the provided api.
	pub fn new_full(
		options: graph::Options,
		is_validator: IsValidator,
		prometheus: Option<&PrometheusRegistry>,
		spawner: impl SpawnEssentialNamed,
		rpc_spawner: impl SpawnEssentialNamed,
		client: Arc<Client>,
	) -> Self {
		let pool_api =
			Arc::new(FullChainApi::new(client.clone(), prometheus, &spawner, &rpc_spawner));
		let pool = Self::with_revalidation_type(
			options,
			is_validator,
			pool_api,
			prometheus,
			RevalidationType::Full,
			spawner,
			client.usage_info().chain.best_hash,
			client.usage_info().chain.finalized_hash,
		);

		pool
	}
}

impl<Block, Client> sc_transaction_pool_api::LocalTransactionPool
	for BasicPool<FullChainApi<Client, Block>, Block>
where
	Block: BlockT,
	Client: sp_api::ProvideRuntimeApi<Block>
		+ sc_client_api::BlockBackend<Block>
		+ sc_client_api::blockchain::HeaderBackend<Block>
		+ sp_runtime::traits::BlockIdTo<Block>
		+ sp_blockchain::HeaderMetadata<Block, Error = sp_blockchain::Error>,
	Client: Send + Sync + 'static,
	Client::Api: sp_transaction_pool::runtime_api::TaggedTransactionQueue<Block>,
{
	type Block = Block;
	type Hash = graph::ExtrinsicHash<FullChainApi<Client, Block>>;
	type Error = <FullChainApi<Client, Block> as graph::ChainApi>::Error;

	fn submit_local(
		&self,
		at: Block::Hash,
		xt: sc_transaction_pool_api::LocalTransactionFor<Self>,
	) -> Result<Self::Hash, Self::Error> {
		let validity = self
			.api
			.validate_transaction_blocking(at, TransactionSource::Local, Arc::from(xt.clone()))?
			.map_err(|e| {
				Self::Error::Pool(match e {
					TransactionValidityError::Invalid(i) => TxPoolError::InvalidTransaction(i),
					TransactionValidityError::Unknown(u) => TxPoolError::UnknownTransaction(u),
				})
			})?;

		let (hash, bytes) = self.pool.validated_pool().api().hash_and_length(&xt);
		let block_number = self
			.api
			.block_id_to_number(&BlockId::hash(at))?
			.ok_or_else(|| error::Error::BlockIdConversion(format!("{:?}", at)))?;

		let validated = ValidatedTransaction::valid_at(
			block_number.saturated_into::<u64>(),
			hash,
			TimedTransactionSource::new_local(false),
			Arc::from(xt),
			bytes,
			validity,
		);

		self.pool
			.validated_pool()
			.submit(vec![validated])
			.remove(0)
			.map(|outcome| outcome.hash())
	}
}

#[cfg_attr(test, derive(Debug))]
enum RevalidationStatus<N> {
	/// The revalidation has never been completed.
	NotScheduled,
	/// The revalidation is scheduled.
	Scheduled(Option<Instant>, Option<N>),
	/// The revalidation is in progress.
	InProgress,
}

enum RevalidationStrategy<N> {
	Always,
	Light(RevalidationStatus<N>),
}

struct RevalidationAction {
	revalidate: bool,
	resubmit: bool,
}

impl<N: Clone + Copy + AtLeast32Bit> RevalidationStrategy<N> {
	pub fn clear(&mut self) {
		if let Self::Light(status) = self {
			status.clear()
		}
	}

	pub fn next(
		&mut self,
		block: N,
		revalidate_time_period: Option<std::time::Duration>,
		revalidate_block_period: Option<N>,
	) -> RevalidationAction {
		match self {
			Self::Light(status) => RevalidationAction {
				revalidate: status.next_required(
					block,
					revalidate_time_period,
					revalidate_block_period,
				),
				resubmit: false,
			},
			Self::Always => RevalidationAction { revalidate: true, resubmit: true },
		}
	}
}

impl<N: Clone + Copy + AtLeast32Bit> RevalidationStatus<N> {
	/// Called when revalidation is completed.
	pub fn clear(&mut self) {
		*self = Self::NotScheduled;
	}

	/// Returns true if revalidation is required.
	pub fn next_required(
		&mut self,
		block: N,
		revalidate_time_period: Option<std::time::Duration>,
		revalidate_block_period: Option<N>,
	) -> bool {
		match *self {
			Self::NotScheduled => {
				*self = Self::Scheduled(
					revalidate_time_period.map(|period| Instant::now() + period),
					revalidate_block_period.map(|period| block + period),
				);
				false
			},
			Self::Scheduled(revalidate_at_time, revalidate_at_block) => {
				let is_required =
					revalidate_at_time.map(|at| Instant::now() >= at).unwrap_or(false) ||
						revalidate_at_block.map(|at| block >= at).unwrap_or(false);
				if is_required {
					*self = Self::InProgress;
				}
				is_required
			},
			Self::InProgress => false,
		}
	}
}

/// Prune the known txs from the given pool for the given block.
///
/// Returns the hashes of all transactions included in given block.
pub async fn prune_known_txs_for_block<
	Block: BlockT,
	Api: graph::ChainApi<Block = Block>,
	L: EventHandler<Api>,
>(
	at: &HashAndNumber<Block>,
	api: &Api,
	pool: &graph::Pool<Api, L>,
	extrinsics: Option<Vec<RawExtrinsicFor<Api>>>,
	known_provides_tags: Option<Arc<HashMap<ExtrinsicHash<Api>, Vec<Tag>>>>,
) -> Vec<ExtrinsicHash<Api>> {
	let extrinsics = match extrinsics {
		Some(xts) => xts,
		None => api
			.block_body(at.hash)
			.await
			.unwrap_or_else(|error| {
				warn!(target: LOG_TARGET, ?error, "Prune known transactions: error request.");
				None
			})
			.unwrap_or_default(),
	};

	let hashes = extrinsics.iter().map(|tx| pool.hash_of(tx)).collect::<Vec<_>>();

	let header = match api.block_header(at.hash) {
		Ok(Some(h)) => h,
		Ok(None) => {
			trace!(target: LOG_TARGET, hash = ?at.hash, "Could not find header.");
			return hashes;
		},
		Err(error) => {
			trace!(target: LOG_TARGET, hash = ?at.hash,  ?error, "Error retrieving header.");
			return hashes;
		},
	};

	log_xt_trace!(target: LOG_TARGET, &hashes, "Pruning transaction.");

	pool.prune(at, *header.parent_hash(), &extrinsics, known_provides_tags).await;
	hashes
}

impl<PoolApi, Block> BasicPool<PoolApi, Block>
where
	Block: BlockT,
	PoolApi: 'static + graph::ChainApi<Block = Block>,
{
	/// Handles enactment and retraction of blocks, prunes stale transactions
	/// (that have already been enacted) and resubmits transactions that were
	/// retracted. The enacted blocks are left unpruned unless `prune_enacted`.
	async fn handle_enactment(&self, tree_route: TreeRoute<Block>, prune_enacted: bool) {
		trace!(target: LOG_TARGET, ?tree_route, "handle_enactment tree_route.");
		let pool = self.pool.clone();
		let api = self.api.clone();

		let hash_and_number = match tree_route.last() {
			Some(hash_and_number) => hash_and_number,
			None => {
				warn!(target: LOG_TARGET, ?tree_route, "Skipping ChainEvent - no last block in tree route.");
				return;
			},
		};

		let next_action = self.revalidation_strategy.lock().next(
			hash_and_number.number,
			Some(std::time::Duration::from_secs(60)),
			Some(20u32.into()),
		);

		// Neither revalidation nor block authoring must see the pool partly maintained. Queuing
		// the ready transactions for revalidation below resumes it.
		self.revalidation_queue.suspend();
		self.ready_poll.lock().maintained = None;

		// We keep track of everything we prune so that later we won't add
		// transactions with those hashes from the retracted blocks.
		let mut pruned_log = HashSet::<ExtrinsicHash<PoolApi>>::new();
		// The transactions that are told of the retraction of their block.
		let mut retracted_log = Vec::new();

		// If there is a tree route, we use this to prune known tx based on the enacted
		// blocks. Before pruning enacted transactions, we inform the listeners about
		// retracted blocks and their transactions. This order is important, because
		// if we enact and retract the same transaction at the same time, we want to
		// send first the retract and then the prune event.
		for retracted in tree_route.retracted() {
			// notify txs awaiting finality that it has been retracted
			retracted_log.extend(pool.validated_pool().on_block_retracted(retracted.hash));
		}

		let enacted = if prune_enacted { tree_route.enacted() } else { &[] };
		future::join_all(
			enacted.iter().map(|h| prune_known_txs_for_block(h, &*api, &*pool, None, None)),
		)
		.await
		.into_iter()
		.for_each(|enacted_log| {
			pruned_log.extend(enacted_log);
		});
		if !prune_enacted {
			self.revalidation_queue.revalidate_unpruned(hash_and_number).await;
		}

		self.metrics
			.report(|metrics| metrics.block_transactions_pruned.inc_by(pruned_log.len() as u64));

		if next_action.resubmit {
			let mut admit = self.admission();
			let mut admitted_all = true;
			let mut resubmit_transactions = Vec::new();

			for retracted in tree_route.retracted().iter().rev() {
				if !admitted_all {
					break;
				}
				let hash = retracted.hash;

				let block_transactions = api
					.block_body(hash)
					.await
					.unwrap_or_else(|error| {
						warn!(target: LOG_TARGET, ?error, "Failed to fetch block body.");
						None
					})
					.unwrap_or_default()
					.into_iter();

				let mut resubmitted_to_report = 0;

				resubmit_transactions.extend(
					//todo: arctx - we need to get ref from somewhere
					block_transactions
						.into_iter()
						.map(Arc::from)
						.filter_map(|tx| {
							let tx_hash = pool.hash_of(&tx);
							let contains = pruned_log.contains(&tx_hash);

							// need to count all transactions, not just filtered, here
							resubmitted_to_report += 1;

							if !contains {
								trace!(target: LOG_TARGET, ?tx_hash, ?hash, "Resubmitting from retracted block.");
								Some((
									// These transactions are coming from retracted blocks, we
									// should simply consider them external.
									TimedTransactionSource::new_external(false),
									tx,
								))
							} else {
								None
							}
						})
						.take_while(|(_, tx)| {
							admitted_all = admit(tx);
							admitted_all
						}),
				);

				self.metrics.report(|metrics| {
					metrics.block_transactions_resubmitted.inc_by(resubmitted_to_report)
				});
			}

			if !admitted_all {
				warn!(
					target: LOG_TARGET,
					"Not resubmitting retracted transactions exceeding pool capacity."
				);
			}
			pool.resubmit_at(
				&hash_and_number,
				resubmit_transactions,
				ValidateTransactionPriority::Maintained,
			)
			.await;
			// Retraction is not a final status, and nothing else would give one to a
			// transaction that no pruned block includes and that did not return to the pool.
			pool.validated_pool().on_dropped(
				retracted_log.into_iter().filter(|tx_hash| !pruned_log.contains(tx_hash)),
			);
		}

		let extra_pool = pool.clone();
		// After #5200 lands, this arguably might be moved to the
		// handler of "all blocks notification".
		self.ready_poll
			.lock()
			.trigger(hash_and_number.hash, move || Box::new(extra_pool.validated_pool().ready()));

		if next_action.revalidate {
			let hashes = pool.validated_pool().ready_hashes();
			self.revalidation_queue.revalidate_later(hash_and_number.hash, hashes).await;

			self.revalidation_strategy.lock().clear();
		}
	}
}

#[async_trait]
impl<PoolApi, Block> MaintainedTransactionPool for BasicPool<PoolApi, Block>
where
	Block: BlockT,
	PoolApi: 'static + graph::ChainApi<Block = Block>,
{
	async fn maintain(&self, event: ChainEvent<Self::Block>) {
		let prev_finalized_block = self.enactment_state.lock().recent_finalized_block();
		let compute_tree_route = |from, to| -> Result<TreeRoute<Block>, String> {
			match self.api.tree_route(from, to) {
				Ok(tree_route) => Ok(tree_route),
				Err(e) =>
					return Err(format!(
						"Error occurred while computing tree_route from {from:?} to {to:?}: {e}"
					)),
			}
		};
		let block_id_to_number =
			|hash| self.api.block_id_to_number(&BlockId::Hash(hash)).map_err(|e| format!("{}", e));

		let best_chain_hash = |number| {
			self.api
				.block_id_to_hash(&BlockId::Number(number))
				.map_err(|e| format!("{}", e))
		};

		let result = self.enactment_state.lock().update(
			&event,
			&compute_tree_route,
			&block_id_to_number,
			&best_chain_hash,
		);

		match result {
			Err(error) => {
				trace!(target: LOG_TARGET, %error, "enactment state update");
				self.enactment_state.lock().force_update(&event);
			},
			Ok(EnactmentAction::Skip) => return,
			Ok(EnactmentAction::HandleFinalization) => {},
			Ok(EnactmentAction::HandleEnactment(tree_route)) => {
				self.handle_enactment(tree_route, true).await;
			},
			Ok(EnactmentAction::HandleRetraction(tree_route)) => {
				self.handle_enactment(tree_route, false).await;
			},
		};

		if let ChainEvent::Finalized { hash, tree_route } = event {
			trace!(
				target: LOG_TARGET,
				?tree_route,
				?prev_finalized_block,
				"on-finalized enacted"
			);

			for hash in tree_route.iter().chain(std::iter::once(&hash)) {
				if let Err(error) = self.pool.validated_pool().on_block_finalized(*hash).await {
					warn!(
						target: LOG_TARGET,
						?hash,
						?error,
						"Error occurred while attempting to notify watchers about finalization"
					);
				}
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::common::{
		mock_api::{xt, MockChainApi, TestBlock},
		pool_scenarios,
	};
	use codec::Encode;
	use sp_core::H256;

	fn test_pool(
		options: graph::Options,
	) -> (BasicPool<MockChainApi, TestBlock>, Arc<MockChainApi>) {
		let api = Arc::new(MockChainApi::default());
		let genesis = H256::from_low_u64_be(0);
		let (pool, background_task) = BasicPool::new_test(api.clone(), genesis, genesis, options);
		tokio::spawn(background_task);
		(pool, api)
	}

	/// A batch with more transactions than the pool could ever hold must not have its
	/// excess validated: validation work has to be bounded by the pool capacity before
	/// any runtime validation is scheduled. Otherwise an attacker can saturate runtime
	/// validation and retain arbitrarily large batches in memory before pool limits engage.
	#[tokio::test]
	async fn oversized_batch_count_is_capped_before_validation() {
		let (pool, api) = test_pool(graph::Options {
			ready: graph::base_pool::Limit { count: 4, total_bytes: 1024 * 1024 },
			future: graph::base_pool::Limit { count: 4, total_bytes: 1024 * 1024 },
			..Default::default()
		});
		let genesis = H256::from_low_u64_be(0);

		let batch = (0..100).map(xt).collect::<Vec<_>>();
		let results = pool
			.submit_at(genesis, TransactionSource::External, batch)
			.await
			.expect("submit_at succeeds");

		// Every transaction gets a result, in order.
		assert_eq!(results.len(), 100);
		// Only transactions that could possibly fit into the pool were validated.
		assert!(
			api.validation_count() <= 8,
			"expected at most 8 validations, got {}",
			api.validation_count()
		);
		// The excess was rejected up front.
		for result in &results[8..] {
			assert!(matches!(result, Err(TxPoolError::ImmediatelyDropped)));
		}
	}

	/// Same as above, for the cumulative bytes limit.
	#[tokio::test]
	async fn oversized_batch_bytes_is_capped_before_validation() {
		let tx_bytes = xt(0).encoded_size();
		// Byte budget fits 4 transactions in total (2 ready + 2 future), counts are large.
		let (pool, api) = test_pool(graph::Options {
			ready: graph::base_pool::Limit { count: 1024, total_bytes: 2 * tx_bytes },
			future: graph::base_pool::Limit { count: 1024, total_bytes: 2 * tx_bytes },
			..Default::default()
		});
		let genesis = H256::from_low_u64_be(0);

		let batch = (0..50).map(xt).collect::<Vec<_>>();
		let results = pool
			.submit_at(genesis, TransactionSource::External, batch)
			.await
			.expect("submit_at succeeds");

		assert_eq!(results.len(), 50);
		assert!(
			api.validation_count() <= 4,
			"expected at most 4 validations, got {}",
			api.validation_count()
		);
		for result in &results[4..] {
			assert!(matches!(result, Err(TxPoolError::ImmediatelyDropped)));
		}
	}

	#[tokio::test]
	async fn admitted_submissions_are_validated_within_their_budget() {
		let (pool, api) = test_pool(Default::default());
		pool_scenarios::admitted_submissions_are_validated_within_their_budget(&pool, &api).await;
	}

	#[tokio::test]
	async fn replaced_transaction_ends_invalid() {
		let (pool, api) = test_pool(Default::default());
		pool_scenarios::replaced_transaction_ends_invalid(&pool, &api).await;
	}

	#[tokio::test]
	async fn retracted_transactions_keep_execution_order() {
		let (pool, api) = test_pool(Default::default());
		pool_scenarios::retracted_transactions_keep_execution_order(&pool, &api).await;
	}

	#[tokio::test]
	async fn skipped_reorg_resubmits_retracted_transactions() {
		let (pool, api) = test_pool(Default::default());
		pool_scenarios::skipped_reorg_resubmits_retracted_transactions(&pool, &api).await;
	}

	#[tokio::test]
	async fn skipped_reorg_drops_transactions_of_new_fork() {
		let (pool, api) = test_pool(Default::default());
		pool_scenarios::skipped_reorg_drops_transactions_of_new_fork(&pool, &api).await;
	}

	#[tokio::test]
	async fn best_block_jump_drops_included_transaction() {
		let (pool, api) = test_pool(Default::default());
		pool_scenarios::best_block_jump_drops_included_transaction(&pool, &api).await;
	}

	#[tokio::test]
	async fn best_blocks_behind_finalized_are_ignored() {
		let (pool, api) = test_pool(Default::default());
		pool_scenarios::best_blocks_behind_finalized_are_ignored(&pool, &api).await;
	}

	#[tokio::test]
	async fn retracted_transaction_failing_resubmission_is_dropped() {
		let (pool, api) = test_pool(Default::default());
		pool_scenarios::retracted_transaction_failing_resubmission_is_dropped(&pool, &api).await;
	}

	#[tokio::test]
	async fn banned_transaction_pruned_by_another_is_dropped() {
		let (pool, api) = test_pool(Default::default());
		pool_scenarios::banned_transaction_pruned_by_another_is_dropped(&pool, &api).await;
	}

	#[tokio::test]
	async fn resubmitted_transactions_of_unknown_validity_are_dropped() {
		let (pool, api) = test_pool(Default::default());
		pool_scenarios::resubmitted_transactions_of_unknown_validity_are_dropped(&pool, &api).await;
	}

	#[tokio::test]
	async fn block_authoring_waits_for_maintenance() {
		let (pool, api) = test_pool(Default::default());
		pool_scenarios::block_authoring_waits_for_maintenance(&pool, &api).await;
	}

	#[tokio::test]
	async fn skipped_reorg_moves_pending_revalidation_to_new_best() {
		let api = Arc::new(MockChainApi::default());
		let genesis = H256::from_low_u64_be(0);
		let (pool, revalidation) =
			BasicPool::new_test(api.clone(), genesis, genesis, Default::default());
		pool_scenarios::skipped_reorg_moves_pending_revalidation_to_new_best(
			&pool,
			&api,
			revalidation,
		)
		.await;
	}

	/// Options of a pool that holds `capacity` transactions, all of them ready.
	fn capacity(capacity: usize) -> graph::Options {
		graph::Options {
			ready: graph::base_pool::Limit { count: capacity, total_bytes: 1024 * 1024 },
			future: graph::base_pool::Limit { count: 0, total_bytes: 0 },
			..Default::default()
		}
	}

	#[tokio::test]
	async fn reorg_resubmits_within_pool_capacity() {
		let api = Arc::new(MockChainApi::default());
		let genesis = H256::from_low_u64_be(0);
		// Background revalidation is left unstarted, so that only the reorg validates.
		let (pool, _revalidation) = BasicPool::new_test(api.clone(), genesis, genesis, capacity(4));
		pool_scenarios::reorg_resubmits_within_pool_capacity(&pool, &api, 4).await;
	}

	#[tokio::test]
	async fn reorg_beyond_pool_capacity_keeps_reincluded_transaction() {
		let (pool, api) = test_pool(capacity(2));
		pool_scenarios::reorg_beyond_pool_capacity_keeps_reincluded_transaction(&pool, &api, 2)
			.await;
	}

	#[tokio::test]
	async fn revalidation_during_pruning_leaves_block_transactions() {
		let api = Arc::new(MockChainApi::default());
		let genesis = H256::from_low_u64_be(0);
		let (pool, revalidation) =
			BasicPool::new_test(api.clone(), genesis, genesis, Default::default());
		pool_scenarios::revalidation_during_pruning_leaves_block_transactions(
			&pool,
			&api,
			revalidation,
		)
		.await;
	}

	#[tokio::test]
	async fn skipped_reorg_outlives_revalidation_at_old_tip() {
		let (pool, api) = test_pool(Default::default());
		pool_scenarios::skipped_reorg_outlives_revalidation_at_old_tip(&pool, &api, false).await;
	}

	#[tokio::test]
	async fn skipped_reorg_outlives_revalidation_ending_during_it() {
		let (pool, api) = test_pool(Default::default());
		pool_scenarios::skipped_reorg_outlives_revalidation_at_old_tip(&pool, &api, true).await;
	}

	#[tokio::test]
	async fn block_transactions_report_body_positions() {
		let (pool, api) = test_pool(Default::default());
		pool_scenarios::block_transactions_report_body_positions(&pool, &api).await;
	}

	#[tokio::test]
	async fn finality_far_behind_best_block_reaches_watchers() {
		let (pool, api) = test_pool(Default::default());
		pool_scenarios::finality_far_behind_best_block_reaches_watchers(&pool, &api).await;
	}

	#[tokio::test]
	async fn only_rpc_submissions_are_validated_as_such() {
		let (pool, api) = test_pool(Default::default());
		pool_scenarios::only_rpc_submissions_are_validated_as_such(&pool, &api).await;
	}

	#[tokio::test]
	async fn background_revalidation_uses_revalidated_priority_and_aborts_on_new_block() {
		let (pool, api) = test_pool(Default::default());
		pool_scenarios::background_revalidation_uses_revalidated_priority_and_aborts_on_new_block(
			&pool, &api,
		)
		.await;
	}
}
