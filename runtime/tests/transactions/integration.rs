use codec::{Decode, Encode};
use qp_dilithium_crypto::{
	Dilithium65Pair, Dilithium87SignatureWithPublic, DilithiumSignatureScheme, SlhDsa256sPair,
	SlhDsa256sSignatureWithPublic, PUB_KEY_BYTES,
};
use sp_core::{ByteArray, Pair};
use sp_runtime::{
	generic::{Preamble, UncheckedExtrinsic},
	traits::Verify,
	AccountId32, MultiAddress,
}; // Add this to bring as_slice and from_slice into scope

// Placeholder types (replace with your actual runtime types)
type RuntimeCall = u32; // Simplified for testing
type SignedExtra = (); // Simplified for testing
type Address = MultiAddress<AccountId32, ()>;

pub fn format_hex_truncated(bytes: &[u8]) -> String {
	if bytes.len() <= 16 {
		format!("{:02x?}", bytes)
	} else {
		let first = &bytes[..8];
		let last = &bytes[bytes.len() - 8..];
		format!("{:02x?}..{:02x?}", first, last)
	}
}

#[cfg(test)]
mod tests {
	use qp_dilithium_crypto::{Dilithium87Public, Dilithium87Signature};
	use qp_poseidon_core::hash_bytes;

	use super::*;

	fn setup() {
		// Initialize the logger once per test run
		// Using try_init to avoid panics if called multiple times
		let _ = env_logger::try_init();
	}

	//
	// Integration test for dilithium signatures
	// Tests valid case and fail cases
	//
	#[test]
	fn test_dilithium_extrinsic() {
		setup();

		// Generate a keypair
		let entropy = [0u8; 32]; // Fixed entropy of all zeros
		let keypair = qp_dilithium_crypto::generate(&entropy).expect("Failed to generate keypair");
		let pk_bytes: [u8; PUB_KEY_BYTES] = keypair.public().to_bytes();

		println!("Gen Public Key (hex): {:?}", format_hex_truncated(&pk_bytes));

		// Create and sign a payload
		let payload: RuntimeCall = 42; // Example call
		let msg = payload.encode();
		let sig_bytes = keypair
			.sign(&msg, Some(qp_dilithium_crypto::signing_context::EXTRINSIC), None)
			.expect("Failed to sign message");

		println!("Gen Signature (hex): {:?}", format_hex_truncated(&sig_bytes));

		let signature =
			Dilithium87Signature::from_slice(&sig_bytes).expect("Signature length mismatch");

		let bytes: &[u8] = signature.as_ref(); // or signature.as_slice()
		println!("Gen Signature bytes: {:?}", format_hex_truncated(bytes));
		println!("Gen Signature length: {:?}", bytes.len());

		// Step 3: Derive AccountId and create extrinsic
		// Use injective encoding for account ID derivation (collision-resistant)
		let account_id = hash_bytes(&pk_bytes).into();
		let id = Address::Id(account_id);
		println!("Payload AccountId: {:?}", &id);
		let signed_extra: SignedExtra = ();

		let sig_with_public = Dilithium87SignatureWithPublic::new(
			signature,
			Dilithium87Public::from_slice(&pk_bytes).unwrap(),
		);

		let extrinsic = UncheckedExtrinsic::new_signed(
			payload,
			id,
			DilithiumSignatureScheme::Dilithium87(sig_with_public),
			signed_extra,
		);

		// Step 4: Encode the extrinsic
		let encoded = extrinsic.encode();

		// Step 5: Decode the extrinsic
		let decoded: UncheckedExtrinsic<
			MultiAddress<AccountId32, ()>,
			RuntimeCall,
			DilithiumSignatureScheme,
			(),
		> = UncheckedExtrinsic::decode(&mut &encoded[..]).expect("Decoding failed");

		assert_eq!(decoded.function, payload, "Decoded function does not match original payload");
		assert_eq!(
			decoded.preamble, extrinsic.preamble,
			"Decoded signature does not match original"
		);

		// Step 6: Verify the signature using the AccountId from the decoded extrinsic
		if let Preamble::Signed(address, signature, extra) = decoded.preamble {
			// Extract components into individual variables for debugging
			let decoded_address: Address = address;
			let decoded_signature: DilithiumSignatureScheme = signature;
			let _: SignedExtra = extra;

			// Debug output for each component
			println!("Decoded Address: {:?}", decoded_address);
			println!("Decoded Extra: ()");

			let DilithiumSignatureScheme::Dilithium87(sig_public) = decoded_signature.clone()
			else {
				panic!("Expected Dilithium87 (ML-DSA-87) signature variant")
			};
			let sig = sig_public.signature();
			let sig_bytes = sig.as_slice();
			println!("Decoded Signature: {:?}", format_hex_truncated(sig_bytes));
			println!(
				"Decoded Public Key: {:?}",
				format_hex_truncated(sig_public.public().as_ref())
			);
			// Extract AccountId from Address
			let decoded_account_id = match decoded_address {
				Address::Id(id) => id,
				_ => panic!("Expected Address::Id variant, got {:?}", decoded_address),
			};

			// Additional debug output for AccountId
			println!("Decoded AccountId: {:?}", decoded_account_id);
			println!("Decoded Payload: {:?}", decoded.function);

			// Verify the signature
			let msg_decoded = decoded.function.encode();
			let is_valid = decoded_signature.verify(&msg_decoded[..], &decoded_account_id);

			assert!(
				is_valid,
				"Signature verification failed for AccountId: {:?}",
				decoded_account_id
			);
		} else {
			panic!("Decoded extrinsic has no signature")
		}
	}

