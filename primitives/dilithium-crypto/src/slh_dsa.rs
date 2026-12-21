use alloc::{boxed::Box, fmt, vec, vec::Vec};
use codec::{Decode, DecodeWithMemTracking, Encode, MaxEncodedLen};
use qp_poseidon_core::hash_bytes;
use qp_rusty_crystals_dilithium::fips202::{
	shake256_absorb, shake256_finalize, shake256_squeeze, Shake256State,
};
use qp_rusty_crystals_sphincs::slh_dsa_sha2_256s;
use scale_info::TypeInfo;
use sp_core::{
	crypto::{DeriveError, DeriveJunction, SecretStringError, Signature},
	ByteArray, Pair,
};
use sp_runtime::{traits::IdentifyAccount, AccountId32, CryptoType};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::types::{
	DilithiumSignatureScheme, DilithiumSigner, Error, WrappedPublicBytes, WrappedSignatureBytes,
};

const SEED_ENTROPY_BYTES: usize = 32;
// Must match `SLH_DSA_SEED_DOMAIN` in `qp-rusty-crystals-hdwallet` so `from_phrase`
// and `from_seed` derive the exact same keypair as the HD wallet.
const HDWALLET_SEED_DOMAIN: &[u8] = b"qp-rusty-crystals-hdwallet/slh-dsa-seed/";

#[derive(
	Clone,
	Eq,
	PartialEq,
	Debug,
	Hash,
	Encode,
	Decode,
	TypeInfo,
	Ord,
	PartialOrd,
	DecodeWithMemTracking,
)]
pub struct SlhDsa256sCryptoTag;

/// SLH-DSA-SHA2-256s (FIPS 205) cryptographic key pair.
///
/// The secret key material is stored in a dedicated heap allocation and zeroized
/// when an instance (including any clone) is dropped, so moving a pair by value
/// does not leave private-key copies behind on the stack.
#[derive(Eq, PartialEq, Zeroize, ZeroizeOnDrop)]
pub struct SlhDsa256sPair {
	pub(crate) secret: Box<[u8; slh_dsa_sha2_256s::SECRETKEYBYTES]>,
	pub(crate) public: [u8; slh_dsa_sha2_256s::PUBLICKEYBYTES],
}

impl Clone for SlhDsa256sPair {
	fn clone(&self) -> Self {
		let mut secret = Self::zeroed_secret();
		secret.copy_from_slice(self.secret.as_slice());
		Self { secret, public: self.public }
	}
}

impl fmt::Debug for SlhDsa256sPair {
	fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
		formatter
			.debug_struct("SlhDsa256sPair")
			.field("public", &self.public)
			.finish_non_exhaustive()
	}
}

pub type SlhDsa256sPublic =
	WrappedPublicBytes<{ slh_dsa_sha2_256s::PUBLICKEYBYTES }, SlhDsa256sCryptoTag>;

pub type SlhDsa256sSignature =
	WrappedSignatureBytes<{ slh_dsa_sha2_256s::SIGNBYTES }, SlhDsa256sCryptoTag>;

/// Combined SLH-DSA-SHA2-256s signature and public key structure.
///
/// Byte layout: `[signature_bytes (29,792)][public_key_bytes (64)]`.
/// Heap-boxed so `DilithiumSignatureScheme` stays small on the stack (notably in
/// the WASM runtime) while preserving the flat fixed-size SCALE encoding and
/// SCALE's heap-memory / recursion-depth decoding hooks.
#[derive(
	Eq,
	PartialEq,
	Hash,
	Ord,
	PartialOrd,
	Encode,
	Decode,
	MaxEncodedLen,
	TypeInfo,
	DecodeWithMemTracking,
)]
pub struct SlhDsa256sSignatureWithPublic {
	pub bytes: Box<[u8; SlhDsa256sSignatureWithPublic::TOTAL_LEN]>,
}

