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

//! End-to-end scenarios for the pool tests.

use super::mock_api::{signed_xt, xt, Extrinsic, MockChainApi, TestBlock, INVALID_CALL_THRESHOLD};
use crate::{api::rpc_submission, ValidationBudget};
use futures::{Future, Stream, StreamExt};
use sc_transaction_pool_api::{
	ChainEvent, InPoolTransaction, MaintainedTransactionPool, TransactionSource, TransactionStatus,
	TransactionStatusStreamFor,
};
use sp_core::H256;
use std::{pin::Pin, sync::Arc, time::Duration};

/// A pool implementation driven by [`MockChainApi`].
pub(crate) trait TestPool:
	MaintainedTransactionPool<Block = TestBlock, Hash = H256>
{
}

impl<P: MaintainedTransactionPool<Block = TestBlock, Hash = H256>> TestPool for P {}

type Watcher<P> = Pin<Box<TransactionStatusStreamFor<P>>>;

type Status = TransactionStatus<H256, H256>;

const GENESIS: H256 = H256::zero();

fn new_best_block(hash: H256) -> ChainEvent<TestBlock> {
	ChainEvent::NewBestBlock { hash, tree_route: None }
}

fn finalized(hash: H256) -> ChainEvent<TestBlock> {
	ChainEvent::Finalized { hash, tree_route: Arc::from(vec![]) }
}

async fn next_event(watcher: &mut (impl Stream<Item = Status> + Unpin)) -> Option<Status> {
	tokio::time::timeout(Duration::from_secs(10), watcher.next())
		.await
		.expect("watcher must emit an event")
}

