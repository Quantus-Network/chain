//! A high-security guardian cannot attach a tip, so its authorized `cancel` and
//! `recover_funds` calls (direct or batched in `Utility::batch_all`) receive a
//! priority boost that beats normal-class block stuffing.

use crate::common::TestCommons;
use codec::Encode;
use frame_support::{
	assert_ok,
	dispatch::DispatchClass,
	pallet_prelude::{InvalidTransaction, TransactionValidityError},
	traits::Currency,
};
use qp_dilithium_crypto::Dilithium65Pair;
use qp_scheduler::BlockNumberOrTimestamp;
use qp_wormhole::POW_ENGINE_ID;
use quantus_runtime::{
	configs::{MinDelayPeriodBlocks, RuntimeBlockLength},
	transaction_extensions::{HIGH_SECURITY_GUARDIAN_PRIORITY, HIGH_SECURITY_TIP_FORBIDDEN},
	Balances, Executive, Header, ReversibleTransfers, Runtime, RuntimeCall, RuntimeOrigin, System,
	UncheckedExtrinsic, UNIT,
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
fn high_security_guardian_cancel_beats_tipped_block_stuffing() {
	let ward_pair = keypair(0xA1);
	let guardian_pair = keypair(0xB2);
	let attacker_pair = keypair(0xC3);
	let guardians_guardian = TestCommons::account_id(3);
	let attacker_dest = TestCommons::account_id(9);

	TestCommons::new_test_ext().execute_with(|| {
		let mut now = FIRST_BLOCK_TIME;
		for pair in [&ward_pair, &guardian_pair, &attacker_pair] {
			Balances::make_free_balance_be(&account_of(pair), FUNDING);
		}
		begin_block(now);
		enroll_high_security(&account_of(&ward_pair), &account_of(&guardian_pair));
		enroll_high_security(&account_of(&guardian_pair), &guardians_guardian);

		let tx_id = schedule_transfer(&ward_pair, &attacker_dest, STOLEN_AMOUNT, 0);
		end_block();

		let cancel_call =
			RuntimeCall::ReversibleTransfers(pallet_reversible_transfers::Call::cancel { tx_id });

		// Zero-tip policy remains enforced even on guardian interventions.
		let tipped_cancel = signed_call(&guardian_pair, cancel_call.clone(), 0, 1);
		assert_eq!(
			pool_validate(&tipped_cancel).unwrap_err(),
			TransactionValidityError::Invalid(InvalidTransaction::Custom(
				HIGH_SECURITY_TIP_FORBIDDEN
			))
		);

		let guardian_cancel = signed_call(&guardian_pair, cancel_call, 0, 0);
		let target_length = normal_length_limit() - 1024;
		assert!(target_length + guardian_cancel.encode().len() > normal_length_limit());
		let tipped_filler = filler_extrinsic(&attacker_pair, 0, 10 * UNIT, target_length);

		let cancel_priority = validated_priority(&guardian_cancel);
		let filler_priority = validated_priority(&tipped_filler);
		assert!(cancel_priority >= HIGH_SECURITY_GUARDIAN_PRIORITY);
		assert!(cancel_priority > filler_priority);

		// Priority-ordered block inclusion lands the cancel before the filler.
		now += BLOCK_TIME;
		begin_block(now);
		let outcome = Executive::apply_extrinsic(guardian_cancel)
			.expect("guardian cancel must pass validation");
		assert_ok!(outcome);
		assert!(pallet_reversible_transfers::PendingTransfers::<Runtime>::get(tx_id).is_none());

		assert_eq!(
			Executive::apply_extrinsic(tipped_filler).unwrap_err(),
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
		let sweep_one_xt = signed_call(&guardian_pair, sweep_one, 1, 0);
		assert!(validated_priority(&sweep_one_xt) >= HIGH_SECURITY_GUARDIAN_PRIORITY);

		now += BLOCK_TIME;
		begin_block(now);
		let outcome = Executive::apply_extrinsic(sweep_one_xt)
			.expect("guardian recover_funds sweep must pass validation");
		assert_ok!(outcome);
		assert_eq!(Balances::free_balance(&account_of(&ward_one_pair)), 0);
		end_block();
	});
}

#[test]
fn unauthorized_mixed_and_non_hs_calls_do_not_get_guardian_priority() {
	let ward_pair = keypair(0xA1);
	let hs_guardian_pair = keypair(0xB2);
	let plain_guardian_pair = keypair(0xD4);
	let plain_ward_pair = keypair(0xE5);
	let attacker_dest = TestCommons::account_id(9);

	TestCommons::new_test_ext().execute_with(|| {
		for pair in [&ward_pair, &hs_guardian_pair, &plain_guardian_pair, &plain_ward_pair] {
			Balances::make_free_balance_be(&account_of(pair), FUNDING);
		}
		begin_block(FIRST_BLOCK_TIME);
		enroll_high_security(&account_of(&ward_pair), &account_of(&hs_guardian_pair));
		enroll_high_security(&account_of(&hs_guardian_pair), &account_of(&plain_guardian_pair));
		enroll_high_security(&account_of(&plain_ward_pair), &account_of(&plain_guardian_pair));

		let hs_tx = schedule_transfer(&ward_pair, &attacker_dest, STOLEN_AMOUNT, 0);
		let plain_tx = schedule_transfer(&plain_ward_pair, &attacker_dest, STOLEN_AMOUNT, 0);
		end_block();

		let schedule_call = RuntimeCall::ReversibleTransfers(
			pallet_reversible_transfers::Call::schedule_transfer {
				dest: MultiAddress::Id(attacker_dest),
				amount: UNIT,
			},
		);
		let hs_unboosted = [
			RuntimeCall::ReversibleTransfers(pallet_reversible_transfers::Call::cancel {
				tx_id: H256::zero(),
			}),
			RuntimeCall::ReversibleTransfers(pallet_reversible_transfers::Call::cancel {
				tx_id: plain_tx,
			}),
			RuntimeCall::ReversibleTransfers(pallet_reversible_transfers::Call::recover_funds {
				account: account_of(&plain_ward_pair),
			}),
			schedule_call.clone(),
			RuntimeCall::Utility(pallet_utility::Call::batch_all {
				calls: vec![
					RuntimeCall::ReversibleTransfers(pallet_reversible_transfers::Call::cancel {
						tx_id: hs_tx,
					}),
					schedule_call,
				],
			}),
		];
		for call in hs_unboosted {
			let xt = signed_call(&hs_guardian_pair, call, 0, 0);
			assert!(validated_priority(&xt) < HIGH_SECURITY_GUARDIAN_PRIORITY);
		}

		// Ward cannot get boosted priority trying to cancel its own HS transfer.
		let ward_self_cancel = signed_call(
			&ward_pair,
			RuntimeCall::ReversibleTransfers(pallet_reversible_transfers::Call::cancel {
				tx_id: hs_tx,
			}),
			1,
			0,
		);
		assert!(validated_priority(&ward_self_cancel) < HIGH_SECURITY_GUARDIAN_PRIORITY);

		// Plain (non-high-security) guardians can tip and stay unboosted.
		let plain_cancel = signed_call(
			&plain_guardian_pair,
			RuntimeCall::ReversibleTransfers(pallet_reversible_transfers::Call::cancel {
				tx_id: plain_tx,
			}),
			0,
			0,
		);
		assert!(validated_priority(&plain_cancel) < HIGH_SECURITY_GUARDIAN_PRIORITY);
	});
}