impl SlhDsa256sSignatureWithPublic {
	pub const SIGNATURE_LEN: usize = slh_dsa_sha2_256s::SIGNBYTES;
	pub const PUBLIC_LEN: usize = slh_dsa_sha2_256s::PUBLICKEYBYTES;
	pub const TOTAL_LEN: usize = Self::SIGNATURE_LEN + Self::PUBLIC_LEN;

	fn zeroed_box() -> Box<[u8; Self::TOTAL_LEN]> {
		vec![0u8; Self::TOTAL_LEN]
			.into_boxed_slice()
			.try_into()
			.expect("vector length equals TOTAL_LEN")
	}

	pub fn new(signature: SlhDsa256sSignature, public: SlhDsa256sPublic) -> Self {
		Self::from_parts(signature.as_ref(), public.as_ref())
			.expect("typed signature and public key lengths always match")
	}

	pub fn from_parts(signature: &[u8], public: &[u8]) -> Result<Self, Error> {
		if signature.len() != Self::SIGNATURE_LEN || public.len() != Self::PUBLIC_LEN {
			return Err(Error::InvalidLength);
		}
		let mut bytes = Self::zeroed_box();
		bytes[..Self::SIGNATURE_LEN].copy_from_slice(signature);
		bytes[Self::SIGNATURE_LEN..].copy_from_slice(public);
		Ok(Self { bytes })
	}

	pub fn signature_bytes(&self) -> &[u8] {
		&self.bytes[..Self::SIGNATURE_LEN]
	}

	pub fn public_bytes(&self) -> &[u8] {
		&self.bytes[Self::SIGNATURE_LEN..]
	}

	pub fn signature(&self) -> SlhDsa256sSignature {
		SlhDsa256sSignature::from_slice(self.signature_bytes()).expect("Invalid signature")
	}

	pub fn public(&self) -> SlhDsa256sPublic {
		SlhDsa256sPublic::from_slice(self.public_bytes()).expect("Invalid public key")
	}

	pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
		if bytes.len() != Self::TOTAL_LEN {
			return Err(Error::InvalidLength);
		}
		let mut boxed = Self::zeroed_box();
		boxed.copy_from_slice(bytes);
		Ok(Self { bytes: boxed })
	}
}

impl Clone for SlhDsa256sSignatureWithPublic {
	fn clone(&self) -> Self {
		let mut bytes = Self::zeroed_box();
		bytes.copy_from_slice(self.bytes.as_slice());
		Self { bytes }
	}
}

impl fmt::Debug for SlhDsa256sSignatureWithPublic {
	#[cfg(feature = "std")]
	fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
		use sp_core::bytes::to_hex;

		write!(
			formatter,
			"SlhDsa256sSignatureWithPublic {{ signature: {}, public: {} }}",
			to_hex(self.signature_bytes(), false),
			to_hex(self.public_bytes(), false),
		)
	}

	#[cfg(not(feature = "std"))]
	fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
		write!(formatter, "SlhDsa256sSignatureWithPublic")
	}
}

impl From<SlhDsa256sSignatureWithPublic> for DilithiumSignatureScheme {
	fn from(signature: SlhDsa256sSignatureWithPublic) -> Self {
		Self::SlhDsa256s(signature)
	}
}

impl TryFrom<DilithiumSignatureScheme> for SlhDsa256sSignatureWithPublic {
	type Error = ();

	fn try_from(scheme: DilithiumSignatureScheme) -> Result<Self, Self::Error> {
		match scheme {
			DilithiumSignatureScheme::SlhDsa256s(signature_with_public) =>
				Ok(signature_with_public),
			_ => Err(()),
		}
	}
}

impl AsMut<[u8]> for SlhDsa256sSignatureWithPublic {
	fn as_mut(&mut self) -> &mut [u8] {
		self.bytes.as_mut()
	}
}

impl TryFrom<&[u8]> for SlhDsa256sSignatureWithPublic {
	type Error = ();

	fn try_from(data: &[u8]) -> Result<Self, Self::Error> {
		Self::from_bytes(data).map_err(|_| ())
	}
}

impl ByteArray for SlhDsa256sSignatureWithPublic {
	const LEN: usize = Self::TOTAL_LEN;

