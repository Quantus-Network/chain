//! Unit tests for pallet-multisig

use crate::{mock::*, Error, Event, Multisigs, ProposalStatus, Proposals};
use codec::{Decode, DecodeLimit, Encode};
use frame_support::{
	assert_err_ignore_postinfo, assert_noop, assert_ok,
	dispatch::GetDispatchInfo,
	traits::{fungible::Mutate, Currency, ExistenceRequirement, Get},
};
use qp_high_security::HighSecurityInspector;
use sp_core::crypto::AccountId32;
use sp_runtime::{traits::Dispatchable, DispatchError, Weight};
use std::{cell::RefCell, collections::BTreeSet};

// Thread-local storage for dynamically toggling high-security status in tests
thread_local! {
	static DYNAMIC_HS_ACCOUNTS: RefCell<BTreeSet<AccountId32>> = const { RefCell::new(BTreeSet::new()) };
}

/// Add an account to the dynamic high-security set (for testing)
pub fn set_high_security(account: &AccountId32) {
	DYNAMIC_HS_ACCOUNTS.with(|set| {
		set.borrow_mut().insert(account.clone());
	});
}

/// Remove an account from the dynamic high-security set (for testing)
#[allow(dead_code)]
pub fn clear_high_security(account: &AccountId32) {
	DYNAMIC_HS_ACCOUNTS.with(|set| {
		set.borrow_mut().remove(account);
	});
}

/// Mock implementation for HighSecurityInspector
pub struct MockHighSecurity;
impl HighSecurityInspector<AccountId32, RuntimeCall> for MockHighSecurity {
	fn is_high_security(who: &AccountId32) -> bool {
		// Check dynamic set first (for tests that toggle HS status)
		if DYNAMIC_HS_ACCOUNTS.with(|set| set.borrow().contains(who)) {
			return true;
		}
		// For testing, account 100 is always high security
		if who == &account_id(100) {
			return true;
		}
		// So that bench_propose_high_security passes (mock has no ReversibleTransfers genesis)
		#[cfg(feature = "runtime-benchmarks")]
		if who == &crate::benchmarking::propose_high_security_benchmark_multisig_address::<Test>() {
			return true;
		}
		false
	}
	fn is_whitelisted(call: &RuntimeCall) -> bool {
		match call {
			RuntimeCall::System(frame_system::Call::remark { remark }) =>
				remark.as_slice() == b"safe",
			RuntimeCall::ReversibleTransfers(pallet_reversible_transfers::Call::cancel {
				..
			}) => true,
			_ => false,
		}
	}
	fn guardian(who: &AccountId32) -> Option<AccountId32> {
		if who == &account_id(100) {
			Some(account_id(200)) // Guardian is account 200
		} else {
			None
		}
	}
}

/// Helper function to get Alice's account ID
fn alice() -> AccountId32 {
	account_id(1)
}

/// Helper function to get Bob's account ID
fn bob() -> AccountId32 {
	account_id(2)
}

/// Helper function to get Charlie's account ID
fn charlie() -> AccountId32 {
	account_id(3)
}

/// Helper function to get Dave's account ID
fn dave() -> AccountId32 {
	account_id(4)
}

/// Helper function to create a simple encoded call
fn make_call(remark: Vec<u8>) -> crate::BoundedCallOf<Test> {
	let call = RuntimeCall::System(frame_system::Call::remark { remark });
	call.encode().try_into().expect("Test call should fit in MaxCallSize")
}

/// Helper to fetch the stored call bytes of a proposal — what a wallet pulls from
/// chain state to include in an `approve` call
fn stored_call(multisig_address: &AccountId32, proposal_id: u32) -> crate::BoundedCallOf<Test> {
	crate::Proposals::<Test>::get(multisig_address, proposal_id)
		.expect("proposal should exist")
		.call
}

/// Helper to fetch and decode a proposal's stored call — what an executor
/// resubmits so `execute` can bind the dispatch to the approved payload
fn stored_runtime_call(multisig_address: &AccountId32, proposal_id: u32) -> Box<RuntimeCall> {
	Box::new(
		RuntimeCall::decode(&mut &stored_call(multisig_address, proposal_id)[..])
			.expect("stored call should decode"),
	)
}

/// Helper function to get the ID of the last proposal created
/// Returns the current proposal_nonce - 1 (last used ID)
fn get_last_proposal_id(multisig_address: &AccountId32) -> u32 {
	let multisig = Multisigs::<Test>::get(multisig_address).expect("Multisig should exist");
	multisig.proposal_nonce.saturating_sub(1)
}

/// Assert that a DispatchResultWithPostInfo is Err with the expected error variant,
/// ignoring the PostDispatchInfo (actual_weight).
fn assert_err_ignore_postinfo(
	result: sp_runtime::DispatchResultWithInfo<frame_support::dispatch::PostDispatchInfo>,
	expected: DispatchError,
) {
	match result {
		Err(err) => assert_eq!(err.error, expected),
		Ok(_) => panic!("Expected Err({:?}), got Ok", expected),
	}
}

// ==================== MULTISIG CREATION TESTS ====================

#[test]
fn create_multisig_works() {
	new_test_ext().execute_with(|| {
		// Initialize block number for events
		System::set_block_number(1);

		// Setup
		let creator = alice();
		let signers = vec![bob(), charlie(), dave()];
		let threshold = 2;

		// Get initial balance
		let initial_balance = Balances::free_balance(creator.clone());
		let fee = 1000; // MultisigFeeParam

		// Create multisig
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(creator.clone()),
			signers.clone(),
			threshold,
			0, // nonce
		));

		// Check balances - fee is burned, no deposit reserved
		assert_eq!(Balances::reserved_balance(creator.clone()), 0);
		assert_eq!(Balances::free_balance(creator.clone()), initial_balance - fee);

		// Check that multisig was created
		// Get multisig address
		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		// Check storage
		let multisig_data = Multisigs::<Test>::get(&multisig_address).unwrap();
		assert_eq!(multisig_data.threshold, threshold);
		assert_eq!(multisig_data.signers.to_vec(), signers);

		// Check that event was emitted
		System::assert_last_event(
			Event::MultisigCreated { creator, multisig_address, signers, threshold, nonce: 0 }
				.into(),
		);
	});
}

#[test]
fn prefunded_derived_address_is_spendable_after_create() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		let signers = vec![alice(), bob()];
		let threshold = 1;
		let nonce = 0;
		let fund = 50_000u128;
		let send = 1_000u128;
		let dest = dave();

		let multisig_address = Multisig::derive_multisig_address(&signers, threshold, nonce);
		assert!(!Multisigs::<Test>::contains_key(&multisig_address));

		assert_ok!(<Balances as Currency<_>>::transfer(
			&alice(),
			&multisig_address,
			fund,
			ExistenceRequirement::KeepAlive,
		));
		assert_eq!(Balances::free_balance(&multisig_address), fund);

		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(alice()),
			signers,
			threshold,
			nonce
		));
		assert_eq!(Balances::free_balance(&multisig_address), fund);

		let transfer_call = RuntimeCall::Balances(pallet_balances::Call::transfer_keep_alive {
			dest: dest.clone(),
			value: send,
		});
		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(alice()),
			multisig_address.clone(),
			transfer_call.encode().try_into().unwrap(),
			100
		));
		let dest_before = Balances::free_balance(&dest);
		assert_ok!(Multisig::execute(
			RuntimeOrigin::signed(bob()),
			multisig_address.clone(),
			0,
			stored_runtime_call(&multisig_address, 0)
		));
		assert_eq!(Balances::free_balance(&dest), dest_before + send);
		assert_eq!(Balances::free_balance(&multisig_address), fund - send);
	});
}

#[test]
fn create_multisig_fails_with_threshold_zero() {
	new_test_ext().execute_with(|| {
		let creator = alice();
		let signers = vec![bob(), charlie()];
		let threshold = 0;

		assert_noop!(
			Multisig::create_multisig(
				RuntimeOrigin::signed(creator.clone()),
				signers,
				threshold,
				0
			),
			Error::<Test>::ThresholdZero
		);
	});
}

#[test]
fn create_multisig_fails_with_empty_signers() {
	new_test_ext().execute_with(|| {
		let creator = alice();
		let signers = vec![];
		let threshold = 1;

		assert_noop!(
			Multisig::create_multisig(
				RuntimeOrigin::signed(creator.clone()),
				signers,
				threshold,
				0
			),
			Error::<Test>::NotEnoughSigners
		);
	});
}

#[test]
fn create_multisig_fails_with_single_signer() {
	new_test_ext().execute_with(|| {
		let creator = alice();
		// Single signer is not allowed - use a regular account instead
		let signers = vec![alice()];
		let threshold = 1;

		assert_noop!(
			Multisig::create_multisig(
				RuntimeOrigin::signed(creator.clone()),
				signers,
				threshold,
				0
			),
			Error::<Test>::NotEnoughSigners
		);
	});
}

#[test]
fn create_multisig_fails_with_threshold_too_high() {
	new_test_ext().execute_with(|| {
		let creator = alice();
		let signers = vec![bob(), charlie()];
		let threshold = 3; // More than number of signers

		assert_noop!(
			Multisig::create_multisig(
				RuntimeOrigin::signed(creator.clone()),
				signers,
				threshold,
				0
			),
			Error::<Test>::ThresholdTooHigh
		);
	});
}

#[test]
fn create_multisig_rejects_duplicate_signers() {
	new_test_ext().execute_with(|| {
		let creator = alice();
		let signers = vec![bob(), bob(), charlie()];
		let threshold = 2;

		assert_noop!(
			Multisig::create_multisig(RuntimeOrigin::signed(creator), signers, threshold, 0),
			Error::<Test>::DuplicateSigners
		);
	});
}

#[test]
fn create_multisig_rejects_oversized_raw_input() {
	new_test_ext().execute_with(|| {
		let creator = alice();

		// MaxSigners is 10 in mock. Reject before sort so a huge vector cannot inflate work.
		let signers =
			vec![bob(), bob(), bob(), bob(), bob(), bob(), bob(), bob(), bob(), bob(), charlie()];
		assert_eq!(signers.len(), 11);

		assert_noop!(
			Multisig::create_multisig(RuntimeOrigin::signed(creator), signers, 2, 0),
			Error::<Test>::TooManySigners
		);
	});
}

