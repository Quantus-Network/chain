//! Measurement and correctness framework for Wormhole Plonky2 ZK proof verification.
//!
//! Run with:
//!   SKIP_WASM_BUILD=1 cargo run --release --locked --offline -p pallet-wormhole --example
//! zk_verify_bench

use pallet_wormhole::{
	fast_verifier::{
		compute_evaluation_fast, deserialize_proof_canonical, poseidon_fast, profile_bytes_fast,
		verify_bytes_fast, verify_parsed_fast, GOLDILOCKS_ORDER,
	},
	get_private_batch_verifier, get_public_batch_verifier, poseidon1_x4, MAX_PROOF_BYTES,
};
use qp_plonky2_verifier::{
	field::{
		extension::{Extendable, FieldExtension},
		interpolation::{barycentric_weights, interpolate},
		types::Field,
	},
	hash::hash_types::HashOut,
	util::reverse_index_bits_in_place,
	ProofWithPublicInputs, C, D, F,
};
use qp_wormhole_verifier::WormholeVerifier;
use std::{
	hint::black_box,
	sync::Arc,
	time::{Duration, Instant},
};

const PRIVATE_BATCH_PROOF_HEX: &str = include_str!("../test-data/private_batch.hex");
const PUBLIC_BATCH_PROOF_HEX: &str = include_str!("../test-data/public_batch.hex");

/// Recorded Wasmtime compiled-WASM baseline from `pallets/wormhole/src/weights.rs`
/// (`pre_validate + zk_verify`).
const WASM_PRIVATE_BASELINE_US: f64 = 900.0 + 15_162.0;
const WASM_PUBLIC_BASELINE_US: f64 = 1_900.0 + 21_077.0;

struct Stats {
	min: Duration,
	median: Duration,
	p95: Duration,
}

impl Stats {
	fn from_samples(mut samples: Vec<Duration>) -> Self {
		samples.sort_unstable();
		let n = samples.len();
		Self {
			min: samples[0],
			median: samples[n / 2],
			p95: samples[((n as f64) * 0.95) as usize % n],
		}
	}

	fn med_us(&self) -> f64 {
		self.median.as_secs_f64() * 1e6
	}

	fn format_us(&self, vs_wasm_us: Option<f64>) -> String {
		let base = format!(
			"min={:7.1} µs  med={:7.1} µs  p95={:7.1} µs  ({:6.0} /s)",
			self.min.as_secs_f64() * 1e6,
			self.med_us(),
			self.p95.as_secs_f64() * 1e6,
			1.0 / self.median.as_secs_f64(),
		);
		if let Some(wasm) = vs_wasm_us {
			format!("{base}  [{:5.1}x vs WASM]", wasm / self.med_us())
		} else {
			base
		}
	}
}

fn bench<T>(warmup: usize, iters: usize, mut f: impl FnMut() -> T) -> Stats {
	for _ in 0..warmup {
		black_box(f());
	}
	let mut samples = Vec::with_capacity(iters);
	for _ in 0..iters {
		let start = Instant::now();
		black_box(f());
		samples.push(start.elapsed());
	}
	Stats::from_samples(samples)
}

/// Reference oracle: exact production admission check (length + deserialize + canonical re-encode +
/// verify).
fn reference_verify_bytes(verifier: &WormholeVerifier, proof_bytes: &[u8]) -> Result<(), String> {
	if proof_bytes.len() > MAX_PROOF_BYTES {
		return Err("proof too large".into());
	}
	let proof = ProofWithPublicInputs::<F, C, D>::from_bytes(
		proof_bytes.to_vec(),
		&verifier.circuit_data.common,
	)
	.map_err(|e| format!("deserialize: {e}"))?;
	if proof.to_bytes().as_slice() != proof_bytes {
		return Err("non-canonical encoding".into());
	}
	verifier.verify(proof).map_err(|e| format!("verify: {e}"))
}

