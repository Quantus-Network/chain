//! High-performance, bit-exact native verifier for Wormhole Plonky2 proofs.
//!
//! Mathematically equivalent to `qp_wormhole_verifier::WormholeVerifier::verify` plus canonical
//! framing checks, while eliminating the dominant runtime bottlenecks:
//!
//! 1. **Branchless Goldilocks arithmetic & 2-way/4-way NEON-accelerated Poseidon1
//!    (`poseidon1_x4`)**: Replaces scalar Grassi partial rounds on `aarch64` with pure NEON 3×4 FFT
//!    MDS direct partial rounds (88 scalar muls vs 693) and runs 2 or 4 independent FRI query
//!    rounds in lockstep to hide serial `s[0]^7` latency and share L1 round-constant loads across
//!    lanes.
//! 2. **Closed-form coset barycentric interpolation (`compute_evaluation_fast`)**: Over a
//!    multiplicative coset `c · {1, g, ..., g^{m-1}}`, the barycentric weights are `w_i = g^i / (m
//!    · c^{m-1})`. The constant factor cancels between numerator and denominator, replacing
//!    `O(m^2)` `barycentric_weights()` + heap allocations with a stack-only loop and one Montgomery
//!    batch inversion.
//! 3. **Flat direct FRI initial combination**: Reduces the 4 initial oracle leaf slices directly in
//!    reverse Horner order with zero intermediate `FriInstanceInfo` / `FriOpeningExpression` /
//!    `point_power_cache` allocations.
//! 4. **Single-pass zero-copy canonical deserialization (`CanonicalSliceReader`)**: Reads directly
//!    from `&[u8]` without cloning the proof buffer or re-serializing via `proof.to_bytes()`,
//!    validating `< GOLDILOCKS_ORDER` on every field element and hash limb plus exact trailing-byte
//!    exhaustion (`remaining == 0`) in one pass.
//! 5. **Early FRI PoW witness check**: Verifies `fri_pow_response` before vanishing-poly evaluation
//!    and FRI Merkle queries, rejecting 99.998% of mutated-PI / forged DoS proofs in ~130–550 µs.
//! 6. **Zero-spawn persistent worker pool (`std`) & overlapped `public_inputs_hash`**: Reuses
//!    spin-then-park helper threads with lock-free work stealing (2-round fine-grained batches at
//!    high thread counts for heterogeneous P-core/E-core balance) and overlaps `public_inputs_hash`
//!    with proof deserialization for large-PI circuits (`public_batch`).

use crate::poseidon1_x4;
use alloc::{vec, vec::Vec};
use qp_plonky2_verifier::{
	field::{
		extension::{Extendable, FieldExtension},
		interpolation::{barycentric_weights, interpolate},
		types::{Field, Field64, PrimeField64},
	},
	gates::gate::VerificationGateRef,
	hash::hash_types::{HashOut, RichField},
	plonk::{
		circuit_data::{CommonCircuitData, CommonVerifierData, VerifierOnlyCircuitData},
		config::{GenericHashOut, Hasher},
		plonk_common::{
			eval_l_0, reduce_with_powers, reduce_with_powers_multi, salt_size, PlonkOracle,
		},
		proof::{OpeningSet, Proof, ProofWithPublicInputs},
		vars::EvaluationVars,
	},
	util::{
		reverse_bits, reverse_index_bits_in_place,
		serialization::{GateSerializer, IoError, IoResult, Read, Remaining},
	},
	C, D, F,
};
use qp_wormhole_verifier::WormholeVerifier;

type Ext = <F as Extendable<D>>::Extension;

/// Goldilocks prime `p = 2^64 - 2^32 + 1`.
pub const GOLDILOCKS_ORDER: u64 = 0xFFFF_FFFF_0000_0001;

/// Zero-allocation Poseidon1 (matching `PoseidonGoldilocksConfig::Hasher = PoseidonHash`) helpers.
///
/// Calls `PoseidonGoldilocksConfig`'s own `Hasher` (which dispatches to NEON on aarch64
/// and AVX2+BMI2 on x86_64 when available) without any intermediate `Vec` allocations or leaf
/// clones.
pub mod poseidon_fast {
	use super::{ext_to_base_arr, Ext, F};
	use qp_plonky2_verifier::{
		field::types::Field,
		hash::hash_types::HashOut,
		plonk::config::{GenericConfig, Hasher},
		C, D,
	};

	/// Zero-allocation overwrite-mode `hash_no_pad` matching `PoseidonHash::hash_no_pad`.
	#[inline]
	pub fn hash_no_pad(inputs: &[F]) -> HashOut<F> {
		<C as GenericConfig<D>>::Hasher::hash_no_pad(inputs)
	}

	/// Zero-allocation domain-separated `hash_leaf` matching `PoseidonHash::hash_leaf`.
	#[inline]
	pub fn hash_leaf(inputs: &[F]) -> HashOut<F> {
		<C as GenericConfig<D>>::Hasher::hash_leaf(inputs)
	}

	/// Zero-allocation `hash_leaf` for extension-field slices (flattens on stack, no heap alloc).
	#[inline]
	pub fn hash_ext_leaf(evals: &[Ext]) -> HashOut<F> {
		let mut flat = [F::ZERO; 32];
		if evals.len() <= 16 {
			for (j, e) in evals.iter().enumerate() {
				let arr = ext_to_base_arr(e);
				flat[2 * j] = arr[0];
				flat[2 * j + 1] = arr[1];
			}
			<C as GenericConfig<D>>::Hasher::hash_leaf(&flat[..evals.len() * 2])
		} else {
			let mut v = alloc::vec::Vec::with_capacity(evals.len() * 2);
			for e in evals {
				v.extend_from_slice(&ext_to_base_arr(e));
			}
			<C as GenericConfig<D>>::Hasher::hash_leaf(&v)
		}
	}

	/// Zero-allocation `two_to_one` matching `PoseidonHash::two_to_one`.
	#[inline(always)]
	pub fn two_to_one(left: HashOut<F>, right: HashOut<F>) -> HashOut<F> {
		<C as GenericConfig<D>>::Hasher::two_to_one(left, right)
	}
}

#[inline(always)]
fn ext_from_base(x: F) -> Ext {
	<Ext as FieldExtension<D>>::from_basefield(x)
}

#[inline(always)]
fn ext_scalar_mul(e: Ext, s: F) -> Ext {
	<Ext as FieldExtension<D>>::scalar_mul(&e, s)
}

#[inline(always)]
fn ext_to_base_arr(e: &Ext) -> [F; D] {
	<Ext as FieldExtension<D>>::to_basefield_array(e)
}

/// Zero-copy `&[u8]` proof reader that enforces canonical Goldilocks limbs (`< GOLDILOCKS_ORDER`)
/// during deserialization and eliminates the separate `proof.to_bytes() == proof_bytes` pass.
struct CanonicalSliceReader<'a> {
	bytes: &'a [u8],
}

impl<'a> CanonicalSliceReader<'a> {
	#[inline]
	fn new(bytes: &'a [u8]) -> Self {
		Self { bytes }
	}
}

impl Read for CanonicalSliceReader<'_> {
	#[inline]
	fn read_exact(&mut self, dst: &mut [u8]) -> IoResult<()> {
		if self.bytes.len() < dst.len() {
			return Err(IoError);
		}
		let (head, tail) = self.bytes.split_at(dst.len());
		dst.copy_from_slice(head);
		self.bytes = tail;
		Ok(())
	}

	#[inline]
	fn read_field<Fld: Field64>(&mut self) -> IoResult<Fld> {
		if self.bytes.len() < 8 {
			return Err(IoError);
		}
		let (head, tail) = self.bytes.split_at(8);
		let mut arr = [0u8; 8];
		arr.copy_from_slice(head);
		self.bytes = tail;
		let v = u64::from_le_bytes(arr);
		if v >= GOLDILOCKS_ORDER {
			return Err(IoError);
		}
		Ok(Fld::from_canonical_u64(v))
	}

	#[inline]
	fn read_hash<Fld: RichField, H: Hasher<Fld>>(&mut self) -> IoResult<H::Hash> {
		if H::HASH_SIZE == 32 {
			if self.bytes.len() < 32 {
				return Err(IoError);
			}
			let (head, tail) = self.bytes.split_at(32);
			self.bytes = tail;
			for chunk in head.chunks_exact(8) {
				let mut arr = [0u8; 8];
				arr.copy_from_slice(chunk);
				if u64::from_le_bytes(arr) >= GOLDILOCKS_ORDER {
					return Err(IoError);
				}
			}
			Ok(H::Hash::from_bytes(head))
		} else {
			let mut buf = vec![0u8; H::HASH_SIZE];
			self.read_exact(&mut buf)?;
			Ok(H::Hash::from_bytes(&buf))
		}
	}

	fn read_gate<Fld: RichField + Extendable<DIM>, const DIM: usize>(
		&mut self,
		_gate_serializer: &dyn GateSerializer<Fld, DIM>,
		_common_data: &CommonVerifierData<Fld, DIM>,
	) -> IoResult<VerificationGateRef<Fld, DIM>> {
		Err(IoError)
	}
}

