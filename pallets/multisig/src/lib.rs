//! # Quantus Multisig Pallet
//!
//! This pallet provides multisignature functionality for managing shared accounts
//! that require multiple approvals before executing transactions.
//!
//! ## Features
//!
//! - Create multisig addresses with deterministic generation (signers + threshold + user-provided
//!   nonce)
//! - Propose transactions for multisig approval
//! - Approve proposed transactions (approvers resubmit the inner call, which must match the stored
//!   proposal payload — binding each approval signature to the actual call)
//! - Execute transactions once threshold is reached (automatic)
//! - Cleanup of expired proposals via claim_deposits() and remove_expired()
//! - Per-signer proposal limits for filibuster protection
//!
//! ## Design Notes
//!
//! Multisigs are permanent once created. There is no dissolution mechanism by design:
//! - Avoids complexity around native/non-native asset handling during dissolution
//! - Prevents griefing attacks (e.g., sending dust to block dissolution)
//! - Users who want to "close" a multisig simply stop using it
//!
//! ## Data Structures
//!
//! - **MultisigData**: Contains signers, threshold, proposal counter, and per-signer tracking
//! - **ProposalData**: Contains transaction data, proposer, expiry, approvals, deposit, and status

#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;
use alloc::{boxed::Box, vec::Vec};
pub use pallet::*;
pub use weights::*;

#[cfg(feature = "runtime-benchmarks")]
mod benchmarking;

#[cfg(test)]
mod mock;

#[cfg(test)]
mod tests;

pub mod weights;

use codec::{Decode, DecodeLimit, Encode, MaxEncodedLen};
use frame_support::{traits::Get, BoundedBTreeMap, BoundedVec};
use scale_info::TypeInfo;
use sp_runtime::RuntimeDebug;

/// Maximum decode nesting depth allowed when turning an opaque proposal
/// (`BoundedCallOf`) into a `RuntimeCall`.
///
/// `propose` receives opaque bytes, so Executive cannot depth-limit the inner
/// call. The accepted call must later fit inside the `Box<RuntimeCall>` carried
/// by `Multisig::execute`; `Box` consumes one codec depth under Executive's
/// `MAX_EXTRINSIC_DEPTH` limit. Reserve that level here so every proposal
/// accepted at the boundary remains encodable as a valid execute extrinsic.
///
/// Canonical re-encoding below also rejects trailing bytes and non-canonical
/// encodings before any proposal state or deposit is created.
pub const MAX_MULTISIG_CALL_DEPTH: u32 = frame_support::MAX_EXTRINSIC_DEPTH - 1;

/// Multisig account data
#[derive(Encode, Decode, MaxEncodedLen, Clone, TypeInfo, RuntimeDebug, PartialEq, Eq)]
pub struct MultisigData<AccountId, BoundedSigners, BoundedProposalsPerSigner> {
	/// Account that created this multisig
	pub creator: AccountId,
	/// List of signers who can approve transactions
	pub signers: BoundedSigners,
	/// Number of approvals required to execute a transaction
	pub threshold: u32,
	/// Proposal counter for unique proposal IDs
	pub proposal_nonce: u32,
	/// Per-signer proposal count (for filibuster protection)
	/// Maps AccountId -> number of active proposals
	pub proposals_per_signer: BoundedProposalsPerSigner,
}

impl<AccountId, BoundedSigners, BoundedProposalsPerSigner>
	MultisigData<AccountId, BoundedSigners, BoundedProposalsPerSigner>
where
	BoundedProposalsPerSigner: AsRef<alloc::collections::btree_map::BTreeMap<AccountId, u32>>,
{
	/// Returns the total number of active proposals across all signers.
	/// Derived from proposals_per_signer to avoid redundant state.
	pub fn active_proposals(&self) -> u32 {
		self.proposals_per_signer.as_ref().values().sum()
	}
}

impl<AccountId: Default, BoundedSigners: Default, BoundedProposalsPerSigner: Default> Default
	for MultisigData<AccountId, BoundedSigners, BoundedProposalsPerSigner>
{
	fn default() -> Self {
		Self {
			creator: Default::default(),
			signers: Default::default(),
			threshold: 1,
			proposal_nonce: 0,
			proposals_per_signer: Default::default(),
		}
	}
}

/// Proposal status
#[derive(Encode, Decode, MaxEncodedLen, Clone, TypeInfo, RuntimeDebug, PartialEq, Eq)]
pub enum ProposalStatus {
	/// Proposal is active and awaiting approvals
	Active,
	/// Proposal has reached threshold and is ready to execute
	Approved,
}

/// Proposal data
#[derive(Encode, Decode, MaxEncodedLen, Clone, TypeInfo, RuntimeDebug, PartialEq, Eq)]
pub struct ProposalData<AccountId, Balance, BlockNumber, BoundedCall, BoundedApprovals> {
	/// Account that proposed this transaction
	pub proposer: AccountId,
	/// The encoded call to be executed
	pub call: BoundedCall,
	/// Expiry block number
	pub expiry: BlockNumber,
	/// List of accounts that have approved this proposal
	pub approvals: BoundedApprovals,
	/// Deposit held for this proposal (returned only when proposal is removed)
	pub deposit: Balance,
	/// Current status of the proposal
	pub status: ProposalStatus,
}

/// Balance type
type BalanceOf<T> = <<T as Config>::Currency as frame_support::traits::Currency<
	<T as frame_system::Config>::AccountId,
>>::Balance;

#[frame_support::pallet]
pub mod pallet {
	use super::*;
	use codec::Encode;
	use frame_support::{
		defensive,
		dispatch::{
			DispatchErrorWithPostInfo, DispatchResult, DispatchResultWithPostInfo, GetDispatchInfo,
			Pays, PostDispatchInfo,
		},
		pallet_prelude::*,
		traits::{Currency, ReservableCurrency},
		weights::Weight,
		PalletId,
	};
	use frame_system::pallet_prelude::*;
	use qp_high_security::HighSecurityInspector;
	use sp_arithmetic::traits::Saturating;
	use sp_runtime::{
		traits::{Dispatchable, Hash, TrailingZeroInput},
		Permill,
	};

	/// The in-code storage version.
	///
	/// This establishes an explicit baseline for future storage migrations.
	/// Increment this and add a migration hook when storage layout changes.
	///
	/// Version history:
	/// - 0: Initial version
	/// - 1: Removed `call_weight` field from ProposalData (weight is recomputed at execute time)
	const STORAGE_VERSION: StorageVersion = StorageVersion::new(1);

	#[pallet::pallet]
	#[pallet::storage_version(STORAGE_VERSION)]
	pub struct Pallet<T>(_);

	#[pallet::config]
	pub trait Config: frame_system::Config<RuntimeEvent: From<Event<Self>>> {
		/// The overarching call type
		type RuntimeCall: Parameter
			+ Dispatchable<RuntimeOrigin = Self::RuntimeOrigin, PostInfo = PostDispatchInfo>
			+ GetDispatchInfo
			+ From<frame_system::Call<Self>>
			+ codec::Decode;

		/// Currency type for handling deposits
		type Currency: Currency<Self::AccountId> + ReservableCurrency<Self::AccountId>;

		/// Maximum number of signers allowed in a multisig
		#[pallet::constant]
		type MaxSigners: Get<u32>;

		/// Maximum number of proposals in storage per multisig.
		/// Only Active and Approved proposals are stored; executed and cancelled
		/// proposals are removed immediately. This limit prevents unbounded storage growth.
		#[pallet::constant]
		type MaxTotalProposalsInStorage: Get<u32>;

