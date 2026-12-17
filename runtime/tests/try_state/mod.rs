//! Runs every pallet's `try_state` hook, plus the invariants that span pallets, after each
//! block of a scenario driven through the production block lifecycle
//! (`Executive::initialize_block` → signed extrinsics → `Executive::finalize_block`).
//!
//! The negative tests corrupt one storage item at a time and expect the matching hook to
//! object, which pins that the hooks are wired into the runtime and actually look at state.

use crate::common::TestCommons;
use codec::Encode;
use frame_support::traits::{Currency, Hooks, ReservableCurrency, TryState, TryStateSelect};
use pallet_multisig::Call as MultisigCall;
use pallet_reversible_transfers::Call as ReversibleCall;
use qp_dilithium_crypto::Dilithium65Pair;
use qp_scheduler::BlockNumberOrTimestamp;
use quantus_runtime::{
	configs::{MinDelayPeriodBlocks, MinDelayPeriodMoment},
	AccountId, AllPalletsWithSystem, Balance, Balances, Executive, Header, Multisig, QPoW,
	ReversibleTransfers, Runtime, RuntimeCall, Scheduler, System, UncheckedExtrinsic, ZkTree, UNIT,
};
use sp_consensus_qpow::POW_ENGINE_ID;
use sp_core::{Pair, H256};
use sp_runtime::{
	generic::{Digest, DigestItem},
	traits::{Header as _, IdentifyAccount},
	MultiAddress,
};

const GENESIS_TIME: u64 = 1_700_000_000_000;
const BLOCK_TIME: u64 = 12_000;

struct Actor {
	pair: Dilithium65Pair,
	account: AccountId,
}

impl Actor {
	fn new(seed: u8) -> Self {
		let pair = Dilithium65Pair::from_seed_slice(&[seed; 32]).expect("valid seed");
		let account = pair.public().into_account();
		Balances::make_free_balance_be(&account, 1_000 * UNIT);
		Self { pair, account }
	}

	/// Apply a signed extrinsic through `Executive`, requiring inclusion and a successful
	/// dispatch.
	fn submit(&self, call: RuntimeCall) {
		let nonce = System::account_nonce(&self.account);
		let xt =
			TestCommons::signed_extrinsic(&self.pair, self.account.clone(), call.clone(), nonce, 0);
		Executive::apply_extrinsic(xt)
			.unwrap_or_else(|e| panic!("{call:?} is invalid: {e:?}"))
			.unwrap_or_else(|e| panic!("{call:?} failed: {e:?}"));
	}
}

fn begin_block() {
	let number = System::block_number() + 1;
	// The pre-runtime digest carries the miner's reward preimage.
	let mut miner_preimage = [0u8; 32];
	miner_preimage[0] = 1;
	let digest =
		Digest { logs: vec![DigestItem::PreRuntime(POW_ENGINE_ID, miner_preimage.to_vec())] };
	let header = Header::new(number, H256::zero(), H256::zero(), System::parent_hash(), digest);
	Executive::initialize_block(&header);

	let now = GENESIS_TIME + u64::from(number) * BLOCK_TIME;
	let set_time = RuntimeCall::Timestamp(pallet_timestamp::Call::set { now });
	Executive::apply_extrinsic(UncheckedExtrinsic::new_bare(set_time))
		.expect("timestamp inherent is valid")
		.expect("timestamp inherent dispatches");
}

fn try_state() -> Result<(), sp_runtime::TryRuntimeError> {
	<AllPalletsWithSystem as TryState<u32>>::try_state(System::block_number(), TryStateSelect::All)
}

/// Invariants no single pallet can see.
fn assert_cross_pallet_invariants() {
	let in_accounts: Balance = frame_system::Account::<Runtime>::iter_values()
		.map(|account| account.data.free + account.data.reserved)
		.sum();
	assert_eq!(Balances::total_issuance(), in_accounts, "issuance != sum of account balances");

	// Every ZK-tree leaf is a recorded credit, numbered by its recipient's transfer count.
	let recorded: u64 = pallet_wormhole::TransferCount::<Runtime>::iter_values().sum();
	assert_eq!(recorded, pallet_zk_tree::LeafCount::<Runtime>::get(), "leaves != recorded credits");
}

fn end_block() {
	Executive::finalize_block();
	try_state().expect("try_state holds after every block");
	assert_cross_pallet_invariants();
}

