//! ZK Tree RPC API implementation.
//!
//! Provides RPC methods for querying the ZK Merkle tree state and generating proofs.

use std::sync::Arc;

use jsonrpsee::{core::RpcResult, proc_macros::rpc};
use pallet_zk_tree::{Hash256, ZkMerkleProofRpc, ZkTreeApi as ZkTreeRuntimeApi};
use quantus_runtime::opaque::Block;
use sc_client_api::{CallExecutor, ExecutorProvider};
use sc_rpc_spec_v2::{
	archive::{error::Error as ArchiveRpcError, MethodResult},
	runtime_call_policy::{
		is_runtime_call_allowed, is_runtime_call_input_allowed, is_trusted_caller,
		untrusted_runtime_call_denied_message, untrusted_runtime_call_input_too_long_message,
	},
};
use serde::{Deserialize, Serialize};
use sp_api::ProvideRuntimeApi;
use sp_blockchain::HeaderBackend;
use sp_core::{traits::CallContext, Bytes, H256};

/// ZK Tree state information returned by the RPC.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ZkTreeState {
	/// Current root hash of the ZK tree.
	pub root: Hash256,
	/// Number of leaves in the tree.
	pub leaf_count: u64,
	/// Current depth of the tree.
	pub depth: u8,
}

/// ZK Tree RPC API trait.
#[rpc(client, server)]
pub trait ZkTreeApi {
	/// Get the current state of the ZK tree.
	///
	/// Returns the current root hash, leaf count, and tree depth.
	#[method(name = "zkTree_getState", blocking)]
	fn get_state(&self) -> RpcResult<ZkTreeState>;

	/// Get a Merkle proof for a leaf at the given index.
	///
	/// If `at_block` is provided, fetch the proof at that specific block hash.
	/// Otherwise, use the best (latest) block.
	///
	/// **IMPORTANT**: For ZK proof generation, you MUST pass the block hash
	/// that you're proving against. The tree root changes with each block,
	/// so the Merkle proof must be from the same block as the header.
	///
	/// `at_block` must be within the last `BlockHashCount` blocks: older
	/// proofs are rejected on-chain anyway (the block hash is no longer in
	/// `frame_system::BlockHash`), so querying deeper history is refused
	/// (error 9005; unknown hashes: error 9004; backend lookup failures:
	/// error 9006).
	///
	/// The window size is the `BlockHashCount` compiled into this node binary
	/// (currently 4096), not a value read from the live chain. A forkless
	/// runtime upgrade that changes `BlockHashCount` will leave already-running
	/// nodes using the old window until they are rebuilt.
	///
	/// Returns `null` if the leaf index is out of bounds.
	#[method(name = "zkTree_getMerkleProof", blocking)]
	fn get_merkle_proof(
		&self,
		leaf_index: u64,
		at_block: Option<H256>,
	) -> RpcResult<Option<ZkMerkleProofRpc>>;
}

/// Resolve and validate the block a Merkle proof is generated at.
///
/// `at_block` is caller-controlled and this node runs with full canonical state
/// retention, so an unbounded `at_block` would let an unauthenticated caller force
/// cold trie reads across the entire chain history. There is no legitimate reason
/// to query that far back: a wormhole spend proof is only accepted on-chain while
/// the proving block's hash is still in `frame_system::BlockHash`, a sliding
/// window of `BlockHashCount` blocks. Blocks outside that window are rejected.
///
/// The requested hash must also be the *canonical* hash at its height. The backend
/// resolves numbers for any imported block (side forks included), but settlement
/// verifies the claimed hash against `frame_system::BlockHash`, so a proof built on
/// fork state is unusable by construction — reject it here instead of spending
/// state-execution resources producing it.
///
/// The window is `quantus_runtime::configs::BlockHashCount` from the runtime
/// crate linked into this node binary — a compile-time constant, not a live
/// chain/metadata lookup. After a forkless upgrade that changes
/// `BlockHashCount`, already-running nodes keep the old value until rebuilt.
/// That is acceptable for this DoS guard: a slightly stale window is still
/// bounded, and a smaller window is the safer direction.
fn resolve_proof_block<C>(
	client: &C,
	at_block: Option<H256>,
) -> Result<H256, jsonrpsee::types::error::ErrorObject<'static>>
where
	C: HeaderBackend<Block>,
{
	let info = client.info();
	let Some(hash) = at_block else {
		return Ok(info.best_hash);
	};

	let number = match client.number(hash) {
		Ok(Some(n)) => n,
		Ok(None) =>
			return Err(jsonrpsee::types::error::ErrorObject::owned(
				9004,
				format!("Unknown block hash {hash:?}"),
				None::<()>,
			)),
		Err(e) =>
			return Err(jsonrpsee::types::error::ErrorObject::owned(
				9006,
				format!("Failed to resolve block number for {hash:?}: {e}"),
				None::<()>,
			)),
	};

	// The backend resolves a number for ANY block it has imported, including
	// side-fork blocks — resolvability is not canonicality. On-chain settlement
	// compares the proof's claimed hash against `frame_system::BlockHash` (the
	// canonical chain), so proof material derived from fork state can never
	// settle. Reject anything that is not the canonical hash at its height;
	// heights above best (where `best - number` saturates to 0) are rejected
	// first for a precise error.
	if number > info.best_number {
		return Err(jsonrpsee::types::error::ErrorObject::owned(
			9007,
			format!(
				"Block {hash:?} (#{number}) is above the current best block \
				 (#{best}); it is not on the canonical chain",
				best = info.best_number,
			),
			None::<()>,
		));
	}

	let canonical = client.hash(number).map_err(|e| {
		jsonrpsee::types::error::ErrorObject::owned(
			9006,
			format!("Failed to resolve canonical hash at #{number}: {e}"),
			None::<()>,
		)
	})?;
	if canonical != Some(hash) {
		return Err(jsonrpsee::types::error::ErrorObject::owned(
			9008,
			format!(
				"Block {hash:?} (#{number}) is not on the canonical chain; proofs \
				 against fork state cannot be verified on-chain"
			),
			None::<()>,
		));
	}

	// Compile-time constant from the linked runtime crate — see fn docs.
	let window = <quantus_runtime::configs::BlockHashCount as sp_core::Get<u32>>::get();
	if info.best_number.saturating_sub(number) > window {
		return Err(jsonrpsee::types::error::ErrorObject::owned(
			9005,
			format!(
				"Block {hash:?} (#{number}) is older than the {window}-block proof window; \
				 proofs against it can no longer be verified on-chain"
			),
			None::<()>,
		));
	}

	Ok(hash)
}

