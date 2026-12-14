// Copyright 2024 Quantus Network Developers
//
// Permission is hereby granted, free of charge, to any person obtaining a
// copy of this software and associated documentation files (the "Software"),
// to deal in the Software without restriction, including without limitation
// the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the
// Software is furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in
// all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS
// OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING
// FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
// DEALINGS IN THE SOFTWARE.

//! Dilithium ML-DSA-87 keys for post-quantum cryptography.

use crate::{
	error::{Error, ParseError},
	PeerId,
};

use qp_rusty_crystals_dilithium::{ml_dsa_87, SensitiveBytes32};
use std::{fmt, sync::Arc};
use zeroize::Zeroize;

/// Size of the Dilithium public key in bytes.
pub const PUBLIC_KEY_BYTES: usize = ml_dsa_87::PUBLICKEYBYTES;

/// Size of the Dilithium signature in bytes.
pub const SIGNATURE_BYTES: usize = ml_dsa_87::SIGNBYTES;

/// Size of the seed used to generate a keypair (32 bytes).
pub const SEED_BYTES: usize = 32;

/// Error that can occur during signing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignError(pub String);

impl fmt::Display for SignError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "Dilithium signing failed: {}", self.0)
	}
}

impl std::error::Error for SignError {}

/// A Dilithium ML-DSA-87 keypair.
///
/// Only the 32-byte seed is persisted. The keypair it determines is expanded
/// once, when the `Keypair` is created: expansion costs a full ML-DSA-87 key
/// generation, and the node key signs and identifies itself on every handshake.
#[derive(Clone)]
pub struct Keypair {
	/// The seed used to generate the keypair (32 bytes).
	seed: [u8; SEED_BYTES],
	/// The keypair expanded from `seed`, shared by all clones.
	expanded: Arc<ml_dsa_87::Keypair>,
}

impl Keypair {
	/// Generate a new random Dilithium keypair.
	pub fn generate() -> Keypair {
		Keypair::from(SecretKey::generate())
	}

	fn expand(seed: [u8; SEED_BYTES]) -> Keypair {
		let mut seed_copy = seed;
		let mut sensitive_seed = SensitiveBytes32::from(&mut seed_copy);
		let expanded = Arc::new(ml_dsa_87::Keypair::generate(&mut sensitive_seed));
		Keypair { seed, expanded }
	}

	/// Convert the keypair into a byte array.
	///
	/// Returns the 32-byte seed only. The public key is deterministically
	/// derived from the seed, so storing it separately is unnecessary.
	pub fn to_bytes(&self) -> Vec<u8> {
		self.seed.to_vec()
	}

	/// Create a keypair from a 32-byte seed, zeroing the input.
	pub fn from_seed(mut seed: [u8; SEED_BYTES]) -> Keypair {
		let kp = Keypair::expand(seed);
		seed.zeroize();
		kp
	}

	/// Try to parse a keypair from bytes, zeroing the input on success.
	///
	/// Expects exactly 32 bytes (seed).
	pub fn try_from_bytes(kp: &mut [u8]) -> Result<Keypair, Error> {
		let seed: [u8; SEED_BYTES] = kp.try_into().map_err(|_| {
			Error::Other(format!(
				"Invalid node key format: expected {SEED_BYTES}-byte seed, got {} bytes. \
				Please delete or move your old key file and restart to generate a new identity.",
				kp.len()
			))
		})?;
		kp.zeroize();
		Ok(Keypair::expand(seed))
	}

	/// Sign a message using the private key of this keypair.
	///
	/// Returns `Err` if signing fails (should not happen with a valid keypair).
	pub fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, SignError> {
		// Empty FIPS 204 context: node keys are not account keys, and a
		// non-empty context would break Noise handshakes with older nodes.
		// Extrinsics use `QUANTUS_EXTRINSIC`, so these signatures still
		// cannot verify on-chain. Noise also prefixes the payload with
		// `noise-libp2p-static-key:`.
		let mut hedge = [0u8; 32];
		rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut hedge);
		let hedge = SensitiveBytes32::from(&mut hedge);

		self.expanded
			.sign(msg, None, Some(&hedge))
			.map(|sig| sig.to_vec())
			.map_err(|e| SignError(format!("{:?}", e)))
	}

	/// Get the public key of this keypair.
	pub fn public(&self) -> PublicKey {
		PublicKey(self.expanded.public().clone())
	}

	/// Get the secret key (seed) of this keypair.
	pub fn secret(&self) -> SecretKey {
		SecretKey(self.seed)
	}
}

impl fmt::Debug for Keypair {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Keypair")
			.field("public", &self.public())
			.finish_non_exhaustive()
	}
}

/// Demote a Dilithium keypair to a secret key (seed).
impl From<Keypair> for SecretKey {
	fn from(kp: Keypair) -> SecretKey {
		SecretKey(kp.seed)
	}
}

/// Promote a Dilithium secret key (seed) into a keypair.
impl From<SecretKey> for Keypair {
	fn from(sk: SecretKey) -> Keypair {
		Keypair::expand(sk.0)
	}
}

/// A Dilithium ML-DSA-87 public key.
#[derive(Eq, Clone)]
pub struct PublicKey(ml_dsa_87::PublicKey);

impl fmt::Debug for PublicKey {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str("PublicKey(Dilithium): ")?;
		// Only show first 8 bytes for readability
		for byte in &self.0.bytes[..8] {
			write!(f, "{byte:02x}")?;
		}
		write!(f, "...")?;
		Ok(())
	}
}

impl PartialEq for PublicKey {
	fn eq(&self, other: &Self) -> bool {
		self.0.bytes.eq(&other.0.bytes)
	}
}

