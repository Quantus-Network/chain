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

//! Chain api required for the transaction pool.

use crate::{
	common::{sliding_stat::DurationSlidingStats, STAT_SLIDING_WINDOW},
	graph::ValidateTransactionPriority,
	insert_and_log_throttled, LOG_TARGET, LOG_TARGET_STAT,
};
use async_trait::async_trait;
use codec::Encode;
use futures::future::{Future, FutureExt};
use prometheus_endpoint::Registry as PrometheusRegistry;
use sc_client_api::{blockchain::HeaderBackend, BlockBackend};
use sp_api::{ApiExt, ProvideRuntimeApi};
use sp_blockchain::{HeaderMetadata, TreeRoute};
use sp_core::traits::SpawnEssentialNamed;
use sp_runtime::{
	generic::BlockId,
	traits::{self, Block as BlockT, BlockIdTo},
	transaction_validity::{TransactionSource, TransactionValidity},
};
use sp_transaction_pool::runtime_api::TaggedTransactionQueue;
use std::{
	marker::PhantomData,
	pin::Pin,
	sync::Arc,
	time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot, Mutex};

use super::{
	error::{self, Error},
	metrics::{ApiMetrics, ApiMetricsExt},
	validation_budget,
};
use crate::graph;
use tracing::{trace, warn, Level};

tokio::task_local! {
	/// Set while an [`rpc_submission`] is polled.
	static RPC_SUBMISSION: ();
}

/// Makes the pool validate what `submission` submits on its RPC validation workers.
///
/// Those validate nothing else, and the pool's other workers never validate an RPC submission,
/// so the validations of RPC submissions and those of the rest of the node (authoring, block
/// import, gossip) never queue behind each other.
///
/// The pool recognises the submission by the task that polls it, so a task that the submission
/// spawns is no part of it.
pub fn rpc_submission<Submission: Future>(
	submission: Submission,
) -> impl Future<Output = Submission::Output> {
	RPC_SUBMISSION.scope((), submission)
}

/// Whether the current task is polling an [`rpc_submission`].
pub fn is_rpc_submission() -> bool {
	RPC_SUBMISSION.try_with(|_| ()).is_ok()
}

const VALIDATION_WORKER_NAMES: [&str; 2] = ["transaction-pool-task-0", "transaction-pool-task-1"];

/// Number of workers that validate the [RPC submissions](rpc_submission). Each holds a blocking
/// thread of the runtime that their spawner spawns on.
pub const RPC_VALIDATION_WORKERS: usize = 2;

const RPC_VALIDATION_WORKER_NAMES: [&str; RPC_VALIDATION_WORKERS] =
	["transaction-pool-rpc-task-0", "transaction-pool-rpc-task-1"];

/// The Revalidated, Submitted, and Maintained lanes to a group of validation workers.
struct ValidationLanes {
	revalidated: mpsc::Sender<ValidationTask>,
	submitted: mpsc::Sender<ValidationTask>,
	maintained: mpsc::Sender<ValidationTask>,
}

/// The transaction pool logic for full client.
pub struct FullChainApi<Client, Block> {
	client: Arc<Client>,
	_marker: PhantomData<Block>,
	metrics: Option<Arc<ApiMetrics>>,
	validation_lanes: ValidationLanes,
	rpc_validation_lanes: ValidationLanes,
	validate_transaction_revalidated_stats: DurationSlidingStats,
	validate_transaction_normal_stats: DurationSlidingStats,
	validate_transaction_maintained_stats: DurationSlidingStats,
}

/// Boxed validation job scheduled on a worker lane.
type ValidationTask = Pin<Box<dyn Future<Output = ()> + Send>>;

/// Receive the next validation job, strictly preferring Maintained > Submitted > Revalidated.
///
/// `biased` is required: an unbiased `tokio::select!` polls branches in random order, so higher
/// priority lanes would not actually outrank lower priority work.
async fn recv_next_validation_task(
	receiver_revalidated: Arc<Mutex<mpsc::Receiver<ValidationTask>>>,
	receiver_submitted: Arc<Mutex<mpsc::Receiver<ValidationTask>>>,
	receiver_maintained: Arc<Mutex<mpsc::Receiver<ValidationTask>>>,
) -> Option<ValidationTask> {
	tokio::select! {
		biased;
		Some(task) = async {
			receiver_maintained.lock().await.recv().await
		} => Some(task),
		Some(task) = async {
			receiver_submitted.lock().await.recv().await
		} => Some(task),
		Some(task) = async {
			receiver_revalidated.lock().await.recv().await
		} => Some(task),
		else => None,
	}
}

