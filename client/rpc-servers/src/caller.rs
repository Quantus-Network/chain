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

//! The client that an RPC call comes from.

use jsonrpsee::{server::middleware::rpc::RpcServiceT, types::Request};
use std::{future::Future, net::IpAddr};
use tokio::task::futures::TaskLocalFuture;

tokio::task_local! {
	static CALLER: IpAddr;
}

/// The address of the client whose RPC call the current task serves.
///
/// A task that the call spawns serves it only if it is given the caller, see [`with_caller`].
pub fn caller() -> Option<IpAddr> {
	CALLER.try_with(|caller| *caller).ok()
}

/// Makes `future` serve an RPC call of `caller`.
pub fn with_caller<Served: Future>(
	caller: IpAddr,
	future: Served,
) -> TaskLocalFuture<IpAddr, Served> {
	CALLER.scope(caller, future)
}

/// JSON-RPC middleware that makes the calls of one client serve it.
#[derive(Clone)]
pub(crate) struct CallerMiddleware<Service> {
	pub(crate) service: Service,
	pub(crate) caller: IpAddr,
}

impl<'a, Service: RpcServiceT<'a>> RpcServiceT<'a> for CallerMiddleware<Service> {
	type Future = TaskLocalFuture<IpAddr, Service::Future>;

	fn call(&self, request: Request<'a>) -> Self::Future {
		// A subscription method runs within `call`, any other within the future it returns.
		with_caller(self.caller, CALLER.sync_scope(self.caller, || self.service.call(request)))
	}
}
