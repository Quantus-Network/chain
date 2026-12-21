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

use codec::{DecodeLimit, Encode};
use futures::StreamExt;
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
use sp_runtime::{generic::Preamble, MultiAddress};

const LOG_TARGET: &str = "txwatch";
const MAX_BATCH_DEPTH: usize = 4;
const MAX_DECODE_DEPTH: u32 = 32;
const MAX_ENCODED_EXTRINSIC_LEN: usize = pallet_transaction_payment_rpc::MAX_ENCODED_EXTRINSIC_LEN;
const BROADCAST_CAPACITY: usize = 256;

fn decode_ready_extrinsic(encoded: &[u8]) -> Result<UncheckedExtrinsic, codec::Error> {
	if encoded.len() > MAX_ENCODED_EXTRINSIC_LEN {
		return Err("encoded extrinsic exceeds maximum length".into());
	}
	UncheckedExtrinsic::decode_all_with_depth_limit(MAX_DECODE_DEPTH, &mut &encoded[..])
}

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
				let data = in_pool.data();
				if data.encoded_size() > MAX_ENCODED_EXTRINSIC_LEN {
					log::warn!(target: LOG_TARGET, "Skipping oversized ready-queue tx {:?}", tx_hash);
					continue;
				}
				let encoded = Encode::encode(data);
				let uxt = match decode_ready_extrinsic(&encoded) {
					Ok(uxt) => uxt,
					Err(err) => {
						log::warn!(
							target: LOG_TARGET,
							"Failed to decode ready-queue tx {:?} as UncheckedExtrinsic: {}",
							tx_hash,
							err
						);
						continue;
					},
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
			loop {
				match listener_rx.recv().await {
					Ok(decoded) => {
						if sink.is_closed() {
							break;
						}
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
							if sink.send(msg).await.is_err() {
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
	use sp_runtime::{AccountId32, OpaqueExtrinsic};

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

	fn nested_batch_all_encoded(levels: usize) -> Vec<u8> {
		let empty_batch = Encode::encode(&batch_all(vec![]));
		let batch_prefix = &empty_batch[..empty_batch.len() - 1];
		let leaf =
			Encode::encode(&RuntimeCall::System(frame_system::Call::remark { remark: vec![] }));

		let mut body = Vec::with_capacity(1 + levels * (batch_prefix.len() + 1) + leaf.len());
		body.push(0x04u8);
		for _ in 0..levels {
			body.extend_from_slice(batch_prefix);
			body.push(0x04u8);
		}
		body.extend_from_slice(&leaf);

		let xt =
			OpaqueExtrinsic::try_from_encoded_extrinsic(&Encode::encode(&body)).expect("opaque");
		Encode::encode(&xt)
	}

	#[test]
	fn decode_ready_extrinsic_accepts_nested_batch_within_limit() {
		fn nest(depth: usize, inner: RuntimeCall) -> RuntimeCall {
			if depth == 0 {
				return inner;
			}
			batch_all(vec![nest(depth - 1, inner)])
		}
		let call = nest(MAX_BATCH_DEPTH, native_transfer(&merchant(), UNIT));
		let xt = OpaqueExtrinsic::from(UncheckedExtrinsic::new_bare(call));
		let encoded = Encode::encode(&xt);
		let decoded = decode_ready_extrinsic(&encoded).expect("valid nested batch_all");
		assert_eq!(extract_transfers_to(&decoded.function, &merchant()), vec![(UNIT, None)]);
	}

	#[test]
	fn decode_ready_extrinsic_accepts_signed_nested_batch_within_limit() {
		use qp_dilithium_crypto::Dilithium87Pair;
		use quantus_runtime::{
			transaction_extensions::{
				ReversibleTransactionExtension, WormholeProofRecorderExtension,
			},
			Runtime, Signature, TxExtension,
		};
		use sp_core::Pair;
		use sp_runtime::generic::Era;

		fn nest(depth: usize, inner: RuntimeCall) -> RuntimeCall {
			if depth == 0 {
				return inner;
			}
			batch_all(vec![nest(depth - 1, inner)])
		}

		let call = nest(MAX_BATCH_DEPTH, native_transfer(&merchant(), UNIT));
		let tx_ext: TxExtension = (
			frame_system::CheckNonZeroSender::<Runtime>::new(),
			frame_system::CheckSpecVersion::<Runtime>::new(),
			frame_system::CheckTxVersion::<Runtime>::new(),
			frame_system::CheckGenesis::<Runtime>::new(),
			frame_system::CheckEra::<Runtime>::from(Era::immortal()),
			frame_system::CheckNonce::<Runtime>::from(0),
			frame_system::CheckWeight::<Runtime>::new(),
			ReversibleTransactionExtension::<Runtime>::new(),
			WormholeProofRecorderExtension::<Runtime>::new(),
			pallet_transaction_payment::ChargeTransactionPayment::<Runtime>::from(0),
			frame_metadata_hash_extension::CheckMetadataHash::<Runtime>::new(false),
			frame_system::WeightReclaim::<Runtime>::new(),
		);
		let pair = Dilithium87Pair::from_seed_slice(&[0u8; 32]).expect("test pair");
		let signature = Signature::Dilithium87(pair.sign(b"txwatch"));
		let signed = UncheckedExtrinsic::new_signed(call, addr(&customer()), signature, tx_ext);
		let encoded = Encode::encode(&OpaqueExtrinsic::from(signed));

		let decoded = decode_ready_extrinsic(&encoded).expect("valid signed nested batch_all");
		assert!(matches!(
			decoded.preamble,
			Preamble::Signed(MultiAddress::Id(ref sender), _, _) if sender == &customer()
		));
		assert_eq!(extract_transfers_to(&decoded.function, &merchant()), vec![(UNIT, None)]);
	}

	#[test]
	fn decode_ready_extrinsic_rejects_deeply_nested_batch_all() {
		let shallow = nested_batch_all_encoded(1);
		let decoded = decode_ready_extrinsic(&shallow).expect("shallow nested batch_all decodes");
		assert!(matches!(
			decoded.function,
			RuntimeCall::Utility(pallet_utility::Call::batch_all { .. })
		));

		for levels in [5_000usize, 20_000] {
			let encoded = nested_batch_all_encoded(levels);
			assert!(encoded.len() <= MAX_ENCODED_EXTRINSIC_LEN);

			let handle = std::thread::Builder::new()
				.stack_size(2 * 1024 * 1024)
				.spawn(move || decode_ready_extrinsic(&encoded))
				.expect("spawn bounded-stack worker");
			assert!(handle.join().expect("no stack overflow").is_err());
		}
	}

	#[test]
	fn decode_ready_extrinsic_rejects_oversized_input() {
		let oversized = vec![0u8; MAX_ENCODED_EXTRINSIC_LEN + 1];
		assert!(decode_ready_extrinsic(&oversized).is_err());
	}
}
