//! A high-security guardian cannot attach a tip, so its live, authorized
//! `cancel` and `recover_funds` calls (direct or batched in `Utility::batch_all`)
//! receive a priority boost above the bounded ordinary payment band. Stale,
//! empty, or unauthorized high-security interventions are rejected at pool
//! admission and at inclusion so queued copies cannot crowd out real rescues.

use crate::common::TestCommons;
use codec::Encode;
use frame_support::{
	assert_ok,
	dispatch::{DispatchClass, GetDispatchInfo},
	pallet_prelude::{InvalidTransaction, TransactionValidityError},
	traits::{Currency, ReservableCurrency},
};
use qp_dilithium_crypto::Dilithium65Pair;
use qp_scheduler::BlockNumberOrTimestamp;
use qp_wormhole::POW_ENGINE_ID;
use quantus_runtime::{
	configs::{MinDelayPeriodBlocks, RuntimeBlockLength},
	transaction_extensions::{
		HIGH_SECURITY_GUARDIAN_PRIORITY, HIGH_SECURITY_INTERVENTION_EMPTY,
		HIGH_SECURITY_TIP_FORBIDDEN, MAX_PAYMENT_PRIORITY,
	},
	Balances, Executive, Header, ReversibleTransfers, Runtime, RuntimeCall, RuntimeOrigin, System,
	UncheckedExtrinsic, EXISTENTIAL_DEPOSIT, MAX_SUPPLY, UNIT,
};
use sp_core::{Pair, H256};
use sp_runtime::{
	generic::{Digest, DigestItem},
	traits::{Header as _, IdentifyAccount},
	transaction_validity::{TransactionPriority, TransactionSource, TransactionValidity},
	AccountId32, MultiAddress,
};

const FIRST_BLOCK_TIME: u64 = 1_700_000_000_000;
const BLOCK_TIME: u64 = 12_000;
const FUNDING: u128 = 1_000 * UNIT;
const STOLEN_AMOUNT: u128 = 500 * UNIT;

fn keypair(seed: u8) -> Dilithium65Pair {
	Dilithium65Pair::from_seed_slice(&[seed; 32]).expect("valid seed")
}

fn account_of(pair: &Dilithium65Pair) -> AccountId32 {
	pair.public().into_account()
}

fn signed_call(
	pair: &Dilithium65Pair,
	call: RuntimeCall,
	nonce: u32,
	tip: u128,
) -> UncheckedExtrinsic {
	TestCommons::signed_extrinsic(pair, account_of(pair), call, nonce, tip)
}

fn pool_validate(extrinsic: &UncheckedExtrinsic) -> TransactionValidity {
	sp_io::storage::start_transaction();
	let validity = Executive::validate_transaction(
		TransactionSource::External,
		extrinsic.clone(),
		System::parent_hash(),
	);
	sp_io::storage::rollback_transaction();
	validity
}

fn validated_priority(extrinsic: &UncheckedExtrinsic) -> TransactionPriority {
	pool_validate(extrinsic).expect("extrinsic must validate in pool").priority
}

fn begin_block(now: u64) {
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
	Executive::initialize_block(&header);
	let set_time = RuntimeCall::Timestamp(pallet_timestamp::Call::set { now });
	Executive::apply_extrinsic(UncheckedExtrinsic::new_bare(set_time))
		.expect("timestamp inherent is valid")
		.expect("timestamp inherent dispatches");
}

fn end_block() {
	Executive::finalize_block();
}

fn normal_length_limit() -> usize {
	*RuntimeBlockLength::get().max.get(DispatchClass::Normal) as usize
}

