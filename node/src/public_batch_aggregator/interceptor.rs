use std::sync::Arc;

use codec::{Decode, Encode};
use jsonrpsee::tokio;
use plonky2::field::types::PrimeField64;
use qp_wormhole_inputs::PrivateBatchPublicInputs;
use quantus_runtime::{opaque::Block, RuntimeCall, UncheckedExtrinsic};
use sc_transaction_pool::{Interception, SubmissionInterceptor};
use sc_transaction_pool_api::TransactionSource;
use sp_api::ProvideRuntimeApi;
use sp_blockchain::HeaderBackend;
use sp_core::H256;
use sp_runtime::{generic::Preamble, traits::Block as BlockT};
use sp_transaction_pool::runtime_api::TaggedTransactionQueue;

use super::{worker::any_nullifier_used, Aggregator, Proof, LOG_TARGET};
use crate::service::FullClient;

/// Claims private-batch submissions for the aggregator pool (see the module
/// docs for the admission pipeline).
pub struct PrivateBatchInterceptor {
	client: Arc<FullClient>,
	aggregator: Arc<Aggregator>,
}

impl PrivateBatchInterceptor {
	pub fn new(client: Arc<FullClient>, aggregator: Arc<Aggregator>) -> Self {
		Self { client, aggregator }
	}

	fn decline(&self, reason: &str) -> Interception {
		log::debug!(target: LOG_TARGET, "private batch not claimed: {reason}");
		if let Some(m) = &self.aggregator.metrics {
			m.declined.inc();
		}
		Interception::Pass
	}
}

/// `Some(proof_bytes)` iff `xt` is a bare `Wormhole::verify_private_batch`.
fn private_batch_proof_bytes(xt: &<Block as BlockT>::Extrinsic) -> Option<Vec<u8>> {
	let uxt = UncheckedExtrinsic::decode(&mut &xt.encode()[..]).ok()?;
	if !matches!(uxt.preamble, Preamble::Bare(_)) {
		return None;
	}
	match uxt.function {
		RuntimeCall::Wormhole(pallet_wormhole::Call::verify_private_batch { proof_bytes }) =>
			Some(proof_bytes),
		_ => None,
	}
}

pub(super) fn parse_private_batch_inputs(
	proof: &Proof,
) -> Result<PrivateBatchPublicInputs, String> {
	let felts: Vec<u64> = proof.public_inputs.iter().map(|f| f.to_canonical_u64()).collect();
	PrivateBatchPublicInputs::try_from_u64_slice(&felts)
		.map_err(|e| format!("public inputs do not parse: {e}"))
}

