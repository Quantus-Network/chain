//! A pending reversible transfer must stay cancellable for its whole delay, counted in blocks
//! that can include a `cancel`.

use crate::common::TestCommons;
use frame_support::{assert_ok, traits::StorageVersion};
use pallet_migrations::{Cursor, MigrationCursor};
use qp_scheduler::BlockNumberOrTimestamp;
use qp_wormhole::POW_ENGINE_ID;
use quantus_runtime::{
	configs::{MinDelayPeriodBlocks, MinDelayPeriodMoment},
	Balances, Executive, Header, ReversibleTransfers, Runtime, RuntimeCall, RuntimeOrigin, System,
	UncheckedExtrinsic, UNIT,
};
use sp_core::H256;
use sp_runtime::{
	generic::{Digest, DigestItem},
	traits::Header as _,
	AccountId32, ExtrinsicInclusionMode, MultiAddress,
};

const FIRST_BLOCK_TIME: u64 = 1_700_000_000_000;
const BLOCK_TIME: u64 = 12_000;
const AMOUNT: u128 = 100 * UNIT;

/// Runs block initialization and the timestamp inherent of the next block, as a node does
/// before it includes any transaction.
fn begin_block(now: u64) -> ExtrinsicInclusionMode {
	let mut miner_preimage = [0u8; 32];
	miner_preimage[0] = 1;
	let digest =
		Digest { logs: vec![DigestItem::PreRuntime(POW_ENGINE_ID, miner_preimage.to_vec())] };
	let header = Header::new(
		System::block_number() + 1,
		H256::zero(),
		H256::zero(),
		System::parent_hash(),
		digest,
	);
	let mode = Executive::initialize_block(&header);
	let set_time = RuntimeCall::Timestamp(pallet_timestamp::Call::set { now });
	Executive::apply_extrinsic(UncheckedExtrinsic::new_bare(set_time))
		.expect("timestamp inherent is valid")
		.expect("timestamp inherent dispatches");
	mode
}

fn end_block() {
	Executive::finalize_block();
}

fn owner() -> AccountId32 {
	TestCommons::account_id(1)
}

fn recipient() -> AccountId32 {
	TestCommons::account_id(4)
}

fn pending_transfers() -> usize {
	pallet_reversible_transfers::PendingTransfersBySender::<Runtime>::get(owner()).len()
}

fn enroll_and_schedule(delay: BlockNumberOrTimestamp<u32, u64>) {
	assert_ok!(ReversibleTransfers::set_high_security(
		RuntimeOrigin::signed(owner()),
		delay,
		TestCommons::account_id(2),
	));
	assert_ok!(ReversibleTransfers::schedule_transfer(
		RuntimeOrigin::signed(owner()),
		MultiAddress::Id(recipient()),
		AMOUNT,
	));
}

/// Leaves the pending transfer as the runtime before `ExecutableFrom` scheduled it and makes
/// the next block enact a runtime upgrade. Returns the number of blocks the upgrade's
/// multi-block migration withholds.
fn upgrade_with_the_transfer_pending() -> u32 {
	let _ = pallet_reversible_transfers::ExecutableFrom::<Runtime>::clear(u32::MAX, None);
	StorageVersion::new(0).put::<ReversibleTransfers>();
	frame_system::LastRuntimeUpgrade::<Runtime>::kill();
	1
}

fn multi_block_migration_gives_its_blocks_back(pending_at_the_upgrade: bool) {
	TestCommons::new_test_ext().execute_with(|| {
		let mut now = FIRST_BLOCK_TIME;
		begin_block(now);
		enroll_and_schedule(BlockNumberOrTimestamp::BlockNumber(MinDelayPeriodBlocks::get()));
		end_block();
		let upgrading =
			if pending_at_the_upgrade { upgrade_with_the_transfer_pending() } else { 0 };
		let recipient_before = Balances::free_balance(recipient());

		// The migration covers the block the transfer was scheduled for.
		let scheduled_for = 1 + MinDelayPeriodBlocks::get();
		let migrating = (scheduled_for - 4)..=(scheduled_for + 5);
		let executed_at = scheduled_for + migrating.clone().count() as u32 + upgrading;

		for number in 2..=executed_at {
			if number == *migrating.start() {
				Cursor::<Runtime>::put(MigrationCursor::Stuck);
			}
			if number == *migrating.end() + 1 {
				Cursor::<Runtime>::kill();
			}
			now += BLOCK_TIME;
			let mode = begin_block(now);
			assert_eq!(
				mode == ExtrinsicInclusionMode::OnlyInherents,
				migrating.contains(&number) || number <= 1 + upgrading,
				"block {number}"
			);
			assert_eq!(pending_transfers(), usize::from(number < executed_at), "block {number}");
			end_block();
		}
		assert_eq!(Balances::free_balance(recipient()), recipient_before + AMOUNT);
	});
}

fn timestamp_delay_spans_the_minimum_delay_in_blocks(pending_at_the_upgrade: bool) {
	TestCommons::new_test_ext().execute_with(|| {
		begin_block(FIRST_BLOCK_TIME);
		enroll_and_schedule(BlockNumberOrTimestamp::Timestamp(MinDelayPeriodMoment::get()));
		end_block();
		let upgrading =
			if pending_at_the_upgrade { upgrade_with_the_transfer_pending() } else { 0 };
		let recipient_before = Balances::free_balance(recipient());

		// The whole delay passes between the first block and the second.
		let mut now = FIRST_BLOCK_TIME + 2 * MinDelayPeriodMoment::get();
		let executed_at = 1 + MinDelayPeriodBlocks::get() + upgrading;
		for number in 2..=executed_at {
			begin_block(now);
			assert_eq!(pending_transfers(), usize::from(number < executed_at), "block {number}");
			end_block();
			now += BLOCK_TIME;
		}
		assert_eq!(Balances::free_balance(recipient()), recipient_before + AMOUNT);
	});
}

#[test]
fn multi_block_migration_gives_its_blocks_back_to_the_delay() {
	multi_block_migration_gives_its_blocks_back(false);
}

#[test]
fn multi_block_migration_gives_its_blocks_back_to_a_transfer_pending_at_the_upgrade() {
	multi_block_migration_gives_its_blocks_back(true);
}

#[test]
fn timestamp_delay_spans_the_minimum_delay() {
	timestamp_delay_spans_the_minimum_delay_in_blocks(false);
}

#[test]
fn timestamp_delay_of_a_transfer_pending_at_the_upgrade_spans_the_minimum_delay() {
	timestamp_delay_spans_the_minimum_delay_in_blocks(true);
}
