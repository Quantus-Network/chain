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

//! Implementation of the `archive_storage` method.

use std::{collections::HashMap, sync::Arc};

use itertools::Itertools;
use sc_client_api::{Backend, ChildInfo, StorageKey, StorageProvider};
use sp_runtime::traits::Block as BlockT;

use super::error::Error as ArchiveError;
use crate::{
	archive::archive::LOG_TARGET,
	common::{
		events::{
			ArchiveStorageDiffEvent, ArchiveStorageDiffItem, ArchiveStorageDiffOperationType,
			ArchiveStorageDiffResult, ArchiveStorageDiffType, StorageResult,
		},
		storage::Storage,
	},
};
use tokio::sync::mpsc;

/// Parse hex-encoded string parameter as raw bytes.
///
/// If the parsing fails, returns an error propagated to the RPC method.
pub fn parse_hex_param(param: String) -> Result<Vec<u8>, ArchiveError> {
	// Methods can accept empty parameters.
	if param.is_empty() {
		return Ok(Default::default())
	}

	array_bytes::hex2bytes(&param).map_err(|_| ArchiveError::InvalidParam(param))
}

#[derive(Debug, PartialEq, Clone)]
pub struct DiffDetails {
	key: StorageKey,
	return_type: ArchiveStorageDiffType,
	child_trie_key: Option<ChildInfo>,
	child_trie_key_string: Option<String>,
}

/// The type of storage query.
#[derive(Debug, PartialEq, Clone, Copy)]
enum FetchStorageType {
	/// Only fetch the value.
	Value,
	/// Only fetch the hash.
	Hash,
	/// Fetch both the value and the hash.
	Both,
}

/// The return value of the `fetch_storage` method.
#[derive(Debug, PartialEq, Clone)]
enum FetchedStorage {
	/// Storage value under a key.
	Value(StorageResult),
	/// Storage hash under a key.
	Hash(StorageResult),
	/// Both storage value and hash under a key.
	Both { value: StorageResult, hash: StorageResult },
}

pub struct ArchiveStorageDiff<Client, Block, BE> {
	client: Storage<Client, Block, BE>,
}

impl<Client, Block, BE> ArchiveStorageDiff<Client, Block, BE> {
	pub fn new(client: Arc<Client>) -> Self {
		Self { client: Storage::new(client) }
	}
}

