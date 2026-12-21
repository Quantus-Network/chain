//! RPC subscription for watching incoming transfers to an address via the tx pool.
//!
//! A single background decoder task processes each pool import once, then fans
//! out to all active listeners via a broadcast channel.  This keeps the cost
//! at O(M) decodes regardless of how many listeners exist.
//!
//! **Integrator note:** notifications reflect mempool/ready-queue visibility, not
//! block inclusion or finality — transactions can still be dropped or replaced.
//! A `from` field of `""` means the sender used a non-`Id` MultiAddress variant
//! or the extrinsic was unsigned.
//!
//! Like the built-in Substrate subscriptions (`state_subscribeStorage`,
//! `chain_subscribeNewHeads`, ...), this method performs no admission control of
//! its own: subscription capacity is bounded by the server-level
//! `--rpc-max-connections` and `--rpc-max-subscriptions-per-connection` limits.

use std::sync::Arc;

use codec::{Decode, Encode};
use futures::{
	future::{select, Either},
	StreamExt,
};
use jsonrpsee::{
	core::{async_trait, SubscriptionResult},
	proc_macros::rpc,
	tokio::sync::broadcast,
	PendingSubscriptionSink, SubscriptionMessage,
};
use quantus_runtime::{opaque::Block, AccountId, Balance, RuntimeCall, UncheckedExtrinsic};
use sc_transaction_pool_api::{InPoolTransaction, TransactionPool};
use serde::{Deserialize, Serialize};
use sp_core::crypto::Ss58Codec;
use sp_runtime::{generic::Preamble, traits::LazyExtrinsic, MultiAddress};

const LOG_TARGET: &str = "txwatch";
const MAX_BATCH_DEPTH: usize = 4;
const BROADCAST_CAPACITY: usize = 256;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferNotification {
	pub tx_hash: String,
	pub from: String,
	pub amount: String,
	pub asset_id: Option<u32>,
}

#[rpc(server)]
pub trait TxWatchApi {
	#[subscription(
		name = "txWatch_watchAddress" => "txWatch_transfer",
		unsubscribe = "txWatch_unwatchAddress",
		item = TransferNotification
	)]
	async fn watch_address(&self, address: String) -> SubscriptionResult;
}

#[derive(Debug)]
struct DecodedPoolTx {
	tx_hash: String,
	from: Option<AccountId>,
	transfers: Vec<(AccountId, Balance, Option<u32>)>,
}

pub struct TxWatch {
	broadcast: broadcast::Sender<Arc<DecodedPoolTx>>,
}

impl TxWatch {
	pub fn new<P>(pool: Arc<P>) -> Self
	where
		P: TransactionPool<Block = Block> + 'static,
	{
		let (broadcast, _) = broadcast::channel(BROADCAST_CAPACITY);
		let fanout = broadcast.clone();

		jsonrpsee::tokio::spawn(async move {
			let stream = pool.import_notification_stream();
			futures::pin_mut!(stream);

			while let Some(tx_hash) = stream.next().await {
				if fanout.receiver_count() == 0 {
					continue;
				}

				let Some(in_pool) = pool.ready_transaction(&tx_hash) else {
					log::trace!(target: LOG_TARGET, "Tx {:?} not in ready queue (future or already finalized)", tx_hash);
					continue;
				};
				let encoded = Encode::encode(in_pool.data());

				let Ok(inner_bytes) = Vec::<u8>::decode(&mut &encoded[..]) else {
					log::warn!(target: LOG_TARGET, "Failed to strip length prefix from ready-queue tx {:?}", tx_hash);
					continue;
				};
				let Ok(uxt) = UncheckedExtrinsic::decode_unprefixed(&inner_bytes) else {
					log::warn!(target: LOG_TARGET, "Failed to decode ready-queue tx {:?} as UncheckedExtrinsic", tx_hash);
					continue;
				};

				let from_account = match &uxt.preamble {
					Preamble::Signed(addr, _, _) => match addr {
						MultiAddress::Id(id) => Some(id.clone()),
						other => {
							log::debug!(target: LOG_TARGET, "Unsupported MultiAddress variant: {:?}", other);
							None
						},
					},
					_ => None,
				};

				let transfers = extract_all_transfers(&uxt.function, 0);
				if transfers.is_empty() {
					continue;
				}

				let _ = fanout.send(Arc::new(DecodedPoolTx {
					tx_hash: format!("{:?}", tx_hash),
					from: from_account,
					transfers,
				}));
			}
		});

		Self { broadcast }
	}
}

