// This is free and unencumbered software released into the public domain.
//
// Anyone is free to copy, modify, publish, use, compile, sell, or
// distribute this software, either in source code form or as a compiled
// binary, for any purpose, commercial or non-commercial, and by any
// means.
//
// In jurisdictions that recognize copyright laws, the author or authors
// of this software dedicate any and all copyright interest in the
// software to the public domain. We make this dedication for the benefit
// of the public at large and to the detriment of our heirs and
// successors. We intend this dedication to be an overt act of
// relinquishment in perpetuity of all present and future rights to this
// software under copyright law.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
// EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
// MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.
// IN NO EVENT SHALL THE AUTHORS BE LIABLE FOR ANY CLAIM, DAMAGES OR
// OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE,
// ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR
// OTHER DEALINGS IN THE SOFTWARE.
//
// For more information, please refer to <http://unlicense.org>

// Substrate and Polkadot dependencies
use crate::{
	governance::{
		definitions::{
			EnsureRootRemoveKeepsMemberFloor, GlobalMaxMembers, MinRankOfClassConverter,
			PreimageDeposit, RootOrMemberForTechReferendaOrigin, TechCollectiveTracksInfo,
		},
		origins::FastUpgrade,
	},
	pallet_custom_origins, MILLI_UNIT,
};
use alloc::vec::Vec;
use frame_support::{
	derive_impl, parameter_types,
	traits::{
		ConstU128, ConstU16, ConstU32, ConstU64, ConstU8, EitherOfDiverse, EnsureOrigin, Get,
		NeverEnsureOrigin, VariantCountOf,
	},
	weights::{
		constants::{ParityDbWeight, WEIGHT_REF_TIME_PER_SECOND},
		Weight, WeightToFeeCoefficient, WeightToFeeCoefficients, WeightToFeePolynomial,
	},
	PalletId,
};
use frame_system::{
	limits::{BlockLength, BlockWeights},
	EnsureRoot, EnsureRootWithSuccess,
};
use pallet_ranked_collective::Linear;
use pallet_transaction_payment::{ConstFeeMultiplier, Multiplier};
use smallvec::smallvec;

use qp_scheduler::BlockNumberOrTimestamp;
use sp_runtime::{
	traits::{BlakeTwo256, One},
	AccountId32, MultiAddress, Perbill, Permill,
};
use sp_version::RuntimeVersion;

// Local module imports
use super::{
	scale_fee, AccountId, AssetId, Balance, Balances, Block, BlockNumber, Hash,
	MultiBlockMigrations, Nonce, OriginCaller, PalletInfo, Preimage, Runtime, RuntimeCall,
	RuntimeEvent, RuntimeFreezeReason, RuntimeHoldReason, RuntimeOrigin, RuntimeTask, Scheduler,
	System, Timestamp, Vesting, Wormhole, ZkTree, DAYS, EXISTENTIAL_DEPOSIT, FEE_SCALE_DEN,
	FEE_SCALE_NUM, MAX_SUPPLY, TARGET_BLOCK_TIME_MS, UNIT, VERSION,
};
use sp_core::U512;

const NORMAL_DISPATCH_RATIO: Perbill = Perbill::from_percent(75);

parameter_types! {
	pub const BlockHashCount: BlockNumber = 4096;
	pub const Version: RuntimeVersion = VERSION;

	/// Block weight limits for the runtime.
	///
	/// - `ref_time`: 6 seconds of compute (with 12 second block time, this leaves headroom)
	/// - `proof_size`: Set to u64::MAX (uncapped) - this is intentional for a solo PoW chain
	///   where stateless validation and PoV limits don't apply.
	///
	/// See "Proof Size Design Rationale" in the Transaction Fee Structure section below
	/// for detailed explanation of why proof_size is uncapped and when to revisit this.
	pub RuntimeBlockWeights: BlockWeights = BlockWeights::with_sensible_defaults(
		Weight::from_parts(6u64 * WEIGHT_REF_TIME_PER_SECOND, u64::MAX),
		NORMAL_DISPATCH_RATIO,
	);
	/// Maximum block length (5 MB).
	///
	/// Estimated network transfer times:
	/// - Download: 100 Mbps link ~600ms, 1 Gbps link ~200ms
	/// - Upload: 10 Mbps link ~4.1s, 100 Mbps link ~500ms
	pub RuntimeBlockLength: BlockLength = BlockLength::max_with_normal_ratio(5 * 1024 * 1024, NORMAL_DISPATCH_RATIO);
	pub const SS58Prefix: u8 = 189;
}

/// The default types are being injected by [`derive_impl`](`frame_support::derive_impl`) from
/// [`SoloChainDefaultConfig`](`struct@frame_system::config_preludes::SolochainDefaultConfig`),
/// but overridden as needed.
#[derive_impl(frame_system::config_preludes::SolochainDefaultConfig)]
impl frame_system::Config for Runtime {
	/// The block type for the runtime.
	type Block = Block;
	/// Block & extrinsics weights: base values and limits.
	type BlockWeights = RuntimeBlockWeights;
	/// The maximum length of a block (in bytes).
	type BlockLength = RuntimeBlockLength;
	/// The identifier used to distinguish between accounts.
	type AccountId = AccountId;

	type Lookup = sp_runtime::traits::AccountIdLookup<Self::AccountId, ()>;
	/// The type for storing how many extrinsics an account has signed.
	type Nonce = Nonce;
	/// The type for hashing blocks and tries.
	type Hash = Hash;
	/// The hashing algorithm used for state trie and extrinsics root.
	/// This matches the `StateHash` parameter in qp_header::Header.
	type Hashing = BlakeTwo256;
	/// Maximum number of block number to block hash mappings to keep (oldest pruned first).
	type BlockHashCount = BlockHashCount;
	/// The weight of database operations that the runtime can invoke.
	///
	/// Priced for ParityDb, the node's default backend. A node still on RocksDB imports
	/// DB-heavy blocks slower than their weight claims and should migrate (see README,
	/// "Database Backend").
	type DbWeight = ParityDbWeight;
	/// Version of the runtime.
	type Version = Version;
	/// The data to be stored in an account.
	type AccountData = pallet_balances::AccountData<Balance>;
	/// This is used as an identifier of the chain. 42 is the generic substrate prefix.
	type SS58Prefix = SS58Prefix;
	type MaxConsumers = ConstU32<16>;
	/// `authorize_upgrade` accepts Root (the normal tech-referenda track) or the
	/// fast-upgrade track's `FastUpgrade` origin. `set_code` and
	/// `authorize_upgrade_without_checks` remain Root-only.
	type AuthorizeUpgradeOrigin = EitherOfDiverse<EnsureRoot<AccountId>, FastUpgrade>;
	/// Drives multi-block migrations: `Executive` steps it from `on_initialize` / `on_poll`
	/// and withholds non-inherent extrinsics while one is ongoing; `set_code` is refused
	/// until it finishes.
	type MultiBlockMigrator = MultiBlockMigrations;
}

impl pallet_custom_origins::Config for Runtime {}

