//! A high-security account can only move funds through `schedule_transfer`, which
//! aims at the scheduler agenda at `now + delay` and slides to the first of the
//! next `MAX_SCHEDULE_RETRIES` agendas with room when that one is full. Anyone
//! can fill the `LOWEST_PRIORITY` slots of all of them in advance with one-unit
//! one-time transfers. The transfer then cannot be scheduled, which is a
//! public-chain availability property, but a doomed attempt must not be included:
//! included, it pays a fee and spends one of the account's sixteen daily quota
//! slots, and sixteen of them lock the account out of every extrinsic for a day
//! after the attacker stops.
//!
//! `ReversibleTransactionExtension::validate` therefore rejects the extrinsic
//! before `prepare` records the quota. Everything here goes through
//! `Executive::apply_extrinsic`, and `Executive::validate_transaction` for what
//! the pool sees, with real signed extrinsics.

use super::high_security_tip::{bogus_cancel, funded_ext, pair, signed_call};
use codec::Encode;
use frame_support::{
	assert_ok,
	pallet_prelude::{InvalidTransaction, TransactionValidityError},
	traits::{schedule::LOWEST_PRIORITY, Currency},
};
use pallet_reversible_transfers::{
	HighSecurityTxQuota, PendingTransfersBySender, MAX_SCHEDULE_RETRIES,
};
use qp_scheduler::{BlockNumberOrTimestamp, DispatchTime};
use quantus_runtime::{
	configs::{MinDelayPeriodBlocks, MinDelayPeriodMoment},
	transaction_extensions::HIGH_SECURITY_AGENDA_FULL,
	Balances, Executive, Multisig, ReversibleTransfers, Runtime, RuntimeCall, RuntimeOrigin,
	System, UncheckedExtrinsic, TARGET_BLOCK_TIME_MS, UNIT,
};
use sp_core::{Pair, H256};
use sp_runtime::{
	traits::IdentifyAccount,
	transaction_validity::{TransactionSource, TransactionValidity},
	AccountId32, MultiAddress,
};

fn recipient() -> AccountId32 {
	crate::common::TestCommons::account_id(4)
}

fn schedule_transfer() -> RuntimeCall {
	RuntimeCall::ReversibleTransfers(pallet_reversible_transfers::Call::schedule_transfer {
		dest: MultiAddress::Id(recipient()),
		amount: UNIT,
	})
}

fn batch_of(calls: Vec<RuntimeCall>) -> RuntimeCall {
	RuntimeCall::Utility(pallet_utility::Call::batch_all { calls })
}

fn agenda_full() -> TransactionValidityError {
	TransactionValidityError::Invalid(InvalidTransaction::Custom(HIGH_SECURITY_AGENDA_FULL))
}

/// The victim's enrolled delay and the agenda its transfers scheduled now would use.
fn victim_target(
	victim: &AccountId32,
) -> (BlockNumberOrTimestamp<u32, u64>, DispatchTime<u32, u64>) {
	let delay = ReversibleTransfers::is_high_security(victim)
		.expect("victim is high-security")
		.delay;
	(delay, ReversibleTransfers::dispatch_time_for(&delay))
}

/// Occupy all but `leave` of the `LOWEST_PRIORITY` slots in the first `agendas`
/// agendas a transfer scheduled now with `delay` is tried at, with one-unit one-time
/// self-transfers from ordinary accounts, as the attacker does: aimed at the first
/// agenda, they slide into the ones after it.
fn fill_agendas(delay: BlockNumberOrTimestamp<u32, u64>, agendas: usize, leave: u32) {
	let free = || -> u32 {
		ReversibleTransfers::dispatch_times_for(&delay)
			.take(agendas)
			.map(|when| pallet_scheduler::Pallet::<Runtime>::free_slots(when, LOWEST_PRIORITY))
			.sum()
	};
	let per_account =
		<Runtime as pallet_reversible_transfers::Config>::MaxPendingPerAccount::get() as usize;
	let mut seed = 101u8;
	while free() > leave {
		let attacker = crate::common::TestCommons::account_id(seed);
		if PendingTransfersBySender::<Runtime>::get(&attacker).len() == per_account {
			seed += 1;
			continue;
		}
		Balances::make_free_balance_be(&attacker, 10 * UNIT);
		assert_ok!(ReversibleTransfers::schedule_transfer_with_delay(
			RuntimeOrigin::signed(attacker.clone()),
			MultiAddress::Id(attacker),
			1,
			delay,
		));
	}
}