	#[test]
	fn test_dilithium_extrinsic_fail_signature() {
		setup();

		// Generate a keypair
		let entropy = [0u8; 32]; // Fixed entropy of all zeros
		let keypair = qp_dilithium_crypto::generate(&entropy).expect("Failed to generate keypair");
		let pk_bytes: [u8; PUB_KEY_BYTES] = keypair.public().to_bytes();
		// Use injective encoding for account ID derivation (collision-resistant)
		let account_id = hash_bytes(&pk_bytes).into();
		let id = Address::Id(account_id);
		let signed_extra: SignedExtra = ();

		// Create a payload
		let payload: RuntimeCall = 99;
		let msg = payload.encode();

		// Sign payload with a different key
		let entropy2 = [1u8; 32]; // Fixed entropy of all zeros
		let keypair2 =
			qp_dilithium_crypto::generate(&entropy2).expect("Failed to generate keypair");
		let sig_bytes_wrong_key = keypair2
			.sign(&msg, Some(qp_dilithium_crypto::signing_context::EXTRINSIC), None)
			.expect("Failed to sign message");
		let signature_wrong_key = Dilithium87Signature::try_from(&sig_bytes_wrong_key[..])
			.expect("Signature length mismatch");

		let sig_with_public = Dilithium87SignatureWithPublic::new(
			signature_wrong_key,
			Dilithium87Public::from_slice(&pk_bytes).unwrap(),
		);

		// Create transaction with invalid signature
		let extrinsic = UncheckedExtrinsic::new_signed(
			payload,
			id,
			DilithiumSignatureScheme::Dilithium87(sig_with_public),
			signed_extra,
		);

		// Encode, decode, and verify
		let encoded = extrinsic.encode();

		let decoded: UncheckedExtrinsic<
			MultiAddress<AccountId32, ()>,
			RuntimeCall,
			DilithiumSignatureScheme,
			(),
		> = UncheckedExtrinsic::decode(&mut &encoded[..]).expect("Decoding failed");

		let Preamble::Signed(address, signature, _) = decoded.preamble else {
			unreachable!("Test assumes Preamble::Signed")
		};
		let Address::Id(decoded_account_id) = address else {
			unreachable!("Test assumes Address::Id")
		};
		let msg_decoded = decoded.function.encode();

		let is_valid = signature.verify(&msg_decoded[..], &decoded_account_id);
		assert!(!is_valid, "Signature verification unexpectedly succeeded");
	}