/// Builds a `System::remark` filler sized to leave less than one signed
/// extrinsic of normal-class block length.
fn filler_extrinsic(
	signer: &Dilithium65Pair,
	nonce: u32,
	tip: u128,
	target_length: usize,
) -> UncheckedExtrinsic {
	let build = |remark_len: usize| {
		signed_call(
			signer,
			RuntimeCall::System(frame_system::Call::remark { remark: vec![0u8; remark_len] }),
			nonce,
			tip,
		)
	};
	let overhead = build(0).encode().len();
	let mut remark_len = target_length.saturating_sub(overhead);
	for _ in 0..4 {
		let encoded_len = build(remark_len).encode().len();
		if encoded_len == target_length {
			break;
		}
		if encoded_len < target_length {
			remark_len = remark_len.saturating_add(target_length - encoded_len);
		} else {
			remark_len = remark_len.saturating_sub(encoded_len - target_length);
		}
	}
	build(remark_len)
}

/// Largest tip accepted by `Preservation::Preserve` for `call` from a
/// `MAX_SUPPLY`-funded signer, plus the corresponding signed extrinsic.
fn max_permitted_tipped_call(
	signer: &Dilithium65Pair,
	call: RuntimeCall,
	nonce: u32,
) -> (u128, UncheckedExtrinsic) {
	let probe_tip = MAX_SUPPLY - UNIT;
	let probe = signed_call(signer, call.clone(), nonce, probe_tip);
	let probe_len = probe.encode().len() as u32;
	let base_fee = pallet_transaction_payment::Pallet::<Runtime>::compute_fee(
		probe_len,
		&probe.get_dispatch_info(),
		0,
	);
	let max_tip = MAX_SUPPLY - base_fee - EXISTENTIAL_DEPOSIT;
	let xt = signed_call(signer, call, nonce, max_tip);
	assert_eq!(xt.encode().len() as u32, probe_len);
	(max_tip, xt)
}

fn enroll_high_security(account: &AccountId32, guardian: &AccountId32) {
	assert_ok!(ReversibleTransfers::set_high_security(
		RuntimeOrigin::signed(account.clone()),
		BlockNumberOrTimestamp::BlockNumber(MinDelayPeriodBlocks::get()),
		guardian.clone(),
	));
}

fn schedule_transfer(ward: &Dilithium65Pair, dest: &AccountId32, amount: u128, nonce: u32) -> H256 {
	let call =
		RuntimeCall::ReversibleTransfers(pallet_reversible_transfers::Call::schedule_transfer {
			dest: MultiAddress::Id(dest.clone()),
			amount,
		});
	let outcome = Executive::apply_extrinsic(signed_call(ward, call, nonce, 0))
		.expect("schedule_transfer must pass validation");
	assert_ok!(outcome);
	*pallet_reversible_transfers::PendingTransfersBySender::<Runtime>::get(account_of(ward))
		.last()
		.expect("scheduled transfer must be recorded")
}

