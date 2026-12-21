use crate::{mock::*, Config, CurrentDifficulty};
use frame_support::{pallet_prelude::TypedGet, traits::Hooks};
use primitive_types::U512;
use qpow_math::{get_nonce_hash, is_valid_nonce};
use sp_runtime::BuildStorage;

#[test]
fn test_submit_valid_proof() {
	new_test_ext().execute_with(|| {
		// Set up test data
		let block_hash = [1u8; 32];
		let nonce = [2u8; 64];

		// Test basic hash generation
		let hash_result = get_nonce_hash(block_hash, nonce);
		assert_ne!(hash_result, U512::zero());

		// Test with easy difficulty
		let easy_difficulty = U512::from(1u64);
		let (is_valid, _) = is_valid_nonce(block_hash, nonce, easy_difficulty);
		assert!(is_valid, "Should be valid with easy difficulty");
	});
}

#[test]
fn test_different_nonces_different_hashes() {
	new_test_ext().execute_with(|| {
		let block_hash = [1u8; 32];
		let nonce1 = [2u8; 64];
		let nonce2 = [3u8; 64];

		let hash1 = get_nonce_hash(block_hash, nonce1);
		let hash2 = get_nonce_hash(block_hash, nonce2);

		assert_ne!(hash1, hash2);
		assert_ne!(hash1, U512::zero());
		assert_ne!(hash2, U512::zero());
	});
}

#[test]
fn test_same_inputs_same_hash() {
	new_test_ext().execute_with(|| {
		let block_hash = [5u8; 32];
		let nonce = [7u8; 64];

		let hash1 = get_nonce_hash(block_hash, nonce);
		let hash2 = get_nonce_hash(block_hash, nonce);

		assert_eq!(hash1, hash2);
	});
}

#[test]
fn test_difficulty_validation() {
	new_test_ext().execute_with(|| {
		let block_hash = [1u8; 32];
		let nonce = [1u8; 64];

		// Very easy difficulty - should pass
		let easy_difficulty = U512::from(1u64);
		let (is_valid_easy, hash) = is_valid_nonce(block_hash, nonce, easy_difficulty);
		assert!(is_valid_easy);
		assert_ne!(hash, U512::zero());

		// Very hard difficulty - should fail
		let hard_difficulty = U512::MAX;
		let (is_valid_hard, _) = is_valid_nonce(block_hash, nonce, hard_difficulty);
		assert!(!is_valid_hard);
	});
}

#[test]
fn test_poseidon_hash_squeeze_twice() {
	new_test_ext().execute_with(|| {
		let block_hash = [0x42u8; 32];
		let nonce = [0x24u8; 64];

		// Verify single Poseidon2 hash with double squeeze (512-bit output)
		let mut input = [0u8; 96];
		input[..32].copy_from_slice(&block_hash);
		input[32..96].copy_from_slice(&nonce);

		let hash = qp_poseidon_core::hash_squeeze_twice(&input);
		let expected = U512::from_big_endian(&hash);

		let actual = get_nonce_hash(block_hash, nonce);
		assert_eq!(actual, expected);
	});
}

#[test]
fn test_pallet_verification() {
	new_test_ext().execute_with(|| {
		let block_hash = [1u8; 32];
		let nonce = [2u8; 64];

		// Test pallet's verification functions
		let is_valid_import = QPow::verify_nonce_on_import_block(block_hash, nonce);
		let is_valid_mining = QPow::verify_nonce_local_mining(block_hash, nonce);

		// Both should return the same result
		assert_eq!(is_valid_import, is_valid_mining);
	});
}

#[test]
fn test_difficulty_bounds() {
	new_test_ext().execute_with(|| {
		let min_difficulty = QPow::get_min_difficulty();
		let max_difficulty = QPow::get_max_difficulty();
		let initial_difficulty = QPow::initial_difficulty();

		assert_eq!(min_difficulty, U512::from(131_072u64));
		assert!(max_difficulty > initial_difficulty);
		assert!(initial_difficulty > min_difficulty);
	});
}

fn run_to_block(n: u64) {
	while System::block_number() < n {
		if System::block_number() > 1 {
			QPow::on_finalize(System::block_number());
			System::on_finalize(System::block_number());
		}
		System::set_block_number(System::block_number() + 1);
		System::on_initialize(System::block_number());
		QPow::on_initialize(System::block_number());
	}
}

