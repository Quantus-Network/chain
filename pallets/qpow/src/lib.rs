#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

pub use pallet::*;

#[cfg(test)]
mod mock;

#[cfg(test)]
mod tests;

#[cfg(feature = "runtime-benchmarks")]
mod benchmarking;

pub mod weights;
use weights::*;

/// Damping constant `K` in `next = parent * exp((target - block_time) / (K * target))`.
/// Matches Homestead's 1/2048 per-target step size.
const DIFFICULTY_ADJUSTMENT_DIVISOR: u64 = 2048;

/// Caps the per-block decrease exponent at `-MAX_DECREASE_STEPS / DIFFICULTY_ADJUSTMENT_DIVISOR`
/// (~4.72%), matching Homestead's -99/2048 floor so long pauses cannot collapse difficulty in one
/// block.
const MAX_DECREASE_STEPS: u64 = 99;

// Keeps the maximum exponent strictly below 1/16 (2^-4), required by `exp_minus_one_q64` and
// `scale_q64` so intermediate products stay below 2^120 / 2^508.
const _: () = assert!(MAX_DECREASE_STEPS * 16 < DIFFICULTY_ADJUSTMENT_DIVISOR);

/// Fixed-point fractional scale (Q64) for evaluating `exp(x) - 1`.
const FIXED_POINT_SHIFT: u32 = 64;
const FIXED_POINT_ONE: u128 = 1u128 << FIXED_POINT_SHIFT;

/// Upper bound on the truncation error (in Q64 ULPs) of `exp_minus_one_q64`.
const EXP_SERIES_ERROR_ULPS: u128 = 16;

/// Evaluates a lower bound on `(exp(x) - 1) * 2^64` for `x = exponent_q64 / 2^64`
/// with `exponent_q64 < 2^60` (`x < 0.0625`).
///
/// Each Taylor term is truncated down and the series stops at order 12 (where `x^13 / 13! <
/// 2^-84`), so the result undershoots the exact value by fewer than `EXP_SERIES_ERROR_ULPS` ULPs.
fn exp_minus_one_q64(exponent_q64: u128) -> u128 {
	let mut sum = exponent_q64;
	let mut term = exponent_q64;
	for order in 2u128..=12 {
		term = ((term * exponent_q64) >> FIXED_POINT_SHIFT) / order;
		if term == 0 {
			break;
		}
		sum += term;
	}
	sum
}

/// Computes `floor(value * fraction_q64 / 2^64)` (or `ceil` when `round_up` is true)
/// without overflowing `U512` for any `fraction_q64 < 2^60`.
fn scale_q64(value: sp_core::U512, fraction_q64: u128, round_up: bool) -> sp_core::U512 {
	let high_words = value >> FIXED_POINT_SHIFT;
	let low_word = u128::from(value.low_u64());
	let low_product = low_word * fraction_q64;
	let has_remainder = (low_product & u128::from(u64::MAX)) != 0;
	let low_scaled = (low_product >> FIXED_POINT_SHIFT) + u128::from(round_up && has_remainder);
	high_words
		.saturating_mul(sp_core::U512::from(fraction_q64))
		.saturating_add(sp_core::U512::from(low_scaled))
}

#[frame_support::pallet]
pub mod pallet {
	use super::*;
	use core::ops::Shr;
	use frame_support::{
		pallet_prelude::*,
		sp_runtime::{traits::One, SaturatedConversion},
		traits::{BuildGenesisConfig, Time},
	};
	use frame_system::pallet_prelude::BlockNumberFor;
	use qpow_math::{get_nonce_hash, is_valid_nonce};
	use sp_core::U512;

	pub type NonceType = [u8; 64];
	pub type Difficulty = U512;
	pub type WorkValue = U512;
	pub type Timestamp = u64;
	pub type BlockDuration = u64;

	#[pallet::pallet]
	pub struct Pallet<T>(_);

	#[pallet::storage]
	pub type LastBlockTime<T: Config> = StorageValue<_, Timestamp, ValueQuery>;

	#[pallet::storage]
	pub type LastBlockDuration<T: Config> = StorageValue<_, BlockDuration, ValueQuery>;

	#[pallet::storage]
	pub type CurrentDifficulty<T: Config> = StorageValue<_, Difficulty, ValueQuery>;

	#[pallet::config]
	pub trait Config: frame_system::Config + pallet_timestamp::Config {
		#[pallet::constant]
		type InitialDifficulty: Get<U512>;

		#[pallet::constant]
		type TargetBlockTime: Get<BlockDuration>;