impl Remaining for CanonicalSliceReader<'_> {
	#[inline]
	fn remaining(&self) -> usize {
		self.bytes.len()
	}
}

/// Deserialize a proof directly from `&[u8]` while enforcing canonical Goldilocks encodings and
/// exact framing (`remaining == 0`) in a single pass.
pub fn deserialize_proof_canonical(
	proof_bytes: &[u8],
	common: &CommonCircuitData<F, D>,
) -> Result<ProofWithPublicInputs<F, C, D>, &'static str> {
	if proof_bytes.len() > crate::MAX_PROOF_BYTES {
		return Err("proof too large");
	}
	let mut reader = CanonicalSliceReader::new(proof_bytes);
	let proof = reader
		.read_proof_with_public_inputs::<F, C, D>(common)
		.map_err(|_| "proof deserialization or canonical check failed")?;
	if !reader.is_empty() {
		return Err("trailing bytes in proof encoding");
	}
	Ok(proof)
}

/// Closed-form barycentric interpolation over a multiplicative coset `c · {1, g, ..., g^{m-1}}`.
#[inline]
pub fn compute_evaluation_fast(
	x: F,
	x_index_within_coset: usize,
	arity_bits: usize,
	evals: &[Ext],
	beta: Ext,
) -> Ext {
	const MAX_STACK_ARITY: usize = 16;
	let arity = 1usize << arity_bits;
	debug_assert_eq!(evals.len(), arity);

	if arity > MAX_STACK_ARITY {
		let g = F::primitive_root_of_unity(arity_bits);
		let mut ordered = evals.to_vec();
		reverse_index_bits_in_place(&mut ordered);
		let rev_idx = reverse_bits(x_index_within_coset, arity_bits);
		let coset_start = x * g.exp_u64((arity - rev_idx) as u64);
		let points: Vec<_> = g
			.powers()
			.take(arity)
			.map(|y| ext_from_base(coset_start * y))
			.zip(ordered)
			.collect();
		let bw = barycentric_weights(&points);
		return interpolate(&points, beta, &bw);
	}

	let g = F::primitive_root_of_unity(arity_bits);
	let rev_idx = reverse_bits(x_index_within_coset, arity_bits);
	let coset_start = x * g.exp_u64((arity - rev_idx) as u64);

	let mut ordered_evals = [Ext::ZERO; MAX_STACK_ARITY];
	let mut g_pows = [F::ONE; MAX_STACK_ARITY];
	let mut diffs = [Ext::ZERO; MAX_STACK_ARITY];

	let mut gp = F::ONE;
	for i in 0..arity {
		let src = reverse_bits(i, arity_bits);
		let yi = evals[src];
		let xi = ext_from_base(coset_start * gp);
		let diff = beta - xi;
		if diff == Ext::ZERO {
			return yi;
		}
		ordered_evals[i] = yi;
		g_pows[i] = gp;
		diffs[i] = diff;
		gp *= g;
	}

	// Montgomery batch inversion of `diffs[0..arity]` using 1 field inversion.
	let mut prefix = [Ext::ONE; MAX_STACK_ARITY];
	prefix[0] = diffs[0];
	for i in 1..arity {
		prefix[i] = prefix[i - 1] * diffs[i];
	}
	let mut inv_prod = prefix[arity - 1].inverse();

	let mut num = Ext::ZERO;
	let mut den = Ext::ZERO;
	for i in (1..arity).rev() {
		let inv_diff = inv_prod * prefix[i - 1];
		inv_prod *= diffs[i];
		let term = ext_scalar_mul(inv_diff, g_pows[i]);
		den += term;
		num += term * ordered_evals[i];
	}
	// i = 0 (g_pows[0] == 1)
	den += inv_prod;
	num += inv_prod * ordered_evals[0];

	num * den.inverse()
}

/// Precomputed circuit layout dimensions for fast flat FRI combination and shape checks.
struct CircuitLayout {
	num_preprocessed: usize,
	num_wires: usize,
	num_zs_partial: usize,
	num_quotient: usize,
	num_challenges: usize,
	num_all_lookup: usize,
	oracle_leaf_lens: [usize; 4],
}

impl CircuitLayout {
	fn from_common(common: &CommonCircuitData<F, D>) -> Self {
		let cfg = &common.config;
		let leaf_hiding = common.fri_params.leaf_hiding;
		let num_preprocessed = common.num_constants + cfg.num_routed_wires;
		let num_wires = cfg.num_wires;
		let num_zs_partial = cfg.num_challenges * (1 + common.num_partial_products);
		let num_quotient = cfg.num_challenges * common.quotient_degree_factor;
		let num_all_lookup = cfg.num_challenges * common.num_lookup_polys;
		let oracle_leaf_lens = [
			num_preprocessed + salt_size(PlonkOracle::CONSTANTS_SIGMAS.blinding && leaf_hiding),
			num_wires + salt_size(PlonkOracle::WIRES.blinding && leaf_hiding),
			num_zs_partial +
				num_all_lookup +
				salt_size(PlonkOracle::ZS_PARTIAL_PRODUCTS.blinding && leaf_hiding),
			num_quotient + salt_size(PlonkOracle::QUOTIENT.blinding && leaf_hiding),
		];
		Self {
			num_preprocessed,
			num_wires,
			num_zs_partial,
			num_quotient,
			num_challenges: cfg.num_challenges,
			num_all_lookup,
			oracle_leaf_lens,
		}
	}
}

#[allow(clippy::too_many_arguments)]
fn eval_vanishing_poly_fast(
	common_data: &CommonCircuitData<F, D>,
	x: Ext,
	vars: EvaluationVars<F, D>,
	local_zs: &[Ext],
	next_zs: &[Ext],
	partial_products: &[Ext],
	s_sigmas: &[Ext],
	betas: &[F],
	gammas: &[F],
	alphas: &[F],
) -> Result<Vec<Ext>, &'static str> {
	if common_data.num_lookup_polys != 0 {
		return Err("lookup circuits require reference verifier");
	}
	let max_degree = common_data.permutation_partial_product_degree();
	let num_prods = common_data.num_partial_products;

	let mut constraint_terms = vec![Ext::ZERO; common_data.num_gate_constraints];
	for (i, gate) in common_data.gates.iter().enumerate() {
		let selector_index = common_data.selectors_info.selector_indices[i];
		let gate_constraints = gate.0.eval_filtered(
			vars,
			i,
			selector_index,
			common_data.selectors_info.groups[selector_index].clone(),
			common_data.selectors_info.num_selectors(),
			common_data.num_lookup_selectors,
		);
		for (j, c) in gate_constraints.into_iter().enumerate() {
			constraint_terms[j] += c;
		}
	}

	let num_challenges = common_data.config.num_challenges;
	let mut vanishing_z_1_terms = Vec::with_capacity(num_challenges);
	let mut vanishing_partial_products_terms = Vec::with_capacity(num_challenges * (num_prods + 1));

	let l_0_x = eval_l_0(common_data.degree(), x);
	let num_routed = common_data.config.num_routed_wires;

	for i in 0..num_challenges {
		let z_x = local_zs[i];
		let z_gx = next_zs[i];
		vanishing_z_1_terms.push(l_0_x * (z_x - Ext::ONE));

		let beta = betas[i];
		let gamma = ext_from_base(gammas[i]);
		let current_partials = &partial_products[i * num_prods..(i + 1) * num_prods];

		let num_chunks = num_routed.div_ceil(max_degree);
		if current_partials.len() + 1 != num_chunks {
			return Err("partial product count mismatch");
		}
		for c_idx in 0..num_chunks {
			let start = c_idx * max_degree;
			let end = (start + max_degree).min(num_routed);
			let mut num_prod = Ext::ONE;
			let mut den_prod = Ext::ONE;
			for (j, &s_sigma) in s_sigmas.iter().enumerate().take(end).skip(start) {
				let wire_val = vars.local_wires[j];
				let s_id = ext_scalar_mul(x, common_data.k_is[j]);
				num_prod *= wire_val + ext_scalar_mul(s_id, beta) + gamma;
				den_prod *= wire_val + ext_scalar_mul(s_sigma, beta) + gamma;
			}
			let prev_acc = if c_idx == 0 { z_x } else { current_partials[c_idx - 1] };
			let next_acc = if c_idx + 1 == num_chunks { z_gx } else { current_partials[c_idx] };
			vanishing_partial_products_terms.push(prev_acc * num_prod - next_acc * den_prod);
		}
	}

	let mut vanishing_terms = Vec::with_capacity(
		vanishing_z_1_terms.len() + vanishing_partial_products_terms.len() + constraint_terms.len(),
	);
	vanishing_terms.extend(vanishing_z_1_terms);
	vanishing_terms.extend(vanishing_partial_products_terms);
	vanishing_terms.extend(constraint_terms);

	let ext_alphas: Vec<Ext> = alphas.iter().map(|&a| ext_from_base(a)).collect();
	Ok(reduce_with_powers_multi(&vanishing_terms, &ext_alphas))
}