#[test]
fn create_multiple_multisigs_increments_nonce() {
	new_test_ext().execute_with(|| {
		let creator = alice();
		let signers1 = vec![bob(), charlie()];
		let signers2 = vec![bob(), dave()];

		// Create first multisig with nonce=0
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(creator.clone()),
			signers1.clone(),
			2,
			0 // nonce
		));

		// Create second multisig with nonce=1
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(creator.clone()),
			signers2.clone(),
			2,
			1 // nonce - user must provide different nonce
		));

		// Check both multisigs exist with their respective nonces
		let multisig1 = Multisig::derive_multisig_address(&signers1, 2, 0);
		let multisig2 = Multisig::derive_multisig_address(&signers2, 2, 1);

		assert!(Multisigs::<Test>::contains_key(multisig1));
		assert!(Multisigs::<Test>::contains_key(multisig2));
	});
}

// ==================== PROPOSAL CREATION TESTS ====================

#[test]
fn propose_works() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		let creator = alice();
		let signers = vec![bob(), charlie()];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(creator.clone()),
			signers.clone(),
			2,
			0
		));

		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		// Propose a transaction
		let proposer = bob();
		let call = make_call(vec![1, 2, 3]);
		let expiry = 1000;

		let initial_balance = Balances::free_balance(proposer.clone());
		let proposal_deposit = 100; // ProposalDepositParam
		let proposal_fee = 1018; // Base(999) + floor(1% * 999 * 2 signers) = 999 + floor(19.98)

		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(proposer.clone()),
			multisig_address.clone(),
			call.clone(),
			expiry
		));

		// Check balances - deposit reserved, fee sent to treasury
		assert_eq!(Balances::reserved_balance(proposer.clone()), proposal_deposit);
		assert_eq!(
			Balances::free_balance(proposer.clone()),
			initial_balance - proposal_deposit - proposal_fee
		);
		// Fee is burned (reduces total issuance)

		// Check event
		let proposal_id = get_last_proposal_id(&multisig_address);
		System::assert_last_event(
			Event::ProposalCreated { multisig_address, proposer, proposal_id }.into(),
		);
	});
}

#[test]
fn propose_fails_if_not_signer() {
	new_test_ext().execute_with(|| {
		let creator = alice();
		let signers = vec![bob(), charlie()];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(creator.clone()),
			signers.clone(),
			2,
			0
		));

		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		// Try to propose as non-signer
		let call = make_call(vec![1, 2, 3]);
		assert_err_ignore_postinfo(
			Multisig::propose(RuntimeOrigin::signed(dave()), multisig_address.clone(), call, 1000),
			Error::<Test>::NotASigner.into(),
		);
	});
}

// ==================== APPROVAL TESTS ====================

#[test]
fn approve_works() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		let creator = alice();
		let signers = vec![bob(), charlie(), dave()];
		let threshold = 3;
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(creator.clone()),
			signers.clone(),
			threshold,
			0
		)); // Need 3 approvals

		let multisig_address = Multisig::derive_multisig_address(&signers, threshold, 0);

		let call = make_call(vec![1, 2, 3]);
		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(bob()),
			multisig_address.clone(),
			call.clone(),
			1000
		));

		let proposal_id = get_last_proposal_id(&multisig_address);

		// Charlie approves (now 2/3)
		assert_ok!(Multisig::approve(
			RuntimeOrigin::signed(charlie()),
			multisig_address.clone(),
			proposal_id,
			stored_call(&multisig_address, proposal_id)
		));

		// Check event
		System::assert_last_event(
			Event::SignerApproved {
				multisig_address: multisig_address.clone(),
				approver: charlie(),
				proposal_id,
				approvals_count: 2,
			}
			.into(),
		);

		// Proposal should still exist (not executed yet)
		assert!(crate::Proposals::<Test>::contains_key(&multisig_address, proposal_id));
	});
}

#[test]
fn approve_sets_approved_when_threshold_reached() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		let creator = alice();
		let signers = vec![bob(), charlie()];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(creator.clone()),
			signers.clone(),
			2,
			0
		));

		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		let call = make_call(vec![1, 2, 3]);
		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(bob()),
			multisig_address.clone(),
			call.clone(),
			1000
		));

		let proposal_id = get_last_proposal_id(&multisig_address);

		// Charlie approves - threshold reached (2/2), status becomes Approved
		assert_ok!(Multisig::approve(
			RuntimeOrigin::signed(charlie()),
			multisig_address.clone(),
			proposal_id,
			stored_call(&multisig_address, proposal_id)
		));

		// Proposal should still exist with Approved status
		let proposal = crate::Proposals::<Test>::get(&multisig_address, proposal_id).unwrap();
		assert_eq!(proposal.status, ProposalStatus::Approved);

		// Deposit should still be reserved (not returned until execute)
		assert!(Balances::reserved_balance(bob()) > 0);

		// Check ProposalReadyToExecute event
		System::assert_has_event(
			Event::ProposalReadyToExecute {
				multisig_address: multisig_address.clone(),
				proposal_id,
				approvals_count: 2,
			}
			.into(),
		);

		// Now any signer can execute
		assert_ok!(Multisig::execute(
			RuntimeOrigin::signed(charlie()),
			multisig_address.clone(),
			proposal_id,
			stored_runtime_call(&multisig_address, proposal_id)
		));

		// Now proposal is removed
		assert!(crate::Proposals::<Test>::get(&multisig_address, proposal_id).is_none());

		// Deposit returned
		assert_eq!(Balances::reserved_balance(bob()), 0);

		// Check execution event
		System::assert_has_event(
			Event::ProposalExecuted {
				multisig_address,
				proposal_id,
				proposer: bob(),
				call: call.to_vec(),
				approvers: vec![bob(), charlie()],
				result: Ok(()),
			}
			.into(),
		);
	});
}

#[test]
fn approve_fails_on_call_mismatch() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		let creator = alice();
		let signers = vec![bob(), charlie()];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(creator.clone()),
			signers.clone(),
			2,
			0
		));

		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		let call = make_call(vec![1, 2, 3]);
		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(bob()),
			multisig_address.clone(),
			call.clone(),
			1000
		));

		let proposal_id = get_last_proposal_id(&multisig_address);

		// Valid signer, valid proposal_id, but a different payload → rejected
		let wrong_call = make_call(vec![9, 9, 9]);
		assert_err_ignore_postinfo!(
			Multisig::approve(
				RuntimeOrigin::signed(charlie()),
				multisig_address.clone(),
				proposal_id,
				wrong_call
			),
			Error::<Test>::CallMismatch
		);

		// No approval was recorded and status is unchanged
		let proposal = crate::Proposals::<Test>::get(&multisig_address, proposal_id).unwrap();
		assert_eq!(proposal.approvals, vec![bob()]);
		assert_eq!(proposal.status, ProposalStatus::Active);
	});
}

#[test]
fn approve_fails_when_call_matches_other_proposal() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		let creator = alice();
		let signers = vec![bob(), charlie()];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(creator.clone()),
			signers.clone(),
			2,
			0
		));

		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		// Two proposals with different payloads
		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(bob()),
			multisig_address.clone(),
			make_call(vec![1]),
			1000
		));
		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(bob()),
			multisig_address.clone(),
			make_call(vec![2]),
			1000
		));

		// Approving proposal 0 with proposal 1's payload must fail — index and
		// payload must match together
		assert_err_ignore_postinfo!(
			Multisig::approve(
				RuntimeOrigin::signed(charlie()),
				multisig_address.clone(),
				0,
				stored_call(&multisig_address, 1)
			),
			Error::<Test>::CallMismatch
		);

		// The correct payload for proposal 0 is accepted
		assert_ok!(Multisig::approve(
			RuntimeOrigin::signed(charlie()),
			multisig_address.clone(),
			0,
			stored_call(&multisig_address, 0)
		));
	});
}

// ==================== CANCELLATION TESTS ====================

#[test]
fn cancel_works() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		let creator = alice();
		let signers = vec![bob(), charlie()];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(creator.clone()),
			signers.clone(),
			2,
			0
		));

		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		let proposer = bob();
		let call = make_call(vec![1, 2, 3]);
		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(proposer.clone()),
			multisig_address.clone(),
			call.clone(),
			1000
		));

		let proposal_id = get_last_proposal_id(&multisig_address);

		// Cancel the proposal - immediately removes and returns deposit
		assert_ok!(Multisig::cancel(
			RuntimeOrigin::signed(proposer.clone()),
			multisig_address.clone(),
			proposal_id
		));

		// Proposal should be immediately removed from storage
		assert!(crate::Proposals::<Test>::get(&multisig_address, proposal_id).is_none());

		// Deposit should be returned immediately
		assert_eq!(Balances::reserved_balance(proposer.clone()), 0);

		// Check event
		System::assert_last_event(
			Event::ProposalCancelled { multisig_address, proposer, proposal_id }.into(),
		);
	});
}

#[test]
fn cancel_fails_if_already_executed() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		let creator = alice();
		let signers = vec![bob(), charlie()];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(creator.clone()),
			signers.clone(),
			2,
			0
		));

		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		let call = make_call(vec![1, 2, 3]);
		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(bob()),
			multisig_address.clone(),
			call.clone(),
			1000
		));

		let proposal_id = get_last_proposal_id(&multisig_address);

		// Approve (reaches threshold → Approved)
		assert_ok!(Multisig::approve(
			RuntimeOrigin::signed(charlie()),
			multisig_address.clone(),
			proposal_id,
			stored_call(&multisig_address, proposal_id)
		));

		// Execute (removes proposal from storage)
		assert_ok!(Multisig::execute(
			RuntimeOrigin::signed(charlie()),
			multisig_address.clone(),
			proposal_id,
			stored_runtime_call(&multisig_address, proposal_id)
		));

		// Try to cancel executed proposal (already removed, so ProposalNotFound)
		assert_err_ignore_postinfo(
			Multisig::cancel(RuntimeOrigin::signed(bob()), multisig_address.clone(), proposal_id),
			Error::<Test>::ProposalNotFound.into(),
		);
	});
}

// ==================== DEPOSIT RECOVERY TESTS ====================

#[test]
fn remove_expired_works_after_grace_period() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		let creator = alice();
		let signers = vec![bob(), charlie()];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(creator.clone()),
			signers.clone(),
			2,
			0
		));

		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		let call = make_call(vec![1, 2, 3]);
		let expiry = 100;
		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(bob()),
			multisig_address.clone(),
			call.clone(),
			expiry
		));

		let proposal_id = get_last_proposal_id(&multisig_address);

		// Move past expiry + grace period (100 blocks)
		System::set_block_number(expiry + 101);

		// Any signer can remove after grace period (charlie is a signer)
		assert_ok!(Multisig::remove_expired(
			RuntimeOrigin::signed(charlie()),
			multisig_address.clone(),
			proposal_id
		));

		// Proposal should be gone
		assert!(!crate::Proposals::<Test>::contains_key(&multisig_address, proposal_id));

		// Deposit should be returned to proposer
		assert_eq!(Balances::reserved_balance(bob()), 0);
	});
}