fn build_test_vectors(name: &str, valid_bytes: &[u8]) -> Vec<(String, Vec<u8>, bool)> {
	let mut vectors = Vec::new();
	vectors.push((format!("{name}/valid"), valid_bytes.to_vec(), true));

	for &(label, pct) in &[
		("flip_start", 0usize),
		("flip_1pct", 1),
		("flip_5pct", 5),
		("flip_25pct", 25),
		("flip_50pct", 50),
		("flip_75pct", 75),
		("flip_90pct", 90),
		("flip_last_byte", 100),
	] {
		let mut tampered = valid_bytes.to_vec();
		let idx = if pct == 100 { tampered.len() - 1 } else { (tampered.len() * pct) / 100 };
		tampered[idx] ^= 0x01;
		vectors.push((format!("{name}/{label}@{idx}"), tampered, false));
	}

	{
		let mut tampered = valid_bytes.to_vec();
		let pi_idx = tampered.len().saturating_sub(16);
		tampered[pi_idx] ^= 0x01;
		vectors.push((format!("{name}/flip_public_input@{pi_idx}"), tampered, false));
	}
	{
		let mut non_canon = valid_bytes.to_vec();
		let off = non_canon.len() - 8;
		non_canon[off..off + 8].copy_from_slice(&GOLDILOCKS_ORDER.to_le_bytes());
		vectors.push((format!("{name}/non_canonical_pi_order"), non_canon, false));
	}
	{
		let mut non_canon = valid_bytes.to_vec();
		let off = non_canon.len() - 8;
		non_canon[off..off + 8].copy_from_slice(&u64::MAX.to_le_bytes());
		vectors.push((format!("{name}/non_canonical_pi_u64_max"), non_canon, false));
	}
	{
		// Non-canonical hash limb right at the start of the proof (wires_cap).
		let mut non_canon = valid_bytes.to_vec();
		non_canon[0..8].copy_from_slice(&GOLDILOCKS_ORDER.to_le_bytes());
		vectors.push((format!("{name}/non_canonical_cap_limb"), non_canon, false));
	}
	{
		let mut trailing = valid_bytes.to_vec();
		trailing.push(0u8);
		vectors.push((format!("{name}/trailing_byte"), trailing, false));
	}
	{
		let truncated = valid_bytes[..valid_bytes.len() - 1].to_vec();
		vectors.push((format!("{name}/truncated_byte"), truncated, false));
	}
	vectors.push((format!("{name}/empty"), Vec::new(), false));
	vectors.push((format!("{name}/oversized"), vec![0u8; MAX_PROOF_BYTES + 1], false));

	vectors
}

fn verify_primitives_exact() {
	// Verify compute_evaluation_fast matches reference barycentric interpolation bit-for-bit.
	let arity_bits = 4usize;
	let arity = 1usize << arity_bits;
	let g = F::primitive_root_of_unity(arity_bits);
	let evals: Vec<<F as Extendable<D>>::Extension> = (0..arity)
		.map(|i| {
			<<F as Extendable<D>>::Extension as FieldExtension<D>>::from_basefield_array([
				F::from_canonical_u64(1000 + i as u64 * 17),
				F::from_canonical_u64(2000 + i as u64 * 31),
			])
		})
		.collect();
	let x = F::from_canonical_u64(0x1234_5678_9ABC_DEF0 % GOLDILOCKS_ORDER);
	let beta = <<F as Extendable<D>>::Extension as FieldExtension<D>>::from_basefield_array([
		F::from_canonical_u64(0xCAFE_BABE),
		F::from_canonical_u64(0xDEAD_BEEF),
	]);
	for within in 0..arity {
		let mut ordered = evals.clone();
		reverse_index_bits_in_place(&mut ordered);
		let rev_within = qp_plonky2_verifier::util::reverse_bits(within, arity_bits);
		let coset_start = x * g.exp_u64((arity - rev_within) as u64);
		let points: Vec<_> = g
			.powers()
			.take(arity)
			.map(|y| {
				<<F as Extendable<D>>::Extension as FieldExtension<D>>::from_basefield(
					coset_start * y,
				)
			})
			.zip(ordered)
			.collect();
		let bw = barycentric_weights(&points);
		let ref_val = interpolate(&points, beta, &bw);
		let fast_val = compute_evaluation_fast(x, within, arity_bits, &evals, beta);
		assert_eq!(fast_val, ref_val, "compute_evaluation_fast mismatch at within={within}");
	}
	// Verify Poseidon1 1-way and 4-way primitives match `PoseidonGoldilocksConfig::Hasher`
	// bit-for-bit.
	let inputs: Vec<F> = (0..37).map(|i| F::from_canonical_u64(i * 123456789 + 7)).collect();
	for len in [0usize, 1, 7, 8, 9, 16, 20, 37] {
		let sl = &inputs[..len];
		let ref_np = poseidon_fast::hash_no_pad(sl);
		let fast_np = poseidon1_x4::hash_no_pad_1(sl);
		assert_eq!(fast_np, ref_np, "hash_no_pad_1 mismatch at len={len}");

		let ref_leaf = poseidon_fast::hash_leaf(sl);
		let fast_leaf = poseidon1_x4::u64s_to_hash(poseidon1_x4::hash_leaf_1(sl));
		assert_eq!(fast_leaf, ref_leaf, "hash_leaf_1 mismatch at len={len}");
	}
	let l4: [&[F]; 4] = [&inputs[0..17], &inputs[3..20], &inputs[5..22], &inputs[10..27]];
	let fast_l4 = poseidon1_x4::hash_leaf_4(l4);
	for k in 0..4 {
		assert_eq!(
			poseidon1_x4::u64s_to_hash(fast_l4[k]),
			poseidon_fast::hash_leaf(l4[k]),
			"hash_leaf_4 mismatch on lane {k}"
		);
	}
	let lefts: [[u64; 4]; 4] = [
		[1, 2, 3, 4],
		[0xFFFF_FFFF_0000_0000, 5, 6, 7],
		[100, 200, 300, 400],
		[999, 888, 777, 666],
	];
	let rights: [[u64; 4]; 4] = [
		[10, 20, 30, 40],
		[0xFFFF_FFFF_0000_0000, 0xFFFF_FFFF_0000_0000, 1, 2],
		[111, 222, 333, 444],
		[555, 444, 333, 222],
	];
	let fast_2to1_4 = poseidon1_x4::two_to_one_4(lefts, rights);
	for k in 0..4 {
		let ref_2to1 = poseidon_fast::two_to_one(
			poseidon1_x4::u64s_to_hash(lefts[k]),
			poseidon1_x4::u64s_to_hash(rights[k]),
		);
		assert_eq!(
			poseidon1_x4::u64s_to_hash(poseidon1_x4::two_to_one_1(lefts[k], rights[k])),
			ref_2to1,
			"two_to_one_1 mismatch on lane {k}"
		);
		assert_eq!(
			poseidon1_x4::u64s_to_hash(fast_2to1_4[k]),
			ref_2to1,
			"two_to_one_4 mismatch on lane {k}"
		);
	}
	println!("  [OK] primitives: compute_evaluation_fast + Poseidon1 (1-way & 4-way) bit-exact");
}

