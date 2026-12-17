//! Storage migrations for `pallet-reversible-transfers`.

use crate::{Config, ExecutableFrom, Pallet, PendingTransfers};
use core::marker::PhantomData;
use frame_support::{
	migrations::{MigrationId, SteppedMigration, SteppedMigrationError},
	traits::{Get, GetStorageVersion, StorageVersion},
	weights::WeightMeter,
};
use frame_system::pallet_prelude::BlockNumberFor;
use qp_scheduler::ScheduleNamed;
use sp_runtime::traits::Saturating;

/// v0 -> v1: record [`ExecutableFrom`] for the transfers scheduled before it existed.
pub mod v1 {
	use super::*;

	/// A multi-block migration, so no transfer executes before it has recorded them all.
	///
	/// A transfer in a block agenda waits for that block: no block was withheld before the
	/// upgrade, so that is its delay in cancellable blocks. A transfer in a timestamp agenda,
	/// whose scheduling block is not known, waits [`Config::MinDelayPeriodBlocks`] from the
	/// upgrade. The storage version advances with the last step.
	pub struct RecordExecutableFrom<T>(PhantomData<T>);

	impl<T: Config> SteppedMigration for RecordExecutableFrom<T> {
		/// What a transfer in a timestamp agenda waits for, as the first step found it, and the
		/// last transfer recorded.
		type Cursor = (BlockNumberFor<T>, T::Hash);
		type Identifier = MigrationId<27>;

		fn id() -> Self::Identifier {
			MigrationId {
				pallet_id: *b"pallet-reversible-transfers",
				version_from: 0,
				version_to: 1,
			}
		}

		fn step(
			mut cursor: Option<Self::Cursor>,
			meter: &mut WeightMeter,
		) -> Result<Option<Self::Cursor>, SteppedMigrationError> {
			// A transfer costs its key, the scheduler's `Lookup` and `Agenda`, and the new entry.
			// The same again covers what a step reads to start and writes to finish.
			let transfer_weight = T::DbWeight::get().reads_writes(3, 1);
			let required = transfer_weight.saturating_mul(2);
			if !meter.can_consume(required) {
				return Err(SteppedMigrationError::InsufficientWeight { required });
			}
			meter.consume(transfer_weight);

			let (after_minimum_delay, mut transfers) = match cursor {
				Some((after_minimum_delay, recorded)) => (
					after_minimum_delay,
					PendingTransfers::<T>::iter_keys_from(PendingTransfers::<T>::hashed_key_for(
						recorded,
					)),
				),
				None if Pallet::<T>::on_chain_storage_version() == 0 => (
					Pallet::<T>::cancellable_blocks()
						.saturating_add(T::MinDelayPeriodBlocks::get()),
					PendingTransfers::<T>::iter_keys(),
				),
				None => return Ok(None),
			};
			while meter.try_consume(transfer_weight).is_ok() {
				let Some(tx_id) = transfers.next() else {
					StorageVersion::new(1).put::<Pallet<T>>();
					return Ok(None);
				};
				let executable_from = Pallet::<T>::make_schedule_id(&tx_id)
					.and_then(T::Scheduler::next_dispatch_time)
					.unwrap_or(after_minimum_delay);
				ExecutableFrom::<T>::insert(tx_id, executable_from);
				cursor = Some((after_minimum_delay, tx_id));
			}
			Ok(cursor)
		}
	}
}