#[test]
fn high_security_guardian_cancel_beats_max_tipped_block_stuffing_and_bands_stay_ordered() {
	let ward_pair = keypair(0xA1);
	let guardian_pair = keypair(0xB2);
	let attacker_pair = keypair(0xC3);
	let guardians_guardian = TestCommons::account_id(3);
	let attacker_dest = TestCommons::account_id(9);

	TestCommons::new_test_ext().execute_with(|| {
		let mut now = FIRST_BLOCK_TIME;
		Balances::make_free_balance_be(&account_of(&ward_pair), FUNDING);
		Balances::make_free_balance_be(&account_of(&guardian_pair), FUNDING);
		Balances::make_free_balance_be(&account_of(&attacker_pair), MAX_SUPPLY);

		begin_block(now);
		enroll_high_security(&account_of(&ward_pair), &account_of(&guardian_pair));
		enroll_high_security(&account_of(&guardian_pair), &guardians_guardian);

		let tx_id = schedule_transfer(&ward_pair, &attacker_dest, STOLEN_AMOUNT, 0);
		end_block();

		let cancel_call =
			RuntimeCall::ReversibleTransfers(pallet_reversible_transfers::Call::cancel { tx_id });
		let recover_call =
			RuntimeCall::ReversibleTransfers(pallet_reversible_transfers::Call::recover_funds {
				account: account_of(&ward_pair),
			});
		let batch_call = RuntimeCall::Utility(pallet_utility::Call::batch_all {
			calls: vec![cancel_call.clone(), recover_call.clone()],
		});

		// Zero-tip policy remains enforced even on guardian interventions.
		let tipped_cancel = signed_call(&guardian_pair, cancel_call.clone(), 0, 1);
		assert_eq!(
			pool_validate(&tipped_cancel).unwrap_err(),
			TransactionValidityError::Invalid(InvalidTransaction::Custom(
				HIGH_SECURITY_TIP_FORBIDDEN
			))
		);

		let guardian_cancel = signed_call(&guardian_pair, cancel_call, 0, 0);
		let guardian_recover = signed_call(&guardian_pair, recover_call, 0, 0);
		let guardian_batch = signed_call(&guardian_pair, batch_call, 0, 0);

		let target_length = normal_length_limit() - 1024;
		assert!(target_length + guardian_cancel.encode().len() > normal_length_limit());
		let probe_filler = filler_extrinsic(&attacker_pair, 0, MAX_SUPPLY - UNIT, target_length);
		let (max_filler_tip, max_tipped_filler) =
			max_permitted_tipped_call(&attacker_pair, probe_filler.function.clone(), 0);
		let over_tipped_filler =
			signed_call(&attacker_pair, probe_filler.function, 0, max_filler_tip + 1);
		assert_eq!(
			pool_validate(&over_tipped_filler).unwrap_err(),
			TransactionValidityError::Invalid(InvalidTransaction::Payment)
		);

		// Small ordinary calls (high max_tx_per_block) are bounded the same way,
		// while preserving strict ordering within the ordinary band.
		let small_remark = RuntimeCall::System(frame_system::Call::remark { remark: vec![] });
		let (max_small_tip, max_tipped_small) =
			max_permitted_tipped_call(&attacker_pair, small_remark.clone(), 0);
		let over_tipped_small =
			signed_call(&attacker_pair, small_remark.clone(), 0, max_small_tip + 1);
		assert_eq!(
			pool_validate(&over_tipped_small).unwrap_err(),
			TransactionValidityError::Invalid(InvalidTransaction::Payment)
		);

		let small_p0 = validated_priority(&signed_call(&attacker_pair, small_remark.clone(), 0, 0));
		let small_p1 =
			validated_priority(&signed_call(&attacker_pair, small_remark.clone(), 0, UNIT));
		let small_p10 =
			validated_priority(&signed_call(&attacker_pair, small_remark, 0, 10 * UNIT));
		let small_pmax = validated_priority(&max_tipped_small);
		let filler_pmax = validated_priority(&max_tipped_filler);

		assert!(small_p0 > 0);
		assert!(small_p0 < small_p1);
		assert!(small_p1 < small_p10);
		assert!(small_p10 < small_pmax);
		assert_eq!(small_pmax, MAX_PAYMENT_PRIORITY);
		assert_eq!(filler_pmax, MAX_PAYMENT_PRIORITY);
		assert!(MAX_PAYMENT_PRIORITY < HIGH_SECURITY_GUARDIAN_PRIORITY);

		// Relative ordering is also preserved inside the guardian band, with every
		// intervention sitting strictly above the maximum permitted normal tip.
		let batch_priority = validated_priority(&guardian_batch);
		let recover_priority = validated_priority(&guardian_recover);
		let cancel_priority = validated_priority(&guardian_cancel);
		assert!(batch_priority > HIGH_SECURITY_GUARDIAN_PRIORITY);
		assert!(batch_priority < recover_priority);
		assert!(recover_priority < cancel_priority);
		assert!(cancel_priority < TransactionPriority::MAX);
		assert!(batch_priority > filler_pmax);

		// Priority-ordered block inclusion lands the cancel before the max-tipped filler.
		now += BLOCK_TIME;
		begin_block(now);
		let outcome = Executive::apply_extrinsic(guardian_cancel)
			.expect("guardian cancel must pass validation");
		assert_ok!(outcome);
		assert!(pallet_reversible_transfers::PendingTransfers::<Runtime>::get(tx_id).is_none());

		assert_eq!(
			Executive::apply_extrinsic(max_tipped_filler).unwrap_err(),
			TransactionValidityError::Invalid(InvalidTransaction::ExhaustsResources)
		);
		end_block();

		// Advancing past the delay executes nothing.
		for _ in 0..=MinDelayPeriodBlocks::get() {
			now += BLOCK_TIME;
			begin_block(now);
			end_block();
		}
		assert_eq!(Balances::free_balance(&attacker_dest), 0);
	});
}

