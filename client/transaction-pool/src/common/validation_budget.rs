// This file is part of Substrate.

// Copyright (C) Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: GPL-3.0-or-later WITH Classpath-exception-2.0

// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU General Public License for more details.

// You should have received a copy of the GNU General Public License
// along with this program. If not, see <https://www.gnu.org/licenses/>.

//! Budget for the validation work of submissions whose sender cannot be held to account.

use parking_lot::Mutex;
use std::{
	cell::Cell,
	collections::{HashMap, HashSet},
	future::Future,
	net::{IpAddr, Ipv6Addr},
	sync::Arc,
	time::Duration,
};
use tokio::{
	sync::{OwnedSemaphorePermit, Semaphore},
	time::Instant,
};

tokio::task_local! {
	static SUBMISSION: AdmittedSubmission;
}

struct AdmittedSubmission {
	budget: Arc<ValidationBudget>,
	caller: Option<IpAddr>,
	/// What the submission holds of the budget since its admission, until its first validation
	/// takes that over.
	held: Cell<Option<Held>>,
}

impl Drop for AdmittedSubmission {
	fn drop(&mut self) {
		if let Some(caller) = self.caller {
			self.budget.ledger.lock().submitting.remove(&caller);
		}
	}
}

/// One validation of the budget, held for a validation that has not ended. It is given back if
/// the validation verified its transaction, and spent otherwise.
struct Held {
	budget: Arc<ValidationBudget>,
	caller: Option<IpAddr>,
	verified: bool,
}

impl Drop for Held {
	fn drop(&mut self) {
		let now = Instant::now();
		let mut ledger = self.budget.ledger.lock();
		ledger.held = ledger.held.saturating_sub(1);
		if self.verified {
			return;
		}
		ledger.paid_until = self.budget.allowance.spent(ledger.paid_until, now);
		if let Some(caller) = self.caller {
			// The callers that owe nothing are forgotten.
			ledger.caller_paid_until.retain(|_, paid_until| *paid_until > now);
			let paid_until = ledger.caller_paid_until.entry(caller).or_insert(now);
			*paid_until = self.budget.caller_allowance.spent(*paid_until, now);
		}
	}
}

/// The turn of a validation of an admitted submission.
///
/// Until it is dropped, no other such validation runs. It then spends one validation of the
/// budget, unless the validation [`verified`](Self::verified) its transaction.
pub struct ValidationTurn {
	held: Held,
	_permit: OwnedSemaphorePermit,
}

impl ValidationTurn {
	/// Tells that the validation verified its transaction, so that it spends nothing of the
	/// budget. It keeps its turn.
	pub fn verified(&mut self) {
		self.held.verified = true;
	}
}

/// A token bucket of `burst` validations that regains one every `refill_interval`.
#[derive(Clone, Copy)]
struct Allowance {
	burst: u32,
	refill_interval: Duration,
}

impl Allowance {
	/// Whether the bucket covers one validation more than the `held` ones, when what was spent
	/// of it is paid for at `paid_until`.
	fn covers(&self, paid_until: Instant, now: Instant, held: u32) -> bool {
		let unpaid = paid_until.saturating_duration_since(now);
		let held = self.refill_interval.saturating_mul(held.saturating_add(1));
		unpaid.saturating_add(held) <= self.refill_interval.saturating_mul(self.burst)
	}

	/// When one validation more that is spent of the bucket is paid for.
	fn spent(&self, paid_until: Instant, now: Instant) -> Instant {
		paid_until.max(now) + self.refill_interval
	}
}

struct Ledger {
	/// When the validations spent of the budget are paid for.
	paid_until: Instant,
	/// The validations of admitted submissions that have not ended.
	held: u32,
	/// When the validations spent by each caller are paid for.
	caller_paid_until: HashMap<IpAddr, Instant>,
	/// The callers that have a submission admitted.
	submitting: HashSet<IpAddr>,
}