parameter_types! {
	/// Weight a multi-block migration step gets even in a block that is otherwise full, so a
	/// migration always progresses. Next to the scheduler's 80% it leaves 10% of the block to
	/// the other hooks and the inherents.
	pub MbmReservedWeight: Weight = Perbill::from_percent(10) * RuntimeBlockWeights::get().max_block;
	/// Weight budget for a multi-block migration step: what the hooks and inherents that ran
	/// before it left of the block, at most 80% of it and at least [`MbmReservedWeight`].
	pub MbmServiceWeight: Weight = RuntimeBlockWeights::get()
		.max_block
		.saturating_sub(System::block_weight().total())
		.min(Perbill::from_percent(80) * RuntimeBlockWeights::get().max_block)
		.max(MbmReservedWeight::get());
}

impl pallet_migrations::Config for Runtime {
	type RuntimeEvent = RuntimeEvent;
	/// Multi-block migrations to run on upgrade. Append in release PRs; remove once the
	/// `Cursor` is `None` again on-chain (`Historic` keeps completed ones from re-running).
	///
	/// `pallet-reversible-transfers` v0 -> v1: record when the transfers already pending become
	/// executable.
	#[cfg(not(feature = "runtime-benchmarks"))]
	type Migrations = pallet_reversible_transfers::migrations::v1::RecordExecutableFrom<Runtime>;
	// Benchmarks need mocked migrations to guarantee that they succeed.
	#[cfg(feature = "runtime-benchmarks")]
	type Migrations = pallet_migrations::mock_helpers::MockedMigrations;
	type CursorMaxLen = ConstU32<65_536>;
	type IdentifierMaxLen = ConstU32<256>;
	type MigrationStatusHandler = ();
	type FailedMigrationHandler = frame_support::migrations::FreezeChainOnFailedMigration;
	type MaxServiceWeight = MbmServiceWeight;
	type WeightInfo = pallet_migrations::weights::SubstrateWeight<Runtime>;
}

parameter_types! {
	pub const MiningUnit: Balance = UNIT;
}

impl pallet_mining_rewards::Config for Runtime {
	type Currency = Balances;
	type AssetId = AssetId;
	type ProofRecorder = Wormhole;
	type WeightInfo = pallet_mining_rewards::weights::SubstrateWeight<Runtime>;
	type MaxSupply = ConstU128<{ MAX_SUPPLY }>;
	type EmissionDivisor = ConstU128<50_000_000>;
	type MintingAccount = MintingAccount;
	type Unit = MiningUnit;
}

parameter_types! {
	/// Target block time ms
	pub const TargetBlockTime: u64 = TARGET_BLOCK_TIME_MS;
	pub const TimestampBucketSize: u64 = 2 * TARGET_BLOCK_TIME_MS; // Nyquist frequency
	/// Initial mining difficulty
	pub const QPoWInitialDifficulty: U512 = U512([99_999_999_999, 0, 0, 0, 0, 0, 0, 0]);
}

impl pallet_qpow::Config for Runtime {
	type InitialDifficulty = QPoWInitialDifficulty;
	type TargetBlockTime = TargetBlockTime;
	type MaxReorgDepth = ConstU32<100>;
	type WeightInfo = pallet_qpow::weights::SubstrateWeight<Runtime>;
}

parameter_types! {
	/// Canonical minting account for native token operations (mining rewards, wormhole exits).
	/// Used as the `from` address in TransferProofs when native tokens are minted.
	/// This is a well-known sentinel address, not a real account.
	pub const MintingAccount: AccountId = AccountId::new([1u8; 32]);
}

type Moment = u64;

parameter_types! {
	pub const MinimumPeriod: u64 = 100;
}

impl pallet_timestamp::Config for Runtime {
	/// A timestamp: milliseconds since the unix epoch.
	type Moment = Moment;
	type OnTimestampSet = Vesting;
	type MinimumPeriod = MinimumPeriod;
	type WeightInfo = pallet_timestamp::weights::SubstrateWeight<Runtime>;
}

parameter_types! {
	pub const ExistentialDeposit: Balance = EXISTENTIAL_DEPOSIT;
}

impl pallet_balances::Config for Runtime {
	type RuntimeEvent = RuntimeEvent;
	type RuntimeHoldReason = RuntimeHoldReason;
	type RuntimeFreezeReason = RuntimeFreezeReason;
	type WeightInfo = pallet_balances::weights::SubstrateWeight<Runtime>;
	/// The type for recording an account's balance.
	type Balance = Balance;
	type DustRemoval = ();
	type ExistentialDeposit = ExistentialDeposit;
	type AccountStore = System;
	type ReserveIdentifier = [u8; 8];
	type FreezeIdentifier = RuntimeFreezeReason;
	type MaxLocks = ConstU32<50>;
	type MaxReserves = ();
	type MaxFreezes = VariantCountOf<RuntimeFreezeReason>;
	type DoneSlashHandler = ();
}

impl pallet_preimage::Config for Runtime {
	type WeightInfo = pallet_preimage::weights::SubstrateWeight<Runtime>;
	type RuntimeEvent = RuntimeEvent;
	type Currency = Balances;
	type ManagerOrigin = EnsureRoot<AccountId>;
	type Consideration = PreimageDeposit;
}

parameter_types! {
	// Maximum number of referenda queued for deciding on a single track (`MaxQueued`).
	pub const ReferendumMaxProposals: u32 = 100;
	// Global cap on `Ongoing` referenda, enforced at submission. `MaxQueued` only bounds the
	// per-track deciding queue: without this cap, submissions that never receive a decision
	// deposit would accumulate without limit until the 45-day undeciding timeout, each one
	// consuming referendum storage and a scheduler agenda slot for its timeout alarm. Must be
	// at least `MaxQueued` + total `max_deciding` + 1 (checked by the pallet's
	// `integrity_test`; benchmarks fill a track's queue and deciding slots completely).
	pub const MaxActiveReferenda: u32 = 128;
	// Per-account bound on ongoing referenda. `MaxActiveReferenda` is a shared resource and
	// `SubmitOrigin` is members-only, so without this cap a single member could fill all
	// 128 slots with refundable-deposit referenda and freeze the chain's only governance
	// lane — including the referendum needed to remove them — for the 45-day
	// `UndecidingTimeout`, renewably. With at most `MaxMemberCount` (13) members at 8 slots
	// each (104 < 128), the global bound is unreachable even if every member colludes, and
	// 8 concurrent proposals per member is ample headroom for real use.
	pub const MaxActiveReferendaPerAccount: u32 = 8;
	// Max encoded length of a Lookup proposal. `submit` requests the preimage so `unnote`
	// cannot delete it before enactment — which also lets the noter reclaim the preimage
	// deposit while the bytes stay pinned. Cap the blob so that (a) `MaxActive` × size
	// cannot approach hundreds of MiB of deposit-free state, and (b) the preimage deposit
	// for a max-sized blob (0.1 UNIT + 0.0001 UNIT/byte ≈ 0.51 UNIT) stays under the
	// 1 UNIT submission deposit, so the held bytes remain collateralized even after
	// `unnote`. 4 KiB is ample for any tech-collective call (a runtime-upgrade
	// authorization is a few dozen bytes); together with the decision deposit it keeps a
	// tech referendum affordable from the 3 UNIT mainnet genesis seed.
	pub const MaxReferendaProposalSize: u32 = 4 * 1024;
	// Submission deposit for referenda
	pub const ReferendumSubmissionDeposit: Balance = scale_fee(UNIT);
	// Undeciding timeout (45 days): a submitted referendum that is NOT in the track queue —
	// e.g. one that never received a decision deposit — is rejected as TimedOut after this
	// long. Referenda that ARE queued for deciding are exempt: the timeout check
	// (pallets/referenda/src/lib.rs, `service_referendum`) is gated on `!status.in_queue`,
	// so a queued referendum that simply never gets a free deciding slot is NOT timed out.
	pub const UndecidingTimeout: BlockNumber = 45 * DAYS;
	pub const AlarmInterval: BlockNumber = 1;
}