#[test]
fn high_security_guardian_recover_funds_and_batch_beat_tipped_block_stuffing() {
	let ward_one_pair = keypair(0xA1);
	let ward_two_pair = keypair(0xA2);
	let guardian_pair = keypair(0xB2);
	let attacker_pair = keypair(0xC3);
	let guardians_guardian = TestCommons::account_id(3);
	let attacker_dest = TestCommons::account_id(9);

	TestCommons::new_test_ext().execute_with(|| {
		let mut now = FIRST_BLOCK_TIME;
		for pair in [&ward_one_pair, &ward_two_pair, &guardian_pair, &attacker_pair] {
			Balances::make_free_balance_be(&account_of(pair), FUNDING);
		}
		begin_block(now);
		enroll_high_security(&account_of(&ward_one_pair), &account_of(&guardian_pair));
		enroll_high_security(&account_of(&ward_two_pair), &account_of(&guardian_pair));
		enroll_high_security(&account_of(&guardian_pair), &guardians_guardian);

		let tx_one = schedule_transfer(&ward_one_pair, &attacker_dest, STOLEN_AMOUNT, 0);
		let tx_two = schedule_transfer(&ward_two_pair, &attacker_dest, STOLEN_AMOUNT, 0);
		end_block();

		let target_length = normal_length_limit() - 1024;
		let tipped_filler = filler_extrinsic(&attacker_pair, 0, 10 * UNIT, target_length);
		let filler_priority = validated_priority(&tipped_filler);

		// Direct recover_funds beats the tipped filler.
		let recover_one =
			RuntimeCall::ReversibleTransfers(pallet_reversible_transfers::Call::recover_funds {
				account: account_of(&ward_one_pair),
			});
		let recover_one_xt = signed_call(&guardian_pair, recover_one, 0, 0);
		assert!(validated_priority(&recover_one_xt) >= HIGH_SECURITY_GUARDIAN_PRIORITY);
		assert!(validated_priority(&recover_one_xt) > filler_priority);

		// A flat batch_all of cancel + recover_funds beats the tipped filler and
		// stops both wards' pending thefts in a single extrinsic.
		let batch_call = RuntimeCall::Utility(pallet_utility::Call::batch_all {
			calls: vec![
				RuntimeCall::ReversibleTransfers(pallet_reversible_transfers::Call::cancel {
					tx_id: tx_one,
				}),
				RuntimeCall::ReversibleTransfers(
					pallet_reversible_transfers::Call::recover_funds {
						account: account_of(&ward_two_pair),
					},
				),
			],
		});
		let batch_xt = signed_call(&guardian_pair, batch_call, 0, 0);
		assert!(validated_priority(&batch_xt) >= HIGH_SECURITY_GUARDIAN_PRIORITY);
		assert!(validated_priority(&batch_xt) > filler_priority);

		now += BLOCK_TIME;
		begin_block(now);
		let outcome =
			Executive::apply_extrinsic(batch_xt).expect("guardian batch_all must pass validation");
		assert_ok!(outcome);
		assert!(pallet_reversible_transfers::PendingTransfers::<Runtime>::get(tx_one).is_none());
		assert!(pallet_reversible_transfers::PendingTransfers::<Runtime>::get(tx_two).is_none());
		assert_eq!(Balances::free_balance(&account_of(&ward_two_pair)), 0);
		end_block();

		// Subsequent recover_funds on ward_one (now with zero pending transfers)
		// still receives guardian priority to sweep remaining free balance.
		let sweep_one =
			RuntimeCall::ReversibleTransfers(pallet_reversible_transfers::Call::recover_funds {
				account: account_of(&ward_one_pair),
			});
		let sweep_one_xt = signed_call(&guardian_pair, sweep_one.clone(), 1, 0);
		assert!(validated_priority(&sweep_one_xt) >= HIGH_SECURITY_GUARDIAN_PRIORITY);

		now += BLOCK_TIME;
		begin_block(now);
		let outcome = Executive::apply_extrinsic(sweep_one_xt)
			.expect("guardian recover_funds sweep must pass validation");
		assert_ok!(outcome);
		assert_eq!(Balances::free_balance(&account_of(&ward_one_pair)), 0);
		end_block();

		// Once ward_one is emptied, another recover_funds has no live rescue state
		// and is rejected at pool admission rather than keeping the boost.
		let empty_sweep = signed_call(&guardian_pair, sweep_one, 2, 0);
		assert_eq!(
			pool_validate(&empty_sweep).unwrap_err(),
			TransactionValidityError::Invalid(InvalidTransaction::Custom(
				HIGH_SECURITY_INTERVENTION_EMPTY
			))
		);
	});
}