fn run_block(block_num: u64, timestamp: u64) {
	System::set_block_number(block_num);
	pallet_timestamp::Pallet::<Test>::set_timestamp(timestamp);
	QPow::on_finalize(block_num);
}

#[test]
fn test_difficulty_adjustment() {
	new_test_ext().execute_with(|| {
		// Get initial difficulty
		let initial_difficulty = QPow::get_difficulty();
		assert!(initial_difficulty > U512::zero());

		// Run a few blocks
		run_to_block(3);

		// Difficulty should be tracked
		let current_difficulty = QPow::get_difficulty();
		assert!(current_difficulty > U512::zero());
	});
}

#[test]
fn test_difficulty_storage_and_retrieval() {
	new_test_ext().execute_with(|| {
		// 1. Test genesis block difficulty
		let genesis_difficulty = QPow::initial_difficulty();
		let initial_difficulty = <Test as Config>::InitialDifficulty::get();

		assert_eq!(
			genesis_difficulty, initial_difficulty,
			"Genesis block should have initial difficulty"
		);

		// 2. Simulate block production
		run_to_block(1);

		// 3. Check difficulty for block 1
		let block_1_difficulty = QPow::get_difficulty();
		assert_eq!(
			block_1_difficulty, initial_difficulty,
			"Block 1 should have same difficulty as initial"
		);

		// 4. Simulate adjustment period
		run_to_block(2);
	});
}

#[test]
fn test_difficulty_calculation() {
	new_test_ext().execute_with(|| {
		let current_difficulty = U512::from(1000u64);
		let observed_time = 2000u64; // 2x target
		let target_time = 1000u64;

		// When blocks are slow, difficulty should decrease
		let new_difficulty =
			QPow::calculate_difficulty(current_difficulty, observed_time, target_time);

		// Should be bounded by min/max
		let min_difficulty = QPow::get_min_difficulty();
		let max_difficulty = QPow::get_max_difficulty();
		assert!(new_difficulty >= min_difficulty);
		assert!(new_difficulty <= max_difficulty);
	});
}

#[test]
fn test_event_emission() {
	new_test_ext().execute_with(|| {
		let block_hash = [1u8; 32];
		let nonce = [2u8; 64];

		// Verify nonce on import block should emit event if valid
		let is_valid = QPow::verify_nonce_on_import_block(block_hash, nonce);

		if is_valid {
			// Check that ProofSubmitted event was emitted
			let events = System::events();
			assert!(events.iter().any(|event| {
				matches!(event.event, RuntimeEvent::QPow(crate::Event::ProofSubmitted { .. }))
			}));
		}
	});
}

#[test]
fn test_bitcoin_style_pow_properties() {
	new_test_ext().execute_with(|| {
		let block_hash = [0x12u8; 32];

		// Test that hash distribution looks random-ish
		let mut hashes = Vec::new();
		for i in 0u64..10 {
			let mut nonce = [0u8; 64];
			nonce[0] = i as u8;
			let hash = get_nonce_hash(block_hash, nonce);
			hashes.push(hash);
		}

		// All hashes should be different
		for i in 0..hashes.len() {
			for j in i + 1..hashes.len() {
				assert_ne!(hashes[i], hashes[j]);
			}
		}

		// All hashes should be non-zero (except for zero nonce)
		for hash in &hashes {
			assert_ne!(*hash, U512::zero());
		}
	});
}

#[test]
fn test_calculate_achieved_difficulty() {
	new_test_ext().execute_with(|| {
		let block_hash = [0x42u8; 32];
		let nonce = [0x13u8; 64];

		// Get the nonce hash
		let nonce_hash = QPow::get_nonce_hash(block_hash, nonce);
		assert_ne!(nonce_hash, U512::zero(), "Nonce hash should not be zero");

		// Calculate achieved difficulty using the formula: U512::MAX / nonce_hash
		let achieved_diff = U512::MAX / nonce_hash;

		// Verify the formula makes sense
		assert!(achieved_diff > U512::zero(), "Achieved difficulty should be positive");

		// A lower nonce hash should result in higher achieved difficulty
		// (more work done = smaller hash = higher difficulty)
		let mut nonce2 = [0u8; 64];
		let hash1 = QPow::get_nonce_hash(block_hash, nonce);
		nonce2[0] = 1;
		let hash2 = QPow::get_nonce_hash(block_hash, nonce2);

		let diff1 = U512::MAX / hash1;
		let diff2 = U512::MAX / hash2;

		// If hash1 < hash2, then diff1 > diff2 (inverse relationship)
		if hash1 < hash2 {
			assert!(diff1 > diff2, "Lower hash should yield higher achieved difficulty");
		} else if hash1 > hash2 {
			assert!(diff1 < diff2, "Higher hash should yield lower achieved difficulty");
		}
		// If equal (extremely unlikely), difficulties would be equal too
	});
}

