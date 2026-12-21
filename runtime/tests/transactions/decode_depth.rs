use crate::common::TestCommons;
use codec::{Decode, DecodeLimit, Encode};
use qp_dilithium_crypto::Dilithium65Pair;
use quantus_runtime::{apis::api, Hash, RuntimeCall, UncheckedExtrinsic};
use sp_core::Pair;
use sp_runtime::{generic::Preamble, transaction_validity::TransactionSource};

fn nested_batch_all_call_bytes(levels: usize) -> Vec<u8> {
	let empty_batch =
		RuntimeCall::Utility(pallet_utility::Call::batch_all { calls: vec![] }).encode();
	let batch_prefix = &empty_batch[..empty_batch.len() - 1];
	let leaf = RuntimeCall::System(frame_system::Call::remark { remark: vec![] }).encode();

	let mut call = Vec::with_capacity(levels * (batch_prefix.len() + 1) + leaf.len());
	for _ in 0..levels {
		call.extend_from_slice(batch_prefix);
		call.push(0x04u8); // Compact(1u32)
	}
	call.extend_from_slice(&leaf);
	call
}

fn bare_v4_nested_extrinsic_bytes(levels: usize) -> Vec<u8> {
	let call = nested_batch_all_call_bytes(levels);
	let mut body = Vec::with_capacity(1 + call.len());
	body.push(0x04u8);
	body.extend_from_slice(&call);
	body.encode()
}

fn signed_v4_nested_extrinsic_bytes(levels: usize) -> Vec<u8> {
	let leaf_call = RuntimeCall::System(frame_system::Call::remark { remark: vec![] });
	let leaf_bytes = leaf_call.encode();
	let sample_body = TestCommons::new_test_ext().execute_with(|| {
		let pair = Dilithium65Pair::from_seed_slice(&[7u8; 32]).expect("test pair");
		let sample =
			TestCommons::signed_extrinsic(&pair, TestCommons::account_id(1), leaf_call, 0, 0);
		Vec::<u8>::decode(&mut &sample.encode()[..]).expect("length-prefixed extrinsic")
	});
	let signed_preamble = &sample_body[..sample_body.len() - leaf_bytes.len()];
	let nested_call = nested_batch_all_call_bytes(levels);

	let mut body = Vec::with_capacity(signed_preamble.len() + nested_call.len());
	body.extend_from_slice(signed_preamble);
	body.extend_from_slice(&nested_call);
	body.encode()
}

fn assert_dispatch_rejects_deep_input(method: &'static str, input: Vec<u8>) {
	let handle = std::thread::Builder::new()
		.stack_size(2 * 1024 * 1024)
		.spawn(move || std::panic::catch_unwind(|| api::dispatch(method, &input)))
		.expect("spawn bounded-stack worker");

	let err = handle
		.join()
		.expect("runtime api dispatch must not overflow stack")
		.expect_err("deeply nested input must fail decode");
	let message = err
		.downcast_ref::<String>()
		.map(String::as_str)
		.or_else(|| err.downcast_ref::<&str>().copied())
		.unwrap_or("");
	assert!(
		message.contains("Bad input data provided to") &&
			message.contains("Maximum recursion depth reached when decoding"),
		"unexpected panic for {method}: {message}"
	);
}

#[test]
fn runtime_api_dispatch_bounds_extrinsic_and_call_decode_depth() {
	let shallow_bare = bare_v4_nested_extrinsic_bytes(1);
	let decoded_bare = UncheckedExtrinsic::decode_all_with_depth_limit(32, &mut &shallow_bare[..])
		.expect("shallow bare nested batch_all must be valid SCALE");
	assert!(matches!(decoded_bare.preamble, Preamble::Bare(4)));
	assert!(matches!(
		decoded_bare.function,
		RuntimeCall::Utility(pallet_utility::Call::batch_all { .. })
	));

	let shallow_signed = signed_v4_nested_extrinsic_bytes(1);
	let decoded_signed =
		UncheckedExtrinsic::decode_all_with_depth_limit(32, &mut &shallow_signed[..])
			.expect("shallow signed nested batch_all must be valid SCALE");
	assert!(matches!(decoded_signed.preamble, Preamble::Signed(_, _, _)));
	assert!(matches!(
		decoded_signed.function,
		RuntimeCall::Utility(pallet_utility::Call::batch_all { .. })
	));

	let deep_bare_xt = bare_v4_nested_extrinsic_bytes(5_000);
	let deep_signed_xt = signed_v4_nested_extrinsic_bytes(5_000);
	let deep_call = nested_batch_all_call_bytes(5_000);

	for deep_xt in [deep_bare_xt.clone(), deep_signed_xt] {
		let mut validate_input = TransactionSource::External.encode();
		validate_input.extend_from_slice(&deep_xt);
		validate_input.extend_from_slice(&Hash::default().encode());
		assert_dispatch_rejects_deep_input(
			"TaggedTransactionQueue_validate_transaction",
			validate_input,
		);
	}

	let mut query_xt_input = deep_bare_xt.clone();
	query_xt_input.extend_from_slice(&(deep_bare_xt.len() as u32).encode());
	assert_dispatch_rejects_deep_input("TransactionPaymentApi_query_info", query_xt_input.clone());
	assert_dispatch_rejects_deep_input("TransactionPaymentApi_query_fee_details", query_xt_input);

	let mut query_call_input = deep_call.clone();
	query_call_input.extend_from_slice(&(deep_call.len() as u32).encode());
	assert_dispatch_rejects_deep_input(
		"TransactionPaymentCallApi_query_call_info",
		query_call_input.clone(),
	);
	assert_dispatch_rejects_deep_input(
		"TransactionPaymentCallApi_query_call_fee_details",
		query_call_input,
	);
}