#[async_trait]
impl TxWatchApiServer for TxWatch {
	async fn watch_address(
		&self,
		pending: PendingSubscriptionSink,
		address: String,
	) -> SubscriptionResult {
		let target = match AccountId::from_ss58check(&address) {
			Ok(a) => a,
			Err(_) => {
				pending
					.reject(jsonrpsee::types::error::ErrorObject::owned(
						5011,
						"Invalid SS58 address",
						None::<()>,
					))
					.await;
				return Ok(());
			},
		};

		// debug!: subscription admission is unauthenticated and unbounded by this
		// module (server-level connection/subscription caps apply), so INFO here
		// would let client churn amplify log volume.
		log::debug!(target: LOG_TARGET, "Watching address {}", &address[..12.min(address.len())]);
		let sink = pending.accept().await?;
		let mut listener_rx = self.broadcast.subscribe();

		jsonrpsee::tokio::spawn(async move {
			let closed = sink.closed();
			futures::pin_mut!(closed);

			loop {
				let received = {
					let recv = listener_rx.recv();
					futures::pin_mut!(recv);
					match select(closed.as_mut(), recv).await {
						Either::Left(_) => break,
						Either::Right((item, _)) => item,
					}
				};

				match received {
					Ok(decoded) => {
						for (dest, amount, asset_id) in &decoded.transfers {
							if dest != &target {
								continue;
							}
							let notification = TransferNotification {
								tx_hash: decoded.tx_hash.clone(),
								from: decoded
									.from
									.as_ref()
									.map(|a| a.to_ss58check())
									.unwrap_or_default(),
								amount: amount.to_string(),
								asset_id: *asset_id,
							};
							// debug!: one line per matching listener per tx — N
							// listeners on one address would multiply INFO volume.
							log::debug!(
								target: LOG_TARGET,
								"Transfer detected: {} -> watched addr, amount={}, asset={:?}",
								&notification.from[..12.min(notification.from.len())],
								notification.amount,
								notification.asset_id
							);
							let Ok(msg) = SubscriptionMessage::from_json(&notification) else {
								continue;
							};
							let send = sink.send(msg);
							futures::pin_mut!(send);
							if matches!(
								select(closed.as_mut(), send).await,
								Either::Left(_) | Either::Right((Err(_), _))
							) {
								return;
							}
						}
					},
					Err(broadcast::error::RecvError::Lagged(n)) => {
						log::warn!(
							target: LOG_TARGET,
							"Listener lagged, skipped {n} transactions"
						);
					},
					Err(broadcast::error::RecvError::Closed) => break,
				}
			}
		});

		Ok(())
	}
}

fn extract_all_transfers(
	call: &RuntimeCall,
	depth: usize,
) -> Vec<(AccountId, Balance, Option<u32>)> {
	if depth > MAX_BATCH_DEPTH {
		return Vec::new();
	}
	let mut results = Vec::new();
	match call {
		RuntimeCall::Balances(pallet_balances::Call::transfer_keep_alive { dest, value }) |
		RuntimeCall::Balances(pallet_balances::Call::transfer_allow_death { dest, value }) =>
			if let MultiAddress::Id(id) = dest {
				results.push((id.clone(), *value, None));
			},
		RuntimeCall::Utility(pallet_utility::Call::batch_all { calls }) =>
			for inner in calls {
				results.extend(extract_all_transfers(inner, depth + 1));
			},
		_ => {},
	}
	results
}

#[cfg(test)]
pub(crate) fn extract_transfers_to(
	call: &RuntimeCall,
	target: &AccountId,
) -> Vec<(Balance, Option<u32>)> {
	extract_all_transfers(call, 0)
		.into_iter()
		.filter(|(dest, _, _)| dest == target)
		.map(|(_, amount, asset_id)| (amount, asset_id))
		.collect()
}

#[cfg(test)]
mod tests {
	use super::*;
	use quantus_runtime::UNIT;
	use sp_runtime::AccountId32;

