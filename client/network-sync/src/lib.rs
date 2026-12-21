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

//! Blockchain syncing implementation in Substrate.

pub use schema::v1::*;
pub use service::syncing_service::SyncingService;
pub use types::{SyncEvent, SyncEventStream, SyncState, SyncStatus, SyncStatusProvider};

mod block_announce_validator;
mod futures_stream;
mod pending_responses;
mod request_limits;
mod schema;
pub mod types;

pub mod block_relay_protocol;
pub mod block_request_handler;
pub mod blocks;
pub mod engine;
pub mod mock;
pub mod service;
pub mod state_request_handler;
pub mod strategy;

/// Log target for this crate.
const LOG_TARGET: &str = "sync";

use std::{sync::OnceLock, time::Duration};

static BLOCK_REQUEST_TIMEOUT: OnceLock<Duration> = OnceLock::new();

pub fn set_block_request_timeout(timeout: Duration) {
	BLOCK_REQUEST_TIMEOUT.set(timeout).ok();
}

pub(crate) fn block_request_timeout() -> Duration {
	BLOCK_REQUEST_TIMEOUT.get().copied().unwrap_or(Duration::from_secs(30))
}

/// Returns `true` if `header`'s SCALE-encoded digest fits within the maximum
/// allowed commitment window for its block height.
pub(crate) fn header_digest_within_max_size<H: sp_runtime::traits::Header>(header: &H) -> bool {
	use sp_runtime::traits::SaturatedConversion;
	let block_number = (*header.number()).saturated_into::<u64>();
	qp_header::digest_within_max_size(header.digest(), block_number)
}