#[async_trait::async_trait]
impl SubmissionInterceptor<Block> for PrivateBatchInterceptor {
	async fn intercept(
		&self,
		at: <Block as BlockT>::Hash,
		source: TransactionSource,
		xt: &<Block as BlockT>::Extrinsic,
	) -> Interception {
		// Block re-validation is not a submission.
		if source == TransactionSource::InBlock {
			return Interception::Pass;
		}
		let Some(proof_bytes) = private_batch_proof_bytes(xt) else {
			return Interception::Pass;
		};
		let proof_hash = H256::from(sp_core::blake2_256(&proof_bytes));

		if self.aggregator.custody.lock().holds(&proof_hash) {
			return Interception::Known;
		}

		// The checks below verify the proof up to twice, so they take their turn among the
		// validations of budgeted submissions.
		let mut turn = sc_transaction_pool::ValidationBudget::turn().await;

		// 1. The runtime's own pool-admission checks.
		match self.client.runtime_api().validate_transaction(at, source, xt.clone(), at) {
			Ok(Ok(_)) => {},
			Ok(Err(e)) => return self.decline(&format!("runtime rejected it: {e:?}")),
			Err(e) => return self.decline(&format!("validate_transaction failed: {e}")),
		}
		if let Some(turn) = &mut turn {
			turn.verified();
		}

		let proof = match Proof::from_bytes(proof_bytes, &self.aggregator.private_batch_common) {
			Ok(proof) => proof,
			Err(e) => return self.decline(&format!("proof does not deserialize: {e}")),
		};
		let inputs = match parse_private_batch_inputs(&proof) {
			Ok(inputs) => inputs,
			Err(e) => return self.decline(&e),
		};

		// 2. Verify and pool, 3. unless a nullifier is spent. Recursive
		// verification is ~10-20ms, so keep it off the async executor.
		let aggregator = self.aggregator.clone();
		let client = self.client.clone();
		let nullifiers = inputs.nullifiers.clone();
		let claimed = tokio::task::spawn_blocking(move || {
			let mut custody = aggregator.custody.lock();
			// The best block is read under the lock, like `on_new_best` does, so
			// the proof is checked against a block no older than the one the
			// pool was last reconciled with.
			let result = custody.claim(proof_hash, proof, nullifiers, |nullifiers| {
				any_nullifier_used(&client, client.info().best_hash, nullifiers)
			});
			aggregator.update_pool_gauges(custody.pool());
			result
		})
		.await;
		match claimed {
			Ok(Ok(())) => {
				log::debug!(
					target: LOG_TARGET,
					"claimed private batch for block #{} ({} nullifiers)",
					inputs.block_data.block_number,
					inputs.nullifiers.len()
				);
				if let Some(m) = &self.aggregator.metrics {
					m.claimed.inc();
				}
				Interception::Claimed
			},
			Ok(Err(e)) => self.decline(&format!("proof pool refused it: {e}")),
			Err(e) => self.decline(&format!("pool task failed: {e}")),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use sp_runtime::OpaqueExtrinsic;

	#[test]
	fn bare_private_batch_is_recognised() {
		let call = RuntimeCall::Wormhole(pallet_wormhole::Call::verify_private_batch {
			proof_bytes: vec![1, 2, 3],
		});
		let xt = OpaqueExtrinsic::from(UncheckedExtrinsic::new_bare(call));
		assert_eq!(private_batch_proof_bytes(&xt), Some(vec![1, 2, 3]));
	}

	#[test]
	fn public_batch_and_other_calls_pass_through() {
		let public = RuntimeCall::Wormhole(pallet_wormhole::Call::verify_public_batch {
			proof_bytes: vec![1, 2, 3],
		});
		assert_eq!(
			private_batch_proof_bytes(&OpaqueExtrinsic::from(UncheckedExtrinsic::new_bare(public))),
			None
		);

		let remark = RuntimeCall::System(frame_system::Call::remark { remark: vec![] });
		assert_eq!(
			private_batch_proof_bytes(&OpaqueExtrinsic::from(UncheckedExtrinsic::new_bare(remark))),
			None
		);
	}

	/// subxt and quantus-cli submit bare extrinsics in the legacy v4 encoding
	/// (`0x04` version byte), not the v5 `new_bare` produces.
	#[test]
	fn legacy_v4_bare_private_batch_is_recognised() {
		let call = RuntimeCall::Wormhole(pallet_wormhole::Call::verify_private_batch {
			proof_bytes: vec![1, 2, 3],
		});
		let mut body = vec![0x04u8];
		body.extend(codec::Encode::encode(&call));
		let xt = OpaqueExtrinsic::try_from_encoded_extrinsic(&codec::Encode::encode(&body))
			.expect("opaque");
		assert_eq!(private_batch_proof_bytes(&xt), Some(vec![1, 2, 3]));
	}

	#[test]
	fn undecodable_bytes_pass_through() {
		let xt =
			OpaqueExtrinsic::try_from_encoded_extrinsic(&codec::Encode::encode(&vec![0xffu8; 4]))
				.expect("opaque");
		assert_eq!(private_batch_proof_bytes(&xt), None);
	}
}
