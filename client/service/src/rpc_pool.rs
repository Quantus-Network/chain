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

//! Verification-work budget for unsigned (bare) extrinsics submitted via RPC.
//!
//! Unsigned wormhole exit proofs run the full Plonky2 ZK verification (~15–21 ms in Wasm) at pool
//! admission (`validate_unsigned`). On the P2P gossip path, unverifiable proofs are stopped by the
//! `UNVERIFIABLE_PROOF` peer-reputation penalty (ban on the third failure). RPC submission methods
//! (`transaction_v1_broadcast`, `transactionWatch_v1_submitAndWatch`, `author_submitExtrinsic`,
//! `author_submitAndWatchExtrinsic`) bypass `TransactionPoolAdapter::import`, so they have no peer
//! identity to penalise, and mutated public-input variants evade the pool's tx-hash ban.
//!
//! Wrapping the RPC-facing [`TransactionPool`] in [`RpcTransactionPool`] admits bare (unsigned)
//! extrinsics to a shared [`ValidationBudget`], which the pool enforces on each validation job it
//! schedules for them: the jobs run one at a time, so one of the pool's two RPC validation workers
//! stays free, and the ones that do not verify their extrinsic are rate limited. A job that
//! verifies its extrinsic spends nothing. Signed transactions and P2P gossip are not throttled.
//!
//! Every submission through the wrapper is an [`rpc_submission`], bare or not. The pool validates
//! those on workers of their own, so they never take a validation worker from authoring, block
//! import or gossip.
//!
//! An RPC caller may spend only its own allowance of that budget, so that no single caller has
//! the bare submissions of the others dropped. Callers are told apart by the address the RPC
//! server sees, which behind a reverse proxy is the proxy's unless the server trusts its
//! headers. Enough addresses together still spend the whole budget.
//!
//! [`bound_pending_extrinsics`] keeps `author_pendingExtrinsics` from encoding more of the pool
//! than its response can hold.

use async_trait::async_trait;
use codec::{Compact, Decode, Encode, Output};
use futures::{future::BoxFuture, FutureExt};
use jsonrpsee::{
	core::RegisterMethodError,
	types::{
		error::{OVERSIZED_RESPONSE_CODE, OVERSIZED_RESPONSE_MSG},
		ErrorObject,
	},
	RpcModule,
};
use sc_rpc_server::{ConnectionLifecycle, MaxResponseSize};
use sc_transaction_pool::{rpc_submission, ValidationBudget};
use sc_transaction_pool_api::{
	error::{Error as PoolError, IntoPoolError},
	ImportNotificationStream, InPoolTransaction, PoolStatus, ReadyTransactions, TransactionFor,
	TransactionPool, TransactionSource, TransactionStatusStreamFor, TxHash, TxInvalidityReportMap,
};
use sp_blockchain::HeaderBackend;
use sp_core::{traits::SpawnNamed, Bytes};
use sp_runtime::traits::Block as BlockT;
use std::{collections::HashMap, future::Future, pin::Pin, sync::Arc, time::Duration};

/// Burst capacity (tokens) for bare (unsigned) RPC extrinsic validations that fail, and the
/// number of such validations that may be waiting or running.
pub const DEFAULT_UNSIGNED_RPC_BURST: u32 = 8;

/// Refill interval per token for bare (unsigned) RPC extrinsic validations that fail (4 per
/// second).
///
/// Even under a sustained public RPC flood of ~23 ms public-batch junk proofs, worst-case CPU
/// consumption on the targeted RPC node is bounded to ~92 ms/sec (<10% of one core). Proofs that
/// verify are not limited by this rate.
pub const DEFAULT_UNSIGNED_RPC_REFILL_INTERVAL: Duration = Duration::from_millis(250);

/// Burst of validations that one RPC caller may spend of [`DEFAULT_UNSIGNED_RPC_BURST`]: a
/// quarter.
pub const DEFAULT_UNSIGNED_RPC_BURST_PER_CALLER: u32 = 2;

/// Refill interval per token of one RPC caller: a quarter of the rate of
/// [`DEFAULT_UNSIGNED_RPC_REFILL_INTERVAL`].
pub const DEFAULT_UNSIGNED_RPC_REFILL_INTERVAL_PER_CALLER: Duration = Duration::from_secs(1);

/// Spawner for RPC handlers. The tasks of an RPC call keep serving its
/// [`caller`](sc_rpc_server::caller).
#[derive(Clone)]
pub struct CallerSpawner<Spawner>(pub Spawner);