/// Limits the validation work caused by the submissions admitted to it.
///
/// Their validations run one at a time, which leaves one of the two workers that validate
/// them to other transactions. Each holds one validation of a token bucket until it ends. It
/// then gives that back if it verified its transaction and spends it otherwise, so the budget
/// limits the validations that fail and the ones that wait, not the ones that succeed.
///
/// A submission may come from a caller: an IPv4 address or an IPv6 /64, which one host has to
/// itself. What a validation spends, it spends of a token bucket of its caller as well, and a
/// caller that has spent more than its allowance is not admitted until that is paid for. A
/// caller has one submission admitted at a time, so that what it has spent is known when it
/// submits again.
pub struct ValidationBudget {
	allowance: Allowance,
	caller_allowance: Allowance,
	ledger: Mutex<Ledger>,
	turn: Arc<Semaphore>,
}

impl ValidationBudget {
	/// Creates a budget of `burst` validations that regains one every `refill_interval`, all of
	/// which one caller may spend.
	pub fn new(burst: u32, refill_interval: Duration) -> Self {
		let allowance = Allowance { burst, refill_interval };
		Self {
			allowance,
			caller_allowance: allowance,
			ledger: Mutex::new(Ledger {
				paid_until: Instant::now(),
				held: 0,
				caller_paid_until: HashMap::new(),
				submitting: HashSet::new(),
			}),
			turn: Arc::new(Semaphore::new(1)),
		}
	}

	/// Allows each caller `burst` validations and one more every `refill_interval`.
	pub fn with_caller_allowance(self, burst: u32, refill_interval: Duration) -> Self {
		Self { caller_allowance: Allowance { burst, refill_interval }, ..self }
	}

	/// Admits `submission` if the budget covers one validation more than the ones that have not
	/// ended, the allowance of `caller` covers one, and `caller` has no other submission
	/// admitted.
	///
	/// The pool validates a submission once per active view. Those validations take turns with
	/// the ones of all other admitted submissions. The submission holds one validation of the
	/// budget from its admission, and each of its validations beyond the first holds one more
	/// from when it is scheduled, past the burst if need be.
	///
	/// A submission that ends without a validation spends the one it holds, as does dropping
	/// the returned future. A validation that has reached a worker keeps its turn until it
	/// finishes.
	pub fn admit<Submission: Future>(
		self: &Arc<Self>,
		caller: Option<IpAddr>,
		submission: Submission,
	) -> Option<impl Future<Output = Submission::Output>> {
		let caller = caller.map(|caller| match caller.to_canonical() {
			IpAddr::V6(address) => Ipv6Addr::from_bits(address.to_bits() >> 64 << 64).into(),
			address => address,
		});
		let now = Instant::now();
		let mut ledger = self.ledger.lock();
		let within_allowance = caller.is_none_or(|caller| {
			!ledger.submitting.contains(&caller) &&
				ledger
					.caller_paid_until
					.get(&caller)
					.is_none_or(|paid_until| self.caller_allowance.covers(*paid_until, now, 0))
		});
		if !within_allowance || !self.allowance.covers(ledger.paid_until, now, ledger.held) {
			return None;
		}
		ledger.submitting.extend(caller);
		let held = Cell::new(Some(self.hold(&mut ledger, caller)));
		Some(
			SUBMISSION.scope(AdmittedSubmission { budget: self.clone(), caller, held }, submission),
		)
	}

	/// Holds one validation of the budget for a validation of `caller`.
	fn hold(self: &Arc<Self>, ledger: &mut Ledger, caller: Option<IpAddr>) -> Held {
		ledger.held = ledger.held.saturating_add(1);
		Held { budget: self.clone(), caller, verified: false }
	}