/// Pool-level regression: an attacker queues a full quota of `recover_funds`
/// copies against a funded decoy ward (lighter than the victim guardian's
/// 2-leaf intervention batch so the attacker's copies outrank it in the pool).
/// Nonce 0 consumes the decoy balance; nonce 1 is rejected at inclusion as
/// empty without spending block space or advancing the nonce (blocking nonces
/// 2..16), so the real guardian's intervention lands in the same block.
#[test]
fn queued_empty_recoveries_cannot_crowd_out_real_guardian_intervention() {
	let ward_pair = keypair(0xA1);
	let guardian_pair = keypair(0xB2);
	let decoy_ward_pair = keypair(0xC3);
	let attacker_guardian_pair = keypair(0xD4);
	let guardians_guardian = TestCommons::account_id(3);
	let attacker_backup = TestCommons::account_id(4);
	let attacker_dest = TestCommons::account_id(9);
	let empty_err = TransactionValidityError::Invalid(InvalidTransaction::Custom(
		HIGH_SECURITY_INTERVENTION_EMPTY,
	));

	TestCommons::new_test_ext().execute_with(|| {
		let mut now = FIRST_BLOCK_TIME;
		for pair in [&ward_pair, &guardian_pair, &attacker_guardian_pair] {
			Balances::make_free_balance_be(&account_of(pair), FUNDING);
		}
		Balances::make_free_balance_be(&account_of(&decoy_ward_pair), 10 * UNIT);

		begin_block(now);
		enroll_high_security(&account_of(&ward_pair), &account_of(&guardian_pair));
		enroll_high_security(&account_of(&guardian_pair), &guardians_guardian);
		enroll_high_security(&account_of(&decoy_ward_pair), &account_of(&attacker_guardian_pair));
		enroll_high_security(&account_of(&attacker_guardian_pair), &attacker_backup);

		let stolen_tx = schedule_transfer(&ward_pair, &attacker_dest, STOLEN_AMOUNT, 0);
		end_block();

		// On the parent block, the attacker queues 16 copies of recover_funds(decoy_ward)
		// while decoy_ward still holds sweepable balance.
		let decoy_recover =
			RuntimeCall::ReversibleTransfers(pallet_reversible_transfers::Call::recover_funds {
				account: account_of(&decoy_ward_pair),
			});
		let mut queued_copies = Vec::new();
		for nonce in 0..16u32 {
			let xt = signed_call(&attacker_guardian_pair, decoy_recover.clone(), nonce, 0);
			let validity = pool_validate(&xt).expect("decoy ward still has balance on parent");
			assert!(validity.priority >= HIGH_SECURITY_GUARDIAN_PRIORITY);
			assert_eq!(validity.requires.is_empty(), nonce == 0);
			queued_copies.push((validity.priority, xt));
		}

		// The real guardian submits a heavier 2-leaf cancel + recover_funds batch.
		let real_batch = RuntimeCall::Utility(pallet_utility::Call::batch_all {
			calls: vec![
				RuntimeCall::ReversibleTransfers(pallet_reversible_transfers::Call::cancel {
					tx_id: stolen_tx,
				}),
				RuntimeCall::ReversibleTransfers(
					pallet_reversible_transfers::Call::recover_funds {
						account: account_of(&ward_pair),
					},
				),
			],
		});
		let real_xt = signed_call(&guardian_pair, real_batch, 0, 0);
		let real_priority = validated_priority(&real_xt);
		assert!(real_priority >= HIGH_SECURITY_GUARDIAN_PRIORITY);
		assert!(
			queued_copies[0].0 > real_priority,
			"lighter single recover_funds outranks the 2-leaf batch in the pool"
		);

		// Build the next block in descending ready-pool priority order:
		// 1. attacker nonce 0 wins first, sweeps decoy_ward, unlocks attacker nonce 1.
		// 2. attacker nonce 1 (still higher priority than real_xt) fails inclusion with
		//    HIGH_SECURITY_INTERVENTION_EMPTY; nonce stays 1 so nonces 2..16 stay locked.
		// 3. real_xt runs next in the same block and rescues the ward.
		now += BLOCK_TIME;
		begin_block(now);
		let mut attacker_next_ready = 0usize;
		let mut real_included = false;
		let mut attacker_rejected = 0usize;

		while !real_included {
			let attacker_candidate = (attacker_next_ready < queued_copies.len())
				.then(|| queued_copies[attacker_next_ready].0);
			if attacker_candidate.is_some_and(|priority| priority >= real_priority) {
				let xt = queued_copies[attacker_next_ready].1.clone();
				match Executive::apply_extrinsic(xt) {
					Ok(outcome) => {
						assert_ok!(outcome);
						attacker_next_ready += 1;
					},
					Err(err) => {
						assert_eq!(err, empty_err);
						attacker_rejected += 1;
						// Nonce did not advance, so the rest of the attacker's queue is blocked.
						attacker_next_ready = queued_copies.len();
					},
				}
			} else {
				let outcome = Executive::apply_extrinsic(real_xt.clone())
					.expect("real guardian intervention must land in the same block");
				assert_ok!(outcome);
				real_included = true;
			}
		}
		end_block();

		assert_eq!(attacker_rejected, 1);
		assert_eq!(System::account_nonce(account_of(&attacker_guardian_pair)), 1);
		assert_eq!(
			pallet_reversible_transfers::HighSecurityTxQuota::<Runtime>::get(account_of(
				&attacker_guardian_pair
			))
			.len(),
			1
		);
		assert!(pallet_reversible_transfers::PendingTransfers::<Runtime>::get(stolen_tx).is_none());
		assert_eq!(Balances::free_balance(&account_of(&ward_pair)), 0);

		// On the next block, empty recover_funds is rejected immediately at pool admission.
		let post_sweep_empty = signed_call(&attacker_guardian_pair, decoy_recover, 1, 0);
		assert_eq!(pool_validate(&post_sweep_empty).unwrap_err(), empty_err);
	});
}