#[test]
fn test_verify_and_get_achieved_difficulty() {
	new_test_ext().execute_with(|| {
		let block_hash = [1u8; 32];
		let nonce = [2u8; 64];

		// Despite the legacy name, this returns the target difficulty (block work).
		let (valid, block_work) = QPow::verify_and_get_achieved_difficulty(block_hash, nonce);

		// Check that verify_nonce_on_import_block returns the same validity
		let expected_valid = QPow::verify_nonce_on_import_block(block_hash, nonce);
		assert_eq!(valid, expected_valid, "Validity should match verify_nonce_on_import_block");

		if valid {
			// Work is the target difficulty the block satisfied, NOT MAX / nonce_hash.
			assert_eq!(
				block_work,
				QPow::get_difficulty(),
				"Block work should equal the target difficulty"
			);
		} else {
			assert_eq!(block_work, U512::zero(), "Invalid nonce should yield zero work");
		}
	});
}

#[test]
fn test_difficulty_recovers_after_sleep() {
	new_test_ext().execute_with(|| {
		let target = <Test as Config>::TargetBlockTime::get();

		for i in 1u64..=10 {
			run_block(i, i * target);
		}

		let pre_sleep = QPow::get_difficulty();
		assert_eq!(pre_sleep, U512::from(1_000_000u64));

		// Simulate laptop sleep: 1-hour gap between blocks
		run_block(11, 10 * target + 3_600_000);

		// 20 normal blocks after waking
		for i in 12u64..=31 {
			run_block(i, 10 * target + 3_600_000 + (i - 11) * target);
		}

		let recovered = QPow::get_difficulty();
		// Ethereum-style adjustment decreases difficulty by up to 99/2048 per block during sleep,
		// then increases slowly during recovery. 20 normal blocks bring difficulty back partially.
		assert!(
			recovered > pre_sleep / 10,
			"Difficulty should stay above 10% after sleep. Pre: {}, Post: {}",
			pre_sleep.low_u64(),
			recovered.low_u64()
		);
	});
}

/// V12 audit fix (181313): genesis difficulty outside the operational bounds
/// (here: zero) must fail early during genesis build.
#[test]
#[should_panic(expected = "Genesis initial difficulty must be within")]
fn test_genesis_rejects_out_of_range_difficulty() {
	let mut t = frame_system::GenesisConfig::<Test>::default().build_storage().unwrap();
	crate::GenesisConfig::<Test> { initial_difficulty: U512::zero(), _phantom: Default::default() }
		.assimilate_storage(&mut t)
		.unwrap();
}

#[test]
fn test_small_block_time_adjustment_is_bounded_and_monotonic() {
	new_test_ext().execute_with(|| {
		const TARGET: u64 = 12_000;
		let difficulty = U512::from(1_000_000u64);

		let at_zero = QPow::calculate_difficulty(difficulty, 0, TARGET);
		let at_100 = QPow::calculate_difficulty(difficulty, 100, TARGET);
		let at_500 = QPow::calculate_difficulty(difficulty, 500, TARGET);
		let at_target = QPow::calculate_difficulty(difficulty, TARGET, TARGET);
		let at_slow = QPow::calculate_difficulty(difficulty, 2 * TARGET, TARGET);

		assert!(at_zero <= difficulty + difficulty / U512::from(2000u64));
		assert!(at_zero > at_100);
		assert!(at_100 > at_500);
		assert!(at_500 > at_target);
		assert_eq!(at_target, difficulty);
		assert!(at_target > at_slow);
	});
}

#[test]
fn test_zero_observed_block_time() {
	new_test_ext().execute_with(|| {
		let difficulty = U512::from(1_000_000u64);
		let result = QPow::calculate_difficulty(difficulty, 0, 1000);
		let min = QPow::get_min_difficulty();
		let max = QPow::get_max_difficulty();
		assert!(result >= min);
		assert!(result <= max);
	});
}

