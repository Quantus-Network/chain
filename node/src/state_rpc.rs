//! Replacements for the `state_getKeys` and `state_subscribeStorage` handlers of sc-rpc, which
//! hold an answer of unbounded size in memory.

use std::{collections::HashSet, sync::Arc};

use futures::{future, stream, Stream, StreamExt};
use jsonrpsee::{
	core::{async_trait, RpcResult, SubscriptionResult},
	proc_macros::rpc,
	tokio,
	types::{
		error::{OVERSIZED_RESPONSE_CODE, OVERSIZED_RESPONSE_MSG},
		ErrorObject, ErrorObjectOwned, SubscriptionId, SubscriptionPayload, SubscriptionResponse,
	},
	Extensions, PendingSubscriptionSink,
};
use quantus_runtime::opaque::Block;
use sc_client_api::{BlockchainEvents, StorageEventStream, StorageNotification, StorageProvider};
use sc_rpc::utils::{BoundedVecDeque, PendingSubscription};
use sc_rpc_api::{check_if_safe, state::Error};
use sc_rpc_server::MaxResponseSize;
use sc_service::TFullBackend;
use sp_blockchain::HeaderBackend;
use sp_core::{
	storage::{StorageChangeSet, StorageData, StorageKey},
	H256,
};

/// The most keys that `state_getKeys` returns, which is the most that `state_getKeysPaged`
/// returns in a page.
const MAX_STORAGE_KEYS: usize = 1000;

/// The `state_getKeys` and `state_subscribeStorage` methods, on the wire as sc-rpc serves them.
#[rpc(server)]
pub trait BoundedStateApi {
	/// Returns the keys with `prefix`, unless there are more than [`MAX_STORAGE_KEYS`].
	#[method(name = "state_getKeys", blocking)]
	fn storage_keys(&self, prefix: StorageKey, hash: Option<H256>) -> RpcResult<Vec<StorageKey>>;

	/// Subscribes to the values of `keys` and their changes, unless a response cannot hold the
	/// notification of the values. Without `keys`, subscribes a trusted caller to the changes of
	/// every key. The subscription ends at the changes of a block whose notification a response
	/// cannot hold.
	#[subscription(
		name = "state_subscribeStorage" => "state_storage",
		unsubscribe = "state_unsubscribeStorage",
		item = StorageChangeSet<H256>,
		with_extensions,
	)]
	async fn subscribe_storage(&self, keys: Option<Vec<StorageKey>>) -> SubscriptionResult;
}

/// The server's error for a response that is too big, with the `limit` that it exceeds.
fn response_too_big(limit: String) -> ErrorObjectOwned {
	ErrorObject::owned(OVERSIZED_RESPONSE_CODE, OVERSIZED_RESPONSE_MSG, Some(limit))
}

fn client_error(error: sp_blockchain::Error) -> ErrorObjectOwned {
	Error::Client(Box::new(error)).into()
}

/// `keys`, or `None` if there are more than [`MAX_STORAGE_KEYS`].
fn at_most_max_storage_keys(keys: impl Iterator<Item = StorageKey>) -> Option<Vec<StorageKey>> {
	let keys: Vec<_> = keys.take(MAX_STORAGE_KEYS + 1).collect();
	(keys.len() <= MAX_STORAGE_KEYS).then_some(keys)
}

/// The size in bytes of the notification of `change_set` to the subscription `id` of `method`.
fn notification_size(
	method: &str,
	id: SubscriptionId,
	change_set: &StorageChangeSet<H256>,
) -> usize {
	let payload = SubscriptionPayload { subscription: id, result: change_set };
	serde_json::to_string(&SubscriptionResponse::new(method.into(), payload))
		.map_or(usize::MAX, |notification| notification.len())
}

/// The size in bytes of the JSON of `bytes`, a string of `0x` and two hex digits for each byte.
fn hex_json_size(bytes: &[u8]) -> usize {
	"\"0x\"".len() + 2 * bytes.len()
}

/// `changes`, or `None` if they add more than `max_changes_size` bytes to the JSON of a change
/// set.
fn bounded_changes(
	changes: impl Iterator<Item = (StorageKey, Option<StorageData>)>,
	max_changes_size: usize,
) -> Option<Vec<(StorageKey, Option<StorageData>)>> {
	let mut remaining = max_changes_size;
	changes
		.enumerate()
		.map(|(position, (key, value))| {
			let value_size = value.as_ref().map_or("null".len(), |value| hex_json_size(&value.0));
			// A change is `["0x..","0x.."]`, after a comma unless it is the first.
			let change_size =
				"[,]".len() + hex_json_size(&key.0) + value_size + usize::from(position > 0);
			remaining = remaining.checked_sub(change_size)?;
			Some((key, value))
		})
		.collect()
}

