//! Wormhole pallet primitives
//!
//! This crate provides common types and utilities for the wormhole pallet,
//! including test helpers that can be shared across pallet mocks.
#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

use codec::Decode;
use qp_poseidon_core::rehash_to_bytes;
pub use sp_consensus_qpow::POW_ENGINE_ID;
use sp_runtime::generic::DigestItem;

// ============================================================================
// Test utilities (std feature only)
// ============================================================================

/// Test helper struct that derives both preimage and account from an arbitrary numeric id.
///
/// This provides a consistent way to create test accounts across different pallet mocks.
/// The preimage is deterministically derived from the id, and the account is derived
/// from the preimage via Poseidon hashing.
///
/// # Example
/// ```ignore
/// use qp_wormhole::TestMiner;
///
/// let miner = TestMiner(1);
/// set_miner_preimage_digest(miner.preimage());
/// assert_eq!(Balances::free_balance(miner.account_id()), expected);
/// ```
#[cfg(feature = "std")]
#[derive(Clone, Copy, Debug)]
pub struct TestMiner(pub u64);

#[cfg(feature = "std")]
impl TestMiner {
	/// Generate a deterministic 32-byte preimage from the miner id.
	pub fn preimage(&self) -> [u8; 32] {
		let mut buf = [0u8; 32];
		buf[..8].copy_from_slice(&self.0.to_le_bytes());
		buf
	}

	/// Derive the wormhole account address from the preimage (via Poseidon hash).
	pub fn account_id(&self) -> sp_core::crypto::AccountId32 {
		sp_core::crypto::AccountId32::from(
			derive_wormhole_address(self.preimage()).expect("test preimage limbs are canonical"),
		)
	}
}

/// Helper function to convert a u64 to an AccountId32.
///
/// Encodes the id as little-endian bytes in the first 8 bytes of the 32-byte array.
/// This creates a simple, predictable account address for testing.
///
/// Note: This creates a "raw" account, NOT a wormhole-derived account.
/// For wormhole accounts, use `TestMiner` instead.
#[cfg(feature = "std")]
pub fn account_id(id: u64) -> sp_core::crypto::AccountId32 {
	let mut bytes = [0u8; 32];
	bytes[..8].copy_from_slice(&id.to_le_bytes());
	sp_core::crypto::AccountId32::new(bytes)
}

/// A well-known account used as the "from" address when recording transfer proofs
/// for minted tokens. This is not a real account but a sentinel value.
///
/// Uses `[3u8; 32]` as a simple, recognizable pattern that won't collide with
/// test accounts (which typically use small integers like 1, 2, 3 encoded differently).
#[cfg(feature = "std")]
pub const MINTING_ACCOUNT: sp_core::crypto::AccountId32 =
	sp_core::crypto::AccountId32::new([3u8; 32]);

/// `InvalidTransaction::Custom` code the wormhole pallet returns from `validate_unsigned` when an
/// exit proof passes the cheap admission checks but fails the ZK verify.
///
/// The verify is stateless and every node runs it before admitting, and so before relaying, an
/// exit proof. A peer that gossips a proof failing it is therefore at fault, and the node
/// penalises that peer far more heavily than for an ordinary invalid transaction (see
/// `UNVERIFIABLE_PROOF` in `sc-network-transactions`). Rejections that depend on chain state,
/// such as a proof bound to a block this node does not have, must never use this code: an honest
/// peer on another fork can relay those.
///
/// Distinct from the runtime's transaction-extension codes (`1..=5`).
pub const EXIT_PROOF_VERIFICATION_FAILED: u8 = 200;

/// Trait giving other pallets a handle into the wormhole pallet's bookkeeping, without taking a
/// hard dependency on `pallet-wormhole` itself.
pub trait TransferProofRecorder<AccountId, AssetId, Balance> {
	/// Record a transfer proof for native or asset tokens.
	///
	/// - `None` for native tokens (internally tagged as asset_id = 0)
	/// - `Some(asset_id)` for specific assets
	///
	/// Returns the number of ZK-tree leaves inserted: `0` if the credit was deliberately
	/// dropped (e.g. a `pallet_assets` asset-0 credit, which must not be conflated with
	/// native), `1` for an ordinary credit, and more when the amount exceeds the per-leaf
	/// cap and is recorded as several leaves. Callers that reconcile weight against
	/// recorded work must use this return value — counting the call itself over-charges
	/// dropped credits and under-charges split ones.
	fn record_transfer_proof(
		asset_id: Option<AssetId>,
		from: AccountId,
		to: AccountId,
		amount: Balance,
	) -> u32;
}

/// Derive a wormhole address from a 32-byte inner_digest (already hashed).
///
/// This hashes the inner_digest using Poseidon to get the wormhole account address.
/// The inner_digest is the "first hash" from wormhole derivation: `hash(salt + secret)`.
/// The wormhole address is: `address = hash(hash(salt + secret))`.
///
/// The inner_digest is the serialization of 4 field elements (Poseidon output),
/// so we decode it back to 4 felts using 8 bytes/felt encoding before hashing again.
/// Returns an error if the input is not a canonical field-element encoding (a real
/// Poseidon output always is; anything else would alias with a canonical digest).
///
/// NOTE: If you have a raw secret, use `derive_wormhole_address_from_secret` instead.
pub fn derive_wormhole_address(inner_digest: [u8; 32]) -> Result<[u8; 32], &'static str> {
	rehash_to_bytes(&inner_digest)
}

/// Extract the block author (miner) account from a digest.
///
/// This looks for a pre-runtime digest entry with POW_ENGINE_ID containing
/// a 32-byte preimage, then derives the wormhole address from it and decodes
/// it as the specified AccountId type.
///
/// Returns `None` if no valid pre-runtime digest is found, the preimage is not a
/// canonical field-element encoding (the preimage is miner-supplied, so this must
/// not panic), or decoding fails.
pub fn extract_author_from_digest<'a, AccountId, I>(digest: I) -> Option<AccountId>
where
	AccountId: Decode,
	I: IntoIterator<Item = &'a DigestItem>,
{
	for log in digest {
		let DigestItem::PreRuntime(engine_id, data) = log else {
			continue;
		};
		if *engine_id != POW_ENGINE_ID {
			continue;
		}

		// The QPoW author preimage is the first POW pre-runtime item — and,
		// under the header digest-size bound enforced at block import (see
		// `DIGEST_LOGS_SIZE` in `qp-header` / the length check in
		// `sc-consensus-qpow`), the only one that fits. Evaluate just this item
		// and stop: a malformed or padded digest can never force extra
		// scan work, so extraction stays O(1) in the digest length regardless
		// of any upstream bound. Items are borrowed, so no payloads are cloned
		// during the scan either.
		if data.len() != 32 {
			return None;
		}
		let preimage: [u8; 32] = data.as_slice().try_into().ok()?;
		let address_bytes = derive_wormhole_address(preimage).ok()?;
		return AccountId::decode(&mut &address_bytes[..]).ok();
	}
	None
}