fn check_correctness<FVerify>(
	label: &str,
	verifier: &WormholeVerifier,
	vectors: &[(String, Vec<u8>, bool)],
	candidate: FVerify,
) where
	FVerify: Fn(&WormholeVerifier, &[u8]) -> Result<(), String>,
{
	let mut mismatches = 0usize;
	for (case_name, bytes, expected_ok) in vectors {
		let ref_ok = reference_verify_bytes(verifier, bytes).is_ok();
		assert_eq!(
			ref_ok, *expected_ok,
			"reference oracle disagreed with expected outcome on {case_name}"
		);
		let cand_res = candidate(verifier, bytes);
		let cand_ok = cand_res.is_ok();
		if cand_ok != ref_ok {
			eprintln!("MISMATCH [{label}] on {case_name}: expected_ok={ref_ok}, got={cand_res:?}");
			mismatches += 1;
		}
	}
	assert_eq!(mismatches, 0, "[{label}] failed with {mismatches} mismatches");
	println!("  [OK] {label}: {}/{} vectors match reference oracle", vectors.len(), vectors.len());
}

fn bench_microprimitives() {
	println!("=== Microbenchmarks: Poseidon1 (`two_to_one`, 1 perm) ===");
	let mut h = HashOut { elements: [F::ONE; 4] };
	let r = HashOut { elements: [F::TWO; 4] };
	let s_ref = bench(10, 200, || {
		for _ in 0..1000 {
			h = poseidon_fast::two_to_one(h, r);
		}
		h
	});
	let mut h1 = [1u64, 2, 3, 4];
	let r1 = [5u64, 6, 7, 8];
	let s_1way = bench(10, 200, || {
		for _ in 0..1000 {
			h1 = poseidon1_x4::two_to_one_1(h1, r1);
		}
		h1
	});
	let mut h2 = [[1u64, 2, 3, 4]; 2];
	let r2 = [[5u64, 6, 7, 8]; 2];
	let s_2way = bench(10, 200, || {
		for _ in 0..500 {
			h2 = poseidon1_x4::two_to_one_2(h2, r2);
		}
		h2
	});
	let mut h4 = [[1u64, 2, 3, 4]; 4];
	let r4 = [[5u64, 6, 7, 8]; 4];
	let s_4way = bench(10, 200, || {
		for _ in 0..250 {
			h4 = poseidon1_x4::two_to_one_4(h4, r4);
		}
		h4
	});
	println!("  reference PoseidonHash (1-way) : {:6.1} ns/perm (1.00x)", s_ref.med_us());
	println!(
		"  poseidon1_x4::two_to_one_1     : {:6.1} ns/perm ({:.2}x vs ref)",
		s_1way.med_us(),
		s_ref.med_us() / s_1way.med_us()
	);
	println!(
		"  poseidon1_x4::two_to_one_2     : {:6.1} ns/perm ({:.2}x vs ref)",
		s_2way.med_us(),
		s_ref.med_us() / s_2way.med_us()
	);
	println!(
		"  poseidon1_x4::two_to_one_4     : {:6.1} ns/perm ({:.2}x vs ref)",
		s_4way.med_us(),
		s_ref.med_us() / s_4way.med_us()
	);
	println!();
}