parameter_types! {
	pub const MinRankOfClassDelta: u16 = 0;
	pub const MaxMemberCount: u32 = 13;
}
impl pallet_ranked_collective::Config for Runtime {
	type WeightInfo = pallet_ranked_collective::weights::SubstrateWeight<Runtime>;
	type RuntimeEvent = RuntimeEvent;
	// #91267: membership changes go through Root only (i.e. a passed TechReferenda vote), so no
	// single member can unilaterally add/remove others or stuff the collective. Root operates at
	// rank 0, matching the flat collective. Removals are additionally gated on the
	// MIN_TECH_COLLECTIVE_MEMBERS floor: shrinking below it would collapse the tech-referenda
	// vote thresholds or (at zero members) deadlock the lane entirely.
	type AddOrigin = EnsureRootWithSuccess<AccountId, ConstU16<0>>;
	type RemoveOrigin = EnsureRootRemoveKeepsMemberFloor;
	type PromoteOrigin = NeverEnsureOrigin<u16>;
	type DemoteOrigin = NeverEnsureOrigin<u16>;
	type ExchangeOrigin = NeverEnsureOrigin<u16>;
	type Polls = pallet_referenda::Pallet<Runtime, TechReferendaInstance>;
	type MinRankOfClass = MinRankOfClassConverter<MinRankOfClassDelta>;
	type MemberSwappedHandler = ();
	type VoteWeight = Linear;
	type MaxMemberCount = GlobalMaxMembers<MaxMemberCount>;

	#[cfg(feature = "runtime-benchmarks")]
	type BenchmarkSetup = ();
}

pub type TechReferendaInstance = pallet_referenda::Instance1;

impl pallet_referenda::Config<TechReferendaInstance> for Runtime {
	/// The type of call dispatched by referenda upon approval and execution.
	type RuntimeCall = RuntimeCall;
	type RuntimeEvent = RuntimeEvent;
	/// Provides weights for the pallet operations to properly charge transaction fees.
	type WeightInfo = pallet_referenda::weights::SubstrateWeight<Runtime>;
	/// The scheduler pallet used to delay execution of successful referenda.
	type Scheduler = Scheduler;
	/// The currency mechanism used for handling deposits and voting.
	type Currency = Balances;
	/// The origin allowed to submit referenda - in this case any signed account.
	type SubmitOrigin = RootOrMemberForTechReferendaOrigin;
	/// The privileged origin allowed to cancel an ongoing referendum - only root can do this.
	type CancelOrigin = EnsureRoot<AccountId>;
	/// The privileged origin allowed to kill a referendum that's not passing - only root can do
	/// this.
	type KillOrigin = EnsureRoot<AccountId>;
	/// Destination for slashed deposits when a referendum is cancelled or killed.
	/// Leaving () here, will burn all slashed deposits. It's possible to use here the same idea
	/// as we have for TransactionFees (OnUnbalanced) - with this it should be possible to
	/// do something more sophisticated with this.
	type Slash = (); // Will discard any slashed deposits
	/// The voting mechanism used to collect votes and determine how they're counted.
	/// Connected to the conviction voting pallet to allow conviction-weighted votes.
	type Votes = pallet_ranked_collective::Votes;
	/// The method to tally votes and determine referendum outcome.
	/// Uses conviction voting's tally system with a maximum turnout threshold.
	type Tally = pallet_ranked_collective::TallyOf<Runtime>;
	/// The deposit required to submit a referendum proposal.
	type SubmissionDeposit = ReferendumSubmissionDeposit;
	/// Maximum number of referenda that can be queued for deciding on the track.
	type MaxQueued = ReferendumMaxProposals;
	/// Global admission bound on `Ongoing` referenda, enforced in `submit`.
	type MaxActive = MaxActiveReferenda;
	/// Per-submitter admission bound, so no member coalition can exhaust `MaxActive`.
	type MaxActivePerAccount = MaxActiveReferendaPerAccount;
	/// Max Lookup proposal size; keeps requested-but-unnoted preimages collateralized.
	type MaxProposalSize = MaxReferendaProposalSize;
	/// Time period after which an undecided referendum will be automatically rejected.
	type UndecidingTimeout = UndecidingTimeout;
	/// The frequency at which the pallet checks for expired or ready-to-timeout referenda.
	type AlarmInterval = AlarmInterval;
	/// Defines the different referendum tracks (categories with distinct parameters).
	type Tracks = TechCollectiveTracksInfo;
	/// The pallet used to store preimages (detailed proposal content) for referenda.
	type Preimages = Preimage;
	/// Blocknumber provider
	type BlockNumberProvider = System;
}

parameter_types! {
	// Maximum weight for scheduled calls (80% of the block's maximum weight)
	pub MaximumSchedulerWeight: Weight = Perbill::from_percent(80) * RuntimeBlockWeights::get().max_block;
	// Maximum number of scheduled calls per block
	pub const MaxScheduledPerBlock: u32 = 50;
}

impl pallet_scheduler::Config for Runtime {
	type RuntimeOrigin = RuntimeOrigin;
	type PalletsOrigin = OriginCaller;
	type RuntimeCall = RuntimeCall;
	type MaximumWeight = MaximumSchedulerWeight;
	type ScheduleOrigin = EnsureRoot<AccountId>;
	type MaxScheduledPerBlock = MaxScheduledPerBlock;
	type WeightInfo = pallet_scheduler::weights::SubstrateWeight<Runtime>;
	type OriginPrivilegeCmp = frame_support::traits::EqualPrivilegeOnly;
	type Preimages = Preimage;
	type TimeProvider = Timestamp;
	type Moment = u64;
	type TimestampBucketSize = TimestampBucketSize;
	type Postponed = pallet_reversible_transfers::ExecutionTooEarly<Runtime>;
}