/// Fill every agenda a transfer scheduled now with `delay` may land in, down to
/// `leave` free slots in the last one.
fn fill_window(delay: BlockNumberOrTimestamp<u32, u64>, leave: u32) {
	fill_agendas(delay, MAX_SCHEDULE_RETRIES as usize + 1, leave);
}

/// As [`fill_window`], for the transfers the victim schedules now.
fn fill_victim_window(victim: &AccountId32, leave: u32) {
	fill_window(victim_target(victim).0, leave);
}

/// Fill only the agenda the victim's transfers scheduled now aim at.
fn fill_victim_agenda(victim: &AccountId32) {
	fill_agendas(victim_target(victim).0, 1, 0);
}

/// The agenda right after `agenda`.
fn following(agenda: BlockNumberOrTimestamp<u32, u64>) -> BlockNumberOrTimestamp<u32, u64> {
	match agenda {
		BlockNumberOrTimestamp::BlockNumber(block) =>
			BlockNumberOrTimestamp::BlockNumber(block + 1),
		BlockNumberOrTimestamp::Timestamp(time) =>
			BlockNumberOrTimestamp::Timestamp(time + bucket()),
	}
}

/// The agenda the task of pending transfer `tx_id` sits in.
fn agenda_of(tx_id: H256) -> Option<BlockNumberOrTimestamp<u32, u64>> {
	let task = ReversibleTransfers::make_schedule_id(&tx_id).expect("a hash names a task");
	pallet_scheduler::Pallet::<Runtime>::agenda_of(&task)
}

fn assert_untouched(victim: &AccountId32, free_before: u128, quota_before: usize) {
	assert_eq!(Balances::free_balance(victim), free_before, "no fee was charged");
	assert_eq!(HighSecurityTxQuota::<Runtime>::get(victim).len(), quota_before, "no quota spent");
	assert!(PendingTransfersBySender::<Runtime>::get(victim).is_empty());
}

#[test]
fn unschedulable_high_security_transfer_is_rejected_before_inclusion() {
	let victim_pair = pair();
	let victim = victim_pair.public().into_account();
	funded_ext(&victim, true).execute_with(|| {
		fill_victim_window(&victim, 0);
		let free_before = Balances::free_balance(&victim);

		// Sixteen attempts, as many as the daily quota: none is included, none costs anything.
		let quota =
			<Runtime as pallet_reversible_transfers::Config>::MaxHighSecurityTxsPerWindow::get();
		for _ in 0..quota {
			let xt = signed_call(&victim_pair, victim.clone(), schedule_transfer(), 0, 0);
			assert_eq!(Executive::apply_extrinsic(xt).unwrap_err(), agenda_full());
			assert_untouched(&victim, free_before, 0);
		}

		// Calls that take no agenda slot are unaffected while the agendas are full.
		let ward = crate::common::TestCommons::account_id(7);
		enroll_ward(&ward, &victim, 0);
		let xt = signed_call(&victim_pair, victim.clone(), recover_funds(&ward), 0, 0);
		assert_ok!(Executive::apply_extrinsic(xt).expect("recover_funds is still included"));
		assert_eq!(HighSecurityTxQuota::<Runtime>::get(&victim).len(), 1);

		// A block later the transfer may slide one agenda further, which is free, and
		// so is the account: the transfer goes through.
		System::set_block_number(System::block_number() + 1);
		let xt = signed_call(&victim_pair, victim.clone(), schedule_transfer(), 1, 0);
		assert_ok!(Executive::apply_extrinsic(xt).expect("included"));
		assert_eq!(PendingTransfersBySender::<Runtime>::get(&victim).len(), 1);
	});
}