	/// Waits for the turn of a validation that an admitted submission schedules.
	///
	/// The validation holds its turn for as long as it keeps the returned value. Any other
	/// validation gets `None` without waiting.
	///
	/// The pool takes a turn for each of its validations. Code that validates a submission
	/// before it reaches the pool takes one as well.
	pub async fn turn() -> Option<ValidationTurn> {
		let held = SUBMISSION
			.try_with(|submission| {
				let budget = &submission.budget;
				submission
					.held
					.take()
					.unwrap_or_else(|| budget.hold(&mut budget.ledger.lock(), submission.caller))
			})
			.ok()?;
		let permit = held.budget.turn.clone().acquire_owned().await.ok()?;
		Some(ValidationTurn { held, _permit: permit })
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use tokio::time::advance;

	const REFILL_INTERVAL: Duration = Duration::from_millis(250);
	const MILLISECOND: Duration = Duration::from_millis(1);

	fn budget(burst: u32) -> Arc<ValidationBudget> {
		Arc::new(ValidationBudget::new(burst, REFILL_INTERVAL))
	}

	fn caller(number: u32) -> Option<IpAddr> {
		Some(number.to_be_bytes().into())
	}

	/// Whether the budget admits a submission of `caller`. If so, the submission runs one
	/// validation per entry of `validations`, which verifies its transaction if the entry says
	/// so.
	async fn submit(
		budget: &Arc<ValidationBudget>,
		caller: Option<IpAddr>,
		validations: &[bool],
	) -> bool {
		let submission = async {
			for verified in validations {
				let mut turn = ValidationBudget::turn().await.expect("the submission is admitted");
				if *verified {
					turn.verified();
				}
			}
		};
		match budget.admit(caller, submission) {
			Some(admitted) => {
				admitted.await;
				true
			},
			None => false,
		}
	}

	#[tokio::test(start_paused = true)]
	async fn budget_covers_its_burst_of_failed_validations_and_regains_one_per_interval() {
		let budget = budget(3);
		let fails = || submit(&budget, None, &[false]);

		assert_eq!(
			[fails().await, fails().await, fails().await, fails().await],
			[true, true, true, false]
		);

		advance(REFILL_INTERVAL - MILLISECOND).await;
		assert!(!fails().await);
		advance(MILLISECOND).await;
		assert!(fails().await);
		assert!(!fails().await);

		advance(Duration::from_secs(60)).await;
		assert_eq!(
			[fails().await, fails().await, fails().await, fails().await],
			[true, true, true, false]
		);
	}

	#[tokio::test(start_paused = true)]
	async fn validation_that_verifies_its_transaction_spends_nothing() {
		let budget = budget(1);

		for _ in 0..10 {
			assert!(submit(&budget, None, &[true, true, true]).await);
		}
		assert!(submit(&budget, caller(1), &[true]).await);
		assert!(budget.ledger.lock().caller_paid_until.is_empty());

		assert!(submit(&budget, None, &[true, false]).await);
		assert!(!submit(&budget, None, &[true]).await, "the failed validation is spent");
	}

	#[tokio::test(start_paused = true)]
	async fn submission_without_a_validation_spends_what_it_holds() {
		let budget = budget(1);

		assert!(submit(&budget, None, &[]).await);
		assert!(!submit(&budget, None, &[]).await);
	}

	#[tokio::test(start_paused = true)]
	async fn validations_that_have_not_ended_hold_the_budget() {
		let budget = budget(2);
		let verifies = || {
			budget.admit(None, async {
				ValidationBudget::turn().await.expect("the submission is admitted").verified()
			})
		};

		let first = verifies().expect("the burst covers two validations");
		let second = verifies().expect("the burst covers two validations");
		assert!(verifies().is_none(), "two validations are held");

		first.await;
		let third = verifies().expect("the first gave back what it held");
		assert!(verifies().is_none());

		second.await;
		third.await;
		let _first = verifies().expect("nothing was spent");
		let _second = verifies().expect("nothing was spent");
	}

	#[tokio::test(start_paused = true)]
	async fn failed_validations_beyond_the_burst_are_paid_for_before_the_next_admission() {
		let budget = budget(1);

		assert!(submit(&budget, None, &[false, false, false]).await);

		advance(3 * REFILL_INTERVAL - MILLISECOND).await;
		assert!(!submit(&budget, None, &[true]).await);
		advance(MILLISECOND).await;
		assert!(submit(&budget, None, &[true]).await);
	}

	#[tokio::test]
	async fn only_validations_of_an_admitted_submission_take_a_turn() {
		let budget = budget(1);

		assert!(ValidationBudget::turn().await.is_none());

		let held = budget
			.admit(None, ValidationBudget::turn())
			.expect("the burst covers one validation")
			.await;
		assert!(held.is_some());
		assert_eq!(budget.turn.available_permits(), 0);

		assert!(budget.admit(None, ValidationBudget::turn()).is_none(), "the burst is held");
	}

	/// The budget covers three validations and an allowance two. A caller that submits beyond
	/// its allowance does not spend what the budget has left for the others.
	#[tokio::test(start_paused = true)]
	async fn caller_beyond_its_allowance_leaves_the_budget_to_the_others() {
		let budget = Arc::new(
			ValidationBudget::new(3, REFILL_INTERVAL).with_caller_allowance(2, 4 * REFILL_INTERVAL),
		);
		let fails = |number| submit(&budget, caller(number), &[false]);

		assert!(fails(1).await);
		assert!(fails(1).await);
		for _ in 0..7 {
			assert!(!fails(1).await);
		}
		assert!(fails(2).await);
		assert!(!fails(3).await, "the budget is spent");

		advance(4 * REFILL_INTERVAL - MILLISECOND).await;
		assert!(!fails(1).await);
		advance(MILLISECOND).await;
		assert!(fails(1).await);
	}

	#[tokio::test(start_paused = true)]
	async fn submission_that_the_budget_drops_costs_its_caller_nothing() {
		let budget = Arc::new(
			ValidationBudget::new(2, REFILL_INTERVAL)
				.with_caller_allowance(2, 100 * REFILL_INTERVAL),
		);
		let fails = |number| submit(&budget, caller(number), &[false]);

		assert!(fails(1).await);
		assert!(fails(1).await);
		for _ in 0..3 {
			assert!(!fails(2).await, "the budget is spent");
		}
		assert_eq!(budget.ledger.lock().caller_paid_until.len(), 1);

		advance(2 * REFILL_INTERVAL).await;
		assert!(fails(2).await);
		assert!(fails(2).await);
	}

	#[tokio::test(start_paused = true)]
	async fn failed_validations_beyond_the_allowance_are_spent_by_their_caller() {
		let budget = Arc::new(
			ValidationBudget::new(100, REFILL_INTERVAL).with_caller_allowance(2, REFILL_INTERVAL),
		);

		assert!(submit(&budget, caller(1), &[false, true, false, false, false]).await);
		assert!(submit(&budget, caller(2), &[false]).await);

		advance(3 * REFILL_INTERVAL - MILLISECOND).await;
		assert!(!submit(&budget, caller(1), &[true]).await);
		advance(MILLISECOND).await;
		assert!(submit(&budget, caller(1), &[true]).await);
	}

	#[tokio::test(start_paused = true)]
	async fn callers_that_owe_nothing_are_forgotten() {
		let budget = budget(2_000);

		for number in 0..1_000 {
			assert!(submit(&budget, caller(number), &[false]).await);
		}
		assert_eq!(budget.ledger.lock().caller_paid_until.len(), 1_000);

		advance(Duration::from_secs(3600)).await;
		for number in 1_000..1_010 {
			assert!(submit(&budget, caller(number), &[false]).await);
		}
		assert_eq!(budget.ledger.lock().caller_paid_until.len(), 10);
	}

	#[tokio::test(start_paused = true)]
	async fn caller_is_an_ipv4_address_or_an_ipv6_64() {
		let budget = Arc::new(
			ValidationBudget::new(100, REFILL_INTERVAL)
				.with_caller_allowance(1, Duration::from_secs(3600)),
		);
		let fails = |caller: &'static str| submit(&budget, caller.parse().ok(), &[false]);

		assert!(fails("10.0.0.1").await);
		assert!(!fails("::ffff:10.0.0.1").await);
		assert!(fails("10.0.0.2").await);

		assert!(fails("2001:db8::1").await);
		assert!(!fails("2001:db8::ffff:ffff:ffff:ffff").await);
		assert!(fails("2001:db8:0:1::1").await);
	}

	#[tokio::test(start_paused = true)]
	async fn caller_has_one_submission_admitted_at_a_time() {
		let budget = budget(2);
		let admit = |number| budget.admit(caller(number), async {});

		let admitted = admit(1).expect("within the burst");
		assert!(admit(1).is_none());
		assert!(admit(2).is_some());
		assert!(admit(3).is_none(), "the burst is held and spent");

		drop(admitted);
		advance(2 * REFILL_INTERVAL).await;
		assert!(admit(1).is_some());
		assert!(admit(3).is_some());
	}
}
