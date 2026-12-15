// SPDX-License-Identifier: GPL-3.0-or-later WITH Classpath-exception-2.0

//! Policy for which runtime APIs an untrusted (public) caller may invoke
//! through an offchain `executor().call(.., CallContext::Offchain)` RPC
//! surface.
//!
//! Several RPC methods let a caller run an arbitrary runtime API, by name,
//! against a block's state: `state_call` / `state_callAt`, the RPC-v2
//! `archive_v1_call`, and the RPC-v2 `chainHead_v1_call`. None of these are
//! gated by `check_if_safe`, so on a public node they are reachable by an
//! unauthenticated caller. Left unrestricted they forward *any* runtime API to
//! the executor, including unmetered heavy ones — `GenesisBuilder_build_state`
//! (a full serde parse plus genesis storage writes) and
//! `BlockBuilder_apply_extrinsic` (which can reach pallet `pre_dispatch` work
//! kept off the fee-free pool-admission path) — a fee-free remote DoS.
//!
//! This module is the single source of truth for the allowlist that every one
//! of those surfaces applies to untrusted callers. Trust follows the
//! per-connection [`DenyUnsafe`] flag, which the RPC server sets from the
//! listener address and `--rpc-methods` (`unsafe` trusts every connection,
//! `auto` trusts only loopback, `safe` trusts none). The allowlist is a
//! compile-time constant.

use jsonrpsee::Extensions;
use sc_rpc::DenyUnsafe;

/// Cheap runtime APIs an untrusted (public) caller may invoke through an
/// offchain runtime-call RPC surface.
///
/// Everything not on this list (block building, execution, genesis
/// construction, offchain worker, transaction validation, …) is refused for
/// untrusted callers. `TaggedTransactionQueue_validate_transaction` stays off
/// this list: wormhole pool admission runs the full ZK verify, and these RPC
/// surfaces do not enter the pool, so the same proof bytes are verified again
/// on every call with no peer to ban. Public submission goes through the
/// pool-backed RPC methods (`transaction_v1_broadcast`,
/// `transactionWatch_v1_submitAndWatch`, `author_submitExtrinsic`,
/// `author_submitAndWatchExtrinsic`), which share the RPC unsigned-submission
/// verification budget in `sc-service` (RPC callers bypass P2P peer reputation).
pub const PUBLIC_RUNTIME_CALL_ALLOWLIST: &[&str] = &[
	"Core_version",
	"Metadata_metadata",
	"Metadata_metadata_at_version",
	"Metadata_metadata_versions",
	"AccountNonceApi_account_nonce",
	"TransactionPaymentApi_query_info",
	"TransactionPaymentApi_query_fee_details",
	"TransactionPaymentApi_query_weight_to_fee",
	"TransactionPaymentApi_query_length_to_fee",
	"TransactionPaymentCallApi_query_call_info",
	"TransactionPaymentCallApi_query_call_fee_details",
	"TransactionPaymentCallApi_query_weight_to_fee",
	"TransactionPaymentCallApi_query_length_to_fee",
];

/// `chainHead_v1_call` also serves this. The follow subscription only pins
/// recent blocks, so the deep-history proof window that `state_call` and
/// `archive_v1_call` enforce does not apply. Those surfaces must not treat
/// this method as generally allowlisted.
pub const CHAIN_HEAD_MERKLE_PROOF_CALL: &str = "ZkTreeApi_get_merkle_proof";

/// Maximum input length an untrusted (public) caller may pass to a call that
/// decodes a caller-supplied extrinsic or `RuntimeCall`.
///
/// Same value as `MAX_ENCODED_EXTRINSIC_LEN` in `pallet-transaction-payment-rpc`
/// (5 MiB, this chain's maximum block length), which `payment_queryInfo` /
/// `payment_queryFeeDetails` enforce before SCALE decode. The JSON-RPC
/// request-body limit is larger (15 MB by default), so without this cap the
/// generic runtime-call surfaces would decode and weigh an extrinsic that no
/// block can include. The cap covers the whole input: the encoded extrinsic or
/// call plus its other arguments. Kept here so this crate does not depend on
/// the payment RPC; the node asserts the two constants are equal.
pub const MAX_PUBLIC_FEE_QUERY_INPUT_LEN: usize = 5 * 1024 * 1024;

/// Allowlisted calls whose input carries a caller-supplied extrinsic or
/// `RuntimeCall`, capped at [`MAX_PUBLIC_FEE_QUERY_INPUT_LEN`] for untrusted
/// callers. `query_weight_to_fee` / `query_length_to_fee` take a fixed-size
/// argument and are not capped.
pub const PUBLIC_EXTRINSIC_INPUT_CALLS: &[&str] = &[
	"TransactionPaymentApi_query_info",
	"TransactionPaymentApi_query_fee_details",
	"TransactionPaymentCallApi_query_call_info",
	"TransactionPaymentCallApi_query_call_fee_details",
];