/// Each of `keys` once with its value in `storage`, or `None` if they add more than
/// `max_changes_size` bytes to the JSON of a change set.
fn initial_changes(
	keys: &[StorageKey],
	max_changes_size: usize,
	storage: impl Fn(&StorageKey) -> Option<StorageData>,
) -> Option<Vec<(StorageKey, Option<StorageData>)>> {
	let mut seen = HashSet::new();
	let changes = keys
		.iter()
		.filter(|key| seen.insert(*key))
		.map(|key| (key.clone(), storage(key)));
	bounded_changes(changes, max_changes_size)
}

/// The top-level changes of each of `notifications`, up to the first whose changes add more than
/// `max_changes_size` bytes to the JSON of a change set.
fn later_change_sets(
	notifications: StorageEventStream<H256>,
	max_changes_size: usize,
) -> impl Stream<Item = StorageChangeSet<H256>> {
	notifications.scan((), move |_, StorageNotification { block, changes }| {
		let top_level_changes = changes
			.iter()
			.filter(|(child_key, ..)| child_key.is_none())
			.map(|(_, key, value)| (key.clone(), value.cloned()));
		let changes = bounded_changes(top_level_changes, max_changes_size);
		if changes.is_none() {
			log::debug!(
				target: "rpc",
				"The changes of block {block:?} exceed the response size; dropping the storage subscription",
			);
		}
		future::ready(changes.map(|changes| StorageChangeSet { block, changes }))
	})
}

/// The values of `keys` at the best block of `client`, then their changes in each later block.
/// Refused if a response of the endpoint cannot hold the notification of the values to `pending`,
/// and ended at the changes of a block whose notification it cannot hold. A request without
/// [`MaxResponseSize`] is one from inside the node, whose response has no limit. Without `keys`,
/// the changes of every key, for a trusted caller.
fn storage_changes<C>(
	client: &C,
	pending: &PendingSubscriptionSink,
	ext: &Extensions,
	keys: Option<Vec<StorageKey>>,
) -> Result<impl Stream<Item = StorageChangeSet<H256>> + Unpin + Send + 'static, ErrorObjectOwned>
where
	C: StorageProvider<Block, TFullBackend<Block>> + BlockchainEvents<Block> + HeaderBackend<Block>,
{
	if keys.is_none() {
		check_if_safe(ext)?;
	}
	let notifications = client
		.storage_changes_notification_stream(keys.as_deref(), None)
		.map_err(client_error)?;

	let block = client.info().best_hash;
	let max_response_size = ext.get::<MaxResponseSize>().map_or(usize::MAX, |max| max.0 as usize);
	let without_changes = StorageChangeSet { block, changes: Vec::new() };
	let max_changes_size = max_response_size.saturating_sub(notification_size(
		pending.method_name(),
		pending.subscription_id(),
		&without_changes,
	));

	let initial = keys
		.map(|keys| {
			let storage = |key: &StorageKey| client.storage(block, key).ok().flatten();
			initial_changes(&keys, max_changes_size, storage)
				.map(|changes| StorageChangeSet { block, changes })
				.ok_or_else(|| {
					response_too_big(format!("Exceeded max limit of {max_response_size}"))
				})
		})
		.transpose()?;

	Ok(stream::iter(initial)
		.chain(later_change_sets(notifications, max_changes_size))
		.filter(|change_set| future::ready(!change_set.changes.is_empty())))
}

/// Handler of the bounded `state_getKeys` and `state_subscribeStorage`.
pub struct BoundedState<C> {
	client: Arc<C>,
}

impl<C> BoundedState<C> {
	/// Create a new handler that reads the state of `client`.
	pub fn new(client: Arc<C>) -> Self {
		Self { client }
	}
}