#[test]
fn batch_needs_a_slot_per_scheduled_transfer() {
	let victim_pair = pair();
	let victim = victim_pair.public().into_account();
	funded_ext(&victim, true).execute_with(|| {
		fill_victim_window(&victim, 1);
		let free_before = Balances::free_balance(&victim);

		let two = batch_of(vec![schedule_transfer(), schedule_transfer()]);
		let xt: UncheckedExtrinsic = signed_call(&victim_pair, victim.clone(), two, 0, 0);
		assert_eq!(Executive::apply_extrinsic(xt).unwrap_err(), agenda_full());
		assert_untouched(&victim, free_before, 0);

		let one = batch_of(vec![schedule_transfer()]);
		let xt = signed_call(&victim_pair, victim.clone(), one, 0, 0);
		assert_ok!(Executive::apply_extrinsic(xt).expect("one transfer fits the last slot"));
		assert_eq!(PendingTransfersBySender::<Runtime>::get(&victim).len(), 1);
	});
}

fn cancel(tx_id: H256) -> RuntimeCall {
	RuntimeCall::ReversibleTransfers(pallet_reversible_transfers::Call::cancel { tx_id })
}

fn recover_funds(account: &AccountId32) -> RuntimeCall {
	RuntimeCall::ReversibleTransfers(pallet_reversible_transfers::Call::recover_funds {
		account: account.clone(),
	})
}

/// Enroll `ward` as high-security with `guardian` and the guardian's own delay, and
/// schedule `transfers` one-unit transfers from it: they land in the same agenda
/// the guardian's transfers scheduled now would, and only the guardian may
/// cancel them.
fn enroll_ward(ward: &AccountId32, guardian: &AccountId32, transfers: u32) -> Vec<H256> {
	let (delay, _) = victim_target(guardian);
	Balances::make_free_balance_be(ward, 10 * UNIT);
	assert_ok!(ReversibleTransfers::set_high_security(
		RuntimeOrigin::signed(ward.clone()),
		delay,
		guardian.clone(),
	));
	for _ in 0..transfers {
		assert_ok!(ReversibleTransfers::schedule_transfer(
			RuntimeOrigin::signed(ward.clone()),
			MultiAddress::Id(recipient()),
			UNIT,
		));
	}
	PendingTransfersBySender::<Runtime>::get(ward).into_iter().collect()
}

/// A guardian that is itself high-security may cancel one of its ward's pending
/// transfers and schedule its own in one atomic `batch_all`, even when every agenda
/// its transfer may land in is full: the cancel frees the slot the schedule takes.
/// In the opposite order the schedule would fail at dispatch, so that batch is
/// refused.
#[test]
fn cancel_then_schedule_is_admitted_at_capacity() {
	let guardian_pair = pair();
	let guardian = guardian_pair.public().into_account();
	funded_ext(&guardian, true).execute_with(|| {
		let ward = crate::common::TestCommons::account_id(7);
		let ward_txs = enroll_ward(&ward, &guardian, 1);
		fill_victim_window(&guardian, 0);
		let (_, when) = victim_target(&guardian);
		let free_before = Balances::free_balance(&guardian);

		// Schedule first, cancel second: refused, nothing charged.
		let reversed = batch_of(vec![schedule_transfer(), cancel(ward_txs[0])]);
		let xt = signed_call(&guardian_pair, guardian.clone(), reversed, 0, 0);
		assert_eq!(Executive::apply_extrinsic(xt).unwrap_err(), agenda_full());
		assert_untouched(&guardian, free_before, 0);

		// One cancel frees one slot, not two.
		let two = batch_of(vec![cancel(ward_txs[0]), schedule_transfer(), schedule_transfer()]);
		let xt = signed_call(&guardian_pair, guardian.clone(), two, 0, 0);
		assert_eq!(Executive::apply_extrinsic(xt).unwrap_err(), agenda_full());
		assert_untouched(&guardian, free_before, 0);

		// Cancel first, schedule second: included and dispatched in full.
		let atomic = batch_of(vec![cancel(ward_txs[0]), schedule_transfer()]);
		let xt = signed_call(&guardian_pair, guardian.clone(), atomic, 0, 0);
		assert_ok!(Executive::apply_extrinsic(xt).expect("the freed slot admits the transfer"));
		assert!(PendingTransfersBySender::<Runtime>::get(&ward).is_empty());
		assert_eq!(PendingTransfersBySender::<Runtime>::get(&guardian).len(), 1);
		assert_eq!(pallet_scheduler::Pallet::<Runtime>::free_slots(when, LOWEST_PRIORITY), 0);
		assert_eq!(HighSecurityTxQuota::<Runtime>::get(&guardian).len(), 1);
	});
}