#[test]
fn test_min_difficulty_derived_from_clamp() {
	new_test_ext().execute_with(|| {
		assert_eq!(QPow::get_min_difficulty(), U512::from(131_072u64));
	});
}

#[test]
fn test_min_difficulty_can_increase() {
	new_test_ext().execute_with(|| {
		let min_diff = QPow::get_min_difficulty();
		// Fast blocks → positive adjustment → difficulty increases by 1/2048
		let result = QPow::calculate_difficulty(min_diff, 1, 1000);
		assert!(
			result > min_diff,
			"Min difficulty must be able to increase: {} should be > {}",
			result.low_u64(),
			min_diff.low_u64()
		);
	});
}

#[test]
fn test_min_difficulty_floors_on_slow_blocks() {
	new_test_ext().execute_with(|| {
		let min_diff = QPow::get_min_difficulty();
		// Slow blocks → negative adjustment, but clips to min difficulty
		let result = QPow::calculate_difficulty(min_diff, 100_000, 1000);
		assert_eq!(result, min_diff);
	});
}

#[test]
fn test_difficulty_below_min_clips_up() {
	new_test_ext().execute_with(|| {
		let min_diff = QPow::get_min_difficulty();
		// Starting at 1 (below min), any result clips to min_difficulty
		let result_fast = QPow::calculate_difficulty(U512::from(1u64), 1, 1000);
		let result_slow = QPow::calculate_difficulty(U512::from(1u64), 100_000, 1000);
		assert_eq!(result_fast, min_diff);
		assert_eq!(result_slow, min_diff);
	});
}

/// Regression test for V12 audit fix #2: adjust_difficulty must use get_difficulty()
/// (which falls back to InitialDifficulty) rather than reading raw storage (which
/// would return zero if unset, causing difficulty to collapse to min_difficulty).
#[test]
fn test_adjust_difficulty_with_zero_storage_uses_initial_difficulty() {
	new_test_ext().execute_with(|| {
		let initial_difficulty = <Test as Config>::InitialDifficulty::get();
		let target_time = <Test as Config>::TargetBlockTime::get();

		// Clear the CurrentDifficulty storage to simulate unset state.
		// This could happen if genesis wasn't properly initialized or storage was corrupted.
		CurrentDifficulty::<Test>::kill();

		// Verify storage is indeed zero
		assert_eq!(CurrentDifficulty::<Test>::get(), U512::zero());

		// But get_difficulty() should return InitialDifficulty, not zero
		assert_eq!(QPow::get_difficulty(), initial_difficulty);

		// Set up timestamp for block 1
		pallet_timestamp::Pallet::<Test>::set_timestamp(target_time);
		System::set_block_number(1);

		// Run on_finalize which calls adjust_difficulty
		QPow::on_finalize(1);

		// The new difficulty should be based on InitialDifficulty, not zero.
		// With target_time == observed_time, difficulty should remain close to initial.
		let new_difficulty = QPow::get_difficulty();

		// Key assertion: difficulty should NOT have collapsed to min_difficulty.
		// If the bug existed (using raw storage zero), we'd get min_difficulty.
		let min_difficulty = QPow::get_min_difficulty();
		assert!(
			new_difficulty > min_difficulty,
			"Difficulty collapsed to min! Bug: adjust_difficulty used raw zero storage. \
			 Expected near {}, got {} (min={})",
			initial_difficulty.low_u64(),
			new_difficulty.low_u64(),
			min_difficulty.low_u64()
		);

		// Difficulty should be close to initial (within adjustment bounds)
		// Ethereum-style adjustment is at most ±1/2048 per block
		let max_change = initial_difficulty / 2048;
		assert!(
			new_difficulty >= initial_difficulty.saturating_sub(max_change) &&
				new_difficulty <= initial_difficulty.saturating_add(max_change),
			"Difficulty {} not within ±1/2048 of initial {}",
			new_difficulty.low_u64(),
			initial_difficulty.low_u64()
		);
	});
}