#[test]
fn executed_proposals_removed_from_storage() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		let creator = alice();
		let signers = vec![bob(), charlie()];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(creator.clone()),
			signers.clone(),
			2,
			0
		));

		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		let call = make_call(vec![1, 2, 3]);
		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(bob()),
			multisig_address.clone(),
			call.clone(),
			1000
		));

		let proposal_id = get_last_proposal_id(&multisig_address);

		// Approve → Approved
		assert_ok!(Multisig::approve(
			RuntimeOrigin::signed(charlie()),
			multisig_address.clone(),
			proposal_id,
			stored_call(&multisig_address, proposal_id)
		));

		// Execute → removed from storage, deposit returned
		assert_ok!(Multisig::execute(
			RuntimeOrigin::signed(bob()),
			multisig_address.clone(),
			proposal_id,
			stored_runtime_call(&multisig_address, proposal_id)
		));

		// Proposal should be removed
		assert!(crate::Proposals::<Test>::get(&multisig_address, proposal_id).is_none());

		// Deposit should be returned
		assert_eq!(Balances::reserved_balance(bob()), 0);

		// Trying to remove again should fail
		assert_err_ignore_postinfo(
			Multisig::remove_expired(
				RuntimeOrigin::signed(charlie()),
				multisig_address.clone(),
				proposal_id,
			),
			Error::<Test>::ProposalNotFound.into(),
		);
	});
}

#[test]
fn remove_expired_fails_for_non_signer() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		let creator = alice();
		let signers = vec![bob(), charlie()];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(creator.clone()),
			signers.clone(),
			2,
			0
		));

		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		let call = make_call(vec![1, 2, 3]);
		let expiry = 1000;
		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(bob()),
			multisig_address.clone(),
			call.clone(),
			expiry
		));

		let proposal_id = get_last_proposal_id(&multisig_address);

		// Move past expiry
		System::set_block_number(expiry + 1);

		// Dave is not a signer, should fail
		assert_err_ignore_postinfo(
			Multisig::remove_expired(
				RuntimeOrigin::signed(dave()),
				multisig_address.clone(),
				proposal_id,
			),
			Error::<Test>::NotASigner.into(),
		);

		// But charlie (who is a signer) can do it
		assert_ok!(Multisig::remove_expired(
			RuntimeOrigin::signed(charlie()),
			multisig_address.clone(),
			proposal_id
		));
	});
}

#[test]
fn remove_expired_works_for_approved_expired_proposal() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		let creator = alice();
		let signers = vec![bob(), charlie()];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(creator.clone()),
			signers.clone(),
			2,
			0
		));

		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		let call = make_call(vec![1, 2, 3]);
		let expiry = 100;
		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(bob()),
			multisig_address.clone(),
			call.clone(),
			expiry
		));

		let proposal_id = get_last_proposal_id(&multisig_address);

		// Charlie approves → status becomes Approved
		assert_ok!(Multisig::approve(
			RuntimeOrigin::signed(charlie()),
			multisig_address.clone(),
			proposal_id,
			stored_call(&multisig_address, proposal_id)
		));

		let proposal = Proposals::<Test>::get(&multisig_address, proposal_id).unwrap();
		assert_eq!(proposal.status, ProposalStatus::Approved);

		// Move past expiry - proposal can no longer be executed
		System::set_block_number(expiry + 1);

		// Any signer (charlie, not proposer) can remove expired Approved proposal
		// This unblocks deposits and enables multisig dissolution when proposer unavailable
		assert_ok!(Multisig::remove_expired(
			RuntimeOrigin::signed(charlie()),
			multisig_address.clone(),
			proposal_id
		));

		// Proposal should be gone
		assert!(!Proposals::<Test>::contains_key(&multisig_address, proposal_id));

		// Deposit returned to proposer (bob)
		assert_eq!(Balances::reserved_balance(bob()), 0);
	});
}

#[test]
fn claim_deposits_works_for_approved_expired_proposals() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		let creator = alice();
		let signers = vec![bob(), charlie()];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(creator.clone()),
			signers.clone(),
			2,
			0
		));

		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		// Bob creates 2 proposals
		for i in 0..2 {
			let call = make_call(vec![i as u8; 32]);
			assert_ok!(Multisig::propose(
				RuntimeOrigin::signed(bob()),
				multisig_address.clone(),
				call,
				100
			));
		}

		// Charlie approves both → Approved
		for proposal_id in 0..=1 {
			assert_ok!(Multisig::approve(
				RuntimeOrigin::signed(charlie()),
				multisig_address.clone(),
				proposal_id,
				stored_call(&multisig_address, proposal_id)
			));
		}

		// Move past expiry
		System::set_block_number(201);

		// Bob (proposer) claims deposits from expired Approved proposals
		assert_ok!(Multisig::claim_deposits(
			RuntimeOrigin::signed(bob()),
			multisig_address.clone()
		));

		// All deposits returned
		assert_eq!(Balances::reserved_balance(bob()), 0);

		// Proposals removed
		assert!(Proposals::<Test>::get(&multisig_address, 0).is_none());
		assert!(Proposals::<Test>::get(&multisig_address, 1).is_none());
	});
}

#[test]
fn remove_expired_unblocks_undecodable_approved_proposal() {
	// Calls are now decoded at propose time for ALL multisigs (not just high-security).
	// This test verifies that invalid call bytes are rejected at propose time.
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		let creator = alice();
		let signers = vec![bob(), charlie()];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(creator.clone()),
			signers.clone(),
			2,
			0
		));

		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		// Invalid call bytes - will fail decode at propose time (not execute)
		let undecodable_call: crate::BoundedCallOf<Test> = vec![0xffu8; 32].try_into().unwrap();
		let expiry = 100;
		assert_err_ignore_postinfo(
			Multisig::propose(
				RuntimeOrigin::signed(bob()),
				multisig_address.clone(),
				undecodable_call,
				expiry,
			),
			Error::<Test>::InvalidCall.into(),
		);

		// No proposal was created
		assert!(!Proposals::<Test>::contains_key(&multisig_address, 0));

		// No deposit was reserved (proposal failed before that)
		assert_eq!(Balances::reserved_balance(bob()), 0);
	});
}

fn nested_batch_all_call(depth: usize) -> RuntimeCall {
	let mut call = RuntimeCall::System(frame_system::Call::remark { remark: Vec::new() });
	for _ in 0..depth {
		call = RuntimeCall::Utility(pallet_utility::Call::batch_all { calls: vec![call] });
	}
	call
}

/// `propose` must reserve the one codec-depth level consumed when the accepted
/// call is later carried inside `Multisig::execute`'s `Box<RuntimeCall>`.
#[test]
fn proposal_depth_boundary_remains_executable() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);
		set_max_inner_call_weight(Weight::from_parts(u64::MAX, u64::MAX));

		let signers = vec![bob(), charlie()];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(alice()),
			signers.clone(),
			2,
			0,
		));
		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		let accepted = nested_batch_all_call(crate::MAX_MULTISIG_CALL_DEPTH as usize);
		let accepted_bytes: crate::BoundedCallOf<Test> = accepted.encode().try_into().unwrap();
		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(bob()),
			multisig_address.clone(),
			accepted_bytes.clone(),
			100,
		));

		let execute = RuntimeCall::Multisig(crate::Call::execute {
			multisig_address: multisig_address.clone(),
			proposal_id: 0,
			call: Box::new(accepted.clone()),
		});
		let execute_bytes = execute.encode();
		assert!(
			RuntimeCall::decode_all_with_depth_limit(
				frame_support::MAX_EXTRINSIC_DEPTH,
				&mut &execute_bytes[..],
			)
			.is_ok(),
			"an accepted proposal must fit inside a depth-limited execute call",
		);

		assert_ok!(Multisig::approve(
			RuntimeOrigin::signed(charlie()),
			multisig_address.clone(),
			0,
			accepted_bytes,
		));
		// The call is dispatched: `batch_all` refuses the `batch_all` nested in it.
		assert_err_ignore_postinfo(
			Multisig::execute(
				RuntimeOrigin::signed(bob()),
				multisig_address.clone(),
				0,
				Box::new(accepted),
			),
			frame_system::Error::<Test>::CallFiltered.into(),
		);

		let rejected = nested_batch_all_call(crate::MAX_MULTISIG_CALL_DEPTH as usize + 1);
		let rejected_bytes: crate::BoundedCallOf<Test> = rejected.encode().try_into().unwrap();
		assert_err_ignore_postinfo(
			Multisig::propose(RuntimeOrigin::signed(bob()), multisig_address, rejected_bytes, 100),
			Error::<Test>::InvalidCall.into(),
		);

		reset_max_inner_call_weight();
	});
}

/// A canonical but deeply nested call must be rejected at `propose` by the inner
/// decode depth limit, not accepted and later trapped during block construction.
///
/// Each `Utility::batch_all` wrapper is three bytes in this mock runtime
/// (RuntimeCall::Utility = pallet index 6, batch_all = call index 2, compact
/// vec-length 1 = 0x04). The terminal `System::remark { remark: vec![] }` is
/// three bytes (0, 0, 0). The payload is well under `MaxCallSize` (1024) yet
/// nests far deeper than `MAX_MULTISIG_CALL_DEPTH`, so the outer extrinsic depth
/// limiter (which only sees opaque bytes) never rejects it.
#[test]
fn propose_rejects_deeply_nested_call_via_depth_limit() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		let signers = vec![bob(), charlie()];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(alice()),
			signers.clone(),
			2,
			0
		));
		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		// 340 wrappers => 340 * 3 + 3 = 1023 bytes <= MaxCallSize (1024), depth >> 256.
		let mut poison = Vec::with_capacity(1023);
		for _ in 0..340 {
			poison.extend_from_slice(&[6u8, 2, 4]);
		}
		poison.extend_from_slice(&[0u8, 0, 0]);
		assert!(poison.len() <= <Test as crate::Config>::MaxCallSize::get() as usize);
		let poison_call: crate::BoundedCallOf<Test> = poison.try_into().unwrap();

		assert_err_ignore_postinfo(
			Multisig::propose(
				RuntimeOrigin::signed(bob()),
				multisig_address.clone(),
				poison_call,
				100,
			),
			Error::<Test>::InvalidCall.into(),
		);

		// Nothing was stored and no deposit was taken.
		assert!(!Proposals::<Test>::contains_key(&multisig_address, 0));
		assert_eq!(Balances::reserved_balance(bob()), 0);

		// A shallowly nested batch_all (depth well within the limit) still decodes
		// and is accepted, so the depth bound does not reject legitimate nesting.
		let mut shallow = Vec::new();
		for _ in 0..4 {
			shallow.extend_from_slice(&[6u8, 2, 4]);
		}
		shallow.extend_from_slice(&[0u8, 0, 0]);
		let shallow_call: crate::BoundedCallOf<Test> = shallow.try_into().unwrap();
		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(bob()),
			multisig_address,
			shallow_call,
			100,
		));
	});
}