// ============================================================================
// Transaction Fee Structure
// ============================================================================
//
// This is a solo Proof of Work chain (not a parachain), so Proof of Validity (PoV)
// size limits do not apply - we don't submit proofs to any relay chain.
//
// Fee Structure:
// - **Compute (ref_time):** 1 balance unit per unit of ref_time
//   - 1 second of compute ≈ 1 UNIT (since WEIGHT_REF_TIME_PER_SECOND = 10^12)
//   - Uses `ScaledIdentityFee`: direct 1:1 mapping × `FEE_SCALE`
//
// - **Extrinsic Length:** 1 UNIT per megabyte (LENGTH_FEE_MULTIPLIER = 10^6)
//   - This brings storage/bandwidth costs in line with compute costs
//   - A 5 MB block (max size) costs ~5 UNIT in length fees
//   - A typical 500-byte transfer costs ~0.0005 UNIT in length fees
//   - Uses `LengthToFeeMultiplier` with 10^6 coefficient
//
// - **Proof Size:** Not enforced or charged
//   - Block weight limit uses u64::MAX for proof_size component
//   - WeightToFee only considers ref_time, not proof_size
//
// Fee Destination:
// - 100% of transaction fees go to the block miner
// - Block rewards go 100% to the miner (quantized to the wormhole leaf quantum; any sub-quantum
//   remainder stays in CollectedFees for the next miner)
//
// Spam Prevention:
// - Existential deposit: 0.001 UNIT
// - Various pallet-specific deposits (multisig, governance, etc.)
// - Miners can reject transactions below their minimum fee threshold
//
// ============================================================================
// Proof Size Design Rationale
// ============================================================================
//
// **Why proof_size is set to u64::MAX and not priced:**
//
// In Substrate's two-dimensional weight system, `proof_size` represents the amount of
// state witness data required for stateless validation. This is critical for parachains
// where validators must re-execute blocks using only the PoV (Proof of Validity) blob,
// which has strict size limits imposed by the relay chain.
//
// For this solo PoW chain, proof_size constraints are intentionally disabled because:
//
// 1. **No relay chain constraints:** Unlike parachains, solo chains have no external entity
//    imposing PoV size limits. Validators have full state access.
//
// 2. **Full nodes validate blocks:** All validators maintain complete state, so they don't need
//    witnesses to re-execute transactions.
//
// 3. **ref_time provides sufficient protection:** Compute-bound benchmarking (ref_time) naturally
//    correlates with state access patterns. Heavy state reads/writes increase ref_time, providing
//    indirect protection against state-heavy transactions.
//
// 4. **Block length limits storage abuse:** The 5 MB block size limit caps the amount of data that
//    can be included per block, preventing bandwidth-based attacks.
//
// **When to revisit this decision:**
//
// This design should be reconsidered if the chain adopts features where proof/witness
// size becomes a meaningful resource constraint:
//
// - **Light client support:** Light clients verify blocks using state proofs. Large witnesses
//   increase sync times and bandwidth requirements for light clients.
//
// - **Cross-chain bridges:** Bridge protocols often require merkle proofs of state. Unbounded proof
//   sizes could make bridge operations expensive or impractical.
//
// - **Stateless validation:** If the chain moves toward stateless block validation (validators
//   don't keep full state), witness size becomes a critical resource.
//
// - **ZK proof generation:** If state proofs are used as inputs to ZK circuits, proof size directly
//   impacts prover time and memory requirements.
//
// To enable proof_size enforcement in the future:
// 1. Set a concrete proof_size limit in RuntimeBlockWeights (instead of u64::MAX)
// 2. Update WeightToFee to price both ref_time and proof_size dimensions
// 3. Ensure all pallet benchmarks accurately measure proof_size

/// Multiplier for converting extrinsic length (bytes) to fee.
/// At 10^6, this means 1 MB of data costs approximately 1 UNIT in fees,
/// bringing storage costs roughly in line with compute costs.
pub const LENGTH_FEE_MULTIPLIER: Balance = 1_000_000;

/// Converts extrinsic length to fee with a multiplier.
///
/// This implementation applies [`LENGTH_FEE_MULTIPLIER`] to the extrinsic length,
/// making 1 MB of extrinsic data cost approximately 1 UNIT in fees.
///
/// Fee comparison at different transaction sizes:
/// - 500 bytes (simple transfer): ~0.0005 UNIT
/// - 10 KB (complex call): ~0.01 UNIT
/// - 100 KB (batch operation): ~0.1 UNIT
/// - 1 MB (large payload): ~1 UNIT
/// - 5 MB (full block): ~5 UNIT
pub struct LengthToFeeMultiplier;

impl WeightToFeePolynomial for LengthToFeeMultiplier {
	type Balance = Balance;

	fn polynomial() -> WeightToFeeCoefficients<Self::Balance> {
		smallvec![fee_scaled_coeff(LENGTH_FEE_MULTIPLIER)]
	}
}

/// Degree-1 coefficient of `base × FEE_SCALE`, split into integer and fractional
/// parts so fractional scales (`FEE_SCALE_DEN > 1`) keep precision.
// modulo_one/identity_op fire only while FEE_SCALE is 1/1, where `% DEN` and
// `/ DEN` constant-fold to no-ops; the split is load-bearing for any other DEN.
#[allow(clippy::modulo_one, clippy::identity_op)]
fn fee_scaled_coeff(base: Balance) -> WeightToFeeCoefficient<Balance> {
	let num = base * FEE_SCALE_NUM;
	WeightToFeeCoefficient {
		degree: 1,
		negative: false,
		coeff_integer: num / FEE_SCALE_DEN,
		coeff_frac: Perbill::from_rational(num % FEE_SCALE_DEN, FEE_SCALE_DEN),
	}
}

/// `IdentityFee` (1 planck per ps of ref_time) scaled by `FEE_SCALE`. Applied by
/// `pallet_transaction_payment` to both the base fee and the weight fee, so the
/// dial moves them together.
pub struct ScaledIdentityFee;

impl WeightToFeePolynomial for ScaledIdentityFee {
	type Balance = Balance;

	fn polynomial() -> WeightToFeeCoefficients<Self::Balance> {
		smallvec![fee_scaled_coeff(1)]
	}
}

parameter_types! {
	pub FeeMultiplier: Multiplier = Multiplier::one();
}

impl pallet_transaction_payment::Config for Runtime {
	type RuntimeEvent = RuntimeEvent;
	// Wraps `FungibleAdapter<Balances, TransactionFeesCollector>` and rejects
	// any non-zero tip from a high-security signer. Enforced here rather than
	// in the extension tuple so no `TxExtension` refactor can silently reopen
	// the tip channel.
	type OnChargeTransaction = crate::transaction_extensions::HighSecurityFungibleAdapter;
	/// Converts compute weight (ref_time) to fee. Identity (1:1) mapping scaled
	/// by `FEE_SCALE`, so 1 second of compute costs approximately `FEE_SCALE` UNIT.
	type WeightToFee = ScaledIdentityFee;
	/// Converts extrinsic length to fee. Uses 10^6 multiplier so 1 MB costs ~1 UNIT,
	/// bringing storage/bandwidth costs in line with compute costs.
	type LengthToFee = LengthToFeeMultiplier;
	type FeeMultiplierUpdate = ConstFeeMultiplier<FeeMultiplier>;
	type OperationalFeeMultiplier = ConstU8<5>;
	// Keep ordinary payment priority strictly below `HIGH_SECURITY_GUARDIAN_PRIORITY`
	// so even a MAX_SUPPLY tip cannot enter the guardian intervention band.
	type MaxPriority = ConstU64<{ crate::transaction_extensions::MAX_PAYMENT_PRIORITY }>;
	// Stock weights plus the two `HighSecurityAccounts` reads from the tip
	// policy and the `CollectedFees` read/write from `TransactionFeesCollector`.
	type WeightInfo = crate::transaction_extensions::PaymentWeightsWithTipPolicy;
}

impl pallet_utility::Config for Runtime {
	type RuntimeCall = RuntimeCall;
	type RuntimeEvent = RuntimeEvent;
	type WeightInfo = pallet_utility::weights::SubstrateWeight<Runtime>;
	type HighSecurity = HighSecurityConfig;
}

