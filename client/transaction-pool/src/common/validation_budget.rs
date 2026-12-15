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
	future::Future,
	sync::Arc,
	time::{Duration, Instant},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

tokio::task_local! {
	static SUBMISSION: AdmittedSubmission;
}

struct AdmittedSubmission {
	budget: Arc<ValidationBudget>,
	/// Whether the validation charged at admission is yet to be scheduled.
	prepaid: Cell<bool>,
}

/// Limits the validation work caused by the submissions admitted to it.
///
/// Each of their validations is charged to a token bucket, and they run one at a time, which
/// leaves one of the two validation workers to every other transaction.
pub struct ValidationBudget {
	burst: u32,
	refill_interval: Duration,
	/// When the validations charged so far are paid for, at one per `refill_interval`.
	paid_until: Mutex<Instant>,
	turn: Arc<Semaphore>,
}

impl ValidationBudget {
	/// Creates a budget of `burst` validations that regains one every `refill_interval`.
	pub fn new(burst: u32, refill_interval: Duration) -> Self {
		Self {
			burst,
			refill_interval,
			paid_until: Mutex::new(Instant::now()),
			turn: Arc::new(Semaphore::new(1)),
		}
	}

	/// Admits `submission` if the budget covers a validation, which is charged at once.
	///
	/// The pool validates a submission once per active view. Those validations take turns with
	/// the ones of all other admitted submissions, and each beyond the first is charged when it
	/// is scheduled, past the burst if need be, which later admissions then wait out.
	///
	/// Dropping the returned future refunds nothing, and a validation that has reached a worker
	/// keeps its turn until it finishes.
	pub fn admit<Submission: Future>(
		self: &Arc<Self>,
		submission: Submission,
	) -> Option<impl Future<Output = Submission::Output>> {
		self.charge(Instant::now(), false).then(|| {
			SUBMISSION.scope(
				AdmittedSubmission { budget: self.clone(), prepaid: Cell::new(true) },
				submission,
			)
		})
	}

	/// Charges one validation. Unless `overdraw`, only while it fits in the burst.
	fn charge(&self, now: Instant, overdraw: bool) -> bool {
		let mut paid_until = self.paid_until.lock();
		let unpaid = paid_until.saturating_duration_since(now).saturating_add(self.refill_interval);
		let charged = overdraw || unpaid <= self.refill_interval.saturating_mul(self.burst);
		if charged {
			*paid_until = now + unpaid;
		}
		charged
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
					submission.budget.charge(Instant::now(), true);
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

		assert_eq!([(); 4].map(|()| budget.charge(start, false)), [true, true, true, false]);

		assert!(!budget.charge(start + REFILL_INTERVAL - Duration::from_millis(1), false));
		assert!(budget.charge(start + REFILL_INTERVAL, false));
		assert!(!budget.charge(start + REFILL_INTERVAL, false));

		let idle = start + Duration::from_secs(60);
		assert_eq!([(); 4].map(|()| budget.charge(idle, false)), [true, true, true, false]);
	}

	#[test]
	fn overdrawn_validations_are_paid_for_before_the_next_admission() {
		let (budget, start) = budget(1);

		assert!(budget.charge(start, false));
		assert!(budget.charge(start, true));
		assert!(budget.charge(start, true));

		assert!(!budget.charge(start + 3 * REFILL_INTERVAL - Duration::from_millis(1), false));
		assert!(budget.charge(start + 3 * REFILL_INTERVAL, false));
	}

	#[tokio::test]
	async fn only_validations_of_an_admitted_submission_take_a_turn() {
		let budget = Arc::new(ValidationBudget::new(1, Duration::from_secs(3600)));

		assert!(ValidationBudget::turn().await.is_none());

		let held = budget
			.admit(ValidationBudget::turn())
			.expect("the burst covers one validation")
			.await;
		assert!(held.is_some());
		assert_eq!(budget.turn.available_permits(), 0);

		assert!(budget.admit(ValidationBudget::turn()).is_none(), "the burst is spent");
	}
}