/// `recover_funds` frees the slot of every pending transfer of the ward in the
/// target agenda, so a guardian may recover and reschedule as many transfers in
/// one batch; one more than that is refused.
#[test]
fn recover_funds_then_schedule_is_admitted_at_capacity() {
	let guardian_pair = pair();
	let guardian = guardian_pair.public().into_account();
	funded_ext(&guardian, true).execute_with(|| {
		let ward = crate::common::TestCommons::account_id(7);
		let ward_txs = enroll_ward(&ward, &guardian, 2);
		fill_victim_window(&guardian, 0);
		let (_, when) = victim_target(&guardian);
		let free_before = Balances::free_balance(&guardian);

		let three = batch_of(vec![
			recover_funds(&ward),
			schedule_transfer(),
			schedule_transfer(),
			schedule_transfer(),
		]);
		let xt = signed_call(&guardian_pair, guardian.clone(), three, 0, 0);
		assert_eq!(Executive::apply_extrinsic(xt).unwrap_err(), agenda_full());
		assert_untouched(&guardian, free_before, 0);

		// Naming a transfer recovery already frees does not count it twice.
		let double = batch_of(vec![
			recover_funds(&ward),
			cancel(ward_txs[0]),
			schedule_transfer(),
			schedule_transfer(),
			schedule_transfer(),
		]);
		let xt = signed_call(&guardian_pair, guardian.clone(), double, 0, 0);
		assert_eq!(Executive::apply_extrinsic(xt).unwrap_err(), agenda_full());
		assert_untouched(&guardian, free_before, 0);

		let two = batch_of(vec![recover_funds(&ward), schedule_transfer(), schedule_transfer()]);
		let xt = signed_call(&guardian_pair, guardian.clone(), two, 0, 0);
		assert_ok!(Executive::apply_extrinsic(xt).expect("recovery frees two slots"));
		assert!(PendingTransfersBySender::<Runtime>::get(&ward).is_empty());
		assert_eq!(PendingTransfersBySender::<Runtime>::get(&guardian).len(), 2);
		assert_eq!(pallet_scheduler::Pallet::<Runtime>::free_slots(when, LOWEST_PRIORITY), 0);
	});
}

/// Put `tasks` root-scheduled tasks above `LOWEST_PRIORITY` into the agenda the
/// victim's transfers target, as governance enactment would. They sit in the
/// reserve the low-priority cap keeps free, so occupancy exceeds that cap.
fn occupy_reserve(victim: &AccountId32, tasks: u32) {
	let (_, when) = victim_target(victim);
	let DispatchTime::At(block) = when else {
		panic!("the test guardian's delay is block-based: {when:?}");
	};
	for _ in 0..tasks {
		assert_ok!(pallet_scheduler::Pallet::<Runtime>::schedule(
			RuntimeOrigin::root(),
			block,
			63,
			Box::new(RuntimeCall::System(frame_system::Call::remark { remark: vec![] })),
		));
	}
}

