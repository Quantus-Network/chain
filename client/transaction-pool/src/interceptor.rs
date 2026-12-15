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

//! Node-local hook that can claim extrinsics before they enter the pool.
//!
//! An interceptor sees every extrinsic offered to [`crate::TransactionPoolWrapper`]
//! through `submit_at` / `submit_one`, from the network and from local RPC alike.
//! An extrinsic it claims never enters the pool: it is not validated by the
//! runtime, not propagated to peers, and not available to block authoring. The
//! submitter still receives the extrinsic hash as a successful submission, so
//! peers are not penalised and the handler's known-transaction cache dedupes
//! re-gossip as usual. Whoever submits an extrinsic that is already claimed is
//! told that it is already imported, as for one that is already in the pool.
//!
//! Watched submissions (`submit_and_watch`) are never offered to the
//! interceptor: a watcher promises status updates for *that* extrinsic hash,
//! which a component that takes custody of the extrinsic cannot honour.

use crate::common::error::Error;
use async_trait::async_trait;
use sc_transaction_pool_api::{error::Error as TxPoolError, TransactionSource};
use sp_runtime::traits::Block as BlockT;
use std::any::Any;

/// Outcome of offering an extrinsic to a [`SubmissionInterceptor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interception {
	/// Not claimed; the pool admits the extrinsic normally.
	Pass,
	/// Claimed; the pool must not see the extrinsic.
	Claimed,
	/// Claimed by an earlier submission; the pool must not see the extrinsic.
	Known,
}

impl Interception {
	/// The answer to the submitter of the extrinsic that `hash` hashes, if the pool must not
	/// see the extrinsic.
	pub(crate) fn answer<Hash: Any + Send + Sync>(
		self,
		hash: impl FnOnce() -> Hash,
	) -> Option<Result<Hash, Error>> {
		match self {
			Self::Pass => None,
			Self::Claimed => Some(Ok(hash())),
			Self::Known => Some(Err(TxPoolError::AlreadyImported(Box::new(hash())).into())),
		}
	}
}

/// A component that may take custody of extrinsics before pool admission.
#[async_trait]
pub trait SubmissionInterceptor<Block: BlockT>: Send + Sync {
	/// Offer `xt`, submitted against `at` from `source`, to the interceptor.
	///
	/// Implementations must be cheap to decline: this runs on the submission
	/// path for every extrinsic the node receives.
	async fn intercept(
		&self,
		at: Block::Hash,
		source: TransactionSource,
		xt: &Block::Extrinsic,
	) -> Interception;
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn only_a_new_claim_is_answered_as_a_successful_submission() {
		let answer = |interception: Interception| interception.answer(|| 7);

		assert!(answer(Interception::Pass).is_none());
		assert!(matches!(answer(Interception::Claimed), Some(Ok(7))));
		assert!(matches!(
			answer(Interception::Known),
			Some(Err(Error::Pool(TxPoolError::AlreadyImported(_))))
		));
	}
}