#[test]
fn claim_deposits_works() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		let creator = alice();
		let signers = vec![bob(), charlie()];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(creator.clone()),
			signers.clone(),
			2,
			0
		));

		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		// Bob creates 3 proposals
		for i in 0..3 {
			let call = make_call(vec![i as u8; 32]);
			assert_ok!(Multisig::propose(
				RuntimeOrigin::signed(bob()),
				multisig_address.clone(),
				call,
				100
			));
		}

		// All reserved
		assert_eq!(Balances::reserved_balance(bob()), 300); // 3 * 100

		// Move past expiry + grace period
		System::set_block_number(201);

		// Bob claims all deposits at once
		assert_ok!(Multisig::claim_deposits(
			RuntimeOrigin::signed(bob()),
			multisig_address.clone()
		));

		// All deposits returned
		assert_eq!(Balances::reserved_balance(bob()), 0);

		// Check event
		System::assert_has_event(
			Event::DepositsClaimed {
				multisig_address,
				claimer: bob(),
				total_returned: 300,
				proposals_removed: 3,
			}
			.into(),
		);
	});
}

#[test]
fn claim_deposits_fails_for_non_signer() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		let creator = alice();
		let signers = vec![bob(), charlie()];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(creator.clone()),
			signers.clone(),
			2,
			0
		));

		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(bob()),
			multisig_address.clone(),
			make_call(vec![1, 2, 3]),
			100
		));

		System::set_block_number(201);

		assert_err_ignore_postinfo(
			Multisig::claim_deposits(RuntimeOrigin::signed(dave()), multisig_address.clone()),
			Error::<Test>::NotASigner.into(),
		);

		assert!(Proposals::<Test>::contains_key(&multisig_address, 0));
		assert_eq!(Balances::reserved_balance(bob()), 100);
	});
}

// ==================== HELPER FUNCTION TESTS ====================

#[test]
fn derive_multisig_address_is_deterministic() {
	new_test_ext().execute_with(|| {
		let signers = vec![bob(), charlie(), dave()];
		let threshold = 2;
		let nonce = 42;

		let address1 = Multisig::derive_multisig_address(&signers, threshold, nonce);
		let address2 = Multisig::derive_multisig_address(&signers, threshold, nonce);

		assert_eq!(address1, address2);
	});
}

#[test]
fn derive_multisig_address_different_for_different_nonce() {
	new_test_ext().execute_with(|| {
		let signers = vec![bob(), charlie(), dave()];
		let threshold = 2;

		let address1 = Multisig::derive_multisig_address(&signers, threshold, 0);
		let address2 = Multisig::derive_multisig_address(&signers, threshold, 1);

		assert_ne!(address1, address2);
	});
}

#[test]
fn is_signer_works() {
	new_test_ext().execute_with(|| {
		let signers = vec![bob(), charlie()];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(alice()),
			signers.clone(),
			2,
			0
		));

		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		assert!(Multisig::is_signer(&multisig_address, &bob()));
		assert!(Multisig::is_signer(&multisig_address, &charlie()));
		assert!(!Multisig::is_signer(&multisig_address, &dave()));
	});
}

#[test]
fn too_many_proposals_in_storage_fails() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		let creator = alice();
		let signers = vec![bob(), charlie()];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(creator.clone()),
			signers.clone(),
			2,
			0
		));
		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		// MaxTotal = 20, 2 signers = 10 each
		// Executed/Cancelled proposals are auto-removed, so only Active count toward storage
		// Create 10 active proposals from Bob
		for i in 0..10 {
			let call = make_call(vec![i as u8]);
			assert_ok!(Multisig::propose(
				RuntimeOrigin::signed(bob()),
				multisig_address.clone(),
				call.clone(),
				1000
			));
		}
		// Bob has 10 active = 10 total (at per-signer limit)

		// Create 10 active proposals from Charlie
		for i in 10..20 {
			let call = make_call(vec![i as u8]);
			assert_ok!(Multisig::propose(
				RuntimeOrigin::signed(charlie()),
				multisig_address.clone(),
				call.clone(),
				1000
			));
		}
		// Charlie has 10 active = 10 total (at per-signer limit)
		// Total: 20 active (AT LIMIT)

		// Try to add 21st - should fail on total limit
		let call = make_call(vec![99]);
		assert_err_ignore_postinfo(
			Multisig::propose(RuntimeOrigin::signed(bob()), multisig_address.clone(), call, 2000),
			Error::<Test>::TooManyProposalsInStorage.into(),
		);
	});
}

#[test]
fn only_active_proposals_remain_in_storage() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		let creator = alice();
		let signers = vec![bob(), charlie()];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(creator.clone()),
			signers.clone(),
			2,
			0
		));
		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		// Test that only Active/Approved proposals remain in storage
		// (Executed/Cancelled are removed)

		// Bob creates 10, approves+executes 5, cancels 1 - only 4 active remain
		for i in 0..10 {
			let call = make_call(vec![i as u8]);
			assert_ok!(Multisig::propose(
				RuntimeOrigin::signed(bob()),
				multisig_address.clone(),
				call.clone(),
				1000
			));

			if i < 5 {
				let id = get_last_proposal_id(&multisig_address);
				// Approve → Approved
				assert_ok!(Multisig::approve(
					RuntimeOrigin::signed(charlie()),
					multisig_address.clone(),
					id,
					stored_call(&multisig_address, id)
				));
				// Execute → removed
				assert_ok!(Multisig::execute(
					RuntimeOrigin::signed(charlie()),
					multisig_address.clone(),
					id,
					stored_runtime_call(&multisig_address, id)
				));
			} else if i == 5 {
				let id = get_last_proposal_id(&multisig_address);
				assert_ok!(Multisig::cancel(
					RuntimeOrigin::signed(bob()),
					multisig_address.clone(),
					id
				));
			}
		}
		// Bob now has 4 Active in storage (i=6,7,8,9), 5 executed + 1 cancelled were removed

		// Bob can create 6 more to reach his per-signer limit (10)
		for i in 10..16 {
			assert_ok!(Multisig::propose(
				RuntimeOrigin::signed(bob()),
				multisig_address.clone(),
				make_call(vec![i]),
				2000
			));
		}
		// Bob: 10 Active (at per-signer limit: 20 total / 2 signers = 10 per signer)

		// Bob cannot create 11th (exceeds per-signer limit)
		assert_err_ignore_postinfo(
			Multisig::propose(
				RuntimeOrigin::signed(bob()),
				multisig_address.clone(),
				make_call(vec![99]),
				3000,
			),
			Error::<Test>::TooManyProposalsPerSigner.into(),
		);
	});
}

#[test]
fn per_signer_limit_blocks_new_proposals_until_cleanup() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		let creator = alice();
		let signers = vec![bob(), charlie()];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(creator.clone()),
			signers.clone(),
			2,
			0
		));
		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		// Bob creates 10 proposals, all expire at block 100 (at per-signer limit)
		for i in 0..10 {
			assert_ok!(Multisig::propose(
				RuntimeOrigin::signed(bob()),
				multisig_address.clone(),
				make_call(vec![i]),
				100
			));
		}
		// Bob: 10 Active (at per-signer limit: 20 total / 2 signers = 10 per signer)

		// Bob cannot create more (at limit)
		assert_err_ignore_postinfo(
			Multisig::propose(
				RuntimeOrigin::signed(bob()),
				multisig_address.clone(),
				make_call(vec![99]),
				200,
			),
			Error::<Test>::TooManyProposalsPerSigner.into(),
		);

		// Move past expiry
		System::set_block_number(101);

		// propose() no longer auto-cleans, so Bob is still blocked
		assert_err_ignore_postinfo(
			Multisig::propose(
				RuntimeOrigin::signed(bob()),
				multisig_address.clone(),
				make_call(vec![99]),
				200,
			),
			Error::<Test>::TooManyProposalsPerSigner.into(),
		);

		// Bob must explicitly claim deposits to free space
		assert_ok!(Multisig::claim_deposits(
			RuntimeOrigin::signed(bob()),
			multisig_address.clone(),
		));

		// Now Bob can create new
		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(bob()),
			multisig_address.clone(),
			make_call(vec![99]),
			200
		));

		// Verify: old expired removed by claim_deposits, plus the new one
		let count = crate::Proposals::<Test>::iter_prefix(&multisig_address).count();
		assert_eq!(count, 1);
	});
}

#[test]
fn propose_fails_with_expiry_in_past() {
	new_test_ext().execute_with(|| {
		System::set_block_number(100);

		let creator = alice();
		let signers = vec![bob(), charlie()];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(creator.clone()),
			signers.clone(),
			2,
			0
		));

		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		let call = make_call(vec![1, 2, 3]);

		// Try to create proposal with expiry in the past (< current_block)
		assert_err_ignore_postinfo(
			Multisig::propose(
				RuntimeOrigin::signed(bob()),
				multisig_address.clone(),
				call.clone(),
				50,
			),
			Error::<Test>::ExpiryInPast.into(),
		);

		// Try with expiry equal to current block (not > current_block)
		assert_err_ignore_postinfo(
			Multisig::propose(
				RuntimeOrigin::signed(bob()),
				multisig_address.clone(),
				call.clone(),
				100,
			),
			Error::<Test>::ExpiryInPast.into(),
		);

		// Valid: expiry in the future
		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(bob()),
			multisig_address.clone(),
			call,
			101
		));
	});
}