/// Tasks in the reserve above the low-priority cap count towards occupancy, so a
/// cancel does not free a low-priority slot until the excess is gone. With every
/// agenda at the cap and one reserve task in the first, cancelling one ward
/// transfer still leaves that agenda full; recovering two makes exactly one slot.
#[test]
fn reserve_occupancy_must_be_cancelled_away_too() {
	let guardian_pair = pair();
	let guardian = guardian_pair.public().into_account();
	funded_ext(&guardian, true).execute_with(|| {
		let ward = crate::common::TestCommons::account_id(7);
		let ward_txs = enroll_ward(&ward, &guardian, 2);
		fill_victim_window(&guardian, 0);
		occupy_reserve(&guardian, 1);
		let (_, when) = victim_target(&guardian);
		let cap = pallet_scheduler::Pallet::<Runtime>::agenda_capacity(LOWEST_PRIORITY);
		let agenda = pallet_scheduler::Pallet::<Runtime>::agenda_for(when).unwrap();
		assert_eq!(pallet_scheduler::Pallet::<Runtime>::occupied_slots(agenda), cap + 1);
		let free_before = Balances::free_balance(&guardian);

		// One freed transfer only brings occupancy back down to the cap.
		let one = batch_of(vec![cancel(ward_txs[0]), schedule_transfer()]);
		let xt = signed_call(&guardian_pair, guardian.clone(), one, 0, 0);
		assert_eq!(Executive::apply_extrinsic(xt).unwrap_err(), agenda_full());
		assert_untouched(&guardian, free_before, 0);
		assert_eq!(PendingTransfersBySender::<Runtime>::get(&ward).len(), 2, "cancel not run");

		// Two freed transfers make one slot, not two.
		let two = batch_of(vec![recover_funds(&ward), schedule_transfer(), schedule_transfer()]);
		let xt = signed_call(&guardian_pair, guardian.clone(), two, 0, 0);
		assert_eq!(Executive::apply_extrinsic(xt).unwrap_err(), agenda_full());
		assert_untouched(&guardian, free_before, 0);

		let fits = batch_of(vec![recover_funds(&ward), schedule_transfer()]);
		let xt = signed_call(&guardian_pair, guardian.clone(), fits, 0, 0);
		assert_ok!(Executive::apply_extrinsic(xt).expect("recovery makes the one slot needed"));
		assert!(PendingTransfersBySender::<Runtime>::get(&ward).is_empty());
		assert_eq!(PendingTransfersBySender::<Runtime>::get(&guardian).len(), 1);
		assert_eq!(pallet_scheduler::Pallet::<Runtime>::occupied_slots(agenda), cap);
	});
}

/// Only a cancel the signer is entitled to dispatch is credited: cancelling one
/// of the attacker's own filler transfers would fail, so it frees nothing.
#[test]
fn cancelling_someone_elses_transfer_frees_nothing() {
	let victim_pair = pair();
	let victim = victim_pair.public().into_account();
	funded_ext(&victim, true).execute_with(|| {
		fill_victim_window(&victim, 0);
		let free_before = Balances::free_balance(&victim);
		let attacker = crate::common::TestCommons::account_id(101);
		let attacker_tx = PendingTransfersBySender::<Runtime>::get(&attacker)[0];

		let xt = signed_call(
			&victim_pair,
			victim.clone(),
			batch_of(vec![cancel(attacker_tx), schedule_transfer()]),
			0,
			0,
		);
		assert_eq!(Executive::apply_extrinsic(xt).unwrap_err(), agenda_full());
		assert_untouched(&victim, free_before, 0);
	});
}

/// A timestamp-based high-security delay, a whole number of scheduler buckets.
const HS_DELAY_MS: u64 = MinDelayPeriodMoment::get();

fn bucket() -> u64 {
	<Runtime as pallet_scheduler::Config>::TimestampBucketSize::get()
}

/// The parent block's timestamp, one second short of a scheduler bucket boundary: a
/// block stamped a target block time later resolves `HS_DELAY_MS` to the next
/// agenda, one stamped the minimum period later to the same agenda.
fn parent_timestamp() -> u64 {
	1_000 * bucket() - 1_000
}