fn validate_shapes_fast(
	proof_with_pis: &ProofWithPublicInputs<F, C, D>,
	common_data: &CommonCircuitData<F, D>,
	layout: &CircuitLayout,
) -> Result<(), &'static str> {
	let ProofWithPublicInputs { proof, public_inputs } = proof_with_pis;
	if public_inputs.len() != common_data.num_public_inputs {
		return Err("public inputs length mismatch");
	}
	let config = &common_data.config;
	let cap_height = common_data.fri_params.config.cap_height;
	let Proof {
		wires_cap,
		plonk_zs_partial_products_cap,
		quotient_polys_cap,
		openings,
		opening_proof,
	} = proof;

	if wires_cap.height() != cap_height ||
		plonk_zs_partial_products_cap.height() != cap_height ||
		quotient_polys_cap.height() != cap_height
	{
		return Err("merkle cap height mismatch");
	}

	let OpeningSet {
		constants,
		plonk_sigmas,
		wires,
		plonk_zs,
		plonk_zs_next,
		partial_products,
		quotient_polys,
		lookup_zs,
		lookup_zs_next,
	} = openings;

	if constants.len() != common_data.num_constants ||
		plonk_sigmas.len() != config.num_routed_wires ||
		wires.len() != layout.num_wires ||
		plonk_zs.len() != layout.num_challenges ||
		plonk_zs_next.len() != layout.num_challenges ||
		partial_products.len() != layout.num_challenges * common_data.num_partial_products ||
		quotient_polys.len() != layout.num_quotient ||
		lookup_zs.len() != layout.num_all_lookup ||
		lookup_zs_next.len() != layout.num_all_lookup
	{
		return Err("opening set shape mismatch");
	}

	let params = &common_data.fri_params;
	if opening_proof.commit_phase_merkle_caps.len() != params.reduction_arity_bits.len() {
		return Err("commit phase merkle cap count mismatch");
	}
	for cap in &opening_proof.commit_phase_merkle_caps {
		if cap.height() != cap_height {
			return Err("commit phase merkle cap height mismatch");
		}
	}
	if opening_proof.query_round_proofs.len() != params.config.num_query_rounds {
		return Err("FRI query round count mismatch");
	}
	for qr in &opening_proof.query_round_proofs {
		if qr.initial_trees_proof.evals_proofs.len() != 4 {
			return Err("FRI initial oracle count mismatch");
		}
		for (i, (leaf, mp)) in qr.initial_trees_proof.evals_proofs.iter().enumerate() {
			if leaf.len() != layout.oracle_leaf_lens[i] ||
				mp.siblings.len() + cap_height != params.lde_bits()
			{
				return Err("FRI initial tree proof shape mismatch");
			}
		}
		if qr.steps.len() != params.reduction_arity_bits.len() {
			return Err("FRI steps length mismatch");
		}
		let mut cw_bits = params.lde_bits();
		for (step, &arity_bits) in qr.steps.iter().zip(&params.reduction_arity_bits) {
			let arity = 1usize << arity_bits;
			cw_bits = cw_bits.checked_sub(arity_bits).ok_or("FRI arity underflow")?;
			if step.evals.len() != arity || step.merkle_proof.siblings.len() + cap_height != cw_bits
			{
				return Err("FRI commit step shape mismatch");
			}
		}
	}
	if opening_proof.final_poly.coeffs.len() != params.final_poly_len() {
		return Err("FRI final poly length mismatch");
	}
	Ok(())
}

/// Precomputed FRI opening reductions and batch constants shared across all query rounds.
struct FriCombinePrecomputed {
	zeta: Ext,
	zeta_next: Ext,
	alpha: Ext,
	alpha_pow_next: Ext,
	reduced_opening_zeta: Ext,
	reduced_opening_next: Ext,
}

impl FriCombinePrecomputed {
	fn build(openings: &OpeningSet<F, D>, zeta: Ext, degree_bits: usize, alpha: Ext) -> Self {
		// Batch 0 (`zeta`): reverse Horner over [constants, sigmas, wires, zs, partial_products,
		// quotient_polys]
		let mut acc0 = Ext::ZERO;
		for slice in [
			openings.quotient_polys.as_slice(),
			openings.partial_products.as_slice(),
			openings.plonk_zs.as_slice(),
			openings.wires.as_slice(),
			openings.plonk_sigmas.as_slice(),
			openings.constants.as_slice(),
		] {
			for &v in slice.iter().rev() {
				acc0 = acc0 * alpha + v;
			}
		}
		// Batch 1 (`g * zeta`): reverse Horner over [plonk_zs_next]
		let mut acc1 = Ext::ZERO;
		for &v in openings.plonk_zs_next.iter().rev() {
			acc1 = acc1 * alpha + v;
		}
		let g = Ext::primitive_root_of_unity(degree_bits);
		let alpha_pow_next = alpha.exp_u64(openings.plonk_zs_next.len() as u64);
		Self {
			zeta,
			zeta_next: g * zeta,
			alpha,
			alpha_pow_next,
			reduced_opening_zeta: acc0,
			reduced_opening_next: acc1,
		}
	}

	/// Direct flat-slice FRI initial combination (zero allocations, zero `FriInstanceInfo`
	/// traversal).
	#[inline]
	fn combine_initial(&self, leaves: [&[F]; 4], layout: &CircuitLayout, subgroup_x: F) -> Ext {
		let sx = ext_from_base(subgroup_x);
		let alpha = self.alpha;

		// Batch 0 (`zeta`): reverse Horner over [quotient, zs_partial, wires, preprocessed]
		let mut r0 = Ext::ZERO;
		let slices_rev: [&[F]; 4] = [
			&leaves[3][..layout.num_quotient],
			&leaves[2][..layout.num_zs_partial],
			&leaves[1][..layout.num_wires],
			&leaves[0][..layout.num_preprocessed],
		];
		for slice in slices_rev {
			for &v in slice.iter().rev() {
				r0 = r0 * alpha + ext_from_base(v);
			}
		}
		let term0 = (r0 - self.reduced_opening_zeta) * (sx - self.zeta).inverse();

		// Batch 1 (`zeta_next`): reverse Horner over oracle 2 `0..num_challenges`
		let mut r1 = Ext::ZERO;
		for &v in leaves[2][..layout.num_challenges].iter().rev() {
			r1 = r1 * alpha + ext_from_base(v);
		}
		let term1 = (r1 - self.reduced_opening_next) * (sx - self.zeta_next).inverse();

		term0 * self.alpha_pow_next + term1
	}
}

/// Verify a single FRI query round using branchless Poseidon1 (used for remainder rounds).
#[allow(clippy::too_many_arguments)]
fn verify_fri_query_round_fast(
	layout: &CircuitLayout,
	pre: &FriCombinePrecomputed,
	fri_betas: &[Ext],
	initial_merkle_caps: &[&[HashOut<F>]; 4],
	proof: &Proof<F, C, D>,
	common_data: &CommonCircuitData<F, D>,
	mut x_index: usize,
	round_idx: usize,
) -> Result<(), &'static str> {
	let params = &common_data.fri_params;
	let fri_proof = &proof.opening_proof;
	let round = &fri_proof.query_round_proofs[round_idx];
	let n = params.lde_size();
	let log_n = n.trailing_zeros() as usize;

	// 1. Verify all 4 initial-tree Merkle proofs (zero leaf clone, zero Vec alloc).
	for (oracle_idx, (leaf, mp)) in round.initial_trees_proof.evals_proofs.iter().enumerate() {
		let mut digest = poseidon1_x4::hash_leaf_1(leaf);
		let mut idx = x_index;
		for sib in &mp.siblings {
			let sib_u64 = poseidon1_x4::hash_to_u64s(sib);
			let bit = idx & 1;
			idx >>= 1;
			digest = if bit == 1 {
				poseidon1_x4::two_to_one_1(sib_u64, digest)
			} else {
				poseidon1_x4::two_to_one_1(digest, sib_u64)
			};
		}
		let cap = initial_merkle_caps[oracle_idx];
		if idx >= cap.len() || digest != poseidon1_x4::hash_to_u64s(&cap[idx]) {
			return Err("initial merkle proof failed");
		}
	}

	// 2. Direct flat-slice FRI initial combination.
	let mut subgroup_x = F::MULTIPLICATIVE_GROUP_GENERATOR *
		F::primitive_root_of_unity(log_n).exp_u64(reverse_bits(x_index, log_n) as u64);
	let ep = &round.initial_trees_proof.evals_proofs;
	let leaves: [&[F]; 4] =
		[ep[0].0.as_slice(), ep[1].0.as_slice(), ep[2].0.as_slice(), ep[3].0.as_slice()];
	let mut old_eval = pre.combine_initial(leaves, layout, subgroup_x);

	// 3. FRI commit-phase steps: consistency check, closed-form coset interpolation, Merkle proof.
	for (step_idx, &arity_bits) in params.reduction_arity_bits.iter().enumerate() {
		let arity = 1usize << arity_bits;
		let evals = &round.steps[step_idx].evals;
		let coset_idx = x_index >> arity_bits;
		let within = x_index & (arity - 1);
		if evals[within] != old_eval {
			return Err("FRI consistency check failed");
		}
		old_eval =
			compute_evaluation_fast(subgroup_x, within, arity_bits, evals, fri_betas[step_idx]);

		let mut digest = poseidon1_x4::hash_ext_leaf_1(evals);
		let mut idx = coset_idx;
		for sib in &round.steps[step_idx].merkle_proof.siblings {
			let sib_u64 = poseidon1_x4::hash_to_u64s(sib);
			let bit = idx & 1;
			idx >>= 1;
			digest = if bit == 1 {
				poseidon1_x4::two_to_one_1(sib_u64, digest)
			} else {
				poseidon1_x4::two_to_one_1(digest, sib_u64)
			};
		}
		let cap = &fri_proof.commit_phase_merkle_caps[step_idx].0;
		if idx >= cap.len() || digest != poseidon1_x4::hash_to_u64s(&cap[idx]) {
			return Err("FRI commit merkle proof failed");
		}

		subgroup_x = subgroup_x.exp_power_of_2(arity_bits);
		x_index = coset_idx;
	}

	// 4. Final polynomial evaluation check.
	if fri_proof.final_poly.eval(ext_from_base(subgroup_x)) != old_eval {
		return Err("FRI final polynomial check failed");
	}
	Ok(())
}