fn bench_circuit(
	name: &str,
	verifier: &'static WormholeVerifier,
	proof_bytes: &[u8],
	wasm_us: f64,
) {
	let c = &verifier.circuit_data.common;
	let vd = &verifier.circuit_data.verifier_only;
	let proof = deserialize_proof_canonical(proof_bytes, c).unwrap();

	let mut tampered_pi = proof_bytes.to_vec();
	let pi_off = tampered_pi.len() - 16;
	tampered_pi[pi_off] ^= 0x01;

	let s_ref_deser = bench(10, 100, || {
		let p = ProofWithPublicInputs::<F, C, D>::from_bytes(proof_bytes.to_vec(), c).unwrap();
		assert_eq!(p.to_bytes().as_slice(), proof_bytes);
		p
	});
	let s_fast_deser = bench(10, 100, || deserialize_proof_canonical(proof_bytes, c).unwrap());

	let s_ref_e2e = bench(10, 100, || reference_verify_bytes(verifier, proof_bytes).unwrap());
	let s_fast_parsed_1t = bench(10, 150, || verify_parsed_fast(&proof, vd, c, 1).unwrap());
	let s_fast_e2e_1t = bench(10, 150, || verify_bytes_fast(verifier, proof_bytes, 1).unwrap());
	let s_fast_e2e_4t = bench(10, 100, || verify_bytes_fast(verifier, proof_bytes, 4).unwrap());
	let s_fast_e2e_7t = bench(10, 100, || verify_bytes_fast(verifier, proof_bytes, 7).unwrap());
	let s_fast_e2e_8t = bench(10, 100, || verify_bytes_fast(verifier, proof_bytes, 8).unwrap());
	let s_fast_invalid_pi =
		bench(10, 150, || verify_bytes_fast(verifier, &tampered_pi, 1).unwrap_err());

	println!("=== Benchmark: {name} (WASM baseline: {:.0} µs) ===", wasm_us);
	println!("  deser+canon (reference)    : {}  (1.00x)", s_ref_deser.format_us(None));
	println!(
		"  deser+canon (single-pass)  : {}  ({:.2}x vs ref deser)",
		s_fast_deser.format_us(None),
		s_ref_deser.med_us() / s_fast_deser.med_us()
	);
	println!("  e2e reference (native 1T)  : {}", s_ref_e2e.format_us(Some(wasm_us)));
	println!("  parsed fast_verify (1T)    : {}", s_fast_parsed_1t.format_us(Some(wasm_us)));
	println!(
		"  e2e fast_verify (1T)       : {}  ({:.2}x vs native ref)",
		s_fast_e2e_1t.format_us(Some(wasm_us)),
		s_ref_e2e.med_us() / s_fast_e2e_1t.med_us()
	);
	println!(
		"  e2e fast_verify (4T FRI)   : {}  ({:.2}x vs native ref)",
		s_fast_e2e_4t.format_us(Some(wasm_us)),
		s_ref_e2e.med_us() / s_fast_e2e_4t.med_us()
	);
	println!(
		"  e2e fast_verify (7T FRI)   : {}  ({:.2}x vs native ref)",
		s_fast_e2e_7t.format_us(Some(wasm_us)),
		s_ref_e2e.med_us() / s_fast_e2e_7t.med_us()
	);
	println!(
		"  e2e fast_verify (8T FRI)   : {}  ({:.2}x vs native ref)",
		s_fast_e2e_8t.format_us(Some(wasm_us)),
		s_ref_e2e.med_us() / s_fast_e2e_8t.med_us()
	);
	println!("  e2e INVALID mutated-PI (1T): {}", s_fast_invalid_pi.format_us(Some(wasm_us)));

	// Phase breakdown (averaged over 50 iterations, 1T and 7T).
	for &threads in &[1usize, 7] {
		let mut acc = pallet_wormhole::fast_verifier::PhaseBreakdownUs::default();
		let n = 50usize;
		for _ in 0..5 {
			let _ = profile_bytes_fast(verifier, proof_bytes, threads).unwrap();
		}
		for _ in 0..n {
			let p = profile_bytes_fast(verifier, proof_bytes, threads).unwrap();
			acc.deser_canon += p.deser_canon;
			acc.shape_check += p.shape_check;
			acc.public_inputs_hash += p.public_inputs_hash;
			acc.challenges_and_pow += p.challenges_and_pow;
			acc.vanishing_poly += p.vanishing_poly;
			acc.fri_precompute += p.fri_precompute;
			acc.fri_queries += p.fri_queries;
		}
		let f = n as f64;
		let total = (acc.deser_canon +
			acc.shape_check +
			acc.public_inputs_hash +
			acc.challenges_and_pow +
			acc.vanishing_poly +
			acc.fri_precompute +
			acc.fri_queries) /
			f;
		println!(
			"  [phases {threads}T] total={total:6.1} µs | deser={:5.1} | shape={:4.1} | pi_hash={:5.1} | chal+pow={:4.1} | vanish={:4.1} | fri_pre={:3.1} | fri_q={:6.1}",
			acc.deser_canon / f,
			acc.shape_check / f,
			acc.public_inputs_hash / f,
			acc.challenges_and_pow / f,
			acc.vanishing_poly / f,
			acc.fri_precompute / f,
			acc.fri_queries / f,
		);
	}

	// Multi-threaded throughput (1T per proof across concurrent requests, realistic RPC load).
	let bytes = Arc::new(proof_bytes.to_vec());
	println!("  --- Concurrent RPC Throughput ({name}, e2e fast_verify 1T/proof) ---");
	for &threads in &[1usize, 2, 4, 8] {
		let per_thread = 100usize;
		let start = Instant::now();
		std::thread::scope(|s| {
			for _ in 0..threads {
				let b = Arc::clone(&bytes);
				s.spawn(move || {
					for _ in 0..per_thread {
						assert!(black_box(verify_bytes_fast(verifier, &b, 1)).is_ok());
					}
				});
			}
		});
		let elapsed = start.elapsed();
		let total = threads * per_thread;
		let rate = total as f64 / elapsed.as_secs_f64();
		println!(
			"    {threads:2} workers: {:6.1} ms for {total:3} proofs => {:7.0} proofs/s ({:6.1} µs amortized)",
			elapsed.as_secs_f64() * 1e3,
			rate,
			elapsed.as_secs_f64() * 1e6 / total as f64,
		);
	}
	println!();
}