parameter_types! {
	pub const ReversibleTransfersPalletIdValue: PalletId = PalletId(*b"rtpallet");
	pub const DefaultDelay: BlockNumberOrTimestamp<BlockNumber, Moment> = BlockNumberOrTimestamp::BlockNumber(DAYS);
	/// Wide enough that the block a guardian loses to a runtime upgrade, which leaves no room
	/// for a `cancel`, is a small part of the delay.
	pub const MinDelayPeriodBlocks: BlockNumber = 100;
	pub const MinDelayPeriodMoment: Moment = MinDelayPeriodBlocks::get() as Moment * TARGET_BLOCK_TIME_MS;
	pub const MaxPendingPerAccount: u32 = 16;
	/// Maximum leaf calls in a high-security `batch_all`. Deliberately its own
	/// constant rather than reusing `MaxPendingPerAccount`: a future bump of
	/// pending-transfer capacity must not silently widen the maximum fee
	/// surface of a single high-security extrinsic.
	pub const MaxHighSecurityBatchLen: u32 = 16;
	/// Rolling 24h cap on signed extrinsics from a high-security account.
	pub const MaxHighSecurityTxsPerWindow: u32 = 16;
	pub const HighSecurityTxWindowBlocks: BlockNumber = DAYS;
	/// Volume fee for reversed transactions from high-security accounts only (1% fee is burned)
	pub const HighSecurityVolumeFee: Permill = Permill::from_percent(1);
}

/// Max encoded bytes of a high-security signer's extrinsic; larger ones are rejected
/// before any fee is withdrawn, capping the length fee.
///
/// The largest legitimate one is a flat `batch_all` of [`MaxHighSecurityBatchLen`]
/// `schedule_transfer`s signed with SLH-DSA-SHA2-256s (~29.9 KiB sig+pubkey + ~0.8 KiB
/// call ≈ 30.8 KiB). 32 KiB leaves headroom; revisit if that ceiling grows.
pub const MAX_HIGH_SECURITY_EXTRINSIC_LEN: u32 = 32 * 1024;

/// Max zero-tip inclusion fee of a high-security signer's extrinsic; costlier
/// ones are rejected before any fee is withdrawn.
///
/// Unlike the per-call shape rules (Id-only dest, flat batch, arity, the
/// length cap above), this bounds the fee itself, so a future whitelisted
/// call with an unforeseen length or weight surface cannot reopen the
/// fee-drain channel. Measured at the current `FEE_SCALE` (see
/// `high_security_fee_ceiling_admits_worst_case_legitimate_extrinsics`), the
/// costliest legitimate leaf call is `recover_funds` at ~4.5e9 planck (65
/// statically charged wormhole leaf reservations: 17 credits plus the
/// supply-bounded split surplus, mostly refunded post-dispatch), then `cancel`
/// at ~3.3e9 (49 reservations); the ceiling of 1e11 gives them 22x+ headroom.
/// A full 16-leaf `batch_all` of `recover_funds` is ~6.2e10 and of `cancel`
/// ~4.2e10: admitted, with 1.6x and 2.4x headroom. The ceiling caps the
/// worst-case drain at `MaxHighSecurityTxsPerWindow` × this per rolling day.
/// Deterministic: `FeeMultiplierUpdate` is a constant one. Scaled by
/// `FEE_SCALE` in lockstep with the fees it bounds, so the headroom is
/// scale-invariant.
pub const MAX_HIGH_SECURITY_INCLUSION_FEE: Balance = scale_fee(UNIT);

impl pallet_reversible_transfers::Config for Runtime {
	type AssetId = AssetId;
	type SchedulerOrigin = OriginCaller;
	type Scheduler = Scheduler;
	type BlockNumberProvider = System;
	type DefaultDelay = DefaultDelay;
	type MinDelayPeriodBlocks = MinDelayPeriodBlocks;
	type MinDelayPeriodMoment = MinDelayPeriodMoment;
	type PalletId = ReversibleTransfersPalletIdValue;
	type Preimages = Preimage;
	type WeightInfo = pallet_reversible_transfers::weights::SubstrateWeight<Runtime>;
	type RuntimeHoldReason = RuntimeHoldReason;
	type Moment = Moment;
	type TimeProvider = Timestamp;
	type MaxPendingPerAccount = MaxPendingPerAccount;
	type MaxHighSecurityTxsPerWindow = MaxHighSecurityTxsPerWindow;
	type HighSecurityTxWindowBlocks = HighSecurityTxWindowBlocks;
	type VolumeFee = HighSecurityVolumeFee;
	type ProofRecorder = Wormhole;
}

parameter_types! {
	pub const TreasuryPalletId: PalletId = PalletId(*b"py/trsry");
}

impl pallet_treasury::Config for Runtime {
	type WeightInfo = pallet_treasury::weights::SubstrateWeight<Runtime>;
}

parameter_types! {
	pub const VestingPalletId: PalletId = PalletId(*b"qvesting");
	/// Vesting payouts are rounded down to multiples of the wormhole leaf quantum
	/// (`SCALE_DOWN_FACTOR`): a sub-quantum transfer would be committed as a
	/// zero-value leaf, stranding funds paid to keyless beneficiaries.
	pub const VestingPayoutQuantum: Balance = pallet_wormhole::SCALE_DOWN_FACTOR;
}

/// The quantum above is anchored to the wormhole pallet's constant, but the value that
/// actually decides whether a leaf is non-zero is the ZK tree's. They are the same
/// number today; if they ever diverge, sub-quantum payouts would round to zero-value
/// leaves and strand funds on keyless beneficiaries.
const _: () = assert!(
	pallet_wormhole::SCALE_DOWN_FACTOR == pallet_zk_tree::tree::AMOUNT_SCALE_DOWN_FACTOR,
	"vesting payout quantum must match the ZK tree's leaf amount scale factor"
);

/// A ZK leaf commits its amount as a `u32` and is capped at
/// `pallet_zk_tree::tree::LEAF_AMOUNT_CAP`; the wormhole records a larger credit as
/// several leaves, at most `MAX_LEAVES_PER_CREDIT`. Nothing in the runtime bounds a
/// single credit below the cap — total issuance does: no credit can exceed the maximum
/// supply, so the supply must fit the leaf bound or a large credit would be clamped
/// into chunks above the cap, each committing a saturated (partly unexitable) amount.
const _: () = assert!(
	MAX_SUPPLY <=
		(pallet_zk_tree::tree::MAX_LEAVES_PER_CREDIT as Balance) *
			pallet_zk_tree::tree::LEAF_AMOUNT_CAP,
	"a single credit could exceed the ZK tree's leaves-per-credit bound"
);

/// The configured treasury account as an `Option` — unlike
/// `pallet_treasury::Pallet::account_id()`, this never panics on a chain whose
/// genesis omitted the treasury; vesting admin calls fail with an explicit error instead.
pub struct TreasuryAccountOption;
impl Get<Option<AccountId>> for TreasuryAccountOption {
	fn get() -> Option<AccountId> {
		pallet_treasury::Pallet::<Runtime>::treasury_account()
	}
}