/// Runtime API method name as invoked through `state_call` / `state_callAt`
/// and `archive_v1_call`.
pub const ZKTREE_GET_MERKLE_PROOF_RUNTIME_CALL: &str = "ZkTreeApi_get_merkle_proof";

/// Resolve the block a runtime call executes at, enforcing the public
/// runtime-API policy by trust.
///
/// This is the shared gate for every RPC surface that lets the caller run a
/// runtime API at a block of their choosing: `state_call` / `state_callAt`
/// (execution block is the third argument) and the RPC-v2 `archive_v1_call`
/// (first argument).
///
/// Trust follows the per-connection `DenyUnsafe` policy, which the RPC server
/// sets from the listener address and `--rpc-methods`. A trusted caller keeps
/// the node's full functionality: any runtime API at any historical block.
/// Every node here is forced to `ArchiveCanonical`, so history-reading
/// operators (indexers, explorers) that run their own node still get the deep
/// reads they run an archive node for.
///
/// An untrusted (public) caller is fail-closed:
/// * [`ZKTREE_GET_MERKLE_PROOF_RUNTIME_CALL`] is bounded to the proof window (see
///   [`resolve_proof_block`]) — without it a caller bypasses `zkTree_getMerkleProof` and forces
///   cold trie reads on an archive node. The window cannot live in the runtime API itself:
///   `get_merkle_proof` has no block parameter (the execution block is chosen outside the call
///   data), and historical state cannot see the live tip, so a `frame_system::BlockHash` read there
///   cannot enforce it. Neither vendored handler receives `Extensions` (sc-rpc 50's `state_call`,
///   sc-rpc-spec-v2's `archive_v1_call`), so `check_if_safe` cannot close this; the check has to
///   happen here, before the executor loads state. This exception is why the gate does not call
///   [`is_runtime_call_allowed`] first: that helper does not allow the proof.
/// * Other APIs on the shared allowlist run at the caller's chosen block.
///   `TaggedTransactionQueue_validate_transaction` is not among them: wormhole admission runs the
///   full ZK verify, and this path does not enter the pool. Calls that decode a caller-supplied
///   extrinsic or call are refused above
///   [`sc_rpc_spec_v2::runtime_call_policy::MAX_PUBLIC_FEE_QUERY_INPUT_LEN`] (error 9010), the
///   payment RPC's pre-decode cap: the JSON-RPC request-body limit alone admits inputs larger than
///   any block can include.
/// * Every other runtime API is rejected, which closes the unauthenticated griefing/DoS vector:
///   heavy unmetered APIs such as `GenesisBuilder_build_state`, `BlockBuilder_apply_extrinsic`, and
///   `TaggedTransactionQueue_validate_transaction` are no longer reachable by the public.
///
/// The RPC-v2 `chainHead_v1_call` reaches the same executor only at blocks the
/// follow subscription has pinned. It applies the same allowlist and also
/// serves [`ZKTREE_GET_MERKLE_PROOF_RUNTIME_CALL`], because those blocks are
/// recent and the proof window is unnecessary there.
fn resolve_runtime_call_block<C>(
	client: &C,
	method: &str,
	input_len: usize,
	at_block: Option<H256>,
	ext: &jsonrpsee::Extensions,
) -> Result<H256, jsonrpsee::types::error::ErrorObject<'static>>
where
	C: HeaderBackend<Block>,
{
	if !is_trusted_caller(ext) && method == ZKTREE_GET_MERKLE_PROOF_RUNTIME_CALL {
		return resolve_proof_block(client, at_block);
	}

	if !is_runtime_call_allowed(ext, method) {
		return Err(jsonrpsee::types::error::ErrorObject::owned(
			9009,
			untrusted_runtime_call_denied_message(method),
			None::<()>,
		));
	}

	if !is_runtime_call_input_allowed(ext, method, input_len) {
		return Err(jsonrpsee::types::error::ErrorObject::owned(
			9010,
			untrusted_runtime_call_input_too_long_message(method, input_len),
			None::<()>,
		));
	}

	Ok(at_block.unwrap_or_else(|| client.info().best_hash))
}

/// ZK Tree RPC handler.
pub struct ZkTree<C> {
	client: Arc<C>,
}

impl<C> ZkTree<C> {
	/// Create a new ZkTree RPC handler.
	pub fn new(client: Arc<C>) -> Self {
		Self { client }
	}
}

