//! End-to-end tests: extrinsics signed with SLH-DSA-SHA2-256s through the full
//! runtime transaction pipeline (`Executive::apply_extrinsic` with all `TxExtension`s).

use crate::common::TestCommons;
use codec::Encode;
use frame_support::{assert_ok, dispatch::GetDispatchInfo, traits::Currency};
use qp_dilithium_crypto::SlhDsa256sPair;
use qp_scheduler::BlockNumberOrTimestamp;
use quantus_runtime::{
	configs::{
		MinDelayPeriodBlocks, MAX_HIGH_SECURITY_EXTRINSIC_LEN, MAX_HIGH_SECURITY_INCLUSION_FEE,
	},
	Balances, BalancesCall, Executive, ReversibleTransfers, Runtime, RuntimeCall, RuntimeOrigin,
	System, UncheckedExtrinsic, UNIT,
};
use sp_core::Pair;
use sp_runtime::{traits::IdentifyAccount, AccountId32, MultiAddress};

fn test_ext(account: &AccountId32) -> sp_io::TestExternalities {
	use quantus_runtime::BuildStorage;

	let storage = frame_system::GenesisConfig::<Runtime>::default().build_storage().unwrap();
	let mut ext = sp_io::TestExternalities::new(storage);
	ext.execute_with(|| {
		Balances::make_free_balance_be(account, 1000 * UNIT);
		System::set_block_number(1);
	});
	ext
}

fn signed_transfer(
	pair: &SlhDsa256sPair,
	sender: AccountId32,
	dest: AccountId32,
	value: u128,
	nonce: u32,
) -> UncheckedExtrinsic {
	let call: RuntimeCall =
		BalancesCall::transfer_keep_alive { dest: MultiAddress::Id(dest), value }.into();
	TestCommons::signed_extrinsic_with(pair, sender, call, nonce, 0)
}

#[test]
fn slh_dsa_256s_extrinsic_accepted_by_runtime() {
	let pair = SlhDsa256sPair::from_seed_slice(&[42u8; 32]).expect("valid seed");
	let account = pair.public().into_account();
	let mut ext = test_ext(&account);

	ext.execute_with(|| {
		let dest = AccountId32::new([9u8; 32]);
		let extrinsic = signed_transfer(&pair, account.clone(), dest.clone(), 10 * UNIT, 0);

		let outcome = Executive::apply_extrinsic(extrinsic)
			.expect("SLH-DSA-SHA2-256s signed extrinsic should pass validation");
		assert_ok!(outcome);
		assert_eq!(Balances::free_balance(&dest), 10 * UNIT);
	});
}

#[test]
fn slh_dsa_256s_extrinsic_wrong_signer_rejected() {
	let pair = SlhDsa256sPair::from_seed_slice(&[42u8; 32]).expect("valid seed");
	let account = pair.public().into_account();
	let mut ext = test_ext(&account);

	ext.execute_with(|| {
		let impostor = AccountId32::new([7u8; 32]);
		let dest = AccountId32::new([9u8; 32]);
		let extrinsic = signed_transfer(&pair, impostor, dest, 10 * UNIT, 0);

		assert!(
			Executive::apply_extrinsic(extrinsic).is_err(),
			"extrinsic with mismatched signer must be rejected"
		);
	});
}

#[test]
fn slh_dsa_256s_high_security_calls_fit_length_and_fee_ceilings() {
	let pair = SlhDsa256sPair::from_seed_slice(&[43u8; 32]).expect("valid seed");
	let account = pair.public().into_account();
	let guardian = AccountId32::new([8u8; 32]);
	let recipient = AccountId32::new([9u8; 32]);
	let mut ext = test_ext(&account);

	ext.execute_with(|| {
		assert_ok!(ReversibleTransfers::set_high_security(
			RuntimeOrigin::signed(account.clone()),
			BlockNumberOrTimestamp::BlockNumber(MinDelayPeriodBlocks::get()),
			guardian.clone(),
		));

		let schedule_call = RuntimeCall::ReversibleTransfers(
			pallet_reversible_transfers::Call::schedule_transfer {
				dest: MultiAddress::Id(recipient.clone()),
				amount: 10 * UNIT,
			},
		);
		let cancel_call =
			RuntimeCall::ReversibleTransfers(pallet_reversible_transfers::Call::cancel {
				tx_id: sp_core::H256::repeat_byte(0xAA),
			});
		let recover_call =
			RuntimeCall::ReversibleTransfers(pallet_reversible_transfers::Call::recover_funds {
				account: account.clone(),
			});

		let scheduled_extrinsic = TestCommons::signed_extrinsic_with(
			&pair,
			account.clone(),
			schedule_call.clone(),
			0,
			0,
		);
		let sp_runtime::generic::Preamble::Signed(_, signature, tx_ext) =
			scheduled_extrinsic.preamble.clone()
		else {
			unreachable!("signed_extrinsic_with always produces Preamble::Signed");
		};
		assert_ok!(Executive::apply_extrinsic(scheduled_extrinsic)
			.expect("SLH-DSA-SHA2-256s high-security schedule_transfer must be admitted"));
		assert_eq!(
			pallet_reversible_transfers::PendingTransfersBySender::<Runtime>::get(&account).len(),
			1
		);

		let batch16 = |leaf: RuntimeCall| {
			RuntimeCall::Utility(pallet_utility::Call::batch_all { calls: vec![leaf; 16] })
		};
		let measure = |call: RuntimeCall| {
			let xt = UncheckedExtrinsic::new_signed(
				call,
				MultiAddress::Id(account.clone()),
				signature.clone(),
				tx_ext.clone(),
			);
			let len = xt.encode().len() as u32;
			let fee = pallet_transaction_payment::Pallet::<Runtime>::compute_fee(
				len,
				&xt.get_dispatch_info(),
				0,
			);
			(len, fee)
		};

		for (name, call) in [
			("schedule_transfer", schedule_call),
			("cancel", cancel_call),
			("recover_funds", recover_call),
		] {
			let (leaf_len, leaf_fee) = measure(call.clone());
			assert!(
				leaf_len <= MAX_HIGH_SECURITY_EXTRINSIC_LEN,
				"SLH-DSA-SHA2-256s {name} length {leaf_len} exceeds cap {MAX_HIGH_SECURITY_EXTRINSIC_LEN}"
			);
			assert!(
				leaf_fee.saturating_mul(2) <= MAX_HIGH_SECURITY_INCLUSION_FEE,
				"SLH-DSA-SHA2-256s {name} must clear fee ceiling with 2x headroom: fee {leaf_fee}"
			);

			let (batch_len, batch_fee) = measure(batch16(call));
			assert!(
				batch_len <= MAX_HIGH_SECURITY_EXTRINSIC_LEN,
				"SLH-DSA-SHA2-256s 16-leaf {name} batch length {batch_len} exceeds cap {MAX_HIGH_SECURITY_EXTRINSIC_LEN}"
			);
			assert!(
				batch_fee <= MAX_HIGH_SECURITY_INCLUSION_FEE,
				"SLH-DSA-SHA2-256s 16-leaf {name} batch fee {batch_fee} exceeds ceiling {MAX_HIGH_SECURITY_INCLUSION_FEE}"
			);
		}
	});
}