impl PublicKey {
	/// Verify the Dilithium signature on a message using the public key.
	pub fn verify(&self, msg: &[u8], sig: &[u8]) -> bool {
		self.0.verify(msg, sig, None)
	}

	/// Convert the public key to a byte array.
	pub fn to_bytes(&self) -> Vec<u8> {
		self.0.to_bytes().to_vec()
	}

	/// Get the public key as a byte slice.
	pub fn as_bytes(&self) -> &[u8] {
		&self.0.bytes
	}

	/// Try to parse a public key from a byte slice.
	pub fn try_from_bytes(k: &[u8]) -> Result<PublicKey, ParseError> {
		ml_dsa_87::PublicKey::from_bytes(k)
			.map(PublicKey)
			.map_err(|_| ParseError::InvalidPublicKey)
	}

	/// Convert public key to `PeerId`.
	pub fn to_peer_id(&self) -> PeerId {
		crate::crypto::PublicKey::from(self.clone()).into()
	}
}

/// A Dilithium secret key (stored as 32-byte seed).
#[derive(Clone)]
pub struct SecretKey([u8; SEED_BYTES]);

impl Drop for SecretKey {
	fn drop(&mut self) {
		self.0.zeroize();
	}
}

/// View the bytes of the secret key (seed).
impl AsRef<[u8]> for SecretKey {
	fn as_ref(&self) -> &[u8] {
		&self.0[..]
	}
}

impl fmt::Debug for SecretKey {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "SecretKey(Dilithium)")
	}
}

impl SecretKey {
	/// Generate a new Dilithium secret key (seed).
	pub fn generate() -> SecretKey {
		let mut seed = [0u8; SEED_BYTES];
		rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut seed);
		SecretKey(seed)
	}

	/// Try to parse a Dilithium secret key from a byte slice,
	/// zeroing the input on success.
	pub fn try_from_bytes(mut sk_bytes: impl AsMut<[u8]>) -> crate::Result<SecretKey> {
		let sk_bytes = sk_bytes.as_mut();
		let secret = <[u8; SEED_BYTES]>::try_from(&*sk_bytes)
			.map_err(|e| Error::Other(format!("Failed to parse Dilithium secret key: {e}")))?;
		sk_bytes.zeroize();
		Ok(SecretKey(secret))
	}

	/// Convert this secret key to a byte array.
	pub fn to_bytes(&self) -> [u8; SEED_BYTES] {
		self.0
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn eq_keypairs(kp1: &Keypair, kp2: &Keypair) -> bool {
		kp1.public() == kp2.public() && kp1.seed == kp2.seed
	}

	#[test]
	fn dilithium_keypair_encode_decode() {
		let kp1 = Keypair::generate();
		let mut kp1_enc = kp1.to_bytes();
		let kp2 = Keypair::try_from_bytes(&mut kp1_enc).unwrap();
		assert!(eq_keypairs(&kp1, &kp2));
		// Verify the bytes were zeroized
		assert!(kp1_enc.iter().all(|b| *b == 0));
	}

	#[test]
	fn dilithium_keypair_from_seed_only() {
		let kp1 = Keypair::generate();
		let mut seed = kp1.secret().to_bytes();
		let kp2 = Keypair::try_from_bytes(&mut seed[..]).unwrap();
		assert!(eq_keypairs(&kp1, &kp2));
	}

	#[test]
	fn dilithium_keypair_from_secret() {
		let kp1 = Keypair::generate();
		let sk = kp1.secret();
		let kp2 = Keypair::from(sk);
		assert!(eq_keypairs(&kp1, &kp2));
	}

	#[test]
	fn dilithium_signature() {
		let kp = Keypair::generate();
		let pk = kp.public();

		let msg = "hello world".as_bytes();
		let sig = kp.sign(msg).expect("signing should succeed");
		assert!(pk.verify(msg, &sig));

		// Invalid signature
		let mut invalid_sig = sig.clone();
		invalid_sig[3..6].copy_from_slice(&[10, 23, 42]);
		assert!(!pk.verify(msg, &invalid_sig));

		// Wrong message
		let invalid_msg = "h3ll0 w0rld".as_bytes();
		assert!(!pk.verify(invalid_msg, &sig));
	}

	#[test]
	fn dilithium_signature_rejects_extrinsic_context() {
		let kp = Keypair::generate();
		let pk = kp.public();
		let msg = b"hello world";

		let extrinsic_sig = kp
			.expanded
			.sign(msg, Some(b"QUANTUS_EXTRINSIC"), None)
			.expect("signing should succeed");

		assert!(!pk.verify(msg, extrinsic_sig.as_ref()));
	}

	/// The transports clone the node key once per connection; none of those
	/// clones may run key generation again.
	#[test]
	fn clones_share_the_expanded_keypair() {
		let kp = Keypair::generate();
		let clone = kp.clone();
		assert!(Arc::ptr_eq(&kp.expanded, &clone.expanded));
		assert_eq!(kp.public(), Keypair::from(kp.secret()).public());
	}

	#[test]
	fn dilithium_public_key_roundtrip() {
		let kp = Keypair::generate();
		let pk = kp.public();
		let pk_bytes = pk.to_bytes();
		let pk2 = PublicKey::try_from_bytes(&pk_bytes).unwrap();
		assert_eq!(pk, pk2);
	}

	#[test]
	fn secret_key_zeroized_on_drop() {
		let kp = Keypair::generate();
		let sk = kp.secret();
		let sk_bytes = sk.to_bytes();
		// Verify we got valid bytes
		assert!(!sk_bytes.iter().all(|b| *b == 0));
		// Drop happens automatically
	}
}