fn pending_transfers(sender: &Actor) -> Vec<H256> {
	pallet_reversible_transfers::PendingTransfersBySender::<Runtime>::get(&sender.account)
		.into_inner()
}

fn transfer(to: &AccountId, value: Balance) -> RuntimeCall {
	RuntimeCall::Balances(pallet_balances::Call::transfer_keep_alive {
		dest: MultiAddress::Id(to.clone()),
		value,
	})
}

struct Scenario {
	alice: Actor,
	bob: Actor,
	dave: Actor,
	multisig: AccountId,
	payout: RuntimeCall,
}

/// Three blocks that leave the custom pallets with live state: pending reversible transfers
/// (block- and timestamp-delayed, one of them from a high-security account), their holds and
/// scheduler tasks, and a multisig with open proposals and reserved deposits.
fn build_busy_state() -> Scenario {
	let alice = Actor::new(61);
	let bob = Actor::new(62);
	let carol = Actor::new(63);
	let dave = Actor::new(64);

	let signers = vec![alice.account.clone(), bob.account.clone(), dave.account.clone()];
	let multisig = pallet_multisig::Pallet::<Runtime>::derive_multisig_address(&signers, 2, 0);
	let payout = transfer(&bob.account, UNIT);
	let payout_bytes = || payout.encode().try_into().expect("call fits MaxCallSize");

	begin_block();
	alice.submit(transfer(&bob.account, 10 * UNIT));
	alice.submit(transfer(&multisig, 50 * UNIT));
	carol.submit(RuntimeCall::ReversibleTransfers(ReversibleCall::set_high_security {
		delay: BlockNumberOrTimestamp::BlockNumber(MinDelayPeriodBlocks::get()),
		guardian: dave.account.clone(),
	}));
	alice.submit(RuntimeCall::ReversibleTransfers(ReversibleCall::schedule_transfer_with_delay {
		dest: MultiAddress::Id(bob.account.clone()),
		amount: 20 * UNIT,
		delay: BlockNumberOrTimestamp::BlockNumber(MinDelayPeriodBlocks::get()),
	}));
	alice.submit(RuntimeCall::ReversibleTransfers(ReversibleCall::schedule_transfer_with_delay {
		dest: MultiAddress::Id(bob.account.clone()),
		amount: 30 * UNIT,
		delay: BlockNumberOrTimestamp::Timestamp(MinDelayPeriodMoment::get()),
	}));
	end_block();

	begin_block();
	carol.submit(RuntimeCall::ReversibleTransfers(ReversibleCall::schedule_transfer {
		dest: MultiAddress::Id(bob.account.clone()),
		amount: 40 * UNIT,
	}));
	alice.submit(RuntimeCall::Multisig(MultisigCall::create_multisig {
		signers,
		threshold: 2,
		nonce: 0,
	}));
	end_block();

	begin_block();
	let expiry = System::block_number() + 100;
	for proposer in [&alice, &bob, &alice] {
		proposer.submit(RuntimeCall::Multisig(MultisigCall::propose {
			multisig_address: multisig.clone(),
			call: payout_bytes(),
			expiry,
		}));
	}
	end_block();

	assert_eq!(pending_transfers(&alice).len(), 2);
	assert_eq!(pending_transfers(&carol).len(), 1);
	assert_eq!(pallet_multisig::Proposals::<Runtime>::iter_prefix(&multisig).count(), 3);

	Scenario { alice, bob, dave, multisig, payout }
}