/// Verify 4 independent FRI query rounds in lockstep using 4-way interleaved Poseidon1
/// (`permute_4`).
#[allow(clippy::too_many_arguments)]
fn verify_fri_query_batch_4(
	layout: &CircuitLayout,
	pre: &FriCombinePrecomputed,
	fri_betas: &[Ext],
	initial_merkle_caps: &[&[HashOut<F>]; 4],
	proof: &Proof<F, C, D>,
	common_data: &CommonCircuitData<F, D>,
	mut x_indices: [usize; 4],
	round_indices: [usize; 4],
) -> Result<(), &'static str> {
	let params = &common_data.fri_params;
	let fri_proof = &proof.opening_proof;
	let rounds = [
		&fri_proof.query_round_proofs[round_indices[0]],
		&fri_proof.query_round_proofs[round_indices[1]],
		&fri_proof.query_round_proofs[round_indices[2]],
		&fri_proof.query_round_proofs[round_indices[3]],
	];
	let n = params.lde_size();
	let log_n = n.trailing_zeros() as usize;
	let root_n = F::primitive_root_of_unity(log_n);

	// 1. Verify all 4 initial-tree Merkle proofs across the 4 rounds in 4-way lockstep.
	for (oracle_idx, &cap) in initial_merkle_caps.iter().enumerate() {
		let leaves: [&[F]; 4] = [
			rounds[0].initial_trees_proof.evals_proofs[oracle_idx].0.as_slice(),
			rounds[1].initial_trees_proof.evals_proofs[oracle_idx].0.as_slice(),
			rounds[2].initial_trees_proof.evals_proofs[oracle_idx].0.as_slice(),
			rounds[3].initial_trees_proof.evals_proofs[oracle_idx].0.as_slice(),
		];
		let mut digests = poseidon1_x4::hash_leaf_4(leaves);
		let mut idxs = x_indices;
		let depth = rounds[0].initial_trees_proof.evals_proofs[oracle_idx].1.siblings.len();
		for d in 0..depth {
			let mut lefts = [[0u64; 4]; 4];
			let mut rights = [[0u64; 4]; 4];
			for k in 0..4 {
				let sib = poseidon1_x4::hash_to_u64s(
					&rounds[k].initial_trees_proof.evals_proofs[oracle_idx].1.siblings[d],
				);
				let bit = idxs[k] & 1;
				idxs[k] >>= 1;
				if bit == 1 {
					lefts[k] = sib;
					rights[k] = digests[k];
				} else {
					lefts[k] = digests[k];
					rights[k] = sib;
				}
			}
			digests = poseidon1_x4::two_to_one_4(lefts, rights);
		}
		for k in 0..4 {
			if idxs[k] >= cap.len() || digests[k] != poseidon1_x4::hash_to_u64s(&cap[idxs[k]]) {
				return Err("initial merkle proof failed");
			}
		}
	}

	// 2. Direct flat-slice FRI initial combination for all 4 rounds.
	let mut subgroup_xs = [F::ZERO; 4];
	let mut old_evals = [Ext::ZERO; 4];
	for k in 0..4 {
		let sx = F::MULTIPLICATIVE_GROUP_GENERATOR *
			root_n.exp_u64(reverse_bits(x_indices[k], log_n) as u64);
		subgroup_xs[k] = sx;
		let ep = &rounds[k].initial_trees_proof.evals_proofs;
		let leaves: [&[F]; 4] =
			[ep[0].0.as_slice(), ep[1].0.as_slice(), ep[2].0.as_slice(), ep[3].0.as_slice()];
		old_evals[k] = pre.combine_initial(leaves, layout, sx);
	}

	// 3. FRI commit-phase steps in 4-way lockstep.
	for (step_idx, &arity_bits) in params.reduction_arity_bits.iter().enumerate() {
		let arity = 1usize << arity_bits;
		let beta = fri_betas[step_idx];
		let mut coset_idxs = [0usize; 4];
		for k in 0..4 {
			let evals = &rounds[k].steps[step_idx].evals;
			let coset_idx = x_indices[k] >> arity_bits;
			let within = x_indices[k] & (arity - 1);
			if evals[within] != old_evals[k] {
				return Err("FRI consistency check failed");
			}
			old_evals[k] = compute_evaluation_fast(subgroup_xs[k], within, arity_bits, evals, beta);
			coset_idxs[k] = coset_idx;
		}

		let step_evals: [&[Ext]; 4] = [
			rounds[0].steps[step_idx].evals.as_slice(),
			rounds[1].steps[step_idx].evals.as_slice(),
			rounds[2].steps[step_idx].evals.as_slice(),
			rounds[3].steps[step_idx].evals.as_slice(),
		];
		let mut digests = poseidon1_x4::hash_ext_leaf_4(step_evals);
		let mut idxs = coset_idxs;
		let depth = rounds[0].steps[step_idx].merkle_proof.siblings.len();
		for d in 0..depth {
			let mut lefts = [[0u64; 4]; 4];
			let mut rights = [[0u64; 4]; 4];
			for k in 0..4 {
				let sib =
					poseidon1_x4::hash_to_u64s(&rounds[k].steps[step_idx].merkle_proof.siblings[d]);
				let bit = idxs[k] & 1;
				idxs[k] >>= 1;
				if bit == 1 {
					lefts[k] = sib;
					rights[k] = digests[k];
				} else {
					lefts[k] = digests[k];
					rights[k] = sib;
				}
			}
			digests = poseidon1_x4::two_to_one_4(lefts, rights);
		}
		let cap = &fri_proof.commit_phase_merkle_caps[step_idx].0;
		for k in 0..4 {
			if idxs[k] >= cap.len() || digests[k] != poseidon1_x4::hash_to_u64s(&cap[idxs[k]]) {
				return Err("FRI commit merkle proof failed");
			}
			subgroup_xs[k] = subgroup_xs[k].exp_power_of_2(arity_bits);
			x_indices[k] = coset_idxs[k];
		}
	}

	// 4. Final polynomial evaluation checks.
	for k in 0..4 {
		if fri_proof.final_poly.eval(ext_from_base(subgroup_xs[k])) != old_evals[k] {
			return Err("FRI final polynomial check failed");
		}
	}
	Ok(())
}