impl<Client, Block, BE> ArchiveStorageDiff<Client, Block, BE>
where
	Block: BlockT + 'static,
	BE: Backend<Block> + 'static,
	Client: StorageProvider<Block, BE> + Send + Sync + 'static,
{
	/// Fetch the storage from the given key.
	fn fetch_storage(
		&self,
		hash: Block::Hash,
		key: StorageKey,
		maybe_child_trie: Option<ChildInfo>,
		ty: FetchStorageType,
	) -> Result<Option<FetchedStorage>, String> {
		match ty {
			FetchStorageType::Value => {
				let result = self.client.query_value(hash, &key, maybe_child_trie.as_ref())?;

				Ok(result.map(FetchedStorage::Value))
			},

			FetchStorageType::Hash => {
				let result = self.client.query_hash(hash, &key, maybe_child_trie.as_ref())?;

				Ok(result.map(FetchedStorage::Hash))
			},

			FetchStorageType::Both => {
				let Some(value) = self.client.query_value(hash, &key, maybe_child_trie.as_ref())?
				else {
					return Ok(None);
				};

				let Some(hash) = self.client.query_hash(hash, &key, maybe_child_trie.as_ref())?
				else {
					return Ok(None);
				};

				Ok(Some(FetchedStorage::Both { value, hash }))
			},
		}
	}

	/// Check if the key belongs to the provided query items.
	///
	/// A key belongs to the query items when:
	/// - the provided key is a prefix of the key in the query items.
	/// - the query items are empty.
	///
	/// Returns an optional `FetchStorageType` based on the query items.
	/// If the key does not belong to the query items, returns `None`.
	fn belongs_to_query(key: &StorageKey, items: &[DiffDetails]) -> Option<FetchStorageType> {
		// User has requested all keys, by default this fallbacks to fetching the value.
		if items.is_empty() {
			return Some(FetchStorageType::Value)
		}

		let mut value = false;
		let mut hash = false;

		for item in items {
			if key.as_ref().starts_with(&item.key.as_ref()) {
				match item.return_type {
					ArchiveStorageDiffType::Value => value = true,
					ArchiveStorageDiffType::Hash => hash = true,
				}
			}
		}

		match (value, hash) {
			(true, true) => Some(FetchStorageType::Both),
			(true, false) => Some(FetchStorageType::Value),
			(false, true) => Some(FetchStorageType::Hash),
			(false, false) => None,
		}
	}

	/// Send the provided result to the `tx` sender.
	///
	/// Returns `false` if the sender has been closed.
	fn send_result(
		tx: &mpsc::Sender<ArchiveStorageDiffEvent>,
		result: FetchedStorage,
		operation_type: ArchiveStorageDiffOperationType,
		child_trie_key: Option<String>,
	) -> bool {
		let items = match result {
			FetchedStorage::Value(storage_result) | FetchedStorage::Hash(storage_result) =>
				vec![storage_result],
			FetchedStorage::Both { value, hash } => vec![value, hash],
		};

		for item in items {
			let res = ArchiveStorageDiffEvent::StorageDiff(ArchiveStorageDiffResult {
				key: item.key,
				result: item.result,
				operation_type,
				child_trie_key: child_trie_key.clone(),
			});
			if tx.blocking_send(res).is_err() {
				return false
			}
		}

		true
	}

	fn handle_trie_queries_inner(
		&self,
		hash: Block::Hash,
		previous_hash: Block::Hash,
		items: Vec<DiffDetails>,
		tx: &mpsc::Sender<ArchiveStorageDiffEvent>,
	) -> Result<(), String> {
		// Parse the child trie key as `ChildInfo` and `String`.
		let maybe_child_trie = items.first().and_then(|item| item.child_trie_key.clone());
		let maybe_child_trie_str =
			items.first().and_then(|item| item.child_trie_key_string.clone());

		for prefix in disjoint_prefixes(&items) {
			// A key that produces no event never reaches `blocking_send`, so the walk has to
			// check for a disconnected subscriber itself.
			if tx.is_closed() {
				return Ok(())
			}

			// Iterator over the current block and previous block
			// at the same time to compare the keys. This approach effectively
			// leverages backpressure to avoid memory consumption.
			let keys_iter = self.client.raw_keys_iter(hash, &prefix, maybe_child_trie.clone())?;
			let previous_keys_iter =
				self.client.raw_keys_iter(previous_hash, &prefix, maybe_child_trie.clone())?;

			for item in lexicographic_diff(keys_iter, previous_keys_iter) {
				if tx.is_closed() {
					return Ok(())
				}

				let (operation_type, key) = match item {
					Diff::Added(key) => (ArchiveStorageDiffOperationType::Added, key),
					Diff::Deleted(key) => (ArchiveStorageDiffOperationType::Deleted, key),
					Diff::Equal(key) => (ArchiveStorageDiffOperationType::Modified, key),
				};

				let Some(fetch_type) = Self::belongs_to_query(&key, &items) else {
					// The key does not belong the the query items.
					continue;
				};

				let maybe_result = match operation_type {
					ArchiveStorageDiffOperationType::Added =>
						self.fetch_storage(hash, key.clone(), maybe_child_trie.clone(), fetch_type)?,
					ArchiveStorageDiffOperationType::Deleted => self.fetch_storage(
						previous_hash,
						key.clone(),
						maybe_child_trie.clone(),
						fetch_type,
					)?,
					ArchiveStorageDiffOperationType::Modified => {
						let Some(storage_result) = self.fetch_storage(
							hash,
							key.clone(),
							maybe_child_trie.clone(),
							fetch_type,
						)?
						else {
							continue
						};

						let Some(previous_storage_result) = self.fetch_storage(
							previous_hash,
							key.clone(),
							maybe_child_trie.clone(),
							fetch_type,
						)?
						else {
							continue
						};

						// For modified records we need to check the actual storage values.
						if storage_result == previous_storage_result {
							continue
						}

						Some(storage_result)
					},
				};

				if let Some(storage_result) = maybe_result {
					if !Self::send_result(
						&tx,
						storage_result,
						operation_type,
						maybe_child_trie_str.clone(),
					) {
						return Ok(())
					}
				}
			}
		}

		Ok(())
	}

	/// This method will iterate over the keys of the main trie or a child trie and fetch the
	/// given keys. The fetched keys will be sent to the provided `tx` sender to leverage
	/// the backpressure mechanism.
	pub async fn handle_trie_queries(
		&self,
		hash: Block::Hash,
		items: Vec<ArchiveStorageDiffItem<String>>,
		previous_hash: Block::Hash,
		tx: mpsc::Sender<ArchiveStorageDiffEvent>,
	) -> Result<(), tokio::task::JoinError> {
		let this = ArchiveStorageDiff { client: self.client.clone() };

		tokio::task::spawn_blocking(move || {
			// The subscriber may have left while this task waited for a blocking thread.
			if tx.is_closed() {
				return
			}

			// Deduplicate the items.
			let mut trie_items = match deduplicate_storage_diff_items(items) {
				Ok(items) => items,
				Err(error) => {
					let _ = tx.blocking_send(ArchiveStorageDiffEvent::err(error.to_string()));
					return
				},
			};
			// Default to using the main storage trie if no items are provided.
			if trie_items.is_empty() {
				trie_items.push(Vec::new());
			}
			log::trace!(target: LOG_TARGET, "Storage diff deduplicated items: {:?}", trie_items);

			// A block does not differ from itself. Opening its trie instead of walking it still
			// reports a block that has no state.
			if hash == previous_hash {
				let event = match this.client.raw_keys_iter(hash, &StorageKey(Vec::new()), None) {
					Ok(_) => ArchiveStorageDiffEvent::StorageDiffDone,
					Err(error) => ArchiveStorageDiffEvent::err(error),
				};
				let _ = tx.blocking_send(event);

				return
			}

			for items in trie_items {
				log::trace!(
					target: LOG_TARGET,
					"handle_trie_queries: hash={:?}, previous_hash={:?}, items={:?}",
					hash,
					previous_hash,
					items
				);

				let result = this.handle_trie_queries_inner(hash, previous_hash, items, &tx);

				if let Err(error) = result {
					log::trace!(
						target: LOG_TARGET,
						"handle_trie_queries: sending error={:?}",
						error,
					);

					let _ = tx.blocking_send(ArchiveStorageDiffEvent::err(error));

					return
				} else {
					log::trace!(
						target: LOG_TARGET,
						"handle_trie_queries: sending storage diff done",
					);
				}
			}

			let _ = tx.blocking_send(ArchiveStorageDiffEvent::StorageDiffDone);
		})
		.await?;

		Ok(())
	}
}