		/// Maximum size of an encoded call
		#[pallet::constant]
		type MaxCallSize: Get<u32>;

		/// Fee charged for creating a multisig (non-refundable, burned).
		/// This prevents spam creation of multisig accounts.
		#[pallet::constant]
		type MultisigFee: Get<BalanceOf<Self>>;

		/// Deposit required per proposal (returned on execute or cancel)
		#[pallet::constant]
		type ProposalDeposit: Get<BalanceOf<Self>>;

		/// Fee charged for creating a proposal (non-refundable, paid always)
		#[pallet::constant]
		type ProposalFee: Get<BalanceOf<Self>>;

		/// Percentage increase in ProposalFee for each signer in the multisig.
		///
		/// Formula: `FinalFee = ProposalFee + (ProposalFee * SignerCount * SignerStepFactor)`
		/// Example: If Fee=100, Signers=5, Factor=1%, then Extra = 100 * 5 * 0.01 = 5. Total = 105.
		#[pallet::constant]
		type SignerStepFactor: Get<Permill>;

		/// Pallet ID for generating multisig addresses
		#[pallet::constant]
		type PalletId: Get<PalletId>;

		/// Maximum duration (in blocks) that a proposal can be set to expire in the future.
		/// This prevents proposals from being created with extremely far expiry dates
		/// that would lock deposits and bloat storage for extended periods.
		///
		/// Example: If set to 100_000 blocks (~2 weeks at 12s blocks),
		/// a proposal created at block 1000 cannot have expiry > 101_000.
		#[pallet::constant]
		type MaxExpiryDuration: Get<BlockNumberFor<Self>>;

		/// Maximum weight allowed for inner calls executed through the multisig.
		///
		/// This bound ensures that the `execute` extrinsic can safely reserve weight
		/// for the inner call at pre-dispatch time. Proposals with calls exceeding
		/// this weight limit are rejected at propose time.
		///
		/// The execute extrinsic's weight annotation is: bookkeeping + MaxInnerCallWeight.
		/// This guarantees the block weight is never exceeded by arbitrary inner calls.
		#[pallet::constant]
		type MaxInnerCallWeight: Get<Weight>;

		/// Weight information for extrinsics
		type WeightInfo: WeightInfo;

		/// Interface to check if an account is in high-security mode
		type HighSecurity: qp_high_security::HighSecurityInspector<
			Self::AccountId,
			<Self as pallet::Config>::RuntimeCall,
		>;
	}

	/// Type alias for bounded signers vector
	pub type BoundedSignersOf<T> =
		BoundedVec<<T as frame_system::Config>::AccountId, <T as Config>::MaxSigners>;

	/// Type alias for bounded approvals vector
	pub type BoundedApprovalsOf<T> =
		BoundedVec<<T as frame_system::Config>::AccountId, <T as Config>::MaxSigners>;

	/// Type alias for bounded call data
	pub type BoundedCallOf<T> = BoundedVec<u8, <T as Config>::MaxCallSize>;

	/// Type alias for per-signer proposal counts
	pub type BoundedProposalsPerSignerOf<T> =
		BoundedBTreeMap<<T as frame_system::Config>::AccountId, u32, <T as Config>::MaxSigners>;

	/// Type alias for MultisigData with proper bounds
	pub type MultisigDataOf<T> = MultisigData<
		<T as frame_system::Config>::AccountId,
		BoundedSignersOf<T>,
		BoundedProposalsPerSignerOf<T>,
	>;

	/// Type alias for ProposalData with proper bounds
	pub type ProposalDataOf<T> = ProposalData<
		<T as frame_system::Config>::AccountId,
		BalanceOf<T>,
		BlockNumberFor<T>,
		BoundedCallOf<T>,
		BoundedApprovalsOf<T>,
	>;

	/// Multisigs stored by their deterministic address
	#[pallet::storage]
	#[pallet::getter(fn multisigs)]
	pub type Multisigs<T: Config> =
		StorageMap<_, Blake2_128Concat, T::AccountId, MultisigDataOf<T>, OptionQuery>;

	/// Proposals indexed by (multisig_address, proposal_nonce)
	#[pallet::storage]
	#[pallet::getter(fn proposals)]
	pub type Proposals<T: Config> = StorageDoubleMap<
		_,
		Blake2_128Concat,
		T::AccountId,
		Twox64Concat,
		u32,
		ProposalDataOf<T>,
		OptionQuery,
	>;

	#[pallet::hooks]
	impl<T: Config> Hooks<BlockNumberFor<T>> for Pallet<T> {
		#[cfg(feature = "try-runtime")]
		fn try_state(_n: BlockNumberFor<T>) -> Result<(), sp_runtime::TryRuntimeError> {
			Self::do_try_state()
		}
	}

	#[cfg(any(feature = "try-runtime", test))]
	impl<T: Config> Pallet<T> {
		/// Multisigs, their proposals and the proposers' deposits must agree:
		///
		/// - signers are sorted and unique, and the threshold is reachable;
		/// - every proposal belongs to an existing multisig, uses an id below its nonce, and is
		///   approved only by distinct signers;
		/// - `proposals_per_signer` equals the number of stored proposals per proposer and holds no
		///   zero entries;
		/// - each proposer has at least the sum of its proposal deposits reserved.
		pub fn do_try_state() -> Result<(), sp_runtime::TryRuntimeError> {
			use alloc::collections::{btree_map::BTreeMap, btree_set::BTreeSet};
			use sp_runtime::{traits::CheckedAdd, DispatchError::Other};

			let mut stored: BTreeMap<(T::AccountId, T::AccountId), u32> = BTreeMap::new();
			let mut deposits: BTreeMap<T::AccountId, BalanceOf<T>> = BTreeMap::new();
			for (multisig_address, proposal_id, proposal) in Proposals::<T>::iter() {
				let multisig = Multisigs::<T>::get(&multisig_address)
					.ok_or(Other("proposal belongs to a missing multisig"))?;
				ensure!(
					proposal_id < multisig.proposal_nonce,
					Other("proposal id is not below the multisig proposal nonce")
				);
				let approvers: BTreeSet<_> = proposal.approvals.iter().collect();
				ensure!(
					approvers.len() == proposal.approvals.len(),
					Other("proposal has a duplicate approval")
				);
				ensure!(
					approvers.iter().all(|approver| multisig.signers.contains(approver)),
					Other("proposal is approved by a non-signer")
				);

				let count =
					stored.entry((multisig_address, proposal.proposer.clone())).or_default();
				*count = count.saturating_add(1);
				let total = deposits.entry(proposal.proposer).or_default();
				*total = total
					.checked_add(&proposal.deposit)
					.ok_or(Other("proposal deposits of one proposer overflow"))?;
			}

			for (multisig_address, multisig) in Multisigs::<T>::iter() {
				ensure!(
					multisig.signers.windows(2).all(|pair| pair[0] < pair[1]),
					Other("multisig signers are not sorted and unique")
				);
				ensure!(
					multisig.threshold > 0 && multisig.threshold as usize <= multisig.signers.len(),
					Other("multisig threshold is unreachable")
				);
				for (proposer, count) in multisig.proposals_per_signer.iter() {
					ensure!(*count > 0, Other("zero entry in proposals_per_signer"));
					ensure!(
						stored.remove(&(multisig_address.clone(), proposer.clone())) ==
							Some(*count),
						Other("proposals_per_signer does not match stored proposals")
					);
				}
			}
			ensure!(stored.is_empty(), Other("stored proposal missing from proposals_per_signer"));

			for (proposer, deposit) in deposits {
				ensure!(
					T::Currency::reserved_balance(&proposer) >= deposit,
					Other("proposer has less reserved than its proposal deposits")
				);
			}

			Ok(())
		}
	}