impl<C> ZkTreeApiServer for ZkTree<C>
where
	C: ProvideRuntimeApi<Block>,
	C: HeaderBackend<Block> + Send + Sync + 'static,
	C::Api: ZkTreeRuntimeApi<Block>,
{
	fn get_state(&self) -> RpcResult<ZkTreeState> {
		let best_hash = self.client.info().best_hash;

		let root = self.client.runtime_api().get_root(best_hash).map_err(|e| {
			jsonrpsee::types::error::ErrorObject::owned(
				9000,
				format!("Failed to get ZK tree root: {:?}", e),
				None::<()>,
			)
		})?;

		let leaf_count = self.client.runtime_api().get_leaf_count(best_hash).map_err(|e| {
			jsonrpsee::types::error::ErrorObject::owned(
				9001,
				format!("Failed to get ZK tree leaf count: {:?}", e),
				None::<()>,
			)
		})?;

		let depth = self.client.runtime_api().get_depth(best_hash).map_err(|e| {
			jsonrpsee::types::error::ErrorObject::owned(
				9002,
				format!("Failed to get ZK tree depth: {:?}", e),
				None::<()>,
			)
		})?;

		Ok(ZkTreeState { root, leaf_count, depth })
	}

	fn get_merkle_proof(
		&self,
		leaf_index: u64,
		at_block: Option<H256>,
	) -> RpcResult<Option<ZkMerkleProofRpc>> {
		let block_hash = resolve_proof_block(&*self.client, at_block)?;

		let proof =
			self.client
				.runtime_api()
				.get_merkle_proof(block_hash, leaf_index)
				.map_err(|e| {
					jsonrpsee::types::error::ErrorObject::owned(
						9003,
						format!("Failed to get ZK merkle proof at {:?}: {:?}", block_hash, e),
						None::<()>,
					)
				})?;

		Ok(proof)
	}
}

/// `state_call` / `state_callAt` replacement that applies the public runtime-API
/// allowlist, and windows deep-history merkle proofs, before the executor
/// loads historical state.
///
/// sc-rpc 50's `StateApiServer::call` has no `Extensions` parameter, so it
/// cannot read `DenyUnsafe` and cannot apply `check_if_safe`. The service crate
/// drops those two methods and this handler — which does receive `Extensions`
/// — is merged in their place.
#[rpc(server)]
pub trait StateCallApi {
	/// Call a runtime API method at a block's state.
	#[method(name = "state_call", aliases = ["state_callAt"], blocking, with_extensions)]
	fn call(&self, name: String, bytes: Bytes, hash: Option<H256>) -> RpcResult<Bytes>;
}

/// Gated `state_call` handler.
pub struct GatedStateCall<C> {
	client: Arc<C>,
}

impl<C> GatedStateCall<C> {
	/// Create a new gated `state_call` handler.
	pub fn new(client: Arc<C>) -> Self {
		Self { client }
	}
}

impl<C> StateCallApiServer for GatedStateCall<C>
where
	C: HeaderBackend<Block> + ExecutorProvider<Block> + Send + Sync + 'static,
{
	fn call(
		&self,
		ext: &jsonrpsee::Extensions,
		name: String,
		bytes: Bytes,
		hash: Option<H256>,
	) -> RpcResult<Bytes> {
		let at = resolve_runtime_call_block(&*self.client, &name, bytes.len(), hash, ext)?;
		self.client
			.executor()
			.call(at, &name, bytes.as_ref(), CallContext::Offchain)
			.map(Into::into)
			.map_err(|e| {
				jsonrpsee::types::error::ErrorObject::owned(
					9003,
					format!("state_call {name} at {at:?} failed: {e}"),
					None::<()>,
				)
			})
	}
}

/// `archive_v1_call` replacement that applies the same allowlist and proof
/// window as [`GatedStateCall`] before the executor loads historical state.
///
/// The service crate merges the RPC-v2 archive module on archive nodes — and
/// this node forces `ArchiveCanonical` + `KeepFinalized`, so that is every
/// node. Its `archive_v1_call` reaches `client.executor().call(..)` with a
/// caller-chosen block hash and no `Extensions`, so it cannot read
/// `DenyUnsafe`: an untrusted caller could rebuild the exact deep-history
/// merkle-proof DoS that the `state_call` gate closes. The service crate
/// drops that method and this wire-compatible handler — which does receive
/// `Extensions` — is merged in its place.
#[rpc(server)]
pub trait ArchiveCallApi {
	/// Call a runtime API method at a block's state (RPC-v2 archive shape).
	#[method(name = "archive_v1_call", blocking, with_extensions)]
	fn archive_call(
		&self,
		hash: H256,
		function: String,
		call_parameters: String,
	) -> RpcResult<MethodResult>;
}

/// Gated `archive_v1_call` handler.
pub struct GatedArchiveCall<C> {
	client: Arc<C>,
}

impl<C> GatedArchiveCall<C> {
	/// Create a new gated `archive_v1_call` handler.
	pub fn new(client: Arc<C>) -> Self {
		Self { client }
	}
}

/// Upstream `archive_v1_call` parameter parsing
/// (`sc-rpc-spec-v2::archive::archive::parse_hex_param`), reproduced so the
/// replacement rejects malformed input with the same error (3001).
fn parse_hex_param(param: String) -> Result<Vec<u8>, ArchiveRpcError> {
	if param.is_empty() {
		return Ok(Default::default());
	}
	array_bytes::hex2bytes(&param).map_err(|_| ArchiveRpcError::InvalidParam(param))
}