/// Spawn a validation task that will be used by the transaction pool to validate transactions.
fn spawn_validation_pool_task(
	name: &'static str,
	receiver_revalidated: Arc<Mutex<mpsc::Receiver<ValidationTask>>>,
	receiver_submitted: Arc<Mutex<mpsc::Receiver<ValidationTask>>>,
	receiver_maintained: Arc<Mutex<mpsc::Receiver<ValidationTask>>>,
	spawner: &impl SpawnEssentialNamed,
	stats: DurationSlidingStats,
	blocking_stats: DurationSlidingStats,
) {
	spawner.spawn_essential_blocking(
		name,
		Some("transaction-pool"),
		async move {
			loop {
				let start = Instant::now();

				let Some(task) = recv_next_validation_task(
					receiver_revalidated.clone(),
					receiver_submitted.clone(),
					receiver_maintained.clone(),
				)
				.await
				else {
					return;
				};

				let blocking_duration = {
					let start = Instant::now();
					task.await;
					start.elapsed()
				};

				insert_and_log_throttled!(
					Level::DEBUG,
					target:LOG_TARGET_STAT,
					prefix:format!("validate_transaction_inner_stats"),
					stats,
					start.elapsed().into()
				);
				insert_and_log_throttled!(
					Level::DEBUG,
					target:LOG_TARGET_STAT,
					prefix:format!("validate_transaction_blocking_stats"),
					blocking_stats,
					blocking_duration.into()
				);
				trace!(target:LOG_TARGET, duration=?start.elapsed(), "spawn_validation_pool_task");
			}
		}
		.boxed(),
	);
}

/// Spawns a validation worker of each name and returns the lanes to them.
fn spawn_validation_workers(
	names: impl IntoIterator<Item = &'static str>,
	spawner: &impl SpawnEssentialNamed,
) -> ValidationLanes {
	let stats = DurationSlidingStats::new(Duration::from_secs(STAT_SLIDING_WINDOW));
	let blocking_stats = DurationSlidingStats::new(Duration::from_secs(STAT_SLIDING_WINDOW));

	let (revalidated, receiver_revalidated) = mpsc::channel(1);
	let (submitted, receiver_submitted) = mpsc::channel(1);
	let (maintained, receiver_maintained) = mpsc::channel(1);

	let receiver_revalidated = Arc::new(Mutex::new(receiver_revalidated));
	let receiver_submitted = Arc::new(Mutex::new(receiver_submitted));
	let receiver_maintained = Arc::new(Mutex::new(receiver_maintained));
	for name in names {
		spawn_validation_pool_task(
			name,
			receiver_revalidated.clone(),
			receiver_submitted.clone(),
			receiver_maintained.clone(),
			spawner,
			stats.clone(),
			blocking_stats.clone(),
		);
	}

	ValidationLanes { revalidated, submitted, maintained }
}

/// Runs the validation `job` on a validation worker of `lane`.
///
/// A job that has reached the lane runs to its end even if the caller stops waiting for it, so
/// the turn of a budgeted one is ended by the job and not by the caller.
async fn run_on_validation_worker(
	lane: &mpsc::Sender<ValidationTask>,
	job: impl FnOnce() -> Result<TransactionValidity, Error> + Send + 'static,
) -> Result<TransactionValidity, Error> {
	let mut turn = validation_budget::ValidationBudget::turn().await;
	let (tx, rx) = oneshot::channel();
	lane.send(
		async move {
			let validity = job();
			if let (Some(turn), Ok(Ok(_))) = (&mut turn, &validity) {
				turn.verified();
			}
			drop(turn);
			let _ = tx.send(validity);
		}
		.boxed(),
	)
	.await
	.map_err(|e| Error::RuntimeApi(format!("Validation pool down: {:?}", e)))?;

	rx.await.map_err(|_| Error::RuntimeApi("Validation was canceled".into()))?
}