#[test]
fn unauthorized_stale_duplicate_mixed_and_non_hs_calls_behave_as_expected() {
	let ward_pair = keypair(0xA1);
	let hs_guardian_pair = keypair(0xB2);
	let plain_guardian_pair = keypair(0xD4);
	let plain_ward_pair = keypair(0xE5);
	let attacker_dest = TestCommons::account_id(9);
	let empty_err = TransactionValidityError::Invalid(InvalidTransaction::Custom(
		HIGH_SECURITY_INTERVENTION_EMPTY,
	));

	TestCommons::new_test_ext().execute_with(|| {
		let mut now = FIRST_BLOCK_TIME;
		for pair in [&ward_pair, &hs_guardian_pair, &plain_guardian_pair, &plain_ward_pair] {
			Balances::make_free_balance_be(&account_of(pair), FUNDING);
		}
		begin_block(now);
		enroll_high_security(&account_of(&ward_pair), &account_of(&hs_guardian_pair));
		enroll_high_security(&account_of(&hs_guardian_pair), &account_of(&plain_guardian_pair));
		enroll_high_security(&account_of(&plain_ward_pair), &account_of(&plain_guardian_pair));

		let hs_tx = schedule_transfer(&ward_pair, &attacker_dest, STOLEN_AMOUNT, 0);
		let plain_tx = schedule_transfer(&plain_ward_pair, &attacker_dest, STOLEN_AMOUNT, 0);
		end_block();

		let cancel_hs =
			RuntimeCall::ReversibleTransfers(pallet_reversible_transfers::Call::cancel {
				tx_id: hs_tx,
			});
		let recover_ward =
			RuntimeCall::ReversibleTransfers(pallet_reversible_transfers::Call::recover_funds {
				account: account_of(&ward_pair),
			});
		let schedule_call = RuntimeCall::ReversibleTransfers(
			pallet_reversible_transfers::Call::schedule_transfer {
				dest: MultiAddress::Id(attacker_dest),
				amount: UNIT,
			},
		);

		// Unauthorized, empty, or duplicate-target HS intervention calls are rejected.
		let rejected_hs_interventions = [
			RuntimeCall::ReversibleTransfers(pallet_reversible_transfers::Call::cancel {
				tx_id: H256::zero(),
			}),
			RuntimeCall::ReversibleTransfers(pallet_reversible_transfers::Call::cancel {
				tx_id: plain_tx,
			}),
			RuntimeCall::ReversibleTransfers(pallet_reversible_transfers::Call::recover_funds {
				account: account_of(&plain_ward_pair),
			}),
			RuntimeCall::Utility(pallet_utility::Call::batch_all {
				calls: vec![cancel_hs.clone(), cancel_hs.clone()],
			}),
			RuntimeCall::Utility(pallet_utility::Call::batch_all {
				calls: vec![recover_ward.clone(), recover_ward.clone()],
			}),
			RuntimeCall::Utility(pallet_utility::Call::batch_all {
				calls: vec![recover_ward, cancel_hs.clone()],
			}),
		];
		for call in rejected_hs_interventions {
			let xt = signed_call(&hs_guardian_pair, call, 0, 0);
			assert_eq!(pool_validate(&xt).unwrap_err(), empty_err);
		}

		// Ward cannot pass or get boosted priority trying to cancel its own HS transfer.
		let ward_self_cancel = signed_call(&ward_pair, cancel_hs.clone(), 1, 0);
		assert_eq!(pool_validate(&ward_self_cancel).unwrap_err(), empty_err);

		// Queued duplicate cancel(hs_tx): nonce 0 succeeds, nonce 1 is rejected at inclusion.
		let cancel_n0 = signed_call(&hs_guardian_pair, cancel_hs.clone(), 0, 0);
		let cancel_n1 = signed_call(&hs_guardian_pair, cancel_hs.clone(), 1, 0);
		assert!(validated_priority(&cancel_n0) >= HIGH_SECURITY_GUARDIAN_PRIORITY);
		assert!(validated_priority(&cancel_n1) >= HIGH_SECURITY_GUARDIAN_PRIORITY);

		now += BLOCK_TIME;
		begin_block(now);
		assert_ok!(Executive::apply_extrinsic(cancel_n0).expect("first cancel succeeds"));
		assert_eq!(Executive::apply_extrinsic(cancel_n1).unwrap_err(), empty_err);
		end_block();

		// schedule_transfer and mixed batches stay admitted in the ordinary priority band.
		let hs_unboosted = [
			schedule_call.clone(),
			RuntimeCall::Utility(pallet_utility::Call::batch_all {
				calls: vec![cancel_hs, schedule_call],
			}),
		];
		for call in hs_unboosted {
			let xt = signed_call(&hs_guardian_pair, call, 1, 0);
			assert!(validated_priority(&xt) <= MAX_PAYMENT_PRIORITY);
		}

		// Plain (non-high-security) guardians can tip and stay in the ordinary band.
		let plain_cancel = signed_call(
			&plain_guardian_pair,
			RuntimeCall::ReversibleTransfers(pallet_reversible_transfers::Call::cancel {
				tx_id: plain_tx,
			}),
			0,
			0,
		);
		assert!(validated_priority(&plain_cancel) <= MAX_PAYMENT_PRIORITY);
	});
}

