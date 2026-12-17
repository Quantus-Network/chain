//! A pending reversible transfer must stay cancellable for its whole delay, counted in blocks
//! that can include a `cancel`.

use crate::common::TestCommons;
use codec::Encode;
use frame_support::{
	assert_ok,
	dispatch::GetDispatchInfo,
	pallet_prelude::{InvalidTransaction, TransactionSource, TransactionValidityError},
	traits::Currency,
};
use pallet_migrations::{Cursor, MigrationCursor};
use qp_dilithium_crypto::Dilithium65Pair;
use qp_scheduler::BlockNumberOrTimestamp;
use qp_wormhole::POW_ENGINE_ID;
use quantus_runtime::{
	configs::{MinDelayPeriodBlocks, MinDelayPeriodMoment, MAX_HIGH_SECURITY_INCLUSION_FEE},
	scale_fee,
	transaction_extensions::HIGH_SECURITY_TIP_FORBIDDEN,
	Balances, Executive, Header, ReversibleTransfers, Runtime, RuntimeCall, RuntimeEvent,
	RuntimeOrigin, System, UncheckedExtrinsic, MILLI_UNIT, UNIT,
};
use sp_core::{Pair, H256};
use sp_runtime::{
	generic::{Digest, DigestItem},
	traits::{Header as _, IdentifyAccount},
	transaction_validity::TransactionValidity,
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

fn enroll_and_schedule(delay: BlockNumberOrTimestamp<u32, u64>, guardian: AccountId32) {
	assert_ok!(ReversibleTransfers::set_high_security(
		RuntimeOrigin::signed(owner()),
		delay,
		guardian,
	));
	assert_ok!(ReversibleTransfers::schedule_transfer(
		RuntimeOrigin::signed(owner()),
		MultiAddress::Id(recipient()),
		AMOUNT,
	));
}

fn validity(extrinsic: &UncheckedExtrinsic) -> TransactionValidity {
	sp_io::storage::start_transaction();
	let validity = Executive::validate_transaction(
		TransactionSource::External,
		extrinsic.clone(),
		Default::default(),
	);
	sp_io::storage::rollback_transaction();
	validity
}

#[test]
fn multi_block_migration_gives_its_blocks_back_to_the_delay() {
	TestCommons::new_test_ext().execute_with(|| {
		let mut now = FIRST_BLOCK_TIME;
		begin_block(now);
		enroll_and_schedule(
			BlockNumberOrTimestamp::BlockNumber(MinDelayPeriodBlocks::get()),
			TestCommons::account_id(2),
		);
		end_block();
		let recipient_before = Balances::free_balance(recipient());

		// The migration covers the block the transfer was scheduled for.
		let scheduled_for = 1 + MinDelayPeriodBlocks::get();
		let migrating = (scheduled_for - 4)..=(scheduled_for + 5);
		let executed_at = scheduled_for + migrating.clone().count() as u32;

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
				migrating.contains(&number),
				"block {number}"
			);
			assert_eq!(pending_transfers(), usize::from(number < executed_at), "block {number}");
			end_block();
		}
		assert_eq!(Balances::free_balance(recipient()), recipient_before + AMOUNT);
	});
}

#[test]
fn timestamp_delay_spans_the_minimum_delay_in_blocks() {
	TestCommons::new_test_ext().execute_with(|| {
		begin_block(FIRST_BLOCK_TIME);
		enroll_and_schedule(
			BlockNumberOrTimestamp::Timestamp(MinDelayPeriodMoment::get()),
			TestCommons::account_id(2),
		);
		end_block();
		let recipient_before = Balances::free_balance(recipient());

		// The whole delay passes between the first block and the second.
		let mut now = FIRST_BLOCK_TIME + 2 * MinDelayPeriodMoment::get();
		let executed_at = 1 + MinDelayPeriodBlocks::get();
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
fn high_security_guardian_can_outbid_untipped_transactions() {
	let guardian_pair = Dilithium65Pair::from_seed_slice(&[43u8; 32]).expect("valid seed");
	let guardian: AccountId32 = guardian_pair.public().into_account();
	let bidder_pair = Dilithium65Pair::from_seed_slice(&[44u8; 32]).expect("valid seed");
	let bidder: AccountId32 = bidder_pair.public().into_account();

	TestCommons::new_test_ext().execute_with(|| {
		Balances::make_free_balance_be(&guardian, 1000 * UNIT);
		Balances::make_free_balance_be(&bidder, 1000 * UNIT);
		begin_block(FIRST_BLOCK_TIME);
		let delay = BlockNumberOrTimestamp::BlockNumber(MinDelayPeriodBlocks::get());
		assert_ok!(ReversibleTransfers::set_high_security(
			RuntimeOrigin::signed(guardian.clone()),
			delay,
			TestCommons::account_id(3),
		));
		enroll_and_schedule(delay, guardian.clone());
		let tx_id =
			pallet_reversible_transfers::PendingTransfersBySender::<Runtime>::get(owner())[0];
		end_block();

		let cancel = |tip| {
			TestCommons::signed_extrinsic(
				&guardian_pair,
				guardian.clone(),
				RuntimeCall::ReversibleTransfers(pallet_reversible_transfers::Call::cancel {
					tx_id,
				}),
				0,
				tip,
			)
		};
		let untipped = cancel(0);
		let headroom = MAX_HIGH_SECURITY_INCLUSION_FEE -
			pallet_transaction_payment::Pallet::<Runtime>::compute_fee(
				untipped.encode().len() as u32,
				&untipped.get_dispatch_info(),
				0,
			);
		// Leaves room for the fee of the bytes that encode the tip itself.
		let tip = headroom - scale_fee(MILLI_UNIT);
		let tipped = cancel(tip);

		let smallest_untipped = TestCommons::signed_extrinsic(
			&bidder_pair,
			bidder.clone(),
			RuntimeCall::System(frame_system::Call::remark { remark: vec![] }),
			0,
			0,
		);
		let priority_to_beat = validity(&smallest_untipped).expect("remark is valid").priority;
		assert!(validity(&untipped).expect("cancel is valid").priority < priority_to_beat);
		assert!(validity(&tipped).expect("tipped cancel is valid").priority > priority_to_beat);
		assert_eq!(
			validity(&cancel(headroom + 1)),
			Err(TransactionValidityError::Invalid(InvalidTransaction::Custom(
				HIGH_SECURITY_TIP_FORBIDDEN
			)))
		);

		begin_block(FIRST_BLOCK_TIME + BLOCK_TIME);
		assert_ok!(Executive::apply_extrinsic(tipped).expect("tipped cancel is included"));
		assert_eq!(pending_transfers(), 0);
		let (fee_with_tip, paid_tip) = System::events()
			.into_iter()
			.find_map(|record| match record.event {
				RuntimeEvent::TransactionPayment(
					pallet_transaction_payment::Event::TransactionFeePaid { who, actual_fee, tip },
				) if who == guardian => Some((actual_fee, tip)),
				_ => None,
			})
			.expect("the guardian paid for its cancel");
		assert_eq!(paid_tip, tip);
		assert!(fee_with_tip <= MAX_HIGH_SECURITY_INCLUSION_FEE);
		end_block();
	});
}