	#[pallet::event]
	#[pallet::generate_deposit(pub(super) fn deposit_event)]
	pub enum Event<T: Config> {
		/// A new multisig account was created
		/// [creator, multisig_address, signers, threshold, nonce]
		MultisigCreated {
			creator: T::AccountId,
			multisig_address: T::AccountId,
			signers: Vec<T::AccountId>,
			threshold: u32,
			nonce: u64,
		},
		/// A proposal has been created
		ProposalCreated { multisig_address: T::AccountId, proposer: T::AccountId, proposal_id: u32 },
		/// A signer has approved a proposal (does not imply threshold reached)
		SignerApproved {
			multisig_address: T::AccountId,
			approver: T::AccountId,
			proposal_id: u32,
			approvals_count: u32,
		},
		/// A proposal has reached threshold and is ready to execute
		ProposalReadyToExecute {
			multisig_address: T::AccountId,
			proposal_id: u32,
			approvals_count: u32,
		},
		/// A proposal has been executed
		/// Contains all data needed for indexing by SubSquid
		///
		/// `result` is always `Ok`: a failed inner call fails `execute`, which then
		/// emits nothing.
		ProposalExecuted {
			multisig_address: T::AccountId,
			proposal_id: u32,
			proposer: T::AccountId,
			call: Vec<u8>,
			approvers: Vec<T::AccountId>,
			result: DispatchResult,
		},
		/// A proposal has been cancelled by the proposer
		ProposalCancelled {
			multisig_address: T::AccountId,
			proposer: T::AccountId,
			proposal_id: u32,
		},
		/// Expired proposal was removed from storage
		ProposalRemoved {
			multisig_address: T::AccountId,
			proposal_id: u32,
			proposer: T::AccountId,
			removed_by: T::AccountId,
		},
		/// Batch deposits claimed
		DepositsClaimed {
			multisig_address: T::AccountId,
			claimer: T::AccountId,
			total_returned: BalanceOf<T>,
			proposals_removed: u32,
		},
	}

	#[pallet::error]
	pub enum Error<T> {
		/// Not enough signers provided
		/// Multisig requires at least 2 unique signers
		NotEnoughSigners,
		/// Threshold must be greater than zero
		ThresholdZero,
		/// Threshold exceeds number of signers
		ThresholdTooHigh,
		/// Too many signers
		TooManySigners,
		/// Multisig already exists
		MultisigAlreadyExists,
		/// Multisig not found
		MultisigNotFound,
		/// Caller is not a signer of this multisig
		NotASigner,
		/// Proposal not found
		ProposalNotFound,
		/// Caller is not the proposer
		NotProposer,
		/// Already approved by this signer
		AlreadyApproved,
		/// Not enough approvals to execute
		NotEnoughApprovals,
		/// Proposal expiry is in the past
		ExpiryInPast,
		/// Proposal expiry is too far in the future (exceeds MaxExpiryDuration)
		ExpiryTooFar,
		/// Proposal has expired
		ProposalExpired,
		/// Failed to decode call data
		InvalidCall,
		/// Too many total proposals in storage for this multisig (cleanup required)
		TooManyProposalsInStorage,
		/// This signer has too many proposals in storage (filibuster protection)
		TooManyProposalsPerSigner,
		/// Insufficient balance for deposit
		InsufficientBalance,
		/// Proposal has active deposit
		ProposalHasDeposit,
		/// Proposal has not expired yet
		ProposalNotExpired,
		/// Proposal is not in a cancellable state (must be Active or Approved)
		ProposalNotActive,
		/// Proposal has not been approved yet (threshold not reached)
		ProposalNotApproved,
		/// Call is not allowed for high-security multisig
		CallNotAllowedForHighSecurityMultisig,
		/// Proposal nonce exhausted (u32::MAX reached)
		ProposalNonceExhausted,
		/// Call weight exceeds MaxInnerCallWeight limit
		CallWeightExceedsLimit,
		/// Provided call does not match the stored proposal payload
		CallMismatch,
		/// Signer list contains the same account more than once
		DuplicateSigners,
	}

	#[pallet::call]
	impl<T: Config> Pallet<T> {
		/// Create a new multisig account with deterministic address
		///
		/// Parameters:
		/// - `signers`: List of accounts that can sign for this multisig
		/// - `threshold`: Number of approvals required to execute transactions
		/// - `nonce`: User-provided nonce for address uniqueness
		///
		/// The multisig address is deterministically derived from:
		/// hash(pallet_id || sorted_signers || threshold || nonce)
		///
		/// Signers are sorted before hashing, so order doesn't matter.
		/// Duplicate accounts are rejected.
		///
		/// Economic costs:
		/// - MultisigFee: burned immediately (spam prevention)
		#[pallet::call_index(0)]
		#[pallet::weight(<T as Config>::WeightInfo::create_multisig(signers.len() as u32))]
		pub fn create_multisig(
			origin: OriginFor<T>,
			signers: Vec<T::AccountId>,
			threshold: u32,
			nonce: u64,
		) -> DispatchResult {
			let creator = ensure_signed(origin)?;

			ensure!(threshold > 0, Error::<T>::ThresholdZero);
			ensure!(signers.len() >= 2, Error::<T>::NotEnoughSigners);
			ensure!(signers.len() <= T::MaxSigners::get() as usize, Error::<T>::TooManySigners);

			let sorted_signers = Self::sort_signers(&signers);
			ensure!(sorted_signers.windows(2).all(|w| w[0] != w[1]), Error::<T>::DuplicateSigners);
			ensure!(threshold <= sorted_signers.len() as u32, Error::<T>::ThresholdTooHigh);

			let multisig_address =
				Self::derive_multisig_address_inner(&sorted_signers, threshold, nonce);

			// Ensure multisig doesn't already exist
			ensure!(
				!Multisigs::<T>::contains_key(&multisig_address),
				Error::<T>::MultisigAlreadyExists
			);

			// Charge non-refundable fee (burned)
			let fee = T::MultisigFee::get();
			let _ = T::Currency::withdraw(
				&creator,
				fee,
				frame_support::traits::WithdrawReasons::FEE,
				frame_support::traits::ExistenceRequirement::KeepAlive,
			)
			.map_err(|_| Error::<T>::InsufficientBalance)?;

			let bounded_signers: BoundedSignersOf<T> =
				sorted_signers.try_into().map_err(|_| Error::<T>::TooManySigners)?;

			// Store multisig data
			Multisigs::<T>::insert(
				&multisig_address,
				MultisigDataOf::<T> {
					creator: creator.clone(),
					signers: bounded_signers.clone(),
					threshold,
					proposal_nonce: 0,
					proposals_per_signer: BoundedProposalsPerSignerOf::<T>::default(),
				},
			);

			// Emit event with sorted signers
			Self::deposit_event(Event::MultisigCreated {
				creator,
				multisig_address,
				signers: bounded_signers.to_vec(),
				threshold,
				nonce,
			});

			Ok(())
		}