#[test]
fn propose_fails_with_expiry_too_far() {
	new_test_ext().execute_with(|| {
		System::set_block_number(100);

		let creator = alice();
		let signers = vec![bob(), charlie()];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(creator.clone()),
			signers.clone(),
			2,
			0
		));

		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		let call = make_call(vec![1, 2, 3]);

		// MaxExpiryDurationParam = 10000 blocks (from mock.rs)
		// Current block = 100
		// Max allowed expiry = 100 + 10000 = 10100

		// Try to create proposal with expiry too far in the future
		assert_err_ignore_postinfo(
			Multisig::propose(
				RuntimeOrigin::signed(bob()),
				multisig_address.clone(),
				call.clone(),
				10101,
			),
			Error::<Test>::ExpiryTooFar.into(),
		);

		// Try with expiry way beyond the limit
		assert_err_ignore_postinfo(
			Multisig::propose(
				RuntimeOrigin::signed(bob()),
				multisig_address.clone(),
				call.clone(),
				20000,
			),
			Error::<Test>::ExpiryTooFar.into(),
		);

		// Valid: expiry exactly at max allowed
		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(bob()),
			multisig_address.clone(),
			call.clone(),
			10100
		));

		// Move to next block and try again
		System::set_block_number(101);
		// Now max allowed = 101 + 10000 = 10101
		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(bob()),
			multisig_address.clone(),
			call,
			10101
		));
	});
}

#[test]
fn propose_charges_correct_fee_with_signer_factor() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		let creator = alice();
		// 3 Signers: Bob, Charlie, Dave
		let signers = vec![bob(), charlie(), dave()];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(creator.clone()),
			signers.clone(),
			2,
			0
		));

		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		let proposer = bob();
		let call = make_call(vec![1, 2, 3]);
		let initial_balance = Balances::free_balance(proposer.clone());

		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(proposer.clone()),
			multisig_address,
			call,
			1000
		));

		// ProposalFeeParam = 999
		// SignerStepFactor = 1%
		// Signers = 3
		// Calculation: 999 + floor(1% * 999 * 3) = 999 + floor(29.97) = 999 + 29 = 1028
		let expected_fee = 1028;
		let deposit = 100; // ProposalDepositParam

		assert_eq!(
			Balances::free_balance(proposer.clone()),
			initial_balance - deposit - expected_fee
		);
		// Fee is burned (reduces total issuance)
	});
}

#[test]
fn fee_calculation_order_of_operations_is_correct() {
	// This test verifies that the fee calculation uses the correct order of operations:
	// Fee = Base + floor(StepFactor * Base * SignerCount)
	//
	// The WRONG formula would be:
	// Fee = Base + floor(StepFactor * Base) * SignerCount
	//
	// The difference matters when floor(StepFactor * Base) truncates.
	// Example with base=99, factor=1%, signers=100:
	//   Wrong:   99 + floor(0.99) * 100 = 99 + 0 * 100 = 99  (no increase!)
	//   Correct: 99 + floor(0.99 * 100) = 99 + floor(99) = 198
	use sp_runtime::Permill;

	// Test case where early floor truncation would cause loss of precision
	let base_fee: u128 = 99;
	let step_factor = Permill::from_percent(1); // 1%
	let signers_count: u128 = 100;

	// WRONG way (early floor truncation):
	let wrong_per_signer = step_factor.mul_floor(base_fee); // floor(0.99) = 0
	let wrong_total_increase = wrong_per_signer.saturating_mul(signers_count); // 0 * 100 = 0
	let wrong_fee = base_fee.saturating_add(wrong_total_increase); // 99 + 0 = 99

	// CORRECT way (multiply first, then floor):
	let multiplier = base_fee.saturating_mul(signers_count); // 99 * 100 = 9900
	let correct_total_increase = step_factor.mul_floor(multiplier); // floor(1% * 9900) = 99
	let correct_fee = base_fee.saturating_add(correct_total_increase); // 99 + 99 = 198

	// Verify the formulas produce different results
	assert_eq!(wrong_fee, 99, "Wrong formula should give 99");
	assert_eq!(correct_fee, 198, "Correct formula should give 198");
	assert_ne!(wrong_fee, correct_fee, "The two formulas should differ for this input");
}

#[test]
fn propose_charges_correct_fee_with_max_signers() {
	// Integration test with max signers to verify fee scaling works correctly
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		let creator = alice();
		// Use max signers (10) to maximize the fee increase
		let signers = vec![
			bob(),
			charlie(),
			dave(),
			account_id(5),
			account_id(6),
			account_id(7),
			account_id(8),
			account_id(9),
			account_id(10),
			account_id(11),
		];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(creator.clone()),
			signers.clone(),
			5,
			0
		));

		let multisig_address = Multisig::derive_multisig_address(&signers, 5, 0);

		let proposer = bob();
		let call = make_call(vec![1, 2, 3]);
		let initial_balance = Balances::free_balance(proposer.clone());

		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(proposer.clone()),
			multisig_address,
			call,
			1000
		));

		// ProposalFeeParam = 999
		// SignerStepFactor = 1% (Permill::from_parts(10_000))
		// Signers = 10
		//
		// Correct calculation: 999 + floor(1% * 999 * 10) = 999 + floor(99.9) = 999 + 99 = 1098
		let expected_fee = 1098;
		let deposit = 100; // ProposalDepositParam

		assert_eq!(
			Balances::free_balance(proposer.clone()),
			initial_balance - deposit - expected_fee
		);
	});
}

#[test]
fn per_signer_proposal_limit_enforced() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);
		let creator = alice();
		let signers = vec![bob(), charlie()];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(creator.clone()),
			signers.clone(),
			2,
			0
		));
		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		// MaxTotalProposalsInStorage = 20
		// With 2 signers, each can have max 20/2 = 10 proposals
		// Only Active proposals count (Executed/Cancelled auto-removed)

		// Bob creates 10 active proposals (at per-signer limit)
		for i in 0..10 {
			assert_ok!(Multisig::propose(
				RuntimeOrigin::signed(bob()),
				multisig_address.clone(),
				make_call(vec![i]),
				1000
			));
		}

		// Bob at limit - tries to create 11th
		assert_err_ignore_postinfo(
			Multisig::propose(
				RuntimeOrigin::signed(bob()),
				multisig_address.clone(),
				make_call(vec![99]),
				2000,
			),
			Error::<Test>::TooManyProposalsPerSigner.into(),
		);

		// But Charlie can still create (independent limit)
		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(charlie()),
			multisig_address.clone(),
			make_call(vec![100]),
			2000
		));
	});
}

#[test]
fn propose_with_threshold_one_sets_approved() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		let creator = alice();
		let signers = vec![alice(), bob(), charlie()];
		let threshold = 1; // Only 1 approval needed

		// Create multisig with threshold=1
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(creator.clone()),
			signers.clone(),
			threshold,
			0
		));

		let multisig_address = Multisig::derive_multisig_address(&signers, threshold, 0);

		// Fund multisig account for balance transfer
		<pallet_balances::Pallet<Test> as Mutate<_>>::mint_into(&multisig_address, 50000).unwrap();

		let initial_dave_balance = Balances::free_balance(dave());

		// Alice proposes a transfer - threshold=1, so immediately Approved
		let transfer_call = RuntimeCall::Balances(pallet_balances::Call::transfer_keep_alive {
			dest: dave(),
			value: 1000,
		});

		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(alice()),
			multisig_address.clone(),
			transfer_call.encode().try_into().unwrap(),
			100
		));

		let proposal_id = 0;

		// Proposal should be Approved (not executed yet)
		let proposal = Proposals::<Test>::get(&multisig_address, proposal_id).unwrap();
		assert_eq!(proposal.status, ProposalStatus::Approved);

		// Transfer hasn't happened yet
		assert_eq!(Balances::free_balance(dave()), initial_dave_balance);

		// Check ProposalReadyToExecute event
		System::assert_has_event(
			Event::ProposalReadyToExecute {
				multisig_address: multisig_address.clone(),
				proposal_id,
				approvals_count: 1,
			}
			.into(),
		);

		// Any signer can now execute
		assert_ok!(Multisig::execute(
			RuntimeOrigin::signed(bob()),
			multisig_address.clone(),
			proposal_id,
			stored_runtime_call(&multisig_address, proposal_id)
		));

		// Now the transfer happened
		assert_eq!(Balances::free_balance(dave()), initial_dave_balance + 1000);

		// Proposal removed, deposit returned
		assert!(Proposals::<Test>::get(&multisig_address, proposal_id).is_none());
		let alice_reserved = Balances::reserved_balance(alice());
		assert_eq!(alice_reserved, 0); // ProposalDeposit returned after execution
	});
}

#[test]
fn propose_with_threshold_two_waits_for_approval() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		let creator = alice();
		let signers = vec![alice(), bob(), charlie()];
		let threshold = 2; // Need 2 approvals

		// Create multisig with threshold=2
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(creator.clone()),
			signers.clone(),
			threshold,
			0
		));

		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		// Fund multisig account
		<pallet_balances::Pallet<Test> as Mutate<_>>::mint_into(&multisig_address, 50000).unwrap();

		let initial_dave_balance = Balances::free_balance(dave());

		// Alice proposes a transfer - should NOT execute yet
		let transfer_call = RuntimeCall::Balances(pallet_balances::Call::transfer_keep_alive {
			dest: dave(),
			value: 1000,
		});

		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(alice()),
			multisig_address.clone(),
			transfer_call.encode().try_into().unwrap(),
			100
		));

		let proposal_id = 0;

		// Verify the proposal still exists (waiting for more approvals)
		let proposal = Proposals::<Test>::get(&multisig_address, proposal_id).unwrap();
		assert_eq!(proposal.status, ProposalStatus::Active);
		assert_eq!(proposal.approvals.len(), 1); // Only Alice so far

		// Verify the transfer did NOT happen yet
		assert_eq!(Balances::free_balance(dave()), initial_dave_balance);

		// Bob approves - threshold=2 reached → Approved
		assert_ok!(Multisig::approve(
			RuntimeOrigin::signed(bob()),
			multisig_address.clone(),
			proposal_id,
			stored_call(&multisig_address, proposal_id)
		));

		// Proposal should be Approved but NOT removed
		let proposal = Proposals::<Test>::get(&multisig_address, proposal_id).unwrap();
		assert_eq!(proposal.status, ProposalStatus::Approved);

		// Transfer NOT yet happened
		assert_eq!(Balances::free_balance(dave()), initial_dave_balance);

		// Now execute
		assert_ok!(Multisig::execute(
			RuntimeOrigin::signed(charlie()),
			multisig_address.clone(),
			proposal_id,
			stored_runtime_call(&multisig_address, proposal_id)
		));

		// Now proposal removed and transfer happened
		assert!(Proposals::<Test>::get(&multisig_address, proposal_id).is_none());
		assert_eq!(Balances::free_balance(dave()), initial_dave_balance + 1000);
	});
}

