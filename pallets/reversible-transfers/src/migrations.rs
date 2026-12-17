//! Storage migrations for `pallet-reversible-transfers`.

use crate::{Config, ExecutableFrom, Pallet, PendingTransfers};
use core::marker::PhantomData;
use frame_support::{
	traits::{Get, UncheckedOnRuntimeUpgrade},
	weights::Weight,
};
use qp_scheduler::ScheduleNamed;
use sp_runtime::traits::Saturating;

/// v0 -> v1: record [`ExecutableFrom`] for the transfers scheduled before it existed.
pub mod v1 {
	use super::*;

	/// A transfer in a block agenda waits for that block: no block has been withheld yet, so
	/// that is its delay in cancellable blocks. A transfer in a timestamp agenda, whose
	/// scheduling block is not known, waits [`Config::MinDelayPeriodBlocks`] from the upgrade.
	pub struct RecordExecutableFrom<T>(PhantomData<T>);

	impl<T: Config> UncheckedOnRuntimeUpgrade for RecordExecutableFrom<T> {
		fn on_runtime_upgrade() -> Weight {
			let after_minimum_delay =
				Pallet::<T>::cancellable_blocks().saturating_add(T::MinDelayPeriodBlocks::get());
			let mut transfers = 0u64;
			for tx_id in PendingTransfers::<T>::iter_keys() {
				let executable_from = Pallet::<T>::make_schedule_id(&tx_id)
					.and_then(T::Scheduler::next_dispatch_time)
					.unwrap_or(after_minimum_delay);
				ExecutableFrom::<T>::insert(tx_id, executable_from);
				transfers.saturating_inc();
			}
			// Per transfer: its key, the scheduler's `Lookup` and `Agenda`, and the new entry.
			T::DbWeight::get()
				.reads_writes(transfers.saturating_mul(3).saturating_add(2), transfers)
		}
	}
}

/// Versioned v0 -> v1 migration. Records `ExecutableFrom` for the pending transfers.
pub type MigrateV0ToV1<T> = frame_support::migrations::VersionedMigration<
	0,
	1,
	v1::RecordExecutableFrom<T>,
	Pallet<T>,
	<T as frame_system::Config>::DbWeight,
>;