		/// Propose a transaction to be executed by the multisig
		///
		/// Parameters:
		/// - `multisig_address`: The multisig account that will execute the call
		/// - `call`: The encoded call to execute
		/// - `expiry`: Block number when this proposal expires
		///
		/// The proposer must be a signer and must pay:
		/// - A deposit (refundable - returned immediately on execution/cancellation)
		/// - A fee (non-refundable, burned immediately)
		///
		/// **For threshold=1:** The proposal is created with `Approved` status immediately
		/// and can be executed via `execute()` without additional approvals.
		///
		/// **Weight:** Charged upfront includes bookkeeping + MaxInnerCallWeight to cover
		/// the cost of decoding arbitrary RuntimeCall structures and calling get_dispatch_info().
		/// On success, refunds based on actual inner call weight. On rejection after decode
		/// (e.g., CallWeightExceedsLimit, CallNotAllowedForHighSecurityMultisig), the full
		/// reserved weight is burned to prevent griefing with complex calls that get rejected.
		#[pallet::call_index(1)]
		#[pallet::weight({
			// Bookkeeping weight + MaxInnerCallWeight to cover decode + get_dispatch_info cost.
			// Structured RuntimeCall decode is O(inner_call_count), not O(bytes), so we must
			// reserve weight for the worst-case inner call to prevent block time overruns.
			//
			// Note: MaxInnerCallWeight is a proxy for decode cost, not exact. Decode cost ≠
			// dispatch weight, but they're correlated (complex calls = more variants to decode).
			// This is intentionally conservative: over-reservation is refunded on success.
			<T as Config>::WeightInfo::propose_high_security(call.len() as u32)
				.saturating_add(T::MaxInnerCallWeight::get())
		})]
		#[allow(clippy::useless_conversion)]
		pub fn propose(
			origin: OriginFor<T>,
			multisig_address: T::AccountId,
			call: BoundedCallOf<T>,
			expiry: BlockNumberFor<T>,
		) -> DispatchResultWithPostInfo {
			let proposer = ensure_signed(origin)?;

			// Call size is enforced by BoundedVec type - no runtime check needed

			// ===== PHASE 1: Storage reads and simple checks =====

			// Check if proposer is a signer (1 read: Multisigs)
			let multisig_data = Multisigs::<T>::get(&multisig_address).ok_or_else(|| {
				DispatchErrorWithPostInfo {
					post_info: PostDispatchInfo {
						actual_weight: Some(T::DbWeight::get().reads(1)),
						pays_fee: Pays::Yes,
					},
					error: Error::<T>::MultisigNotFound.into(),
				}
			})?;
			if !multisig_data.signers.contains(&proposer) {
				return Self::err_with_weight(Error::<T>::NotASigner, 1);
			}

			// Get signers count (used for multiple checks below)
			let signers_count = multisig_data.signers.len() as u32;

			// Check proposal limits (derived from per-signer counts)
			if multisig_data.active_proposals() >= T::MaxTotalProposalsInStorage::get() {
				return Self::err_with_weight(Error::<T>::TooManyProposalsInStorage, 1);
			}

			// Check per-signer proposal limit (filibuster protection)
			// Use checked_div with defensive fallback - signers_count should never be 0
			// (enforced by create_multisig requiring >= 2 signers), but we handle it defensively
			let max_proposals_per_signer = T::MaxTotalProposalsInStorage::get()
				.checked_div(signers_count)
				.unwrap_or_else(|| {
					defensive!("signers_count is zero - invariant violation");
					1 // Fallback: allow at least 1 proposal per signer
				});
			let proposer_current_count =
				multisig_data.proposals_per_signer.get(&proposer).copied().unwrap_or(0);
			if proposer_current_count >= max_proposals_per_signer {
				return Self::err_with_weight(Error::<T>::TooManyProposalsPerSigner, 1);
			}

			// Validate expiry
			let current_block = frame_system::Pallet::<T>::block_number();
			if expiry <= current_block {
				return Self::err_with_weight(Error::<T>::ExpiryInPast, 1);
			}
			let max_expiry = current_block.saturating_add(T::MaxExpiryDuration::get());
			if expiry > max_expiry {
				return Self::err_with_weight(Error::<T>::ExpiryTooFar, 1);
			}

			// ===== PHASE 3: Decode call (validates call is well-formed for ALL proposals) =====
			// This catches malformed calls at propose time rather than execute time,
			// providing consistent error behavior for both HS and non-HS multisigs.
			// NOTE: Decode cost is O(inner_call_count) for nested calls, not O(bytes).
			// The opaque bytes bypass Executive's outer depth limiter, so we bound the
			// decode recursion here to keep a deeply nested call from exhausting the
			// runtime stack. On decode failure, we burn the full reserved weight to
			// prevent griefing.
			let decoded_call = <T as Config>::RuntimeCall::decode_with_depth_limit(
				MAX_MULTISIG_CALL_DEPTH,
				&mut &call[..],
			)
			.map_err(|_| Self::err_burn_full_raw(Error::<T>::InvalidCall))?;

			// The stored bytes must be exactly the decoded call's canonical
			// encoding. Decode does not have to consume its whole input, so
			// `valid_call.encode() ++ trailing_bytes` would pass every check
			// above yet be permanently unexecutable: `execute` requires the
			// executor's typed call to re-encode byte-equal to the stored
			// payload, and no typed call encodes trailing garbage (or a
			// non-canonical form). Reject such payloads before any state
			// change, fee, or deposit.
			if decoded_call.encode() != call.as_slice() {
				return Self::err_burn_full(Error::<T>::InvalidCall);
			}

			// ===== PHASE 3b: Check inner call weight against limit =====
			// This ensures execute() can safely reserve weight at pre-dispatch time.
			let call_weight = decoded_call.get_dispatch_info().call_weight;
			let max_inner_weight = T::MaxInnerCallWeight::get();
			if call_weight.any_gt(max_inner_weight) {
				// Don't refund after decode - the expensive work (decode + get_dispatch_info)
				// has already been done. Returning None burns the full reserved weight,
				// preventing griefing with complex calls that get rejected.
				return Self::err_burn_full(Error::<T>::CallWeightExceedsLimit);
			}

			// ===== PHASE 4: High-security whitelist check (if applicable) =====
			// (additional read: HighSecurityAccounts)
			let is_high_security = T::HighSecurity::is_high_security(&multisig_address);
			// Apply the shared call policy (the same predicate `execute` consults via
			// `is_call_allowed`) using the classification already fetched above for
			// weight selection, so the `HighSecurityAccounts` lookup is not repeated —
			// the propose weights charge exactly one classification read.
			if !T::HighSecurity::is_call_allowed_given(is_high_security, &decoded_call) {
				// Don't refund after decode - same reasoning as above.
				return Self::err_burn_full(Error::<T>::CallNotAllowedForHighSecurityMultisig);
			}

			let fee = Self::proposal_fee(signers_count);

			// Charge non-refundable fee (burned)
			let _ = T::Currency::withdraw(
				&proposer,
				fee,
				frame_support::traits::WithdrawReasons::FEE,
				frame_support::traits::ExistenceRequirement::KeepAlive,
			)
			.map_err(|_| Error::<T>::InsufficientBalance)?;

			// Reserve deposit from proposer (will be returned)
			let deposit = T::ProposalDeposit::get();
			T::Currency::reserve(&proposer, deposit)
				.map_err(|_| Error::<T>::InsufficientBalance)?;

			let threshold_met = 1 >= multisig_data.threshold;

			// Capture call length before moving into storage
			let call_len = call.len() as u32;

			let proposal_id = Multisigs::<T>::try_mutate(
				&multisig_address,
				|maybe_multisig| -> Result<u32, DispatchError> {
					let multisig = maybe_multisig.as_mut().ok_or(Error::<T>::MultisigNotFound)?;
					let nonce = multisig.proposal_nonce;
					// Explicit check for nonce exhaustion instead of silent saturation
					multisig.proposal_nonce =
						nonce.checked_add(1).ok_or(Error::<T>::ProposalNonceExhausted)?;
					// Update per-signer count (active_proposals is derived from this)
					let count = multisig.proposals_per_signer.get(&proposer).copied().unwrap_or(0);
					multisig
						.proposals_per_signer
						.try_insert(proposer.clone(), count.saturating_add(1))
						.map_err(|_| Error::<T>::TooManySigners)?;
					Ok(nonce)
				},
			)?;

			let mut approvals = BoundedApprovalsOf::<T>::default();
			let _ = approvals.try_push(proposer.clone());

			Proposals::<T>::insert(
				&multisig_address,
				proposal_id,
				ProposalData {
					proposer: proposer.clone(),
					call,
					expiry,
					approvals,
					deposit,
					status: if threshold_met {
						ProposalStatus::Approved
					} else {
						ProposalStatus::Active
					},
				},
			);

			Self::deposit_event(Event::ProposalCreated {
				multisig_address: multisig_address.clone(),
				proposer,
				proposal_id,
			});

			if threshold_met {
				Self::deposit_event(Event::ProposalReadyToExecute {
					multisig_address: multisig_address.clone(),
					proposal_id,
					approvals_count: 1,
				});
			}

			// Calculate actual weight: bookkeeping + actual inner call weight (from
			// get_dispatch_info). We reserved MaxInnerCallWeight upfront; refund the difference.
			let bookkeeping_weight = if is_high_security {
				<T as Config>::WeightInfo::propose_high_security(call_len)
			} else {
				<T as Config>::WeightInfo::propose(call_len)
			};
			let actual_weight = bookkeeping_weight.saturating_add(call_weight);

			Ok(PostDispatchInfo { actual_weight: Some(actual_weight), pays_fee: Pays::Yes })
		}

		/// Approve a proposed transaction
		///
		/// The approver must resubmit the proposal's inner call bytes; the approval is
		/// only valid if they are byte-equal to the payload stored at `proposal_id`.
		/// This binds the approver's signature to the actual call being approved, so
		/// offline/cold-wallet signers can decode and inspect what they are signing
		/// instead of trusting an opaque proposal id.
		///
		/// If this approval brings the total approvals to or above the threshold,
		/// the proposal status changes to `Approved` and can be executed via `execute()`.
		///
		/// Parameters:
		/// - `multisig_address`: The multisig account
		/// - `proposal_id`: ID (nonce) of the proposal to approve
		/// - `call`: The encoded inner call of the proposal (must match the stored payload)
		///
		/// Weight: Charges for MAX call size, refunds based on actual
		#[pallet::call_index(2)]
		#[pallet::weight(<T as Config>::WeightInfo::approve(T::MaxCallSize::get()))]
		#[allow(clippy::useless_conversion)]
		pub fn approve(
			origin: OriginFor<T>,
			multisig_address: T::AccountId,
			proposal_id: u32,
			call: BoundedCallOf<T>,
		) -> DispatchResultWithPostInfo {
			let approver = ensure_signed(origin)?;

			// Check if approver is a signer (1 read: Multisigs)
			let multisig_data = Multisigs::<T>::get(&multisig_address).ok_or_else(|| {
				DispatchErrorWithPostInfo {
					post_info: PostDispatchInfo {
						actual_weight: Some(T::DbWeight::get().reads(1)),
						pays_fee: Pays::Yes,
					},
					error: Error::<T>::MultisigNotFound.into(),
				}
			})?;
			if !multisig_data.signers.contains(&approver) {
				return Self::err_with_weight(Error::<T>::NotASigner, 1);
			}

			// Get proposal (2 reads: Multisigs + Proposals)
			let mut proposal =
				Proposals::<T>::get(&multisig_address, proposal_id).ok_or_else(|| {
					DispatchErrorWithPostInfo {
						post_info: PostDispatchInfo {
							actual_weight: Some(T::DbWeight::get().reads(2)),
							pays_fee: Pays::Yes,
						},
						error: Error::<T>::ProposalNotFound.into(),
					}
				})?;

			// Calculate actual weight based on real call size - use this for ALL paths
			// after proposal is loaded, since reading the proposal incurs size-dependent cost.
			let actual_call_size = proposal.call.len() as u32;
			let actual_weight = <T as Config>::WeightInfo::approve(actual_call_size);

			// The approval is only valid for the exact payload stored at this proposal_id
			if call != proposal.call {
				return Self::err_with_actual_weight(Error::<T>::CallMismatch, actual_weight);
			}

			let current_block = frame_system::Pallet::<T>::block_number();
			if current_block > proposal.expiry {
				return Self::err_with_actual_weight(Error::<T>::ProposalExpired, actual_weight);
			}

			if proposal.approvals.contains(&approver) {
				return Self::err_with_actual_weight(Error::<T>::AlreadyApproved, actual_weight);
			}

			// Add approval
			proposal
				.approvals
				.try_push(approver.clone())
				.map_err(|_| Error::<T>::TooManySigners)?;

			let approvals_count = proposal.approvals.len() as u32;

			// Check if threshold is reached - if so, mark as Approved
			let threshold_just_reached = proposal.status == ProposalStatus::Active &&
				approvals_count >= multisig_data.threshold;
			if threshold_just_reached {
				proposal.status = ProposalStatus::Approved;
			}

			// Save proposal
			Proposals::<T>::insert(&multisig_address, proposal_id, &proposal);

			// Emit approval event
			Self::deposit_event(Event::SignerApproved {
				multisig_address: multisig_address.clone(),
				approver,
				proposal_id,
				approvals_count,
			});

			// Emit ready-to-execute event only when threshold is first crossed
			if threshold_just_reached {
				Self::deposit_event(Event::ProposalReadyToExecute {
					multisig_address,
					proposal_id,
					approvals_count,
				});
			}

			// Return actual weight (refund overpayment)
			Ok(PostDispatchInfo { actual_weight: Some(actual_weight), pays_fee: Pays::Yes })
		}

		/// Cancel a proposed transaction (only by proposer)
		///
		/// Parameters:
		/// - `multisig_address`: The multisig account
		/// - `proposal_id`: ID (nonce) of the proposal to cancel
		#[pallet::call_index(3)]
		#[pallet::weight(<T as Config>::WeightInfo::cancel(T::MaxCallSize::get()))]
		#[allow(clippy::useless_conversion)]
		pub fn cancel(
			origin: OriginFor<T>,
			multisig_address: T::AccountId,
			proposal_id: u32,
		) -> DispatchResultWithPostInfo {
			let canceller = ensure_signed(origin)?;

			// Get proposal (1 read: Proposals)
			let proposal =
				Proposals::<T>::get(&multisig_address, proposal_id).ok_or_else(|| {
					DispatchErrorWithPostInfo {
						post_info: PostDispatchInfo {
							actual_weight: Some(T::DbWeight::get().reads(1)),
							pays_fee: Pays::Yes,
						},
						error: Error::<T>::ProposalNotFound.into(),
					}
				})?;

			// Calculate actual weight based on real call size - use for ALL paths
			// after proposal is loaded, since reading the proposal incurs size-dependent cost.
			let call_size = proposal.call.len() as u32;
			let actual_weight = <T as Config>::WeightInfo::cancel(call_size);

			// Check if caller is the proposer (1 read already performed)
			if canceller != proposal.proposer {
				return Self::err_with_actual_weight(Error::<T>::NotProposer, actual_weight);
			}

			// Check if proposal is cancellable (Active or Approved)
			if proposal.status != ProposalStatus::Active &&
				proposal.status != ProposalStatus::Approved
			{
				return Self::err_with_actual_weight(Error::<T>::ProposalNotActive, actual_weight);
			}

			// Remove proposal from storage and return deposit immediately
			Self::remove_proposal_and_return_deposit(
				&multisig_address,
				proposal_id,
				&proposal.proposer,
				proposal.deposit,
			);

			// Emit event
			Self::deposit_event(Event::ProposalCancelled {
				multisig_address,
				proposer: canceller,
				proposal_id,
			});

			Ok(PostDispatchInfo { actual_weight: Some(actual_weight), pays_fee: Pays::Yes })
		}

		/// Remove expired proposals and return deposits to proposers
		///
		/// Can only be called by signers of the multisig.
		/// Removes Active or Approved proposals that have expired (past expiry block).
		/// Executed and Cancelled proposals are automatically cleaned up immediately.
		///
		/// Approved+expired proposals can become stuck if proposer is unavailable (e.g. lost
		/// keys, compromise). Allowing any signer to remove them prevents permanent deposit
		/// lockup and enables multisig dissolution.
		///
		/// The deposit is always returned to the original proposer, not the caller.
		#[pallet::call_index(4)]
		#[pallet::weight(<T as Config>::WeightInfo::remove_expired(T::MaxCallSize::get()))]
		pub fn remove_expired(
			origin: OriginFor<T>,
			multisig_address: T::AccountId,
			proposal_id: u32,
		) -> DispatchResultWithPostInfo {
			let caller = ensure_signed(origin)?;

			// Verify caller is a signer (1 read: Multisigs)
			let multisig_data = Multisigs::<T>::get(&multisig_address).ok_or_else(|| {
				DispatchErrorWithPostInfo {
					post_info: PostDispatchInfo {
						actual_weight: Some(T::DbWeight::get().reads(1)),
						pays_fee: Pays::Yes,
					},
					error: Error::<T>::MultisigNotFound.into(),
				}
			})?;
			if !multisig_data.signers.contains(&caller) {
				return Self::err_with_weight(Error::<T>::NotASigner, 1);
			}

			// Get proposal (2 reads: Multisigs + Proposals)
			let proposal =
				Proposals::<T>::get(&multisig_address, proposal_id).ok_or_else(|| {
					DispatchErrorWithPostInfo {
						post_info: PostDispatchInfo {
							actual_weight: Some(T::DbWeight::get().reads(2)),
							pays_fee: Pays::Yes,
						},
						error: Error::<T>::ProposalNotFound.into(),
					}
				})?;

			// Calculate actual weight based on real call size - use for ALL paths
			// after proposal is loaded, since reading the proposal incurs size-dependent cost.
			let call_size = proposal.call.len() as u32;
			let actual_weight = <T as Config>::WeightInfo::remove_expired(call_size);

			// Active or Approved proposals can be removed when expired (Executed/Cancelled
			// are auto-removed). Approved+expired would otherwise be stuck if proposer
			// unavailable.
			if proposal.status != ProposalStatus::Active &&
				proposal.status != ProposalStatus::Approved
			{
				return Self::err_with_actual_weight(Error::<T>::ProposalNotActive, actual_weight);
			}

			// Check if expired
			let current_block = frame_system::Pallet::<T>::block_number();
			if current_block <= proposal.expiry {
				return Self::err_with_actual_weight(Error::<T>::ProposalNotExpired, actual_weight);
			}

			// Remove proposal from storage and return deposit
			Self::remove_proposal_and_return_deposit(
				&multisig_address,
				proposal_id,
				&proposal.proposer,
				proposal.deposit,
			);

			// Emit event
			Self::deposit_event(Event::ProposalRemoved {
				multisig_address,
				proposal_id,
				proposer: proposal.proposer.clone(),
				removed_by: caller,
			});

			Ok(PostDispatchInfo { actual_weight: Some(actual_weight), pays_fee: Pays::Yes })
		}

		/// Claim all deposits from expired proposals
		///
		/// This is a batch operation that removes all expired proposals where:
		/// - Caller is the proposer
		/// - Proposal is Active or Approved and past expiry block
		///
		/// Note: Executed and Cancelled proposals are automatically cleaned up immediately,
		/// so only Active+Expired and Approved+Expired proposals need manual cleanup.
		///
		/// Returns all proposal deposits to the proposer in a single transaction.
		#[pallet::call_index(5)]
		#[pallet::weight(<T as Config>::WeightInfo::claim_deposits(
		T::MaxTotalProposalsInStorage::get(),  // Worst-case iterated
		T::MaxTotalProposalsInStorage::get(),  // Worst-case cleaned
		T::MaxCallSize::get()  // Worst-case avg call size
	))]
		#[allow(clippy::useless_conversion)]
		pub fn claim_deposits(
			origin: OriginFor<T>,
			multisig_address: T::AccountId,
		) -> DispatchResultWithPostInfo {
			let caller = ensure_signed(origin)?;

			// Verify caller is a signer (1 read: Multisigs)
			let multisig_data = Multisigs::<T>::get(&multisig_address).ok_or_else(|| {
				DispatchErrorWithPostInfo {
					post_info: PostDispatchInfo {
						actual_weight: Some(T::DbWeight::get().reads(1)),
						pays_fee: Pays::Yes,
					},
					error: Error::<T>::MultisigNotFound.into(),
				}
			})?;
			if !multisig_data.signers.contains(&caller) {
				return Self::err_with_weight(Error::<T>::NotASigner, 1);
			}

			let (cleaned, total_proposals_iterated, total_call_bytes, total_returned) =
				Self::cleanup_expired_proposals_for_signer(&multisig_address, &caller);

			// Emit summary event (total_returned is the actual sum of stored deposits unreserved)
			Self::deposit_event(Event::DepositsClaimed {
				multisig_address: multisig_address.clone(),
				claimer: caller,
				total_returned,
				proposals_removed: cleaned,
			});

			// Average call size over iterated proposals (for weight)
			let avg_call_size = if total_proposals_iterated > 0 {
				total_call_bytes / total_proposals_iterated
			} else {
				0
			};

			let actual_weight = <T as Config>::WeightInfo::claim_deposits(
				total_proposals_iterated,
				cleaned,
				avg_call_size,
			);
			Ok(PostDispatchInfo { actual_weight: Some(actual_weight), pays_fee: Pays::Yes })
		}

		/// Execute an approved proposal
		///
		/// Can be called by any signer of the multisig once the proposal has reached
		/// the approval threshold (status = Approved). The proposal must not be expired.
		///
		/// The executor resubmits the proposal's inner call; execution proceeds only
		/// if it is byte-equal to the payload stored at `proposal_id` — the same
		/// binding `approve` enforces. This serves two purposes:
		/// - **Clearsigning:** the executor's (hardware) wallet displays and signs the actual call
		///   being dispatched, not an opaque proposal id.
		/// - **Self-describing weight:** the executing extrinsic carries the inner call, so its
		///   declared weight carries the inner call's own declared weight (refunded to actuals
		///   post-dispatch) instead of reserving a flat `MaxInnerCallWeight`, and runtime
		///   transaction extensions can inspect the inner call and price its side effects
		///   (account-reap cleanup, transfer-proof recording) exactly as they do for directly
		///   submitted calls. Nothing about the dispatch is invisible to pre-dispatch admission or
		///   fees. (Only the bookkeeping term is reserved at `MaxCallSize`, since the stored bytes'
		///   length is unknown pre-dispatch; the unused remainder is refunded.)
		///
		/// On execution:
		/// - The call is dispatched as the multisig account
		/// - Proposal is removed from storage
		/// - Deposit is returned to the proposer
		///
		/// A failed inner call fails `execute` with the same error and changes nothing:
		/// the proposal stays approved, with its deposit reserved, and can be executed
		/// again until it expires.
		///
		/// Parameters:
		/// - `multisig_address`: The multisig account
		/// - `proposal_id`: ID (nonce) of the proposal to execute
		/// - `call`: The proposal's inner call, byte-equal to the stored payload
		#[pallet::call_index(6)]
		#[pallet::weight({
			// Bookkeeping (storage reads/writes) plus the inner call's own declared
			// weight, refunded post-dispatch to actuals. Bookkeeping is reserved at
			// `MaxCallSize`, which bounds both the stored proposal bytes the dispatch
			// reads and the submitted call's bookkeeping term (`call_size` below is
			// clamped to the same constant), so no error path can report more weight
			// than was declared (FRAME clamps and logs such violations).
			//
			// Deliberately *not* sized by `call.encoded_size()`: `encoded_size` walks
			// the whole remaining call subtree, and `get_dispatch_info()` below
			// recurses into a nested `execute`, re-evaluating this annotation over
			// that subtree in turn. Taking the byte count at every level would make
			// validation O(depth * bytes) of encode-walking on a caller-supplied
			// extrinsic, before `CheckWeight` or `ChargeTransactionPayment` can
			// reject it. The recursion itself is inherent and stays.
			<T as Config>::WeightInfo::execute(T::MaxCallSize::get())
				.saturating_add(call.get_dispatch_info().call_weight)
		})]
		#[allow(clippy::useless_conversion)]
		pub fn execute(
			origin: OriginFor<T>,
			multisig_address: T::AccountId,
			proposal_id: u32,
			call: Box<<T as Config>::RuntimeCall>,
		) -> DispatchResultWithPostInfo {
			let executor = ensure_signed(origin)?;

			// Check if executor is a signer (1 read: Multisigs)
			let multisig_data = Multisigs::<T>::get(&multisig_address).ok_or_else(|| {
				DispatchErrorWithPostInfo {
					post_info: PostDispatchInfo {
						actual_weight: Some(T::DbWeight::get().reads(1)),
						pays_fee: Pays::Yes,
					},
					error: Error::<T>::MultisigNotFound.into(),
				}
			})?;
			if !multisig_data.signers.contains(&executor) {
				return Self::err_with_weight(Error::<T>::NotASigner, 1);
			}

			// Get proposal (2 reads: Multisigs + Proposals)
			let proposal =
				Proposals::<T>::get(&multisig_address, proposal_id).ok_or_else(|| {
					DispatchErrorWithPostInfo {
						post_info: PostDispatchInfo {
							actual_weight: Some(T::DbWeight::get().reads(2)),
							pays_fee: Pays::Yes,
						},
						error: Error::<T>::ProposalNotFound.into(),
					}
				})?;

			// Calculate bookkeeping weight based on real call size - use for ALL paths
			// after proposal is loaded, since reading the proposal incurs size-dependent
			// cost. Sized by the larger of stored and submitted encodings so mismatch
			// error paths also cover the submitted call's encode below.
			// Clamped to `MaxCallSize` so this can never exceed the weight declared
			// above. `proposal.call` is a `BoundedVec<_, MaxCallSize>`, so a submitted
			// call encoding to more than `MaxCallSize` bytes can never be byte-equal
			// to it and can only end in `CallMismatch` below; charging that path
			// `execute(MaxCallSize)` is correct.
			let call_size = (proposal.call.len() as u32)
				.max(call.encoded_size() as u32)
				.min(T::MaxCallSize::get());
			let bookkeeping_weight = <T as Config>::WeightInfo::execute(call_size);

			// Must be Approved status
			if proposal.status != ProposalStatus::Approved {
				return Self::err_with_actual_weight(
					Error::<T>::ProposalNotApproved,
					bookkeeping_weight,
				);
			}

			// Must not be expired
			let current_block = frame_system::Pallet::<T>::block_number();
			if current_block > proposal.expiry {
				return Self::err_with_actual_weight(
					Error::<T>::ProposalExpired,
					bookkeeping_weight,
				);
			}

			// Bind the submitted call to the stored payload (byte-equal, exactly as
			// `approve` binds approvals). The stored bytes were validated at propose
			// time, so dispatching the byte-identical submitted call is dispatching
			// the approved one — and everything below can operate on the submitted
			// call without a storage decode.
			if call.encode() != proposal.call.as_slice() {
				return Self::err_with_actual_weight(Error::<T>::CallMismatch, bookkeeping_weight);
			}

			// Re-check call weight at execute time (belt-and-suspenders).
			// MaxInnerCallWeight could have been lowered via runtime upgrade since propose time.
			// Size-dependent work (encode + get_dispatch_info) has been done - burn the
			// full declared weight to prevent griefing with repeatedly failing executes.
			let current_call_weight = call.get_dispatch_info().call_weight;
			let max_inner_weight = T::MaxInnerCallWeight::get();
			if current_call_weight.any_gt(max_inner_weight) {
				return Self::err_burn_full(Error::<T>::CallWeightExceedsLimit);
			}

			// Re-check high-security whitelist at execute time.
			// The multisig's HS status may have changed since the proposal was created,
			// or the whitelist may have been updated via runtime upgrade.
			// This prevents bypassing HS restrictions by proposing before enabling HS.
			// Same burn-full reasoning as above.
			if !T::HighSecurity::is_call_allowed(&multisig_address, &call) {
				return Self::err_burn_full(Error::<T>::CallNotAllowedForHighSecurityMultisig);
			}

			// EFFECTS: Remove proposal and return deposit BEFORE dispatch (reentrancy protection)
			Self::remove_proposal_and_return_deposit(
				&multisig_address,
				proposal_id,
				&proposal.proposer,
				proposal.deposit,
			);

			// INTERACTIONS: Dispatch the call as the multisig account
			let result =
				call.dispatch(frame_system::RawOrigin::Signed(multisig_address.clone()).into());

			// Calculate actual weight: bookkeeping + inner call's actual weight.
			// Use current_call_weight (recomputed at execute time) as fallback when
			// post-dispatch info is unavailable.
			let actual_call_weight = match &result {
				Ok(info) | Err(DispatchErrorWithPostInfo { post_info: info, .. }) =>
					info.actual_weight.unwrap_or(current_call_weight),
			};
			let post_info = PostDispatchInfo {
				actual_weight: Some(bookkeeping_weight.saturating_add(actual_call_weight)),
				pays_fee: Pays::Yes,
			};

			// Failing with the inner call's error makes this dispatchable's storage layer
			// roll the removal above back, so the approved proposal is not lost to a call
			// that did nothing.
			result.map_err(|e| DispatchErrorWithPostInfo { post_info, error: e.error })?;

			Self::deposit_event(Event::ProposalExecuted {
				multisig_address,
				proposal_id,
				proposer: proposal.proposer,
				call: proposal.call.to_vec(),
				approvers: proposal.approvals.to_vec(),
				result: Ok(()),
			});

			Ok(post_info)
		}
	}

	impl<T: Config> Pallet<T> {
		/// Fee charged by `propose`: `Base + floor(StepFactor * Base * SignerCount)`.
		///
		/// Multiplies base by signer count before applying the step factor so the
		/// floor cannot truncate small percentages to zero
		/// (base=99, factor=1%, signers=100 -> floor(1% * 9900) = 99).
		pub fn proposal_fee(signers_count: u32) -> BalanceOf<T> {
			let base_fee = T::ProposalFee::get();
			let multiplier = base_fee.saturating_mul(signers_count.into());
			base_fee.saturating_add(T::SignerStepFactor::get().mul_floor(multiplier))
		}

		/// Return an error with actual weight consumed instead of charging full upfront weight.
		/// Use for early exits where minimal work was performed (only DB reads).
		fn err_with_weight(error: Error<T>, reads: u64) -> DispatchResultWithPostInfo {
			Err(DispatchErrorWithPostInfo {
				post_info: PostDispatchInfo {
					actual_weight: Some(T::DbWeight::get().reads(reads)),
					pays_fee: Pays::Yes,
				},
				error: error.into(),
			})
		}

		/// Return an error with a specific actual weight.
		/// Use for failures after size-dependent work (e.g., after loading a proposal).
		fn err_with_actual_weight(error: Error<T>, weight: Weight) -> DispatchResultWithPostInfo {
			Err(DispatchErrorWithPostInfo {
				post_info: PostDispatchInfo { actual_weight: Some(weight), pays_fee: Pays::Yes },
				error: error.into(),
			})
		}

		/// Return an error that burns the full reserved weight (no refund).
		/// Use for failures after expensive work like call decoding where we want to
		/// prevent griefing with complex calls that get rejected.
		fn err_burn_full(error: Error<T>) -> DispatchResultWithPostInfo {
			Err(Self::err_burn_full_raw(error))
		}

		/// Return a raw DispatchErrorWithPostInfo that burns the full reserved weight.
		/// Use in map_err closures where the raw error type is needed.
		fn err_burn_full_raw(error: Error<T>) -> DispatchErrorWithPostInfo {
			DispatchErrorWithPostInfo {
				post_info: PostDispatchInfo { actual_weight: None, pays_fee: Pays::Yes },
				error: error.into(),
			}
		}

		fn sort_signers(signers: &[T::AccountId]) -> Vec<T::AccountId> {
			let mut sorted = signers.to_vec();
			sorted.sort();
			sorted
		}

		/// Derive a deterministic multisig address from signers, threshold, and nonce.
		///
		/// The address is `hash(pallet_id || sorted_signers || threshold || nonce)`.
		/// Signers are sorted so order does not matter. Duplicates are not removed;
		/// `create_multisig` rejects them.
		pub fn derive_multisig_address(
			signers: &[T::AccountId],
			threshold: u32,
			nonce: u64,
		) -> T::AccountId {
			let sorted = Self::sort_signers(signers);
			Self::derive_multisig_address_inner(&sorted, threshold, nonce)
		}

		fn derive_multisig_address_inner(
			normalized_signers: &[T::AccountId],
			threshold: u32,
			nonce: u64,
		) -> T::AccountId {
			// Create a unique identifier from pallet id + normalized signers + threshold + nonce.
			//
			// IMPORTANT:
			// - Do NOT `Decode` directly from a finite byte-slice and then "fallback" to a constant
			//   address on error: that can cause address collisions / DoS.
			// - Using `TrailingZeroInput` makes decoding deterministic and infallible by providing
			//   an infinite stream (hash bytes padded with zeros).
			let pallet_id = T::PalletId::get();
			let mut data = Vec::new();
			data.extend_from_slice(&pallet_id.0);
			data.extend_from_slice(&normalized_signers.encode());
			data.extend_from_slice(&threshold.encode());
			data.extend_from_slice(&nonce.encode());

			// Hash the data and map it deterministically into an AccountId.
			let hash = T::Hashing::hash(&data);
			T::AccountId::decode(&mut TrailingZeroInput::new(hash.as_ref()))
				.expect("TrailingZeroInput provides sufficient bytes; qed")
		}

		/// Check if an account is a signer for a given multisig
		pub fn is_signer(multisig_address: &T::AccountId, account: &T::AccountId) -> bool {
			if let Some(multisig_data) = Multisigs::<T>::get(multisig_address) {
				multisig_data.signers.contains(account)
			} else {
				false
			}
		}

		/// Cleanup ALL expired proposals for a specific proposer
		///
		/// Iterates through all proposals in the multisig and removes expired ones
		/// belonging to the specified signer (who is also the caller).
		///
		/// Returns: (cleaned_count, total_proposals_iterated, total_call_bytes, total_deposits)
		/// - cleaned_count: number of proposals actually removed
		/// - total_proposals_iterated: total proposals that existed before cleanup (for weight
		///   calculation)
		/// - total_call_bytes: sum of proposal.call.len() over iterated proposals (for weight)
		/// - total_deposits: sum of actual deposits unreserved (from stored proposal data)
		fn cleanup_expired_proposals_for_signer(
			multisig_address: &T::AccountId,
			signer: &T::AccountId,
		) -> (u32, u32, u32, BalanceOf<T>) {
			let current_block = frame_system::Pallet::<T>::block_number();
			let mut total_iterated = 0u32;
			let mut total_call_bytes = 0u32;
			let mut total_deposits = BalanceOf::<T>::zero();

			// Collect expired proposals to remove
			// IMPORTANT: We count ALL proposals during iteration (for weight calculation)
			let expired_proposals: Vec<(u32, BalanceOf<T>)> =
				Proposals::<T>::iter_prefix(multisig_address)
					.filter_map(|(proposal_id, proposal)| {
						total_iterated += 1; // Count every proposal we iterate through
						total_call_bytes += proposal.call.len() as u32;

						// Only signer's expired proposals (Active or Approved)
						if proposal.proposer == *signer &&
							(proposal.status == ProposalStatus::Active ||
								proposal.status == ProposalStatus::Approved) &&
							current_block > proposal.expiry
						{
							Some((proposal_id, proposal.deposit))
						} else {
							None
						}
					})
					.collect();

			let cleaned = expired_proposals.len() as u32;

			// Remove proposals and emit events
			for (proposal_id, deposit) in expired_proposals {
				total_deposits = total_deposits.saturating_add(deposit);

				Self::remove_proposal_and_return_deposit(
					multisig_address,
					proposal_id,
					signer,
					deposit,
				);

				Self::deposit_event(Event::ProposalRemoved {
					multisig_address: multisig_address.clone(),
					proposal_id,
					proposer: signer.clone(),
					removed_by: signer.clone(),
				});
			}

			(cleaned, total_iterated, total_call_bytes, total_deposits)
		}

		/// Remove a proposal from storage and return deposit to proposer
		/// Used for cleanup operations
		fn remove_proposal_and_return_deposit(
			multisig_address: &T::AccountId,
			proposal_id: u32,
			proposer: &T::AccountId,
			deposit: BalanceOf<T>,
		) {
			// Remove from storage
			Proposals::<T>::remove(multisig_address, proposal_id);

			// Decrement per-signer proposal count (active_proposals is derived from this)
			Multisigs::<T>::mutate(multisig_address, |maybe_data| {
				if let Some(ref mut data) = maybe_data {
					if let Some(count) = data.proposals_per_signer.get_mut(proposer) {
						*count = count.saturating_sub(1);
						// Remove entry if count reaches 0 to save storage
						if *count == 0 {
							data.proposals_per_signer.remove(proposer);
						}
					}
				}
			});

			// Return deposit to proposer
			T::Currency::unreserve(proposer, deposit);
		}
	}
}