#[test]
fn no_auto_cleanup_on_propose_approve_cancel() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		let creator = alice();
		let signers = vec![alice(), bob(), charlie()];
		let threshold = 3; // Need all 3 signers - prevents auto-execution during test

		// Create multisig
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(creator.clone()),
			signers.clone(),
			threshold,
			0
		));

		let multisig_address = Multisig::derive_multisig_address(&signers, 3, 0);

		// Create two proposals
		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(alice()),
			multisig_address.clone(),
			make_call(vec![1]),
			100 // expires at block 100
		));

		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(bob()),
			multisig_address.clone(),
			make_call(vec![2]),
			200 // expires at block 200
		));

		// Verify both proposals exist
		assert!(Proposals::<Test>::get(&multisig_address, 0).is_some());
		assert!(Proposals::<Test>::get(&multisig_address, 1).is_some());

		// Move time forward past first proposal expiry
		System::set_block_number(101);

		// approve() does NOT auto-cleanup
		assert_ok!(Multisig::approve(
			RuntimeOrigin::signed(charlie()),
			multisig_address.clone(),
			1,
			stored_call(&multisig_address, 1)
		));
		assert!(Proposals::<Test>::get(&multisig_address, 0).is_some()); // expired but still there

		// propose() does NOT auto-cleanup either
		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(alice()),
			multisig_address.clone(),
			make_call(vec![3]),
			150
		));
		// Proposal #0 still exists - not auto-cleaned
		assert!(Proposals::<Test>::get(&multisig_address, 0).is_some());
		assert!(Proposals::<Test>::get(&multisig_address, 1).is_some());
		assert!(Proposals::<Test>::get(&multisig_address, 2).is_some());

		// cancel() does NOT auto-cleanup
		System::set_block_number(151);
		assert_ok!(Multisig::cancel(RuntimeOrigin::signed(bob()), multisig_address.clone(), 1));
		assert!(Proposals::<Test>::get(&multisig_address, 1).is_none()); // cancelled
		assert!(Proposals::<Test>::get(&multisig_address, 0).is_some()); // expired, still there
		assert!(Proposals::<Test>::get(&multisig_address, 2).is_some()); // expired, still there

		// Only explicit cleanup works: claim_deposits or remove_expired
		assert_ok!(Multisig::claim_deposits(
			RuntimeOrigin::signed(alice()),
			multisig_address.clone(),
		));
		// Alice's expired proposals (#0, #2) now cleaned
		assert!(Proposals::<Test>::get(&multisig_address, 0).is_none());
		assert!(Proposals::<Test>::get(&multisig_address, 2).is_none());
	});
}

// ==================== HIGH SECURITY TESTS ====================

#[test]
fn high_security_propose_fails_for_non_whitelisted_call() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		// Create a multisig with account_id(100) as one of signers
		// We'll manually insert it as high-security multisig
		let multisig_address = account_id(100);
		let signers = vec![alice(), bob()];

		Multisigs::<Test>::insert(
			&multisig_address,
			crate::MultisigData {
				creator: alice(),
				signers: signers.try_into().unwrap(),
				threshold: 2,
				proposal_nonce: 0,
				proposals_per_signer: Default::default(),
			},
		);

		// Try to propose a non-whitelisted call (remark without "safe")
		let call = make_call(b"unsafe".to_vec());
		assert_err_ignore_postinfo(
			Multisig::propose(RuntimeOrigin::signed(alice()), multisig_address.clone(), call, 1000),
			Error::<Test>::CallNotAllowedForHighSecurityMultisig.into(),
		);

		// Try to propose a whitelisted call (remark with "safe") - should work
		let call = make_call(b"safe".to_vec());
		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(alice()),
			multisig_address.clone(),
			call,
			1000
		));
	});
}

#[test]
fn normal_multisig_allows_any_call() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		// Create a normal multisig (not high-security)
		let signers = vec![alice(), bob(), charlie()];
		let threshold = 2;
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(alice()),
			signers.clone(),
			threshold,
			0 // nonce
		));

		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		// Any call should work for normal multisig
		let call = make_call(b"anything".to_vec());
		assert_ok!(Multisig::propose(RuntimeOrigin::signed(alice()), multisig_address, call, 1000));
	});
}

// ============================================================================
// Audit Test Coverage (EQ-QNT-MULTISIG-O-09 / Appendix A)
// ============================================================================

/// Test 1: Approving an already-approved proposal should still work and emit correct events
#[test]
fn approve_on_already_approved_proposal_emits_signer_approved_only() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		// Create 2-of-3 multisig
		let signers = vec![alice(), bob(), charlie()];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(alice()),
			signers.clone(),
			2,
			0
		));
		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		// Alice proposes
		let call = make_call(b"test".to_vec());
		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(alice()),
			multisig_address.clone(),
			call,
			1000
		));

		// Bob approves - this reaches threshold (2), status becomes Approved
		assert_ok!(Multisig::approve(
			RuntimeOrigin::signed(bob()),
			multisig_address.clone(),
			0,
			stored_call(&multisig_address, 0)
		));

		// Verify proposal is Approved
		let proposal = Proposals::<Test>::get(&multisig_address, 0).unwrap();
		assert_eq!(proposal.status, ProposalStatus::Approved);

		// Clear events
		System::reset_events();

		// Charlie approves an already-approved proposal
		assert_ok!(Multisig::approve(
			RuntimeOrigin::signed(charlie()),
			multisig_address.clone(),
			0,
			stored_call(&multisig_address, 0)
		));

		// Should emit SignerApproved but NOT ProposalReadyToExecute (already approved)
		let events = System::events();
		let signer_approved_count = events
			.iter()
			.filter(|e| matches!(e.event, RuntimeEvent::Multisig(Event::SignerApproved { .. })))
			.count();
		let ready_to_execute_count = events
			.iter()
			.filter(|e| {
				matches!(e.event, RuntimeEvent::Multisig(Event::ProposalReadyToExecute { .. }))
			})
			.count();

		assert_eq!(signer_approved_count, 1, "Should emit SignerApproved");
		assert_eq!(ready_to_execute_count, 0, "Should NOT emit ProposalReadyToExecute again");
	});
}

/// Test 2: proposal_nonce overflow returns explicit error
#[test]
fn proposal_nonce_overflow_returns_error() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		let signers = vec![alice(), bob()];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(alice()),
			signers.clone(),
			2,
			0
		));
		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		// Manually set proposal_nonce to u32::MAX
		Multisigs::<Test>::mutate(&multisig_address, |maybe_data| {
			if let Some(ref mut data) = maybe_data {
				data.proposal_nonce = u32::MAX;
			}
		});

		// Attempt to propose should fail with ProposalNonceExhausted
		let call = make_call(b"test".to_vec());
		assert_err_ignore_postinfo(
			Multisig::propose(RuntimeOrigin::signed(alice()), multisig_address, call, 1000),
			Error::<Test>::ProposalNonceExhausted.into(),
		);
	});
}

/// Test 3: Execute a proposal that dispatches back into multisig (reentrancy)
#[test]
fn execute_proposal_that_calls_back_into_multisig() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		// Create 1-of-2 multisig so proposals are immediately approved
		let signers = vec![alice(), bob()];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(alice()),
			signers.clone(),
			1,
			0
		));
		let multisig_address = Multisig::derive_multisig_address(&signers, 1, 0);

		// Fund the multisig so it can pay for create_multisig
		Balances::make_free_balance_be(&multisig_address, 100_000);

		// Create a call that will create another multisig (calls back into pallet)
		let inner_call = RuntimeCall::Multisig(crate::Call::create_multisig {
			signers: vec![charlie(), dave()],
			threshold: 2,
			nonce: 99,
		});
		let encoded_call: crate::BoundedCallOf<Test> = inner_call.encode().try_into().unwrap();

		// Propose (immediately Approved since threshold=1)
		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(alice()),
			multisig_address.clone(),
			encoded_call,
			1000
		));

		// Execute - this should work without reentrancy issues
		assert_ok!(Multisig::execute(
			RuntimeOrigin::signed(alice()),
			multisig_address.clone(),
			0,
			stored_runtime_call(&multisig_address, 0)
		));

		// Verify the inner call succeeded - new multisig should exist
		let new_multisig_address = Multisig::derive_multisig_address(&[charlie(), dave()], 2, 99);
		assert!(Multisigs::<Test>::contains_key(&new_multisig_address));
	});
}

/// Test 5: claim_deposits with zero expired proposals succeeds with zero returned
#[test]
fn claim_deposits_with_zero_expired_proposals() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		let signers = vec![alice(), bob()];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(alice()),
			signers.clone(),
			2,
			0
		));
		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		// Create a proposal that is NOT expired
		let call = make_call(b"test".to_vec());
		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(alice()),
			multisig_address.clone(),
			call,
			10000 // expires far in the future
		));

		// claim_deposits should succeed but return 0
		assert_ok!(Multisig::claim_deposits(
			RuntimeOrigin::signed(alice()),
			multisig_address.clone()
		));

		// Check event shows 0 returned
		System::assert_last_event(
			Event::DepositsClaimed {
				multisig_address,
				claimer: alice(),
				total_returned: 0,
				proposals_removed: 0,
			}
			.into(),
		);

		// Proposal should still exist
		assert!(Proposals::<Test>::contains_key(
			Multisig::derive_multisig_address(&signers, 2, 0),
			0
		));
	});
}

/// Test 8: propose does not burn fee if deposit reservation fails
#[test]
fn propose_does_not_burn_fee_if_deposit_fails() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		let signers = vec![alice(), bob()];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(alice()),
			signers.clone(),
			2,
			0
		));
		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		// Give alice exactly enough for fee but not deposit
		// Fee = 999 base + (999 * 2 signers * 1%) = 999 + 19 = 1018 (using mock values)
		// Deposit = 100 (ProposalDepositParam)
		// Total needed = 1118
		// Give her only 1050 (enough for fee, not enough for fee + deposit)
		let fee_only = 1050u128;
		Balances::make_free_balance_be(&alice(), fee_only);

		let initial_balance = Balances::free_balance(alice());

		// Propose should fail
		let call = make_call(b"test".to_vec());
		assert_err_ignore_postinfo(
			Multisig::propose(RuntimeOrigin::signed(alice()), multisig_address, call, 1000),
			Error::<Test>::InsufficientBalance.into(),
		);

		// Check that balance is unchanged (fee was NOT burned)
		// Note: This test will FAIL if the bug exists (fee burned before deposit check)
		assert_eq!(
			Balances::free_balance(alice()),
			initial_balance,
			"Balance should be unchanged - fee should not be burned if deposit fails"
		);
	});
}

