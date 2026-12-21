//! End-to-end tests: extrinsics signed with ML-DSA-65 through the full runtime
//! transaction pipeline (`Executive::apply_extrinsic` with all `TxExtension`s).

use crate::common::TestCommons;
use codec::Encode;
use frame_support::{
	assert_ok,
	dispatch::{GetDispatchInfo, Pays, PostDispatchInfo},
	traits::Currency,
	weights::Weight,
};
use qp_dilithium_crypto::Dilithium65Pair;
use quantus_runtime::{
	transaction_extensions::{ReversibleTransactionExtension, WormholeProofRecorderExtension},
	Balances, BalancesCall, Executive, Runtime, RuntimeCall, RuntimeEvent, System,
	UncheckedExtrinsic, UNIT,
};
use sp_core::Pair;
use sp_runtime::{
	traits::{IdentifyAccount, TransactionExtension},
	AccountId32, MultiAddress,
};

fn test_ext(account: &AccountId32) -> sp_io::TestExternalities {
	use quantus_runtime::BuildStorage;

	let t = frame_system::GenesisConfig::<Runtime>::default().build_storage().unwrap();
	let mut ext = sp_io::TestExternalities::new(t);
	ext.execute_with(|| {
		Balances::make_free_balance_be(account, 1000 * UNIT);
		System::set_block_number(1);
	});
	ext
}

/// Build a `transfer_keep_alive` extrinsic signed by `pair`, claiming `sender`
/// as the transaction origin.
fn signed_transfer(
	pair: &Dilithium65Pair,
	sender: AccountId32,
	dest: AccountId32,
	value: u128,
	nonce: u32,
) -> UncheckedExtrinsic {
	let call: RuntimeCall =
		BalancesCall::transfer_keep_alive { dest: MultiAddress::Id(dest), value }.into();
	TestCommons::signed_extrinsic(pair, sender, call, nonce, 0)
}

#[test]
fn test_ml_dsa_65_extrinsic_accepted_by_runtime() {
	let pair = Dilithium65Pair::from_seed_slice(&[42u8; 32]).expect("valid seed");
	let account = pair.public().into_account();
	let mut ext = test_ext(&account);

	ext.execute_with(|| {
		let dest = AccountId32::new([9u8; 32]);
		let xt = signed_transfer(&pair, account.clone(), dest.clone(), 10 * UNIT, 0);

		let outcome = Executive::apply_extrinsic(xt)
			.expect("ML-DSA-65 signed extrinsic should pass validation");
		assert_ok!(outcome);
		assert_eq!(Balances::free_balance(&dest), 10 * UNIT);
	});
}

/// Full-pipeline fee assertion for the wormhole per-transfer refund.
///
/// A failed transfer is statically charged one proof-insert reservation by
/// `WormholeProofRecorderExtension::weight`, records nothing, and returns the
/// whole reservation in `post_dispatch_details`. That refund must reach the
/// *payer's fee*, not only block capacity — which requires the wormhole
/// extension to sit before `ChargeTransactionPayment` in `TxExtension`, since
/// post-dispatch hooks run left-to-right and payment finalizes the fee from
/// whatever `PostDispatchInfo` says at its turn.
#[test]
fn wormhole_overcharge_is_refunded_from_the_transaction_fee() {
	let pair = Dilithium65Pair::from_seed_slice(&[42u8; 32]).expect("valid seed");
	let account = pair.public().into_account();
	let mut ext = test_ext(&account);

	ext.execute_with(|| {
		let dest = AccountId32::new([9u8; 32]);
		// More than the sender holds: the dispatch fails, so no transfer event
		// is emitted and no proof is recorded, yet `count_transfers` statically
		// reserved one per-transfer proof insert.
		let value = 5000 * UNIT;
		let xt = signed_transfer(&pair, account.clone(), dest.clone(), value, 0);
		let info = xt.get_dispatch_info();
		let len = xt.encode().len() as u32;

		let balance_before = Balances::free_balance(&account);
		let outcome = Executive::apply_extrinsic(xt).expect("extrinsic must be valid");
		assert!(outcome.is_err(), "the transfer itself must fail");
		assert_eq!(Balances::free_balance(&dest), 0);

		let fee_paid = System::events()
			.into_iter()
			.find_map(|record| match record.event {
				RuntimeEvent::TransactionPayment(
					pallet_transaction_payment::Event::TransactionFeePaid { who, actual_fee, tip },
				) if who == account => {
					assert_eq!(tip, 0);
					Some(actual_fee)
				},
				_ => None,
			})
			.expect("a fee must have been charged");

		// The failed call refunds nothing itself (its error carries no
		// `actual_weight`), so the refunds in the pipeline are the wormhole
		// extension returning its unused per-transfer reservation and the
		// reversible extension returning the quota ring read/write it reserves
		// for high-security signers (this sender is not high-security).
		let call: RuntimeCall =
			BalancesCall::transfer_keep_alive { dest: MultiAddress::Id(dest), value }.into();
		let wormhole_reservation = TransactionExtension::<RuntimeCall>::weight(
			&WormholeProofRecorderExtension::<Runtime>::new(),
			&call,
		);
		assert_ne!(wormhole_reservation, Weight::zero());
		let non_hs_quota_refund = <ReversibleTransactionExtension<Runtime> as TransactionExtension<
			RuntimeCall,
		>>::post_dispatch_details(
			ReversibleTransactionExtension::<Runtime>::non_high_security_refund(&call),
			&info,
			&Default::default(),
			len as usize,
			&Ok(()),
		)
		.expect("the reversible extension refunds non-high-security traffic");
		assert_ne!(non_hs_quota_refund, Weight::zero());

		let expected_fee = pallet_transaction_payment::Pallet::<Runtime>::compute_actual_fee(
			len,
			&info,
			&PostDispatchInfo {
				actual_weight: Some(
					info.total_weight()
						.saturating_sub(wormhole_reservation)
						.saturating_sub(non_hs_quota_refund),
				),
				pays_fee: Pays::Yes,
			},
			0,
		);
		assert_eq!(
			fee_paid, expected_fee,
			"the unused wormhole reservation must be refunded from the fee"
		);
		assert_eq!(
			balance_before - Balances::free_balance(&account),
			fee_paid,
			"the payer must lose exactly the corrected fee"
		);
	});
}