		#[pallet::constant]
		type MaxReorgDepth: Get<u32>;

		type WeightInfo: WeightInfo;
	}

	#[pallet::genesis_config]
	pub struct GenesisConfig<T: Config> {
		pub initial_difficulty: Difficulty,
		#[serde(skip)]
		pub _phantom: PhantomData<T>,
	}

	impl<T: Config> Default for GenesisConfig<T> {
		fn default() -> Self {
			Self { initial_difficulty: T::InitialDifficulty::get(), _phantom: PhantomData }
		}
	}

	#[pallet::genesis_build]
	impl<T: Config> BuildGenesisConfig for GenesisConfig<T> {
		fn build(&self) {
			// Fail early on an out-of-range genesis difficulty (this also rejects
			// zero, since the floor is non-zero) before it can drive first-block
			// consensus. Reuse the operational difficulty bounds.
			assert!(
				self.initial_difficulty >= Pallet::<T>::get_min_difficulty() &&
					self.initial_difficulty < Pallet::<T>::get_max_difficulty(),
				"Genesis initial difficulty must be within [get_min_difficulty, get_max_difficulty)"
			);
			// Use the genesis config value, not the runtime constant.
			// This allows chain-spec overrides of initial difficulty.
			<CurrentDifficulty<T>>::put(self.initial_difficulty);

			log::info!(target: "qpow", "Genesis: Set initial difficulty to {:x}",
				self.initial_difficulty.low_u64());
		}
	}

	#[pallet::event]
	#[pallet::generate_deposit(pub(super) fn deposit_event)]
	pub enum Event<T: Config> {
		ProofSubmitted {
			nonce: NonceType,
			difficulty: U512,
			hash_achieved: U512,
		},
		DifficultyAdjusted {
			old_difficulty: Difficulty,
			new_difficulty: Difficulty,
			observed_block_time: BlockDuration,
		},
	}

	#[pallet::hooks]
	impl<T: Config> Hooks<BlockNumberFor<T>> for Pallet<T> {
		fn on_initialize(_block_number: BlockNumberFor<T>) -> Weight {
			<T as crate::Config>::WeightInfo::on_finalize()
		}

		/// Called at the end of each block to adjust mining difficulty.
		fn on_finalize(block_number: BlockNumberFor<T>) {
			let current_difficulty = Self::get_difficulty();
			log::debug!(target: "qpow",
				"📢 QPoW: before submit at block {:?}, current_difficulty={:?}",
				block_number,
				current_difficulty.low_u64()
			);

			Self::adjust_difficulty();
		}

		#[cfg(feature = "try-runtime")]
		fn try_state(_n: BlockNumberFor<T>) -> Result<(), sp_runtime::TryRuntimeError> {
			Self::do_try_state()
		}
	}

	#[cfg(any(feature = "try-runtime", test))]
	impl<T: Config> Pallet<T> {
		/// A stored difficulty is always clamped by `calculate_difficulty`; zero only means
		/// "unset" (see [`Self::get_difficulty`]).
		pub fn do_try_state() -> Result<(), sp_runtime::TryRuntimeError> {
			let stored = <CurrentDifficulty<T>>::get();
			frame_support::ensure!(
				stored.is_zero() ||
					(stored >= Self::get_min_difficulty() &&
						stored <= Self::get_max_difficulty()),
				sp_runtime::DispatchError::Other("stored difficulty is outside the allowed range")
			);
			Ok(())
		}
	}

	impl<T: Config> Pallet<T> {
		fn percentage_change(big_a: U512, big_b: U512) -> (U512, bool) {
			let a = big_a.shr(10);
			let b = big_b.shr(10);

			let abs_diff = a.abs_diff(b);
			let change = abs_diff
				.saturating_mul(U512::from(100u64))
				.checked_div(a)
				.unwrap_or(U512::zero());

			(change, b >= a)
		}