/// Verify 2 independent FRI query rounds in lockstep using 2-way interleaved Poseidon1
/// (`permute_2`).
///
/// Used for fine-grained 14-task parallel work stealing across heterogeneous P-core/E-core
/// topologies.
#[allow(clippy::too_many_arguments)]
fn verify_fri_query_batch_2(
	layout: &CircuitLayout,
	pre: &FriCombinePrecomputed,
	fri_betas: &[Ext],
	initial_merkle_caps: &[&[HashOut<F>]; 4],
	proof: &Proof<F, C, D>,
	common_data: &CommonCircuitData<F, D>,
	mut x_indices: [usize; 2],
	round_indices: [usize; 2],
) -> Result<(), &'static str> {
	let params = &common_data.fri_params;
	let fri_proof = &proof.opening_proof;
	let rounds = [
		&fri_proof.query_round_proofs[round_indices[0]],
		&fri_proof.query_round_proofs[round_indices[1]],
	];
	let n = params.lde_size();
	let log_n = n.trailing_zeros() as usize;
	let root_n = F::primitive_root_of_unity(log_n);

	for (oracle_idx, &cap) in initial_merkle_caps.iter().enumerate() {
		let leaves: [&[F]; 2] = [
			rounds[0].initial_trees_proof.evals_proofs[oracle_idx].0.as_slice(),
			rounds[1].initial_trees_proof.evals_proofs[oracle_idx].0.as_slice(),
		];
		let mut digests = poseidon1_x4::hash_leaf_2(leaves);
		let mut idxs = x_indices;
		let depth = rounds[0].initial_trees_proof.evals_proofs[oracle_idx].1.siblings.len();
		for d in 0..depth {
			let mut lefts = [[0u64; 4]; 2];
			let mut rights = [[0u64; 4]; 2];
			for k in 0..2 {
				let sib = poseidon1_x4::hash_to_u64s(
					&rounds[k].initial_trees_proof.evals_proofs[oracle_idx].1.siblings[d],
				);
				let bit = idxs[k] & 1;
				idxs[k] >>= 1;
				if bit == 1 {
					lefts[k] = sib;
					rights[k] = digests[k];
				} else {
					lefts[k] = digests[k];
					rights[k] = sib;
				}
			}
			digests = poseidon1_x4::two_to_one_2(lefts, rights);
		}
		for k in 0..2 {
			if idxs[k] >= cap.len() || digests[k] != poseidon1_x4::hash_to_u64s(&cap[idxs[k]]) {
				return Err("initial merkle proof failed");
			}
		}
	}

	let mut subgroup_xs = [F::ZERO; 2];
	let mut old_evals = [Ext::ZERO; 2];
	for k in 0..2 {
		let sx = F::MULTIPLICATIVE_GROUP_GENERATOR *
			root_n.exp_u64(reverse_bits(x_indices[k], log_n) as u64);
		subgroup_xs[k] = sx;
		let ep = &rounds[k].initial_trees_proof.evals_proofs;
		let leaves: [&[F]; 4] =
			[ep[0].0.as_slice(), ep[1].0.as_slice(), ep[2].0.as_slice(), ep[3].0.as_slice()];
		old_evals[k] = pre.combine_initial(leaves, layout, sx);
	}

	for (step_idx, &arity_bits) in params.reduction_arity_bits.iter().enumerate() {
		let arity = 1usize << arity_bits;
		let beta = fri_betas[step_idx];
		let mut coset_idxs = [0usize; 2];
		for k in 0..2 {
			let evals = &rounds[k].steps[step_idx].evals;
			let coset_idx = x_indices[k] >> arity_bits;
			let within = x_indices[k] & (arity - 1);
			if evals[within] != old_evals[k] {
				return Err("FRI consistency check failed");
			}
			old_evals[k] = compute_evaluation_fast(subgroup_xs[k], within, arity_bits, evals, beta);
			coset_idxs[k] = coset_idx;
		}

		let step_evals: [&[Ext]; 2] = [
			rounds[0].steps[step_idx].evals.as_slice(),
			rounds[1].steps[step_idx].evals.as_slice(),
		];
		let mut digests = poseidon1_x4::hash_ext_leaf_2(step_evals);
		let mut idxs = coset_idxs;
		let depth = rounds[0].steps[step_idx].merkle_proof.siblings.len();
		for d in 0..depth {
			let mut lefts = [[0u64; 4]; 2];
			let mut rights = [[0u64; 4]; 2];
			for k in 0..2 {
				let sib =
					poseidon1_x4::hash_to_u64s(&rounds[k].steps[step_idx].merkle_proof.siblings[d]);
				let bit = idxs[k] & 1;
				idxs[k] >>= 1;
				if bit == 1 {
					lefts[k] = sib;
					rights[k] = digests[k];
				} else {
					lefts[k] = digests[k];
					rights[k] = sib;
				}
			}
			digests = poseidon1_x4::two_to_one_2(lefts, rights);
		}
		let cap = &fri_proof.commit_phase_merkle_caps[step_idx].0;
		for k in 0..2 {
			if idxs[k] >= cap.len() || digests[k] != poseidon1_x4::hash_to_u64s(&cap[idxs[k]]) {
				return Err("FRI commit merkle proof failed");
			}
			subgroup_xs[k] = subgroup_xs[k].exp_power_of_2(arity_bits);
			x_indices[k] = coset_idxs[k];
		}
	}

	for k in 0..2 {
		if fri_proof.final_poly.eval(ext_from_base(subgroup_xs[k])) != old_evals[k] {
			return Err("FRI final polynomial check failed");
		}
	}
	Ok(())
}

/// Verify a contiguous range `[start..end)` of FRI query rounds using 4-way, 2-way, and 1-way
/// batches.
#[allow(clippy::too_many_arguments)]
fn verify_fri_query_range(
	layout: &CircuitLayout,
	pre: &FriCombinePrecomputed,
	fri_betas: &[Ext],
	initial_merkle_caps: &[&[HashOut<F>]; 4],
	proof: &Proof<F, C, D>,
	common_data: &CommonCircuitData<F, D>,
	query_indices: &[usize],
	start: usize,
	end: usize,
) -> Result<(), &'static str> {
	let mut q = start;
	while q + 4 <= end {
		verify_fri_query_batch_4(
			layout,
			pre,
			fri_betas,
			initial_merkle_caps,
			proof,
			common_data,
			[query_indices[q], query_indices[q + 1], query_indices[q + 2], query_indices[q + 3]],
			[q, q + 1, q + 2, q + 3],
		)?;
		q += 4;
	}
	while q + 2 <= end {
		verify_fri_query_batch_2(
			layout,
			pre,
			fri_betas,
			initial_merkle_caps,
			proof,
			common_data,
			[query_indices[q], query_indices[q + 1]],
			[q, q + 1],
		)?;
		q += 2;
	}
	while q < end {
		verify_fri_query_round_fast(
			layout,
			pre,
			fri_betas,
			initial_merkle_caps,
			proof,
			common_data,
			query_indices[q],
			q,
		)?;
		q += 1;
	}
	Ok(())
}

/// Persistent spin-then-park worker pool for zero-spawn parallel FRI batch verification.
///
/// - Eliminates ~150–250 µs of per-proof `std::thread::scope` OS thread creation/teardown overhead.
/// - Non-blocking under concurrent callers (`try_lock`): if another RPC thread currently holds the
///   helper pool, the caller runs its FRI rounds directly on its own thread with zero contention
///   and zero oversubscription.
/// - Zero idle CPU: helpers spin briefly (~15 µs) for back-to-back burst latency, then park on a
///   per-helper `std::thread::park()` / `Thread::unpark()` with a SeqCst Dekker barrier (provably
///   free of lost wakeups and free of `Condvar::notify_all()` mutex serialization).
#[cfg(feature = "std")]
mod worker_pool {
	use std::{
		any::Any,
		panic::{catch_unwind, resume_unwind, AssertUnwindSafe},
		sync::{
			atomic::{AtomicBool, AtomicPtr, AtomicU64, AtomicUsize, Ordering},
			Arc, Mutex, OnceLock, PoisonError,
		},
	};

	const MAX_HELPERS: usize = 7;
	const SPIN_ITERS: usize = 1_500;

	type TaskFn = fn(*const (), usize);

