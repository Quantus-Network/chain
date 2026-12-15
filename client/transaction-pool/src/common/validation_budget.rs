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
	time::{Duration, Instant},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

tokio::task_local! {
	static SUBMISSION: AdmittedSubmission;
}

struct AdmittedSubmission {
	budget: Arc<ValidationBudget>,
	caller: Option<IpAddr>,
	/// Whether the validation charged at admission is yet to be scheduled.
	prepaid: Cell<bool>,
}

impl Drop for AdmittedSubmission {
	fn drop(&mut self) {
		if let Some(caller) = self.caller {
			self.budget.callers.lock().submitting.remove(&caller);
		}
	}
}

/// A token bucket of `burst` validations that regains one every `refill_interval`.
#[derive(Clone, Copy)]
struct Allowance {
	burst: u32,
	refill_interval: Duration,
}

impl Allowance {
	/// When one more validation is paid for in the bucket whose charges so far are paid for at
	/// `paid_until`. `None` if it does not fit in the burst, unless `overdraw`.
	fn charged(&self, paid_until: Instant, now: Instant, overdraw: bool) -> Option<Instant> {
		let unpaid = paid_until.saturating_duration_since(now).saturating_add(self.refill_interval);
		(overdraw || unpaid <= self.refill_interval.saturating_mul(self.burst))
			.then(|| now + unpaid)
	}
}

#[derive(Default)]
struct Callers {
	/// When the validations charged to each caller are paid for.
	paid_until: HashMap<IpAddr, Instant>,
	/// The callers that have a submission admitted.
	submitting: HashSet<IpAddr>,
}

/// Limits the validation work caused by the submissions admitted to it.
///
/// Each of their validations is charged to a token bucket, and they run one at a time, which
/// leaves one of the two validation workers to every other transaction.
///
/// A submission may come from a caller: an IPv4 address or an IPv6 /64, which one host has to
/// itself. Every validation is charged to a token bucket of its caller as well, and a caller
/// that has spent more than its allowance is not admitted until that is paid for. A caller has
/// one submission admitted at a time, so that what it has spent is known when it submits again.
pub struct ValidationBudget {
	allowance: Allowance,
	/// When the validations charged so far are paid for.
	paid_until: Mutex<Instant>,
	caller_allowance: Allowance,
	callers: Mutex<Callers>,
	turn: Arc<Semaphore>,
}

impl ValidationBudget {
	/// Creates a budget of `burst` validations that regains one every `refill_interval`, all of
	/// which one caller may spend.
	pub fn new(burst: u32, refill_interval: Duration) -> Self {
		let allowance = Allowance { burst, refill_interval };
		Self {
			allowance,
			paid_until: Mutex::new(Instant::now()),
			caller_allowance: allowance,
			callers: Mutex::default(),
			turn: Arc::new(Semaphore::new(1)),
		}
	}

	/// Allows each caller `burst` validations and one more every `refill_interval`.
	pub fn with_caller_allowance(self, burst: u32, refill_interval: Duration) -> Self {
		Self { caller_allowance: Allowance { burst, refill_interval }, ..self }
	}

	/// Admits `submission` if the budget and the allowance of `caller` cover a validation, which
	/// is charged at once, and `caller` has no other submission admitted.
	///
	/// The pool validates a submission once per active view. Those validations take turns with
	/// the ones of all other admitted submissions, and each beyond the first is charged when it
	/// is scheduled, past the burst if need be, which later admissions then wait out.
	///
	/// Dropping the returned future refunds nothing, and a validation that has reached a worker
	/// keeps its turn until it finishes.
	pub fn admit<Submission: Future>(
		self: &Arc<Self>,
		caller: Option<IpAddr>,
		submission: Submission,
	) -> Option<impl Future<Output = Submission::Output>> {
		let caller = caller.map(|caller| match caller.to_canonical() {
			IpAddr::V6(address) => Ipv6Addr::from_bits(address.to_bits() >> 64 << 64).into(),
			address => address,
		});
		if caller.is_some_and(|caller| !self.callers.lock().submitting.insert(caller)) {
			return None;
		}
		let admitted =
			AdmittedSubmission { budget: self.clone(), caller, prepaid: Cell::new(true) };
		self.charge(caller, Instant::now(), false)
			.then(|| SUBMISSION.scope(admitted, submission))
	}