#[async_trait]
impl<C> BoundedStateApiServer for BoundedState<C>
where
	C: StorageProvider<Block, TFullBackend<Block>>
		+ BlockchainEvents<Block>
		+ HeaderBackend<Block>
		+ Send
		+ Sync
		+ 'static,
{
	fn storage_keys(&self, prefix: StorageKey, hash: Option<H256>) -> RpcResult<Vec<StorageKey>> {
		let block = hash.unwrap_or_else(|| self.client.info().best_hash);
		let keys = self.client.storage_keys(block, Some(&prefix), None).map_err(client_error)?;
		at_most_max_storage_keys(keys).ok_or_else(|| {
			response_too_big(format!(
				"More than {MAX_STORAGE_KEYS} keys, page through them with state_getKeysPaged"
			))
		})
	}

	async fn subscribe_storage(
		&self,
		pending: PendingSubscriptionSink,
		ext: &Extensions,
		keys: Option<Vec<StorageKey>>,
	) -> SubscriptionResult {
		let (client, ext) = (self.client.clone(), ext.clone());
		// Reading the values of the keys blocks, so it is kept off the threads that serve the
		// calls of every connection.
		let (pending, changes) = tokio::task::spawn_blocking(move || {
			let changes = storage_changes(&*client, &pending, &ext, keys);
			(pending, changes)
		})
		.await?;
		match changes {
			// The server holds the parameters of the request until this call returns, so the
			// subscription is served by a task of its own.
			Ok(changes) => drop(tokio::spawn(
				PendingSubscription::from(pending)
					.pipe_from_stream(changes, BoundedVecDeque::default()),
			)),
			Err(error) => pending.reject(error).await,
		}
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use sc_client_api::StorageNotifications;
	use std::{cell::Cell, iter};

	fn key(index: u32) -> StorageKey {
		StorageKey(index.to_be_bytes().to_vec())
	}

	#[test]
	fn storage_keys_are_read_up_to_one_beyond_the_most_returned() {
		let most = MAX_STORAGE_KEYS as u32;
		let keys = at_most_max_storage_keys((0..most).map(key));
		assert_eq!(keys.map(|keys| keys.len()), Some(MAX_STORAGE_KEYS));

		let mut unbounded = (0..).map(key);
		assert_eq!(at_most_max_storage_keys(&mut unbounded), None);
		assert_eq!(unbounded.next(), Some(key(most + 1)));
	}

	#[test]
	fn initial_changes_hold_each_key_once() {
		let reads = Cell::new(0);
		let storage = |key: &StorageKey| {
			reads.set(reads.get() + 1);
			(*key == self::key(1)).then(|| StorageData(vec![7; 32]))
		};

		let changes = initial_changes(&[key(1), key(2), key(1), key(1)], usize::MAX, storage);

		assert_eq!(changes, Some(vec![(key(1), Some(StorageData(vec![7; 32]))), (key(2), None)]));
		assert_eq!(reads.get(), 2);
	}

	/// A notification holds three changes: of a value, of no value and of an empty value. It
	/// fits in a response of its size, where reading stops at a fourth key, and not in one a
	/// byte smaller.
	#[test]
	fn initial_changes_fit_in_a_notification_or_stop_being_read() {
		let keys: Vec<_> = (0..10).map(key).collect();
		let value = StorageData(vec![7; 96]);
		let reads = Cell::new(0);
		let storage = |key: &StorageKey| {
			reads.set(reads.get() + 1);
			match keys.iter().position(|other| other == key) {
				Some(1) => None,
				Some(2) => Some(StorageData(Vec::new())),
				_ => Some(value.clone()),
			}
		};
		let three_changes = vec![
			(key(0), Some(value.clone())),
			(key(1), None),
			(key(2), Some(StorageData(Vec::new()))),
		];
		let notification_size = |changes| {
			let change_set = StorageChangeSet { block: H256::zero(), changes };
			notification_size("state_storage", SubscriptionId::Num(1), &change_set)
		};
		let max_changes_size =
			notification_size(three_changes.clone()) - notification_size(Vec::new());

		assert_eq!(initial_changes(&keys, max_changes_size, storage), None);
		assert_eq!(reads.replace(0), 4);

		assert_eq!(initial_changes(&keys[..3], max_changes_size - 1, storage), None);
		assert_eq!(reads.replace(0), 3);

		assert_eq!(initial_changes(&keys[..3], max_changes_size, storage), Some(three_changes));
	}

	/// A notification holds the change of the first block and not the larger one of the second,
	/// where the change sets end without that of the third.
	#[test]
	fn later_change_sets_end_at_one_beyond_the_notification_size() {
		let notifications = StorageNotifications::<Block>::new(None);
		let stream = notifications.listen(None, None);
		let (small, large) = (vec![7; 8], vec![7; 96]);
		for (block, value) in [(1, &small), (2, &large), (3, &small)] {
			let change = (key(block).0, Some(value.clone()));
			let child_changes = iter::empty::<(_, iter::Empty<_>)>();
			notifications.trigger(
				&H256::repeat_byte(block as u8),
				iter::once(change),
				child_changes,
			);
		}
		drop(notifications);
		let max_changes_size = "[,]".len() + hex_json_size(&key(1).0) + hex_json_size(&small);

		let change_sets: Vec<_> =
			futures::executor::block_on(later_change_sets(stream, max_changes_size).collect());

		let first_block = StorageChangeSet {
			block: H256::repeat_byte(1),
			changes: vec![(key(1), Some(StorageData(small)))],
		};
		assert_eq!(change_sets, [first_block]);
	}
}