	fn to_raw_vec(&self) -> Vec<u8> {
		self.bytes.as_slice().to_vec()
	}

	fn from_slice(data: &[u8]) -> Result<Self, ()> {
		Self::from_bytes(data).map_err(|_| ())
	}

	fn as_slice(&self) -> &[u8] {
		self.bytes.as_slice()
	}
}

impl AsRef<[u8; Self::TOTAL_LEN]> for SlhDsa256sSignatureWithPublic {
	fn as_ref(&self) -> &[u8; Self::TOTAL_LEN] {
		&self.bytes
	}
}

impl AsRef<[u8]> for SlhDsa256sSignatureWithPublic {
	fn as_ref(&self) -> &[u8] {
		self.bytes.as_slice()
	}
}

impl Signature for SlhDsa256sSignatureWithPublic {}

impl CryptoType for SlhDsa256sSignatureWithPublic {
	type Pair = SlhDsa256sPair;
}

impl<const N: usize> CryptoType for WrappedPublicBytes<N, SlhDsa256sCryptoTag> {
	type Pair = SlhDsa256sPair;
}

impl<const N: usize> CryptoType for WrappedSignatureBytes<N, SlhDsa256sCryptoTag> {
	type Pair = SlhDsa256sPair;
}

impl IdentifyAccount for SlhDsa256sPublic {
	type AccountId = AccountId32;

	fn into_account(self) -> Self::AccountId {
		AccountId32::new(hash_bytes(self.as_ref()))
	}
}

impl From<SlhDsa256sPublic> for AccountId32 {
	fn from(public: SlhDsa256sPublic) -> Self {
		IdentifyAccount::into_account(public)
	}
}

impl From<SlhDsa256sPublic> for DilithiumSigner {
	fn from(public: SlhDsa256sPublic) -> Self {
		Self::SlhDsa256s(public)
	}
}

impl CryptoType for SlhDsa256sPair {
	type Pair = Self;
}

impl IdentifyAccount for SlhDsa256sPair {
	type AccountId = AccountId32;

	fn into_account(self) -> AccountId32 {
		AccountId32::new(hash_bytes(&self.public))
	}
}

fn expand_seed_into(entropy: &[u8], expanded: &mut [u8; slh_dsa_sha2_256s::SEEDBYTES]) {
	let mut state = Shake256State::default();
	shake256_absorb(&mut state, HDWALLET_SEED_DOMAIN);
	shake256_absorb(&mut state, slh_dsa_sha2_256s::ALGORITHM.as_bytes());
	shake256_absorb(&mut state, entropy);
	shake256_finalize(&mut state);
	shake256_squeeze(expanded, &mut state);
}

impl SlhDsa256sPair {
	fn zeroed_secret() -> Box<[u8; slh_dsa_sha2_256s::SECRETKEYBYTES]> {
		vec![0u8; slh_dsa_sha2_256s::SECRETKEYBYTES]
			.into_boxed_slice()
			.try_into()
			.expect("vector length equals SECRETKEYBYTES")
	}

	fn secret_from_keypair(
		keypair: &slh_dsa_sha2_256s::Keypair,
	) -> Box<[u8; slh_dsa_sha2_256s::SECRETKEYBYTES]> {
		let mut secret = Self::zeroed_secret();
		let bytes = keypair.secret().to_bytes();
		secret.copy_from_slice(bytes.as_slice());
		secret
	}

	#[cfg(feature = "std")]
	fn derive_xpriv_from_phrase(
		phrase: &str,
		password: Option<&str>,
		extended_private_key: &mut qp_rusty_crystals_hdwallet::hderive::ExtendedPrivKey,
	) -> Result<(), SecretStringError> {
		// Default derivation path for Quantus SLH-DSA-256s: m/44'/189189'/0'/0'/4'
		const DEFAULT_PATH: &str = "m/44'/189189'/0'/0'/4'";
		let mut seed_bytes = qp_rusty_crystals_hdwallet::SensitiveBytes64::zeroed();
		qp_rusty_crystals_hdwallet::mnemonic_to_seed(
			alloc::string::String::from(phrase),
			password,
			&mut seed_bytes,
		)
		.map_err(|_| SecretStringError::InvalidPhrase)?;
		qp_rusty_crystals_hdwallet::hderive::ExtendedPrivKey::derive(
			seed_bytes.as_bytes(),
			DEFAULT_PATH,
			extended_private_key,
		)
		.map_err(|_| SecretStringError::InvalidPath)
	}