/// Regression: when an attacker drains a ward down to `free == EXISTENTIAL_DEPOSIT`
/// with a single `schedule_transfer` (`providers == 1`, `consumers == 1`), the
/// canonical atomic `batch_all([cancel(tx), recover_funds(ward)])` must still
/// receive guardian priority and sweep the remaining ED at dispatch once `cancel`
/// clears the hold.
#[test]
fn batch_cancel_then_recover_funds_is_boosted_when_ward_has_only_existential_deposit() {
	let ward_pair = keypair(0xA1);
	let guardian_pair = keypair(0xB2);
	let guardians_guardian = TestCommons::account_id(3);
	let attacker_dest = TestCommons::account_id(9);

	TestCommons::new_test_ext().execute_with(|| {
		let mut now = FIRST_BLOCK_TIME;
		let ward = account_of(&ward_pair);
		let guardian = account_of(&guardian_pair);
		Balances::make_free_balance_be(&ward, FUNDING);
		Balances::make_free_balance_be(&guardian, FUNDING);

		begin_block(now);
		enroll_high_security(&ward, &guardian);
		enroll_high_security(&guardian, &guardians_guardian);

		let stolen = FUNDING - EXISTENTIAL_DEPOSIT;
		assert_ok!(ReversibleTransfers::schedule_transfer(
			RuntimeOrigin::signed(ward.clone()),
			MultiAddress::Id(attacker_dest),
			stolen,
		));
		let tx_id = pallet_reversible_transfers::PendingTransfersBySender::<Runtime>::get(&ward)[0];
		end_block();

		assert_eq!(Balances::free_balance(&ward), EXISTENTIAL_DEPOSIT);
		assert_eq!(Balances::reserved_balance(&ward), stolen);
		assert_eq!(System::providers(&ward), 1);
		assert_eq!(System::consumers(&ward), 1);

		let rescue_batch = RuntimeCall::Utility(pallet_utility::Call::batch_all {
			calls: vec![
				RuntimeCall::ReversibleTransfers(pallet_reversible_transfers::Call::cancel {
					tx_id,
				}),
				RuntimeCall::ReversibleTransfers(
					pallet_reversible_transfers::Call::recover_funds { account: ward.clone() },
				),
			],
		});
		let rescue_xt = signed_call(&guardian_pair, rescue_batch, 0, 0);
		assert!(validated_priority(&rescue_xt) >= HIGH_SECURITY_GUARDIAN_PRIORITY);

		now += BLOCK_TIME;
		begin_block(now);
		assert_ok!(Executive::apply_extrinsic(rescue_xt).expect("atomic rescue must be included"));
		end_block();

		assert!(pallet_reversible_transfers::PendingTransfers::<Runtime>::get(tx_id).is_none());
		assert_eq!(Balances::free_balance(&ward), 0);
		assert_eq!(Balances::reserved_balance(&ward), 0);
	});
}