impl<Client, Block> FullChainApi<Client, Block> {
	/// Create new transaction pool logic.
	///
	/// The workers that validate the [RPC submissions](rpc_submission) are spawned with
	/// `rpc_spawner`, all others with `spawner`.
	pub fn new(
		client: Arc<Client>,
		prometheus: Option<&PrometheusRegistry>,
		spawner: &impl SpawnEssentialNamed,
		rpc_spawner: &impl SpawnEssentialNamed,
	) -> Self {
		let metrics = prometheus.map(ApiMetrics::register).and_then(|r| match r {
			Err(error) => {
				warn!(
					target: LOG_TARGET,
					?error,
					"Failed to register transaction pool API Prometheus metrics"
				);
				None
			},
			Ok(api) => Some(Arc::new(api)),
		});

		FullChainApi {
			client,
			validation_lanes: spawn_validation_workers(VALIDATION_WORKER_NAMES, spawner),
			rpc_validation_lanes: spawn_validation_workers(
				RPC_VALIDATION_WORKER_NAMES,
				rpc_spawner,
			),
			_marker: Default::default(),
			metrics,
			validate_transaction_revalidated_stats: DurationSlidingStats::new(Duration::from_secs(
				STAT_SLIDING_WINDOW,
			)),
			validate_transaction_normal_stats: DurationSlidingStats::new(Duration::from_secs(
				STAT_SLIDING_WINDOW,
			)),
			validate_transaction_maintained_stats: DurationSlidingStats::new(Duration::from_secs(
				STAT_SLIDING_WINDOW,
			)),
		}
	}

	/// The lanes to the workers that validate for the current task.
	fn validation_lanes(&self) -> &ValidationLanes {
		if is_rpc_submission() {
			&self.rpc_validation_lanes
		} else {
			&self.validation_lanes
		}
	}
}

#[async_trait]
impl<Client, Block> graph::ChainApi for FullChainApi<Client, Block>
where
	Block: BlockT,
	Client: ProvideRuntimeApi<Block>
		+ BlockBackend<Block>
		+ BlockIdTo<Block>
		+ HeaderBackend<Block>
		+ HeaderMetadata<Block, Error = sp_blockchain::Error>,
	Client: Send + Sync + 'static,
	Client::Api: TaggedTransactionQueue<Block>,
{
	type Block = Block;
	type Error = error::Error;

	async fn block_body(
		&self,
		hash: Block::Hash,
	) -> Result<Option<Vec<<Self::Block as BlockT>::Extrinsic>>, Self::Error> {
		self.client.block_body(hash).map_err(error::Error::from)
	}

	async fn validate_transaction(
		&self,
		at: <Self::Block as BlockT>::Hash,
		source: TransactionSource,
		uxt: graph::ExtrinsicFor<Self>,
		validation_priority: ValidateTransactionPriority,
	) -> Result<TransactionValidity, Self::Error> {
		let start = Instant::now();
		let client = self.client.clone();
		let lanes = self.validation_lanes();
		let (stats, validation_pool, prefix) = match validation_priority {
			ValidateTransactionPriority::Maintained => (
				self.validate_transaction_maintained_stats.clone(),
				&lanes.maintained,
				"validate_transaction_maintained_stats",
			),
			ValidateTransactionPriority::Submitted => (
				self.validate_transaction_normal_stats.clone(),
				&lanes.submitted,
				"validate_transaction_stats",
			),
			ValidateTransactionPriority::Revalidated => (
				self.validate_transaction_revalidated_stats.clone(),
				&lanes.revalidated,
				"validate_transaction_revalidated_stats",
			),
		};
		let metrics = self.metrics.clone();

		metrics.report(|m| m.validations_scheduled.inc());

		let validity = run_on_validation_worker(validation_pool, move || {
			let res = validate_transaction_blocking(&*client, at, source, uxt);
			metrics.report(|m| m.validations_finished.inc());
			res
		})
		.await;

		insert_and_log_throttled!(
			Level::DEBUG,
			target:LOG_TARGET_STAT,
			prefix:prefix,
			stats,
			start.elapsed().into()
		);

		validity
	}

	/// Validates a transaction by calling into the runtime.
	///
	/// Same as `validate_transaction` but blocks the current thread when performing validation.
	fn validate_transaction_blocking(
		&self,
		at: Block::Hash,
		source: TransactionSource,
		uxt: graph::ExtrinsicFor<Self>,
	) -> Result<TransactionValidity, Self::Error> {
		validate_transaction_blocking(&*self.client, at, source, uxt)
	}

	fn block_id_to_number(
		&self,
		at: &BlockId<Self::Block>,
	) -> Result<Option<graph::NumberFor<Self>>, Self::Error> {
		self.client.to_number(at).map_err(|e| Error::BlockIdConversion(e.to_string()))
	}

	fn block_id_to_hash(
		&self,
		at: &BlockId<Self::Block>,
	) -> Result<Option<graph::BlockHash<Self>>, Self::Error> {
		self.client.to_hash(at).map_err(|e| Error::BlockIdConversion(e.to_string()))
	}

	fn hash_and_length(
		&self,
		ex: &graph::RawExtrinsicFor<Self>,
	) -> (graph::ExtrinsicHash<Self>, usize) {
		ex.using_encoded(|x| (<traits::HashingFor<Block> as traits::Hash>::hash(x), x.len()))
	}

	fn block_header(
		&self,
		hash: <Self::Block as BlockT>::Hash,
	) -> Result<Option<<Self::Block as BlockT>::Header>, Self::Error> {
		self.client.header(hash).map_err(Into::into)
	}

	fn tree_route(
		&self,
		from: <Self::Block as BlockT>::Hash,
		to: <Self::Block as BlockT>::Hash,
	) -> Result<TreeRoute<Self::Block>, Self::Error> {
		sp_blockchain::tree_route::<Block, Client>(&*self.client, from, to).map_err(Into::into)
	}
}