/// The result of the `lexicographic_diff` method.
#[derive(Debug, PartialEq)]
enum Diff<T> {
	Added(T),
	Deleted(T),
	Equal(T),
}

/// Compare two iterators lexicographically and return the differences.
fn lexicographic_diff<T, LeftIter, RightIter>(
	mut left: LeftIter,
	mut right: RightIter,
) -> impl Iterator<Item = Diff<T>>
where
	T: Ord,
	LeftIter: Iterator<Item = T>,
	RightIter: Iterator<Item = T>,
{
	let mut a = left.next();
	let mut b = right.next();

	core::iter::from_fn(move || match (a.take(), b.take()) {
		(Some(a_value), Some(b_value)) =>
			if a_value < b_value {
				b = Some(b_value);
				a = left.next();

				Some(Diff::Added(a_value))
			} else if a_value > b_value {
				a = Some(a_value);
				b = right.next();

				Some(Diff::Deleted(b_value))
			} else {
				a = left.next();
				b = right.next();

				Some(Diff::Equal(a_value))
			},
		(Some(a_value), None) => {
			a = left.next();
			Some(Diff::Added(a_value))
		},
		(None, Some(b_value)) => {
			b = right.next();
			Some(Diff::Deleted(b_value))
		},
		(None, None) => None,
	})
}

/// The requested key prefixes in lexicographic order, without those that a shorter one covers.
///
/// Walking them in turn visits every requested key once, in the order of a walk of the whole trie.
fn disjoint_prefixes(items: &[DiffDetails]) -> Vec<StorageKey> {
	// No items request every key.
	if items.is_empty() {
		return vec![StorageKey(Vec::new())]
	}

	let mut prefixes: Vec<_> = items.iter().map(|item| item.key.clone()).collect();
	prefixes.sort();
	prefixes.dedup_by(|prefix, shorter| prefix.as_ref().starts_with(shorter.as_ref()));
	prefixes
}