fn serving_caller(future: BoxFuture<'static, ()>) -> BoxFuture<'static, ()> {
	match sc_rpc_server::caller() {
		Some(caller) => sc_rpc_server::with_caller(caller, future).boxed(),
		None => future,
	}
}

impl<Spawner: SpawnNamed + Clone> SpawnNamed for CallerSpawner<Spawner> {
	fn spawn_blocking(
		&self,
		name: &'static str,
		group: Option<&'static str>,
		future: BoxFuture<'static, ()>,
	) {
		self.0.spawn_blocking(name, group, serving_caller(future))
	}

	fn spawn(
		&self,
		name: &'static str,
		group: Option<&'static str>,
		future: BoxFuture<'static, ()>,
	) {
		self.0.spawn(name, group, serving_caller(future))
	}
}

/// Stack-only [`codec::Output`] sink that captures the first 6 encoded bytes and total length
/// without allocating a heap copy of large extrinsics.
struct PrefixCapture {
	buf: [u8; 6],
	captured: usize,
	total_len: usize,
}

impl PrefixCapture {
	fn new() -> Self {
		Self { buf: [0u8; 6], captured: 0, total_len: 0 }
	}
}

impl Output for PrefixCapture {
	fn write(&mut self, bytes: &[u8]) {
		let remaining = self.buf.len().saturating_sub(self.captured);
		let to_copy = remaining.min(bytes.len());
		if to_copy > 0 {
			self.buf[self.captured..self.captured + to_copy].copy_from_slice(&bytes[..to_copy]);
			self.captured += to_copy;
		}
		self.total_len = self.total_len.saturating_add(bytes.len());
	}
}

/// Returns `true` if `xt` encodes a Substrate bare (unsigned) extrinsic.
///
/// Both `sp_runtime::OpaqueExtrinsic` and `sp_runtime::generic::UncheckedExtrinsic` SCALE-encode
/// as `Compact<u32>(inner_len) || inner_bytes`, where `inner_bytes[0]` is the preamble byte:
/// - v4 bare (unsigned): `0x04` (top two bits `00`)
/// - v4 signed:          `0x84` (top two bits `10`)
/// - v5 bare (unsigned): `0x05` (top two bits `00`)
/// - v5 general:         `0x45` (top two bits `01`)
///
/// `Executive::validate_transaction` invokes `ValidateUnsigned::validate_unsigned` only for bare
/// extrinsics, so inspecting the preamble byte isolates unsigned submissions with zero heap
/// allocation and without depending on concrete runtime types.
pub fn is_bare_extrinsic<Ex: Encode>(xt: &Ex) -> bool {
	let mut capture = PrefixCapture::new();
	xt.encode_to(&mut capture);

	let mut cursor = &capture.buf[..capture.captured];
	let Ok(Compact(inner_len)) = Compact::<u32>::decode(&mut cursor) else {
		return false;
	};
	let prefix_len = capture.captured.saturating_sub(cursor.len());
	let Ok(inner_len) = usize::try_from(inner_len) else {
		return false;
	};
	if prefix_len.saturating_add(inner_len) != capture.total_len {
		return false;
	}

	cursor.first().is_some_and(|preamble| (preamble & 0b1100_0000) == 0)
}

/// RPC-facing [`TransactionPool`] wrapper that makes every submission an [`rpc_submission`] and
/// admits bare (unsigned) extrinsics to a shared [`ValidationBudget`] across every RPC submission
/// entry point.
pub struct RpcTransactionPool<P> {
	inner: Arc<P>,
	unsigned_budget: Arc<ValidationBudget>,
}

impl<P> RpcTransactionPool<P> {
	/// Wrap `inner` with a shared budget for the validations of bare extrinsics.
	pub fn new(inner: Arc<P>, unsigned_budget: Arc<ValidationBudget>) -> Self {
		Self { inner, unsigned_budget }
	}

	/// Runs `submission` as an RPC submission. That of a bare extrinsic is dropped unless the
	/// budget admits it for its caller. A submission without a caller, which is one from inside
	/// the node, needs no allowance.
	///
	/// An admitted submission runs on a task of its own, to its end even if the caller goes
	/// away. The pool takes a transaction in before it validates it and takes a rejected one
	/// out when the submission ends. Left in unvalidated, the pool would validate it while it
	/// follows the chain, outside the budget.
	async fn submit<Submitted, Error>(
		&self,
		is_bare: bool,
		submission: impl Future<Output = Result<Submitted, Error>> + Send + 'static,
	) -> Result<Submitted, Error>
	where
		Submitted: Send + 'static,
		Error: From<PoolError> + Send + 'static,
	{
		let submission = rpc_submission(submission);
		if !is_bare {
			return submission.await;
		}
		let admitted = self
			.unsigned_budget
			.admit(sc_rpc_server::caller(), submission)
			.ok_or(PoolError::ImmediatelyDropped)?;
		// The task ends without a result only if it panics or the runtime shuts down.
		tokio::spawn(admitted)
			.await
			.unwrap_or_else(|_| Err(PoolError::ImmediatelyDropped.into()))
	}
}

#[async_trait]
impl<P> TransactionPool for RpcTransactionPool<P>
where
	P: TransactionPool + Send + Sync + 'static,
	P::Block: BlockT,
	P::Hash: Unpin,
{
	type Block = P::Block;
	type Hash = P::Hash;
	type InPoolTransaction = P::InPoolTransaction;
	type Error = P::Error;

	async fn submit_at(
		&self,
		at: <Self::Block as BlockT>::Hash,
		source: TransactionSource,
		xts: Vec<TransactionFor<Self>>,
	) -> Result<Vec<Result<TxHash<Self>, Self::Error>>, Self::Error> {
		// Fast path when no bare extrinsics are present: forward the batch intact.
		if !xts.iter().any(is_bare_extrinsic) {
			return rpc_submission(self.inner.submit_at(at, source, xts)).await;
		}

		// Preserve original ordering while charging the unsigned budget only for bare entries.
		let mut results: Vec<Option<Result<TxHash<Self>, Self::Error>>> =
			(0..xts.len()).map(|_| None).collect();
		let mut signed_indices = Vec::new();
		let mut signed_xts = Vec::new();
		let mut bare_entries = Vec::new();

		for (idx, xt) in xts.into_iter().enumerate() {
			if is_bare_extrinsic(&xt) {
				bare_entries.push((idx, xt));
			} else {
				signed_indices.push(idx);
				signed_xts.push(xt);
			}
		}

		if !signed_xts.is_empty() {
			let signed_results =
				rpc_submission(self.inner.submit_at(at, source, signed_xts)).await?;
			for (idx, res) in signed_indices.into_iter().zip(signed_results) {
				results[idx] = Some(res);
			}
		}

		for (idx, xt) in bare_entries {
			results[idx] = Some(self.submit_one(at, source, xt).await);
		}

		Ok(results
			.into_iter()
			.map(|slot| slot.unwrap_or_else(|| Err(PoolError::ImmediatelyDropped.into())))
			.collect())
	}

	async fn submit_one(
		&self,
		at: <Self::Block as BlockT>::Hash,
		source: TransactionSource,
		xt: TransactionFor<Self>,
	) -> Result<TxHash<Self>, Self::Error> {
		let inner = self.inner.clone();
		self.submit(is_bare_extrinsic(&xt), async move { inner.submit_one(at, source, xt).await })
			.await
	}

	async fn submit_and_watch(
		&self,
		at: <Self::Block as BlockT>::Hash,
		source: TransactionSource,
		xt: TransactionFor<Self>,
	) -> Result<Pin<Box<TransactionStatusStreamFor<Self>>>, Self::Error> {
		let inner = self.inner.clone();
		self.submit(
			is_bare_extrinsic(&xt),
			async move { inner.submit_and_watch(at, source, xt).await },
		)
		.await
	}

	async fn ready_at(
		&self,
		at: <Self::Block as BlockT>::Hash,
	) -> Box<dyn ReadyTransactions<Item = Arc<Self::InPoolTransaction>> + Send> {
		self.inner.ready_at(at).await
	}

	fn ready(&self) -> Box<dyn ReadyTransactions<Item = Arc<Self::InPoolTransaction>> + Send> {
		self.inner.ready()
	}

	async fn report_invalid(
		&self,
		at: Option<<Self::Block as BlockT>::Hash>,
		invalid_tx_errors: TxInvalidityReportMap<TxHash<Self>>,
	) -> Vec<Arc<Self::InPoolTransaction>> {
		self.inner.report_invalid(at, invalid_tx_errors).await
	}

	fn futures(&self) -> Vec<Self::InPoolTransaction> {
		self.inner.futures()
	}

	fn status(&self) -> PoolStatus {
		self.inner.status()
	}

	fn import_notification_stream(&self) -> ImportNotificationStream<TxHash<Self>> {
		self.inner.import_notification_stream()
	}

	fn on_broadcasted(&self, propagations: HashMap<TxHash<Self>, Vec<String>>) {
		self.inner.on_broadcasted(propagations)
	}

	fn hash_of(&self, xt: &TransactionFor<Self>) -> TxHash<Self> {
		self.inner.hash_of(xt)
	}

	fn ready_transaction(&self, hash: &TxHash<Self>) -> Option<Arc<Self::InPoolTransaction>> {
		self.inner.ready_transaction(hash)
	}

	async fn ready_at_with_timeout(
		&self,
		at: <Self::Block as BlockT>::Hash,
		timeout: Duration,
	) -> Box<dyn ReadyTransactions<Item = Arc<Self::InPoolTransaction>> + Send> {
		self.inner.ready_at_with_timeout(at, timeout).await
	}
}

/// The encoded ready transactions of `pool`, or `None` if a response of `max_response_size` bytes
/// cannot hold them. A response holds two hex digits for each encoded byte.
fn pending_extrinsics<P: TransactionPool>(
	pool: &P,
	max_response_size: usize,
) -> Option<Vec<Bytes>> {
	let mut remaining = max_response_size / 2;
	// `ready` copies the index of the whole pool, so a pool that is too large is refused on its
	// tracked size. The pool may grow before `ready` reads it, so the transactions are counted
	// as well.
	if pool.status().ready_bytes > remaining {
		return None;
	}
	pool.ready()
		.map(|transaction| {
			let encoded = transaction.data().encode();
			remaining = remaining.checked_sub(encoded.len())?;
			Some(Bytes(encoded))
		})
		.collect()
}

/// Replaces the `author_pendingExtrinsics` handler of `author`, which encodes every ready
/// transaction of `pool` before the server finds the response too big. The replacement answers
/// with the server's error once the transactions no longer fit in a response of its endpoint. A
/// request without [`MaxResponseSize`] is one from inside the node, whose response has no limit.
pub fn bound_pending_extrinsics<Context, P>(
	author: &mut RpcModule<Context>,
	pool: Arc<P>,
) -> Result<(), RegisterMethodError>
where
	Context: Send + Sync + 'static,
	P: TransactionPool + 'static,
{
	const METHOD: &str = "author_pendingExtrinsics";
	author.remove_method(METHOD);
	author.register_method(METHOD, move |_, _, extensions| {
		let max_response_size =
			extensions.get::<MaxResponseSize>().map_or(usize::MAX, |max| max.0 as usize);
		pending_extrinsics(&*pool, max_response_size).ok_or_else(|| {
			ErrorObject::owned(
				OVERSIZED_RESPONSE_CODE,
				OVERSIZED_RESPONSE_MSG,
				Some(format!("Exceeded max limit of {max_response_size}")),
			)
		})
	})?;
	Ok(())
}

/// Replaces the `author_submitAndWatchExtrinsic` handler of `author` so that closing the caller's
/// connection cancels an in-flight `pool.submit_and_watch` call instead of leaving the spawned
/// task alive until submission resolves.
pub fn bound_watch_extrinsic<Context, Client, P>(
	author: &mut RpcModule<Context>,
	client: Arc<Client>,
	pool: Arc<P>,
	executor: sc_rpc::SubscriptionTaskExecutor,
) -> Result<(), RegisterMethodError>
where
	Context: Send + Sync + 'static,
	P: TransactionPool + Sync + Send + 'static,
	Client: HeaderBackend<P::Block> + Send + Sync + 'static,
	P::Hash: Unpin,
	<P::Block as BlockT>::Hash: Unpin,
{
	const SUBSCRIBE: &str = "author_submitAndWatchExtrinsic";
	const NOTIFY: &str = "author_extrinsicUpdate";
	const UNSUBSCRIBE: &str = "author_unwatchExtrinsic";

	author.remove_method(SUBSCRIBE);
	author.remove_method(UNSUBSCRIBE);
	author.register_subscription_raw(
		SUBSCRIBE,
		NOTIFY,
		UNSUBSCRIBE,
		move |params, pending, _, extensions| {
			#[derive(serde::Deserialize)]
			struct WatchExtrinsicParams {
				bytes: Bytes,
			}

			let extrinsic = if params.is_object() {
				params.parse::<WatchExtrinsicParams>().map(|parsed| parsed.bytes)
			} else {
				params.sequence().next::<Bytes>()
			};
			let extrinsic = match extrinsic {
				Ok(extrinsic) => extrinsic,
				Err(err) => {
					sc_rpc::utils::spawn_subscription_task(&executor, pending.reject(err));
					return;
				},
			};

			let decoded = match TransactionFor::<P>::decode(&mut &extrinsic[..])
				.map_err(sc_rpc::author::error::Error::from)
			{
				Ok(decoded) => decoded,
				Err(err) => {
					sc_rpc::utils::spawn_subscription_task(&executor, pending.reject(err));
					return;
				},
			};

			let connection_closed = match extensions.get::<ConnectionLifecycle>().cloned() {
				Some(ConnectionLifecycle::WebSocket(closed)) => {
					if closed.is_closed() {
						return;
					}
					Some(closed)
				},
				Some(ConnectionLifecycle::Http) | None => None,
			};

			let best_block_hash = client.info().best_hash;
			let pool = Arc::clone(&pool);
			let fut = async move {
				let submit = async move {
					pool.submit_and_watch(best_block_hash, TransactionSource::External, decoded)
						.await
						.map_err(|e| {
							e.into_pool_error()
								.map(sc_rpc::author::error::Error::from)
								.unwrap_or_else(|e| {
									sc_rpc::author::error::Error::Verification(Box::new(e))
								})
						})
				};

				let submit = if let Some(connection_closed) = connection_closed {
					let closed = connection_closed.closed();
					futures::pin_mut!(closed, submit);
					match futures::future::select(closed, submit).await {
						futures::future::Either::Left(((), _)) => return,
						futures::future::Either::Right((result, _)) => result,
					}
				} else {
					submit.await
				};

				let stream = match submit {
					Ok(stream) => stream,
					Err(err) => {
						pending.reject(err).await;
						return;
					},
				};

				sc_rpc::utils::PendingSubscription::from(pending)
					.pipe_from_stream(stream, sc_rpc::utils::BoundedVecDeque::default())
					.await;
			};

			sc_rpc::utils::spawn_subscription_task(&executor, fut);
		},
	)?;
	Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
	use super::*;
	use futures::{channel::mpsc, future::BoxFuture, stream};
	use jsonrpsee::{
		core::{
			client::{ClientT, SubscriptionClientT},
			ClientError,
		},
		rpc_params,
		ws_client::{HeaderMap, WsClientBuilder},
		ConnectionId, RpcModule,
	};
	use sc_client_api::{
		BlockImportNotification, BlockchainEvents, FinalityNotification, FinalityNotifications,
		ImportNotifications,
	};
	use sc_keystore::LocalKeystore;
	use sc_rpc::author::{Author, AuthorApiServer};
	use sc_rpc_server::{BatchRequestConfig, RpcEndpoint, RpcMethods};
	use sc_rpc_spec_v2::transaction::{
		api::{TransactionApiServer, TransactionBroadcastApiServer},
		Transaction as RpcTransaction, TransactionBroadcast as RpcTransactionBroadcast,
		TransactionEvent,
	};
	use sc_transaction_pool_api::TransactionStatus;
	use sp_api::ProvideRuntimeApi;
	use sp_blockchain::Info as BlockchainInfo;
	use sp_core::{traits::SpawnNamed, Bytes, H256};
	use sp_runtime::{
		generic::{self, UncheckedExtrinsic},
		traits::{BlakeTwo256, Hash as HashT},
		OpaqueExtrinsic,
	};
	use std::sync::atomic::{AtomicUsize, Ordering};
	use tokio::sync::Notify;

	type TestHeader = generic::Header<u32, BlakeTwo256>;
	type Block = generic::Block<TestHeader, OpaqueExtrinsic>;
	type TestUncheckedExtrinsic = UncheckedExtrinsic<u32, Vec<u8>, u32, ()>;

	fn bare_opaque_xt(tag: u8) -> OpaqueExtrinsic {
		let uxt = TestUncheckedExtrinsic::new_bare(vec![tag; 64]);
		OpaqueExtrinsic::try_from_encoded_extrinsic(&uxt.encode())
			.expect("valid opaque bare extrinsic")
	}

	fn signed_opaque_xt(tag: u8) -> OpaqueExtrinsic {
		let uxt = TestUncheckedExtrinsic::new_signed(vec![tag; 64], 1, 2, ());
		OpaqueExtrinsic::try_from_encoded_extrinsic(&uxt.encode())
			.expect("valid opaque signed extrinsic")
	}

	#[derive(Clone)]
	struct DummyInPoolTx {
		data: Arc<OpaqueExtrinsic>,
		hash: H256,
	}

	impl InPoolTransaction for DummyInPoolTx {
		type Transaction = Arc<OpaqueExtrinsic>;
		type Hash = H256;

		fn data(&self) -> &Self::Transaction {
			&self.data
		}

		fn hash(&self) -> &Self::Hash {
			&self.hash
		}

		fn priority(&self) -> &u64 {
			&0
		}

		fn longevity(&self) -> &u64 {
			&0
		}

		fn requires(&self) -> &[Vec<u8>] {
			&[]
		}

		fn provides(&self) -> &[Vec<u8>] {
			&[]
		}

		fn is_propagable(&self) -> bool {
			true
		}
	}

	struct CountingPool {
		submit_one_calls: AtomicUsize,
		submit_and_watch_calls: AtomicUsize,
		submit_at_calls: AtomicUsize,
		/// Number of submissions that are [RPC submissions](rpc_submission).
		rpc_submissions: AtomicUsize,
		/// Optional gate to pause a submission while in flight (for concurrency testing).
		entered: Arc<Notify>,
		release: Option<Arc<Notify>>,
		finished: Notify,
		/// Whether `submit_one` validates the extrinsic and verifies it.
		verifies: bool,
		ready: Vec<OpaqueExtrinsic>,
		/// The size of the ready transactions that `status` reports.
		ready_bytes: usize,
		/// Number of ready transactions that the iterators of `ready` have yielded.
		ready_yielded: Arc<AtomicUsize>,
		/// Optional error returned from `submit_and_watch`.
		fail_submission: Option<fn() -> PoolError>,
	}

	impl CountingPool {
		fn new() -> Self {
			Self {
				submit_one_calls: AtomicUsize::new(0),
				submit_and_watch_calls: AtomicUsize::new(0),
				submit_at_calls: AtomicUsize::new(0),
				rpc_submissions: AtomicUsize::new(0),
				entered: Arc::new(Notify::new()),
				release: None,
				finished: Notify::new(),
				verifies: false,
				ready: Vec::new(),
				ready_bytes: 0,
				ready_yielded: Arc::default(),
				fail_submission: None,
			}
		}

		fn with_gate() -> (Self, Arc<Notify>, Arc<Notify>) {
			let entered = Arc::new(Notify::new());
			let release = Arc::new(Notify::new());
			let pool = Self {
				entered: Arc::clone(&entered),
				release: Some(Arc::clone(&release)),
				..Self::new()
			};
			(pool, entered, release)
		}

		fn count_rpc_submissions(&self, submissions: usize) {
			if sc_transaction_pool::is_rpc_submission() {
				self.rpc_submissions.fetch_add(submissions, Ordering::SeqCst);
			}
		}

		fn total_submissions(&self) -> usize {
			self.submit_one_calls.load(Ordering::SeqCst) +
				self.submit_and_watch_calls.load(Ordering::SeqCst) +
				self.submit_at_calls.load(Ordering::SeqCst)
		}
	}

	#[async_trait]
	impl TransactionPool for CountingPool {
		type Block = Block;
		type Hash = H256;
		type InPoolTransaction = DummyInPoolTx;
		type Error = PoolError;

		async fn submit_at(
			&self,
			_at: H256,
			_source: TransactionSource,
			xts: Vec<OpaqueExtrinsic>,
		) -> Result<Vec<Result<H256, PoolError>>, PoolError> {
			self.submit_at_calls.fetch_add(xts.len(), Ordering::SeqCst);
			self.count_rpc_submissions(xts.len());
			Ok(xts.iter().map(|xt| Ok(BlakeTwo256::hash_of(xt))).collect())
		}

		async fn submit_one(
			&self,
			_at: H256,
			_source: TransactionSource,
			xt: OpaqueExtrinsic,
		) -> Result<H256, PoolError> {
			self.submit_one_calls.fetch_add(1, Ordering::SeqCst);
			self.count_rpc_submissions(1);
			if let Some(release) = &self.release {
				self.entered.notify_one();
				release.notified().await;
			}
			if self.verifies {
				ValidationBudget::turn()
					.await
					.expect("a bare submission is admitted")
					.verified();
			}
			self.finished.notify_one();
			if let Some(err) = self.fail_submission {
				return Err(err());
			}
			Ok(BlakeTwo256::hash_of(&xt))
		}

		async fn submit_and_watch(
			&self,
			_at: H256,
			_source: TransactionSource,
			_xt: OpaqueExtrinsic,
		) -> Result<Pin<Box<TransactionStatusStreamFor<Self>>>, PoolError> {
			self.submit_and_watch_calls.fetch_add(1, Ordering::SeqCst);
			self.count_rpc_submissions(1);
			if let Some(release) = &self.release {
				self.entered.notify_one();
				release.notified().await;
			}
			if let Some(err) = self.fail_submission {
				return Err(err());
			}
			Ok(Box::pin(stream::iter(vec![TransactionStatus::Ready])))
		}

		async fn ready_at(
			&self,
			_at: H256,
		) -> Box<dyn ReadyTransactions<Item = Arc<Self::InPoolTransaction>> + Send> {
			self.ready()
		}

		fn ready(&self) -> Box<dyn ReadyTransactions<Item = Arc<Self::InPoolTransaction>> + Send> {
			struct Ready {
				transactions: std::vec::IntoIter<OpaqueExtrinsic>,
				yielded: Arc<AtomicUsize>,
			}
			impl Iterator for Ready {
				type Item = Arc<DummyInPoolTx>;
				fn next(&mut self) -> Option<Self::Item> {
					let data = Arc::new(self.transactions.next()?);
					self.yielded.fetch_add(1, Ordering::SeqCst);
					Some(Arc::new(DummyInPoolTx { hash: BlakeTwo256::hash_of(&data), data }))
				}
			}
			impl ReadyTransactions for Ready {
				fn report_invalid(&mut self, _tx: &Self::Item) {}
			}
			Box::new(Ready {
				transactions: self.ready.clone().into_iter(),
				yielded: Arc::clone(&self.ready_yielded),
			})
		}

		async fn report_invalid(
			&self,
			_at: Option<H256>,
			_invalid_tx_errors: TxInvalidityReportMap<H256>,
		) -> Vec<Arc<Self::InPoolTransaction>> {
			Vec::new()
		}

		fn futures(&self) -> Vec<Self::InPoolTransaction> {
			Vec::new()
		}

		fn status(&self) -> PoolStatus {
			PoolStatus {
				ready: self.ready.len(),
				ready_bytes: self.ready_bytes,
				future: 0,
				future_bytes: 0,
			}
		}

		fn import_notification_stream(&self) -> ImportNotificationStream<H256> {
			let (_tx, rx) = mpsc::channel(16);
			rx
		}

		fn on_broadcasted(&self, _propagations: HashMap<H256, Vec<String>>) {}

		fn hash_of(&self, xt: &OpaqueExtrinsic) -> H256 {
			BlakeTwo256::hash_of(xt)
		}

		fn ready_transaction(&self, _hash: &H256) -> Option<Arc<Self::InPoolTransaction>> {
			None
		}

		async fn ready_at_with_timeout(
			&self,
			_at: H256,
			_timeout: Duration,
		) -> Box<dyn ReadyTransactions<Item = Arc<Self::InPoolTransaction>> + Send> {
			self.ready()
		}
	}

	#[derive(Clone, Default)]
	struct MockClient {
		best_hash: H256,
		import_sinks: Arc<
			std::sync::Mutex<
				Vec<sc_utils::mpsc::TracingUnboundedSender<BlockImportNotification<Block>>>,
			>,
		>,
	}

	impl MockClient {
		fn active_import_sinks(&self) -> usize {
			let mut sinks = self.import_sinks.lock().expect("import_sinks lock poisoned");
			sinks.retain(|sink| !sink.is_closed());
			sinks.len()
		}

		fn notify_new_best(&self, number: u32) {
			use sp_runtime::traits::Header as HeaderT;

			let (unpin_sink, _unpin_stream) = sc_utils::mpsc::tracing_unbounded("test_unpin", 16);
			let header = TestHeader::new(
				number,
				H256::zero(),
				H256::zero(),
				H256::zero(),
				sp_runtime::Digest::default(),
			);
			let notification = BlockImportNotification::new(
				header.hash(),
				sp_consensus::BlockOrigin::Own,
				header,
				true,
				None,
				unpin_sink,
			);
			let mut sinks = self.import_sinks.lock().expect("import_sinks lock poisoned");
			sinks.retain(|sink| sink.unbounded_send(notification.clone()).is_ok());
		}
	}

	sp_api::mock_impl_runtime_apis! {
		impl sp_session::SessionKeys<Block> for MockClient {
			fn generate_session_keys(_seed: Option<Vec<u8>>) -> Vec<u8> {
				Vec::new()
			}
			fn decode_session_keys(_encoded: Vec<u8>) -> Option<Vec<(Vec<u8>, sp_core::crypto::KeyTypeId)>> {
				None
			}
		}
	}

	impl ProvideRuntimeApi<Block> for MockClient {
		type Api = Self;

		fn runtime_api(&self) -> sp_api::ApiRef<'_, Self::Api> {
			self.clone().into()
		}
	}

	impl HeaderBackend<Block> for MockClient {
		fn header(&self, _hash: H256) -> sp_blockchain::Result<Option<TestHeader>> {
			Ok(None)
		}

		fn info(&self) -> BlockchainInfo<Block> {
			BlockchainInfo {
				best_hash: self.best_hash,
				best_number: 1,
				genesis_hash: H256::zero(),
				finalized_hash: H256::zero(),
				finalized_number: 0,
				finalized_state: None,
				number_leaves: 1,
				block_gap: None,
			}
		}

		fn status(&self, _hash: H256) -> sp_blockchain::Result<sp_blockchain::BlockStatus> {
			Ok(sp_blockchain::BlockStatus::Unknown)
		}

		fn number(&self, _hash: H256) -> sp_blockchain::Result<Option<u32>> {
			Ok(None)
		}

		fn hash(&self, _number: u32) -> sp_blockchain::Result<Option<H256>> {
			Ok(None)
		}
	}

	impl BlockchainEvents<Block> for MockClient {
		fn import_notification_stream(&self) -> ImportNotifications<Block> {
			let (tx, rx) =
				sc_utils::mpsc::tracing_unbounded::<BlockImportNotification<Block>>("test", 16);
			self.import_sinks.lock().expect("import_sinks lock poisoned").push(tx);
			rx
		}

		fn every_import_notification_stream(&self) -> ImportNotifications<Block> {
			let (tx, rx) =
				sc_utils::mpsc::tracing_unbounded::<BlockImportNotification<Block>>("test", 16);
			std::mem::forget(tx);
			rx
		}

		fn finality_notification_stream(&self) -> FinalityNotifications<Block> {
			let (tx, rx) =
				sc_utils::mpsc::tracing_unbounded::<FinalityNotification<Block>>("test", 16);
			std::mem::forget(tx);
			rx
		}

		fn storage_changes_notification_stream(
			&self,
			_filter_keys: Option<&[sp_core::storage::StorageKey]>,
			_child_filter_keys: Option<
				&[(sp_core::storage::StorageKey, Option<Vec<sp_core::storage::StorageKey>>)],
			>,
		) -> sp_blockchain::Result<sc_client_api::StorageEventStream<H256>> {
			Err(sp_blockchain::Error::Backend("unused in test".into()))
		}
	}

	/// The handlers of the four public RPC submission methods, submitting to `rpc_pool`, and of
	/// `author_pendingExtrinsics`, reading from it.
	fn submission_rpc_module(
		rpc_pool: Arc<RpcTransactionPool<CountingPool>>,
		spawner: Arc<dyn SpawnNamed>,
	) -> RpcModule<()> {
		let client = Arc::new(MockClient::default());
		let keystore = Arc::new(LocalKeystore::in_memory());

		let mut module = RpcModule::new(());
		module
			.merge(
				RpcTransactionBroadcast::new(
					Arc::clone(&client),
					Arc::clone(&rpc_pool),
					Arc::clone(&spawner),
					16,
				)
				.into_rpc(),
			)
			.unwrap();
		module
			.merge(
				RpcTransaction::new(
					Arc::clone(&client),
					Arc::clone(&rpc_pool),
					Arc::clone(&spawner),
					None,
				)
				.into_rpc(),
			)
			.unwrap();
		let mut author =
			Author::new(Arc::clone(&client), Arc::clone(&rpc_pool), keystore, Arc::clone(&spawner))
				.into_rpc();
		bound_pending_extrinsics(&mut author, Arc::clone(&rpc_pool)).unwrap();
		bound_watch_extrinsic(&mut author, client, rpc_pool, spawner).unwrap();
		module.merge(author).unwrap();
		module
	}

	/// Serves `rpc_api` on an endpoint whose responses are limited to 1 MiB.
	async fn serve(rpc_api: RpcModule<()>) -> sc_rpc_server::Server {
		sc_rpc_server::start_server(sc_rpc_server::Config {
			endpoints: vec![RpcEndpoint {
				listen_addr: "127.0.0.1:0".parse().unwrap(),
				batch_config: BatchRequestConfig::Unlimited,
				max_connections: 16,
				max_payload_in_mb: 1,
				max_payload_out_mb: 1,
				max_subscriptions_per_connection: 16,
				max_buffer_capacity_per_connection: 64,
				rate_limit: None,
				rate_limit_trust_proxy_headers: true,
				rate_limit_whitelisted_ips: Vec::new(),
				cors: None,
				rpc_methods: RpcMethods::Unsafe,
				is_optional: false,
				retry_random_port: false,
			}],
			metrics: None,
			rpc_api,
			id_provider: None,
			tokio_handle: tokio::runtime::Handle::current(),
			request_logger_limit: 1024,
		})
		.await
		.unwrap()
	}

	#[derive(Clone)]
	struct TokioSpawner;

	impl SpawnNamed for TokioSpawner {
		fn spawn_blocking(
			&self,
			_name: &'static str,
			_group: Option<&'static str>,
			future: BoxFuture<'static, ()>,
		) {
			tokio::spawn(future);
		}

		fn spawn(
			&self,
			_name: &'static str,
			_group: Option<&'static str>,
			future: BoxFuture<'static, ()>,
		) {
			tokio::spawn(future);
		}
	}

	#[test]
	fn bare_extrinsic_detection_matches_substrate_wire_format() {
		let bare_uxt = TestUncheckedExtrinsic::new_bare(vec![1u8; 256]);
		let signed_uxt = TestUncheckedExtrinsic::new_signed(vec![1u8; 256], 7, 9, ());

		// Concrete UncheckedExtrinsic
		assert!(is_bare_extrinsic(&bare_uxt));
		assert!(!is_bare_extrinsic(&signed_uxt));

		// OpaqueExtrinsic round-trip (production node type)
		let bare_opaque = OpaqueExtrinsic::try_from_encoded_extrinsic(&bare_uxt.encode()).unwrap();
		let signed_opaque =
			OpaqueExtrinsic::try_from_encoded_extrinsic(&signed_uxt.encode()).unwrap();
		assert!(is_bare_extrinsic(&bare_opaque));
		assert!(!is_bare_extrinsic(&signed_opaque));

		// Large bare extrinsic (> 16 KiB -> 4-byte Compact<u32> length prefix)
		let large_bare_uxt = TestUncheckedExtrinsic::new_bare(vec![0xAB; 200_000]);
		let large_bare_opaque =
			OpaqueExtrinsic::try_from_encoded_extrinsic(&large_bare_uxt.encode()).unwrap();
		assert!(is_bare_extrinsic(&large_bare_opaque));

		// Version 5 bare (0x05) vs version 5 general (0x45)
		let v5_bare =
			OpaqueExtrinsic::try_from_encoded_extrinsic(&vec![0x05u8, 1, 2, 3].encode()).unwrap();
		let v5_general =
			OpaqueExtrinsic::try_from_encoded_extrinsic(&vec![0x45u8, 1, 2, 3].encode()).unwrap();
		assert!(is_bare_extrinsic(&v5_bare));
		assert!(!is_bare_extrinsic(&v5_general));

		// Empty payload is not a bare extrinsic
		let empty =
			OpaqueExtrinsic::try_from_encoded_extrinsic(&Vec::<u8>::new().encode()).unwrap();
		assert!(!is_bare_extrinsic(&empty));
	}

	#[tokio::test]
	async fn rpc_pool_bounds_bare_extrinsics_without_throttling_signed() {
		let (inner, entered, _release) = CountingPool::with_gate();
		let inner = Arc::new(inner);
		let budget = Arc::new(ValidationBudget::new(1, Duration::from_secs(60)));
		let rpc_pool = Arc::new(RpcTransactionPool::new(Arc::clone(&inner), budget));

		// Start one bare submission, then abort it while the inner pool is still working on it.
		let pool_bg = Arc::clone(&rpc_pool);
		let in_flight = tokio::spawn(async move {
			pool_bg
				.submit_one(H256::zero(), TransactionSource::External, bare_opaque_xt(1))
				.await
		});
		entered.notified().await;
		in_flight.abort();
		assert!(in_flight.await.unwrap_err().is_cancelled());

		// The abort refunds nothing: the next bare submission fails fast before the inner pool.
		let err = rpc_pool
			.submit_one(H256::zero(), TransactionSource::External, bare_opaque_xt(2))
			.await
			.expect_err("bare submission beyond the burst must be rejected");
		assert!(matches!(err, PoolError::ImmediatelyDropped));
		assert_eq!(inner.submit_one_calls.load(Ordering::SeqCst), 1);

		// Signed submissions bypass the unsigned budget even while it is exhausted.
		let batch_res = rpc_pool
			.submit_at(
				H256::zero(),
				TransactionSource::External,
				vec![signed_opaque_xt(10), signed_opaque_xt(11)],
			)
			.await
			.expect("signed batch succeeds");
		assert_eq!(batch_res.len(), 2);
		assert!(batch_res.iter().all(Result::is_ok));

		// A mixed batch lets signed entries through and enforces the remaining bare token in order.
		let inner_no_gate = Arc::new(CountingPool::new());
		let budget2 = Arc::new(ValidationBudget::new(1, Duration::from_secs(60)));
		let rpc_pool2 = RpcTransactionPool::new(Arc::clone(&inner_no_gate), budget2);

		let mixed = rpc_pool2
			.submit_at(
				H256::zero(),
				TransactionSource::External,
				vec![
					signed_opaque_xt(1),
					bare_opaque_xt(2),
					signed_opaque_xt(3),
					bare_opaque_xt(4),
				],
			)
			.await
			.unwrap();
		assert_eq!(mixed.len(), 4);
		assert!(mixed[0].is_ok(), "first signed tx succeeds");
		assert!(mixed[1].is_ok(), "first bare tx consumes the 1 token");
		assert!(mixed[2].is_ok(), "second signed tx succeeds");
		assert!(
			matches!(mixed[3], Err(PoolError::ImmediatelyDropped)),
			"second bare tx is dropped before validation"
		);
		assert_eq!(inner_no_gate.submit_at_calls.load(Ordering::SeqCst), 2);
		assert_eq!(inner_no_gate.submit_one_calls.load(Ordering::SeqCst), 1);

		// Watched bare submissions spend the same budget.
		let inner_watch = Arc::new(CountingPool::new());
		let budget_watch = Arc::new(ValidationBudget::new(1, Duration::from_secs(60)));
		let rpc_pool_watch = RpcTransactionPool::new(Arc::clone(&inner_watch), budget_watch);
		let _open_stream = rpc_pool_watch
			.submit_and_watch(H256::zero(), TransactionSource::External, bare_opaque_xt(5))
			.await
			.expect("first watched bare submission succeeds");
		let err = rpc_pool_watch
			.submit_and_watch(H256::zero(), TransactionSource::External, bare_opaque_xt(6))
			.await
			.err()
			.expect("watched bare submission beyond the burst must be rejected");
		assert!(matches!(err, PoolError::ImmediatelyDropped));
		assert_eq!(inner_watch.submit_and_watch_calls.load(Ordering::SeqCst), 1);
	}

	#[tokio::test]
	async fn every_submission_through_the_rpc_pool_is_an_rpc_submission() {
		let inner = Arc::new(CountingPool::new());
		let budget = Arc::new(ValidationBudget::new(100, Duration::from_secs(60)));
		let rpc_pool = RpcTransactionPool::new(Arc::clone(&inner), budget);
		let (at, source) = (H256::zero(), TransactionSource::External);

		for xt in [bare_opaque_xt, signed_opaque_xt] {
			assert!(rpc_pool.submit_one(at, source, xt(1)).await.is_ok());
			assert!(rpc_pool.submit_and_watch(at, source, xt(2)).await.is_ok());
			assert!(rpc_pool.submit_at(at, source, vec![xt(3)]).await.is_ok());
		}
		let mixed = vec![bare_opaque_xt(4), signed_opaque_xt(4)];
		assert!(rpc_pool.submit_at(at, source, mixed).await.is_ok());
		assert_eq!(inner.total_submissions(), 8);
		assert_eq!(inner.rpc_submissions.load(Ordering::SeqCst), 8);

		assert!(inner.submit_one(at, source, signed_opaque_xt(5)).await.is_ok());
		assert_eq!(inner.rpc_submissions.load(Ordering::SeqCst), 8);
	}

	/// The caller of a bare submission goes away while the pool works on it, as an HTTP client
	/// does by closing its connection. The submission still runs to its end, which is where
	/// the pool takes a rejected transaction out again.
	#[tokio::test]
	async fn bare_submission_outlives_its_caller() {
		let (inner, entered, release) = CountingPool::with_gate();
		let inner = Arc::new(inner);
		let budget = Arc::new(ValidationBudget::new(1, Duration::from_secs(60)));
		let rpc_pool = RpcTransactionPool::new(Arc::clone(&inner), budget);

		let caller = tokio::spawn(async move {
			rpc_pool
				.submit_one(H256::zero(), TransactionSource::External, bare_opaque_xt(1))
				.await
		});
		entered.notified().await;
		caller.abort();
		assert!(caller.await.unwrap_err().is_cancelled());

		release.notify_one();
		tokio::time::timeout(Duration::from_secs(10), inner.finished.notified())
			.await
			.expect("the submission runs to its end");
	}

	/// The budget covers three validations and an allowance two. A caller that submits beyond
	/// its allowance does not spend what the budget has left for the others.
	#[tokio::test]
	async fn caller_beyond_its_allowance_leaves_the_budget_to_the_others() {
		let inner = Arc::new(CountingPool::new());
		let budget = ValidationBudget::new(3, Duration::from_secs(60))
			.with_caller_allowance(2, Duration::from_secs(60));
		let rpc_pool = RpcTransactionPool::new(Arc::clone(&inner), Arc::new(budget));
		let submit = |caller: &str, tag| {
			sc_rpc_server::with_caller(
				caller.parse().unwrap(),
				rpc_pool.submit_one(H256::zero(), TransactionSource::External, bare_opaque_xt(tag)),
			)
		};

		assert!(submit("10.0.0.1", 1).await.is_ok());
		assert!(submit("10.0.0.1", 2).await.is_ok());
		for tag in 3..10 {
			assert!(submit("10.0.0.1", tag).await.is_err());
		}
		assert!(submit("10.0.0.2", 10).await.is_ok());

		assert!(submit("10.0.0.3", 11).await.is_err(), "the budget is spent");
		assert_eq!(inner.total_submissions(), 3);
	}

	/// The budget and the allowance cover one validation that fails. The pool verifies every
	/// extrinsic, so a caller's submissions spend nothing and are all admitted.
	#[tokio::test]
	async fn bare_submissions_that_the_pool_verifies_spend_nothing() {
		let inner = Arc::new(CountingPool { verifies: true, ..CountingPool::new() });
		let budget = Arc::new(ValidationBudget::new(1, Duration::from_secs(60)));
		let rpc_pool = RpcTransactionPool::new(Arc::clone(&inner), budget);

		for tag in 0..10 {
			let submitted = sc_rpc_server::with_caller(
				"10.0.0.1".parse().unwrap(),
				rpc_pool.submit_one(H256::zero(), TransactionSource::External, bare_opaque_xt(tag)),
			);
			assert!(submitted.await.is_ok());
		}
		assert_eq!(inner.total_submissions(), 10);
	}

	/// Serves the four public submission methods on an RPC server, each to a client of its
	/// own. The client makes two bare submissions, of which its allowance covers one. That the
	/// other is dropped shows that the pool knows the caller of each method, and that the next
	/// client is served shows that it has an allowance of its own.
	#[tokio::test]
	async fn every_public_rpc_submission_method_charges_the_allowance_of_its_caller() {
		let inner = Arc::new(CountingPool::new());
		let budget = ValidationBudget::new(100, Duration::from_secs(60))
			.with_caller_allowance(1, Duration::from_secs(60));
		let rpc_pool = Arc::new(RpcTransactionPool::new(Arc::clone(&inner), Arc::new(budget)));
		let server =
			serve(submission_rpc_module(rpc_pool, Arc::new(CallerSpawner(TokioSpawner)))).await;
		let url = format!("ws://{}", server.listen_addrs()[0]);

		let methods = [
			("author_submitExtrinsic", None),
			("author_submitAndWatchExtrinsic", Some("author_unwatchExtrinsic")),
			("transactionWatch_v1_submitAndWatch", Some("transactionWatch_v1_unwatch")),
			("transaction_v1_broadcast", None),
		];
		let mut clients = Vec::new();
		let mut subscriptions = Vec::new();
		for (served, (method, unsubscribe)) in (1..).zip(methods) {
			let mut headers = HeaderMap::new();
			headers.insert("x-real-ip", format!("10.0.0.{served}").parse().unwrap());
			let client = WsClientBuilder::default().set_headers(headers).build(&url).await.unwrap();
			for tag in [1, 2] {
				let xt = rpc_params![Bytes::from(bare_opaque_xt(tag).encode())];
				match unsubscribe {
					Some(unsubscribe) => subscriptions.extend(
						client
							.subscribe::<serde_json::Value, _>(method, xt, unsubscribe)
							.await
							.ok(),
					),
					None => drop(client.request::<serde_json::Value, _>(method, xt).await),
				}
			}
			clients.push(client);

			tokio::time::timeout(Duration::from_secs(10), async {
				while inner.total_submissions() < served {
					tokio::time::sleep(Duration::from_millis(5)).await;
				}
			})
			.await
			.unwrap_or_else(|_| panic!("{method} serves the submission within the allowance"));
			// A submission beyond the allowance would arrive as fast as the one within it.
			tokio::time::sleep(Duration::from_millis(100)).await;
			assert_eq!(inner.total_submissions(), served, "{method}");
		}
	}

	/// End-to-end regression test across all four public RPC submission methods sharing one
	/// `RpcTransactionPool`:
	/// - `transaction_v1_broadcast`
	/// - `transactionWatch_v1_submitAndWatch`
	/// - `author_submitExtrinsic`
	/// - `author_submitAndWatchExtrinsic`
	///
	/// Exhausting the shared unsigned budget via one method immediately blocks bare submissions
	/// across every sibling method before they reach the inner pool, while signed submissions
	/// continue to succeed on every method.
	#[tokio::test]
	async fn all_public_rpc_submission_methods_share_unsigned_budget() {
		let inner = Arc::new(CountingPool::new());
		let budget = Arc::new(ValidationBudget::new(1, Duration::from_secs(60)));
		let rpc_pool = Arc::new(RpcTransactionPool::new(Arc::clone(&inner), budget));

		let mut module = submission_rpc_module(rpc_pool, Arc::new(TokioSpawner));
		module.extensions_mut().insert(ConnectionId(1));

		// 1. Spend the single bare token via `author_submitExtrinsic`.
		let bare1 = Bytes::from(bare_opaque_xt(1).encode());
		let _: H256 = module
			.call("author_submitExtrinsic", rpc_params![&bare1])
			.await
			.expect("first bare submission fits in burst");
		assert_eq!(inner.total_submissions(), 1);

		// 2. Subsequent bare submissions are blocked BEFORE reaching the inner pool on ALL four
		//    sibling RPC entry points:

		// 2a. `author_submitExtrinsic`
		let bare2 = Bytes::from(bare_opaque_xt(2).encode());
		let err = module
			.call::<_, H256>("author_submitExtrinsic", rpc_params![&bare2])
			.await
			.expect_err("second bare author_submitExtrinsic must fail fast");
		assert!(matches!(err, jsonrpsee::MethodsError::JsonRpc(_)));

		// 2b. `author_submitAndWatchExtrinsic`
		let bare3 = Bytes::from(bare_opaque_xt(3).encode());
		let err = module
			.subscribe_unbounded("author_submitAndWatchExtrinsic", rpc_params![&bare3])
			.await
			.expect_err("bare author_submitAndWatchExtrinsic must fail fast");
		assert!(matches!(err, jsonrpsee::MethodsError::JsonRpc(_)));

		// 2c. `transactionWatch_v1_submitAndWatch`
		let bare4 = Bytes::from(bare_opaque_xt(4).encode());
		let mut sub = module
			.subscribe_unbounded("transactionWatch_v1_submitAndWatch", rpc_params![&bare4])
			.await
			.expect("subscription accepts before emitting Invalid event");
		let (event, _): (TransactionEvent<H256>, _) =
			sub.next().await.expect("must emit an Invalid event").expect("valid json event");
		assert!(
			matches!(event, TransactionEvent::Invalid(_)),
			"expected Invalid event on exhausted budget, got {event:?}"
		);

		// 2d. `transaction_v1_broadcast` (spawns background future; give it a chance to run)
		let bare5 = Bytes::from(bare_opaque_xt(5).encode());
		let _op_id: Option<String> = module
			.call("transaction_v1_broadcast", rpc_params![&bare5])
			.await
			.expect("broadcast returns operation id");
		tokio::task::yield_now().await;
		tokio::time::sleep(Duration::from_millis(20)).await;

		// None of the four blocked bare submissions may have reached the inner pool.
		assert_eq!(
			inner.total_submissions(),
			1,
			"exhausted bare budget must prevent all four RPC methods from reaching the pool"
		);

		// 3. Signed submissions STILL succeed across all four RPC methods even while the unsigned
		//    budget is exhausted!
		let signed1 = Bytes::from(signed_opaque_xt(10).encode());
		let _: H256 = module
			.call("author_submitExtrinsic", rpc_params![&signed1])
			.await
			.expect("signed author_submitExtrinsic must bypass unsigned budget");

		let signed2 = Bytes::from(signed_opaque_xt(11).encode());
		let mut author_sub = module
			.subscribe_unbounded("author_submitAndWatchExtrinsic", rpc_params![&signed2])
			.await
			.expect("signed author_submitAndWatchExtrinsic must bypass unsigned budget");
		assert!(author_sub.next::<serde_json::Value>().await.is_some());

		let signed3 = Bytes::from(signed_opaque_xt(12).encode());
		let mut watch_sub = module
			.subscribe_unbounded("transactionWatch_v1_submitAndWatch", rpc_params![&signed3])
			.await
			.expect("signed transactionWatch_v1_submitAndWatch must bypass unsigned budget");
		let (event, _): (TransactionEvent<H256>, _) =
			watch_sub.next().await.expect("must emit Validated").expect("valid json event");
		assert_eq!(event, TransactionEvent::Validated);

		let signed4 = Bytes::from(signed_opaque_xt(13).encode());
		let _op_id: Option<String> = module
			.call("transaction_v1_broadcast", rpc_params![&signed4])
			.await
			.expect("signed transaction_v1_broadcast must bypass unsigned budget");
		// Wait briefly for the spawned broadcast future to call submit_and_watch.
		for _ in 0..20 {
			if inner.total_submissions() == 5 {
				break;
			}
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
		assert_eq!(
			inner.total_submissions(),
			5,
			"all four signed submissions must reach the inner pool while bare budget is exhausted"
		);
	}

	/// A response holds the ready transactions whose hex digits fill it. With one byte less, the
	/// pool is refused on its tracked size, before it yields a transaction.
	#[test]
	fn pending_extrinsics_fit_in_a_response_or_are_not_read() {
		let ready: Vec<_> = (0..3).map(signed_opaque_xt).collect();
		let encoded: Vec<_> = ready.iter().map(|xt| Bytes(xt.encode())).collect();
		let ready_bytes = encoded.iter().map(|xt| xt.len()).sum::<usize>();
		let pool = CountingPool { ready, ready_bytes, ..CountingPool::new() };

		assert_eq!(pending_extrinsics(&pool, 2 * ready_bytes), Some(encoded));
		assert_eq!(pool.ready_yielded.swap(0, Ordering::SeqCst), 3);

		assert_eq!(pending_extrinsics(&pool, 2 * ready_bytes - 1), None);
		assert_eq!(pool.ready_yielded.load(Ordering::SeqCst), 0);
	}

	/// The pool has grown since its tracked size was read, which was nothing. A response holds
	/// three of its transactions, and reading stops at the fourth.
	#[test]
	fn pending_extrinsics_of_a_pool_that_grew_are_read_up_to_the_response_size() {
		let ready: Vec<_> = (0..10).map(signed_opaque_xt).collect();
		let transaction_bytes = ready[0].encoded_size();
		let pool = CountingPool { ready, ..CountingPool::new() };

		assert_eq!(pending_extrinsics(&pool, 2 * 3 * transaction_bytes), None);
		assert_eq!(pool.ready_yielded.load(Ordering::SeqCst), 4);
	}

	/// The ready transaction takes more than 1 MiB in hex. The node itself is answered with
	/// it. An endpoint whose responses are limited to 1 MiB answers as the server does for a
	/// response that is too big. That it never reads the transaction shows that the handler
	/// knows the limit of its endpoint.
	#[tokio::test]
	async fn pending_extrinsics_beyond_the_response_limit_of_an_endpoint_are_not_read() {
		let ready = TestUncheckedExtrinsic::new_bare(vec![0; 600_000]);
		let ready = OpaqueExtrinsic::try_from_encoded_extrinsic(&ready.encode()).unwrap();
		let inner = Arc::new(CountingPool {
			ready_bytes: ready.encoded_size(),
			ready: vec![ready.clone()],
			..CountingPool::new()
		});
		let budget = Arc::new(ValidationBudget::new(1, Duration::from_secs(60)));
		let rpc_pool = Arc::new(RpcTransactionPool::new(Arc::clone(&inner), budget));
		let module = submission_rpc_module(rpc_pool, Arc::new(TokioSpawner));

		let in_node: Vec<Bytes> =
			module.call("author_pendingExtrinsics", rpc_params![]).await.unwrap();
		assert_eq!(in_node, [Bytes(ready.encode())]);
		assert_eq!(inner.ready_yielded.swap(0, Ordering::SeqCst), 1);

		let server = serve(module).await;
		let url = format!("ws://{}", server.listen_addrs()[0]);
		let client = WsClientBuilder::default().build(&url).await.unwrap();
		let error = client
			.request::<Vec<Bytes>, _>("author_pendingExtrinsics", rpc_params![])
			.await
			.unwrap_err();
		assert!(
			matches!(&error, ClientError::Call(error) if error.code() == OVERSIZED_RESPONSE_CODE),
			"{error:?}"
		);
		assert_eq!(inner.ready_yielded.load(Ordering::SeqCst), 0);
	}

	#[derive(Clone)]
	struct CountingSpawner {
		live: Arc<AtomicUsize>,
	}

	impl CountingSpawner {
		fn new() -> (Self, Arc<AtomicUsize>) {
			let live = Arc::new(AtomicUsize::new(0));
			(Self { live: Arc::clone(&live) }, live)
		}
	}

	impl SpawnNamed for CountingSpawner {
		fn spawn(
			&self,
			_name: &'static str,
			_group: Option<&'static str>,
			future: BoxFuture<'static, ()>,
		) {
			struct DecrementOnDrop(Arc<AtomicUsize>);
			impl Drop for DecrementOnDrop {
				fn drop(&mut self) {
					self.0.fetch_sub(1, Ordering::SeqCst);
				}
			}

			self.live.fetch_add(1, Ordering::SeqCst);
			let guard = DecrementOnDrop(Arc::clone(&self.live));
			tokio::spawn(async move {
				let _guard = guard;
				future.await;
			});
		}

		fn spawn_blocking(
			&self,
			name: &'static str,
			group: Option<&'static str>,
			future: BoxFuture<'static, ()>,
		) {
			self.spawn(name, group, future);
		}
	}

	async fn wait_until(condition: impl Fn() -> bool, message: &str) {
		tokio::time::timeout(Duration::from_secs(5), async {
			while !condition() {
				tokio::time::sleep(Duration::from_millis(5)).await;
			}
		})
		.await
		.unwrap_or_else(|_| panic!("{message}"));
	}

	#[tokio::test]
	async fn broadcast_task_aborts_when_websocket_disconnects() {
		let client_mock = Arc::new(MockClient::default());
		let inner = Arc::new(CountingPool::new());
		let budget = Arc::new(ValidationBudget::new(16, Duration::from_secs(60)));
		let rpc_pool = Arc::new(RpcTransactionPool::new(Arc::clone(&inner), budget));
		let (spawner, live_tasks) = CountingSpawner::new();

		let mut module = RpcModule::new(());
		module
			.merge(
				RpcTransactionBroadcast::new(
					Arc::clone(&client_mock),
					rpc_pool,
					Arc::new(CallerSpawner(spawner)),
					16,
				)
				.into_rpc(),
			)
			.unwrap();
		let server = serve(module).await;
		let url = format!("ws://{}", server.listen_addrs()[0]);

		let ws_client = WsClientBuilder::default().build(&url).await.unwrap();
		let xt = Bytes::from(signed_opaque_xt(1).encode());
		let operation_id: Option<String> =
			ws_client.request("transaction_v1_broadcast", rpc_params![xt]).await.unwrap();
		assert!(operation_id.is_some());

		wait_until(|| inner.total_submissions() == 1, "broadcast submits the transaction").await;
		assert_eq!(live_tasks.load(Ordering::SeqCst), 1);
		assert_eq!(client_mock.active_import_sinks(), 1);

		drop(ws_client);

		wait_until(
			|| live_tasks.load(Ordering::SeqCst) == 0 && client_mock.active_import_sinks() == 0,
			"broadcast task and import stream must end when the websocket disconnects",
		)
		.await;
	}

	async fn post_http_broadcast(addr: std::net::SocketAddr, xt: Bytes) -> serde_json::Value {
		use std::io::{Read, Write};

		let xt_json = serde_json::to_string(&xt).unwrap();
		let body = format!(
			r#"{{"jsonrpc":"2.0","id":1,"method":"transaction_v1_broadcast","params":[{xt_json}]}}"#
		);
		let response = tokio::task::spawn_blocking(move || {
			let mut stream = std::net::TcpStream::connect(addr).unwrap();
			write!(
				stream,
				"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n\
				 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
				body.len()
			)
			.unwrap();
			let mut response = String::new();
			stream.read_to_string(&mut response).unwrap();
			response
		})
		.await
		.unwrap();
		assert!(response.contains("200 OK"), "{response}");
		let (_, response_body) = response.split_once("\r\n\r\n").unwrap();
		let json_slice =
			&response_body[response_body.find('{').unwrap()..=response_body.rfind('}').unwrap()];
		serde_json::from_str(json_slice).unwrap()
	}

	#[tokio::test]
	async fn broadcast_task_does_not_outlive_http_request() {
		let client_mock = Arc::new(MockClient::default());
		let inner = Arc::new(CountingPool::new());
		let budget = Arc::new(ValidationBudget::new(16, Duration::from_secs(60)));
		let rpc_pool = Arc::new(RpcTransactionPool::new(Arc::clone(&inner), budget));
		let (spawner, live_tasks) = CountingSpawner::new();

		let mut module = RpcModule::new(());
		module
			.merge(
				RpcTransactionBroadcast::new(
					Arc::clone(&client_mock),
					rpc_pool,
					Arc::new(CallerSpawner(spawner)),
					16,
				)
				.into_rpc(),
			)
			.unwrap();
		let server = serve(module).await;
		let json = post_http_broadcast(
			server.listen_addrs()[0],
			Bytes::from(signed_opaque_xt(2).encode()),
		)
		.await;
		assert!(json["result"].is_string(), "HTTP broadcast must return an operation id: {json}");
		assert_eq!(
			inner.total_submissions(),
			1,
			"HTTP broadcast must actually submit a valid transaction to the pool"
		);
		assert_eq!(live_tasks.load(Ordering::SeqCst), 0);
		assert_eq!(client_mock.active_import_sinks(), 0);

		client_mock.notify_new_best(2);
		tokio::time::sleep(Duration::from_millis(50)).await;
		assert_eq!(
			inner.total_submissions(),
			1,
			"HTTP broadcast must not retry after the HTTP response completes"
		);
	}

	#[tokio::test]
	async fn http_broadcast_returns_operation_id_on_pool_rejection_with_capacity() {
		let rejections: [fn() -> PoolError; 2] = [
			|| PoolError::AlreadyImported(Box::new(H256::zero())),
			|| {
				PoolError::InvalidTransaction(
					sp_runtime::transaction_validity::InvalidTransaction::Stale,
				)
			},
		];

		for (idx, make_err) in rejections.into_iter().enumerate() {
			let client_mock = Arc::new(MockClient::default());
			let inner =
				Arc::new(CountingPool { fail_submission: Some(make_err), ..CountingPool::new() });
			let budget = Arc::new(ValidationBudget::new(16, Duration::from_secs(60)));
			let rpc_pool = Arc::new(RpcTransactionPool::new(Arc::clone(&inner), budget));
			let (spawner, live_tasks) = CountingSpawner::new();

			let mut module = RpcModule::new(());
			module
				.merge(
					RpcTransactionBroadcast::new(
						Arc::clone(&client_mock),
						rpc_pool,
						Arc::new(CallerSpawner(spawner)),
						16,
					)
					.into_rpc(),
				)
				.unwrap();
			let server = serve(module).await;
			let json = post_http_broadcast(
				server.listen_addrs()[0],
				Bytes::from(signed_opaque_xt(10 + idx as u8).encode()),
			)
			.await;
			assert!(
				json["result"].is_string(),
				"HTTP broadcast pool rejection with capacity must return an opaque id, not null: {json}"
			);
			assert_eq!(inner.total_submissions(), 1);
			assert_eq!(live_tasks.load(Ordering::SeqCst), 0);
			assert_eq!(client_mock.active_import_sinks(), 0);
		}
	}

	#[tokio::test]
	async fn http_broadcast_not_starved_by_full_websocket_global_slots() {
		let client_mock = Arc::new(MockClient::default());
		let inner = Arc::new(CountingPool::new());
		let budget = Arc::new(ValidationBudget::new(16, Duration::from_secs(60)));
		let rpc_pool = Arc::new(RpcTransactionPool::new(Arc::clone(&inner), budget));
		let (spawner, live_tasks) = CountingSpawner::new();

		let mut module = RpcModule::new(());
		module
			.merge(
				RpcTransactionBroadcast::new(
					Arc::clone(&client_mock),
					rpc_pool,
					Arc::new(CallerSpawner(spawner)),
					4,
				)
				.with_max_total_transactions(2)
				.into_rpc(),
			)
			.unwrap();
		let server = serve(module).await;
		let addr = server.listen_addrs()[0];
		let url = format!("ws://{addr}");

		// Fill all global WebSocket broadcast slots.
		let ws_client = WsClientBuilder::default().build(&url).await.unwrap();
		for tag in [1u8, 2] {
			let xt = Bytes::from(signed_opaque_xt(tag).encode());
			let id: Option<String> =
				ws_client.request("transaction_v1_broadcast", rpc_params![xt]).await.unwrap();
			assert!(id.is_some());
		}
		wait_until(|| inner.total_submissions() == 2, "WS broadcasts fill global slots").await;
		assert_eq!(live_tasks.load(Ordering::SeqCst), 2);

		// Inline HTTP submission must still succeed without being starved by WS slots.
		let json = post_http_broadcast(addr, Bytes::from(signed_opaque_xt(3).encode())).await;
		assert!(
			json["result"].is_string(),
			"HTTP broadcast must not be starved by full WS global slots: {json}"
		);
		assert_eq!(inner.total_submissions(), 3);
		assert_eq!(live_tasks.load(Ordering::SeqCst), 2);
	}

	#[tokio::test]
	async fn broadcast_enforces_global_limit_and_releases_on_disconnect() {
		let client_mock = Arc::new(MockClient::default());
		let inner = Arc::new(CountingPool::new());
		let budget = Arc::new(ValidationBudget::new(16, Duration::from_secs(60)));
		let rpc_pool = Arc::new(RpcTransactionPool::new(Arc::clone(&inner), budget));
		let (spawner, live_tasks) = CountingSpawner::new();

		let mut module = RpcModule::new(());
		module
			.merge(
				RpcTransactionBroadcast::new(
					Arc::clone(&client_mock),
					rpc_pool,
					Arc::new(CallerSpawner(spawner)),
					4,
				)
				.with_max_total_transactions(2)
				.into_rpc(),
			)
			.unwrap();
		let server = serve(module).await;
		let url = format!("ws://{}", server.listen_addrs()[0]);

		let client_a = WsClientBuilder::default().build(&url).await.unwrap();
		let client_b = WsClientBuilder::default().build(&url).await.unwrap();

		for tag in [1u8, 2] {
			let xt = Bytes::from(signed_opaque_xt(tag).encode());
			let id: Option<String> =
				client_a.request("transaction_v1_broadcast", rpc_params![xt]).await.unwrap();
			assert!(id.is_some());
		}

		// Second connection is rejected once the global cap is full.
		let xt3 = Bytes::from(signed_opaque_xt(3).encode());
		let rejected: Option<String> = client_b
			.request("transaction_v1_broadcast", rpc_params![xt3.clone()])
			.await
			.unwrap();
		assert!(rejected.is_none());

		drop(client_a);
		wait_until(
			|| live_tasks.load(Ordering::SeqCst) == 0,
			"closing client_a frees the global broadcast slots",
		)
		.await;

		let accepted: Option<String> =
			client_b.request("transaction_v1_broadcast", rpc_params![xt3]).await.unwrap();
		assert!(accepted.is_some());
	}

	#[tokio::test]
	async fn broadcast_stops_on_temporarily_banned_without_retrying_new_best_blocks() {
		let client_mock = Arc::new(MockClient::default());
		let inner = Arc::new(CountingPool {
			fail_submission: Some(|| PoolError::TemporarilyBanned),
			..CountingPool::new()
		});
		let budget = Arc::new(ValidationBudget::new(16, Duration::from_secs(60)));
		let rpc_pool = Arc::new(RpcTransactionPool::new(Arc::clone(&inner), budget));
		let (spawner, live_tasks) = CountingSpawner::new();

		let mut module = RpcModule::new(());
		module
			.merge(
				RpcTransactionBroadcast::new(
					Arc::clone(&client_mock),
					rpc_pool,
					Arc::new(CallerSpawner(spawner)),
					16,
				)
				.into_rpc(),
			)
			.unwrap();
		let server = serve(module).await;
		let url = format!("ws://{}", server.listen_addrs()[0]);

		let ws_client = WsClientBuilder::default().build(&url).await.unwrap();
		let xt = Bytes::from(signed_opaque_xt(4).encode());
		let id: Option<String> =
			ws_client.request("transaction_v1_broadcast", rpc_params![xt]).await.unwrap();
		assert!(id.is_some());

		wait_until(
			|| {
				inner.total_submissions() == 1 &&
					live_tasks.load(Ordering::SeqCst) == 0 &&
					client_mock.active_import_sinks() == 0
			},
			"banned transaction broadcast must exit after the first rejection",
		)
		.await;

		for block_number in 2..=4 {
			client_mock.notify_new_best(block_number);
		}
		tokio::time::sleep(Duration::from_millis(50)).await;
		assert_eq!(inner.total_submissions(), 1);
	}

	#[tokio::test]
	async fn submit_and_watch_exits_on_disconnect_while_submission_is_pending() {
		let client_mock = Arc::new(MockClient::default());
		let (pool, entered, _release) = CountingPool::with_gate();
		let inner = Arc::new(pool);
		let budget = Arc::new(ValidationBudget::new(16, Duration::from_secs(60)));
		let rpc_pool = Arc::new(RpcTransactionPool::new(Arc::clone(&inner), budget));
		let (spawner, live_tasks) = CountingSpawner::new();

		let mut module = RpcModule::new(());
		module
			.merge(
				RpcTransaction::new(
					Arc::clone(&client_mock),
					rpc_pool,
					Arc::new(CallerSpawner(spawner)),
					None,
				)
				.into_rpc(),
			)
			.unwrap();
		let server = serve(module).await;
		let url = format!("ws://{}", server.listen_addrs()[0]);

		let ws_client = WsClientBuilder::default().build(&url).await.unwrap();
		let xt = Bytes::from(signed_opaque_xt(5).encode());
		let sub = ws_client
			.subscribe::<serde_json::Value, _>(
				"transactionWatch_v1_submitAndWatch",
				rpc_params![xt],
				"transactionWatch_v1_unwatch",
			)
			.await
			.unwrap();

		entered.notified().await;
		assert_eq!(live_tasks.load(Ordering::SeqCst), 1);

		drop(sub);
		drop(ws_client);

		wait_until(
			|| live_tasks.load(Ordering::SeqCst) == 0,
			"transactionWatch_v1_submitAndWatch must exit on disconnect while submit is pending",
		)
		.await;
	}

	#[tokio::test]
	async fn legacy_author_watch_exits_on_disconnect_while_submission_is_pending() {
		let client_mock = Arc::new(MockClient::default());
		let (pool, entered, _release) = CountingPool::with_gate();
		let inner = Arc::new(pool);
		let budget = Arc::new(ValidationBudget::new(16, Duration::from_secs(60)));
		let rpc_pool = Arc::new(RpcTransactionPool::new(Arc::clone(&inner), budget));
		let (spawner, live_tasks) = CountingSpawner::new();
		let executor: sc_rpc::SubscriptionTaskExecutor = Arc::new(CallerSpawner(spawner));
		let keystore = Arc::new(LocalKeystore::in_memory());

		let mut author = Author::new(
			Arc::clone(&client_mock),
			Arc::clone(&rpc_pool),
			keystore,
			Arc::clone(&executor),
		)
		.into_rpc();
		bound_watch_extrinsic(&mut author, Arc::clone(&client_mock), rpc_pool, executor).unwrap();
		let mut module = RpcModule::new(());
		module.merge(author).unwrap();
		let server = serve(module).await;
		let url = format!("ws://{}", server.listen_addrs()[0]);

		let ws_client = WsClientBuilder::default().build(&url).await.unwrap();
		let xt = Bytes::from(signed_opaque_xt(6).encode());
		let client_task = tokio::spawn(async move {
			let _ = ws_client
				.subscribe::<serde_json::Value, _>(
					"author_submitAndWatchExtrinsic",
					rpc_params![xt],
					"author_unwatchExtrinsic",
				)
				.await;
			drop(ws_client);
		});

		entered.notified().await;
		assert_eq!(live_tasks.load(Ordering::SeqCst), 1);

		client_task.abort();
		let _ = client_task.await;

		wait_until(
			|| live_tasks.load(Ordering::SeqCst) == 0,
			"author_submitAndWatchExtrinsic must exit on disconnect while submit is pending",
		)
		.await;
	}

	#[tokio::test]
	async fn legacy_author_watch_accepts_named_bytes_parameter() {
		let client_mock = Arc::new(MockClient::default());
		let inner = Arc::new(CountingPool::new());
		let budget = Arc::new(ValidationBudget::new(16, Duration::from_secs(60)));
		let rpc_pool = Arc::new(RpcTransactionPool::new(Arc::clone(&inner), budget));
		let (spawner, _live_tasks) = CountingSpawner::new();
		let executor: sc_rpc::SubscriptionTaskExecutor = Arc::new(CallerSpawner(spawner));
		let keystore = Arc::new(LocalKeystore::in_memory());

		let mut author = Author::new(
			Arc::clone(&client_mock),
			Arc::clone(&rpc_pool),
			keystore,
			Arc::clone(&executor),
		)
		.into_rpc();
		bound_watch_extrinsic(&mut author, Arc::clone(&client_mock), rpc_pool, executor).unwrap();
		let mut module = RpcModule::new(());
		module.merge(author).unwrap();
		let server = serve(module).await;
		let url = format!("ws://{}", server.listen_addrs()[0]);

		let ws_client = WsClientBuilder::default().build(&url).await.unwrap();
		let mut params = jsonrpsee::core::params::ObjectParams::new();
		params.insert("bytes", Bytes::from(signed_opaque_xt(7).encode())).unwrap();
		let mut sub = ws_client
			.subscribe::<TransactionStatus<H256, H256>, _>(
				"author_submitAndWatchExtrinsic",
				params,
				"author_unwatchExtrinsic",
			)
			.await
			.unwrap();

		assert_eq!(sub.next().await.unwrap().unwrap(), TransactionStatus::Ready);
		assert_eq!(inner.total_submissions(), 1);
	}
}