	struct RemainingGuard<'a>(&'a AtomicUsize);
	impl Drop for RemainingGuard<'_> {
		fn drop(&mut self) {
			self.0.fetch_sub(1, Ordering::Release);
		}
	}

	#[repr(align(64))]
	struct CachePaddedBool(AtomicBool);

	struct Shared {
		/// Packed `(generation << 8) | active_helpers` so helpers always observe a consistent
		/// `(generation, active_helpers)` pair in a single atomic load.
		state: AtomicU64,
		total_tasks: AtomicUsize,
		next_task: AtomicUsize,
		remaining: AtomicUsize,
		data_ptr: AtomicPtr<()>,
		fn_ptr: AtomicPtr<()>,
		parked: [CachePaddedBool; MAX_HELPERS],
		/// First panic raised by a task, re-raised on the caller.
		panic: Mutex<Option<alloc::boxed::Box<dyn Any + Send>>>,
	}

	// SAFETY: `data_ptr` and `fn_ptr` are only read by helpers while the caller holds
	// `dispatch_lock` and blocks until `remaining == 0` before returning or unwinding (strict
	// scoped lifetime).
	unsafe impl Sync for Shared {}
	unsafe impl Send for Shared {}

	impl Shared {
		/// Run tasks until none are left. Panics are stored, not unwound, so the caller always
		/// waits for the helpers and helper threads survive.
		fn drain_tasks(&self, run: impl Fn(usize)) {
			let total = self.total_tasks.load(Ordering::Acquire);
			let result = catch_unwind(AssertUnwindSafe(|| loop {
				let idx = self.next_task.fetch_add(1, Ordering::Relaxed);
				if idx >= total {
					break;
				}
				run(idx);
			}));
			if let Err(payload) = result {
				self.panic.lock().unwrap_or_else(PoisonError::into_inner).get_or_insert(payload);
			}
		}
	}

	pub struct FriWorkerPool {
		dispatch_lock: Mutex<()>,
		helper_threads: alloc::vec::Vec<std::thread::Thread>,
		shared: Arc<Shared>,
	}

	impl FriWorkerPool {
		fn new(target_helpers: usize) -> Self {
			let shared = Arc::new(Shared {
				state: AtomicU64::new(0),
				total_tasks: AtomicUsize::new(0),
				next_task: AtomicUsize::new(0),
				remaining: AtomicUsize::new(0),
				data_ptr: AtomicPtr::new(core::ptr::null_mut()),
				fn_ptr: AtomicPtr::new(core::ptr::null_mut()),
				parked: core::array::from_fn(|_| CachePaddedBool(AtomicBool::new(false))),
				panic: Mutex::new(None),
			});

			let mut helper_threads = alloc::vec::Vec::with_capacity(target_helpers);
			for helper_id in 0..target_helpers {
				let sh = Arc::clone(&shared);
				if let Ok(handle) = std::thread::Builder::new()
					.name(alloc::format!("wormhole-fri-{helper_id}"))
					.spawn(move || helper_loop(helper_id, sh))
				{
					helper_threads.push(handle.thread().clone());
				} else {
					break;
				}
			}

			Self { dispatch_lock: Mutex::new(()), helper_threads, shared }
		}

		/// Execute `total_tasks` indexed tasks across up to `max_threads` threads (including
		/// caller).
		///
		/// Falls back to inline execution if the pool is already busy with another concurrent
		/// caller. A task panic is re-raised here once all helpers are done.
		pub fn run_tasks<FTask>(&self, max_threads: usize, total_tasks: usize, task: &FTask)
		where
			FTask: Fn(usize) + Sync,
		{
			let num_helpers = self.helper_threads.len();
			if max_threads <= 1 || total_tasks <= 1 || num_helpers == 0 {
				for t in 0..total_tasks {
					task(t);
				}
				return;
			}

			let Ok(guard) = self.dispatch_lock.try_lock() else {
				// Another concurrent verification owns the helper pool; execute inline (optimal for
				// throughput).
				for t in 0..total_tasks {
					task(t);
				}
				return;
			};

			fn trampoline<FTask: Fn(usize) + Sync>(ptr: *const (), task_idx: usize) {
				// SAFETY: `ptr` points to `task: &FTask` on the caller's stack, which remains valid
				// until `remaining` reaches 0 before `run_tasks` returns or unwinds.
				let f = unsafe { &*(ptr as *const FTask) };
				f(task_idx);
			}

			let active_helpers = (max_threads - 1).min(total_tasks - 1).min(num_helpers);
			let f_raw: TaskFn = trampoline::<FTask>;

			self.shared.fn_ptr.store(f_raw as *mut (), Ordering::Relaxed);
			self.shared.data_ptr.store(task as *const FTask as *mut (), Ordering::Relaxed);
			self.shared.total_tasks.store(total_tasks, Ordering::Relaxed);
			self.shared.next_task.store(0, Ordering::Relaxed);
			self.shared.remaining.store(active_helpers, Ordering::Relaxed);

			// Publish `(next_gen << 8) | active_helpers` atomically (SeqCst pairs with per-helper
			// `parked[i]`). Only unpark the helpers actually needed for this dispatch.
			let prev_gen = self.shared.state.load(Ordering::Relaxed) >> 8;
			let next_state = ((prev_gen + 1) << 8) | (active_helpers as u64);
			self.shared.state.store(next_state, Ordering::SeqCst);
			for (i, thread) in self.helper_threads[..active_helpers].iter().enumerate() {
				if self.shared.parked[i].0.load(Ordering::SeqCst) {
					thread.unpark();
				}
			}

			// Caller executes tasks alongside helpers via lock-free work stealing.
			self.shared.drain_tasks(task);

			// Wait for all active helpers to finish before invalidating `data_ptr`.
			while self.shared.remaining.load(Ordering::Acquire) != 0 {
				core::hint::spin_loop();
			}
			self.shared.data_ptr.store(core::ptr::null_mut(), Ordering::Relaxed);

			let panic = self.shared.panic.lock().unwrap_or_else(PoisonError::into_inner).take();
			// Release before unwinding: a poisoned lock would force inline execution forever.
			drop(guard);
			if let Some(payload) = panic {
				resume_unwind(payload);
			}
		}
	}

	fn helper_loop(helper_id: usize, sh: Arc<Shared>) {
		// Always start at generation 0 so a helper spawned slightly after the first dispatch
		// never skips generation 1.
		let mut seen_gen = 0u64;
		loop {
			let mut st = sh.state.load(Ordering::Acquire);
			if (st >> 8) == seen_gen {
				for _ in 0..SPIN_ITERS {
					core::hint::spin_loop();
					st = sh.state.load(Ordering::Acquire);
					if (st >> 8) != seen_gen {
						break;
					}
				}
			}
			if (st >> 8) == seen_gen {
				sh.parked[helper_id].0.store(true, Ordering::SeqCst);
				loop {
					st = sh.state.load(Ordering::SeqCst);
					if (st >> 8) != seen_gen {
						break;
					}
					std::thread::park();
				}
				sh.parked[helper_id].0.store(false, Ordering::Relaxed);
			}

			seen_gen = st >> 8;
			let active = (st & 0xFF) as usize;
			if helper_id >= active {
				continue;
			}

			let _done = RemainingGuard(&sh.remaining);
			let fn_raw = sh.fn_ptr.load(Ordering::Acquire);
			let data = sh.data_ptr.load(Ordering::Acquire) as *const ();
			// SAFETY: `fn_raw` was stored from a valid `TaskFn` before `state` was published.
			let fn_ptr: TaskFn = unsafe { core::mem::transmute(fn_raw) };

			sh.drain_tasks(|idx| fn_ptr(data, idx));
		}
	}

	pub fn global_pool() -> &'static FriWorkerPool {
		static POOL: OnceLock<FriWorkerPool> = OnceLock::new();
		POOL.get_or_init(|| {
			let avail = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
			FriWorkerPool::new(avail.saturating_sub(1).min(MAX_HELPERS))
		})
	}

	#[cfg(test)]
	mod tests {
		use super::*;
		use std::{
			sync::{mpsc, Barrier},
			thread,
			time::Duration,
		};

		fn check_panics(pool: &FriWorkerPool, caller_panics: bool, helper_panics: bool) {
			// Both tasks meet at the barrier, so the caller and the helper run one each.
			let barrier = Barrier::new(2);
			let finished = AtomicUsize::new(0);
			let caller = thread::current().id();
			let task = |_: usize| {
				barrier.wait();
				let on_caller = thread::current().id() == caller;
				if (on_caller && caller_panics) || (!on_caller && helper_panics) {
					panic!("task panic");
				}
				thread::sleep(Duration::from_millis(50));
				finished.fetch_add(1, Ordering::SeqCst);
			};
			let result = catch_unwind(AssertUnwindSafe(|| pool.run_tasks(2, 2, &task)));

			let panics = caller_panics as usize + helper_panics as usize;
			assert_eq!(finished.load(Ordering::SeqCst), 2 - panics, "returned before tasks ended");
			match result {
				Ok(()) => assert_eq!(panics, 0, "task panic was swallowed"),
				Err(payload) => assert_eq!(payload.downcast_ref::<&str>(), Some(&"task panic")),
			}
		}

		#[test]
		fn task_panics_reach_caller_and_keep_pool_usable() {
			let (tx, rx) = mpsc::channel();
			thread::spawn(move || {
				let pool = FriWorkerPool::new(1);
				for (caller, helper) in [(true, false), (false, true), (true, true), (false, false)]
				{
					check_panics(&pool, caller, helper);
				}
				tx.send(()).expect("test is waiting");
			});
			rx.recv_timeout(Duration::from_secs(10)).expect("pool hung or check failed");
		}
	}
}

#[cfg(feature = "std")]
#[inline]
fn fri_batch_size(max_threads: usize, num_queries: usize) -> usize {
	// On aarch64 (2-wide NEON), 2-way Poseidon1 is within ~10% of 4-way, so 2-round work stealing
	// at >= 6 threads smooths heterogeneous P/E-core tail latency. On x86_64 (4-wide AVX2), 2-way
	// wastes half the YMM register (~2x slower per perm), so keep full 4-query batches.
	#[cfg(target_arch = "aarch64")]
	{
		if max_threads >= 6 && num_queries >= 12 {
			2
		} else {
			4
		}
	}
	#[cfg(not(target_arch = "aarch64"))]
	{
		let _ = (max_threads, num_queries);
		4
	}
}