	pub fn from_seed(seed: &[u8]) -> Result<Self, Error> {
		if seed.len() < SEED_ENTROPY_BYTES {
			return Err(Error::InsufficientEntropy {
				required: SEED_ENTROPY_BYTES,
				actual: seed.len(),
			});
		}
		let mut expanded = Zeroizing::new([0u8; slh_dsa_sha2_256s::SEEDBYTES]);
		expand_seed_into(&seed[..SEED_ENTROPY_BYTES], &mut expanded);
		let keypair = slh_dsa_sha2_256s::Keypair::generate(&mut expanded);
		Ok(Self {
			secret: Self::secret_from_keypair(&keypair),
			public: keypair.public().to_bytes(),
		})
	}

	pub fn from_keypair(keypair: slh_dsa_sha2_256s::Keypair) -> Self {
		Self { secret: Self::secret_from_keypair(&keypair), public: keypair.public().to_bytes() }
	}

	/// Reconstruct a pair from raw public and secret key bytes, rejecting
	/// corrupted secret keys or mismatched public/secret pairs.
	pub fn from_raw(public: &[u8], secret: &[u8]) -> Result<Self, Error> {
		let parsed_secret = slh_dsa_sha2_256s::SecretKey::from_bytes(secret)
			.map_err(|_| Error::InvalidSecretKey)?;
		let parsed_public = slh_dsa_sha2_256s::PublicKey::from_bytes(public)
			.map_err(|_| Error::InvalidPublicKey)?;
		if parsed_secret.public_key() != parsed_public {
			return Err(Error::InvalidPublicKey);
		}
		let mut boxed_secret = Self::zeroed_secret();
		boxed_secret.copy_from_slice(secret);
		Ok(Self { secret: boxed_secret, public: parsed_public.to_bytes() })
	}

	pub fn secret_bytes(&self) -> &[u8] {
		self.secret.as_slice()
	}

	pub fn public_bytes(&self) -> &[u8] {
		&self.public
	}

	/// Sign `message` under the given FIPS 205 context (at most 255 bytes).
	#[cfg(feature = "full_crypto")]
	pub fn sign_with_context(
		&self,
		message: &[u8],
		context: &[u8],
	) -> Result<SlhDsa256sSignatureWithPublic, Error> {
		if context.len() > 255 {
			return Err(Error::ContextTooLong);
		}
		let secret = slh_dsa_sha2_256s::SecretKey::from_bytes(self.secret.as_slice())
			.expect("Failed to parse secret key");
		let signature = secret.sign(message, Some(context), None).expect("Signing should not fail");
		SlhDsa256sSignatureWithPublic::from_parts(signature.as_slice(), &self.public)
	}
}

impl Pair for SlhDsa256sPair {
	type Public = SlhDsa256sPublic;
	type Seed = [u8; SEED_ENTROPY_BYTES];
	type Signature = SlhDsa256sSignatureWithPublic;
	type ProofOfPossession = SlhDsa256sSignatureWithPublic;

	fn derive<Iter: Iterator<Item = DeriveJunction>>(
		&self,
		path_iter: Iter,
		seed: Option<Self::Seed>,
	) -> Result<(Self, Option<Self::Seed>), DeriveError> {
		let mut path_iter = path_iter.peekable();
		if path_iter.peek().is_none() {
			return Ok((self.clone(), seed));
		}

		log::error!(
			"Pair::derive() is not supported for SLH-DSA-SHA2-256s. \
			 Use qp_rusty_crystals_hdwallet::slh_dsa_sha2_256s::derive_key_from_mnemonic() for HD key derivation."
		);
		Err(DeriveError::SoftKeyInPath)
	}

