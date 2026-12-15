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

//! Shared verification-work budget for unsigned (bare) extrinsics submitted via RPC.
//!
//! Unsigned wormhole exit proofs run the full Plonky2 ZK verification (~15–21 ms in Wasm) at pool
//! admission (`validate_unsigned`). On the P2P gossip path, unverifiable proofs are stopped by the
//! `UNVERIFIABLE_PROOF` peer-reputation penalty (ban on the third failure). RPC submission methods
//! (`transaction_v1_broadcast`, `transactionWatch_v1_submitAndWatch`, `author_submitExtrinsic`,
//! `author_submitAndWatchExtrinsic`) bypass `TransactionPoolAdapter::import`, so they have no peer
//! identity to penalise, and mutated public-input variants evade the pool's tx-hash ban.
//!
//! Wrapping the RPC-facing [`TransactionPool`] in [`RpcTransactionPool`] enforces a shared
//! concurrency and token-bucket rate budget on bare (unsigned) extrinsics **before** they reach
//! the pool's two shared validation workers, while leaving signed transactions and P2P gossip
//! completely unthrottled.

use async_trait::async_trait;
use codec::{Compact, Decode, Encode, Output};
use parking_lot::Mutex;
use sc_transaction_pool_api::{
	error::Error as PoolError, ImportNotificationStream, PoolStatus, ReadyTransactions,
	TransactionFor, TransactionPool, TransactionSource, TransactionStatusStreamFor, TxHash,
	TxInvalidityReportMap,
};
use sp_runtime::traits::Block as BlockT;
use std::{
	collections::HashMap,
	pin::Pin,
	sync::Arc,
	time::{Duration, Instant},
};

/// Maximum number of bare (unsigned) RPC extrinsic validations permitted in flight at once.
///
/// The transaction pool runs two shared validation worker tasks (`transaction-pool-task-0` and
/// `transaction-pool-task-1`), so capping RPC bare-extrinsic validation concurrency to 1 guarantees
/// that at least one validation worker always remains free for signed transactions and P2P gossip.
pub const DEFAULT_MAX_CONCURRENT_UNSIGNED_RPC_VALIDATIONS: usize = 1;

/// Burst capacity (tokens) for bare (unsigned) RPC extrinsic validations.
///
/// Each private-batch proof settles up to 14 exits and each public-batch proof up to 742 exits,
/// so an 8-proof burst accommodates thousands of legitimate exits submitted back-to-back.
pub const DEFAULT_UNSIGNED_RPC_BURST: u32 = 8;

/// Refill interval per token for bare (unsigned) RPC extrinsic validations (4 validations/sec).
///
/// Even under a sustained public RPC flood of ~23 ms public-batch junk proofs, worst-case CPU
/// consumption on the targeted RPC node is bounded to ~92 ms/sec (<10% of one core), while still
/// permitting up to ~48 batch proofs per 12-second block for legitimate exit traffic.
pub const DEFAULT_UNSIGNED_RPC_REFILL_INTERVAL: Duration = Duration::from_millis(250);

struct BudgetState {
	in_flight: usize,
	available_tokens: u32,
	last_refill: Instant,
}

/// Shared concurrency + token-bucket budget for bare (unsigned) RPC submissions.
///
/// Permits are acquired synchronously (`try_acquire`) and fail fast when either the concurrency
/// slot is occupied or no tokens are available, avoiding unbounded task queuing under floods.
/// Dropping a permit releases the concurrency slot (cancellation-safe when an RPC caller aborts
/// or disconnects) without refunding the spent token, so abort-spam cannot bypass the rate limit.
pub struct RpcUnsignedSubmissionBudget {
	max_concurrent: usize,
	burst: u32,
	refill_interval: Duration,
	state: Mutex<BudgetState>,
}

/// RAII concurrency guard returned by [`RpcUnsignedSubmissionBudget::try_acquire`].
pub struct UnsignedValidationPermit {
	budget: Arc<RpcUnsignedSubmissionBudget>,
}

impl Drop for UnsignedValidationPermit {
	fn drop(&mut self) {
		let mut state = self.budget.state.lock();
		state.in_flight = state.in_flight.saturating_sub(1);
	}
}