/// Helper function to validate a transaction using a full chain API.
/// This method will call into the runtime to perform the validation.
fn validate_transaction_blocking<Client, Block>(
	client: &Client,
	at: Block::Hash,
	source: TransactionSource,
	uxt: graph::ExtrinsicFor<FullChainApi<Client, Block>>,
) -> error::Result<TransactionValidity>
where
	Block: BlockT,
	Client: ProvideRuntimeApi<Block>
		+ BlockBackend<Block>
		+ BlockIdTo<Block>
		+ HeaderBackend<Block>
		+ HeaderMetadata<Block, Error = sp_blockchain::Error>,
	Client: Send + Sync + 'static,
	Client::Api: TaggedTransactionQueue<Block>,
{
	let s = std::time::Instant::now();
	let tx_hash = uxt.using_encoded(|x| <traits::HashingFor<Block> as traits::Hash>::hash(x));

	let result = sp_tracing::within_span!(sp_tracing::Level::TRACE, "validate_transaction";
	{
		let runtime_api = client.runtime_api();
		let api_version = sp_tracing::within_span! { sp_tracing::Level::TRACE, "check_version";
			runtime_api
				.api_version::<dyn TaggedTransactionQueue<Block>>(at)
				.map_err(|e| Error::RuntimeApi(e.to_string()))?
				.ok_or_else(|| Error::RuntimeApi(
					format!("Could not find `TaggedTransactionQueue` api for block `{:?}`.", at)
				))
		}?;

		use sp_api::Core;

		sp_tracing::within_span!(
			sp_tracing::Level::TRACE, "runtime::validate_transaction";
		{
			if api_version >= 3 {
				runtime_api.validate_transaction(at, source, (*uxt).clone(), at)
					.map_err(|e| Error::RuntimeApi(e.to_string()))
			} else {
				let block_number = client.to_number(&BlockId::Hash(at))
					.map_err(|e| Error::RuntimeApi(e.to_string()))?
					.ok_or_else(||
						Error::RuntimeApi(format!("Could not get number for block `{:?}`.", at))
					)?;

				// The old versions require us to call `initialize_block` before.
				runtime_api.initialize_block(at, &sp_runtime::traits::Header::new(
					block_number + sp_runtime::traits::One::one(),
					Default::default(),
					Default::default(),
					at,
					Default::default()),
				).map_err(|e| Error::RuntimeApi(e.to_string()))?;

				if api_version == 2 {
					#[allow(deprecated)] // old validate_transaction
					runtime_api.validate_transaction_before_version_3(at, source, (*uxt).clone())
						.map_err(|e| Error::RuntimeApi(e.to_string()))
				} else {
					#[allow(deprecated)] // old validate_transaction
					runtime_api.validate_transaction_before_version_2(at, (*uxt).clone())
						.map_err(|e| Error::RuntimeApi(e.to_string()))
				}
			}
		})
	});
	trace!(
		target: LOG_TARGET,
		?tx_hash,
		?at,
		duration = ?s.elapsed(),
		"validate_transaction_blocking"
	);
	result
}