	fn merchant() -> AccountId {
		AccountId32::from([1; 32])
	}

	fn customer() -> AccountId {
		AccountId32::from([2; 32])
	}

	fn other() -> AccountId {
		AccountId32::from([3; 32])
	}

	fn addr(who: &AccountId) -> MultiAddress<AccountId, ()> {
		MultiAddress::Id(who.clone())
	}

	fn native_transfer(dest: &AccountId, value: Balance) -> RuntimeCall {
		RuntimeCall::Balances(pallet_balances::Call::transfer_keep_alive {
			dest: addr(dest),
			value,
		})
	}

	fn native_transfer_allow_death(dest: &AccountId, value: Balance) -> RuntimeCall {
		RuntimeCall::Balances(pallet_balances::Call::transfer_allow_death {
			dest: addr(dest),
			value,
		})
	}

	fn batch_all(calls: Vec<RuntimeCall>) -> RuntimeCall {
		RuntimeCall::Utility(pallet_utility::Call::batch_all { calls })
	}

	#[test]
	fn detects_native_transfer_keep_alive() {
		let call = native_transfer(&merchant(), 100 * UNIT);
		let result = extract_transfers_to(&call, &merchant());
		assert_eq!(result, vec![(100 * UNIT, None)]);
	}

	#[test]
	fn detects_native_transfer_allow_death() {
		let call = native_transfer_allow_death(&merchant(), 50 * UNIT);
		let result = extract_transfers_to(&call, &merchant());
		assert_eq!(result, vec![(50 * UNIT, None)]);
	}

	#[test]
	fn ignores_transfer_to_different_address() {
		let call = native_transfer(&other(), 100 * UNIT);
		let result = extract_transfers_to(&call, &merchant());
		assert!(result.is_empty());
	}

	#[test]
	fn detects_transfers_inside_batch_all() {
		let call = batch_all(vec![
			native_transfer(&merchant(), 10 * UNIT),
			native_transfer(&other(), 20 * UNIT),
			native_transfer(&merchant(), 300),
		]);
		let result = extract_transfers_to(&call, &merchant());
		assert_eq!(result, vec![(10 * UNIT, None), (300, None)]);
	}

	#[test]
	fn detects_transfers_in_nested_batch_all() {
		let call = batch_all(vec![
			batch_all(vec![native_transfer(&merchant(), 10 * UNIT)]),
			native_transfer_allow_death(&merchant(), 20 * UNIT),
		]);
		let result = extract_transfers_to(&call, &merchant());
		assert_eq!(result, vec![(10 * UNIT, None), (20 * UNIT, None)]);
	}

	#[test]
	fn ignores_non_transfer_calls() {
		let call = RuntimeCall::System(frame_system::Call::remark { remark: vec![1, 2, 3] });
		let result = extract_transfers_to(&call, &merchant());
		assert!(result.is_empty());
	}

	#[test]
	fn batch_all_with_no_matching_transfers_returns_empty() {
		let call = batch_all(vec![
			native_transfer(&other(), 100 * UNIT),
			RuntimeCall::System(frame_system::Call::remark { remark: vec![] }),
			native_transfer(&customer(), 50),
		]);
		let result = extract_transfers_to(&call, &merchant());
		assert!(result.is_empty());
	}

	#[test]
	fn empty_batch_all_returns_empty() {
		let call = batch_all(vec![]);
		let result = extract_transfers_to(&call, &merchant());
		assert!(result.is_empty());
	}

	#[test]
	fn multiple_transfers_to_same_target_in_batch_all() {
		let call = batch_all(vec![
			native_transfer(&merchant(), 10 * UNIT),
			native_transfer(&merchant(), 20 * UNIT),
			native_transfer(&merchant(), 30 * UNIT),
		]);
		let result = extract_transfers_to(&call, &merchant());
		assert_eq!(result.len(), 3);
		let total: Balance = result.iter().map(|(a, _)| a).sum();
		assert_eq!(total, 60 * UNIT);
	}