/// `Signed(who)` where `who` is the configured treasury account.
///
/// The treasury is a multisig in real deployments; the multisig pallet dispatches
/// approved proposals as `RawOrigin::Signed(multisig_address)`, so a plain
/// signed-origin check covers it.
pub struct EnsureTreasury;
impl EnsureOrigin<RuntimeOrigin> for EnsureTreasury {
	type Success = AccountId;
	fn try_origin(o: RuntimeOrigin) -> Result<Self::Success, RuntimeOrigin> {
		match (o.clone().into(), pallet_treasury::Pallet::<Runtime>::treasury_account()) {
			(Ok(frame_system::RawOrigin::Signed(who)), Some(treasury)) if who == treasury =>
				Ok(who),
			_ => Err(o),
		}
	}
	#[cfg(feature = "runtime-benchmarks")]
	fn try_successful_origin() -> Result<RuntimeOrigin, ()> {
		pallet_treasury::Pallet::<Runtime>::treasury_account()
			.map(RuntimeOrigin::signed)
			.ok_or(())
	}
}

impl pallet_vesting::Config for Runtime {
	type Currency = Balances;
	type TimeProvider = Timestamp;
	type PalletId = VestingPalletId;
	type AdminOrigin = EitherOfDiverse<EnsureRoot<AccountId>, EnsureTreasury>;
	type TreasuryAccount = TreasuryAccountOption;
	type AssetId = AssetId;
	// The pallet records every transfer itself so Root calls enacted by the scheduler
	// (invisible to the event-scanning extension) still create ZK-tree leaves; the
	// extension skips pot-touching events to avoid double-recording signed paths.
	type ProofRecorder = Wormhole;
	type PayoutQuantum = VestingPayoutQuantum;
	type WeightInfo = pallet_vesting::weights::SubstrateWeight<Runtime>;
}

// Multisig configuration
parameter_types! {
	pub const MultisigPalletId: PalletId = PalletId(*b"py/mltsg");
	pub const MaxSigners: u32 = 100;
	pub const MaxTotalProposalsInStorage: u32 = 200; // Max Active + Approved proposals per multisig
	pub const MaxCallSize: u32 = 10240; // 10KB
	pub const MultisigFee: Balance = scale_fee(30 * MILLI_UNIT); // 0.03 UNIT (non-refundable, burned)
	pub const ProposalDeposit: Balance = scale_fee(10 * MILLI_UNIT); // 0.01 UNIT (locked until cleanup)
	pub const ProposalFee: Balance = scale_fee(50 * MILLI_UNIT); // 0.05 UNIT (non-refundable)
	pub const SignerStepFactorParam: Permill = Permill::from_percent(1);
	pub const MaxExpiryDuration: BlockNumber = 100_800; // ~2 weeks at 12s blocks (14 days * 24h * 60m * 60s / 12s)
	// Maximum weight for inner calls executed via multisig: 1s of ref_time (a sixth
	// of the 6s block budget, leaving room for multisig bookkeeping and other
	// extrinsics) and 2.5 MiB of proof_size (uncharged today — the block's
	// proof_size limit is uncapped — but bounded here so a future switch to metered
	// proof_size cannot be saturated through multisig dispatch).
	pub MaxInnerCallWeight: Weight = Weight::from_parts(1_000_000_000_000, 2_621_440);
}

/// High-Security configuration wrapper for Runtime
///
/// This type alias delegates to `ReversibleTransfers` pallet for high-security checks
/// and adds RuntimeCall-specific whitelist validation.
///
/// Used by:
/// - Multisig pallet: validates calls in `propose()` extrinsic
/// - Transaction extensions: validates calls for high-security EOAs
///
/// Whitelist includes only delayed, reversible operations:
/// - `schedule_transfer`: delayed native transfer; dest must be `MultiAddress::Id` so a stolen key
///   cannot pad `MultiAddress::Raw` and exfiltrate via the length fee
/// - `cancel`: Cancel pending delayed transfer
/// - `recover_funds`: Guardian-initiated recovery
/// - `Utility::batch_all`: a flat, non-empty batch of at most [`MaxHighSecurityBatchLen`] leaf
///   calls, each of which must itself be whitelisted. Nested `batch_all` is rejected so a packed
///   wrapper cannot inflate the inclusion fee. The pallet still re-checks each child at dispatch so
///   a same-tx enrollment cannot smuggle a later drain.
///
/// `Vesting::claim` is not listed: it is permissionless, so a third party can
/// claim on behalf of a high-security beneficiary. The HS signer does not need
/// it, and leaving it on the list was only another no-op fee path.
///
/// The tip is not part of `RuntimeCall`. High-security signers are forced to a
/// zero tip by `transaction_extensions::HighSecurityFungibleAdapter` inside
/// `OnChargeTransaction`, which every fee path goes through.
/// Signed extrinsics from a high-security account are also capped at 16 per
/// rolling day by `ReversibleTransactionExtension` (see `HighSecurityTxQuota`),
/// and at [`MAX_HIGH_SECURITY_EXTRINSIC_LEN`] encoded bytes so the length fee
/// cannot be inflated through any variable-length field.
///
/// The quota keys on the outer signer, so a *single-key* high-security
/// guardian shares it with its own traffic and can be quota-locked out of
/// `cancel`/`recover_funds` for up to a day. Documented limitation: an
/// exemption for live guardian interventions would be farmable (enrollment
/// needs no guardian consent), and the recommended multisig guardian is
/// immune — its derived address never signs an extrinsic, so the quota never
/// applies to it, even when the multisig is itself high-security.
pub struct HighSecurityConfig;

impl HighSecurityConfig {
	/// Leaf whitelist: reversible-transfer calls only. `batch_all` is a wrapper
	/// and is never a valid child, so nesting cannot pad fees.
	/// `schedule_transfer` dest must be `MultiAddress::Id` so a stolen key
	/// cannot pad `Raw` and inflate the length fee.
	fn is_whitelisted_leaf(call: &RuntimeCall) -> bool {
		match call {
			RuntimeCall::ReversibleTransfers(
				pallet_reversible_transfers::Call::schedule_transfer { dest, .. },
			) => matches!(dest, MultiAddress::Id(_)),
			leaf => Self::is_intervention_leaf(leaf),
		}
	}

	fn is_intervention_leaf(call: &RuntimeCall) -> bool {
		matches!(
			call,
			RuntimeCall::ReversibleTransfers(
				pallet_reversible_transfers::Call::cancel { .. } |
					pallet_reversible_transfers::Call::recover_funds { .. },
			)
		)
	}

	pub fn is_intervention_call(call: &RuntimeCall) -> bool {
		let leaves = Self::leaves(call);
		let count = leaves.len() as u32;
		count > 0 &&
			count <= MaxHighSecurityBatchLen::get() &&
			leaves.iter().all(Self::is_intervention_leaf)
	}

	/// Whether `Balances::transfer_all(account, _, keep_alive: false)` moves a
	/// non-zero amount without failing on an unreapable frozen dust remainder,
	/// accounting for `cancelled_held` reserved balance released by earlier
	/// `cancel` leaves in the same batch. Performs one `System::Account` read.
	fn has_sweepable_balance(account: &AccountId, cancelled_held: Balance) -> bool {
		let info = frame_system::Account::<Runtime>::get(account);
		let data = info.data;
		let reserved_after = data.reserved.saturating_sub(cancelled_held);
		let consumers_after = if data.reserved > 0 && reserved_after == 0 && data.frozen == 0 {
			info.consumers.saturating_sub(1)
		} else {
			info.consumers
		};
		let can_dec_provider = consumers_after == 0 || info.providers > 1;
		let mut untouchable = data.frozen.saturating_sub(reserved_after);
		if data.free > 0 && !can_dec_provider {
			untouchable = untouchable.max(EXISTENTIAL_DEPOSIT);
		}
		let reducible = data.free.saturating_sub(untouchable);
		if reducible == 0 {
			return false;
		}
		let remaining = data.free.saturating_sub(reducible);
		remaining == 0 || remaining >= EXISTENTIAL_DEPOSIT
	}