/// Test 9: claim_deposits for threshold-1 multisig (1-of-2)
#[test]
fn claim_deposits_threshold_one_multisig() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		// Create 1-of-2 multisig (threshold=1 requires at least 2 signers)
		let signers = vec![alice(), bob()];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(alice()),
			signers.clone(),
			1,
			0
		));
		let multisig_address = Multisig::derive_multisig_address(&signers, 1, 0);

		// Create an expired proposal
		let call = make_call(b"test".to_vec());
		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(alice()),
			multisig_address.clone(),
			call,
			5 // expires at block 5
		));

		// Advance past expiry
		System::set_block_number(10);

		let deposit = 100u128; // ProposalDepositParam
		let balance_before = Balances::free_balance(alice());

		// claim_deposits should work
		assert_ok!(Multisig::claim_deposits(
			RuntimeOrigin::signed(alice()),
			multisig_address.clone()
		));

		// Deposit should be returned
		assert_eq!(Balances::free_balance(alice()), balance_before + deposit);

		// Proposal should be removed
		assert!(!Proposals::<Test>::contains_key(&multisig_address, 0));
	});
}

/// Test 10: DepositsClaimed.total_returned accurately reflects actual deposits
#[test]
fn deposits_claimed_total_returned_is_accurate() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		let signers = vec![alice(), bob()];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(alice()),
			signers.clone(),
			2,
			0
		));
		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		// Create 3 proposals that will expire
		for i in 0..3 {
			let call = make_call(format!("test{}", i).into_bytes());
			assert_ok!(Multisig::propose(
				RuntimeOrigin::signed(alice()),
				multisig_address.clone(),
				call,
				5 // expires at block 5
			));
		}

		// Advance past expiry
		System::set_block_number(10);

		let deposit_per_proposal = 100u128; // ProposalDepositParam
		let expected_total = deposit_per_proposal * 3;

		// claim_deposits
		assert_ok!(Multisig::claim_deposits(
			RuntimeOrigin::signed(alice()),
			multisig_address.clone()
		));

		// Verify event has correct total
		System::assert_last_event(
			Event::DepositsClaimed {
				multisig_address,
				claimer: alice(),
				total_returned: expected_total,
				proposals_removed: 3,
			}
			.into(),
		);
	});
}

/// Test 11: cancel on already-approved proposal works
#[test]
fn cancel_works_on_approved_proposal() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		let signers = vec![alice(), bob(), charlie()];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(alice()),
			signers.clone(),
			2,
			0
		));
		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		// Alice proposes
		let call = make_call(b"test".to_vec());
		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(alice()),
			multisig_address.clone(),
			call,
			1000
		));

		// Bob approves - reaches threshold, status becomes Approved
		assert_ok!(Multisig::approve(
			RuntimeOrigin::signed(bob()),
			multisig_address.clone(),
			0,
			stored_call(&multisig_address, 0)
		));

		// Verify it's approved
		let proposal = Proposals::<Test>::get(&multisig_address, 0).unwrap();
		assert_eq!(proposal.status, ProposalStatus::Approved);

		let deposit = 100u128; // ProposalDepositParam
		let balance_before = Balances::free_balance(alice());

		// Alice (proposer) cancels the approved proposal
		assert_ok!(Multisig::cancel(RuntimeOrigin::signed(alice()), multisig_address.clone(), 0));

		// Proposal should be removed
		assert!(!Proposals::<Test>::contains_key(&multisig_address, 0));

		// Deposit should be returned to proposer
		assert_eq!(Balances::free_balance(alice()), balance_before + deposit);

		// Event emitted
		System::assert_last_event(
			Event::ProposalCancelled { multisig_address, proposer: alice(), proposal_id: 0 }.into(),
		);
	});
}

/// A failed inner call fails `execute` with the same error, and the storage layer of
/// the dispatched extrinsic rolls the proposal removal back: the approved proposal and
/// its deposit stay as they were, and executing again once the call can succeed
/// consumes it.
#[test]
fn execute_keeps_the_proposal_when_the_inner_call_fails() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);
		let signers = vec![alice(), bob()];
		// Threshold 1: the proposal is approved as soon as it is made.
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(alice()),
			signers.clone(),
			1,
			0,
		));
		let multisig_address = Multisig::derive_multisig_address(&signers, 1, 0);
		let _ = Balances::mint_into(&multisig_address, 100);

		// More than the multisig holds.
		let transfer_call = RuntimeCall::Balances(pallet_balances::Call::transfer_keep_alive {
			dest: charlie(),
			value: 1_000_000,
		});
		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(alice()),
			multisig_address.clone(),
			transfer_call.encode().try_into().unwrap(),
			100,
		));
		let proposal = Proposals::<Test>::get(&multisig_address, 0).unwrap();
		assert_eq!(proposal.status, ProposalStatus::Approved);
		let proposer_balance = Balances::free_balance(alice());
		let events = System::events().len();

		// Dispatched as an extrinsic is, so a failure rolls storage back.
		let execute = || {
			RuntimeCall::Multisig(crate::Call::execute {
				multisig_address: multisig_address.clone(),
				proposal_id: 0,
				call: Box::new(transfer_call.clone()),
			})
			.dispatch(RuntimeOrigin::signed(alice()))
		};
		assert_err_ignore_postinfo(
			execute(),
			DispatchError::Token(sp_runtime::TokenError::FundsUnavailable),
		);
		assert_eq!(Proposals::<Test>::get(&multisig_address, 0), Some(proposal.clone()));
		assert_eq!(Multisigs::<Test>::get(&multisig_address).unwrap().active_proposals(), 1);
		assert_eq!(Balances::free_balance(alice()), proposer_balance, "deposit stays reserved");
		assert_eq!(System::events().len(), events, "no ProposalExecuted for a failed call");

		let _ = Balances::mint_into(&multisig_address, 2_000_000);
		assert_ok!(execute());
		assert!(!Proposals::<Test>::contains_key(&multisig_address, 0));
		assert_eq!(Balances::free_balance(alice()), proposer_balance + proposal.deposit);
		System::assert_has_event(
			Event::ProposalExecuted {
				multisig_address,
				proposal_id: 0,
				proposer: alice(),
				call: transfer_call.encode(),
				approvers: vec![alice()],
				result: Ok(()),
			}
			.into(),
		);
	});
}

/// Test that propose rejects calls whose weight exceeds MaxInnerCallWeight.
/// This ensures execute() can safely reserve weight at pre-dispatch time.
#[test]
fn propose_rejects_call_exceeding_max_inner_weight() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);
		let signers = vec![alice(), bob()];

		// Create a multisig
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(alice()),
			signers.clone(),
			2,
			0,
		));
		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		let too_heavy_call = RuntimeCall::HeavyCall(mock_heavy_call::Call::too_heavy {});
		assert!(too_heavy_call
			.get_dispatch_info()
			.call_weight
			.any_gt(DynamicMaxInnerCallWeight::get()));

		let free_before_propose = Balances::free_balance(alice());
		assert_err_ignore_postinfo(
			Multisig::propose(
				RuntimeOrigin::signed(alice()),
				multisig_address.clone(),
				too_heavy_call.encode().try_into().unwrap(),
				100,
			),
			Error::<Test>::CallWeightExceedsLimit.into(),
		);

		assert!(!Proposals::<Test>::contains_key(&multisig_address, 0));
		assert_eq!(Multisigs::<Test>::get(&multisig_address).unwrap().proposal_nonce, 0);
		assert_eq!(Balances::reserved_balance(alice()), 0);
		assert_eq!(Balances::free_balance(alice()), free_before_propose);
	});
}

/// Regression test: propose while non-HS, enable HS, then attempt to execute non-whitelisted
/// proposal. The execute should fail because the HS check is re-run at execute time.
#[test]
fn execute_rejects_non_whitelisted_call_after_hs_enabled() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);
		let signers = vec![alice(), bob()];

		// Create a multisig (not high-security initially)
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(alice()),
			signers.clone(),
			2,
			0,
		));
		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		// Verify multisig is NOT high-security
		assert!(!MockHighSecurity::is_high_security(&multisig_address));

		// Propose a non-whitelisted call (remark with non-"safe" content)
		// This should succeed because the multisig is not HS yet
		let non_whitelisted_call =
			RuntimeCall::System(frame_system::Call::remark { remark: b"not_safe".to_vec() });
		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(alice()),
			multisig_address.clone(),
			non_whitelisted_call.encode().try_into().unwrap(),
			100,
		));

		// Bob approves -> threshold reached, status = Approved
		assert_ok!(Multisig::approve(
			RuntimeOrigin::signed(bob()),
			multisig_address.clone(),
			0,
			stored_call(&multisig_address, 0)
		));

		// Verify proposal is approved and ready to execute
		let proposal = Proposals::<Test>::get(&multisig_address, 0).unwrap();
		assert_eq!(proposal.status, ProposalStatus::Approved);

		// NOW enable high-security on the multisig address
		set_high_security(&multisig_address);
		assert!(MockHighSecurity::is_high_security(&multisig_address));

		// Attempt to execute - should FAIL because:
		// 1. Multisig is now high-security
		// 2. The proposed call is not whitelisted
		let result = Multisig::execute(
			RuntimeOrigin::signed(alice()),
			multisig_address.clone(),
			0,
			stored_runtime_call(&multisig_address, 0),
		);
		assert!(result.is_err());
		let err = result.unwrap_err();
		assert_eq!(err.error, Error::<Test>::CallNotAllowedForHighSecurityMultisig.into());

		// Proposal should still exist (not removed on failure)
		assert!(Proposals::<Test>::contains_key(&multisig_address, 0));
	});
}

/// Test that whitelisted calls CAN still be executed after HS is enabled.
#[test]
fn execute_allows_whitelisted_call_after_hs_enabled() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);
		let signers = vec![alice(), bob()];

		// Create a multisig (not high-security initially)
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(alice()),
			signers.clone(),
			2,
			0,
		));
		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		// Propose a whitelisted call (remark with "safe" content)
		let whitelisted_call =
			RuntimeCall::System(frame_system::Call::remark { remark: b"safe".to_vec() });
		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(alice()),
			multisig_address.clone(),
			whitelisted_call.encode().try_into().unwrap(),
			100,
		));

		// Bob approves
		assert_ok!(Multisig::approve(
			RuntimeOrigin::signed(bob()),
			multisig_address.clone(),
			0,
			stored_call(&multisig_address, 0)
		));

		// Enable high-security
		set_high_security(&multisig_address);

		// Execute should succeed because the call is whitelisted
		assert_ok!(Multisig::execute(
			RuntimeOrigin::signed(alice()),
			multisig_address.clone(),
			0,
			stored_runtime_call(&multisig_address, 0)
		));

		// Proposal should be removed
		assert!(!Proposals::<Test>::contains_key(&multisig_address, 0));
	});
}