	#[test]
	fn notification_serializes_correctly() {
		let n = TransferNotification {
			tx_hash: "0xabc".into(),
			from: "5GrwvaEF...".into(),
			amount: "1000000000000".into(),
			asset_id: None,
		};
		let json = serde_json::to_value(&n).unwrap();
		assert_eq!(json["tx_hash"], "0xabc");
		assert_eq!(json["amount"], "1000000000000");
		assert!(json["asset_id"].is_null());

		let n_asset = TransferNotification {
			tx_hash: "0xdef".into(),
			from: "5FHneW46...".into(),
			amount: "500".into(),
			asset_id: Some(42),
		};
		let json = serde_json::to_value(&n_asset).unwrap();
		assert_eq!(json["asset_id"], 42);
	}

	#[test]
	fn batch_all_depth_is_capped() {
		fn nest(depth: usize, inner: RuntimeCall) -> RuntimeCall {
			if depth == 0 {
				return inner;
			}
			batch_all(vec![nest(depth - 1, inner)])
		}
		let deep = nest(MAX_BATCH_DEPTH, native_transfer(&merchant(), UNIT));
		assert_eq!(extract_transfers_to(&deep, &merchant()), vec![(UNIT, None)]);

		let too_deep = nest(MAX_BATCH_DEPTH + 1, native_transfer(&merchant(), UNIT));
		assert!(extract_transfers_to(&too_deep, &merchant()).is_empty());
	}

	#[test]
	fn extract_all_transfers_returns_all_destinations() {
		let call = batch_all(vec![
			native_transfer(&merchant(), 10 * UNIT),
			native_transfer(&other(), 20 * UNIT),
			native_transfer(&customer(), 300),
		]);
		let all = extract_all_transfers(&call, 0);
		assert_eq!(all.len(), 3);
		assert_eq!(all[0], (merchant(), 10 * UNIT, None));
		assert_eq!(all[1], (other(), 20 * UNIT, None));
		assert_eq!(all[2], (customer(), 300, None));
	}

	async fn wait_for_receiver_count(
		broadcast: &broadcast::Sender<Arc<DecodedPoolTx>>,
		expected: usize,
	) {
		tokio::time::timeout(std::time::Duration::from_secs(2), async {
			while broadcast.receiver_count() != expected {
				tokio::time::sleep(std::time::Duration::from_millis(5)).await;
			}
		})
		.await
		.unwrap_or_else(|_| {
			panic!(
				"timed out waiting for receiver_count == {expected} (still {})",
				broadcast.receiver_count()
			)
		});
	}

	#[tokio::test]
	async fn abandoned_subscriptions_exit_on_quiet_pool() {
		let (broadcast, _) = broadcast::channel(BROADCAST_CAPACITY);
		let module = TxWatch { broadcast: broadcast.clone() }.into_rpc();
		let address = merchant().to_ss58check();

		let mut subscriptions = Vec::new();
		for _ in 0..32 {
			let subscription = module
				.subscribe_unbounded("txWatch_watchAddress", jsonrpsee::rpc_params![&address])
				.await
				.expect("valid address subscription should succeed");
			subscriptions.push(subscription);
		}
		assert_eq!(broadcast.receiver_count(), 32);

		drop(subscriptions);
		wait_for_receiver_count(&broadcast, 0).await;
	}

	#[tokio::test]
	async fn active_subscription_receives_matching_transfers_and_exits_on_drop() {
		let (broadcast, _) = broadcast::channel(BROADCAST_CAPACITY);
		let module = TxWatch { broadcast: broadcast.clone() }.into_rpc();
		let address = merchant().to_ss58check();

		let mut subscription = module
			.subscribe_unbounded("txWatch_watchAddress", jsonrpsee::rpc_params![address])
			.await
			.expect("valid address subscription should succeed");
		assert_eq!(broadcast.receiver_count(), 1);

		broadcast
			.send(Arc::new(DecodedPoolTx {
				tx_hash: "0x1111".into(),
				from: Some(customer()),
				transfers: vec![(other(), 10 * UNIT, None), (merchant(), 42 * UNIT, None)],
			}))
			.expect("active listener should receive broadcast");

		let (notification, _) = tokio::time::timeout(
			std::time::Duration::from_secs(2),
			subscription.next::<TransferNotification>(),
		)
		.await
		.expect("timed out waiting for transfer notification")
		.expect("subscription should stay open")
		.expect("notification should deserialize");

		assert_eq!(notification.tx_hash, "0x1111");
		assert_eq!(notification.from, customer().to_ss58check());
		assert_eq!(notification.amount, (42 * UNIT).to_string());
		assert_eq!(notification.asset_id, None);

		drop(subscription);
		wait_for_receiver_count(&broadcast, 0).await;
	}