	/// Whether every leaf of `call` is an authorized `cancel` or `recover_funds`
	/// with live, consumable rescue state for `who` and distinct targets across
	/// a batch. Performs at most [`Self::intervention_reads`] storage reads.
	pub fn has_live_intervention(who: &AccountId, call: &RuntimeCall) -> bool {
		if !Self::is_intervention_call(call) {
			return false;
		}
		let mut cancelled: Vec<Hash> = Vec::new();
		let mut cancelled_held_by: Vec<(AccountId, Balance)> = Vec::new();
		let mut recovered: Vec<AccountId> = Vec::new();
		for leaf in Self::leaves(call) {
			match leaf {
				RuntimeCall::ReversibleTransfers(pallet_reversible_transfers::Call::cancel {
					tx_id,
				}) => {
					if cancelled.contains(tx_id) {
						return false;
					}
					let Some(pending) =
						pallet_reversible_transfers::PendingTransfers::<Runtime>::get(tx_id)
					else {
						return false;
					};
					if pending.guardian != *who || recovered.contains(&pending.from) {
						return false;
					}
					cancelled.push(*tx_id);
					cancelled_held_by.push((pending.from, pending.amount));
				},
				RuntimeCall::ReversibleTransfers(
					pallet_reversible_transfers::Call::recover_funds { account },
				) => {
					if recovered.contains(account) {
						return false;
					}
					if pallet_reversible_transfers::Pallet::<Runtime>::get_guardian(account)
						.as_ref() != Some(who)
					{
						return false;
					}
					let has_pending = pallet_reversible_transfers::PendingTransfersBySender::<
						Runtime,
					>::get(account)
					.iter()
					.any(|tx_id| !cancelled.contains(tx_id));
					if !has_pending {
						let cancelled_held = cancelled_held_by
							.iter()
							.filter(|(from, _)| from == account)
							.fold(0u128, |acc, (_, amount)| acc.saturating_add(*amount));
						if !Self::has_sweepable_balance(account, cancelled_held) {
							return false;
						}
					}
					recovered.push(account.clone());
				},
				_ => return false,
			}
		}
		true
	}

	/// Worst-case database reads [`Self::has_live_intervention`] performs for
	/// `call`: one per `cancel` leaf (`PendingTransfers`), three per
	/// `recover_funds` leaf (`HighSecurityAccounts`, `PendingTransfersBySender`,
	/// `System::Account`), and zero otherwise.
	pub fn intervention_reads(call: &RuntimeCall) -> u64 {
		if !Self::is_intervention_call(call) {
			return 0;
		}
		Self::leaves(call)
			.iter()
			.map(|leaf| match leaf {
				RuntimeCall::ReversibleTransfers(pallet_reversible_transfers::Call::cancel {
					..
				}) => 1,
				RuntimeCall::ReversibleTransfers(
					pallet_reversible_transfers::Call::recover_funds { .. },
				) => 3,
				_ => 0,
			})
			.sum()
	}

	/// The leaf calls of `call` in dispatch order: the children of a `batch_all`,
	/// or the call itself. Only meaningful for a call that passed `is_whitelisted`,
	/// so a nested `batch_all` is never descended into.
	fn leaves(call: &RuntimeCall) -> &[RuntimeCall] {
		match call {
			RuntimeCall::Utility(pallet_utility::Call::batch_all { calls }) => calls.as_slice(),
			leaf => core::slice::from_ref(leaf),
		}
	}

	fn schedules_transfers(call: &RuntimeCall) -> bool {
		Self::leaves(call).iter().any(|leaf| {
			matches!(
				leaf,
				RuntimeCall::ReversibleTransfers(
					pallet_reversible_transfers::Call::schedule_transfer { .. }
				)
			)
		})
	}

	/// Whether every `schedule_transfer` in `call` finds a `LOWEST_PRIORITY` slot in
	/// one of the scheduler agendas of `window`, the agendas the pallet tries in order
	/// for a transfer `who` schedules now. The leaves are replayed in dispatch order
	/// against each agenda's task count exactly as `push_to_agenda` will see it: a
	/// `schedule_transfer` adds one to the first agenda still below the
	/// `LOWEST_PRIORITY` capacity and is refused when there is none, and a `cancel` or
	/// `recover_funds` that `who` is entitled to dispatch subtracts each pending
	/// transfer it removes from the agenda of `window` that transfer sits in. A
	/// guardian's atomic `batch_all([cancel, schedule_transfer])` with every agenda at
	/// capacity is therefore admitted, while `[schedule_transfer, cancel]` is not: in
	/// that order the schedule finds them all full. A pending transfer is credited
	/// once however often the batch names it. Always true for a call that schedules
	/// nothing, which is then not walked at all.
	///
	/// The walk works on occupancy rather than on free slots because occupancy may
	/// exceed the `LOWEST_PRIORITY` capacity: higher-priority tasks may sit in the
	/// reserve above it, and every one of them must be cancelled away before a
	/// freed low-priority slot is really free. A saturated free-slot count would
	/// forget them and admit a batch the scheduler then rejects.
	///
	/// A credit is a prediction of what the dispatch will remove; a credit that does
	/// not materialise (a hold release fails inside `recover_funds`) only means the
	/// signer's own extrinsic is included and meets the full agendas at dispatch.
	pub fn agenda_fits(
		who: &AccountId,
		call: &RuntimeCall,
		window: &[pallet_scheduler::BlockNumberOrTimestampOf<Runtime>],
	) -> bool {
		if !Self::schedules_transfers(call) {
			return true;
		}
		let capacity = pallet_scheduler::Pallet::<Runtime>::agenda_capacity(
			frame_support::traits::schedule::LOWEST_PRIORITY,
		);
		let mut occupancy: Vec<_> = window
			.iter()
			.map(|agenda| (*agenda, pallet_scheduler::Pallet::<Runtime>::occupied_slots(*agenda)))
			.collect();
		let mut credited: Vec<Hash> = Vec::new();
		for leaf in Self::leaves(call) {
			match leaf {
				RuntimeCall::ReversibleTransfers(
					pallet_reversible_transfers::Call::schedule_transfer { .. },
				) => match occupancy.iter_mut().find(|(_, occupied)| *occupied < capacity) {
					Some((_, occupied)) => *occupied = occupied.saturating_add(1),
					None => return false,
				},
				RuntimeCall::ReversibleTransfers(pallet_reversible_transfers::Call::cancel {
					tx_id,
				}) => Self::credit_cancel(who, tx_id, &mut occupancy, &mut credited),
				RuntimeCall::ReversibleTransfers(
					pallet_reversible_transfers::Call::recover_funds { account },
				) => Self::credit_recovery(who, account, &mut occupancy, &mut credited),
				_ => {},
			}
		}
		true
	}