/// A max-legal future timestamp (15s slack after a 12s wait → 27s delta) plus
/// the honest catch-up blocks `create_inherent` is forced to produce must not
/// leave a permanent deficit versus the same wall-clock of honest 12s blocks.
#[test]
fn max_timestamp_drift_does_not_bias_difficulty_down() {
	new_test_ext().execute_with(|| {
		const TARGET: u64 = 12_000;
		let start = U512::from(4_000_000u64);
		let run = |mut d: U512, deltas: &[u64]| {
			for &t in deltas {
				d = QPow::calculate_difficulty(d, t, TARGET);
			}
			d
		};

		let honest = run(start, &[12_000, 12_000, 12_000]);
		// 12s wait + 15s future, then last+100ms, then wall clock catches up.
		let attacked = run(start, &[27_000, 100, 8_900]);

		assert_eq!(honest, start, "honest 12s blocks leave difficulty unchanged");
		assert!(
			attacked >= honest,
			"max-drift cycle must not book a deficit: honest {}, attacked {}",
			honest,
			attacked
		);
	});
}

#[test]
fn deltas_of_30s_and_above_do_not_bias_difficulty_down() {
	new_test_ext().execute_with(|| {
		const TARGET: u64 = 12_000;
		let start = U512::from(100_000_000_000u64);
		let run = |mut difficulty: U512, deltas: &[u64]| {
			for &delta in deltas {
				difficulty = QPow::calculate_difficulty(difficulty, delta, TARGET);
			}
			difficulty
		};

		// 30s delta followed by forced MinimumPeriod catch-up and wall-clock return.
		let honest_30s = run(start, &[TARGET, TARGET, TARGET]);
		let attacked_30s = run(start, &[30_000, 100, 5_900]);
		assert!(
			attacked_30s >= honest_30s,
			"30s delta cycle must not book a deficit: honest {}, attacked {}",
			honest_30s,
			attacked_30s
		);

		// 100 repeated cycles of a 60s delta repaid over forced 100ms catch-up blocks.
		let mut attacked_60s = start;
		for _ in 0..100 {
			attacked_60s = run(attacked_60s, &[60_000, 100, 100, 100, 100, 11_600]);
		}
		assert!(
			attacked_60s >= start,
			"repeated 60s cycles must not walk difficulty down: start {}, attacked {}",
			start,
			attacked_60s
		);

		// Real 15s wait + 15s drift (30s) vs honest [15s, 12s, 12s] (same 39s total).
		let honest_wait_15 = run(start, &[15_000, 12_000, 12_000]);
		let attacked_wait_15 = run(start, &[30_000, 100, 8_900]);
		assert!(attacked_wait_15 + U512::from(3u64) >= honest_wait_15);
		assert!(honest_wait_15 + U512::from(3u64) >= attacked_wait_15);

		// Real 45s wait + 15s drift (60s) vs honest [45s, 16s, 12s] (same 73s total).
		let honest_wait_45 = run(start, &[45_000, 16_000, 12_000]);
		let attacked_wait_45 = run(start, &[60_000, 1_000, 12_000]);
		assert!(attacked_wait_45 + U512::from(3u64) >= honest_wait_45);
		assert!(honest_wait_45 + U512::from(3u64) >= attacked_wait_45);
	});
}

#[test]
fn backdated_and_mixed_timestamps_do_not_bias_difficulty_down() {
	new_test_ext().execute_with(|| {
		const TARGET: u64 = 12_000;
		let start = U512::from(100_000_000_000u64);
		let run = |mut difficulty: U512, deltas: &[u64]| {
			for &delta in deltas {
				difficulty = QPow::calculate_difficulty(difficulty, delta, TARGET);
			}
			difficulty
		};

		// Backdating an attacker block to MinimumPeriod (100ms) forces the next honest
		// block to book the combined elapsed time without creating a downward deficit.
		let honest_pair = run(start, &[16_000, 15_000]);
		let backdated_pair = run(start, &[100, 30_900]);
		assert!(backdated_pair + U512::from(2u64) >= honest_pair);
		assert!(honest_pair + U512::from(2u64) >= backdated_pair);

		let honest_quad = run(start, &[18_000, 18_000, 18_000, 18_000]);
		let backdated_quad = run(start, &[100, 100, 100, 71_700]);
		assert!(backdated_quad + U512::from(4u64) >= honest_quad);
		assert!(honest_quad + U512::from(4u64) >= backdated_quad);

		// Mixed backdating + future drift summing to 4 * TARGET.
		let mixed = run(start, &[100, 38_900, 100, 8_900]);
		assert!(
			mixed >= start,
			"mixed backdate and future drift must not walk difficulty down: start {}, mixed {}",
			start,
			mixed
		);
	});
}