/// Test that execute rejects a proposal if MaxInnerCallWeight was lowered after propose
/// (simulates runtime upgrade scenario)
#[test]
fn execute_rejects_call_when_max_weight_lowered_after_propose() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		// Reset to default weight limit
		reset_max_inner_call_weight();

		let signers = vec![alice(), bob()];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(alice()),
			signers.clone(),
			2,
			0,
		));
		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		// Create a call with weight that's currently under the limit
		// System::remark has very low weight, so it passes propose
		let call = RuntimeCall::System(frame_system::Call::remark { remark: b"test".to_vec() });
		let call_weight = call.get_dispatch_info().call_weight;

		// Verify the call is under the current limit
		assert!(!call_weight.any_gt(DynamicMaxInnerCallWeight::get()));

		// Propose succeeds
		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(alice()),
			multisig_address.clone(),
			call.encode().try_into().unwrap(),
			100,
		));

		// Bob approves - proposal is now ready for execution
		assert_ok!(Multisig::approve(
			RuntimeOrigin::signed(bob()),
			multisig_address.clone(),
			0,
			stored_call(&multisig_address, 0)
		));

		// Simulate runtime upgrade that lowers MaxInnerCallWeight to zero
		set_max_inner_call_weight(Weight::zero());

		// Now the call weight exceeds the (lowered) limit
		assert!(call_weight.any_gt(DynamicMaxInnerCallWeight::get()));

		// Execute should fail with CallWeightExceedsLimit
		assert_err_ignore_postinfo(
			Multisig::execute(
				RuntimeOrigin::signed(alice()),
				multisig_address.clone(),
				0,
				stored_runtime_call(&multisig_address, 0),
			),
			Error::<Test>::CallWeightExceedsLimit.into(),
		);

		// Proposal should still exist (execute failed early)
		assert!(Proposals::<Test>::contains_key(&multisig_address, 0));

		// Reset for other tests
		reset_max_inner_call_weight();
	});
}

/// `execute` binds the submitted call to the stored proposal byte-for-byte:
/// a well-formed call that differs from the approved payload is rejected with
/// `CallMismatch` and the proposal survives, then the correct bytes execute.
#[test]
fn execute_rejects_call_that_does_not_match_stored_proposal() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		let signers = vec![alice(), bob()];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(alice()),
			signers.clone(),
			2,
			0,
		));
		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		let call = RuntimeCall::System(frame_system::Call::remark { remark: b"test".to_vec() });
		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(alice()),
			multisig_address.clone(),
			call.encode().try_into().unwrap(),
			100,
		));
		assert_ok!(Multisig::approve(
			RuntimeOrigin::signed(bob()),
			multisig_address.clone(),
			0,
			stored_call(&multisig_address, 0)
		));

		// A different (still valid) call must not execute in the proposal's place.
		let other =
			RuntimeCall::System(frame_system::Call::remark { remark: b"tampered".to_vec() });
		assert_err_ignore_postinfo(
			Multisig::execute(
				RuntimeOrigin::signed(alice()),
				multisig_address.clone(),
				0,
				Box::new(other),
			),
			Error::<Test>::CallMismatch.into(),
		);
		assert!(Proposals::<Test>::contains_key(&multisig_address, 0));

		// The byte-equal call executes normally.
		assert_ok!(Multisig::execute(
			RuntimeOrigin::signed(alice()),
			multisig_address.clone(),
			0,
			Box::new(call),
		));
		assert!(!Proposals::<Test>::contains_key(&multisig_address, 0));
	});
}

/// A payload with trailing bytes after a valid encoded call decodes fine
/// (SCALE decode need not consume all input) but could never be executed:
/// `execute` requires a typed call to re-encode byte-equal to the stored
/// payload, and no typed call encodes trailing garbage. `propose` must reject
/// such bytes up front — before any proposal state, fee, or deposit.
#[test]
fn propose_rejects_valid_call_with_trailing_bytes() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		let signers = vec![alice(), bob()];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(alice()),
			signers.clone(),
			2,
			0,
		));
		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		let valid = RuntimeCall::System(frame_system::Call::remark { remark: b"test".to_vec() });
		let mut padded = valid.encode();
		padded.push(0xFF);
		let free_before = Balances::free_balance(alice());

		assert_err_ignore_postinfo(
			Multisig::propose(
				RuntimeOrigin::signed(alice()),
				multisig_address.clone(),
				padded.try_into().unwrap(),
				100,
			),
			Error::<Test>::InvalidCall.into(),
		);

		assert!(!Proposals::<Test>::contains_key(&multisig_address, 0));
		assert_eq!(Multisigs::<Test>::get(&multisig_address).unwrap().proposal_nonce, 0);
		assert_eq!(Balances::reserved_balance(alice()), 0, "no deposit reserved");
		assert_eq!(Balances::free_balance(alice()), free_before, "no proposal fee charged");

		// The unpadded canonical encoding is accepted.
		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(alice()),
			multisig_address.clone(),
			valid.encode().try_into().unwrap(),
			100,
		));
	});
}

/// FRAME forbids a dispatch from reporting more post-dispatch weight than it
/// declared (`calc_actual_weight` logs the violation and clamps). The
/// `CallMismatch` path reads the stored proposal — up to `MaxCallSize` bytes —
/// while the declaration is computed from the submitted call, so bookkeeping
/// must be reserved at `MaxCallSize`. Regression: near-max-size stored call,
/// tiny mismatching submitted call.
#[test]
fn execute_mismatch_never_reports_more_weight_than_declared() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		let signers = vec![alice(), bob()];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(alice()),
			signers.clone(),
			2,
			0,
		));
		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		// Store a proposal near MaxCallSize (mock: 1024 bytes).
		let big = RuntimeCall::System(frame_system::Call::remark { remark: vec![7u8; 1000] });
		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(alice()),
			multisig_address.clone(),
			big.encode().try_into().unwrap(),
			100,
		));
		assert_ok!(Multisig::approve(
			RuntimeOrigin::signed(bob()),
			multisig_address.clone(),
			0,
			stored_call(&multisig_address, 0)
		));

		// A tiny submitted call cannot match the stored payload.
		let small = RuntimeCall::System(frame_system::Call::remark { remark: vec![] });
		let declared = crate::Call::<Test>::execute {
			multisig_address: multisig_address.clone(),
			proposal_id: 0,
			call: Box::new(small.clone()),
		}
		.get_dispatch_info()
		.call_weight;

		let err = Multisig::execute(
			RuntimeOrigin::signed(alice()),
			multisig_address.clone(),
			0,
			Box::new(small),
		)
		.unwrap_err();
		assert_eq!(err.error, Error::<Test>::CallMismatch.into());
		let actual = err.post_info.actual_weight.expect("mismatch path reports its actual weight");
		assert!(
			actual.all_lte(declared),
			"post-dispatch weight must not exceed the declaration: \
			 actual={actual:?} declared={declared:?}"
		);
	});
}

/// Mirror of the test above for the opposite size ordering: a *submitted* call
/// that encodes to more than `MaxCallSize`, against a small stored proposal.
///
/// The declaration reserves bookkeeping at a flat `MaxCallSize` and no longer
/// grows with `call.encoded_size()`, so the `CallMismatch` path's `call_size`
/// must be clamped to `MaxCallSize` to stay inside that reservation. Such a
/// call can only ever end in `CallMismatch`: `proposal.call` is a
/// `BoundedVec<_, MaxCallSize>`, so an over-sized submission can never be
/// byte-equal to it.
///
/// Asserted against `execute(MaxCallSize)` rather than only against the full
/// declaration, because the declaration also carries the inner call's own
/// weight — which for a large `remark` is big enough to absorb the bookkeeping
/// overshoot and hide the regression.
#[test]
fn execute_oversized_submitted_call_stays_within_bookkeeping_reservation() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		let signers = vec![alice(), bob()];
		assert_ok!(Multisig::create_multisig(
			RuntimeOrigin::signed(alice()),
			signers.clone(),
			2,
			0,
		));
		let multisig_address = Multisig::derive_multisig_address(&signers, 2, 0);

		// Store a small proposal, and approve it so `execute` reaches the
		// call-binding check rather than short-circuiting on status.
		let small = RuntimeCall::System(frame_system::Call::remark { remark: vec![] });
		assert_ok!(Multisig::propose(
			RuntimeOrigin::signed(alice()),
			multisig_address.clone(),
			small.encode().try_into().unwrap(),
			100,
		));
		assert_ok!(Multisig::approve(
			RuntimeOrigin::signed(bob()),
			multisig_address.clone(),
			0,
			stored_call(&multisig_address, 0)
		));

		// Submit a call encoding well past `MaxCallSize` (mock: 1024 bytes).
		let max_call_size = <Test as crate::Config>::MaxCallSize::get();
		let big = RuntimeCall::System(frame_system::Call::remark {
			remark: vec![7u8; max_call_size as usize * 4],
		});
		assert!(big.encoded_size() > max_call_size as usize);

		let declared = crate::Call::<Test>::execute {
			multisig_address: multisig_address.clone(),
			proposal_id: 0,
			call: Box::new(big.clone()),
		}
		.get_dispatch_info()
		.call_weight;

		let err = Multisig::execute(
			RuntimeOrigin::signed(alice()),
			multisig_address.clone(),
			0,
			Box::new(big),
		)
		.unwrap_err();
		assert_eq!(err.error, Error::<Test>::CallMismatch.into());
		let actual = err.post_info.actual_weight.expect("mismatch path reports its actual weight");

		// The bookkeeping term the declaration actually reserved.
		let reserved = <<Test as crate::Config>::WeightInfo as crate::weights::WeightInfo>::execute(
			max_call_size,
		);
		assert!(
			actual.all_lte(reserved),
			"mismatch bookkeeping must stay within execute(MaxCallSize): \
			 actual={actual:?} reserved={reserved:?}"
		);
		assert!(
			actual.all_lte(declared),
			"post-dispatch weight must not exceed the declaration: \
			 actual={actual:?} declared={declared:?}"
		);
	});
}