	fn from_seed_slice(seed: &[u8]) -> Result<Self, SecretStringError> {
		Self::from_seed(seed).map_err(|_| SecretStringError::InvalidSeed)
	}

	#[cfg(feature = "full_crypto")]
	fn sign(&self, message: &[u8]) -> SlhDsa256sSignatureWithPublic {
		self.sign_with_context(message, crate::signing_context::EXTRINSIC)
			.expect("EXTRINSIC context is well-formed")
	}

	fn verify<M: AsRef<[u8]>>(
		signature: &SlhDsa256sSignatureWithPublic,
		message: M,
		public_key: &SlhDsa256sPublic,
	) -> bool {
		if signature.public_bytes() != public_key.as_ref() {
			return false;
		}
		verify_slh_dsa_256s(public_key.as_ref(), message.as_ref(), signature.signature_bytes())
	}

	fn public(&self) -> Self::Public {
		SlhDsa256sPublic::from_slice(&self.public).expect("Valid public key bytes")
	}

	fn to_raw_vec(&self) -> Vec<u8> {
		self.secret.as_slice().to_vec()
	}

	fn from_string(s: &str, password_override: Option<&str>) -> Result<Self, SecretStringError> {
		#[cfg(feature = "std")]
		{
			let mut extended_private_key =
				qp_rusty_crystals_hdwallet::hderive::ExtendedPrivKey::zeroed();
			Self::derive_xpriv_from_phrase(s, password_override, &mut extended_private_key)
				.map_err(|_| SecretStringError::InvalidPhrase)?;
			Self::from_seed(extended_private_key.secret().as_bytes())
				.map_err(|_| SecretStringError::InvalidPhrase)
		}
		#[cfg(not(feature = "std"))]
		{
			let (pair, mut seed) = <Self as Pair>::from_phrase(s, password_override)
				.map_err(|_| SecretStringError::InvalidPhrase)?;
			seed.zeroize();
			Ok(pair)
		}
	}

	#[cfg(feature = "std")]
	fn from_phrase(
		phrase: &str,
		password: Option<&str>,
	) -> Result<(Self, Self::Seed), SecretStringError> {
		let mut extended_private_key =
			qp_rusty_crystals_hdwallet::hderive::ExtendedPrivKey::zeroed();
		Self::derive_xpriv_from_phrase(phrase, password, &mut extended_private_key)?;
		let pair = Self::from_seed(extended_private_key.secret().as_bytes())
			.map_err(|_| SecretStringError::InvalidSeed)?;
		let mut seed = [0u8; SEED_ENTROPY_BYTES];
		seed.copy_from_slice(extended_private_key.secret().as_bytes());
		Ok((pair, seed))
	}

	#[cfg(feature = "std")]
	fn from_string_with_seed(
		s: &str,
		password: Option<&str>,
	) -> Result<(Self, Option<Self::Seed>), SecretStringError> {
		let (pair, seed) = <Self as Pair>::from_phrase(s, password)?;
		Ok((pair, Some(seed)))
	}
}

#[cfg(feature = "std")]
impl SlhDsa256sPublic {
	/// Attempt to parse a hex-encoded SLH-DSA-SHA2-256s public key with the default SS58 format.
	pub fn from_string_with_version(
		s: &str,
	) -> Result<(Self, sp_core::crypto::Ss58AddressFormat), sp_core::crypto::PublicError> {
		use sp_core::crypto::{default_ss58_version, PublicError};

		let maybe_hex = s.strip_prefix("0x").unwrap_or(s);
		let expected_hex_len = <Self as ByteArray>::LEN * 2;
		if maybe_hex.len() == expected_hex_len && maybe_hex.chars().all(|c| c.is_ascii_hexdigit()) {
			let mut bytes = vec![0u8; <Self as ByteArray>::LEN];
			for (index, chunk) in maybe_hex.as_bytes().chunks(2).enumerate() {
				let high = (chunk[0] as char).to_digit(16).ok_or(PublicError::InvalidFormat)? as u8;
				let low = (chunk[1] as char).to_digit(16).ok_or(PublicError::InvalidFormat)? as u8;
				bytes[index] = (high << 4) | low;
			}
			let public_key =
				<Self as ByteArray>::from_slice(&bytes).map_err(|_| PublicError::BadLength)?;
			return Ok((public_key, default_ss58_version()));
		}
		Err(PublicError::InvalidFormat)
	}
}