fn main() {
	let priv_bytes = hex::decode(PRIVATE_BATCH_PROOF_HEX.trim()).expect("valid private hex");
	let pub_bytes = hex::decode(PUBLIC_BATCH_PROOF_HEX.trim()).expect("valid public hex");

	let priv_verifier = get_private_batch_verifier().expect("private verifier");
	let pub_verifier = get_public_batch_verifier().expect("public verifier");

	println!("=== Correctness Verification (backend: {}) ===", poseidon1_x4::active_simd_backend());
	verify_primitives_exact();
	let priv_vectors = build_test_vectors("private_batch", &priv_bytes);
	let pub_vectors = build_test_vectors("public_batch", &pub_bytes);

	for &(label, threads) in &[("fast_1t", 1usize), ("fast_4t", 4), ("fast_7t", 7), ("fast_8t", 8)]
	{
		check_correctness(
			&format!("{label}/private_batch"),
			priv_verifier,
			&priv_vectors,
			|v, b| verify_bytes_fast(v, b, threads).map_err(String::from),
		);
		check_correctness(&format!("{label}/public_batch"), pub_verifier, &pub_vectors, |v, b| {
			verify_bytes_fast(v, b, threads).map_err(String::from)
		});
	}
	println!();

	bench_microprimitives();
	bench_circuit("private_batch", priv_verifier, &priv_bytes, WASM_PRIVATE_BASELINE_US);
	bench_circuit("public_batch", pub_verifier, &pub_bytes, WASM_PUBLIC_BASELINE_US);
}