		fn adjust_difficulty() {
			let now = pallet_timestamp::Pallet::<T>::now().saturated_into::<u64>();
			let last_time = <LastBlockTime<T>>::get();
			// Use get_difficulty() to handle zero/missing storage consistently with verification.
			// This ensures we use InitialDifficulty as the base when storage is unset,
			// rather than computing from zero which would clamp to min_difficulty.
			let current_difficulty = Self::get_difficulty();
			let current_block_number = <frame_system::Pallet<T>>::block_number();

			// Calculate block time (use target for genesis block)
			let block_time = if current_block_number > One::one() {
				let duration = now.saturating_sub(last_time);

				log::debug!(target: "qpow",
					"Time calculation: now={}, last_time={}, diff={}ms",
					now,
					last_time,
					duration
				);

				<LastBlockDuration<T>>::put(duration);

				duration
			} else {
				T::TargetBlockTime::get()
			};

			<LastBlockTime<T>>::put(now);

			let target_time = T::TargetBlockTime::get();
			let new_difficulty =
				Self::calculate_difficulty(current_difficulty, block_time, target_time);

			<CurrentDifficulty<T>>::put(new_difficulty);

			log::debug!(target: "qpow", "Stored new difficulty: {}",
				new_difficulty.low_u128());

			Self::deposit_event(Event::DifficultyAdjusted {
				old_difficulty: current_difficulty,
				new_difficulty,
				observed_block_time: block_time,
			});

			let (pct_change, is_positive) =
				Self::percentage_change(current_difficulty, new_difficulty);

			log::debug!(target: "qpow",
				"🟢 Adjusted mining difficulty {}{}%: {:x} -> {:x} (block time: {}ms, target: {}ms) ",
				if is_positive {"+"} else {"-"},
				pct_change,
				current_difficulty.low_u64(),
				new_difficulty.low_u64(),
				block_time,
				target_time
			);
		}

		/// Calculate new difficulty based on block time.
		///
		/// Uses a continuous exponential retarget:
		/// `next = parent * exp((target - block_time) / (2048 * target))`,
		/// with the per-block decrease capped at `-99 / 2048` (~4.72%).
		///
		/// Because `exp(a) * exp(b) = exp(a + b)` and block intervals telescope across blocks,
		/// total difficulty movement over any sequence depends only on elapsed time and block
		/// count, preventing timestamp-shifting and bucket-rounding downward bias.
		pub fn calculate_difficulty(
			parent_difficulty: U512,
			block_time_ms: u64,
			target_time_ms: u64,
		) -> U512 {
			log::debug!(target: "qpow", "📊 Calculating new difficulty ---------------------------------------------");

			let new_difficulty = if target_time_ms == 0 || block_time_ms == target_time_ms {
				parent_difficulty
			} else {
				let denominator =
					U512::from(target_time_ms) * U512::from(DIFFICULTY_ADJUSTMENT_DIVISOR);

				if block_time_ms < target_time_ms {
					let delta_ms = target_time_ms - block_time_ms;
					let numerator = U512::from(delta_ms) << FIXED_POINT_SHIFT;
					let exponent_q64 =
						((numerator + denominator - U512::one()) / denominator).low_u128();
					let increase_fraction_q64 =
						exp_minus_one_q64(exponent_q64) + EXP_SERIES_ERROR_ULPS;
					let increase = scale_q64(parent_difficulty, increase_fraction_q64, true);
					parent_difficulty.saturating_add(increase)
				} else {
					let max_decrease_delta_ms =
						U512::from(target_time_ms) * U512::from(MAX_DECREASE_STEPS);
					let delta_ms =
						U512::from(block_time_ms - target_time_ms).min(max_decrease_delta_ms);
					let exponent_q64 = ((delta_ms << FIXED_POINT_SHIFT) / denominator).low_u128();
					let expm1_q64 = exp_minus_one_q64(exponent_q64);
					let drop_fraction_q64 = ((U512::from(expm1_q64) << FIXED_POINT_SHIFT) /
						U512::from(FIXED_POINT_ONE + expm1_q64))
					.low_u128();
					let decrease = scale_q64(parent_difficulty, drop_fraction_q64, false);
					parent_difficulty.saturating_sub(decrease)
				}
			};

			// Apply min/max bounds
			let min_difficulty = Self::get_min_difficulty();
			let max_difficulty = Self::get_max_difficulty();

			let bounded = if new_difficulty < min_difficulty {
				log::warn!("Min difficulty achieved, clipping to: {:x}", min_difficulty.low_u64());
				min_difficulty
			} else if new_difficulty > max_difficulty {
				log::warn!("Max difficulty achieved, clipping to: {:x}", max_difficulty.low_u64());
				max_difficulty
			} else {
				new_difficulty
			};

			log::debug!(target: "qpow",
				"🟢 Current Difficulty: {:x}",
				parent_difficulty.low_u64()
			);
			log::debug!(target: "qpow", "🟢 Next Difficulty:    {:x}", bounded.low_u64());
			log::debug!(target: "qpow", "🕒 Block Time: {}ms", block_time_ms);

			bounded
		}
	}