/// Per-phase timing breakdown (in microseconds) for profiling verification hotspots.
#[cfg(feature = "std")]
#[derive(Debug, Default, Clone, Copy)]
pub struct PhaseBreakdownUs {
	pub deser_canon: f64,
	pub shape_check: f64,
	pub public_inputs_hash: f64,
	pub challenges_and_pow: f64,
	pub vanishing_poly: f64,
	pub fri_precompute: f64,
	pub fri_queries: f64,
}

/// Core accelerated verification of a parsed `ProofWithPublicInputs`.
pub fn verify_parsed_fast(
	proof_with_pis: &ProofWithPublicInputs<F, C, D>,
	verifier_data: &VerifierOnlyCircuitData<C, D>,
	common_data: &CommonCircuitData<F, D>,
	max_threads: usize,
) -> Result<(), &'static str> {
	verify_parsed_fast_inner(proof_with_pis, verifier_data, common_data, max_threads, None)
}

fn verify_parsed_fast_inner(
	proof_with_pis: &ProofWithPublicInputs<F, C, D>,
	verifier_data: &VerifierOnlyCircuitData<C, D>,
	common_data: &CommonCircuitData<F, D>,
	max_threads: usize,
	precomputed_pi_hash: Option<HashOut<F>>,
) -> Result<(), &'static str> {
	let layout = CircuitLayout::from_common(common_data);
	validate_shapes_fast(proof_with_pis, common_data, &layout)?;

	let public_inputs_hash = precomputed_pi_hash
		.unwrap_or_else(|| poseidon_fast::hash_no_pad(&proof_with_pis.public_inputs));
	let challenges = proof_with_pis
		.get_challenges(public_inputs_hash, &verifier_data.circuit_digest, common_data)
		.map_err(|_| "challenge derivation failed")?;

	// Check FRI PoW witness FIRST (rejects 99.998% of forged/mutated-PI proofs before any Merkle
	// work).
	let params = &common_data.fri_params;
	if challenges.fri_challenges.fri_pow_response.to_canonical_u64().leading_zeros() <
		params.config.proof_of_work_bits
	{
		return Err("invalid FRI proof of work witness");
	}

	let proof = &proof_with_pis.proof;
	let vars = EvaluationVars {
		local_constants: &proof.openings.constants,
		local_wires: &proof.openings.wires,
		public_inputs_hash: &public_inputs_hash,
	};
	let vanishing_polys_zeta = eval_vanishing_poly_fast(
		common_data,
		challenges.plonk_zeta,
		vars,
		&proof.openings.plonk_zs,
		&proof.openings.plonk_zs_next,
		&proof.openings.partial_products,
		&proof.openings.plonk_sigmas,
		&challenges.plonk_betas,
		&challenges.plonk_gammas,
		&challenges.plonk_alphas,
	)?;

	let zeta_pow_deg = challenges.plonk_zeta.exp_power_of_2(common_data.degree_bits());
	let z_h_zeta = zeta_pow_deg - Ext::ONE;
	for (i, chunk) in proof
		.openings
		.quotient_polys
		.chunks(common_data.quotient_degree_factor)
		.enumerate()
	{
		if vanishing_polys_zeta[i] != z_h_zeta * reduce_with_powers(chunk, zeta_pow_deg) {
			return Err("vanishing polynomial identity failed");
		}
	}

	let pre = FriCombinePrecomputed::build(
		&proof.openings,
		challenges.plonk_zeta,
		common_data.degree_bits(),
		challenges.fri_challenges.fri_alpha,
	);
	let initial_merkle_caps: [&[HashOut<F>]; 4] = [
		verifier_data.constants_sigmas_cap.0.as_slice(),
		proof.wires_cap.0.as_slice(),
		proof.plonk_zs_partial_products_cap.0.as_slice(),
		proof.quotient_polys_cap.0.as_slice(),
	];

	let fri_challenges = &challenges.fri_challenges;
	let num_queries = proof.opening_proof.query_round_proofs.len();

	#[cfg(feature = "std")]
	if max_threads > 1 && num_queries >= 8 {
		let batch_size = fri_batch_size(max_threads, num_queries);
		let num_batches = num_queries.div_ceil(batch_size);
		let err = std::sync::atomic::AtomicBool::new(false);
		let betas_ref = fri_challenges.fri_betas.as_slice();
		let indices_ref = fri_challenges.fri_query_indices.as_slice();
		let task = |batch_idx: usize| {
			if err.load(std::sync::atomic::Ordering::Relaxed) {
				return;
			}
			let start = batch_idx * batch_size;
			let end = (start + batch_size).min(num_queries);
			if verify_fri_query_range(
				&layout,
				&pre,
				betas_ref,
				&initial_merkle_caps,
				proof,
				common_data,
				indices_ref,
				start,
				end,
			)
			.is_err()
			{
				err.store(true, std::sync::atomic::Ordering::Relaxed);
			}
		};
		worker_pool::global_pool().run_tasks(max_threads, num_batches, &task);
		if err.load(std::sync::atomic::Ordering::Relaxed) {
			return Err("FRI query verification failed");
		}
		return Ok(());
	}

	let _ = max_threads;
	verify_fri_query_range(
		&layout,
		&pre,
		&fri_challenges.fri_betas,
		&initial_merkle_caps,
		proof,
		common_data,
		&fri_challenges.fri_query_indices,
		0,
		num_queries,
	)?;
	Ok(())
}

/// Profiled end-to-end verification returning a per-phase latency breakdown (in microseconds).
#[cfg(feature = "std")]
pub fn profile_bytes_fast(
	verifier: &WormholeVerifier,
	proof_bytes: &[u8],
	max_threads: usize,
) -> Result<PhaseBreakdownUs, &'static str> {
	use std::time::Instant;
	let common_data = &verifier.circuit_data.common;
	let verifier_data = &verifier.circuit_data.verifier_only;

	let t0 = Instant::now();
	let proof_with_pis = deserialize_proof_canonical(proof_bytes, common_data)?;
	let t1 = Instant::now();

	let layout = CircuitLayout::from_common(common_data);
	validate_shapes_fast(&proof_with_pis, common_data, &layout)?;
	let t2 = Instant::now();

	let public_inputs_hash = poseidon_fast::hash_no_pad(&proof_with_pis.public_inputs);
	let t3 = Instant::now();

	let challenges = proof_with_pis
		.get_challenges(public_inputs_hash, &verifier_data.circuit_digest, common_data)
		.map_err(|_| "challenge derivation failed")?;
	let params = &common_data.fri_params;
	if challenges.fri_challenges.fri_pow_response.to_canonical_u64().leading_zeros() <
		params.config.proof_of_work_bits
	{
		return Err("invalid FRI proof of work witness");
	}
	let t4 = Instant::now();

	let proof = &proof_with_pis.proof;
	let vars = EvaluationVars {
		local_constants: &proof.openings.constants,
		local_wires: &proof.openings.wires,
		public_inputs_hash: &public_inputs_hash,
	};
	let vanishing_polys_zeta = eval_vanishing_poly_fast(
		common_data,
		challenges.plonk_zeta,
		vars,
		&proof.openings.plonk_zs,
		&proof.openings.plonk_zs_next,
		&proof.openings.partial_products,
		&proof.openings.plonk_sigmas,
		&challenges.plonk_betas,
		&challenges.plonk_gammas,
		&challenges.plonk_alphas,
	)?;
	let zeta_pow_deg = challenges.plonk_zeta.exp_power_of_2(common_data.degree_bits());
	let z_h_zeta = zeta_pow_deg - Ext::ONE;
	for (i, chunk) in proof
		.openings
		.quotient_polys
		.chunks(common_data.quotient_degree_factor)
		.enumerate()
	{
		if vanishing_polys_zeta[i] != z_h_zeta * reduce_with_powers(chunk, zeta_pow_deg) {
			return Err("vanishing polynomial identity failed");
		}
	}
	let t5 = Instant::now();

	let pre = FriCombinePrecomputed::build(
		&proof.openings,
		challenges.plonk_zeta,
		common_data.degree_bits(),
		challenges.fri_challenges.fri_alpha,
	);
	let initial_merkle_caps: [&[HashOut<F>]; 4] = [
		verifier_data.constants_sigmas_cap.0.as_slice(),
		proof.wires_cap.0.as_slice(),
		proof.plonk_zs_partial_products_cap.0.as_slice(),
		proof.quotient_polys_cap.0.as_slice(),
	];
	let t6 = Instant::now();

	let fri_challenges = &challenges.fri_challenges;
	let num_queries = proof.opening_proof.query_round_proofs.len();
	if max_threads > 1 && num_queries >= 8 {
		let batch_size = fri_batch_size(max_threads, num_queries);
		let num_batches = num_queries.div_ceil(batch_size);
		let err = std::sync::atomic::AtomicBool::new(false);
		let betas_ref = fri_challenges.fri_betas.as_slice();
		let indices_ref = fri_challenges.fri_query_indices.as_slice();
		let task = |batch_idx: usize| {
			if err.load(std::sync::atomic::Ordering::Relaxed) {
				return;
			}
			let start = batch_idx * batch_size;
			let end = (start + batch_size).min(num_queries);
			if verify_fri_query_range(
				&layout,
				&pre,
				betas_ref,
				&initial_merkle_caps,
				proof,
				common_data,
				indices_ref,
				start,
				end,
			)
			.is_err()
			{
				err.store(true, std::sync::atomic::Ordering::Relaxed);
			}
		};
		worker_pool::global_pool().run_tasks(max_threads, num_batches, &task);
		if err.load(std::sync::atomic::Ordering::Relaxed) {
			return Err("FRI query verification failed");
		}
	} else {
		verify_fri_query_range(
			&layout,
			&pre,
			&fri_challenges.fri_betas,
			&initial_merkle_caps,
			proof,
			common_data,
			&fri_challenges.fri_query_indices,
			0,
			num_queries,
		)?;
	}
	let t7 = Instant::now();

	Ok(PhaseBreakdownUs {
		deser_canon: (t1 - t0).as_secs_f64() * 1e6,
		shape_check: (t2 - t1).as_secs_f64() * 1e6,
		public_inputs_hash: (t3 - t2).as_secs_f64() * 1e6,
		challenges_and_pow: (t4 - t3).as_secs_f64() * 1e6,
		vanishing_poly: (t5 - t4).as_secs_f64() * 1e6,
		fri_precompute: (t6 - t5).as_secs_f64() * 1e6,
		fri_queries: (t7 - t6).as_secs_f64() * 1e6,
	})
}