#[test]
fn sustained_future_drift_has_no_cumulative_downward_bias() {
	new_test_ext().execute_with(|| {
		const TARGET: u64 = 12_000;
		const DRIFT: u64 = 15_000;
		const MIN_PERIOD: u64 = 100;
		// Ten varied block intervals whose average equals TARGET (12_000ms).
		const PATTERN: [u64; 10] =
			[11_000, 9_000, 18_000, 5_000, 22_000, 7_000, 15_000, 3_000, 19_000, 11_000];

		let start = U512::from(100_000_000_000u64);
		let mut honest_difficulty = start;
		let mut attacked_difficulty = start;
		let mut wall_clock = 1_000_000u64;
		let mut honest_timestamp = wall_clock;
		let mut attacked_timestamp = wall_clock;

		// 120 blocks with 1/3 attacker blocks stamping +15s, plus 2 trailing honest blocks
		// so wall clock catches up to any remaining future drift.
		let total_blocks = 122usize;
		for index in 0..total_blocks {
			let gap = if index < 120 { PATTERN[index % PATTERN.len()] } else { TARGET };
			wall_clock += gap;

			let next_honest = wall_clock.max(honest_timestamp + MIN_PERIOD);
			honest_difficulty = QPow::calculate_difficulty(
				honest_difficulty,
				next_honest - honest_timestamp,
				TARGET,
			);
			honest_timestamp = next_honest;

			let is_attacker = index < 120 && index.is_multiple_of(3);
			let next_attacked = if is_attacker {
				(wall_clock + DRIFT).max(attacked_timestamp + MIN_PERIOD)
			} else {
				wall_clock.max(attacked_timestamp + MIN_PERIOD)
			};
			attacked_difficulty = QPow::calculate_difficulty(
				attacked_difficulty,
				next_attacked - attacked_timestamp,
				TARGET,
			);
			attacked_timestamp = next_attacked;
		}

		assert_eq!(attacked_timestamp, honest_timestamp);
		assert!(honest_difficulty >= start);
		assert!(attacked_difficulty >= start);
		assert!(attacked_difficulty + U512::from(total_blocks as u64) >= honest_difficulty);
		assert!(honest_difficulty + U512::from(total_blocks as u64) >= attacked_difficulty);
	});
}

#[test]
fn single_block_decrease_is_capped_and_extremes_do_not_overflow() {
	new_test_ext().execute_with(|| {
		const TARGET: u64 = 12_000;
		let start = U512::from(100_000_000u64);

		let at_cap = QPow::calculate_difficulty(start, 100 * TARGET, TARGET);
		let beyond_cap = QPow::calculate_difficulty(start, 1_000_000_000, TARGET);
		assert_eq!(at_cap, beyond_cap, "single-block decrease must cap at 99 target periods");
		assert!(at_cap > start * U512::from(95u64) / U512::from(100u64));
		assert!(at_cap < start * U512::from(96u64) / U512::from(100u64));

		assert_eq!(QPow::calculate_difficulty(U512::MAX, 0, TARGET), U512::MAX);
		assert!(QPow::calculate_difficulty(U512::MAX, 100 * TARGET, TARGET) < U512::MAX);
		assert_eq!(QPow::calculate_difficulty(start, 100, 0), start);
	});
}

#[test]
fn on_finalize_timestamp_retarget_is_unbiased() {
	let target = <Test as Config>::TargetBlockTime::get();

	let honest = new_test_ext().execute_with(|| {
		run_block(1, target);
		run_block(2, 2 * target);
		run_block(3, 3 * target);
		run_block(4, 4 * target);
		QPow::get_difficulty()
	});

	let attacked = new_test_ext().execute_with(|| {
		run_block(1, target);
		// 2.5 * target delta (equivalent to 30s at a 12s target), then MinimumPeriod
		// catch-up (100ms), then wall-clock return with identical total elapsed time.
		run_block(2, target + 2_500);
		run_block(3, target + 2_600);
		run_block(4, 4 * target);
		QPow::get_difficulty()
	});

	assert_eq!(honest, U512::from(1_000_000u64));
	assert!(
		attacked >= honest,
		"on_finalize retarget must not book a deficit: honest {}, attacked {}",
		honest,
		attacked
	);
}