	///
	/// This test is to verify that the signature verification fails if the account id is wrong
	#[test]
	fn test_dilithium_extrinsic_fail_by_account_id() {
		setup();

		// Generate a keypair
		let entropy = [0u8; 32]; // Fixed entropy of all zeros
		let keypair = qp_dilithium_crypto::generate(&entropy).expect("Failed to generate keypair");
		let pk_bytes: [u8; PUB_KEY_BYTES] = keypair.public().to_bytes();

		// Create and sign a payload
		let payload: RuntimeCall = 77;
		let msg = payload.encode();
		let sig_bytes = keypair
			.sign(&msg, Some(qp_dilithium_crypto::signing_context::EXTRINSIC), None)
			.expect("Failed to sign message");
		let signature =
			Dilithium87Signature::try_from(&sig_bytes[..]).expect("Signature length mismatch");

		// Create a second account
		// Use injective encoding for account ID derivation (collision-resistant)
		let account_id_2 = hash_bytes(&[0u8; PUB_KEY_BYTES]).into();
		let id_2 = Address::Id(account_id_2);
		let signed_extra: SignedExtra = ();

		let sig_with_public = Dilithium87SignatureWithPublic::new(
			signature,
			Dilithium87Public::from_slice(&pk_bytes).unwrap(),
		);

		// Create transaction with wrong account ID.
		let extrinsic = UncheckedExtrinsic::new_signed(
			payload,
			id_2,
			DilithiumSignatureScheme::Dilithium87(sig_with_public), // correct signature!
			signed_extra,
		);

		// Encode, decode, and verify
		let encoded = extrinsic.encode();

		let decoded: UncheckedExtrinsic<
			MultiAddress<AccountId32, ()>,
			RuntimeCall,
			DilithiumSignatureScheme,
			(),
		> = UncheckedExtrinsic::decode(&mut &encoded[..]).expect("Decoding failed");

		let Preamble::Signed(address, signature, _) = decoded.preamble else {
			unreachable!("Test assumes Preamble::Signed")
		};
		let Address::Id(decoded_account_id) = address else {
			unreachable!("Test assumes Address::Id")
		};
		let msg_decoded = decoded.function.encode();

		let is_valid = signature.verify(&msg_decoded[..], &decoded_account_id);
		assert!(
			!is_valid,
			"Signature verification worked with wrong account id: {:?}",
			decoded_account_id
		);
	}

	#[test]
	fn test_dilithium_extrinsic_fail_payload() {
		setup();

		// Generate a keypair
		let entropy = [0u8; 32]; // Fixed entropy of all zeros
		let keypair = qp_dilithium_crypto::generate(&entropy).expect("Failed to generate keypair");
		let pk_bytes: [u8; PUB_KEY_BYTES] = keypair.public().to_bytes();

		// Create and sign a payload
		let payload: RuntimeCall = 42;
		let msg = payload.encode();
		let sig_bytes = keypair
			.sign(&msg, Some(qp_dilithium_crypto::signing_context::EXTRINSIC), None)
			.expect("Failed to sign message");
		let signature =
			Dilithium87Signature::from_slice(&sig_bytes).expect("Signature length mismatch");

		// Use injective encoding for account ID derivation (collision-resistant)
		let account_id = hash_bytes(&pk_bytes).into();
		let id = Address::Id(account_id);
		let signed_extra: SignedExtra = ();

		// Create transaction with wrong payload. Should fail.
		let wrong_payload: RuntimeCall = 40;

		let sig_with_public = Dilithium87SignatureWithPublic::new(
			signature,
			Dilithium87Public::from_slice(&pk_bytes).unwrap(),
		);

		let extrinsic = UncheckedExtrinsic::new_signed(
			wrong_payload,
			id,
			DilithiumSignatureScheme::Dilithium87(sig_with_public),
			signed_extra,
		);

		// Encode, decode, and verify
		let encoded = extrinsic.encode();
		let decoded: UncheckedExtrinsic<
			MultiAddress<AccountId32, ()>,
			RuntimeCall,
			DilithiumSignatureScheme,
			(),
		> = UncheckedExtrinsic::decode(&mut &encoded[..]).expect("Decoding failed");

		let Preamble::Signed(address, signature, _) = decoded.preamble else {
			unreachable!("Test assumes Preamble::Signed")
		};
		let Address::Id(decoded_account_id) = address else {
			unreachable!("Test assumes Address::Id")
		};
		let msg_decoded = decoded.function.encode();
		let is_valid = signature.verify(&msg_decoded[..], &decoded_account_id);
		assert!(!is_valid, "Signature verification worked with wrong payload");
	}