	impl<T: Config> Pallet<T> {
		pub fn is_valid_nonce(
			block_hash: [u8; 32],
			nonce: NonceType,
			difficulty: Difficulty,
		) -> (bool, U512) {
			is_valid_nonce(block_hash, nonce, difficulty)
		}

		pub fn get_nonce_hash(
			block_hash: [u8; 32], // 256-bit block hash
			nonce: NonceType,     // 512-bit nonce
		) -> U512 {
			get_nonce_hash(block_hash, nonce)
		}

		// Shared verification logic
		fn verify_nonce_internal(block_hash: [u8; 32], nonce: NonceType) -> (bool, U512, U512) {
			if nonce == [0u8; 64] {
				log::warn!(
					"verify_nonce should not be called with 0 nonce, but was for block_hash: {:?}",
					block_hash
				);
				return (false, U512::zero(), U512::zero());
			}
			let difficulty = Self::get_difficulty();
			let (valid, hash_achieved) = Self::is_valid_nonce(block_hash, nonce, difficulty);

			log::debug!(
				"verify_nonce_internal: block_hash: {:?}, nonce: {:?}, valid: {:?}, difficulty: {:?}, hash_achieved: {:?}",
				hex::encode(block_hash),
				nonce,
				valid,
				difficulty,
				hash_achieved
			);
			(valid, difficulty, hash_achieved)
		}

		// Block verification with event emission
		pub fn verify_nonce_on_import_block(block_hash: [u8; 32], nonce: NonceType) -> bool {
			let (valid, difficulty, hash_achieved) = Self::verify_nonce_internal(block_hash, nonce);
			if valid {
				Self::deposit_event(Event::ProofSubmitted { nonce, difficulty, hash_achieved });
			}

			valid
		}

		pub fn verify_nonce_local_mining(block_hash: [u8; 32], nonce: NonceType) -> bool {
			let (verify, _, _) = Self::verify_nonce_internal(block_hash, nonce);
			verify
		}

		/// Verify the nonce and return the block's work used for chain selection.
		///
		/// IMPORTANT: despite the legacy name, this returns the *target* difficulty the
		/// block had to satisfy (the network difficulty at this height), NOT the achieved
		/// difficulty derived from the winning hash. Target-based work matches Bitcoin
		/// (`2^256/(target+1)`) and Ethereum PoW (sum of the `difficulty` field): every
		/// block at a given difficulty contributes an identical, deterministic amount of
		/// work, so cumulative chain work tracks expended hash power instead of being
		/// dominated by a single lucky hash.
		///
		/// The runtime API name is intentionally left unchanged so this can ship as an
		/// on-chain-only upgrade: because the metric is determined by the value this
		/// returns (the client merely accumulates `parent_work + value`), upgrading the
		/// on-chain Wasm flips the whole network to target-based work at the `set_code`
		/// block, with no coordinated node-binary upgrade and no resync. Renaming the API
		/// would break that compatibility, so defer the rename to a later release once all
		/// nodes run a binary that expects the new name.
		///
		/// Note: This is called via runtime API from the client side. Runtime API
		/// calls execute in a temporary context where state changes are discarded,
		/// so we don't emit events here.
		pub fn verify_and_get_achieved_difficulty(
			block_hash: [u8; 32],
			nonce: NonceType,
		) -> (bool, U512) {
			let (valid, difficulty, _) = Self::verify_nonce_internal(block_hash, nonce);
			let block_work = if valid { difficulty } else { U512::zero() };
			(valid, block_work)
		}

		pub fn initial_difficulty() -> Difficulty {
			T::InitialDifficulty::get()
		}

		pub fn get_difficulty() -> Difficulty {
			let stored = <CurrentDifficulty<T>>::get();
			let initial = Self::initial_difficulty();

			if stored == U512::zero() {
				log::warn!(target: "qpow", "Stored difficulty is zero, using initial: {:x}", initial.low_u64());
				return initial;
			}
			stored
		}

		pub fn get_min_difficulty() -> Difficulty {
			// Minimum difficulty floor - same as Ethereum's minimum (2^17 = 131072)
			U512::from(131_072u64)
		}

		pub fn get_max_difficulty() -> Difficulty {
			U512::MAX
		}

		pub fn get_last_block_time() -> Timestamp {
			<LastBlockTime<T>>::get()
		}

		pub fn get_last_block_duration() -> BlockDuration {
			<LastBlockDuration<T>>::get()
		}

		pub fn get_max_reorg_depth() -> u32 {
			T::MaxReorgDepth::get()
		}
	}
}