#[test]
fn try_state_holds_across_a_full_block_scenario() {
	TestCommons::new_test_ext().execute_with(|| {
		let Scenario { alice, bob, dave, multisig, payout } = build_busy_state();
		let payout_bytes = || payout.encode().try_into().expect("call fits MaxCallSize");
		let carol_pending = pallet_reversible_transfers::PendingTransfers::<Runtime>::iter()
			.find(|(_, pending)| pending.guardian == dave.account)
			.map(|(tx_id, _)| tx_id)
			.expect("carol's transfer is pending");

		// The guardian reverses the high-security transfer; a second signer brings one
		// proposal to its threshold.
		begin_block();
		dave.submit(RuntimeCall::ReversibleTransfers(ReversibleCall::cancel {
			tx_id: carol_pending,
		}));
		bob.submit(RuntimeCall::Multisig(MultisigCall::approve {
			multisig_address: multisig.clone(),
			proposal_id: 0,
			call: payout_bytes(),
		}));
		end_block();

		// One proposal executes, one is withdrawn, one stays open.
		begin_block();
		alice.submit(RuntimeCall::Multisig(MultisigCall::execute {
			multisig_address: multisig.clone(),
			proposal_id: 0,
			call: Box::new(payout.clone()),
		}));
		bob.submit(RuntimeCall::Multisig(MultisigCall::cancel {
			multisig_address: multisig.clone(),
			proposal_id: 1,
		}));
		end_block();

		// Let the scheduler dispatch both of alice's delayed transfers.
		for _ in 0..MinDelayPeriodBlocks::get() {
			begin_block();
			end_block();
		}

		assert_eq!(pallet_reversible_transfers::PendingTransfers::<Runtime>::iter().count(), 0);
		assert_eq!(pallet_multisig::Proposals::<Runtime>::iter_prefix(&multisig).count(), 1);
	});
}

/// Corrupt the busy state with `corrupt` and require pallet `P`'s hook to report `expected`.
/// The runtime-wide check must fail too: it folds every pallet's error into a generic one, so
/// this is what shows `P`'s hook is reachable through `AllPalletsWithSystem`.
fn assert_try_state_detects<P: Hooks<u32>>(
	expected: &'static str,
	corrupt: impl FnOnce(&Scenario),
) {
	TestCommons::new_test_ext().execute_with(|| {
		let scenario = build_busy_state();
		corrupt(&scenario);
		assert_eq!(
			P::try_state(System::block_number()),
			Err(sp_runtime::DispatchError::Other(expected))
		);
		assert!(try_state().is_err());
	});
}

#[test]
fn try_state_detects_a_pending_transfer_without_its_record() {
	assert_try_state_detects::<ReversibleTransfers>(
		"sender index lists a transfer that is not pending",
		|scenario| {
			let tx_id = pending_transfers(&scenario.alice)[0];
			pallet_reversible_transfers::PendingTransfers::<Runtime>::remove(tx_id);
		},
	);
}

#[test]
fn try_state_detects_a_hold_that_does_not_match_pending_transfers() {
	assert_try_state_detects::<ReversibleTransfers>(
		"scheduled-transfer hold does not match pending transfers",
		|scenario| {
			let tx_id = pending_transfers(&scenario.alice)[0];
			pallet_reversible_transfers::PendingTransfers::<Runtime>::mutate(tx_id, |pending| {
				pending.as_mut().expect("transfer is pending").amount += 1;
			});
		},
	);
}

#[test]
fn try_state_detects_a_scheduled_task_that_vanished() {
	assert_try_state_detects::<Scheduler>(
		"lookup entry does not address a task with that name",
		|_| {
			let (when, _) =
				pallet_scheduler::Agenda::<Runtime>::iter().next().expect("task queued");
			pallet_scheduler::Agenda::<Runtime>::remove(when);
		},
	);
}

#[test]
fn try_state_detects_a_wrong_multisig_proposal_counter() {
	assert_try_state_detects::<Multisig>(
		"proposals_per_signer does not match stored proposals",
		|scenario| {
			pallet_multisig::Multisigs::<Runtime>::mutate(&scenario.multisig, |multisig| {
				let counters =
					&mut multisig.as_mut().expect("multisig exists").proposals_per_signer;
				*counters.get_mut(&scenario.alice.account).expect("alice has proposals") += 1;
			});
		},
	);
}

#[test]
fn try_state_detects_a_proposal_deposit_that_is_not_reserved() {
	assert_try_state_detects::<Multisig>(
		"proposer has less reserved than its proposal deposits",
		|scenario| {
			let who = &scenario.bob.account;
			let reserved = Balances::reserved_balance(who);
			Balances::unreserve(who, reserved);
		},
	);
}

#[test]
fn try_state_detects_a_zk_tree_root_that_does_not_cover_its_leaves() {
	assert_try_state_detects::<ZkTree>("settled leaf does not prove against the root", |_| {
		pallet_zk_tree::Root::<Runtime>::put([7u8; 32]);
	});
}

#[test]
fn try_state_detects_an_out_of_range_difficulty() {
	assert_try_state_detects::<QPoW>("stored difficulty is outside the allowed range", |_| {
		pallet_qpow::CurrentDifficulty::<Runtime>::put(sp_core::U512::one());
	});
}