	//
	// Integration test for ML-DSA-65 signatures
	// Tests the valid round-trip case
	//
	#[test]
	fn test_dilithium65_extrinsic() {
		setup();

		let pair = Dilithium65Pair::from_seed_slice(&[0u8; 32]).expect("Failed to create pair");
		let public = pair.public();
		let account_id: AccountId32 = hash_bytes(public.as_ref()).into();
		let id = Address::Id(account_id);
		let signed_extra: SignedExtra = ();

		let payload: RuntimeCall = 42;
		let msg = payload.encode();
		let sig_with_public = pair.sign(&msg);

		let extrinsic = UncheckedExtrinsic::new_signed(
			payload,
			id,
			DilithiumSignatureScheme::Dilithium65(sig_with_public),
			signed_extra,
		);

		let encoded = extrinsic.encode();

		let decoded: UncheckedExtrinsic<
			MultiAddress<AccountId32, ()>,
			RuntimeCall,
			DilithiumSignatureScheme,
			(),
		> = UncheckedExtrinsic::decode(&mut &encoded[..]).expect("Decoding failed");

		assert_eq!(decoded.function, payload, "Decoded function does not match original payload");

		let Preamble::Signed(address, signature, _) = decoded.preamble else {
			unreachable!("Test assumes Preamble::Signed")
		};
		let Address::Id(decoded_account_id) = address else {
			unreachable!("Test assumes Address::Id")
		};
		let msg_decoded = decoded.function.encode();

		let is_valid = signature.verify(&msg_decoded[..], &decoded_account_id);
		assert!(
			is_valid,
			"ML-DSA-65 signature verification failed for AccountId: {:?}",
			decoded_account_id
		);
	}

	#[test]
	fn test_dilithium65_extrinsic_fail_signature() {
		setup();

		let pair = Dilithium65Pair::from_seed_slice(&[0u8; 32]).expect("Failed to create pair");
		let public = pair.public();
		let account_id: AccountId32 = hash_bytes(public.as_ref()).into();
		let id = Address::Id(account_id);
		let signed_extra: SignedExtra = ();

		let payload: RuntimeCall = 99;
		let msg = payload.encode();

		// Sign payload with a different key
		let pair2 = Dilithium65Pair::from_seed_slice(&[1u8; 32]).expect("Failed to create pair");
		let wrong_sig = pair2.sign(&msg);
		// Recombine the wrong signature with the first pair's public key
		let sig_with_public = qp_dilithium_crypto::Dilithium65SignatureWithPublic::new(
			wrong_sig.signature(),
			public.clone(),
		);

		let extrinsic = UncheckedExtrinsic::new_signed(
			payload,
			id,
			DilithiumSignatureScheme::Dilithium65(sig_with_public),
			signed_extra,
		);

		let encoded = extrinsic.encode();
		let decoded: UncheckedExtrinsic<
			MultiAddress<AccountId32, ()>,
			RuntimeCall,
			DilithiumSignatureScheme,
			(),
		> = UncheckedExtrinsic::decode(&mut &encoded[..]).expect("Decoding failed");

		let Preamble::Signed(address, signature, _) = decoded.preamble else {
			unreachable!("Test assumes Preamble::Signed")
		};
		let Address::Id(decoded_account_id) = address else {
			unreachable!("Test assumes Address::Id")
		};
		let msg_decoded = decoded.function.encode();

		let is_valid = signature.verify(&msg_decoded[..], &decoded_account_id);
		assert!(!is_valid, "ML-DSA-65 signature verification unexpectedly succeeded");
	}