impl Default for RpcUnsignedSubmissionBudget {
	fn default() -> Self {
		Self::new(
			DEFAULT_MAX_CONCURRENT_UNSIGNED_RPC_VALIDATIONS,
			DEFAULT_UNSIGNED_RPC_BURST,
			DEFAULT_UNSIGNED_RPC_REFILL_INTERVAL,
		)
	}
}

impl RpcUnsignedSubmissionBudget {
	/// Create a budget with explicit concurrency, burst, and refill-interval parameters.
	pub fn new(max_concurrent: usize, burst: u32, refill_interval: Duration) -> Self {
		Self::new_at(max_concurrent, burst, refill_interval, Instant::now())
	}

	fn new_at(max_concurrent: usize, burst: u32, refill_interval: Duration, now: Instant) -> Self {
		Self {
			max_concurrent,
			burst,
			refill_interval,
			state: Mutex::new(BudgetState {
				in_flight: 0,
				available_tokens: burst,
				last_refill: now,
			}),
		}
	}

	/// Try to acquire one concurrency slot and spend one rate-limit token immediately.
	pub fn try_acquire(self: &Arc<Self>) -> Option<UnsignedValidationPermit> {
		self.try_acquire_at(Instant::now())
	}

	fn try_acquire_at(self: &Arc<Self>, now: Instant) -> Option<UnsignedValidationPermit> {
		let mut state = self.state.lock();
		self.refill_locked(&mut state, now);

		if state.in_flight >= self.max_concurrent || state.available_tokens == 0 {
			return None;
		}

		state.available_tokens -= 1;
		state.in_flight += 1;
		Some(UnsignedValidationPermit { budget: Arc::clone(self) })
	}