/// Whether an untrusted (public) caller may invoke `method` as an offchain
/// runtime call. See [`PUBLIC_RUNTIME_CALL_ALLOWLIST`].
pub fn is_public_runtime_call_allowed(method: &str) -> bool {
	PUBLIC_RUNTIME_CALL_ALLOWLIST.contains(&method)
}

/// Whether an untrusted caller may invoke `method` through `chainHead_v1_call`.
///
/// The shared allowlist, plus [`CHAIN_HEAD_MERKLE_PROOF_CALL`].
pub fn is_public_chain_head_runtime_call_allowed(method: &str) -> bool {
	is_public_runtime_call_allowed(method) || method == CHAIN_HEAD_MERKLE_PROOF_CALL
}

/// Whether an untrusted (public) caller may pass `input_len` bytes of call data
/// to `method`.
///
/// Returns true for every method that is not in [`PUBLIC_EXTRINSIC_INPUT_CALLS`],
/// including methods the allowlist rejects. It is only a size check. Callers
/// must also apply [`is_public_runtime_call_allowed`] (or
/// [`is_runtime_call_allowed`]). [`is_runtime_call_input_allowed`] pairs the
/// two for one connection.
pub fn is_public_runtime_call_input_allowed(method: &str, input_len: usize) -> bool {
	input_len <= MAX_PUBLIC_FEE_QUERY_INPUT_LEN || !PUBLIC_EXTRINSIC_INPUT_CALLS.contains(&method)
}

/// Whether the connection behind `ext` is trusted, following the per-connection
/// [`DenyUnsafe`] policy the RPC server inserts into every request's extensions.
///
/// A missing extension is treated as untrusted: the server always sets it, so
/// its absence is a wiring error and must fail closed rather than widen access.
pub fn is_trusted_caller(ext: &Extensions) -> bool {
	match ext.get::<DenyUnsafe>() {
		Some(DenyUnsafe::No) => true,
		Some(DenyUnsafe::Yes) => false,
		None => {
			warn_missing_deny_unsafe();
			false
		},
	}
}

fn warn_missing_deny_unsafe() {
	static ONCE: std::sync::Once = std::sync::Once::new();
	ONCE.call_once(|| {
		log::warn!(
			"DenyUnsafe extension missing on a runtime-call RPC; treating the caller as untrusted"
		);
	});
}

/// Whether the caller behind `ext` may invoke `method` as an offchain runtime
/// call: trusted callers may invoke anything, untrusted callers only the
/// [`PUBLIC_RUNTIME_CALL_ALLOWLIST`].
///
/// This does not allow [`CHAIN_HEAD_MERKLE_PROOF_CALL`]. `state_call` and
/// `archive_v1_call` window that method themselves; `chainHead_v1_call` uses
/// [`is_chain_head_runtime_call_allowed`].
pub fn is_runtime_call_allowed(ext: &Extensions, method: &str) -> bool {
	is_trusted_caller(ext) || is_public_runtime_call_allowed(method)
}

/// Whether the caller behind `ext` may invoke `method` through `chainHead_v1_call`.
pub fn is_chain_head_runtime_call_allowed(ext: &Extensions, method: &str) -> bool {
	is_trusted_caller(ext) || is_public_chain_head_runtime_call_allowed(method)
}

/// Whether the caller behind `ext` may pass `input_len` bytes of call data to
/// `method`: trusted callers are not capped, untrusted callers are held to
/// [`is_public_runtime_call_input_allowed`].
pub fn is_runtime_call_input_allowed(ext: &Extensions, method: &str, input_len: usize) -> bool {
	is_trusted_caller(ext) || is_public_runtime_call_input_allowed(method, input_len)
}

/// Client-visible refusal when an untrusted caller names a runtime API that is
/// not on the public allowlist.
pub fn untrusted_runtime_call_denied_message(method: &str) -> String {
	format!(
		"runtime API `{method}` is not available to untrusted callers; \
		 this connection's DenyUnsafe flag is set from the listener address and `--rpc-methods`"
	)
}

/// Client-visible refusal when an untrusted caller's input exceeds
/// [`MAX_PUBLIC_FEE_QUERY_INPUT_LEN`].
pub fn untrusted_runtime_call_input_too_long_message(method: &str, input_len: usize) -> String {
	format!(
		"input length ({input_len}) of runtime API `{method}` exceeds the maximum allowed \
		 for untrusted callers ({MAX_PUBLIC_FEE_QUERY_INPUT_LEN})"
	)
}

#[cfg(test)]
mod tests {
	use super::*;

	const HEAVY_METHODS: &[&str] = &[
		"GenesisBuilder_build_state",
		"BlockBuilder_apply_extrinsic",
		"Core_execute_block",
		"BlockBuilder_check_inherents",
		"OffchainWorkerApi_offchain_worker",
		"TaggedTransactionQueue_validate_transaction",
	];

	fn ext_with(deny_unsafe: Option<DenyUnsafe>) -> Extensions {
		let mut ext = Extensions::new();
		if let Some(deny_unsafe) = deny_unsafe {
			ext.insert(deny_unsafe);
		}
		ext
	}