/// `victim` enrolled as high-security with a timestamp delay, on a parent block
/// stamped [`parent_timestamp`].
fn timestamp_delay_ext(victim: &AccountId32) -> sp_io::TestExternalities {
	let mut ext = funded_ext(victim, false);
	ext.execute_with(|| {
		pallet_timestamp::Now::<Runtime>::put(parent_timestamp());
		assert_ok!(ReversibleTransfers::set_high_security(
			RuntimeOrigin::signed(victim.clone()),
			BlockNumberOrTimestamp::Timestamp(HS_DELAY_MS),
			crate::common::TestCommons::account_id(2),
		));
	});
	ext
}

/// The agenda a transfer the victim schedules now would land in.
fn victim_agenda(victim: &AccountId32) -> BlockNumberOrTimestamp<u32, u64> {
	let (_, when) = victim_target(victim);
	pallet_scheduler::Pallet::<Runtime>::agenda_for(when).expect("the delay lies ahead")
}

/// Run `f` and discard its storage changes.
fn discarded<R>(f: impl FnOnce() -> R) -> R {
	sp_io::storage::start_transaction();
	let result = f();
	sp_io::storage::rollback_transaction();
	result
}

/// What the transaction pool gets for `xt`: `validate_transaction` on the current
/// state, taken as the parent of the block `xt` would go into.
fn pool_validity(xt: &UncheckedExtrinsic) -> TransactionValidity {
	discarded(|| {
		Executive::validate_transaction(TransactionSource::External, xt.clone(), Default::default())
	})
}

/// Open the next block and apply its timestamp inherent, as its author does ahead
/// of every transaction.
fn next_block(now: u64) {
	System::set_block_number(System::block_number() + 1);
	let inherent =
		UncheckedExtrinsic::new_bare(RuntimeCall::Timestamp(pallet_timestamp::Call::set { now }));
	assert_ok!(Executive::apply_extrinsic(inherent).expect("the timestamp inherent is applied"));
}

/// The pool validates on the parent's state, before the next block's timestamp
/// inherent, so a timestamp delay still resolves against the parent's clock there.
/// The inherent can move the transfer to a later agenda: a full agenda at the
/// parent's timestamp must not keep out of the pool a transfer the stamped block
/// has room for.
#[test]
fn timestamp_inherent_moves_the_transfer_to_an_agenda_with_room() {
	let victim_pair = pair();
	let victim = victim_pair.public().into_account();
	timestamp_delay_ext(&victim).execute_with(|| {
		fill_victim_agenda(&victim);
		let stale_agenda = victim_agenda(&victim);

		let xt = signed_call(&victim_pair, victim.clone(), schedule_transfer(), 0, 0);
		assert_ok!(pool_validity(&xt));
		// The same goes for a batch whose guardian call frees nothing in that agenda.
		let batch = batch_of(vec![bogus_cancel(), schedule_transfer()]);
		assert_ok!(pool_validity(&signed_call(&victim_pair, victim.clone(), batch, 0, 0)));

		next_block(parent_timestamp() + TARGET_BLOCK_TIME_MS);
		let agenda = victim_agenda(&victim);
		assert_ne!(agenda, stale_agenda, "the inherent crossed a bucket boundary");
		assert_ok!(Executive::apply_extrinsic(xt).expect("the stamped block's agenda has room"));
		assert_eq!(PendingTransfersBySender::<Runtime>::get(&victim).len(), 1);
		assert_eq!(pallet_scheduler::Pallet::<Runtime>::occupied_slots(agenda), 1);
		assert_eq!(
			pallet_scheduler::Pallet::<Runtime>::free_slots_in(stale_agenda, LOWEST_PRIORITY),
			0
		);
	});
}