	fn refill_locked(&self, state: &mut BudgetState, now: Instant) {
		if self.refill_interval.is_zero() {
			state.available_tokens = self.burst;
			state.last_refill = now;
			return;
		}

		let elapsed = now.saturating_duration_since(state.last_refill);
		let interval_nanos = self.refill_interval.as_nanos();
		let gained = elapsed.as_nanos() / interval_nanos;
		if gained == 0 {
			return;
		}

		let gained_u32 = u32::try_from(gained).unwrap_or(u32::MAX);
		state.available_tokens = state.available_tokens.saturating_add(gained_u32).min(self.burst);

		if state.available_tokens >= self.burst {
			// Full bucket: reset the anchor to `now` so idle periods never bank past `burst`.
			state.last_refill = now;
		} else {
			// Advance only by the whole refill intervals consumed, preserving sub-interval credit.
			let consumed_nanos = gained.saturating_mul(interval_nanos);
			let secs = u64::try_from(consumed_nanos / 1_000_000_000).unwrap_or(u64::MAX);
			let subsec_nanos = (consumed_nanos % 1_000_000_000) as u32;
			state.last_refill =
				state.last_refill.checked_add(Duration::new(secs, subsec_nanos)).unwrap_or(now);
		}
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

/// RPC-facing [`TransactionPool`] wrapper that enforces [`RpcUnsignedSubmissionBudget`] on bare
/// (unsigned) extrinsics across every RPC submission entry point.
pub struct RpcTransactionPool<P> {
	inner: Arc<P>,
	unsigned_budget: Arc<RpcUnsignedSubmissionBudget>,
}

impl<P> RpcTransactionPool<P> {
	/// Wrap `inner` with a shared [`RpcUnsignedSubmissionBudget`].
	pub fn new(inner: Arc<P>, unsigned_budget: Arc<RpcUnsignedSubmissionBudget>) -> Self {
		Self { inner, unsigned_budget }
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
			return self.inner.submit_at(at, source, xts).await;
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
			let signed_results = self.inner.submit_at(at, source, signed_xts).await?;
			for (idx, res) in signed_indices.into_iter().zip(signed_results) {
				results[idx] = Some(res);
			}
		}

		for (idx, xt) in bare_entries {
			let Some(_permit) = self.unsigned_budget.try_acquire() else {
				results[idx] = Some(Err(PoolError::ImmediatelyDropped.into()));
				continue;
			};
			let res = self.inner.submit_one(at, source, xt).await;
			results[idx] = Some(res);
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
		let _permit = if is_bare_extrinsic(&xt) {
			Some(self.unsigned_budget.try_acquire().ok_or(PoolError::ImmediatelyDropped)?)
		} else {
			None
		};

		self.inner.submit_one(at, source, xt).await
	}

	async fn submit_and_watch(
		&self,
		at: <Self::Block as BlockT>::Hash,
		source: TransactionSource,
		xt: TransactionFor<Self>,
	) -> Result<Pin<Box<TransactionStatusStreamFor<Self>>>, Self::Error> {
		let _permit = if is_bare_extrinsic(&xt) {
			Some(self.unsigned_budget.try_acquire().ok_or(PoolError::ImmediatelyDropped)?)
		} else {
			None
		};

		// `_permit` is held only through submission/validation and released before returning
		// the long-lived status watcher stream.
		self.inner.submit_and_watch(at, source, xt).await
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

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
	use super::*;
	use futures::{channel::mpsc, future::BoxFuture, stream};
	use jsonrpsee::{rpc_params, ConnectionId, RpcModule};
	use sc_client_api::{
		BlockImportNotification, BlockchainEvents, FinalityNotification, FinalityNotifications,
		ImportNotifications,
	};
	use sc_keystore::LocalKeystore;
	use sc_rpc::author::{Author, AuthorApiServer};
	use sc_rpc_spec_v2::transaction::{
		api::{TransactionApiServer, TransactionBroadcastApiServer},
		Transaction as RpcTransaction, TransactionBroadcast as RpcTransactionBroadcast,
		TransactionEvent,
	};
	use sc_transaction_pool_api::{InPoolTransaction, TransactionStatus};
	use sp_api::ProvideRuntimeApi;
	use sp_blockchain::{HeaderBackend, Info as BlockchainInfo};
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
		/// Optional gate to pause a submission while in flight (for concurrency testing).
		entered: Arc<Notify>,
		release: Option<Arc<Notify>>,
	}

	impl CountingPool {
		fn new() -> Self {
			Self {
				submit_one_calls: AtomicUsize::new(0),
				submit_and_watch_calls: AtomicUsize::new(0),
				submit_at_calls: AtomicUsize::new(0),
				entered: Arc::new(Notify::new()),
				release: None,
			}
		}

		fn with_gate() -> (Self, Arc<Notify>, Arc<Notify>) {
			let entered = Arc::new(Notify::new());
			let release = Arc::new(Notify::new());
			let pool = Self {
				submit_one_calls: AtomicUsize::new(0),
				submit_and_watch_calls: AtomicUsize::new(0),
				submit_at_calls: AtomicUsize::new(0),
				entered: Arc::clone(&entered),
				release: Some(Arc::clone(&release)),
			};
			(pool, entered, release)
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
			Ok(xts.iter().map(|xt| Ok(BlakeTwo256::hash_of(xt))).collect())
		}

		async fn submit_one(
			&self,
			_at: H256,
			_source: TransactionSource,
			xt: OpaqueExtrinsic,
		) -> Result<H256, PoolError> {
			self.submit_one_calls.fetch_add(1, Ordering::SeqCst);
			if let Some(release) = &self.release {
				self.entered.notify_one();
				release.notified().await;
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
			if let Some(release) = &self.release {
				self.entered.notify_one();
				release.notified().await;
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
			struct Empty;
			impl Iterator for Empty {
				type Item = Arc<DummyInPoolTx>;
				fn next(&mut self) -> Option<Self::Item> {
					None
				}
			}
			impl ReadyTransactions for Empty {
				fn report_invalid(&mut self, _tx: &Self::Item) {}
			}
			Box::new(Empty)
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
			PoolStatus { ready: 0, ready_bytes: 0, future: 0, future_bytes: 0 }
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
			std::mem::forget(tx);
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

	#[test]
	fn unsigned_budget_caps_burst_and_refills_over_time() {
		let t0 = Instant::now();
		let budget =
			Arc::new(RpcUnsignedSubmissionBudget::new_at(1, 3, Duration::from_millis(250), t0));

		// Initial burst of 3 succeeds sequentially.
		for _ in 0..3 {
			let permit = budget.try_acquire_at(t0).expect("within burst");
			drop(permit);
		}
		assert!(budget.try_acquire_at(t0).is_none(), "burst must be exhausted");

		// Not enough elapsed time for one refill interval.
		assert!(budget.try_acquire_at(t0 + Duration::from_millis(249)).is_none());

		// After one interval, exactly one token refills.
		let p = budget
			.try_acquire_at(t0 + Duration::from_millis(250))
			.expect("one token refilled");
		drop(p);
		assert!(budget.try_acquire_at(t0 + Duration::from_millis(250)).is_none());

		// Long idle period refills up to `burst` (3), never beyond it.
		let t_idle = t0 + Duration::from_secs(60);
		for _ in 0..3 {
			let permit = budget.try_acquire_at(t_idle).expect("refilled up to burst");
			drop(permit);
		}
		assert!(budget.try_acquire_at(t_idle).is_none(), "must not accumulate beyond burst");
	}

	#[test]
	fn unsigned_budget_enforces_concurrency_and_never_refunds_spent_tokens() {
		let t0 = Instant::now();
		let budget =
			Arc::new(RpcUnsignedSubmissionBudget::new_at(1, 2, Duration::from_secs(10), t0));

		let first = budget.try_acquire_at(t0).expect("first slot acquired");
		assert!(
			budget.try_acquire_at(t0).is_none(),
			"second concurrent submission must be rejected even with tokens remaining"
		);

		// Dropping (completion or cancellation/abort) frees concurrency, NOT the spent token.
		drop(first);
		let second = budget.try_acquire_at(t0).expect("second token available after drop");
		drop(second);
		assert!(budget.try_acquire_at(t0).is_none(), "abort/drop must never refund spent tokens");
	}

	#[tokio::test]
	async fn rpc_pool_bounds_bare_extrinsics_without_throttling_signed() {
		let (inner, entered, release) = CountingPool::with_gate();
		let inner = Arc::new(inner);
		let budget = Arc::new(RpcUnsignedSubmissionBudget::new(1, 2, Duration::from_secs(60)));
		let rpc_pool = Arc::new(RpcTransactionPool::new(Arc::clone(&inner), budget));

		// Start one bare submission and hold it in flight.
		let pool_bg = Arc::clone(&rpc_pool);
		let in_flight = tokio::spawn(async move {
			pool_bg
				.submit_one(H256::zero(), TransactionSource::External, bare_opaque_xt(1))
				.await
		});
		entered.notified().await;

		// A second concurrent bare submission fails fast before hitting the inner pool.
		let err = rpc_pool
			.submit_one(H256::zero(), TransactionSource::External, bare_opaque_xt(2))
			.await
			.expect_err("concurrent bare submission must be rejected");
		assert!(matches!(err, PoolError::ImmediatelyDropped));
		assert_eq!(inner.submit_one_calls.load(Ordering::SeqCst), 1);

		// Signed submissions bypass the unsigned budget even while a bare validation is in flight.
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

		// Release the first bare submission; 1 token remains in the burst.
		release.notify_one();
		in_flight.await.unwrap().expect("first bare submission succeeded");

		// A mixed batch lets signed entries through and enforces the remaining bare token in order.
		let inner_no_gate = Arc::new(CountingPool::new());
		let budget2 = Arc::new(RpcUnsignedSubmissionBudget::new(1, 1, Duration::from_secs(60)));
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

		// Holding an active `submit_and_watch` status stream must not hold the concurrency slot.
		let inner_watch = Arc::new(CountingPool::new());
		let budget_watch =
			Arc::new(RpcUnsignedSubmissionBudget::new(1, 2, Duration::from_secs(60)));
		let rpc_pool_watch = RpcTransactionPool::new(Arc::clone(&inner_watch), budget_watch);
		let _open_stream = rpc_pool_watch
			.submit_and_watch(H256::zero(), TransactionSource::External, bare_opaque_xt(5))
			.await
			.expect("first watched bare submission succeeds");
		let _second_stream = rpc_pool_watch
			.submit_and_watch(H256::zero(), TransactionSource::External, bare_opaque_xt(6))
			.await
			.expect("concurrency slot must be released once validation finishes");
		assert_eq!(inner_watch.submit_and_watch_calls.load(Ordering::SeqCst), 2);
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
		let budget = Arc::new(RpcUnsignedSubmissionBudget::new(1, 1, Duration::from_secs(60)));
		let rpc_pool = Arc::new(RpcTransactionPool::new(Arc::clone(&inner), budget));

		let client = Arc::new(MockClient::default());
		let spawner: Arc<dyn SpawnNamed> = Arc::new(TokioSpawner);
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
		module
			.merge(
				Author::new(Arc::clone(&client), Arc::clone(&rpc_pool), keystore, spawner)
					.into_rpc(),
			)
			.unwrap();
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
}
