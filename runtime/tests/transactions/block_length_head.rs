//! A single `Normal` extrinsic whose encoded length sits between `max[Normal] - inherent_len` and
//! `max[Normal]` would pass `validate_transaction` (where `AllExtrinsicsLen == 0`) yet fail
//! `apply_extrinsic` with `ExhaustsResources` in every block after `Timestamp::set` runs. Because
//! `ExhaustsResources` does not ban or evict the head, such a transaction can hold an entire nonce
//! chain ready in the pool indefinitely.
//!
//! `RuntimeBlockLength` reserves `MAX_INHERENT_BLOCK_LENGTH` bytes on `max_extrinsic` so
//! `CheckWeight` rejects unincludable heads during pool validation while accepting extrinsics up to
//! the reserved cap.

use super::high_security_tip::pair;
use crate::common::TestCommons;
use codec::Encode;
use frame_support::{
	assert_ok,
	dispatch::DispatchClass,
	pallet_prelude::{InvalidTransaction, TransactionValidityError},
	traits::Currency,
};
use quantus_runtime::{
	configs::{RuntimeBlockLength, MAX_INHERENT_BLOCK_LENGTH},
	Balances, Executive, RuntimeCall, System, UncheckedExtrinsic, UNIT,
};
use sp_core::Pair;
use sp_runtime::{traits::IdentifyAccount, transaction_validity::TransactionSource, AccountId32};

fn signed_remark_with_encoded_len(
	signer_pair: &qp_dilithium_crypto::Dilithium65Pair,
	sender: &AccountId32,
	nonce: u32,
	target_len: usize,
) -> UncheckedExtrinsic {
	let probe_remark_len =
		target_len.checked_sub(10_000).expect("target exceeds extrinsic overhead");
	let probe = TestCommons::signed_extrinsic_with(
		signer_pair,
		sender.clone(),
		RuntimeCall::System(frame_system::Call::remark { remark: vec![0u8; probe_remark_len] }),
		nonce,
		0,
	);
	let probe_len = probe.encoded_size();
	let exact_remark_len =
		probe_remark_len + target_len.checked_sub(probe_len).expect("probe fits under target");
	let xt = TestCommons::signed_extrinsic_with(
		signer_pair,
		sender.clone(),
		RuntimeCall::System(frame_system::Call::remark { remark: vec![0u8; exact_remark_len] }),
		nonce,
		0,
	);
	assert_eq!(xt.encoded_size(), target_len);
	xt
}

fn validate_in_pool(
	xt: &UncheckedExtrinsic,
) -> sp_runtime::transaction_validity::TransactionValidity {
	sp_io::storage::start_transaction();
	let result = Executive::validate_transaction(
		TransactionSource::External,
		xt.clone(),
		Default::default(),
	);
	sp_io::storage::rollback_transaction();
	result
}

#[test]
fn inherent_length_fits_within_block_length_reserve() {
	let max_timestamp_inherent =
		UncheckedExtrinsic::new_bare(RuntimeCall::Timestamp(pallet_timestamp::Call::set {
			now: u64::MAX,
		}));
	assert!(
		max_timestamp_inherent.encoded_size() <= MAX_INHERENT_BLOCK_LENGTH as usize,
		"Timestamp::set ({} bytes) must fit inside MAX_INHERENT_BLOCK_LENGTH ({} bytes)",
		max_timestamp_inherent.encoded_size(),
		MAX_INHERENT_BLOCK_LENGTH,
	);
}

#[test]
fn oversized_normal_extrinsic_is_rejected_at_pool_validation_and_capped_one_is_includable() {
	let signer_pair = pair();
	let sender = signer_pair.public().into_account();
	let block_length = RuntimeBlockLength::get();
	let max_normal = *block_length.max.get(DispatchClass::Normal) as usize;
	let max_extrinsic_normal = (*block_length.max_extrinsic.get(DispatchClass::Normal))
		.expect("Normal class must cap single extrinsic length") as usize;
	assert_eq!(max_extrinsic_normal, max_normal - MAX_INHERENT_BLOCK_LENGTH as usize);

	TestCommons::new_test_ext().execute_with(|| {
		System::set_block_number(1);
		Balances::make_free_balance_be(&sender, 10_000 * UNIT);

		let full_block_remark =
			signed_remark_with_encoded_len(&signer_pair, &sender, 0, max_normal);
		assert_eq!(
			validate_in_pool(&full_block_remark),
			Err(TransactionValidityError::Invalid(InvalidTransaction::ExhaustsResources)),
		);

		let one_over_cap =
			signed_remark_with_encoded_len(&signer_pair, &sender, 0, max_extrinsic_normal + 1);
		assert_eq!(
			validate_in_pool(&one_over_cap),
			Err(TransactionValidityError::Invalid(InvalidTransaction::ExhaustsResources)),
		);

		let at_cap = signed_remark_with_encoded_len(&signer_pair, &sender, 0, max_extrinsic_normal);
		assert_ok!(validate_in_pool(&at_cap));

		System::set_block_number(2);
		let inherent =
			UncheckedExtrinsic::new_bare(RuntimeCall::Timestamp(pallet_timestamp::Call::set {
				now: 1_000,
			}));
		assert_ok!(Executive::apply_extrinsic(inherent).expect("timestamp inherent applies"));
		assert_ok!(Executive::apply_extrinsic(at_cap).expect("capped extrinsic fits in block"));
	});
}