#[cfg(test)]
mod validation_lane_tests {
	use super::*;
	use sp_runtime::transaction_validity::InvalidTransaction;

	/// When all lanes have ready work, the worker must strictly drain Maintained > Submitted >
	/// Revalidated.
	#[tokio::test]
	async fn recv_next_validation_task_prefers_maintained_then_submitted_then_revalidated() {
		const TRIALS: usize = 32;
		for _ in 0..TRIALS {
			let (tx_revalidated, rx_revalidated) = mpsc::channel(1);
			let (tx_submitted, rx_submitted) = mpsc::channel(1);
			let (tx_maintained, rx_maintained) = mpsc::channel(1);
			let rx_revalidated = Arc::new(Mutex::new(rx_revalidated));
			let rx_submitted = Arc::new(Mutex::new(rx_submitted));
			let rx_maintained = Arc::new(Mutex::new(rx_maintained));

			let order = Arc::new(parking_lot::Mutex::new(Vec::new()));
			for (tx, label) in [(tx_revalidated, 1u8), (tx_submitted, 2u8), (tx_maintained, 3u8)] {
				let order = order.clone();
				tx.send(
					async move {
						order.lock().push(label);
					}
					.boxed(),
				)
				.await
				.unwrap();
			}

			for _ in 0..3 {
				let task = recv_next_validation_task(
					rx_revalidated.clone(),
					rx_submitted.clone(),
					rx_maintained.clone(),
				)
				.await
				.expect("lane has work");
				task.await;
			}

			assert_eq!(
				*order.lock(),
				vec![3, 2, 1],
				"lanes must drain strictly in Maintained > Submitted > Revalidated order"
			);
		}
	}

	/// A queued Revalidated task must yield to Maintained and Submitted work on the same worker.
	#[tokio::test]
	async fn revalidated_backlog_does_not_delay_submitted_or_maintained() {
		let lanes = spawn_validation_workers(["single-worker"], &ThreadSpawner);
		let (started, mut has_started) = mpsc::unbounded_channel();
		let (finish, may_finish) = std::sync::mpsc::channel::<()>();
		let (done_tx, mut done_rx) = mpsc::unbounded_channel();
		let order = Arc::new(parking_lot::Mutex::new(Vec::new()));

		lanes
			.revalidated
			.send(
				async move {
					let _ = started.send(());
					let _ = may_finish.recv();
				}
				.boxed(),
			)
			.await
			.unwrap();
		has_started.recv().await.expect("first revalidation reaches worker");

		for (lane, label) in [
			(&lanes.revalidated, "revalidated"),
			(&lanes.submitted, "submitted"),
			(&lanes.maintained, "maintained"),
		] {
			let order = order.clone();
			let done_tx = done_tx.clone();
			lane.send(
				async move {
					order.lock().push(label);
					let _ = done_tx.send(());
				}
				.boxed(),
			)
			.await
			.unwrap();
		}

		finish.send(()).expect("release worker");
		for _ in 0..3 {
			tokio::time::timeout(Duration::from_secs(10), done_rx.recv())
				.await
				.expect("task completes")
				.expect("channel open");
		}

		assert_eq!(*order.lock(), vec!["maintained", "submitted", "revalidated"]);
	}

	#[derive(Clone)]
	struct ThreadSpawner;