	#[test]
	fn allowlisted_reads_are_allowed() {
		for method in PUBLIC_RUNTIME_CALL_ALLOWLIST {
			assert!(is_public_runtime_call_allowed(method), "{method} should be allowed");
		}
	}

	#[test]
	fn heavy_and_execution_apis_are_denied() {
		for method in HEAVY_METHODS {
			assert!(!is_public_runtime_call_allowed(method), "{method} should be denied");
		}
	}

	#[test]
	fn validate_transaction_is_denied_to_untrusted_callers() {
		let method = "TaggedTransactionQueue_validate_transaction";
		let untrusted = ext_with(Some(DenyUnsafe::Yes));
		let trusted = ext_with(Some(DenyUnsafe::No));
		assert!(!is_public_runtime_call_allowed(method));
		assert!(!is_runtime_call_allowed(&untrusted, method));
		assert!(!is_chain_head_runtime_call_allowed(&untrusted, method));
		assert!(is_runtime_call_allowed(&trusted, method));
	}

	#[test]
	fn chain_head_allows_the_merkle_proof_that_state_call_windows() {
		let method = CHAIN_HEAD_MERKLE_PROOF_CALL;
		let untrusted = ext_with(Some(DenyUnsafe::Yes));
		assert!(!is_public_runtime_call_allowed(method));
		assert!(!is_runtime_call_allowed(&untrusted, method));
		assert!(is_public_chain_head_runtime_call_allowed(method));
		assert!(is_chain_head_runtime_call_allowed(&untrusted, method));
	}

	#[test]
	fn trust_follows_deny_unsafe_and_fails_closed_when_missing() {
		assert!(is_trusted_caller(&ext_with(Some(DenyUnsafe::No))));
		assert!(!is_trusted_caller(&ext_with(Some(DenyUnsafe::Yes))));
		assert!(!is_trusted_caller(&ext_with(None)));
	}

	#[test]
	fn untrusted_callers_are_limited_to_the_allowlist() {
		for ext in [ext_with(Some(DenyUnsafe::Yes)), ext_with(None)] {
			for method in HEAVY_METHODS {
				assert!(!is_runtime_call_allowed(&ext, method), "{method} should be denied");
			}
			for method in PUBLIC_RUNTIME_CALL_ALLOWLIST {
				assert!(is_runtime_call_allowed(&ext, method), "{method} should be allowed");
			}
		}
	}

	#[test]
	fn trusted_callers_keep_the_full_surface() {
		let ext = ext_with(Some(DenyUnsafe::No));
		for method in HEAVY_METHODS.iter().chain(PUBLIC_RUNTIME_CALL_ALLOWLIST) {
			assert!(is_runtime_call_allowed(&ext, method), "{method} should be allowed");
		}
	}

	#[test]
	fn extrinsic_input_calls_stay_public_up_to_the_input_cap() {
		for method in PUBLIC_EXTRINSIC_INPUT_CALLS {
			assert!(is_public_runtime_call_allowed(method), "{method} should be allowed");
			assert!(is_public_runtime_call_input_allowed(method, 0));
			assert!(is_public_runtime_call_input_allowed(method, MAX_PUBLIC_FEE_QUERY_INPUT_LEN));
			assert!(
				!is_public_runtime_call_input_allowed(method, MAX_PUBLIC_FEE_QUERY_INPUT_LEN + 1),
				"{method} should be capped"
			);
		}
	}

	#[test]
	fn only_extrinsic_input_calls_are_input_capped() {
		let uncapped = PUBLIC_RUNTIME_CALL_ALLOWLIST
			.iter()
			.filter(|m| !PUBLIC_EXTRINSIC_INPUT_CALLS.contains(m));
		for method in uncapped {
			assert!(
				is_public_runtime_call_input_allowed(method, MAX_PUBLIC_FEE_QUERY_INPUT_LEN + 1),
				"{method} should not be capped"
			);
		}
		// A denied method is not size-capped here. The allowlist check refuses it.
		assert!(is_public_runtime_call_input_allowed(
			"GenesisBuilder_build_state",
			MAX_PUBLIC_FEE_QUERY_INPUT_LEN + 1
		));
	}

	#[test]
	fn input_cap_applies_to_untrusted_callers_only() {
		let oversized = MAX_PUBLIC_FEE_QUERY_INPUT_LEN + 1;
		for method in PUBLIC_EXTRINSIC_INPUT_CALLS {
			for ext in [ext_with(Some(DenyUnsafe::Yes)), ext_with(None)] {
				assert!(is_runtime_call_input_allowed(
					&ext,
					method,
					MAX_PUBLIC_FEE_QUERY_INPUT_LEN
				));
				assert!(
					!is_runtime_call_input_allowed(&ext, method, oversized),
					"{method} should be capped"
				);
			}
			assert!(
				is_runtime_call_input_allowed(&ext_with(Some(DenyUnsafe::No)), method, oversized),
				"{method} should not be capped"
			);
		}
	}
}