async fn wait_for(condition: impl Fn() -> bool) {
	tokio::time::timeout(Duration::from_secs(10), async {
		while !condition() {
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
	})
	.await
	.expect("the condition must come to hold")
}

/// Polls `maintenance`, which a held validation keeps from finishing, until background
/// revalidation has had the time to end a batch or to run another.
async fn overlap_revalidation(maintenance: &mut (impl Future<Output = ()> + Unpin)) {
	// Nothing reports a batch that changes nothing, so this is several times the interval of
	// background revalidation.
	let held = tokio::time::timeout(Duration::from_secs(1), maintenance).await;
	assert!(held.is_err(), "the maintenance must wait for the held validation");
}

async fn remaining_events(watcher: impl Stream<Item = Status>) -> Vec<Status> {
	tokio::time::timeout(Duration::from_secs(10), watcher.collect())
		.await
		.expect("watcher must terminate")
}

/// Submits a watched transaction at genesis and consumes its `Ready` event.
async fn watch<P: TestPool>(pool: &P, xt: Extrinsic) -> Watcher<P> {
	let mut watcher = pool
		.submit_and_watch(GENESIS, TransactionSource::External, xt)
		.await
		.expect("submit_and_watch succeeds");
	assert_eq!(next_event(&mut watcher).await, Some(TransactionStatus::Ready));
	watcher
}

/// A watched transaction pruned by a block holding a different transaction with the same tag was
/// never included: it must not be reported `InBlock` and ends with `Invalid` instead of staying at
/// `Ready`.
pub(crate) async fn replaced_transaction_ends_invalid<P: TestPool>(pool: &P, api: &MockChainApi) {
	let block = H256::from_low_u64_be(1);
	let replaced = signed_xt(1, 1);
	api.add_block(block, GENESIS, vec![signed_xt(1, 2)]);

	let watcher = watch(pool, replaced).await;

	pool.maintain(new_best_block(block)).await;

	assert_eq!(remaining_events(watcher).await, vec![TransactionStatus::Invalid]);
}

/// Whichever way a transaction is submitted, its validation takes a turn of the budget that the
/// submission was admitted to, and spends of it only if it fails.
pub(crate) async fn admitted_submissions_are_validated_within_their_budget<P: TestPool>(
	pool: &P,
	api: &MockChainApi,
) {
	let budget = Arc::new(ValidationBudget::new(3, Duration::from_secs(3600)));
	let source = TransactionSource::External;

	for (first, valid) in [(1, true), (INVALID_CALL_THRESHOLD, false)] {
		let submitted = budget
			.admit(None, pool.submit_one(GENESIS, source, xt(first)))
			.expect("within the burst")
			.await;
		assert_eq!(submitted.is_ok(), valid);
		let submitted = budget
			.admit(None, pool.submit_at(GENESIS, source, vec![xt(first + 1)]))
			.expect("within the burst")
			.await
			.expect("submit_at succeeds");
		assert_eq!(submitted[0].is_ok(), valid);
		let submitted = budget
			.admit(None, pool.submit_and_watch(GENESIS, source, xt(first + 2)))
			.expect("within the burst")
			.await;
		assert_eq!(submitted.is_ok(), valid);
	}
	assert_eq!(api.budgeted_validation_count(), 6);
	assert!(
		budget.admit(None, pool.submit_one(GENESIS, source, xt(4))).is_none(),
		"the three failed validations are spent"
	);

	pool.submit_one(GENESIS, source, xt(4)).await.expect("submit_one succeeds");
	assert_eq!(api.budgeted_validation_count(), 6);
	assert_eq!(api.validation_count(), 7);
}

/// Whichever way a transaction is submitted, the pool validates it as an RPC submission exactly
/// when it is one.
pub(crate) async fn only_rpc_submissions_are_validated_as_such<P: TestPool>(
	pool: &P,
	api: &MockChainApi,
) {
	let source = TransactionSource::External;
	let submit_with_each_method = |first: u64| async move {
		assert!(pool.submit_one(GENESIS, source, xt(first)).await.is_ok());
		assert!(pool.submit_at(GENESIS, source, vec![xt(first + 1)]).await.is_ok());
		assert!(pool.submit_and_watch(GENESIS, source, xt(first + 2)).await.is_ok());
	};

	submit_with_each_method(1).await;
	let other_validations = api.validation_count();
	assert_eq!(api.rpc_validation_count(), 0);

	rpc_submission(submit_with_each_method(4)).await;
	assert_ne!(api.rpc_validation_count(), 0);
	assert_eq!(api.rpc_validation_count(), api.validation_count() - other_validations);
}

/// Transactions from retracted blocks are resubmitted in execution order (common ancestor towards
/// the old tip), so equal-priority transactions keep their on-chain order.
pub(crate) async fn retracted_transactions_keep_execution_order<P: TestPool>(
	pool: &P,
	api: &MockChainApi,
) {
	let (txs, old_tip, new_tip) = api.reorg(4, 4);

	pool.maintain(new_best_block(old_tip)).await;
	pool.maintain(new_best_block(new_tip)).await;

	let ready: Vec<_> = pool.ready_at(new_tip).await.map(|tx| *tx.hash()).collect();
	assert_eq!(ready, txs.iter().map(|tx| pool.hash_of(tx)).collect::<Vec<_>>());
}

/// A reorg whose route is too long to be enacted still reports the retracted blocks to watchers
/// and resubmits their transactions in execution order, ready at the new tip.
pub(crate) async fn skipped_reorg_resubmits_retracted_transactions<P: TestPool>(
	pool: &P,
	api: &MockChainApi,
) {
	let (txs, old_tip, new_tip) = api.reorg(10, 11);
	let first_retracted = H256::from_low_u64_be(1);
	let mut watcher = watch(pool, txs[0].clone()).await;

	pool.maintain(new_best_block(old_tip)).await;
	pool.maintain(new_best_block(new_tip)).await;

	for status in [
		TransactionStatus::InBlock((first_retracted, 0)),
		TransactionStatus::Retracted(first_retracted),
		TransactionStatus::Ready,
	] {
		assert_eq!(next_event(&mut watcher).await, Some(status));
	}
	let ready: Vec<_> = tokio::time::timeout(Duration::from_secs(10), pool.ready_at(new_tip))
		.await
		.expect("the new tip must be processed")
		.map(|tx| *tx.hash())
		.collect();
	assert_eq!(ready, txs.iter().map(|tx| pool.hash_of(tx)).collect::<Vec<_>>());
}

/// A reorg validates and resubmits no more retracted transactions than the `capacity` of the
/// pool's ready queue, taking them in execution order, and reports the rest as dropped.
pub(crate) async fn reorg_resubmits_within_pool_capacity<P: TestPool>(
	pool: &P,
	api: &MockChainApi,
	capacity: usize,
) {
	let (txs, old_tip, new_tip) = api.reorg(10, 11);
	let admitted: Vec<_> = txs[..capacity].iter().map(|tx| pool.hash_of(tx)).collect();
	let first_block = H256::from_low_u64_be(1);
	let excluded_block = H256::from_low_u64_be(capacity as u64 + 1);
	let mut resubmitted = watch(pool, txs[0].clone()).await;
	let excluded = watch(pool, txs[capacity].clone()).await;

	pool.maintain(new_best_block(old_tip)).await;
	let validations = api.validation_count();
	let maintained = api.maintained_validation_count();
	pool.maintain(new_best_block(new_tip)).await;

	assert_eq!(api.validation_count() - validations, capacity);
	assert_eq!(api.maintained_validation_count() - maintained, capacity);
	assert_eq!(pool.ready().map(|tx| *tx.hash()).collect::<Vec<_>>(), admitted);
	for status in [
		TransactionStatus::InBlock((first_block, 0)),
		TransactionStatus::Retracted(first_block),
		TransactionStatus::Ready,
	] {
		assert_eq!(next_event(&mut resubmitted).await, Some(status));
	}
	assert_eq!(
		remaining_events(excluded).await,
		vec![
			TransactionStatus::InBlock((excluded_block, 0)),
			TransactionStatus::Retracted(excluded_block),
			TransactionStatus::Dropped,
		]
	);
}

/// A retracted transaction that the pool has no capacity to resubmit is not reported as
/// dropped if the new fork includes it: its watcher goes on to see it finalized there.
pub(crate) async fn reorg_beyond_pool_capacity_keeps_reincluded_transaction<P: TestPool>(
	pool: &P,
	api: &MockChainApi,
	capacity: usize,
) {
	let (txs, old_tip, _) = api.reorg(capacity as u64 + 2, 0);
	let reincluded = txs[capacity + 1].clone();
	let new_tip = H256::from_low_u64_be(capacity as u64 + 3);
	api.add_block(new_tip, GENESIS, vec![reincluded.clone()]);
	let watcher = watch(pool, reincluded).await;

	for block in [old_tip, new_tip] {
		pool.maintain(new_best_block(block)).await;
	}
	pool.maintain(finalized(new_tip)).await;

	assert_eq!(
		remaining_events(watcher).await,
		vec![
			TransactionStatus::InBlock((old_tip, 0)),
			TransactionStatus::Retracted(old_tip),
			TransactionStatus::InBlock((new_tip, 0)),
			TransactionStatus::Finalized((new_tip, 0)),
		]
	);
}

/// A skipped reorg whose new fork also includes a transaction ends that transaction's watch as
/// dropped, whether the old fork included it or the pool still held it: the pool has not looked
/// for it in the new fork, so it neither leaves the watcher waiting nor calls it invalid.
pub(crate) async fn skipped_reorg_drops_transactions_of_new_fork<P: TestPool>(
	pool: &P,
	api: &MockChainApi,
) {
	let (txs, old_tip, _) = api.reorg(10, 0);
	let (retracted, pooled) = (txs[0].clone(), xt(11));
	let first_retracted = H256::from_low_u64_be(1);
	let new_tip = (11..=21).map(H256::from_low_u64_be).fold(GENESIS, |parent, block| {
		let body = if parent == GENESIS { vec![retracted.clone(), pooled.clone()] } else { vec![] };
		api.add_block(block, parent, body);
		block
	});
	let retracted_watcher = watch(pool, retracted).await;
	let pooled_watcher = watch(pool, pooled).await;

	pool.maintain(new_best_block(old_tip)).await;
	pool.maintain(new_best_block(new_tip)).await;

	assert_eq!(
		remaining_events(retracted_watcher).await,
		vec![
			TransactionStatus::InBlock((first_retracted, 0)),
			TransactionStatus::Retracted(first_retracted),
			TransactionStatus::Dropped,
		]
	);
	assert_eq!(remaining_events(pooled_watcher).await, vec![TransactionStatus::Dropped]);
}

/// A best block more than the maintenance skip threshold above the last one is not pruned, so
/// the pool cannot tell that one of the blocks up to it includes a transaction: it drops the
/// transaction, without banning it, instead of reporting it as invalid, and keeps the ones
/// that are still valid. It validates them ahead of submissions, and only at the tip of the
/// best chain.
pub(crate) async fn best_block_jump_drops_included_transaction<P: TestPool>(
	pool: &P,
	api: &MockChainApi,
) {
	let (included, pending) = (xt(1), xt(2));
	let (followed, tip) = (H256::from_low_u64_be(21), H256::from_low_u64_be(22));
	(1..=22).map(H256::from_low_u64_be).fold(GENESIS, |parent, block| {
		api.add_block(
			block,
			parent,
			if parent == GENESIS { vec![included.clone()] } else { vec![] },
		);
		block
	});
	let included_watcher = watch(pool, included.clone()).await;
	let _pending_watcher = watch(pool, pending.clone()).await;

	let validations = api.validation_count();
	pool.maintain(new_best_block(followed)).await;
	assert_eq!(api.validation_count(), validations);

	pool.maintain(new_best_block(tip)).await;

	assert_eq!(api.maintained_validation_count(), 2);
	assert_eq!(remaining_events(included_watcher).await, vec![TransactionStatus::Dropped]);
	let ready: Vec<_> = pool.ready_at(tip).await.map(|tx| *tx.hash()).collect();
	assert_eq!(ready, vec![pool.hash_of(&pending)]);
	pool.submit_one(GENESIS, TransactionSource::External, included)
		.await
		.expect("the dropped transaction is not banned");
}

/// Best block notifications that finality has passed, however far behind it they are, leave the
/// pool at the finalized block, where block authoring still gets the ready transactions.
pub(crate) async fn best_blocks_behind_finalized_are_ignored<P: TestPool>(
	pool: &P,
	api: &MockChainApi,
) {
	let pending = xt(1);
	(1..=40).map(H256::from_low_u64_be).fold(GENESIS, |parent, block| {
		api.add_block(block, parent, vec![]);
		block
	});
	let _watcher = watch(pool, pending.clone()).await;
	let block = H256::from_low_u64_be;

	for event in [
		new_best_block(block(1)),
		finalized(block(20)),
		new_best_block(block(2)),
		finalized(block(40)),
		new_best_block(block(3)),
		new_best_block(block(4)),
	] {
		pool.maintain(event).await;
	}

	let ready: Vec<_> = pool
		.ready_at_with_timeout(block(40), Duration::from_millis(100))
		.await
		.map(|tx| *tx.hash())
		.collect();
	assert_eq!(ready, vec![pool.hash_of(&pending)]);
}

/// A retracted transaction that the pool resubmits and the new fork has made invalid, here by
/// including another transaction with its tag, ends its watch as dropped.
pub(crate) async fn retracted_transaction_failing_resubmission_is_dropped<P: TestPool>(
	pool: &P,
	api: &MockChainApi,
) {
	let (old_tip, new_tip) = (H256::from_low_u64_be(1), H256::from_low_u64_be(2));
	api.add_block(old_tip, GENESIS, vec![signed_xt(1, 1)]);
	api.add_block(new_tip, GENESIS, vec![signed_xt(1, 2)]);
	let watcher = watch(pool, signed_xt(1, 1)).await;

	pool.maintain(new_best_block(old_tip)).await;
	pool.maintain(new_best_block(new_tip)).await;

	assert_eq!(
		remaining_events(watcher).await,
		vec![
			TransactionStatus::InBlock((old_tip, 0)),
			TransactionStatus::Retracted(old_tip),
			TransactionStatus::Dropped,
		]
	);
}

/// A watched transaction that a block prunes without including it, and that the pool does not
/// take back for another reason than its validity, here the ban that a second submission of it
/// earned, ends its watch as dropped.
pub(crate) async fn banned_transaction_pruned_by_another_is_dropped<P: TestPool>(
	pool: &P,
	api: &MockChainApi,
) {
	let block = H256::from_low_u64_be(1);
	api.add_block(block, GENESIS, vec![signed_xt(1, 2)]);
	let watcher = watch(pool, signed_xt(1, 1)).await;
	pool.submit_one(GENESIS, TransactionSource::External, signed_xt(1, 1))
		.await
		.expect_err("the transaction is already in the pool");

	pool.maintain(new_best_block(block)).await;

	assert_eq!(remaining_events(watcher).await, vec![TransactionStatus::Dropped]);
}

/// A watched transaction whose validity the pool cannot tell when it resubmits it, whether a
/// block has pruned it without including it or the block that included it is retracted, ends
/// its watch as dropped: nothing has shown it to be invalid.
pub(crate) async fn resubmitted_transactions_of_unknown_validity_are_dropped<P: TestPool>(
	pool: &P,
	api: &MockChainApi,
) {
	let (old_tip, new_tip) = (H256::from_low_u64_be(1), H256::from_low_u64_be(2));
	let (retracted, pruned) = (xt(1), signed_xt(2, 1));
	api.add_block(old_tip, GENESIS, vec![retracted.clone()]);
	api.add_block(new_tip, GENESIS, vec![signed_xt(2, 2)]);
	api.make_validity_unknown_at(new_tip);
	let retracted_watcher = watch(pool, retracted).await;
	let pruned_watcher = watch(pool, pruned).await;

	pool.maintain(new_best_block(old_tip)).await;
	pool.maintain(new_best_block(new_tip)).await;

	assert_eq!(
		remaining_events(retracted_watcher).await,
		vec![
			TransactionStatus::InBlock((old_tip, 0)),
			TransactionStatus::Retracted(old_tip),
			TransactionStatus::Dropped,
		]
	);
	assert_eq!(remaining_events(pruned_watcher).await, vec![TransactionStatus::Dropped]);
}

/// Until the pool has finished maintaining a new best block, here one that is not above the last
/// one, as when a heavier fork takes over, block authoring on top of it gets no transactions,
/// since the block may include them, and has its report of invalid ones ignored.
pub(crate) async fn block_authoring_waits_for_maintenance<P: TestPool>(
	pool: &P,
	api: &MockChainApi,
) {
	let (old_tip, new_tip) = (H256::from_low_u64_be(2), H256::from_low_u64_be(1));
	let (included, pending) = (xt(1), xt(3));
	api.add_block(old_tip, GENESIS, vec![]);
	api.add_block(new_tip, GENESIS, vec![xt(2), included.clone()]);
	let watcher = watch(pool, included.clone()).await;
	let _pending_watcher = watch(pool, pending.clone()).await;
	pool.maintain(new_best_block(old_tip)).await;

	// Pruning the new tip waits to validate at genesis the transaction that the pool does not
	// know.
	api.hold_validations_at(Some(GENESIS));
	let pruning = pool.maintain(new_best_block(new_tip));
	futures::pin_mut!(pruning);
	let held = tokio::time::timeout(Duration::from_millis(100), &mut pruning).await;
	assert!(held.is_err(), "the maintenance must wait for the held validation");

	assert_eq!(pool.ready_at_with_timeout(new_tip, Duration::from_millis(100)).await.count(), 0);
	let reported = [(pool.hash_of(&included), None)].into_iter().collect();
	assert!(pool.report_invalid(Some(new_tip), reported).await.is_empty());

	api.hold_validations_at(None);
	pruning.await;
	let ready: Vec<_> = pool.ready_at(new_tip).await.map(|tx| *tx.hash()).collect();
	assert_eq!(ready, vec![pool.hash_of(&pending)]);
	pool.maintain(finalized(new_tip)).await;
	assert_eq!(
		remaining_events(watcher).await,
		vec![TransactionStatus::InBlock((new_tip, 1)), TransactionStatus::Finalized((new_tip, 1))]
	);
}

/// A transaction waiting for background revalidation when a skipped reorg retracts its block is
/// revalidated at the new tip, where it is valid, and not at the old one, where it is stale.
/// `revalidation` is the pool's background task, started only after the reorg so that the
/// transaction is still waiting.
pub(crate) async fn skipped_reorg_moves_pending_revalidation_to_new_best<P: TestPool>(
	pool: &P,
	api: &MockChainApi,
	revalidation: impl Future<Output = ()> + Send + 'static,
) {
	let (txs, old_tip, new_tip) = api.reorg(10, 11);
	let old_tip_parent = H256::from_low_u64_be(9);
	let waiting = pool
		.submit_one(GENESIS, TransactionSource::External, txs[9].clone())
		.await
		.expect("submit_one succeeds");

	for block in [old_tip_parent, old_tip, new_tip] {
		pool.maintain(new_best_block(block)).await;
	}
	let validations = api.validation_count();
	tokio::spawn(revalidation);
	wait_for(|| api.validation_count() > validations).await;

	assert!(pool.ready_transaction(&waiting).is_some());
}

/// A background revalidation batch that is still validating at the old tip, where a transaction
/// is stale, when a skipped reorg retracts the block that made it stale does not remove it,
/// whether the batch ends after the reorg or, if `ends_during_reorg`, while the pool is handling
/// it.
pub(crate) async fn skipped_reorg_outlives_revalidation_at_old_tip<P: TestPool>(
	pool: &P,
	api: &MockChainApi,
	ends_during_reorg: bool,
) {
	let (_, old_tip, new_tip) = api.reorg(11, 12);
	let old_tip_parent = H256::from_low_u64_be(10);

	// Validated at genesis, the transaction enters the pool although the old fork includes
	// another one with its tag, for the revalidation that is then held.
	pool.maintain(new_best_block(old_tip_parent)).await;
	let stale = pool
		.submit_one(GENESIS, TransactionSource::External, signed_xt(1, 1))
		.await
		.expect("submit_one succeeds");
	api.hold_validations_at(Some(old_tip));
	pool.maintain(new_best_block(old_tip)).await;
	let validations = api.validation_count();
	wait_for(|| api.validation_count() > validations).await;

	if ends_during_reorg {
		// Releases the batch and makes the reorg wait to revalidate the transaction.
		api.hold_validations_at(Some(new_tip));
		let reorg = pool.maintain(new_best_block(new_tip));
		futures::pin_mut!(reorg);
		overlap_revalidation(&mut reorg).await;
		api.hold_validations_at(None);
		reorg.await;
	} else {
		pool.maintain(new_best_block(new_tip)).await;
		let validations = api.validation_count();
		api.hold_validations_at(None);
		wait_for(|| {
			api.validation_count() > validations || pool.ready_transaction(&stale).is_none()
		})
		.await;
	}

	assert!(pool.ready_transaction(&stale).is_some());
}

/// A background revalidation batch that falls while a block is still being pruned leaves the
/// block's transactions to the pruning, although they are already stale at that block.
/// `revalidation` is the pool's background task, started only once the pruning is held.
pub(crate) async fn revalidation_during_pruning_leaves_block_transactions<P: TestPool>(
	pool: &P,
	api: &MockChainApi,
	revalidation: impl Future<Output = ()> + Send + 'static,
) {
	let (parent, block) = (H256::from_low_u64_be(1), H256::from_low_u64_be(2));
	api.add_block(parent, GENESIS, vec![]);
	api.add_block(block, parent, vec![xt(1), xt(2)]);
	let watcher = watch(pool, xt(2)).await;

	// Maintaining the parent queues the transaction for revalidation. Pruning the block then
	// waits to validate at the parent the transaction that the pool does not know.
	pool.maintain(new_best_block(parent)).await;
	api.hold_validations_at(Some(parent));
	let pruning = pool.maintain(new_best_block(block));
	futures::pin_mut!(pruning);
	tokio::spawn(revalidation);
	overlap_revalidation(&mut pruning).await;
	api.hold_validations_at(None);
	pruning.await;
	pool.maintain(finalized(block)).await;

	assert_eq!(
		remaining_events(watcher).await,
		vec![TransactionStatus::InBlock((block, 1)), TransactionStatus::Finalized((block, 1))]
	);
}

/// Transactions included in a block report their position in the block body with both `InBlock`
/// and `Finalized`.
pub(crate) async fn block_transactions_report_body_positions<P: TestPool>(
	pool: &P,
	api: &MockChainApi,
) {
	let block = H256::from_low_u64_be(1);
	let txs: Vec<_> = (1..=4).map(xt).collect();
	api.add_block(block, GENESIS, txs.clone());
	let mut watchers = Vec::new();
	for tx in txs {
		watchers.push(watch(pool, tx).await);
	}

	pool.maintain(new_best_block(block)).await;
	for (index, watcher) in watchers.iter_mut().enumerate() {
		assert_eq!(next_event(watcher).await, Some(TransactionStatus::InBlock((block, index))));
	}

	pool.maintain(finalized(block)).await;
	for (index, watcher) in watchers.into_iter().enumerate() {
		assert_eq!(
			remaining_events(watcher).await,
			vec![TransactionStatus::Finalized((block, index))]
		);
	}
}

/// Finality trails the best block by far more than the maintenance skip threshold, as on a
/// proof-of-work chain: the watcher of a transaction in the finalized block still sees
/// `Finalized`.
pub(crate) async fn finality_far_behind_best_block_reaches_watchers<P: TestPool>(
	pool: &P,
	api: &MockChainApi,
) {
	const FINALITY_LAG: u64 = 100;
	let block = H256::from_low_u64_be(1);
	api.add_block(block, GENESIS, vec![xt(1)]);
	let mut watcher = watch(pool, xt(1)).await;

	pool.maintain(new_best_block(block)).await;
	assert_eq!(next_event(&mut watcher).await, Some(TransactionStatus::InBlock((block, 0))));

	for number in 2..=1 + FINALITY_LAG {
		let descendant = H256::from_low_u64_be(number);
		api.add_block(descendant, H256::from_low_u64_be(number - 1), vec![]);
		pool.maintain(new_best_block(descendant)).await;
	}

	pool.maintain(finalized(block)).await;
	assert_eq!(remaining_events(watcher).await, vec![TransactionStatus::Finalized((block, 0))]);
}

/// Background revalidation validates transactions one at a time at
/// `ValidateTransactionPriority::Revalidated` and aborts the remainder of an in-flight batch as
/// soon as a new block suspends revalidation.
pub(crate) async fn background_revalidation_uses_revalidated_priority_and_aborts_on_new_block<
	P: TestPool,
>(
	pool: &P,
	api: &MockChainApi,
) {
	let block_1 = H256::from_low_u64_be(1);
	let block_2 = H256::from_low_u64_be(2);
	api.add_block(block_1, GENESIS, vec![]);
	api.add_block(block_2, block_1, vec![]);

	for nonce in 1..=25u64 {
		pool.submit_one(GENESIS, TransactionSource::External, xt(nonce))
			.await
			.expect("submit_one succeeds");
	}

	api.hold_validations_at(Some(block_1));
	pool.maintain(new_best_block(block_1)).await;
	wait_for(|| api.validations_at(block_1) >= 1).await;

	assert_eq!(
		api.validations_at(block_1),
		1,
		"background revalidation must validate sequentially, not flood workers with the full batch"
	);
	assert_eq!(
		api.revalidated_validation_count(),
		1,
		"background revalidation must use ValidateTransactionPriority::Revalidated"
	);

	pool.maintain(new_best_block(block_2)).await;
	api.hold_validations_at(None);
	wait_for(|| api.validations_at(block_2) >= 1).await;

	assert_eq!(
		api.validations_at(block_1),
		1,
		"remaining transactions in the stale batch must abort once a new block arrives"
	);
}