	/// Charges one validation to the budget and to the allowance of `caller`. Unless
	/// `overdraw`, only if it fits in the burst of both.
	fn charge(&self, caller: Option<IpAddr>, now: Instant, overdraw: bool) -> bool {
		let mut paid_until = self.paid_until.lock();
		let Some(charged) = self.allowance.charged(*paid_until, now, overdraw) else {
			return false;
		};
		if let Some(caller) = caller {
			let mut callers = self.callers.lock();
			// The callers that owe nothing are forgotten. Each of the others was charged to
			// the budget, which so bounds their number.
			callers.paid_until.retain(|_, paid_until| *paid_until > now);
			let caller_paid_until = callers.paid_until.entry(caller).or_insert(now);
			let Some(caller_charged) =
				self.caller_allowance.charged(*caller_paid_until, now, overdraw)
			else {
				return false;
			};
			*caller_paid_until = caller_charged;
		}
		*paid_until = charged;
		true
	}

	/// Waits for the turn of a validation that an admitted submission schedules, and charges
	/// it.
	///
	/// The validation holds its turn for as long as it keeps the returned permit. Any other
	/// validation gets `None` without waiting.
	///
	/// The pool takes a turn for each of its validations. Code that validates a submission
	/// before it reaches the pool takes one as well.
	pub async fn turn() -> Option<OwnedSemaphorePermit> {
		let budget = SUBMISSION
			.try_with(|submission| {
				if !submission.prepaid.replace(false) {
					submission.budget.charge(submission.caller, Instant::now(), true);
				}
				submission.budget.clone()
			})
			.ok()?;
		budget.turn.clone().acquire_owned().await.ok()
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const REFILL_INTERVAL: Duration = Duration::from_millis(250);

	fn budget(burst: u32) -> (ValidationBudget, Instant) {
		let budget = ValidationBudget::new(burst, REFILL_INTERVAL);
		let created = *budget.paid_until.lock();
		(budget, created)
	}

	#[test]
	fn budget_covers_its_burst_and_regains_one_validation_per_interval() {
		let (budget, start) = budget(3);

		assert_eq!([(); 4].map(|()| budget.charge(None, start, false)), [true, true, true, false]);

		assert!(!budget.charge(None, start + REFILL_INTERVAL - Duration::from_millis(1), false));
		assert!(budget.charge(None, start + REFILL_INTERVAL, false));
		assert!(!budget.charge(None, start + REFILL_INTERVAL, false));

		let idle = start + Duration::from_secs(60);
		assert_eq!([(); 4].map(|()| budget.charge(None, idle, false)), [true, true, true, false]);
	}

	#[test]
	fn overdrawn_validations_are_paid_for_before_the_next_admission() {
		let (budget, start) = budget(1);

		assert!(budget.charge(None, start, false));
		assert!(budget.charge(None, start, true));
		assert!(budget.charge(None, start, true));

		assert!(!budget.charge(
			None,
			start + 3 * REFILL_INTERVAL - Duration::from_millis(1),
			false
		));
		assert!(budget.charge(None, start + 3 * REFILL_INTERVAL, false));
	}

	#[tokio::test]
	async fn only_validations_of_an_admitted_submission_take_a_turn() {
		let budget = Arc::new(ValidationBudget::new(1, Duration::from_secs(3600)));

		assert!(ValidationBudget::turn().await.is_none());

		let held = budget
			.admit(None, ValidationBudget::turn())
			.expect("the burst covers one validation")
			.await;
		assert!(held.is_some());
		assert_eq!(budget.turn.available_permits(), 0);

		assert!(budget.admit(None, ValidationBudget::turn()).is_none(), "the burst is spent");
	}

	fn caller(number: u32) -> Option<IpAddr> {
		Some(number.to_be_bytes().into())
	}

	/// The budget covers three validations and an allowance two. A caller that submits beyond
	/// its allowance does not spend what the budget has left for the others.
	#[test]
	fn caller_beyond_its_allowance_leaves_the_budget_to_the_others() {
		let (budget, start) = budget(3);
		let budget = budget.with_caller_allowance(2, 4 * REFILL_INTERVAL);
		let charge = |number, now| budget.charge(caller(number), now, false);

		assert!(charge(1, start));
		assert!(charge(1, start));
		for _ in 0..7 {
			assert!(!charge(1, start));
		}
		assert!(charge(2, start));
		assert!(!charge(3, start), "the budget is spent");

		assert!(!charge(1, start + 4 * REFILL_INTERVAL - Duration::from_millis(1)));
		assert!(charge(1, start + 4 * REFILL_INTERVAL));
	}

	#[test]
	fn submission_that_the_budget_drops_costs_its_caller_nothing() {
		let (budget, start) = budget(2);
		let budget = budget.with_caller_allowance(2, 100 * REFILL_INTERVAL);

		assert!(budget.charge(caller(1), start, false));
		assert!(budget.charge(caller(1), start, false));
		for _ in 0..3 {
			assert!(!budget.charge(caller(2), start, false), "the budget is spent");
		}
		assert_eq!(budget.callers.lock().paid_until.len(), 1);

		let regained = start + 2 * REFILL_INTERVAL;
		assert!(budget.charge(caller(2), regained, false));
		assert!(budget.charge(caller(2), regained, false));
	}

	#[test]
	fn overdrawn_validations_are_charged_to_their_caller() {
		let (budget, start) = budget(100);
		let budget = budget.with_caller_allowance(2, REFILL_INTERVAL);

		assert!(budget.charge(caller(1), start, false));
		assert_eq!([(); 3].map(|()| budget.charge(caller(1), start, true)), [true; 3]);
		assert!(budget.charge(caller(2), start, false));

		assert!(!budget.charge(
			caller(1),
			start + 3 * REFILL_INTERVAL - Duration::from_millis(1),
			false
		));
		assert!(budget.charge(caller(1), start + 3 * REFILL_INTERVAL, false));
		assert_eq!(*budget.paid_until.lock(), start + 6 * REFILL_INTERVAL);
	}

	#[test]
	fn callers_that_owe_nothing_are_forgotten() {
		let (budget, start) = budget(1);

		for number in 0..1_000 {
			budget.charge(caller(number), start, true);
		}
		for number in 1_000..1_010 {
			budget.charge(caller(number), start + Duration::from_secs(3600), true);
		}
		assert_eq!(budget.callers.lock().paid_until.len(), 10);
	}

	#[test]
	fn caller_is_an_ipv4_address_or_an_ipv6_64() {
		let budget = Arc::new(
			ValidationBudget::new(100, REFILL_INTERVAL)
				.with_caller_allowance(1, Duration::from_secs(3600)),
		);
		let admits = |caller: &str| budget.admit(caller.parse().ok(), async {}).is_some();

		assert!(admits("10.0.0.1"));
		assert!(!admits("::ffff:10.0.0.1"));
		assert!(admits("10.0.0.2"));

		assert!(admits("2001:db8::1"));
		assert!(!admits("2001:db8::ffff:ffff:ffff:ffff"));
		assert!(admits("2001:db8:0:1::1"));
	}

	#[test]
	fn caller_has_one_submission_admitted_at_a_time() {
		let budget = Arc::new(ValidationBudget::new(2, Duration::from_millis(1)));

		let admitted = budget.admit(caller(1), async {}).expect("within the burst");
		assert!(budget.admit(caller(1), async {}).is_none());
		assert!(budget.admit(caller(2), async {}).is_some());
		assert!(budget.admit(caller(3), async {}).is_none(), "the burst is spent");

		drop(admitted);
		std::thread::sleep(Duration::from_millis(2));
		assert!(budget.admit(caller(1), async {}).is_some());
		assert!(budget.admit(caller(3), async {}).is_some());
	}
}