#[test]
fn test_ml_dsa_65_extrinsic_wrong_signer_rejected() {
	let pair = Dilithium65Pair::from_seed_slice(&[42u8; 32]).expect("valid seed");
	let account = pair.public().into_account();
	let mut ext = test_ext(&account);

	ext.execute_with(|| {
		// The payload is signed by `pair`, but the extrinsic claims a different sender.
		let impostor = AccountId32::new([7u8; 32]);
		let dest = AccountId32::new([9u8; 32]);
		let xt = signed_transfer(&pair, impostor, dest, 10 * UNIT, 0);

		assert!(
			Executive::apply_extrinsic(xt).is_err(),
			"extrinsic with mismatched signer must be rejected"
		);
	});
}

/// Regression test for GHSA-2x35-fh6w-5rxf through the full signed extrinsic pipeline:
/// an event-heavy `Utility::batch_all` of `System::remark_with_event` calls must not
/// inflate the block weight registered by a subsequent signed transfer in the same block.
#[test]
fn event_heavy_extrinsic_does_not_inflate_later_extrinsic_block_weight() {
	let pair = Dilithium65Pair::from_seed_slice(&[42u8; 32]).expect("valid seed");
	let account = pair.public().into_account();
	let dest = AccountId32::new([9u8; 32]);

	// Baseline: a single signed transfer in a clean block.
	let mut clean_ext = test_ext(&account);
	let clean_delta = clean_ext.execute_with(|| {
		let weight_before = System::block_weight().total();
		let xt = signed_transfer(&pair, account.clone(), dest.clone(), 10 * UNIT, 0);
		assert_ok!(Executive::apply_extrinsic(xt).expect("valid extrinsic"));
		assert_eq!(quantus_runtime::Wormhole::transfer_count(&dest), 1);
		System::block_weight().total().saturating_sub(weight_before)
	});

	// Attacked block: an event-heavy batch followed by an identical signed transfer.
	let mut ext = test_ext(&account);
	ext.execute_with(|| {
		let batch_call: RuntimeCall = pallet_utility::Call::<Runtime>::batch_all {
			calls: vec![
				RuntimeCall::System(frame_system::Call::remark_with_event {
					remark: vec![]
				});
				500
			],
		}
		.into();
		let batch_xt = TestCommons::signed_extrinsic(&pair, account.clone(), batch_call, 0, 0);
		assert_ok!(Executive::apply_extrinsic(batch_xt).expect("valid batch extrinsic"));
		assert!(System::event_count() > 1_000, "batch must populate System::Events");

		let weight_before = System::block_weight().total();
		let transfer_xt = signed_transfer(&pair, account.clone(), dest.clone(), 10 * UNIT, 1);
		assert_ok!(Executive::apply_extrinsic(transfer_xt).expect("valid transfer extrinsic"));
		let after_batch_delta = System::block_weight().total().saturating_sub(weight_before);

		assert_eq!(
			after_batch_delta, clean_delta,
			"later signed transfer's block weight must not depend on earlier block events"
		);
		assert_eq!(quantus_runtime::Wormhole::transfer_count(&dest), 1);
	});
}