	impl SpawnEssentialNamed for ThreadSpawner {
		fn spawn_essential_blocking(
			&self,
			_name: &'static str,
			_group: Option<&'static str>,
			future: futures::future::BoxFuture<'static, ()>,
		) {
			std::thread::spawn(|| futures::executor::block_on(future));
		}

		fn spawn_essential(
			&self,
			name: &'static str,
			group: Option<&'static str>,
			future: futures::future::BoxFuture<'static, ()>,
		) {
			self.spawn_essential_blocking(name, group, future)
		}
	}

	fn valid() -> Result<TransactionValidity, Error> {
		Ok(Ok(Default::default()))
	}

	/// A validation whose submission is cancelled still occupies a worker. The next budgeted
	/// validation must wait for it, and the other worker must stay free for everything else.
	#[tokio::test]
	async fn validation_of_a_cancelled_budgeted_submission_keeps_its_turn_until_it_finishes() {
		let lanes = spawn_validation_workers(VALIDATION_WORKER_NAMES, &ThreadSpawner);
		let lane = lanes.submitted;
		let budget =
			Arc::new(validation_budget::ValidationBudget::new(8, Duration::from_secs(3600)));

		let (started, mut has_started) = mpsc::unbounded_channel();
		let (finish, may_finish) = std::sync::mpsc::channel::<()>();
		let cancelled = tokio::spawn(
			budget
				.admit(None, {
					let lane = lane.clone();
					async move {
						run_on_validation_worker(&lane, move || {
							let _ = started.send(());
							let _ = may_finish.recv();
							valid()
						})
						.await
					}
				})
				.expect("within the burst"),
		);
		has_started.recv().await.expect("the validation reaches a worker");
		cancelled.abort();
		assert!(cancelled.await.expect_err("the submission is cancelled").is_cancelled());

		let mut next = Box::pin(
			budget
				.admit(None, run_on_validation_worker(&lane, valid))
				.expect("within the burst"),
		);
		assert!(futures::poll!(&mut next).is_pending());

		for _ in 0..3 {
			tokio::time::timeout(Duration::from_secs(10), run_on_validation_worker(&lane, valid))
				.await
				.expect("a worker is free for a validation outside of the budget")
				.expect("the workers are running")
				.expect("the transaction is valid");
		}
		assert!(
			futures::poll!(&mut next).is_pending(),
			"the cancelled validation is still running"
		);

		finish.send(()).expect("the cancelled validation is still running");
		tokio::time::timeout(Duration::from_secs(10), next)
			.await
			.expect("the turn is released when the cancelled validation finishes")
			.expect("the workers are running")
			.expect("the transaction is valid");
	}

	/// The budget covers one validation. Validations that verify their transaction leave it
	/// whole, and the one that does not spends it.
	#[tokio::test]
	async fn validation_on_a_worker_spends_of_its_budget_only_if_it_fails() {
		let lanes = spawn_validation_workers(VALIDATION_WORKER_NAMES, &ThreadSpawner);
		let lane = lanes.submitted;
		let budget =
			Arc::new(validation_budget::ValidationBudget::new(1, Duration::from_secs(3600)));
		let validate = |job: fn() -> Result<TransactionValidity, Error>| {
			let admitted = budget.admit(None, run_on_validation_worker(&lane, job));
			async move { Some(admitted?.await.expect("the workers are running")) }
		};

		for _ in 0..3 {
			assert!(validate(valid).await.is_some_and(|validity| validity.is_ok()));
		}
		assert!(validate(|| Ok(Err(InvalidTransaction::BadProof.into())))
			.await
			.is_some_and(|validity| validity.is_err()));
		assert!(validate(valid).await.is_none(), "the failed validation is spent");
	}

	/// Spawns on the runtime it holds, the way `sc-service` spawns blocking tasks.
	#[derive(Clone)]
	struct RuntimeSpawner(tokio::runtime::Handle);

	impl SpawnEssentialNamed for RuntimeSpawner {
		fn spawn_essential_blocking(
			&self,
			_name: &'static str,
			_group: Option<&'static str>,
			future: futures::future::BoxFuture<'static, ()>,
		) {
			let handle = self.0.clone();
			self.0.spawn_blocking(move || handle.block_on(future));
		}