impl<C> ArchiveCallApiServer for GatedArchiveCall<C>
where
	C: HeaderBackend<Block> + ExecutorProvider<Block> + Send + Sync + 'static,
{
	fn archive_call(
		&self,
		ext: &jsonrpsee::Extensions,
		hash: H256,
		function: String,
		call_parameters: String,
	) -> RpcResult<MethodResult> {
		let call_parameters = parse_hex_param(call_parameters)?;
		let at = resolve_runtime_call_block(
			&*self.client,
			&function,
			call_parameters.len(),
			Some(hash),
			ext,
		)?;

		// Same result shape as the vendored handler: execution failures are
		// reported in-band as `MethodResult::err`, not as JSON-RPC errors.
		let result =
			self.client
				.executor()
				.call(at, &function, &call_parameters, CallContext::Offchain);
		Ok(match result {
			Ok(result) => MethodResult::ok(sc_rpc_spec_v2::hex_string(&result)),
			Err(error) => MethodResult::err(error.to_string()),
		})
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use sc_rpc_api::DenyUnsafe;
	use sc_rpc_spec_v2::runtime_call_policy::{
		MAX_PUBLIC_FEE_QUERY_INPUT_LEN, PUBLIC_EXTRINSIC_INPUT_CALLS,
	};
	use sp_blockchain::{BlockStatus, Info, Result as BlockchainResult};
	use sp_core::Get;
	use sp_runtime::traits::{Block as BlockT, NumberFor};
	use std::collections::{HashMap, HashSet};

	fn window() -> u32 {
		<quantus_runtime::configs::BlockHashCount as Get<u32>>::get()
	}

	fn hash_for(number: u32) -> H256 {
		H256::from_low_u64_be(u64::from(number) + 1)
	}

	fn caller(trusted: bool) -> jsonrpsee::Extensions {
		let mut ext = jsonrpsee::Extensions::new();
		ext.insert(if trusted { DenyUnsafe::No } else { DenyUnsafe::Yes });
		ext
	}

	/// Minimal chain view: a best block, the known (hash -> number) blocks the
	/// backend has imported (canonical *and* side-fork), and the canonical
	/// (number -> hash) index.
	struct MockChain {
		best_number: u32,
		/// Every imported block, like the backend's hash->number index. Includes
		/// side-fork blocks, which is exactly why resolvability != canonicality.
		known: HashMap<H256, u32>,
		/// The canonical chain's number->hash index.
		canonical: HashMap<u32, H256>,
		/// Hashes for which `number()` simulates a backend/DB failure.
		failing: HashSet<H256>,
	}

	impl MockChain {
		fn with_blocks(best_number: u32, numbers: &[u32]) -> Self {
			let known = numbers.iter().map(|n| (hash_for(*n), *n)).collect();
			let canonical = numbers.iter().map(|n| (*n, hash_for(*n))).collect();
			Self { best_number, known, canonical, failing: HashSet::new() }
		}

		fn with_number_failure(best_number: u32, failing_hash: H256) -> Self {
			let mut chain = Self::with_blocks(best_number, &[best_number]);
			chain.failing.insert(failing_hash);
			chain
		}

		/// Add a block the backend knows about (imported) that is NOT on the
		/// canonical chain, at the given height. Returns its hash.
		fn add_fork_block(&mut self, number: u32) -> H256 {
			let fork_hash = H256::from_low_u64_be(0xF0_0000 + u64::from(number));
			self.known.insert(fork_hash, number);
			fork_hash
		}
	}

	impl HeaderBackend<Block> for MockChain {
		fn header(&self, _hash: H256) -> BlockchainResult<Option<<Block as BlockT>::Header>> {
			Ok(None)
		}

		fn info(&self) -> Info<Block> {
			Info {
				best_hash: hash_for(self.best_number),
				best_number: self.best_number,
				genesis_hash: hash_for(0),
				finalized_hash: hash_for(self.best_number),
				finalized_number: self.best_number,
				finalized_state: None,
				number_leaves: 1,
				block_gap: None,
			}
		}

		fn status(&self, hash: H256) -> BlockchainResult<BlockStatus> {
			Ok(if self.known.contains_key(&hash) {
				BlockStatus::InChain
			} else {
				BlockStatus::Unknown
			})
		}

		fn number(&self, hash: H256) -> BlockchainResult<Option<NumberFor<Block>>> {
			if self.failing.contains(&hash) {
				return Err(sp_blockchain::Error::Backend("simulated db failure".into()));
			}
			Ok(self.known.get(&hash).copied())
		}

		fn hash(&self, number: NumberFor<Block>) -> BlockchainResult<Option<H256>> {
			Ok(self.canonical.get(&number).copied())
		}
	}

	#[test]
	fn defaults_to_best_block() {
		let best = 10 * window();
		let chain = MockChain::with_blocks(best, &[best]);
		assert_eq!(resolve_proof_block(&chain, None).unwrap(), hash_for(best));
	}

	#[test]
	fn accepts_blocks_within_the_proof_window() {
		let best = 10 * window();
		let recent = best - 5;
		let boundary = best - window();
		let chain = MockChain::with_blocks(best, &[best, recent, boundary]);

		assert_eq!(resolve_proof_block(&chain, Some(hash_for(recent))).unwrap(), hash_for(recent));
		// The oldest block whose hash is still on-chain in frame_system::BlockHash.
		assert_eq!(
			resolve_proof_block(&chain, Some(hash_for(boundary))).unwrap(),
			hash_for(boundary)
		);
	}

	/// Proofs at blocks older than `BlockHashCount` can never be verified on-chain
	/// (the wormhole pallet rejects them with BlockNotFound), so the RPC must not
	/// let callers use them to force cold archive-state reads.
	#[test]
	fn rejects_blocks_older_than_the_proof_window() {
		let best = 10 * window();
		let too_old = best - window() - 1;
		let ancient = 1;
		let chain = MockChain::with_blocks(best, &[best, too_old, ancient]);

		let err = resolve_proof_block(&chain, Some(hash_for(too_old)))
			.expect_err("block just outside the window must be rejected");
		assert_eq!(err.code(), 9005);

		assert!(resolve_proof_block(&chain, Some(hash_for(ancient))).is_err());
	}

	/// The backend resolves a number for ANY imported block, including side-fork
	/// blocks — resolvability is not canonicality. A proof generated against fork
	/// state can never settle (the wormhole pallet compares the claimed hash to
	/// `frame_system::BlockHash`, the canonical chain), so the RPC must reject
	/// noncanonical hashes instead of burning state-execution resources on them.
	#[test]
	fn rejects_noncanonical_hashes_within_the_window() {
		let best = 10 * window();
		let fork_height = best - 5;
		let mut chain = MockChain::with_blocks(best, &[best, fork_height]);
		let fork_hash = chain.add_fork_block(fork_height);

		let err = resolve_proof_block(&chain, Some(fork_hash))
			.expect_err("side-fork hash must be rejected even inside the proof window");
		assert_eq!(err.code(), 9008);

		// The canonical block at the same height is still accepted.
		assert_eq!(
			resolve_proof_block(&chain, Some(hash_for(fork_height))).unwrap(),
			hash_for(fork_height)
		);
	}

	/// A backend-known block ABOVE the current best (e.g. from a longer side
	/// fork that was imported but not chosen) makes `best_number - number`
	/// saturate to 0, which the one-sided window check happily accepts. Heights
	/// above best have no canonical hash and can never settle.
	#[test]
	fn rejects_blocks_above_the_best_number() {
		let best = 10 * window();
		let mut chain = MockChain::with_blocks(best, &[best]);
		let ahead_hash = chain.add_fork_block(best + 5);

		let err = resolve_proof_block(&chain, Some(ahead_hash))
			.expect_err("block above best must be rejected");
		assert_eq!(err.code(), 9007);
	}

	#[test]
	fn rejects_unknown_block_hashes() {
		let best = 10 * window();
		let chain = MockChain::with_blocks(best, &[best]);

		let err = resolve_proof_block(&chain, Some(H256::repeat_byte(0xEE)))
			.expect_err("unknown hash must be rejected");
		assert_eq!(err.code(), 9004);
	}

	/// A genuine backend/`number()` failure must not be reported as "unknown
	/// block hash" — operators need to tell a corrupted DB from client garbage.
	#[test]
	fn surfaces_backend_errors_separately_from_unknown_hashes() {
		let best = 10 * window();
		let broken = H256::repeat_byte(0xAB);
		let chain = MockChain::with_number_failure(best, broken);

		let err = resolve_proof_block(&chain, Some(broken))
			.expect_err("backend failure must surface as an error");
		assert_eq!(err.code(), 9006);
		assert!(
			err.message().contains("Failed to resolve block number"),
			"message should name the backend failure, got: {}",
			err.message()
		);
	}

	/// An untrusted (public) `state_call(ZkTreeApi_get_merkle_proof, …)` is the
	/// second entry to the same proof builder. The node RPC already rejects
	/// this `at_block`; the runtime API never sees it as data.
	#[test]
	fn state_call_get_merkle_proof_rejects_blocks_older_than_the_proof_window() {
		let best = 10 * window();
		let too_old = best - window() - 1;
		let chain = MockChain::with_blocks(best, &[best, too_old]);

		let err = resolve_runtime_call_block(
			&chain,
			ZKTREE_GET_MERKLE_PROOF_RUNTIME_CALL,
			0,
			Some(hash_for(too_old)),
			&caller(false),
		)
		.expect_err("untrusted state_call must not build a merkle proof outside the window");
		assert_eq!(err.code(), 9005);
	}

	#[test]
	fn state_call_get_merkle_proof_rejects_noncanonical_hashes() {
		let best = 10 * window();
		let fork_height = best - 5;
		let mut chain = MockChain::with_blocks(best, &[best, fork_height]);
		let fork_hash = chain.add_fork_block(fork_height);

		let err = resolve_runtime_call_block(
			&chain,
			ZKTREE_GET_MERKLE_PROOF_RUNTIME_CALL,
			0,
			Some(fork_hash),
			&caller(false),
		)
		.expect_err("untrusted state_call must not build a merkle proof against fork state");
		assert_eq!(err.code(), 9008);
	}

	#[test]
	fn state_call_get_merkle_proof_accepts_blocks_within_the_proof_window() {
		let best = 10 * window();
		let recent = best - 5;
		let chain = MockChain::with_blocks(best, &[best, recent]);

		assert_eq!(
			resolve_runtime_call_block(
				&chain,
				ZKTREE_GET_MERKLE_PROOF_RUNTIME_CALL,
				0,
				Some(hash_for(recent)),
				&caller(false),
			)
			.unwrap(),
			hash_for(recent)
		);
		assert_eq!(
			resolve_runtime_call_block(
				&chain,
				ZKTREE_GET_MERKLE_PROOF_RUNTIME_CALL,
				0,
				None,
				&caller(false)
			)
			.unwrap(),
			hash_for(best)
		);
	}

	/// A trusted caller keeps the node's full archive functionality:
	/// deep-history and fork-state proofs are allowed,
	/// because such callers are the indexers/operators that run an archive node
	/// precisely to read history. The public griefing vector is closed by
	/// treating the caller as untrusted, not by refusing everyone.
	#[test]
	fn state_call_get_merkle_proof_allows_deep_history_for_trusted_callers() {
		let best = 10 * window();
		let too_old = best - window() - 1;
		let fork_height = best - 5;
		let mut chain = MockChain::with_blocks(best, &[best, too_old, fork_height]);
		let fork_hash = chain.add_fork_block(fork_height);

		assert_eq!(
			resolve_runtime_call_block(
				&chain,
				ZKTREE_GET_MERKLE_PROOF_RUNTIME_CALL,
				0,
				Some(hash_for(too_old)),
				&caller(true),
			)
			.unwrap(),
			hash_for(too_old)
		);
		assert_eq!(
			resolve_runtime_call_block(
				&chain,
				ZKTREE_GET_MERKLE_PROOF_RUNTIME_CALL,
				0,
				Some(fork_hash),
				&caller(true),
			)
			.unwrap(),
			fork_hash
		);
	}

	/// Cheap, allowlisted read-only APIs (nonce, metadata, …) may still run at
	/// historical blocks for an untrusted caller — windowing them would break
	/// public historical decoding (e.g. subxt fetching metadata at an old
	/// block). They are not the DoS surface the gate guards against.
	#[test]
	fn state_call_allowlisted_methods_are_not_window_gated() {
		let best = 10 * window();
		let ancient = 1;
		let chain = MockChain::with_blocks(best, &[best, ancient]);

		for method in sc_rpc_spec_v2::runtime_call_policy::PUBLIC_RUNTIME_CALL_ALLOWLIST {
			assert_eq!(
				resolve_runtime_call_block(
					&chain,
					method,
					0,
					Some(hash_for(ancient)),
					&caller(false)
				)
				.unwrap(),
				hash_for(ancient),
				"allowlisted method {method} must run at the caller's chosen block"
			);
		}
	}

	/// The core of the fail-closed policy: an untrusted caller may not invoke a
	/// runtime API that is neither the windowed merkle proof nor on the
	/// allowlist. These are the heavy, unmetered APIs (genesis build, block
	/// apply/execute, offchain worker, transaction validation) that make `state_call` a remote DoS
	/// when forwarded to an unauthenticated caller.
	#[test]
	fn state_call_rejects_non_allowlisted_methods_for_untrusted_callers() {
		let best = 10 * window();
		let chain = MockChain::with_blocks(best, &[best]);

		for method in [
			"GenesisBuilder_build_state",
			"BlockBuilder_apply_extrinsic",
			"Core_execute_block",
			"BlockBuilder_check_inherents",
			"OffchainWorkerApi_offchain_worker",
			"TaggedTransactionQueue_validate_transaction",
		] {
			let err = resolve_runtime_call_block(&chain, method, 0, None, &caller(false))
				.expect_err("untrusted caller must not reach a non-allowlisted runtime API");
			assert_eq!(err.code(), 9009, "method {method} must be refused with 9009");
		}
	}

	/// A trusted caller keeps full access to every runtime API, including the
	/// heavy ones denied to the public.
	#[test]
	fn state_call_allows_any_method_for_trusted_callers() {
		let best = 10 * window();
		let ancient = 1;
		let chain = MockChain::with_blocks(best, &[best, ancient]);

		assert_eq!(
			resolve_runtime_call_block(
				&chain,
				"GenesisBuilder_build_state",
				0,
				None,
				&caller(true)
			)
			.unwrap(),
			hash_for(best)
		);
		assert_eq!(
			resolve_runtime_call_block(
				&chain,
				"BlockBuilder_apply_extrinsic",
				0,
				Some(hash_for(ancient)),
				&caller(true),
			)
			.unwrap(),
			hash_for(ancient)
		);
	}

	/// The generic runtime-call surfaces must not accept a larger fee-query
	/// input than the dedicated payment RPC accepts as an encoded extrinsic.
	#[test]
	fn fee_query_input_cap_matches_the_payment_rpc_cap() {
		assert_eq!(
			MAX_PUBLIC_FEE_QUERY_INPUT_LEN,
			pallet_transaction_payment_rpc::MAX_ENCODED_EXTRINSIC_LEN
		);
	}

	/// Calls that decode a caller-supplied extrinsic or call stay public, held
	/// to the payment RPC's pre-decode cap: the JSON-RPC request-body limit
	/// alone admits inputs no block can include.
	#[test]
	fn state_call_caps_extrinsic_fee_query_input_for_untrusted_callers() {
		let best = 10 * window();
		let chain = MockChain::with_blocks(best, &[best]);

		for method in PUBLIC_EXTRINSIC_INPUT_CALLS {
			assert_eq!(
				resolve_runtime_call_block(
					&chain,
					method,
					MAX_PUBLIC_FEE_QUERY_INPUT_LEN,
					None,
					&caller(false)
				)
				.unwrap(),
				hash_for(best),
				"call {method} must stay public up to the cap"
			);

			let err = resolve_runtime_call_block(
				&chain,
				method,
				MAX_PUBLIC_FEE_QUERY_INPUT_LEN + 1,
				None,
				&caller(false),
			)
			.expect_err("untrusted call above the payment RPC cap must be refused");
			assert_eq!(err.code(), 9010, "method {method} must be refused with 9010");
		}
	}

	/// The cap is specific to calls that carry an extrinsic or `RuntimeCall`.
	/// The rest of the allowlist (including `query_weight_to_fee` /
	/// `query_length_to_fee`, which take a fixed-size argument) is not
	/// length-gated here.
	#[test]
	fn state_call_does_not_cap_other_allowlisted_methods() {
		let best = 10 * window();
		let chain = MockChain::with_blocks(best, &[best]);

		for method in sc_rpc_spec_v2::runtime_call_policy::PUBLIC_RUNTIME_CALL_ALLOWLIST
			.iter()
			.filter(|method| !PUBLIC_EXTRINSIC_INPUT_CALLS.contains(method))
		{
			assert_eq!(
				resolve_runtime_call_block(
					&chain,
					method,
					MAX_PUBLIC_FEE_QUERY_INPUT_LEN + 1,
					None,
					&caller(false)
				)
				.unwrap(),
				hash_for(best),
				"allowlisted method {method} must not be length-capped"
			);
		}
	}

	#[test]
	fn state_call_does_not_cap_fee_query_input_for_trusted_callers() {
		let best = 10 * window();
		let chain = MockChain::with_blocks(best, &[best]);

		for method in PUBLIC_EXTRINSIC_INPUT_CALLS {
			assert_eq!(
				resolve_runtime_call_block(
					&chain,
					method,
					MAX_PUBLIC_FEE_QUERY_INPUT_LEN + 1,
					None,
					&caller(true)
				)
				.unwrap(),
				hash_for(best),
				"trusted call {method} must not be length-capped"
			);
		}
	}

	/// End-to-end tests for the gated `archive_v1_call` replacement: the
	/// RPC-v2 archive module is the third entry to the same proof builder
	/// (`client.executor().call(..)` at a caller-chosen hash, merged on every
	/// node because pruning is forced to archive mode).
	mod archive_call {
		use super::*;
		use jsonrpsee::MethodsError;
		use sc_client_api::execution_extensions::ExecutionExtensions;
		use sp_core::traits::RuntimeCode;
		use std::cell::RefCell;

		/// Payload the mock executor returns for any runtime call it is
		/// allowed to reach; `archive_v1_call` reports it hex-encoded.
		pub(super) const EXECUTOR_RESPONSE: &[u8] = &[0x2a];

		pub(super) struct MockExecutor;

		impl sc_executor::RuntimeVersionOf for MockExecutor {
			fn runtime_version(
				&self,
				_ext: &mut dyn sc_executor::Externalities,
				_runtime_code: &RuntimeCode,
			) -> sc_executor::error::Result<sc_executor::RuntimeVersion> {
				unimplemented!("not exercised by the archive_v1_call gate")
			}
		}

		impl CallExecutor<Block> for MockExecutor {
			type Error = sp_blockchain::Error;
			type Backend = sc_client_api::in_mem::Backend<Block>;

			fn execution_extensions(&self) -> &ExecutionExtensions<Block> {
				unimplemented!("not exercised by the archive_v1_call gate")
			}

			fn call(
				&self,
				_at_hash: H256,
				_method: &str,
				_call_data: &[u8],
				_context: CallContext,
			) -> Result<Vec<u8>, sp_blockchain::Error> {
				Ok(EXECUTOR_RESPONSE.to_vec())
			}

			fn contextual_call(
				&self,
				_at_hash: H256,
				_method: &str,
				_call_data: &[u8],
				_changes: &RefCell<
					sp_state_machine::OverlayedChanges<sp_runtime::traits::HashingFor<Block>>,
				>,
				_proof_recorder: &Option<sp_api::ProofRecorder<Block>>,
				_call_context: CallContext,
				_extensions: &RefCell<sp_externalities::Extensions>,
			) -> sp_blockchain::Result<Vec<u8>> {
				unimplemented!("not exercised by the archive_v1_call gate")
			}

			fn runtime_version(
				&self,
				_at_hash: H256,
			) -> Result<sc_executor::RuntimeVersion, sp_blockchain::Error> {
				unimplemented!("not exercised by the archive_v1_call gate")
			}

			fn prove_execution(
				&self,
				_at_hash: H256,
				_method: &str,
				_call_data: &[u8],
			) -> Result<(Vec<u8>, sc_client_api::StorageProof), sp_blockchain::Error> {
				unimplemented!("not exercised by the archive_v1_call gate")
			}
		}

		static MOCK_EXECUTOR: MockExecutor = MockExecutor;

		impl ExecutorProvider<Block> for MockChain {
			type Executor = MockExecutor;

			fn executor(&self) -> &MockExecutor {
				&MOCK_EXECUTOR
			}

			fn execution_extensions(&self) -> &ExecutionExtensions<Block> {
				unimplemented!("not exercised by the archive_v1_call gate")
			}
		}

		async fn archive_call(
			chain: MockChain,
			deny_unsafe: DenyUnsafe,
			at: H256,
			function: &str,
		) -> Result<MethodResult, MethodsError> {
			archive_call_with_parameters(chain, deny_unsafe, at, function, "0x").await
		}

		async fn archive_call_with_parameters(
			chain: MockChain,
			deny_unsafe: DenyUnsafe,
			at: H256,
			function: &str,
			call_parameters: &str,
		) -> Result<MethodResult, MethodsError> {
			let mut module = GatedArchiveCall::new(Arc::new(chain)).into_rpc();
			module.extensions_mut().insert(deny_unsafe);
			module
				.call("archive_v1_call", jsonrpsee::rpc_params![at, function, call_parameters])
				.await
		}

		pub(super) fn expect_rpc_error(err: MethodsError) -> jsonrpsee::types::ErrorObjectOwned {
			match err {
				MethodsError::JsonRpc(err) => err,
				other => panic!("expected a JSON-RPC error object, got: {other:?}"),
			}
		}

		#[tokio::test]
		async fn rejects_ancient_merkle_proof_calls_from_untrusted_callers() {
			let best = 10 * window();
			let too_old = best - window() - 1;
			let chain = MockChain::with_blocks(best, &[best, too_old]);

			let err = archive_call(
				chain,
				DenyUnsafe::Yes,
				hash_for(too_old),
				ZKTREE_GET_MERKLE_PROOF_RUNTIME_CALL,
			)
			.await
			.expect_err("untrusted archive_v1_call must not build proofs outside the window");
			assert_eq!(expect_rpc_error(err).code(), 9005);
		}

		#[tokio::test]
		async fn rejects_noncanonical_merkle_proof_calls_from_untrusted_callers() {
			let best = 10 * window();
			let fork_height = best - 5;
			let mut chain = MockChain::with_blocks(best, &[best, fork_height]);
			let fork_hash = chain.add_fork_block(fork_height);

			let err = archive_call(
				chain,
				DenyUnsafe::Yes,
				fork_hash,
				ZKTREE_GET_MERKLE_PROOF_RUNTIME_CALL,
			)
			.await
			.expect_err("untrusted archive_v1_call must not build proofs against fork state");
			assert_eq!(expect_rpc_error(err).code(), 9008);
		}

		#[tokio::test]
		async fn allows_deep_history_for_trusted_callers() {
			let best = 10 * window();
			let too_old = best - window() - 1;
			let chain = MockChain::with_blocks(best, &[best, too_old]);

			let result = archive_call(
				chain,
				DenyUnsafe::No,
				hash_for(too_old),
				ZKTREE_GET_MERKLE_PROOF_RUNTIME_CALL,
			)
			.await
			.expect("trusted callers keep full archive access");
			assert_eq!(result, MethodResult::ok("0x2a"));
		}

		#[tokio::test]
		async fn allowlisted_runtime_calls_stay_available_to_untrusted_callers() {
			let best = 10 * window();
			let ancient = 1;
			let chain = MockChain::with_blocks(best, &[best, ancient]);

			let result = archive_call(
				chain,
				DenyUnsafe::Yes,
				hash_for(ancient),
				"AccountNonceApi_account_nonce",
			)
			.await
			.expect("allowlisted runtime calls keep the archive API's deep history");
			assert_eq!(result, MethodResult::ok("0x2a"));
		}

		#[tokio::test]
		async fn rejects_non_allowlisted_calls_from_untrusted_callers() {
			let best = 10 * window();
			let chain = MockChain::with_blocks(best, &[best]);

			let err =
				archive_call(chain, DenyUnsafe::Yes, hash_for(best), "GenesisBuilder_build_state")
					.await
					.expect_err(
						"untrusted archive_v1_call must not reach a non-allowlisted runtime API",
					);
			assert_eq!(expect_rpc_error(err).code(), 9009);
		}

		#[tokio::test]
		async fn non_allowlisted_calls_stay_available_to_trusted_callers() {
			let best = 10 * window();
			let chain = MockChain::with_blocks(best, &[best]);

			let result =
				archive_call(chain, DenyUnsafe::No, hash_for(best), "GenesisBuilder_build_state")
					.await
					.expect("trusted callers keep full runtime-API access");
			assert_eq!(result, MethodResult::ok("0x2a"));
		}

		#[tokio::test]
		async fn rejects_malformed_call_parameters_like_upstream() {
			let best = 10 * window();
			let chain = MockChain::with_blocks(best, &[best]);

			let mut module = GatedArchiveCall::new(Arc::new(chain)).into_rpc();
			module.extensions_mut().insert(DenyUnsafe::Yes);
			let err: MethodsError = module
				.call::<_, MethodResult>(
					"archive_v1_call",
					jsonrpsee::rpc_params![hash_for(best), "Core_version", "not-hex"],
				)
				.await
				.expect_err("malformed hex parameters must be rejected");
			// Upstream `archive_v1_call` invalid-parameter error code.
			assert_eq!(expect_rpc_error(err).code(), 3001);
		}

		/// The cap is measured on the decoded call parameters, not on their
		/// hex encoding: a fee query of exactly the cap still runs.
		#[tokio::test]
		async fn caps_fee_query_input_for_untrusted_callers() {
			let best = 10 * window();
			let at_cap = sc_rpc_spec_v2::hex_string(&vec![0u8; MAX_PUBLIC_FEE_QUERY_INPUT_LEN]);
			let oversized =
				sc_rpc_spec_v2::hex_string(&vec![0u8; MAX_PUBLIC_FEE_QUERY_INPUT_LEN + 1]);

			let result = archive_call_with_parameters(
				MockChain::with_blocks(best, &[best]),
				DenyUnsafe::Yes,
				hash_for(best),
				"TransactionPaymentApi_query_info",
				&at_cap,
			)
			.await
			.expect("fee queries stay public up to the payment RPC cap");
			assert_eq!(result, MethodResult::ok("0x2a"));

			let err = archive_call_with_parameters(
				MockChain::with_blocks(best, &[best]),
				DenyUnsafe::Yes,
				hash_for(best),
				"TransactionPaymentApi_query_info",
				&oversized,
			)
			.await
			.expect_err("untrusted archive_v1_call must not run an oversized fee query");
			assert_eq!(expect_rpc_error(err).code(), 9010);
		}

		#[tokio::test]
		async fn oversized_fee_queries_stay_available_to_trusted_callers() {
			let best = 10 * window();
			let oversized =
				sc_rpc_spec_v2::hex_string(&vec![0u8; MAX_PUBLIC_FEE_QUERY_INPUT_LEN + 1]);

			let result = archive_call_with_parameters(
				MockChain::with_blocks(best, &[best]),
				DenyUnsafe::No,
				hash_for(best),
				"TransactionPaymentApi_query_info",
				&oversized,
			)
			.await
			.expect("trusted callers keep the unrestricted path");
			assert_eq!(result, MethodResult::ok("0x2a"));
		}
	}

	/// End-to-end tests for the gated `state_call` / `state_callAt`
	/// replacement, which shares the gate and the mock executor above.
	mod state_call {
		use super::{
			archive_call::{expect_rpc_error, EXECUTOR_RESPONSE},
			*,
		};
		use jsonrpsee::MethodsError;

		async fn state_call(
			chain: MockChain,
			deny_unsafe: DenyUnsafe,
			name: &str,
			input_len: usize,
		) -> Result<Bytes, MethodsError> {
			let mut module = GatedStateCall::new(Arc::new(chain)).into_rpc();
			module.extensions_mut().insert(deny_unsafe);
			module
				.call("state_call", jsonrpsee::rpc_params![name, Bytes::from(vec![0u8; input_len])])
				.await
		}

		#[tokio::test]
		async fn caps_fee_query_input_for_untrusted_callers() {
			let best = 10 * window();

			let result = state_call(
				MockChain::with_blocks(best, &[best]),
				DenyUnsafe::Yes,
				"TransactionPaymentCallApi_query_call_info",
				MAX_PUBLIC_FEE_QUERY_INPUT_LEN,
			)
			.await
			.expect("fee queries stay public up to the payment RPC cap");
			assert_eq!(result, Bytes::from(EXECUTOR_RESPONSE.to_vec()));

			let err = state_call(
				MockChain::with_blocks(best, &[best]),
				DenyUnsafe::Yes,
				"TransactionPaymentCallApi_query_call_info",
				MAX_PUBLIC_FEE_QUERY_INPUT_LEN + 1,
			)
			.await
			.expect_err("untrusted state_call must not run an oversized fee query");
			assert_eq!(expect_rpc_error(err).code(), 9010);
		}

		#[tokio::test]
		async fn oversized_fee_queries_stay_available_to_trusted_callers() {
			let best = 10 * window();

			let result = state_call(
				MockChain::with_blocks(best, &[best]),
				DenyUnsafe::No,
				"TransactionPaymentCallApi_query_call_info",
				MAX_PUBLIC_FEE_QUERY_INPUT_LEN + 1,
			)
			.await
			.expect("trusted callers keep the unrestricted path");
			assert_eq!(result, Bytes::from(EXECUTOR_RESPONSE.to_vec()));
		}
	}
}