/// What decides is the agenda the stamped block resolves the delay to. The pool
/// cannot rule the transfer out on the parent's state: a block stamped the minimum
/// period later still schedules it into the parent's bucket. A block stamped a
/// target block time later finds every agenda the transfer may land in full, and
/// the transfer stays out of that block at no cost.
#[test]
fn full_agenda_at_the_block_timestamp_is_rejected_at_inclusion() {
	let victim_pair = pair();
	let victim = victim_pair.public().into_account();
	timestamp_delay_ext(&victim).execute_with(|| {
		// The attacker fills the agendas a transfer may land in from the one after the
		// agenda the parent's timestamp resolves to.
		fill_window(BlockNumberOrTimestamp::Timestamp(HS_DELAY_MS + bucket()), 0);
		let free_before = Balances::free_balance(&victim);

		let xt = signed_call(&victim_pair, victim.clone(), schedule_transfer(), 0, 0);
		assert_ok!(pool_validity(&xt));

		discarded(|| {
			let minimum_period = <Runtime as pallet_timestamp::Config>::MinimumPeriod::get();
			next_block(parent_timestamp() + minimum_period);
			assert_ok!(Executive::apply_extrinsic(xt.clone()).expect("the bucket has room"));
		});

		next_block(parent_timestamp() + TARGET_BLOCK_TIME_MS);
		assert_eq!(
			pallet_scheduler::Pallet::<Runtime>::free_slots_in(
				victim_agenda(&victim),
				LOWEST_PRIORITY
			),
			0
		);
		assert_eq!(Executive::apply_extrinsic(xt).unwrap_err(), agenda_full());
		assert_untouched(&victim, free_before, 0);
	});
}

/// A block delay resolves against the block number, which the pool already sees as
/// the next block's: the agendas the transfer can land in are known, and full ones
/// keep it out of the pool as well as out of the block.
#[test]
fn full_agenda_of_a_block_delay_is_rejected_by_the_pool_too() {
	let victim_pair = pair();
	let victim = victim_pair.public().into_account();
	funded_ext(&victim, true).execute_with(|| {
		let (delay, _) = victim_target(&victim);
		let BlockNumberOrTimestamp::BlockNumber(blocks) = delay else {
			panic!("the test victim's delay is block-based: {delay:?}");
		};
		// The agendas a transfer included in the next block may land in.
		fill_window(BlockNumberOrTimestamp::BlockNumber(blocks + 1), 0);
		let free_before = Balances::free_balance(&victim);

		let xt = signed_call(&victim_pair, victim.clone(), schedule_transfer(), 0, 0);
		assert_eq!(pool_validity(&xt).unwrap_err(), agenda_full());

		System::set_block_number(System::block_number() + 1);
		assert_eq!(Executive::apply_extrinsic(xt).unwrap_err(), agenda_full());
		assert_untouched(&victim, free_before, 0);
	});
}

/// With only the agenda it aims at full, a high-security signer's transfer is
/// included and slides to the next agenda, for a block delay and a timestamp delay
/// alike.
#[test]
fn transfer_is_included_while_an_agenda_it_may_slide_to_has_room() {
	let victim_pair = pair();
	let victim = victim_pair.public().into_account();
	let mut stamped = timestamp_delay_ext(&victim);
	stamped.execute_with(|| next_block(parent_timestamp() + TARGET_BLOCK_TIME_MS));
	for mut ext in [funded_ext(&victim, true), stamped] {
		ext.execute_with(|| {
			fill_victim_agenda(&victim);
			let full_agenda = victim_agenda(&victim);

			let xt = signed_call(&victim_pair, victim.clone(), schedule_transfer(), 0, 0);
			assert_ok!(Executive::apply_extrinsic(xt).expect("the next agenda has room"));
			let tx_id = PendingTransfersBySender::<Runtime>::get(&victim)[0];
			assert_eq!(agenda_of(tx_id), Some(following(full_agenda)));
			assert_eq!(HighSecurityTxQuota::<Runtime>::get(&victim).len(), 1);
		});
	}
}