		fn spawn_essential(
			&self,
			_name: &'static str,
			_group: Option<&'static str>,
			future: futures::future::BoxFuture<'static, ()>,
		) {
			self.0.spawn(future);
		}
	}

	const SHARED_THREAD: &str = "shared-runtime";
	const RPC_THREAD: &str = "rpc-runtime";

	fn runtime(thread_name: &str) -> tokio::runtime::Runtime {
		tokio::runtime::Builder::new_multi_thread()
			.worker_threads(1)
			.thread_name(thread_name)
			.enable_all()
			.build()
			.expect("the runtime starts")
	}

	/// The validation workers end when the api is dropped, which the runtimes wait for.
	fn api_on(
		shared_runtime: &tokio::runtime::Runtime,
		rpc_runtime: &tokio::runtime::Runtime,
	) -> FullChainApi<(), crate::common::mock_api::TestBlock> {
		FullChainApi::new(
			Arc::new(()),
			None,
			&RuntimeSpawner(shared_runtime.handle().clone()),
			&RuntimeSpawner(rpc_runtime.handle().clone()),
		)
	}

	/// The name of the thread that validates the jobs of `lane`.
	async fn validating_thread(lane: &mpsc::Sender<ValidationTask>) -> Option<String> {
		let (thread_name, validated_on) = std::sync::mpsc::channel();
		run_on_validation_worker(lane, move || {
			let _ = thread_name.send(std::thread::current().name().map(str::to_owned));
			valid()
		})
		.await
		.expect("the workers are running")
		.expect("the transaction is valid");
		validated_on.recv().expect("the validation ran")
	}

	#[test]
	fn rpc_submissions_are_validated_on_the_rpc_runtime_and_nothing_else_is() {
		let (shared_runtime, rpc_runtime) = (runtime(SHARED_THREAD), runtime(RPC_THREAD));
		let api = api_on(&shared_runtime, &rpc_runtime);

		for submitting_runtime in [&shared_runtime, &rpc_runtime] {
			submitting_runtime.block_on(async {
				let rpc_lanes = rpc_submission(async { api.validation_lanes() }).await;
				for lane in [&rpc_lanes.revalidated, &rpc_lanes.submitted, &rpc_lanes.maintained] {
					assert_eq!(validating_thread(lane).await.as_deref(), Some(RPC_THREAD));
				}
				let shared_lanes = api.validation_lanes();
				for lane in
					[&shared_lanes.revalidated, &shared_lanes.submitted, &shared_lanes.maintained]
				{
					assert_eq!(validating_thread(lane).await.as_deref(), Some(SHARED_THREAD));
				}
			});
		}
	}

	#[test]
	fn stuck_rpc_validations_do_not_delay_other_validations() {
		let (shared_runtime, rpc_runtime) = (runtime(SHARED_THREAD), runtime(RPC_THREAD));
		let api = api_on(&shared_runtime, &rpc_runtime);
		let gate = Arc::new(parking_lot::Mutex::new(()));

		shared_runtime.block_on(async {
			let rpc_lane = &rpc_submission(async { api.validation_lanes() }).await.submitted;
			let closed_gate = gate.lock();
			// Enough validations to occupy the shared workers as well, were they to take them.
			let mut stuck_rpc_validations = futures::future::join_all(
				(0..RPC_VALIDATION_WORKERS + VALIDATION_WORKER_NAMES.len()).map(|_| {
					let gate = gate.clone();
					run_on_validation_worker(rpc_lane, move || {
						drop(gate.lock());
						valid()
					})
				}),
			);
			let other_validations = async {
				let shared_lanes = api.validation_lanes();
				for lane in
					[&shared_lanes.revalidated, &shared_lanes.submitted, &shared_lanes.maintained]
				{
					validating_thread(lane).await;
				}
			};

			tokio::select! {
				_ = &mut stuck_rpc_validations => panic!("the gate is closed"),
				finished = tokio::time::timeout(Duration::from_secs(30), other_validations) =>
					finished.expect("the shared workers are free"),
			}

			drop(closed_gate);
			for validity in stuck_rpc_validations.await {
				validity.expect("the workers are running").expect("the transaction is valid");
			}
		});
	}
}