	/// Database reads [`Self::agenda_fits`] performs for `call` on top of resolving
	/// and reading the target agenda: one per agenda a transfer may slide to
	/// (`MAX_SCHEDULE_RETRIES`), two per `cancel` (`PendingTransfers`,
	/// `Scheduler::Lookup`), two plus `MaxPendingPerAccount` per `recover_funds`
	/// (`HighSecurityAccounts`, `PendingTransfersBySender`, one `Lookup` per pending
	/// transfer), and none when `call` schedules nothing.
	pub fn agenda_fits_reads(call: &RuntimeCall) -> u64 {
		if !Self::schedules_transfers(call) {
			return 0;
		}
		Self::leaves(call)
			.iter()
			.map(|leaf| match leaf {
				RuntimeCall::ReversibleTransfers(pallet_reversible_transfers::Call::cancel {
					..
				}) => 2,
				RuntimeCall::ReversibleTransfers(
					pallet_reversible_transfers::Call::recover_funds { .. },
				) => 2 + u64::from(MaxPendingPerAccount::get()),
				_ => 0,
			})
			.sum::<u64>()
			.saturating_add(pallet_reversible_transfers::MAX_SCHEDULE_RETRIES.into())
	}

	/// Credits the slot `who`'s `cancel(tx_id)` gives back: one when the pending
	/// transfer exists and `who` holds the authority `cancel_transfer` checks (the
	/// stored guardian of a high-security schedule, the sender of a one-time one).
	/// Two reads.
	fn credit_cancel(
		who: &AccountId,
		tx_id: &Hash,
		occupancy: &mut [(pallet_scheduler::BlockNumberOrTimestampOf<Runtime>, u32)],
		credited: &mut Vec<Hash>,
	) {
		let Some(pending) = pallet_reversible_transfers::PendingTransfers::<Runtime>::get(tx_id)
		else {
			return;
		};
		let entitled = if pending.guardian != pending.from {
			*who == pending.guardian
		} else {
			*who == pending.from
		};
		if entitled {
			Self::credit_slot(tx_id, occupancy, credited);
		}
	}

	/// Credits the slots `who`'s `recover_funds(account)` gives back: one per pending
	/// transfer of `account`, when `who` is `account`'s guardian. Two reads plus one
	/// per pending transfer.
	fn credit_recovery(
		who: &AccountId,
		account: &AccountId,
		occupancy: &mut [(pallet_scheduler::BlockNumberOrTimestampOf<Runtime>, u32)],
		credited: &mut Vec<Hash>,
	) {
		if pallet_reversible_transfers::Pallet::<Runtime>::get_guardian(account).as_ref() !=
			Some(who)
		{
			return;
		}
		for tx_id in pallet_reversible_transfers::PendingTransfersBySender::<Runtime>::get(account)
		{
			Self::credit_slot(&tx_id, occupancy, credited);
		}
	}

	/// Takes one task off the agenda in `occupancy` that the task of pending transfer
	/// `tx_id` sits in, unless it sits in none of them or has been credited already.
	/// One `Lookup` read.
	fn credit_slot(
		tx_id: &Hash,
		occupancy: &mut [(pallet_scheduler::BlockNumberOrTimestampOf<Runtime>, u32)],
		credited: &mut Vec<Hash>,
	) {
		if credited.contains(tx_id) {
			return;
		}
		let Ok(task) = pallet_reversible_transfers::Pallet::<Runtime>::make_schedule_id(tx_id)
		else {
			return;
		};
		let agenda = pallet_scheduler::Pallet::<Runtime>::agenda_of(&task);
		if let Some((_, occupied)) = occupancy.iter_mut().find(|(slot, _)| Some(*slot) == agenda) {
			*occupied = occupied.saturating_sub(1);
			credited.push(*tx_id);
		}
	}
}

impl qp_high_security::HighSecurityInspector<AccountId, RuntimeCall> for HighSecurityConfig {
	fn is_high_security(who: &AccountId) -> bool {
		// Delegate to reversible-transfers pallet
		pallet_reversible_transfers::Pallet::<Runtime>::is_high_security_account(who)
	}

	fn is_whitelisted(call: &RuntimeCall) -> bool {
		match call {
			RuntimeCall::Utility(pallet_utility::Call::batch_all { calls }) => {
				let n = calls.len() as u32;
				n > 0 &&
					n <= MaxHighSecurityBatchLen::get() &&
					calls.iter().all(Self::is_whitelisted_leaf)
			},
			_ => Self::is_whitelisted_leaf(call),
		}
	}

	fn guardian(who: &AccountId) -> Option<AccountId> {
		// Delegate to reversible-transfers pallet
		pallet_reversible_transfers::Pallet::<Runtime>::get_guardian(who)
	}
}

impl pallet_multisig::Config for Runtime {
	type RuntimeCall = RuntimeCall;
	type Currency = Balances;
	type MaxSigners = MaxSigners;
	type MaxTotalProposalsInStorage = MaxTotalProposalsInStorage;
	type MaxCallSize = MaxCallSize;
	type MultisigFee = MultisigFee;
	type ProposalDeposit = ProposalDeposit;
	type ProposalFee = ProposalFee;
	type SignerStepFactor = SignerStepFactorParam;
	type MaxExpiryDuration = MaxExpiryDuration;
	type MaxInnerCallWeight = MaxInnerCallWeight;
	type PalletId = MultisigPalletId;
	type WeightInfo = pallet_multisig::weights::SubstrateWeight<Runtime>;
	type HighSecurity = HighSecurityConfig;
}

impl TryFrom<RuntimeCall> for pallet_balances::Call<Runtime> {
	type Error = ();
	fn try_from(call: RuntimeCall) -> Result<Self, Self::Error> {
		match call {
			RuntimeCall::Balances(c) => Ok(c),
			_ => Err(()),
		}
	}
}

parameter_types! {
	/// Volume fee rate in basis points (4 bps = 0.04%).
	/// Settlement ceil-rounds once per accepted private segment, then sums those
	/// fees across a public batch. Small segments therefore pay at least one
	/// quantum (0.01 QTC); larger segments pay the headline rate. There is no
	/// separate on-chain minimum exit amount.
	pub const VolumeFeeRateBps: u32 = 4;
	/// Proportion of volume fees to burn (50% burned, 50% to miner)
	pub const VolumeFeesBurnRate: Permill = Permill::from_percent(50);
	/// Half of the burn bucket on public-batch exits goes to the aggregator instead.
	pub const VolumeFeesAggregatorRate: Permill = Permill::from_percent(50);
}

impl pallet_wormhole::Config for Runtime {
	type NativeBalance = Balance;
	type Currency = Balances;
	type AssetId = AssetId;
	type AssetBalance = Balance;
	type TransferCount = u64;
	/// Use the same MintingAccount as mining-rewards for consistency.
	/// Both pallets mint native tokens and should use the same sentinel "from" address.
	type MintingAccount = MintingAccount;
	type VolumeFeeRateBps = VolumeFeeRateBps;
	type VolumeFeesBurnRate = VolumeFeesBurnRate;
	type VolumeFeesAggregatorRate = VolumeFeesAggregatorRate;
	type WormholeAccountId = AccountId32;
	type WeightInfo = pallet_wormhole::weights::SubstrateWeight<Runtime>;
	type ZkTree = ZkTree;
}

impl pallet_zk_tree::Config for Runtime {
	type AssetId = AssetId;
	type Balance = Balance;
}