/// Deduplicate the provided items and return a list of `DiffDetails`.
///
/// Each list corresponds to a single child trie or the main trie.
fn deduplicate_storage_diff_items(
	items: Vec<ArchiveStorageDiffItem<String>>,
) -> Result<Vec<Vec<DiffDetails>>, ArchiveError> {
	let mut deduplicated: HashMap<Option<ChildInfo>, Vec<DiffDetails>> = HashMap::new();

	for diff_item in items {
		// Ensure the provided hex keys are valid before deduplication.
		let key = StorageKey(parse_hex_param(diff_item.key)?);
		let child_trie_key_string = diff_item.child_trie_key.clone();
		let child_trie_key = diff_item
			.child_trie_key
			.map(|child_trie_key| parse_hex_param(child_trie_key))
			.transpose()?
			.map(ChildInfo::new_default_from_vec);

		deduplicated.entry(child_trie_key.clone()).or_default().push(DiffDetails {
			key,
			return_type: diff_item.return_type,
			child_trie_key,
			child_trie_key_string,
		});
	}

	Ok(deduplicated
		.into_iter()
		.sorted_by_key(|(child_trie_key, _)| child_trie_key.clone())
		.map(|(_, mut items)| {
			// In this order the keys that a shorter key of the same return type covers
			// directly follow it, so only the shortest is kept.
			items.sort_by(|a, b| (a.return_type as u8, &a.key).cmp(&(b.return_type as u8, &b.key)));
			items.dedup_by(|item, shorter| {
				item.return_type == shorter.return_type &&
					item.key.as_ref().starts_with(shorter.key.as_ref())
			});
			items
		})
		.collect())
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{common::events::StorageResultType, hex_string};
	use parking_lot::Mutex;
	use sc_client_api::{
		in_mem, KeysIter, MerkleValue, PairsIter, StateBackend, StateBackendFor, StorageData,
	};
	use sp_runtime::{
		generic,
		traits::{BlakeTwo256, Hash as _},
		OpaqueExtrinsic, StateVersion,
	};
	use std::{
		collections::BTreeMap,
		sync::atomic::{AtomicUsize, Ordering},
	};

	type Block = generic::Block<generic::Header<u64, BlakeTwo256>, OpaqueExtrinsic>;
	type Hash = <Block as BlockT>::Hash;
	type Backend = in_mem::Backend<Block>;
	type State = StateBackendFor<Backend, Block>;

	/// Serves the main trie of the blocks it holds.
	#[derive(Default)]
	struct Client {
		states: HashMap<Hash, State>,
		values_read: AtomicUsize,
		/// Dropped by the first value read, which disconnects the subscriber during a walk.
		subscriber: Mutex<Option<mpsc::Receiver<ArchiveStorageDiffEvent>>>,
	}

	impl Client {
		fn state(&self, hash: Hash) -> sp_blockchain::Result<&State> {
			self.states
				.get(&hash)
				.ok_or_else(|| sp_blockchain::Error::UnknownBlock(hash.to_string()))
		}
	}

	impl StorageProvider<Block, Backend> for Client {
		fn storage(
			&self,
			hash: Hash,
			key: &StorageKey,
		) -> sp_blockchain::Result<Option<StorageData>> {
			self.values_read.fetch_add(1, Ordering::Relaxed);
			self.subscriber.lock().take();
			Ok(self.state(hash)?.storage(&key.0).unwrap().map(StorageData))
		}

		fn storage_hash(
			&self,
			hash: Hash,
			key: &StorageKey,
		) -> sp_blockchain::Result<Option<Hash>> {
			Ok(self.state(hash)?.storage_hash(&key.0).unwrap())
		}

		fn storage_keys(
			&self,
			hash: Hash,
			prefix: Option<&StorageKey>,
			start_key: Option<&StorageKey>,
		) -> sp_blockchain::Result<KeysIter<State, Block>> {
			Ok(KeysIter::new(self.state(hash)?.clone(), prefix, start_key).unwrap())
		}

		fn storage_pairs(
			&self,
			_: Hash,
			_: Option<&StorageKey>,
			_: Option<&StorageKey>,
		) -> sp_blockchain::Result<PairsIter<State, Block>> {
			unimplemented!()
		}

		fn child_storage(
			&self,
			_: Hash,
			_: &ChildInfo,
			_: &StorageKey,
		) -> sp_blockchain::Result<Option<StorageData>> {
			unimplemented!()
		}

		fn child_storage_keys(
			&self,
			_: Hash,
			_: ChildInfo,
			_: Option<&StorageKey>,
			_: Option<&StorageKey>,
		) -> sp_blockchain::Result<KeysIter<State, Block>> {
			unimplemented!()
		}

		fn child_storage_hash(
			&self,
			_: Hash,
			_: &ChildInfo,
			_: &StorageKey,
		) -> sp_blockchain::Result<Option<Hash>> {
			unimplemented!()
		}

		fn closest_merkle_value(
			&self,
			_: Hash,
			_: &StorageKey,
		) -> sp_blockchain::Result<Option<MerkleValue<Hash>>> {
			unimplemented!()
		}

		fn child_closest_merkle_value(
			&self,
			_: Hash,
			_: &ChildInfo,
			_: &StorageKey,
		) -> sp_blockchain::Result<Option<MerkleValue<Hash>>> {
			unimplemented!()
		}
	}

	fn state(values: &[(&[u8], &[u8])]) -> State {
		let values: BTreeMap<_, _> =
			values.iter().map(|(key, value)| (key.to_vec(), value.to_vec())).collect();
		(values, StateVersion::V1).into()
	}

	fn item(key: &[u8], return_type: ArchiveStorageDiffType) -> DiffDetails {
		DiffDetails {
			key: StorageKey(key.to_vec()),
			return_type,
			child_trie_key: None,
			child_trie_key_string: None,
		}
	}

	#[test]
	fn disjoint_prefixes_are_sorted_and_cover_each_key_once() {
		let items = [
			item(&[2], ArchiveStorageDiffType::Value),
			item(&[1, 2], ArchiveStorageDiffType::Hash),
			item(&[1, 2, 3], ArchiveStorageDiffType::Value),
			item(&[1], ArchiveStorageDiffType::Value),
		];
		assert_eq!(disjoint_prefixes(&items), vec![StorageKey(vec![1]), StorageKey(vec![2])]);

		assert_eq!(disjoint_prefixes(&[]), vec![StorageKey(vec![])]);
	}

	#[test]
	fn walk_stops_when_the_subscriber_disconnects() {
		let (tx, rx) = mpsc::channel(1);
		let (previous_hash, hash) = (Hash::repeat_byte(1), Hash::repeat_byte(2));
		let unchanged = || state(&[(&[1], &[0]), (&[2], &[0]), (&[3], &[0])]);
		let client = Arc::new(Client {
			states: [(previous_hash, unchanged()), (hash, unchanged())].into(),
			subscriber: Mutex::new(Some(rx)),
			..Default::default()
		});

		// No key differs between the two blocks, so the walk sends no event.
		ArchiveStorageDiff::new(client.clone())
			.handle_trie_queries_inner(hash, previous_hash, vec![], &tx)
			.unwrap();

		// Only the first key was compared, at both blocks.
		assert_eq!(client.values_read.load(Ordering::Relaxed), 2);
	}

	#[test]
	fn dead_subscription_opens_no_trie() {
		let (tx, _) = mpsc::channel(1);
		// A client without blocks fails to open the trie of one.
		let client = Arc::new(Client::default());

		ArchiveStorageDiff::new(client)
			.handle_trie_queries_inner(Hash::repeat_byte(2), Hash::repeat_byte(1), vec![], &tx)
			.unwrap();
	}

	#[tokio::test]
	async fn block_is_not_walked_against_itself() {
		let (tx, mut rx) = mpsc::channel(1);
		let hash = Hash::repeat_byte(1);
		let client = Arc::new(Client {
			states: [(hash, state(&[(&[1], &[0]), (&[2], &[0])]))].into(),
			..Default::default()
		});

		ArchiveStorageDiff::new(client.clone())
			.handle_trie_queries(hash, vec![], hash, tx)
			.await
			.unwrap();

		assert_eq!(rx.recv().await, Some(ArchiveStorageDiffEvent::StorageDiffDone));
		assert_eq!(client.values_read.load(Ordering::Relaxed), 0);
	}

	#[tokio::test]
	async fn unknown_block_against_itself_is_an_error() {
		let (tx, mut rx) = mpsc::channel(1);
		let hash = Hash::repeat_byte(1);

		ArchiveStorageDiff::new(Arc::new(Client::default()))
			.handle_trie_queries(hash, vec![], hash, tx)
			.await
			.unwrap();

		assert!(rx.recv().await.unwrap().is_err());
	}

	#[test]
	fn walk_reports_the_changes_under_the_requested_prefixes() {
		let (tx, mut rx) = mpsc::channel(16);
		let (previous_hash, hash) = (Hash::repeat_byte(1), Hash::repeat_byte(2));
		let client = Arc::new(Client {
			states: [
				(
					previous_hash,
					state(&[(&[1, 1], &[0]), (&[1, 2], &[0]), (&[2], &[0]), (&[3], &[0])]),
				),
				(hash, state(&[(&[1, 1], &[1]), (&[1, 2], &[0]), (&[1, 3], &[1]), (&[3], &[1])])),
			]
			.into(),
			..Default::default()
		});
		let items = vec![
			item(&[2], ArchiveStorageDiffType::Value),
			item(&[1, 1], ArchiveStorageDiffType::Hash),
			item(&[1], ArchiveStorageDiffType::Value),
		];

		ArchiveStorageDiff::new(client)
			.handle_trie_queries_inner(hash, previous_hash, items, &tx)
			.unwrap();

		let event = |key: &[u8], result, operation_type| {
			ArchiveStorageDiffEvent::StorageDiff(ArchiveStorageDiffResult {
				key: hex_string(&key),
				result,
				operation_type,
				child_trie_key: None,
			})
		};
		let value = |value: &[u8]| StorageResultType::Value(hex_string(&value));
		let expected = vec![
			event(&[1, 1], value(&[1]), ArchiveStorageDiffOperationType::Modified),
			event(
				&[1, 1],
				StorageResultType::Hash(hex_string(&BlakeTwo256::hash(&[1]).as_ref())),
				ArchiveStorageDiffOperationType::Modified,
			),
			event(&[1, 3], value(&[1]), ArchiveStorageDiffOperationType::Added),
			event(&[2], value(&[0]), ArchiveStorageDiffOperationType::Deleted),
		];
		assert_eq!(std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>(), expected);
	}

	#[test]
	fn dedup_empty() {
		let items = vec![];
		let result = deduplicate_storage_diff_items(items).unwrap();
		assert!(result.is_empty());
	}

	#[test]
	fn dedup_single() {
		let items = vec![ArchiveStorageDiffItem {
			key: "0x01".into(),
			return_type: ArchiveStorageDiffType::Value,
			child_trie_key: None,
		}];
		let result = deduplicate_storage_diff_items(items).unwrap();
		assert_eq!(result.len(), 1);
		assert_eq!(result[0].len(), 1);

		let expected = DiffDetails {
			key: StorageKey(vec![1]),
			return_type: ArchiveStorageDiffType::Value,
			child_trie_key: None,
			child_trie_key_string: None,
		};
		assert_eq!(result[0][0], expected);
	}

	#[test]
	fn dedup_with_different_keys() {
		let items = vec![
			ArchiveStorageDiffItem {
				key: "0x01".into(),
				return_type: ArchiveStorageDiffType::Value,
				child_trie_key: None,
			},
			ArchiveStorageDiffItem {
				key: "0x02".into(),
				return_type: ArchiveStorageDiffType::Value,
				child_trie_key: None,
			},
		];
		let result = deduplicate_storage_diff_items(items).unwrap();
		assert_eq!(result.len(), 1);
		assert_eq!(result[0].len(), 2);

		let expected = vec![
			DiffDetails {
				key: StorageKey(vec![1]),
				return_type: ArchiveStorageDiffType::Value,
				child_trie_key: None,
				child_trie_key_string: None,
			},
			DiffDetails {
				key: StorageKey(vec![2]),
				return_type: ArchiveStorageDiffType::Value,
				child_trie_key: None,
				child_trie_key_string: None,
			},
		];
		assert_eq!(result[0], expected);
	}

	#[test]
	fn dedup_with_same_keys() {
		// Identical keys.
		let items = vec![
			ArchiveStorageDiffItem {
				key: "0x01".into(),
				return_type: ArchiveStorageDiffType::Value,
				child_trie_key: None,
			},
			ArchiveStorageDiffItem {
				key: "0x01".into(),
				return_type: ArchiveStorageDiffType::Value,
				child_trie_key: None,
			},
		];
		let result = deduplicate_storage_diff_items(items).unwrap();
		assert_eq!(result.len(), 1);
		assert_eq!(result[0].len(), 1);

		let expected = vec![DiffDetails {
			key: StorageKey(vec![1]),
			return_type: ArchiveStorageDiffType::Value,
			child_trie_key: None,
			child_trie_key_string: None,
		}];
		assert_eq!(result[0], expected);
	}

	#[test]
	fn dedup_with_same_prefix() {
		// Identical keys.
		let items = vec![
			ArchiveStorageDiffItem {
				key: "0x01".into(),
				return_type: ArchiveStorageDiffType::Value,
				child_trie_key: None,
			},
			ArchiveStorageDiffItem {
				key: "0x01ff".into(),
				return_type: ArchiveStorageDiffType::Value,
				child_trie_key: None,
			},
		];
		let result = deduplicate_storage_diff_items(items).unwrap();
		assert_eq!(result.len(), 1);
		assert_eq!(result[0].len(), 1);

		let expected = vec![DiffDetails {
			key: StorageKey(vec![1]),
			return_type: ArchiveStorageDiffType::Value,
			child_trie_key: None,
			child_trie_key_string: None,
		}];
		assert_eq!(result[0], expected);
	}

	#[test]
	fn dedup_with_different_return_types() {
		let items = vec![
			ArchiveStorageDiffItem {
				key: "0x01".into(),
				return_type: ArchiveStorageDiffType::Value,
				child_trie_key: None,
			},
			ArchiveStorageDiffItem {
				key: "0x01".into(),
				return_type: ArchiveStorageDiffType::Hash,
				child_trie_key: None,
			},
		];
		let result = deduplicate_storage_diff_items(items).unwrap();
		assert_eq!(result.len(), 1);
		assert_eq!(result[0].len(), 2);

		let expected = vec![
			DiffDetails {
				key: StorageKey(vec![1]),
				return_type: ArchiveStorageDiffType::Value,
				child_trie_key: None,
				child_trie_key_string: None,
			},
			DiffDetails {
				key: StorageKey(vec![1]),
				return_type: ArchiveStorageDiffType::Hash,
				child_trie_key: None,
				child_trie_key_string: None,
			},
		];
		assert_eq!(result[0], expected);
	}

	#[test]
	fn dedup_with_different_child_tries() {
		let items = vec![
			ArchiveStorageDiffItem {
				key: "0x01".into(),
				return_type: ArchiveStorageDiffType::Value,
				child_trie_key: Some("0x01".into()),
			},
			ArchiveStorageDiffItem {
				key: "0x01".into(),
				return_type: ArchiveStorageDiffType::Value,
				child_trie_key: Some("0x02".into()),
			},
		];
		let result = deduplicate_storage_diff_items(items).unwrap();
		assert_eq!(result.len(), 2);
		assert_eq!(result[0].len(), 1);
		assert_eq!(result[1].len(), 1);

		let expected = vec![
			vec![DiffDetails {
				key: StorageKey(vec![1]),
				return_type: ArchiveStorageDiffType::Value,
				child_trie_key: Some(ChildInfo::new_default_from_vec(vec![1])),
				child_trie_key_string: Some("0x01".into()),
			}],
			vec![DiffDetails {
				key: StorageKey(vec![1]),
				return_type: ArchiveStorageDiffType::Value,
				child_trie_key: Some(ChildInfo::new_default_from_vec(vec![2])),
				child_trie_key_string: Some("0x02".into()),
			}],
		];
		assert_eq!(result, expected);
	}

	#[test]
	fn dedup_with_same_child_tries() {
		let items = vec![
			ArchiveStorageDiffItem {
				key: "0x01".into(),
				return_type: ArchiveStorageDiffType::Value,
				child_trie_key: Some("0x01".into()),
			},
			ArchiveStorageDiffItem {
				key: "0x01".into(),
				return_type: ArchiveStorageDiffType::Value,
				child_trie_key: Some("0x01".into()),
			},
		];
		let result = deduplicate_storage_diff_items(items).unwrap();
		assert_eq!(result.len(), 1);
		assert_eq!(result[0].len(), 1);

		let expected = vec![DiffDetails {
			key: StorageKey(vec![1]),
			return_type: ArchiveStorageDiffType::Value,
			child_trie_key: Some(ChildInfo::new_default_from_vec(vec![1])),
			child_trie_key_string: Some("0x01".into()),
		}];
		assert_eq!(result[0], expected);
	}

	#[test]
	fn dedup_with_shorter_key_reverse_order() {
		let items = vec![
			ArchiveStorageDiffItem {
				key: "0x01ff".into(),
				return_type: ArchiveStorageDiffType::Value,
				child_trie_key: None,
			},
			ArchiveStorageDiffItem {
				key: "0x01".into(),
				return_type: ArchiveStorageDiffType::Value,
				child_trie_key: None,
			},
		];
		let result = deduplicate_storage_diff_items(items).unwrap();
		assert_eq!(result.len(), 1);
		assert_eq!(result[0].len(), 1);

		let expected = vec![DiffDetails {
			key: StorageKey(vec![1]),
			return_type: ArchiveStorageDiffType::Value,
			child_trie_key: None,
			child_trie_key_string: None,
		}];
		assert_eq!(result[0], expected);
	}

	#[test]
	fn dedup_with_shorter_key_after_longer_keys() {
		let item = |key: &str, return_type| ArchiveStorageDiffItem {
			key: key.into(),
			return_type,
			child_trie_key: None,
		};
		let items = vec![
			item("0x01aa", ArchiveStorageDiffType::Value),
			item("0x01bb", ArchiveStorageDiffType::Value),
			item("0x01cc", ArchiveStorageDiffType::Hash),
			item("0x01", ArchiveStorageDiffType::Value),
		];
		let result = deduplicate_storage_diff_items(items).unwrap();

		let expected = vec![vec![
			DiffDetails {
				key: StorageKey(vec![1]),
				return_type: ArchiveStorageDiffType::Value,
				child_trie_key: None,
				child_trie_key_string: None,
			},
			DiffDetails {
				key: StorageKey(vec![1, 0xcc]),
				return_type: ArchiveStorageDiffType::Hash,
				child_trie_key: None,
				child_trie_key_string: None,
			},
		]];
		assert_eq!(result, expected);
	}

	#[test]
	fn dedup_multiple_child_tries() {
		let items = vec![
			ArchiveStorageDiffItem {
				key: "0x02".into(),
				return_type: ArchiveStorageDiffType::Value,
				child_trie_key: None,
			},
			ArchiveStorageDiffItem {
				key: "0x01".into(),
				return_type: ArchiveStorageDiffType::Value,
				child_trie_key: Some("0x01".into()),
			},
			ArchiveStorageDiffItem {
				key: "0x02".into(),
				return_type: ArchiveStorageDiffType::Hash,
				child_trie_key: Some("0x01".into()),
			},
			ArchiveStorageDiffItem {
				key: "0x01".into(),
				return_type: ArchiveStorageDiffType::Value,
				child_trie_key: Some("0x02".into()),
			},
			ArchiveStorageDiffItem {
				key: "0x01".into(),
				return_type: ArchiveStorageDiffType::Hash,
				child_trie_key: Some("0x02".into()),
			},
			ArchiveStorageDiffItem {
				key: "0x01ff".into(),
				return_type: ArchiveStorageDiffType::Value,
				child_trie_key: Some("0x02".into()),
			},
		];

		let result = deduplicate_storage_diff_items(items).unwrap();

		let expected = vec![
			vec![DiffDetails {
				key: StorageKey(vec![2]),
				return_type: ArchiveStorageDiffType::Value,
				child_trie_key: None,
				child_trie_key_string: None,
			}],
			vec![
				DiffDetails {
					key: StorageKey(vec![1]),
					return_type: ArchiveStorageDiffType::Value,
					child_trie_key: Some(ChildInfo::new_default_from_vec(vec![1])),
					child_trie_key_string: Some("0x01".into()),
				},
				DiffDetails {
					key: StorageKey(vec![2]),
					return_type: ArchiveStorageDiffType::Hash,
					child_trie_key: Some(ChildInfo::new_default_from_vec(vec![1])),
					child_trie_key_string: Some("0x01".into()),
				},
			],
			vec![
				DiffDetails {
					key: StorageKey(vec![1]),
					return_type: ArchiveStorageDiffType::Value,
					child_trie_key: Some(ChildInfo::new_default_from_vec(vec![2])),
					child_trie_key_string: Some("0x02".into()),
				},
				DiffDetails {
					key: StorageKey(vec![1]),
					return_type: ArchiveStorageDiffType::Hash,
					child_trie_key: Some(ChildInfo::new_default_from_vec(vec![2])),
					child_trie_key_string: Some("0x02".into()),
				},
			],
		];

		assert_eq!(result, expected);
	}

	#[test]
	fn test_lexicographic_diff() {
		let left = vec![1, 2, 3, 4, 5];
		let right = vec![2, 3, 4, 5, 6];

		let diff = lexicographic_diff(left.into_iter(), right.into_iter()).collect::<Vec<_>>();
		let expected = vec![
			Diff::Added(1),
			Diff::Equal(2),
			Diff::Equal(3),
			Diff::Equal(4),
			Diff::Equal(5),
			Diff::Deleted(6),
		];
		assert_eq!(diff, expected);
	}

	#[test]
	fn test_lexicographic_diff_one_side_empty() {
		let left = vec![];
		let right = vec![1, 2, 3, 4, 5, 6];

		let diff = lexicographic_diff(left.into_iter(), right.into_iter()).collect::<Vec<_>>();
		let expected = vec![
			Diff::Deleted(1),
			Diff::Deleted(2),
			Diff::Deleted(3),
			Diff::Deleted(4),
			Diff::Deleted(5),
			Diff::Deleted(6),
		];
		assert_eq!(diff, expected);

		let left = vec![1, 2, 3, 4, 5, 6];
		let right = vec![];

		let diff = lexicographic_diff(left.into_iter(), right.into_iter()).collect::<Vec<_>>();
		let expected = vec![
			Diff::Added(1),
			Diff::Added(2),
			Diff::Added(3),
			Diff::Added(4),
			Diff::Added(5),
			Diff::Added(6),
		];
		assert_eq!(diff, expected);
	}
}