	#[tokio::test]
	async fn broadcast_close_ends_active_subscription() {
		let (broadcast, _) = broadcast::channel(BROADCAST_CAPACITY);
		let module = TxWatch { broadcast: broadcast.clone() }.into_rpc();
		let address = merchant().to_ss58check();

		let mut subscription = module
			.subscribe_unbounded("txWatch_watchAddress", jsonrpsee::rpc_params![address])
			.await
			.expect("valid address subscription should succeed");
		assert_eq!(broadcast.receiver_count(), 1);

		drop(module);
		drop(broadcast);

		let next = tokio::time::timeout(
			std::time::Duration::from_secs(2),
			subscription.next::<TransferNotification>(),
		)
		.await
		.expect("timed out waiting for subscription to close");
		assert!(next.is_none());
	}

	#[tokio::test]
	async fn unwatch_exits_subscription_on_quiet_pool() {
		let (broadcast, _) = broadcast::channel(BROADCAST_CAPACITY);
		let module = TxWatch { broadcast: broadcast.clone() }.into_rpc();
		let address = merchant().to_ss58check();

		let mut subscription = module
			.subscribe("txWatch_watchAddress", jsonrpsee::rpc_params![address], 1)
			.await
			.expect("valid address subscription should succeed");
		assert_eq!(broadcast.receiver_count(), 1);

		let unsubscribed: bool = module
			.call("txWatch_unwatchAddress", jsonrpsee::rpc_params![subscription.subscription_id()])
			.await
			.expect("unwatch should succeed");
		assert!(unsubscribed);

		wait_for_receiver_count(&broadcast, 0).await;

		let next = tokio::time::timeout(
			std::time::Duration::from_secs(2),
			subscription.next::<TransferNotification>(),
		)
		.await
		.expect("timed out waiting for subscription stream to close");
		assert!(next.is_none());
	}

	#[tokio::test]
	async fn unwatch_exits_when_send_is_blocked_on_bounded_sink() {
		let (broadcast, _) = broadcast::channel(BROADCAST_CAPACITY);
		let module = TxWatch { broadcast: broadcast.clone() }.into_rpc();
		let address = merchant().to_ss58check();

		let mut subscription = module
			.subscribe("txWatch_watchAddress", jsonrpsee::rpc_params![address], 1)
			.await
			.expect("valid address subscription should succeed");
		assert_eq!(broadcast.receiver_count(), 1);

		broadcast
			.send(Arc::new(DecodedPoolTx {
				tx_hash: "0x1111".into(),
				from: Some(customer()),
				transfers: vec![(merchant(), 10 * UNIT, None)],
			}))
			.expect("active listener should receive first broadcast");
		broadcast
			.send(Arc::new(DecodedPoolTx {
				tx_hash: "0x2222".into(),
				from: Some(customer()),
				transfers: vec![(merchant(), 20 * UNIT, None)],
			}))
			.expect("active listener should receive second broadcast");

		tokio::time::sleep(std::time::Duration::from_millis(50)).await;
		assert_eq!(broadcast.receiver_count(), 1);

		let unsubscribed: bool = module
			.call("txWatch_unwatchAddress", jsonrpsee::rpc_params![subscription.subscription_id()])
			.await
			.expect("unwatch should succeed");
		assert!(unsubscribed);

		wait_for_receiver_count(&broadcast, 0).await;

		let (first, _) = tokio::time::timeout(
			std::time::Duration::from_secs(2),
			subscription.next::<TransferNotification>(),
		)
		.await
		.expect("timed out reading pre-unwatch notification")
		.expect("buffered notification should be present")
		.expect("notification should deserialize");
		assert_eq!(first.tx_hash, "0x1111");

		let second = tokio::time::timeout(
			std::time::Duration::from_secs(2),
			subscription.next::<TransferNotification>(),
		)
		.await
		.expect("timed out waiting for subscription stream to close");
		assert!(second.is_none());
	}
}
