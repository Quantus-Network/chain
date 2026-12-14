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

//! Shim for litep2p's Bitswap implementation to make it work with `sc-network`.

use cid::Cid;
use futures::StreamExt;
use litep2p::protocol::libp2p::bitswap::{
	BitswapEvent, BitswapHandle, BlockPresenceType, Config, ResponseType, WantType,
};

use sc_client_api::BlockBackend;
use sp_runtime::traits::Block as BlockT;

use std::{fmt::Debug, future::Future, pin::Pin, sync::Arc};

/// Logging target for the file.
const LOG_TARGET: &str = "sub-libp2p::bitswap";

/// Max number of blocks per wantlist, as in the Bitswap server of the `libp2p` backend.
const MAX_WANTED_BLOCKS: usize = 16;

pub struct BitswapServer<Block: BlockT> {
	/// Bitswap handle.
	handle: BitswapHandle,

	/// Blockchain client.
	client: Arc<dyn BlockBackend<Block> + Send + Sync>,
}

impl<Block: BlockT> BitswapServer<Block> {
	/// Create new [`BitswapServer`].
	pub fn new(
		client: Arc<dyn BlockBackend<Block> + Send + Sync>,
	) -> (Pin<Box<dyn Future<Output = ()> + Send>>, Config) {
		let (config, handle) = Config::new();
		let bitswap = Self { client, handle };

		(Box::pin(async move { bitswap.run().await }), config)
	}

	async fn run(mut self) {
		log::debug!(target: LOG_TARGET, "starting bitswap server");

		while let Some(event) = self.handle.next().await {
			match event {
				BitswapEvent::Request { peer, cids } => {
					log::debug!(target: LOG_TARGET, "handle bitswap request from {peer:?} for {cids:?}");

					let response = response(cids, |hash: Block::Hash| {
						self.client.indexed_transaction(hash).unwrap_or_else(|error| {
							log::error!(target: LOG_TARGET, "error retrieving transaction {hash}: {error}");
							None
						})
					});

					match response {
						Some(response) => self.handle.send_response(peer, response).await,
						None => log::trace!(
							target: LOG_TARGET,
							"ignored request from {peer:?}: too many entries",
						),
					}
				},
				BitswapEvent::Response { peer, responses } => {
					// Server-side: we don't initiate requests, so we don't expect responses.
					// Log and ignore.
					log::trace!(
						target: LOG_TARGET,
						"unexpected bitswap response from {peer:?} with {} entries (ignored)",
						responses.len()
					);
				},
			}
		}
	}
}

/// Build the response to a request for `cids`, with `indexed_transaction` looking up a
/// transaction by its hash.
///
/// Returns `None` without looking anything up if more than [`MAX_WANTED_BLOCKS`] are requested:
/// every entry costs a database lookup and, if the block is wanted, a copy of the transaction,
/// and a remote peer can fit a lot of entries into one message.
fn response<Hash: Default + AsMut<[u8]> + Copy + Debug>(
	cids: Vec<(Cid, WantType)>,
	mut indexed_transaction: impl FnMut(Hash) -> Option<Vec<u8>>,
) -> Option<Vec<ResponseType>> {
	if cids.len() > MAX_WANTED_BLOCKS {
		return None;
	}

	let response = cids
		.into_iter()
		.map(|(cid, want_type)| {
			let Some(hash) = transaction_hash::<Hash>(&cid) else {
				log::trace!(target: LOG_TARGET, "unsupported cid {cid:?}");

				return ResponseType::Presence { cid, presence: BlockPresenceType::DontHave };
			};

			match indexed_transaction(hash) {
				Some(transaction) => {
					log::trace!(target: LOG_TARGET, "found cid {cid:?}, hash {hash:?}");

					match want_type {
						WantType::Block => ResponseType::Block { cid, block: transaction },
						_ => ResponseType::Presence { cid, presence: BlockPresenceType::Have },
					}
				},
				None => {
					log::trace!(target: LOG_TARGET, "missing cid {cid:?}, hash {hash:?}");

					ResponseType::Presence { cid, presence: BlockPresenceType::DontHave }
				},
			}
		})
		.collect();

	Some(response)
}

/// Hash of the indexed transaction that `cid` refers to.
///
/// Returns `None` if the digest of `cid`, which the remote peer chooses, is not as long as a
/// hash.
fn transaction_hash<Hash: Default + AsMut<[u8]>>(cid: &Cid) -> Option<Hash> {
	let mut hash = Hash::default();
	let digest = cid.hash().digest();

	if digest.len() != hash.as_mut().len() {
		return None;
	}
	hash.as_mut().copy_from_slice(digest);

	Some(hash)
}

#[cfg(test)]
mod tests {
	use super::*;
	use cid::multihash::Multihash;
	use sp_core::H256;
	use std::cell::Cell;

	fn cid(digest: &[u8]) -> Cid {
		Cid::new_v1(0x55, Multihash::wrap(0x12, digest).unwrap())
	}

	#[test]
	fn request_with_too_many_entries_is_ignored() {
		let request = |entries: usize| vec![(cid(&[1; 32]), WantType::Block); entries];
		let lookups = Cell::new(0);
		let transaction = |_: H256| {
			lookups.set(lookups.get() + 1);
			Some(vec![0u8; 8])
		};

		assert!(response(request(MAX_WANTED_BLOCKS + 1), transaction).is_none());
		assert_eq!(lookups.get(), 0);

		let response = response(request(MAX_WANTED_BLOCKS), transaction).unwrap();
		assert_eq!(response.len(), MAX_WANTED_BLOCKS);
		assert_eq!(lookups.get(), MAX_WANTED_BLOCKS);
	}

	#[test]
	fn transaction_hash_requires_hash_sized_digest() {
		assert_eq!(transaction_hash::<H256>(&cid(&[1; 32])), Some(H256::repeat_byte(1)));

		assert_eq!(transaction_hash::<H256>(&cid(&[])), None);
		assert_eq!(transaction_hash::<H256>(&cid(&[1; 31])), None);
		assert_eq!(transaction_hash::<H256>(&cid(&[1; 33])), None);
	}
}