/// Verifies an SLH-DSA-SHA2-256s signature produced under [`crate::signing_context::EXTRINSIC`].
pub fn verify_slh_dsa_256s(public_key: &[u8], message: &[u8], signature: &[u8]) -> bool {
	verify_slh_dsa_256s_with_context(
		public_key,
		message,
		signature,
		crate::signing_context::EXTRINSIC,
	)
}

/// Verifies an SLH-DSA-SHA2-256s signature under `context`.
pub fn verify_slh_dsa_256s_with_context(
	public_key: &[u8],
	message: &[u8],
	signature: &[u8],
	context: &[u8],
) -> bool {
	match slh_dsa_sha2_256s::PublicKey::from_bytes(public_key) {
		Ok(parsed_public_key) => parsed_public_key.verify(message, signature, Some(context)),
		Err(error) => {
			log::warn!("SLH-DSA-SHA2-256s public key failed to deserialize {:?}", error);
			false
		},
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{Dilithium65Pair, Dilithium87Pair, Dilithium87SignatureWithPublic};

	const TEST_PHRASE: &str =
		"sample split bamboo west visual approve brain fox arch impact relief smile";

	#[test]
	fn sizes_match_fips_205() {
		assert_eq!(SlhDsa256sPublic::LEN, 64);
		assert_eq!(SlhDsa256sSignature::LEN, 29_792);
		assert_eq!(SlhDsa256sSignatureWithPublic::TOTAL_LEN, 29_856);
		assert_eq!(SlhDsa256sSignatureWithPublic::max_encoded_len(), 29_856);
	}

	#[test]
	fn signature_scheme_stays_compact_on_stack() {
		assert!(
			core::mem::size_of::<DilithiumSignatureScheme>() <=
				core::mem::size_of::<Dilithium87SignatureWithPublic>() + 64,
			"boxing SlhDsa256sSignatureWithPublic must keep DilithiumSignatureScheme bounded by ML-DSA-87"
		);
	}

	#[test]
	fn sign_and_verify_roundtrip() {
		let pair = SlhDsa256sPair::from_seed(&[1u8; 32]).expect("valid seed");
		let message = b"slh-dsa-sha2-256s message";
		let signature = pair.sign(message);
		let public = pair.public();

		assert!(SlhDsa256sPair::verify(&signature, message, &public));
		assert!(!SlhDsa256sPair::verify(&signature, b"other message", &public));

		let mut corrupted = signature.clone();
		corrupted.as_mut()[0] ^= 1;
		assert!(!SlhDsa256sPair::verify(&corrupted, message, &public));

		let other_pair = SlhDsa256sPair::from_seed(&[2u8; 32]).expect("valid seed");
		assert!(!SlhDsa256sPair::verify(&signature, message, &other_pair.public()));
	}

	#[test]
	fn context_separation_is_enforced() {
		let pair = SlhDsa256sPair::from_seed(&[3u8; 32]).expect("valid seed");
		let message = b"cross-context";
		let public = pair.public();
		let extrinsic_signature = pair.sign(message);

		assert!(verify_slh_dsa_256s(
			public.as_ref(),
			message,
			extrinsic_signature.signature_bytes(),
		));
		assert!(!verify_slh_dsa_256s_with_context(
			public.as_ref(),
			message,
			extrinsic_signature.signature_bytes(),
			b"other-context",
		));
		assert!(!verify_slh_dsa_256s_with_context(
			public.as_ref(),
			message,
			extrinsic_signature.signature_bytes(),
			b"",
		));

		let other_signature =
			pair.sign_with_context(message, b"other-context").expect("valid context");
		assert!(!SlhDsa256sPair::verify(&other_signature, message, &public));
		assert!(verify_slh_dsa_256s_with_context(
			public.as_ref(),
			message,
			other_signature.signature_bytes(),
			b"other-context",
		));

		let oversized_context = [0u8; 256];
		assert!(matches!(
			pair.sign_with_context(message, &oversized_context),
			Err(Error::ContextTooLong)
		));
	}

	#[test]
	fn scale_roundtrip_and_variant_index() {
		let pair = SlhDsa256sPair::from_seed(&[4u8; 32]).expect("valid seed");
		let signature = pair.sign(b"codec roundtrip");

		let encoded_raw = signature.encode();
		assert_eq!(encoded_raw.len(), SlhDsa256sSignatureWithPublic::TOTAL_LEN);
		let decoded_raw =
			SlhDsa256sSignatureWithPublic::decode(&mut &encoded_raw[..]).expect("decode raw");
		assert_eq!(decoded_raw, signature);

		let scheme = DilithiumSignatureScheme::from(signature.clone());
		let encoded_scheme = scheme.encode();
		assert_eq!(encoded_scheme[0], 2, "SlhDsa256s must be appended at variant index 2");
		assert_eq!(encoded_scheme.len(), 1 + SlhDsa256sSignatureWithPublic::TOTAL_LEN);
		let decoded_scheme =
			DilithiumSignatureScheme::decode(&mut &encoded_scheme[..]).expect("decode scheme");
		assert_eq!(decoded_scheme, scheme);
	}

	#[test]
	fn scale_decode_honors_heap_memory_limit() {
		use codec::{DecodeWithMemLimit, MemTrackingInput};

		let raw_payload = vec![0xABu8; SlhDsa256sSignatureWithPublic::TOTAL_LEN];
		let mut scheme_payload = Vec::with_capacity(1 + raw_payload.len());
		scheme_payload.push(2);
		scheme_payload.extend_from_slice(&raw_payload);

		for budget in [0, 1, SlhDsa256sSignatureWithPublic::TOTAL_LEN] {
			assert!(
				SlhDsa256sSignatureWithPublic::decode_with_mem_limit(
					&mut &raw_payload[..],
					budget,
				)
				.is_err(),
				"raw signature decode must reject insufficient heap budget {budget}"
			);
			assert!(
				DilithiumSignatureScheme::decode_with_mem_limit(&mut &scheme_payload[..], budget)
					.is_err(),
				"enum variant decode must reject insufficient heap budget {budget}"
			);
		}

		let sufficient_budget = SlhDsa256sSignatureWithPublic::TOTAL_LEN + 1;

		let mut raw_slice = &raw_payload[..];
		let mut raw_tracker = MemTrackingInput::new(&mut raw_slice, sufficient_budget);
		let decoded_raw = SlhDsa256sSignatureWithPublic::decode(&mut raw_tracker)
			.expect("raw signature decode must succeed within heap budget");
		assert_eq!(decoded_raw.as_slice(), &raw_payload[..]);
		assert_eq!(raw_tracker.used_mem(), SlhDsa256sSignatureWithPublic::TOTAL_LEN);

		let mut scheme_slice = &scheme_payload[..];
		let mut scheme_tracker = MemTrackingInput::new(&mut scheme_slice, sufficient_budget);
		let decoded_scheme = DilithiumSignatureScheme::decode(&mut scheme_tracker)
			.expect("enum variant decode must succeed within heap budget");
		assert_eq!(decoded_scheme, DilithiumSignatureScheme::SlhDsa256s(decoded_raw));
		assert_eq!(scheme_tracker.used_mem(), SlhDsa256sSignatureWithPublic::TOTAL_LEN);
	}

	#[test]
	fn from_raw_validates_key_consistency() {
		let pair_a = SlhDsa256sPair::from_seed(&[5u8; 32]).expect("valid seed");
		let pair_b = SlhDsa256sPair::from_seed(&[6u8; 32]).expect("valid seed");

		let restored = SlhDsa256sPair::from_raw(pair_a.public_bytes(), pair_a.secret_bytes())
			.expect("matching keys must succeed");
		assert_eq!(restored.public_bytes(), pair_a.public_bytes());

		assert!(
			SlhDsa256sPair::from_raw(pair_b.public_bytes(), pair_a.secret_bytes()).is_err(),
			"mismatched public/secret keys must be rejected"
		);

		let mut corrupted_secret = pair_a.secret_bytes().to_vec();
		corrupted_secret[slh_dsa_sha2_256s::SECRETKEYBYTES - 1] ^= 1;
		assert!(
			SlhDsa256sPair::from_raw(pair_a.public_bytes(), &corrupted_secret).is_err(),
			"corrupted PK.root in secret key must be rejected"
		);
	}

	#[test]
	fn from_phrase_matches_hdwallet_and_seed_recovery() {
		let mut hdwallet_keypair = slh_dsa_sha2_256s::Keypair::zeroed();
		qp_rusty_crystals_hdwallet::slh_dsa_sha2_256s::derive_key_from_mnemonic(
			TEST_PHRASE,
			None,
			"m/44'/189189'/0'/0'/4'",
			&mut hdwallet_keypair,
		)
		.expect("valid phrase");
		let expected = SlhDsa256sPair::from_keypair(hdwallet_keypair);

		let (pair, seed) = SlhDsa256sPair::from_phrase(TEST_PHRASE, None).expect("valid phrase");
		assert_eq!(pair.public_bytes(), expected.public_bytes());
		assert_eq!(pair.secret_bytes(), expected.secret_bytes());

		let restored = SlhDsa256sPair::from_seed(&seed).expect("valid seed");
		assert_eq!(pair.public_bytes(), restored.public_bytes());
		assert_eq!(pair.secret_bytes(), restored.secret_bytes());

		let (pair_with_password, seed_with_password) =
			SlhDsa256sPair::from_phrase(TEST_PHRASE, Some("hunter2")).expect("valid phrase");
		let restored_with_password =
			SlhDsa256sPair::from_seed(&seed_with_password).expect("valid seed");
		assert_eq!(pair_with_password.public_bytes(), restored_with_password.public_bytes());
		assert_ne!(pair.public_bytes(), pair_with_password.public_bytes());

		let (pair_from_string, string_seed) =
			SlhDsa256sPair::from_string_with_seed(TEST_PHRASE, None).expect("valid phrase");
		assert_eq!(string_seed, Some(seed));
		assert_eq!(pair_from_string.public_bytes(), pair.public_bytes());
	}

	#[test]
	fn zeroize_clears_secret_and_drops_cleanly() {
		fn assert_zeroize_on_drop<T: ZeroizeOnDrop>() {}
		assert_zeroize_on_drop::<SlhDsa256sPair>();
		assert!(
			core::mem::size_of::<SlhDsa256sPair>() < slh_dsa_sha2_256s::SECRETKEYBYTES,
			"SlhDsa256sPair secret must be heap-allocated so by-value moves do not copy it"
		);

		let mut pair = SlhDsa256sPair::from_seed(&[7u8; 32]).expect("valid seed");
		let cloned = pair.clone();
		assert_eq!(pair, cloned);
		assert!(pair.secret_bytes().iter().any(|byte| *byte != 0));
		pair.zeroize();
		assert!(pair.secret_bytes().iter().all(|byte| *byte == 0));
		assert!(cloned.secret_bytes().iter().any(|byte| *byte != 0));
	}

	#[test]
	fn same_seed_produces_distinct_accounts_across_all_schemes() {
		let seed = [0u8; 32];
		let account_87 = Dilithium87Pair::from_seed(&seed).expect("valid seed").into_account();
		let account_65 = Dilithium65Pair::from_seed(&seed).expect("valid seed").into_account();
		let account_slh = SlhDsa256sPair::from_seed(&seed).expect("valid seed").into_account();

		assert_ne!(account_87, account_slh);
		assert_ne!(account_65, account_slh);
		assert_ne!(account_87, account_65);
	}
}