#[cfg(feature = "std")]
fn hash_canonical_pis_le_bytes(pi_bytes: &[u8]) -> Result<HashOut<F>, &'static str> {
	let mut pis = Vec::with_capacity(pi_bytes.len() / 8);
	for chunk in pi_bytes.chunks_exact(8) {
		let mut arr = [0u8; 8];
		arr.copy_from_slice(chunk);
		let v = u64::from_le_bytes(arr);
		if v >= GOLDILOCKS_ORDER {
			return Err("non-canonical public input");
		}
		pis.push(F::from_canonical_u64(v));
	}
	Ok(poseidon_fast::hash_no_pad(&pis))
}

/// Full end-to-end accelerated verification from raw `proof_bytes`.
pub fn verify_bytes_fast(
	verifier: &WormholeVerifier,
	proof_bytes: &[u8],
	max_threads: usize,
) -> Result<(), &'static str> {
	let common = &verifier.circuit_data.common;

	// For large public-input circuits (e.g. `public_batch` with 5,206 PIs), overlap
	// `public_inputs_hash` (on a pool helper) with `deserialize_proof_canonical` (on caller).
	#[cfg(feature = "std")]
	if max_threads > 1 &&
		common.num_public_inputs >= 256 &&
		proof_bytes.len() <= crate::MAX_PROOF_BYTES &&
		proof_bytes.len() >= common.num_public_inputs * 8
	{
		let pi_tail = &proof_bytes[proof_bytes.len() - common.num_public_inputs * 8..];
		let proof_slot = std::sync::Mutex::new(None);
		let hash_slot = std::sync::Mutex::new(None);
		let task = |idx: usize| {
			if idx == 0 {
				let res = hash_canonical_pis_le_bytes(pi_tail);
				if let Ok(mut g) = hash_slot.lock() {
					*g = Some(res);
				}
			} else {
				let res = deserialize_proof_canonical(proof_bytes, common);
				if let Ok(mut g) = proof_slot.lock() {
					*g = Some(res);
				}
			}
		};
		worker_pool::global_pool().run_tasks(2, 2, &task);
		let proof =
			proof_slot.into_inner().ok().flatten().ok_or("proof deserialization failed")??;
		let pi_hash =
			hash_slot.into_inner().ok().flatten().ok_or("public inputs hash failed")??;
		return verify_parsed_fast_inner(
			&proof,
			&verifier.circuit_data.verifier_only,
			common,
			max_threads,
			Some(pi_hash),
		);
	}

	let proof = deserialize_proof_canonical(proof_bytes, common)?;
	verify_parsed_fast_inner(
		&proof,
		&verifier.circuit_data.verifier_only,
		common,
		max_threads,
		None,
	)
}

#[cfg(test)]
mod tests {
	use super::*;

	const PRIVATE_HEX: &str = include_str!("../test-data/private_batch.hex");
	const PUBLIC_HEX: &str = include_str!("../test-data/public_batch.hex");

	fn reference_verify(verifier: &WormholeVerifier, proof_bytes: &[u8]) -> bool {
		if proof_bytes.len() > crate::MAX_PROOF_BYTES {
			return false;
		}
		let Ok(proof) = ProofWithPublicInputs::<F, C, D>::from_bytes(
			proof_bytes.to_vec(),
			&verifier.circuit_data.common,
		) else {
			return false;
		};
		if proof.to_bytes().as_slice() != proof_bytes {
			return false;
		}
		verifier.verify(proof).is_ok()
	}

	fn assert_differential(verifier: &WormholeVerifier, valid_bytes: &[u8]) {
		let mut cases: Vec<(&str, Vec<u8>, bool)> = vec![("valid", valid_bytes.to_vec(), true)];

		for &(label, pct) in
			&[("flip_0", 0usize), ("flip_25", 25), ("flip_75", 75), ("flip_end", 100)]
		{
			let mut b = valid_bytes.to_vec();
			let idx = if pct == 100 { b.len() - 1 } else { (b.len() * pct) / 100 };
			b[idx] ^= 0x01;
			cases.push((label, b, false));
		}
		{
			let mut b = valid_bytes.to_vec();
			let off = b.len() - 16;
			b[off] ^= 0x01;
			cases.push(("mutated_pi", b, false));
		}
		{
			let mut b = valid_bytes.to_vec();
			let off = b.len() - 8;
			b[off..off + 8].copy_from_slice(&GOLDILOCKS_ORDER.to_le_bytes());
			cases.push(("non_canonical_pi", b, false));
		}
		{
			let mut b = valid_bytes.to_vec();
			b[0..8].copy_from_slice(&GOLDILOCKS_ORDER.to_le_bytes());
			cases.push(("non_canonical_cap", b, false));
		}
		{
			let mut b = valid_bytes.to_vec();
			b.push(0);
			cases.push(("trailing_byte", b, false));
		}
		cases.push(("truncated", valid_bytes[..valid_bytes.len() - 1].to_vec(), false));
		cases.push(("empty", Vec::new(), false));
		cases.push(("oversized", vec![0u8; crate::MAX_PROOF_BYTES + 1], false));

		for (label, bytes, expected_ok) in cases {
			// Upstream `from_bytes` debug-asserts canonical limbs, so the oracle panics on these.
			if !(cfg!(debug_assertions) && label.starts_with("non_canonical")) {
				assert_eq!(
					reference_verify(verifier, &bytes),
					expected_ok,
					"ref oracle on {label}"
				);
			}
			for threads in [1usize, 4, 8] {
				let res = verify_bytes_fast(verifier, &bytes, threads);
				assert_eq!(
					res.is_ok(),
					expected_ok,
					"fast_verifier ({threads}T) disagreed on {label}: {res:?}"
				);
			}
		}
	}

	#[test]
	fn fast_verifier_matches_reference_private_batch() {
		let bytes = hex::decode(PRIVATE_HEX.trim()).expect("valid private hex");
		let verifier = crate::get_private_batch_verifier().expect("private verifier");
		assert_differential(verifier, &bytes);
	}

	#[test]
	fn fast_verifier_matches_reference_public_batch() {
		let bytes = hex::decode(PUBLIC_HEX.trim()).expect("valid public hex");
		let verifier = crate::get_public_batch_verifier().expect("public verifier");
		assert_differential(verifier, &bytes);
	}

	#[test]
	fn fast_verifier_concurrent_pool_stress() {
		let priv_bytes = hex::decode(PRIVATE_HEX.trim()).expect("valid private hex");
		let pub_bytes = hex::decode(PUBLIC_HEX.trim()).expect("valid public hex");
		let priv_v = crate::get_private_batch_verifier().expect("private verifier");
		let pub_v = crate::get_public_batch_verifier().expect("public verifier");
		std::thread::scope(|s| {
			for tid in 0..8usize {
				let pb = &priv_bytes;
				let ub = &pub_bytes;
				s.spawn(move || {
					for iter in 0..16usize {
						let threads = [1, 2, 4, 7, 8][(tid + iter) % 5];
						assert!(verify_bytes_fast(priv_v, pb, threads).is_ok());
						assert!(verify_bytes_fast(pub_v, ub, threads).is_ok());
					}
				});
			}
		});
	}
}