/// A threshold-1 multisig of `executor`, enrolled as high-security with the minimum
/// delay, holding the approved proposal 0 to `schedule_transfer`.
fn multisig_with_approved_transfer(executor: &AccountId32) -> AccountId32 {
	let signers = vec![executor.clone(), crate::common::TestCommons::account_id(1)];
	assert_ok!(Multisig::create_multisig(
		RuntimeOrigin::signed(executor.clone()),
		signers.clone(),
		1,
		0,
	));
	let multisig = pallet_multisig::Pallet::<Runtime>::derive_multisig_address(&signers, 1, 0);
	Balances::make_free_balance_be(&multisig, 10 * UNIT);
	assert_ok!(ReversibleTransfers::set_high_security(
		RuntimeOrigin::signed(multisig.clone()),
		BlockNumberOrTimestamp::BlockNumber(MinDelayPeriodBlocks::get()),
		crate::common::TestCommons::account_id(2),
	));
	assert_ok!(Multisig::propose(
		RuntimeOrigin::signed(executor.clone()),
		multisig.clone(),
		schedule_transfer().encode().try_into().unwrap(),
		System::block_number() + 100,
	));
	multisig
}

fn execute_approved_transfer(multisig: &AccountId32) -> RuntimeCall {
	RuntimeCall::Multisig(pallet_multisig::Call::execute {
		multisig_address: multisig.clone(),
		proposal_id: 0,
		call: Box::new(schedule_transfer()),
	})
}

/// The agenda gate never sees a high-security multisig's transfer: the executor
/// signs `Multisig::execute`, which dispatches the transfer as the multisig. With
/// the multisig's target agenda full, the transfer slides to the next one.
#[test]
fn high_security_multisig_transfer_slides_past_a_full_agenda() {
	let executor_pair = pair();
	let executor = executor_pair.public().into_account();
	funded_ext(&executor, false).execute_with(|| {
		let multisig = multisig_with_approved_transfer(&executor);
		fill_victim_agenda(&multisig);
		let full_agenda = victim_agenda(&multisig);

		let execute = execute_approved_transfer(&multisig);
		let xt = signed_call(&executor_pair, executor.clone(), execute, 0, 0);
		assert_ok!(Executive::apply_extrinsic(xt).expect("the executor is not gated"));

		assert!(pallet_multisig::Proposals::<Runtime>::get(&multisig, 0).is_none());
		let tx_id = PendingTransfersBySender::<Runtime>::get(&multisig)[0];
		assert_eq!(agenda_of(tx_id), Some(following(full_agenda)));
	});
}

/// With every agenda the multisig's transfer may land in full, the transfer cannot
/// be scheduled and `Multisig::execute` fails with it: the approved proposal
/// survives, and is executed once an agenda has room.
#[test]
fn high_security_multisig_proposal_survives_a_full_window() {
	let executor_pair = pair();
	let executor = executor_pair.public().into_account();
	funded_ext(&executor, false).execute_with(|| {
		let multisig = multisig_with_approved_transfer(&executor);
		fill_victim_window(&multisig, 0);
		let proposal = pallet_multisig::Proposals::<Runtime>::get(&multisig, 0);
		assert!(proposal.is_some());

		let execute = execute_approved_transfer(&multisig);
		let xt = signed_call(&executor_pair, executor.clone(), execute.clone(), 0, 0);
		assert_eq!(
			Executive::apply_extrinsic(xt).expect("the executor is not gated"),
			Err(pallet_reversible_transfers::Error::<Runtime>::SchedulingFailed.into())
		);
		assert_eq!(pallet_multisig::Proposals::<Runtime>::get(&multisig, 0), proposal);
		assert!(PendingTransfersBySender::<Runtime>::get(&multisig).is_empty());

		// A block later the transfer may slide one agenda further, which is free.
		System::set_block_number(System::block_number() + 1);
		let xt = signed_call(&executor_pair, executor.clone(), execute, 1, 0);
		assert_ok!(Executive::apply_extrinsic(xt).expect("the executor is not gated"));
		assert!(pallet_multisig::Proposals::<Runtime>::get(&multisig, 0).is_none());
		assert_eq!(PendingTransfersBySender::<Runtime>::get(&multisig).len(), 1);
	});
}
