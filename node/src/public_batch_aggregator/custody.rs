//! The proof pool together with the identity of every proof it holds.
//!
//! [`ProofPool`] knows its proofs only by their nullifiers, so it refuses a
//! resubmission of a proof it already holds exactly as it refuses a conflicting
//! spend, and a refused submission falls through to the transaction pool.
//! [`Custody`] also keys every pooled proof by the hash of its bytes, so a
//! resubmission is recognised and stays claimed. The key is the proof rather
//! than the extrinsic because one proof has several extrinsic encodings (v4
//! and v5 bare). Proofs enter and leave only through [`Custody::claim`] and
//! [`Custody::evict`], which keeps both views in step.

use std::{
	collections::{HashMap, HashSet},
	time::Instant,
};

use qp_wormhole_aggregator::pool::{BatchKey, ProofPool};
use qp_wormhole_inputs::BytesDigest;
use sp_core::H256;

use super::Proof;

/// What eviction needs to know about a pooled proof.
pub struct Claim {
	pub nullifiers: Vec<BytesDigest>,
	pub bucket: BatchKey,
	pub claimed_at: Instant,
}

pub struct Custody {
	pool: ProofPool,
	/// Every pooled proof, keyed by the hash of its bytes.
	claims: HashMap<H256, Claim>,
}

impl Custody {
	pub fn new(pool: ProofPool) -> Self {
		Self { pool, claims: HashMap::new() }
	}

	pub fn pool(&self) -> &ProofPool {
		&self.pool
	}

	/// Take custody of `proof`, whose bytes hash to `proof_hash` and which
	/// spends `nullifiers`. A proof already in custody stays claimed.
	pub fn claim(
		&mut self,
		proof_hash: H256,
		proof: Proof,
		nullifiers: Vec<BytesDigest>,
	) -> Result<(), String> {
		if self.claims.contains_key(&proof_hash) {
			return Ok(());
		}
		let bucket = self.pool.push(proof).map_err(|e| format!("{e:#}"))?;
		self.claims
			.insert(proof_hash, Claim { nullifiers, bucket, claimed_at: Instant::now() });
		Ok(())
	}

	/// Give up every proof whose claim is `gone`, returning how many that was.
	pub fn evict(&mut self, gone: impl Fn(&Claim) -> bool) -> usize {
		let mut nullifiers = HashSet::new();
		self.claims.retain(|_, claim| {
			let evicted = gone(claim);
			if evicted {
				nullifiers.extend(claim.nullifiers.iter().copied());
			}
			!evicted
		});
		// Nullifiers are unique across the pool, so this removes exactly those proofs.
		self.pool.evict_settled(&nullifiers)
	}

	/// See [`ProofPool::snapshot_batch`].
	pub fn snapshot_batch(&mut self, key: &BatchKey) -> Option<Vec<Proof>> {
		self.pool.snapshot_batch(key)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::public_batch_aggregator::interceptor::parse_private_batch_inputs;
	use pallet_wormhole::{circuit_config, embedded_artifacts};
	use qp_wormhole_aggregator::{common::utils::load_verifier_data_from_bytes, pool::PoolLimits};

	const PRIVATE_BATCH_PROOF_HEX: &str =
		include_str!("../../../pallets/wormhole/test-data/private_batch.hex");

	/// An empty pool over the embedded verifier, and the pallet's real
	/// private-batch proof with the nullifiers it spends.
	fn custody_and_proof() -> (Custody, Proof, Vec<BytesDigest>) {
		let verifier = load_verifier_data_from_bytes(
			embedded_artifacts::PRIVATE_BATCH_COMMON,
			embedded_artifacts::PRIVATE_BATCH_VERIFIER,
			"private_batch",
		)
		.expect("embedded verifier loads");
		let bytes = hex::decode(PRIVATE_BATCH_PROOF_HEX.trim()).expect("fixture is valid hex");
		let proof = Proof::from_bytes(bytes, &verifier.common).expect("fixture deserializes");
		let nullifiers = parse_private_batch_inputs(&proof).expect("fixture parses").nullifiers;
		let pool = ProofPool::new(
			verifier,
			circuit_config::NUM_LEAF_PROOFS,
			circuit_config::NUM_PRIVATE_BATCH_PROOFS,
			PoolLimits::default(),
		)
		.expect("pool builds");
		(Custody::new(pool), proof, nullifiers)
	}

	#[test]
	fn resubmitted_proof_stays_claimed() {
		let (mut custody, proof, nullifiers) = custody_and_proof();
		let proof_hash = H256::repeat_byte(1);

		custody
			.claim(proof_hash, proof.clone(), nullifiers.clone())
			.expect("first submission");
		custody.claim(proof_hash, proof, nullifiers).expect("resubmission");
		assert_eq!(custody.pool().len(), 1);
	}

	#[test]
	fn different_proof_of_a_pooled_spend_is_refused() {
		let (mut custody, proof, nullifiers) = custody_and_proof();

		custody
			.claim(H256::repeat_byte(1), proof.clone(), nullifiers.clone())
			.expect("claimed");
		assert!(custody.claim(H256::repeat_byte(2), proof, nullifiers).is_err());
		assert_eq!(custody.pool().len(), 1);
	}

	#[test]
	fn evicted_proof_is_forgotten() {
		let (mut custody, proof, nullifiers) = custody_and_proof();
		let proof_hash = H256::repeat_byte(1);
		let spent = nullifiers[0];
		custody.claim(proof_hash, proof.clone(), nullifiers.clone()).expect("claimed");

		assert_eq!(custody.evict(|_| false), 0);
		assert_eq!(custody.evict(|claim| claim.nullifiers.contains(&spent)), 1);
		assert!(custody.pool().is_empty());

		// A claim that outlived its proof would answer this without pooling anything.
		custody.claim(proof_hash, proof, nullifiers).expect("claimed again");
		assert_eq!(custody.pool().len(), 1);
	}
}