	#[test]
	fn test_slh_dsa_256s_extrinsic() {
		setup();

		let pair = SlhDsa256sPair::from_seed_slice(&[0u8; 32]).expect("Failed to create pair");
		let public = pair.public();
		let account_id: AccountId32 = hash_bytes(public.as_ref()).into();
		let id = Address::Id(account_id);
		let signed_extra: SignedExtra = ();

		let payload: RuntimeCall = 42;
		let msg = payload.encode();
		let sig_with_public = pair.sign(&msg);

		let extrinsic = UncheckedExtrinsic::new_signed(
			payload,
			id,
			DilithiumSignatureScheme::SlhDsa256s(sig_with_public),
			signed_extra,
		);

		let encoded = extrinsic.encode();

		let decoded: UncheckedExtrinsic<
			MultiAddress<AccountId32, ()>,
			RuntimeCall,
			DilithiumSignatureScheme,
			(),
		> = UncheckedExtrinsic::decode(&mut &encoded[..]).expect("Decoding failed");

		assert_eq!(decoded.function, payload, "Decoded function does not match original payload");

		let Preamble::Signed(address, signature, _) = decoded.preamble else {
			unreachable!("Test assumes Preamble::Signed")
		};
		let Address::Id(decoded_account_id) = address else {
			unreachable!("Test assumes Address::Id")
		};
		let msg_decoded = decoded.function.encode();

		let is_valid = signature.verify(&msg_decoded[..], &decoded_account_id);
		assert!(
			is_valid,
			"SLH-DSA-SHA2-256s signature verification failed for AccountId: {:?}",
			decoded_account_id
		);
	}

	#[test]
	fn test_slh_dsa_256s_extrinsic_fail_signature() {
		setup();

		let pair = SlhDsa256sPair::from_seed_slice(&[0u8; 32]).expect("Failed to create pair");
		let public = pair.public();
		let account_id: AccountId32 = hash_bytes(public.as_ref()).into();
		let id = Address::Id(account_id);
		let signed_extra: SignedExtra = ();

		let payload: RuntimeCall = 99;
		let msg = payload.encode();

		let pair2 = SlhDsa256sPair::from_seed_slice(&[1u8; 32]).expect("Failed to create pair");
		let wrong_sig = pair2.sign(&msg);
		let sig_with_public =
			SlhDsa256sSignatureWithPublic::from_parts(wrong_sig.signature_bytes(), public.as_ref())
				.expect("valid signature and public key lengths");

		let extrinsic = UncheckedExtrinsic::new_signed(
			payload,
			id,
			DilithiumSignatureScheme::SlhDsa256s(sig_with_public),
			signed_extra,
		);

		let encoded = extrinsic.encode();
		let decoded: UncheckedExtrinsic<
			MultiAddress<AccountId32, ()>,
			RuntimeCall,
			DilithiumSignatureScheme,
			(),
		> = UncheckedExtrinsic::decode(&mut &encoded[..]).expect("Decoding failed");

		let Preamble::Signed(address, signature, _) = decoded.preamble else {
			unreachable!("Test assumes Preamble::Signed")
		};
		let Address::Id(decoded_account_id) = address else {
			unreachable!("Test assumes Address::Id")
		};
		let msg_decoded = decoded.function.encode();

		let is_valid = signature.verify(&msg_decoded[..], &decoded_account_id);
		assert!(!is_valid, "SLH-DSA-SHA2-256s signature verification unexpectedly succeeded");
	}
}
