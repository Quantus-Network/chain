mod chain_management;
mod worker;

use chain_management::now_millis;
pub use chain_management::{
	delete_cumulative_achieved_work, finalize_canonical_at_depth, get_chain_work,
	get_cumulative_achieved_work, initialize_genesis_achieved_work, is_heavier, revert,
	store_cumulative_achieved_work, CanonicalSince, ChainManagementError, MIN_FINALIZATION_AGE,
	TRAILING_FINALIZATION_STEP,
};
use primitive_types::{H256, U512};
use sc_client_api::BlockBackend;
use sp_api::ProvideRuntimeApi;
use sp_consensus_qpow::{FutureBlock, InvalidBlock, QPoWApi, Seal as RawSeal};
use sp_runtime::traits::Block as BlockT;
use std::{marker::PhantomData, sync::Arc, time::Duration};

use qp_header::{check_digest_commitment_window, DIGEST_LOGS_SIZE};

use crate::worker::UntilImportedOrTransaction;
pub use crate::worker::{BlockTemplate, MiningHandle, MiningMetadata, RebuildTrigger};
use futures::{Future, Stream, StreamExt};
use log::*;
use prometheus_endpoint::Registry;
use sc_client_api::{self, backend::AuxStore, BlockOf, BlockchainEvents};
use sc_consensus::{
	BasicQueue, BlockCheckParams, BlockImport, BlockImportParams, BoxBlockImport,
	ForkChoiceStrategy, ImportResult, Verifier,
};
use sc_service::client::parent_extends_finalized_chain;
use sp_block_builder::BlockBuilder as BlockBuilderApi;
use sp_blockchain::HeaderBackend;
use sp_consensus::{Environment, Error as ConsensusError, Proposer};
use sp_consensus_qpow::POW_ENGINE_ID;

use sp_inherents::{CreateInherentDataProviders, InherentDataProvider};
use sp_runtime::{
	generic::{Digest, DigestItem},
	traits::{CheckedAdd, Header as HeaderT, NumberFor, One},
};

const LOG_TARGET: &str = "pow";

#[derive(Debug, thiserror::Error)]
pub enum Error<B: BlockT> {
	#[error("Header uses the wrong engine {0:?}")]
	WrongEngine([u8; 4]),
	#[error("Header {0:?} is unsealed")]
	HeaderUnsealed(B::Hash),
	#[error("PoW validation error: invalid seal")]
	InvalidSeal,
	#[error("PoW validation error: preliminary verification failed")]
	FailedPreliminaryVerify,
	#[error("Rejecting block too far in future")]
	TooFarInFuture,
	#[error("Fetching best header failed: {0}")]
	BestHeader(sp_blockchain::Error),
	#[error("Best header does not exist")]
	NoBestHeader,
	#[error("Block proposing error: {0}")]
	BlockProposingError(String),
	#[error("Error with block built on {0:?}: {1}")]
	BlockBuiltError(B::Hash, ConsensusError),
	#[error("Creating inherents failed: {0}")]
	CreateInherents(sp_inherents::Error),
	#[error("Checking inherents failed: {0}")]
	CheckInherents(sp_inherents::Error),
	#[error(
		"Checking inherents unknown error for identifier: {}",
		String::from_utf8_lossy(.0)
	)]
	CheckInherentsUnknownError(sp_inherents::InherentIdentifier),
	#[error("Runtime failed while checking inherents: {0}")]
	CheckInherentsExecution(sp_blockchain::Error),
	#[error("Multiple pre-runtime digests")]
	MultiplePreRuntimeDigests,
	#[error("Header has an encoded digest of {0} bytes; expected {1}-byte commitment window")]
	DigestWindowMismatch(usize, usize),
	#[error("Block number does not follow its parent")]
	ParentNumberMismatch,
	#[error("Block parent does not extend the finalized chain")]
	NotInFinalizedChain,
	#[error(transparent)]
	Client(sp_blockchain::Error),
	#[error(transparent)]
	Codec(codec::Error),
	#[error("{0}")]
	Environment(String),
	#[error("{0}")]
	Runtime(String),
	#[error("{0}")]
	Other(String),
}

impl<B: BlockT> From<Error<B>> for String {
	fn from(error: Error<B>) -> String {
		error.to_string()
	}
}

impl<B: BlockT> Error<B> {
	/// `true` when the error says the block is invalid and will stay invalid.
	fn rejects_block(&self) -> bool {
		matches!(
			self,
			Self::WrongEngine(_) |
				Self::HeaderUnsealed(_) |
				Self::InvalidSeal |
				Self::CheckInherents(_) |
				Self::CheckInherentsExecution(_) |
				Self::DigestWindowMismatch(..) |
				Self::ParentNumberMismatch
		)
	}
}

/// Error for a failed `check_inherents` runtime call.
///
/// Block bodies are opaque bytes on the node side, and the runtime panics on an extrinsic it
/// cannot decode. That is the block's fault. Anything else is a failure of this node.
fn inherent_check_call_error<B: BlockT>(error: sp_api::ApiError) -> Error<B> {
	let error = sp_blockchain::Error::from(error);
	if sc_executor::runtime_aborted(&error) {
		Error::CheckInherentsExecution(error)
	} else {
		Error::Client(error)
	}
}

/// Error for an inherent the runtime refused.
///
/// A timestamp too far ahead is judged against this node's clock, so it is kept apart from
/// the refusals that depend on the block alone.
fn refused_inherent_error<B: BlockT>(error: sp_inherents::Error) -> Error<B> {
	let ahead_of_clock = matches!(
		&error,
		sp_inherents::Error::Application(inner) if matches!(
			inner.downcast_ref::<sp_timestamp::InherentError>(),
			Some(sp_timestamp::InherentError::TooFarInFuture)
		)
	);
	if ahead_of_clock {
		Error::TooFarInFuture
	} else {
		Error::CheckInherents(error)
	}
}

impl<B: BlockT> From<Error<B>> for ConsensusError {
	fn from(error: Error<B>) -> ConsensusError {
		match error {
			Error::TooFarInFuture => ConsensusError::Other(Box::new(FutureBlock)),
			error if error.rejects_block() =>
				ConsensusError::Other(Box::new(InvalidBlock::new(error.to_string()))),
			error => ConsensusError::ClientImport(error.to_string()),
		}
	}
}

/// Converts an error that rests on what the runtime made of the block.
///
/// A node started with local Wasm overrides may run code the chain does not, so its runtime
/// rejecting a block does not show that the block is invalid.
fn runtime_verdict<B: BlockT>(error: Error<B>, local_wasm_overrides: bool) -> ConsensusError {
	if local_wasm_overrides && error.rejects_block() {
		ConsensusError::ClientImport(error.to_string())
	} else {
		error.into()
	}
}

/// A block importer for PoW.
pub struct PowBlockImport<B: BlockT<Hash = H256>, I, C, CIDP, BE, const LOGGING_FREQUENCY: u64> {
	inner: I,
	client: Arc<C>,
	create_inherent_data_providers: Arc<CIDP>,
	check_inherents_after: <<B as BlockT>::Header as HeaderT>::Number,
	local_wasm_overrides: bool,
	// Serializes the best-work read, fork-choice decision and inner import so
	// concurrent imports cannot race on a stale best. Shared across clones. Also
	// guards the record of when each canonical height became canonical, which
	// only changes under it.
	import_lock: Arc<futures::lock::Mutex<CanonicalSince<NumberFor<B>>>>,
	_backend: PhantomData<BE>,
}

impl<
		B: BlockT<Hash = H256>,
		I: Clone,
		C: ProvideRuntimeApi<B>,
		CIDP,
		BE,
		const LOGGING_FREQUENCY: u64,
	> Clone for PowBlockImport<B, I, C, CIDP, BE, LOGGING_FREQUENCY>
{
	fn clone(&self) -> Self {
		Self {
			inner: self.inner.clone(),
			client: self.client.clone(),
			create_inherent_data_providers: self.create_inherent_data_providers.clone(),
			check_inherents_after: self.check_inherents_after,
			local_wasm_overrides: self.local_wasm_overrides,
			import_lock: self.import_lock.clone(),
			_backend: PhantomData,
		}
	}
}

impl<B, I, C, CIDP, BE, const LOGGING_FREQUENCY: u64>
	PowBlockImport<B, I, C, CIDP, BE, LOGGING_FREQUENCY>
where
	B: BlockT<Hash = H256>,
	I: BlockImport<B> + Send + Sync,
	I::Error: Into<ConsensusError>,
	C: ProvideRuntimeApi<B>
		+ BlockBackend<B>
		+ Send
		+ Sync
		+ HeaderBackend<B>
		+ AuxStore
		+ BlockOf
		+ 'static,
	C::Api: QPoWApi<B>,
	C::Api: BlockBuilderApi<B>,
	CIDP: CreateInherentDataProviders<B, ()>,
	BE: sc_client_api::Backend<B>,
{
	/// Create a new block import suitable to be used in PoW.
	///
	/// `local_wasm_overrides` says whether the node was started with local Wasm overrides.
	pub fn new(
		inner: I,
		client: Arc<C>,
		check_inherents_after: <<B as BlockT>::Header as HeaderT>::Number,
		create_inherent_data_providers: CIDP,
		local_wasm_overrides: bool,
	) -> Self {
		Self {
			inner,
			client,
			check_inherents_after,
			local_wasm_overrides,
			create_inherent_data_providers: Arc::new(create_inherent_data_providers),
			import_lock: Arc::new(futures::lock::Mutex::new(CanonicalSince::new(now_millis()))),
			_backend: PhantomData,
		}
	}

	async fn check_inherents(
		&self,
		block: B,
		at_hash: B::Hash,
		inherent_data_providers: CIDP::InherentDataProviders,
	) -> Result<(), Error<B>> {
		if *block.header().number() < self.check_inherents_after {
			return Ok(());
		}

		let inherent_data = inherent_data_providers
			.create_inherent_data()
			.await
			.map_err(|e| Error::CreateInherents(e))?;

		let inherent_res = self
			.client
			.runtime_api()
			.check_inherents(at_hash, block.into(), inherent_data)
			.map_err(inherent_check_call_error)?;

		if !inherent_res.ok() {
			for (identifier, error) in inherent_res.into_errors() {
				match inherent_data_providers.try_handle_error(&identifier, &error).await {
					Some(res) => res.map_err(refused_inherent_error)?,
					None => return Err(Error::CheckInherentsUnknownError(identifier)),
				}
			}
		}

		Ok(())
	}
}

#[async_trait::async_trait]
impl<B, I, C, CIDP, BE, const LOGGING_FREQUENCY: u64> BlockImport<B>
	for PowBlockImport<B, I, C, CIDP, BE, LOGGING_FREQUENCY>
where
	B: BlockT<Hash = H256>,
	I: BlockImport<B> + Send + Sync,
	I::Error: Into<ConsensusError>,
	C: ProvideRuntimeApi<B>
		+ BlockBackend<B>
		+ Send
		+ Sync
		+ HeaderBackend<B>
		+ sp_blockchain::HeaderMetadata<B, Error = sp_blockchain::Error>
		+ AuxStore
		+ BlockOf
		+ sc_client_api::Finalizer<B, BE>
		+ 'static,
	C::Api: BlockBuilderApi<B> + QPoWApi<B>,
	CIDP: CreateInherentDataProviders<B, ()> + Send + Sync,
	BE: sc_client_api::Backend<B> + 'static,
{
	type Error = ConsensusError;

	async fn check_block(&self, block: BlockCheckParams<B>) -> Result<ImportResult, Self::Error> {
		self.inner.check_block(block).await.map_err(Into::into)
	}

	async fn import_block(
		&self,
		mut block_import_params: BlockImportParams<B>,
	) -> Result<ImportResult, Self::Error> {
		// The canonical post-seal digest must encode to exactly the window
		// committed by `Header::hash()`, except for the one-byte
		// `RuntimeEnvironmentUpdated` leftover on historical runtime-upgrade
		// blocks at or below `LEGACY_DIGEST_CUTOFF` (see
		// `check_digest_commitment_window`). Short encodings are zero-padded
		// and long encodings are truncated, so either mismatch would let two
		// distinct sealed headers collide. Fail closed before *any* `hash()`
		// call on this header, and without embedding a hash of the malformed
		// header in the error. The pre-seal digest is a prefix of the
		// post-seal one, so this bound also covers the pre-seal
		// `header.hash()` calls below.
		let post_header = block_import_params.post_header();
		let number = (*block_import_params.header.number()).try_into().unwrap_or(u64::MAX);
		if let Err(encoded_digest_len) =
			check_digest_commitment_window(post_header.digest(), number)
		{
			return Err(
				Error::<B>::DigestWindowMismatch(encoded_digest_len, DIGEST_LOGS_SIZE).into()
			);
		}

		match check_extendable_parent(&*self.client, &block_import_params)
			.map_err(Error::<B>::Client)?
		{
			ParentCheck::Extendable => {},
			ParentCheck::AlreadyInChain => return Ok(ImportResult::AlreadyInChain),
			ParentCheck::NumberMismatch => return Err(Error::<B>::ParentNumberMismatch.into()),
			ParentCheck::NotInFinalizedChain => return Err(Error::<B>::NotInFinalizedChain.into()),
		}

		let parent_hash = *block_import_params.header.parent_hash();

		let inner_seal = fetch_seal::<B>(
			block_import_params.post_digests.last(),
			block_import_params.header.hash(),
		)?;

		let pre_hash = block_import_params.header.hash();

		// Convert seal to nonce
		let nonce: [u8; 64] = inner_seal
			.as_slice()
			.try_into()
			.map_err(|_| Error::<B>::Runtime("Seal does not have exactly 64 bytes".to_string()))?;
		let pre_hash_arr: [u8; 32] = pre_hash.0;

		// Verify nonce and get achieved difficulty in a single call
		// This avoids computing the nonce hash twice
		let (verified, achieved_difficulty) = self
			.client
			.runtime_api()
			.verify_and_get_achieved_difficulty(parent_hash, pre_hash_arr, nonce)
			.map_err(|e| {
				Error::<B>::Runtime(format!(
					"API error in verify_and_get_achieved_difficulty: {:?}",
					e
				))
			})?;

		if !verified {
			log::error!("Invalid Seal {:?} for parent hash {:?}", inner_seal, parent_hash);
			return Err(runtime_verdict(Error::<B>::InvalidSeal, self.local_wasm_overrides));
		}

		if let Some(inner_body) = block_import_params.body.take() {
			let check_block = B::new(block_import_params.header.clone(), inner_body);

			if !block_import_params.state_action.skip_execution_checks() {
				self.check_inherents(
					check_block.clone(),
					parent_hash,
					self.create_inherent_data_providers
						.create_inherent_data_providers(parent_hash, ())
						.await?,
				)
				.await
				.map_err(|error| runtime_verdict(error, self.local_wasm_overrides))?;
			}

			block_import_params.body = Some(check_block.deconstruct().1);
		}

		// Get parent's cumulative achieved work from aux storage. A backend/decode
		// failure must fail the import, not silently seed fork choice with zero.
		let parent_work = get_chain_work::<B, C>(&*self.client, parent_hash)?;

		// Calculate new cumulative achieved work
		let new_work = parent_work.saturating_add(achieved_difficulty);

		// Serialize the best-work read, fork-choice decision and inner import so a
		// concurrent import cannot commit a new best between our read and our commit
		// and let a weaker block win fork choice. Held until the end of the import.
		let mut canonical_since = self.import_lock.lock().await;

		let info = self.client.info();
		let current_best_work = get_chain_work::<B, C>(&*self.client, info.best_hash)?;

		let block_number = *block_import_params.header.number();
		let is_best = is_heavier(new_work, block_number, current_best_work, info.best_number);
		block_import_params.fork_choice = Some(ForkChoiceStrategy::Custom(is_best));

		// Get block hash (with seal) for achieved work storage.
		// Must use the post-seal hash because that's how blocks are referenced:
		// - parent_hash in child blocks references the post-seal hash
		// - client.info().best_hash is the post-seal hash
		let block_hash = block_import_params.post_header().hash();

		// The lowest height this import makes canonical: everything above the fork
		// point with the current best, up to the block itself.
		let enacted_from = if is_best {
			let fork_point =
				sp_blockchain::lowest_common_ancestor(&*self.client, info.best_hash, parent_hash)
					.map_err(|e| {
					ConsensusError::ClientImport(format!(
						"Failed to find the fork point of {:?}: {:?}",
						block_hash, e
					))
				})?;
			Some(fork_point.number + One::one())
		} else {
			None
		};

		// Log block import progress every LOGGING_FREQUENCY blocks
		let block_number_u64: u64 = block_number.try_into().unwrap_or(0);
		if block_number_u64.is_multiple_of(LOGGING_FREQUENCY) {
			log::info!(
				"⛏️ Imported blocks #{}-{}: {:?} - extrinsics_root={:?}, state_root={:?}",
				block_number_u64.saturating_sub(LOGGING_FREQUENCY),
				block_number,
				block_import_params.header.hash(),
				block_import_params.header.extrinsics_root(),
				block_import_params.header.state_root()
			);
		} else {
			log::debug!(
				target: "qpow",
				"⛏️ Importing block #{}: {:?} - extrinsics_root={:?}, state_root={:?}",
				block_number,
				block_import_params.header.hash(),
				block_import_params.header.extrinsics_root(),
				block_import_params.header.state_root()
			);
		}

		// Store cumulative achieved work BEFORE inner import, because inner import
		// triggers notifications that call best_chain which needs this data.
		store_cumulative_achieved_work::<B, C>(&*self.client, block_hash, new_work).map_err(
			|e| {
				ConsensusError::ClientImport(format!(
					"Failed to store cumulative achieved work for {:?}: {:?}",
					block_hash, e
				))
			},
		)?;

		// Import the block. If import fails, clean up the achieved work entry we just stored
		// to prevent stale aux data accumulation from repeated invalid submissions.
		let result = match self.inner.import_block(block_import_params).await {
			Ok(result) => result,
			Err(e) => {
				// Rollback: remove the achieved work entry for the failed import
				if let Err(cleanup_err) =
					delete_cumulative_achieved_work::<B, C>(&*self.client, block_hash)
				{
					log::warn!(
						target: LOG_TARGET,
						"Failed to clean up achieved work after failed import for {:?}: {:?}",
						block_hash,
						cleanup_err
					);
				}
				return Err(e.into());
			},
		};

		// Record when these heights became canonical, so finalization can require a
		// block to have stayed canonical in our view for a minimum age before
		// committing to it irreversibly (see `finalize_canonical_at_depth`).
		if let (Some(first), ImportResult::Imported(_)) = (enacted_from, &result) {
			canonical_since.enacted(first, block_number, now_millis());
		}

		// Finalization prunes competing forks that are beyond max_reorg_depth. A
		// failure must be surfaced (error log with block context) but must NOT gate
		// block import: finalization is retried on every subsequent import, and
		// halting on a transient error would harm liveness.
		if let Err(e) = finalize_canonical_at_depth::<B, C, BE>(&*self.client, &mut canonical_since)
		{
			log::error!(
				target: LOG_TARGET,
				"Failed to finalize after importing block #{} ({:?}): {:?} (import not gated; will retry on next import)",
				block_number_u64,
				block_hash,
				e
			);
		}

		let info = self.client.info();
		log::debug!(target: LOG_TARGET, "📦 Canonical tip: #{} ({:?})", info.best_number, info.best_hash);

		Ok(result)
	}
}

/// Extract the PoW seal from header into post_digests for later verification.
async fn extract_pow_seal<B>(
	mut block: BlockImportParams<B>,
) -> Result<BlockImportParams<B>, String>
where
	B: BlockT<Hash = H256>,
{
	// This is the first point in the import pipeline that hashes a
	// network-supplied header. `Header::hash()` pads short encodings and
	// truncates long ones, so reject anything that is not a permitted
	// commitment-window shape before any `hash()` call. The authoritative
	// check lives in `import_block`; this one only keeps the hashing below
	// panic-free in debug builds.
	let number = (*block.header.number()).try_into().unwrap_or(u64::MAX);
	if let Err(encoded_digest_len) = check_digest_commitment_window(block.header.digest(), number) {
		return Err(format!(
			"Header has an encoded digest of {encoded_digest_len} bytes; expected {DIGEST_LOGS_SIZE}-byte commitment window"
		));
	}

	let hash = block.header.hash();
	let header = &mut block.header;
	let block_hash = hash;
	let seal_item = match header.digest_mut().pop() {
		Some(DigestItem::Seal(id, seal)) =>
			if id == POW_ENGINE_ID {
				DigestItem::Seal(id, seal)
			} else {
				return Err(Error::<B>::WrongEngine(id).into());
			},
		_ => return Err(Error::<B>::HeaderUnsealed(block_hash).into()),
	};

	block.post_digests.push(seal_item);
	Ok(block)
}

/// The PoW import queue type.
pub type PowImportQueue<B> = BasicQueue<B>;

/// Verifier that extracts the PoW seal from the header and checks the
/// proof-of-work before the block reaches `import_block`.
///
/// The check lives here, in the `Verifier` the import queue calls, so that a
/// bad seal surfaces as `BlockImportError::VerificationFailed` — the variant
/// that carries the peer id and lets the sync layer penalise and drop the
/// sending peer. It also runs before the expensive `check_inherents` call in
/// `import_block`, so a junk block is discarded for one runtime call instead
/// of a full-body inherent check.
struct PowVerifier<C> {
	client: Arc<C>,
	local_wasm_overrides: bool,
}

impl<C> PowVerifier<C> {
	fn new(client: Arc<C>, local_wasm_overrides: bool) -> Self {
		Self { client, local_wasm_overrides }
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParentCheck {
	Extendable,
	AlreadyInChain,
	NumberMismatch,
	NotInFinalizedChain,
}

fn check_extendable_parent<B, C>(
	client: &C,
	block: &BlockImportParams<B>,
) -> sp_blockchain::Result<ParentCheck>
where
	B: BlockT,
	C: HeaderBackend<B> + sp_blockchain::HeaderMetadata<B, Error = sp_blockchain::Error>,
{
	let own_status = client.status(block.post_hash())?;
	if own_status == sp_blockchain::BlockStatus::InChain {
		return Ok(if block.import_existing {
			ParentCheck::Extendable
		} else {
			ParentCheck::AlreadyInChain
		});
	}

	let number = *block.header.number();
	let parent_hash = *block.header.parent_hash();
	let parent_number = client.number(parent_hash)?;
	if parent_number
		.is_some_and(|parent_number| parent_number.checked_add(&One::one()) != Some(number))
	{
		return Ok(ParentCheck::NumberMismatch);
	}

	if !parent_extends_finalized_chain(client, number, parent_hash, parent_number)? {
		return Ok(ParentCheck::NotInFinalizedChain);
	}

	Ok(ParentCheck::Extendable)
}

#[async_trait::async_trait]
impl<B, C> Verifier<B> for PowVerifier<C>
where
	B: BlockT<Hash = H256>,
	C: ProvideRuntimeApi<B>
		+ HeaderBackend<B>
		+ sp_blockchain::HeaderMetadata<B, Error = sp_blockchain::Error>
		+ Send
		+ Sync,
	C::Api: QPoWApi<B>,
{
	async fn verify(&self, block: BlockImportParams<B>) -> Result<BlockImportParams<B>, String> {
		// Pop the seal into `post_digests` and reject a digest that is not a
		// permitted commitment-window shape. After this the header is the
		// pre-seal header, so `hash()` yields the pre-hash the nonce was mined
		// against.
		let block = extract_pow_seal::<B>(block).await?;

		let parent_hash = *block.header.parent_hash();
		let pre_hash = block.header.hash();
		let inner_seal = fetch_seal::<B>(block.post_digests.last(), pre_hash)?;

		let nonce: [u8; 64] = inner_seal
			.as_slice()
			.try_into()
			.map_err(|_| Error::<B>::Runtime("Seal does not have exactly 64 bytes".to_string()))?;

		// Reject unextendable parents before calling into the runtime at `parent_hash`,
		// which would compile a historical Wasm runtime for an uncached finalized block.
		match check_extendable_parent(&*self.client, &block) {
			Ok(ParentCheck::Extendable) => {},
			Ok(ParentCheck::AlreadyInChain) => return Ok(block),
			Ok(ParentCheck::NumberMismatch) => return Err(Error::<B>::ParentNumberMismatch.into()),
			// Finality can advance while a peer's response is in flight, so skip the runtime call
			// and let `import_block` reject the block without disconnecting the sender.
			Ok(ParentCheck::NotInFinalizedChain) => return Ok(block),
			Err(error) => {
				log::warn!(
					target: LOG_TARGET,
					"Could not check finalized parent for {pre_hash:?}, leaving it to import: {error}",
				);
				return Ok(block);
			},
		}

		let verified = match self.client.runtime_api().verify_and_get_achieved_difficulty(
			parent_hash,
			pre_hash.0,
			nonce,
		) {
			Ok((verified, _achieved_difficulty)) => verified,
			// The call failed on this node, which says nothing about the seal. Every error
			// returned from here disconnects the sender, so the block is passed on instead:
			// `import_block` repeats the call and fails the import without blaming anyone.
			Err(error) => {
				log::warn!(
					target: LOG_TARGET,
					"Could not verify the seal of {pre_hash:?}, leaving it to import: {error}",
				);
				return Ok(block);
			},
		};

		// A local Wasm override may refuse a seal the on-chain runtime accepts. That block is
		// left to `import_block` as well, which knows of the override and blames no one.
		if !verified && !self.local_wasm_overrides {
			log::error!("Invalid Seal {:?} for parent hash {:?}", inner_seal, parent_hash);
			return Err(Error::<B>::InvalidSeal.into());
		}

		Ok(block)
	}
}

/// Import queue for QPoW engine.
///
/// `local_wasm_overrides` says whether the node was started with local Wasm overrides.
pub fn import_queue<B, C>(
	block_import: BoxBlockImport<B>,
	client: Arc<C>,
	local_wasm_overrides: bool,
	spawner: &impl sp_core::traits::SpawnEssentialNamed,
	registry: Option<&Registry>,
) -> Result<PowImportQueue<B>, sp_consensus::Error>
where
	B: BlockT<Hash = H256>,
	C: ProvideRuntimeApi<B>
		+ BlockBackend<B>
		+ HeaderBackend<B>
		+ sp_blockchain::HeaderMetadata<B, Error = sp_blockchain::Error>
		+ Send
		+ Sync
		+ 'static,
	C::Api: QPoWApi<B>,
{
	let verifier = PowVerifier::new(client, local_wasm_overrides);
	Ok(BasicQueue::new(verifier, block_import, None, spawner, registry))
}

/// Minimum interval between transaction-triggered rebuilds.
/// Set high enough to prevent the "rebuild loop" under high tx load where block construction
/// time dominates and effective mining time approaches zero, causing block times to spike.
const MIN_INTERVAL_BETWEEN_TX_REBUILDS: Duration = Duration::from_secs(2);

/// Start the mining worker for QPoW. This function provides the necessary helper functions that can
/// be used to implement a miner. However, it does not do the CPU-intensive mining itself.
///
/// Two values are returned -- a worker, which contains functions that allows querying the current
/// mining metadata and submitting mined blocks, and a future, which must be polled to fill in
/// information in the worker.
///
/// Authoring starts disabled. The caller must enable it through
/// [`MiningHandle::set_authoring_enabled`] after its authoring policy passes.
///
/// The worker will rebuild blocks when:
/// - A new block is imported from the network
/// - New transactions arrive (rate limited to MIN_INTERVAL_BETWEEN_TX_REBUILDS)
///
/// This allows transactions to be included faster since we don't wait for the next block import
/// to rebuild. Mining on a new block vs the old block has the same probability of success per
/// nonce, so the only cost is the overhead of rebuilding (which is minimal compared to mining
/// time).
#[allow(clippy::too_many_arguments)]
#[allow(clippy::type_complexity)]
pub fn start_mining_worker<Block, C, E, CIDP, TxHash, TxStream>(
	block_import: BoxBlockImport<Block>,
	client: Arc<C>,
	mut env: E,
	rewards_preimage: [u8; 32],
	create_inherent_data_providers: CIDP,
	tx_notifications: TxStream,
	build_time: Duration,
) -> (MiningHandle<Block, C, <E::Proposer as Proposer<Block>>::Proof>, impl Future<Output = ()>)
where
	Block: BlockT<Hash = H256>,
	C: BlockchainEvents<Block>
		+ ProvideRuntimeApi<Block>
		+ BlockBackend<Block>
		+ HeaderBackend<Block>
		+ Send
		+ Sync
		+ 'static,
	C::Api: QPoWApi<Block>,
	E: Environment<Block> + Send + Sync + 'static,
	E::Error: std::fmt::Debug,
	E::Proposer: Proposer<Block>,
	CIDP: CreateInherentDataProviders<Block, ()>,
	TxHash: Send + 'static,
	TxStream: Stream<Item = TxHash> + Send + Unpin + 'static,
{
	let mut trigger_stream = UntilImportedOrTransaction::new(
		client.import_notification_stream(),
		tx_notifications,
		MIN_INTERVAL_BETWEEN_TX_REBUILDS,
	);
	// Latest rebuild request - overwrites previous if the builder is slow.
	// Uses a Mutex<Option> for the value + a channel for wake notification.
	let pending_rebuild: Arc<parking_lot::Mutex<Option<Block::Hash>>> =
		Arc::new(parking_lot::Mutex::new(None));
	let (notify_tx, mut notify_rx) = futures::channel::mpsc::channel::<()>(1);

	let worker =
		MiningHandle::new(client.clone(), block_import, pending_rebuild.clone(), notify_tx.clone());
	let worker_ret = worker.clone();

	// Task 1: Convert triggers into rebuild requests
	let trigger_task = {
		let client = client.clone();
		let worker = worker.clone();
		let pending_rebuild = pending_rebuild.clone();
		let mut notify_tx = notify_tx;
		async move {
			while let Some(trigger) = trigger_stream.next().await {
				if !worker.is_authoring_enabled() {
					continue;
				}
				let best_hash = client.info().best_hash;

				// Optimization, skip if we already imported this block
				if trigger == RebuildTrigger::BlockImported && worker.best_hash() == Some(best_hash)
				{
					continue;
				}

				// Set the latest rebuild request (overwrites any previous)
				*pending_rebuild.lock() = Some(best_hash);
				let _ = notify_tx.try_send(()); // Err is ok: Full (wake queued) or Disconnected (will exit)
			}
		}
	};

	// Task 2: Process rebuild requests and update worker
	let build_task = async move {
		while notify_rx.next().await.is_some() {
			// Take the latest request (may have been overwritten multiple times)
			let Some(target_hash) = pending_rebuild.lock().take() else {
				continue;
			};
			if !worker.is_authoring_enabled() {
				continue;
			}

			// Build the block template
			if let Some(template) = create_block_template(
				&client,
				&mut env,
				&create_inherent_data_providers,
				target_hash,
				rewards_preimage,
				build_time,
			)
			.await
			{
				worker.on_new_template(template);
			}
		}
	};

	let task = async move {
		futures::join!(trigger_task, build_task);
	};

	(worker_ret, task)
}

/// Create a block template. Returns None if any step fails (errors are logged).
async fn create_block_template<Block, C, E, CIDP>(
	client: &Arc<C>,
	env: &mut E,
	create_inherent_data_providers: &CIDP,
	best_hash: Block::Hash,
	rewards_preimage: [u8; 32],
	build_time: Duration,
) -> Option<BlockTemplate<Block, <E::Proposer as Proposer<Block>>::Proof>>
where
	Block: BlockT<Hash = H256>,
	C: HeaderBackend<Block> + ProvideRuntimeApi<Block> + Send + Sync + 'static,
	C::Api: QPoWApi<Block>,
	E: Environment<Block>,
	E::Error: std::fmt::Debug,
	E::Proposer: Proposer<Block>,
	CIDP: CreateInherentDataProviders<Block, ()>,
{
	let best_header = match client.header(best_hash) {
		Ok(Some(h)) => h,
		Ok(None) => {
			warn!(target: LOG_TARGET, "Best header not found for hash: {:?}", best_hash);
			return None;
		},
		Err(e) => {
			warn!(target: LOG_TARGET, "Header lookup error: {}", e);
			return None;
		},
	};

	let difficulty = match qpow_get_difficulty::<Block, C>(client, best_hash) {
		Ok(d) => d,
		Err(e) => {
			warn!(target: LOG_TARGET, "Fetch difficulty failed: {}", e);
			return None;
		},
	};

	let inherent_data_providers = match create_inherent_data_providers
		.create_inherent_data_providers(best_hash, ())
		.await
	{
		Ok(p) => p,
		Err(e) => {
			warn!(target: LOG_TARGET, "Creating inherent data providers failed: {}", e);
			return None;
		},
	};

	let inherent_data = match inherent_data_providers.create_inherent_data().await {
		Ok(d) => d,
		Err(e) => {
			warn!(target: LOG_TARGET, "Creating inherent data failed: {}", e);
			return None;
		},
	};

	let proposer = match env.init(&best_header).await {
		Ok(p) => p,
		Err(e) => {
			warn!(target: LOG_TARGET, "Creating proposer failed: {:?}", e);
			return None;
		},
	};

	let mut inherent_digest = Digest::default();
	inherent_digest.push(DigestItem::PreRuntime(POW_ENGINE_ID, rewards_preimage.to_vec()));

	let proposal = match proposer.propose(inherent_data, inherent_digest, build_time, None).await {
		Ok(p) => p,
		Err(e) => {
			warn!(target: LOG_TARGET, "Creating proposal failed: {}", e);
			return None;
		},
	};

	// Check if best_hash changed during building
	if client.info().best_hash != best_hash {
		info!(target: LOG_TARGET, "Best hash changed during block building, discarding proposal");
		return None;
	}

	Some(BlockTemplate {
		metadata: MiningMetadata {
			best_hash,
			pre_hash: proposal.block.header().hash(),
			rewards_preimage,
			difficulty,
		},
		proposal,
	})
}

/// Fetch the QPoW seal from the given digest, if present and valid.
fn fetch_seal<B: BlockT>(digest: Option<&DigestItem>, hash: B::Hash) -> Result<RawSeal, Error<B>> {
	match digest {
		Some(DigestItem::Seal(id, seal)) if *id == POW_ENGINE_ID => Ok(seal.clone()),
		Some(DigestItem::Seal(id, _)) => Err(Error::<B>::WrongEngine(*id)),
		_ => Err(Error::<B>::HeaderUnsealed(hash)),
	}
}

// Helper function to get difficulty via runtime API
pub fn qpow_get_difficulty<B, C>(client: &C, parent: B::Hash) -> Result<U512, Error<B>>
where
	B: BlockT<Hash = H256>,
	C: ProvideRuntimeApi<B>,
	C::Api: QPoWApi<B>,
{
	client
		.runtime_api()
		.get_difficulty(parent)
		.map_err(|_| Error::Runtime("Failed to fetch difficulty".into()))
}

#[cfg(test)]
mod tests {
	use super::*;
	use codec::Encode;
	use sp_consensus::BlockOrigin;
	use sp_runtime::{traits::BlakeTwo256, OpaqueExtrinsic};

	type TestHeader = qp_header::Header<u32, BlakeTwo256>;
	type TestBlock = sp_runtime::generic::Block<TestHeader, OpaqueExtrinsic>;

	fn sealed_header(digest: Digest) -> TestHeader {
		sealed_header_at(1, digest)
	}

	fn sealed_header_at(number: u32, digest: Digest) -> TestHeader {
		<TestHeader as HeaderT>::new(
			number,
			Default::default(),
			Default::default(),
			Default::default(),
			digest,
		)
	}

	/// The canonical QPoW digest: a 32-byte author preimage plus a 64-byte
	/// seal, which together encode to exactly `DIGEST_LOGS_SIZE` bytes.
	fn canonical_digest() -> Digest {
		Digest {
			logs: vec![
				DigestItem::PreRuntime(POW_ENGINE_ID, vec![1u8; 32]),
				DigestItem::Seal(POW_ENGINE_ID, vec![2u8; 64]),
			],
		}
	}

	/// Regression test for the remotely triggerable debug panic: the verifier
	/// must reject a header whose encoded digest overflows the commitment
	/// window with a clean error, *without* ever hashing it (`Header::hash()`
	/// silently truncates past the window, so hashing must not be relied on —
	/// and used to `debug_assert!` on exactly this input).
	#[test]
	fn verifier_rejects_oversized_digest_cleanly() {
		let mut digest = canonical_digest();
		// Push the encoded digest past the window while keeping a valid seal
		// last, so only the length check can be the thing that rejects it.
		digest.logs.insert(1, DigestItem::Other(vec![0u8; 64]));
		assert!(digest.encode().len() > qp_header::MAX_ENCODED_DIGEST_SIZE);

		let params = BlockImportParams::<TestBlock>::new(
			BlockOrigin::NetworkBroadcast,
			sealed_header(digest),
		);
		let result = futures::executor::block_on(extract_pow_seal::<TestBlock>(params));

		let err = result.err().expect("oversized digest must be rejected");
		assert!(
			err.contains("commitment window"),
			"expected the digest-window rejection, got: {err}"
		);
	}

	#[test]
	fn verifier_rejects_undersized_digest() {
		let digest = Digest { logs: vec![DigestItem::Seal(POW_ENGINE_ID, vec![2u8; 64])] };
		assert!(digest.encode().len() < qp_header::DIGEST_LOGS_SIZE);

		let params = BlockImportParams::<TestBlock>::new(
			BlockOrigin::NetworkBroadcast,
			sealed_header(digest),
		);
		let result = futures::executor::block_on(extract_pow_seal::<TestBlock>(params));
		let err = result.err().expect("undersized digest must be rejected");
		assert!(
			err.contains("commitment window"),
			"expected the digest-window rejection, got: {err}"
		);
	}

	/// Historical blocks minted before the runtime stopped depositing
	/// `RuntimeEnvironmentUpdated` on `set_code` encode to exactly one byte
	/// past the committed window and must stay importable.
	#[test]
	fn verifier_accepts_historical_environment_updated_digest() {
		let mut digest = canonical_digest();
		digest.logs.insert(1, DigestItem::RuntimeEnvironmentUpdated);
		assert_eq!(digest.encode().len(), qp_header::MAX_ENCODED_DIGEST_SIZE);

		let params = BlockImportParams::<TestBlock>::new(
			BlockOrigin::NetworkBroadcast,
			sealed_header(digest),
		);
		let result = futures::executor::block_on(extract_pow_seal::<TestBlock>(params))
			.expect("historical 111-byte sealed header must pass");

		assert_eq!(
			result.post_digests.last(),
			Some(&DigestItem::Seal(POW_ENGINE_ID, vec![2u8; 64])),
			"seal must be moved into post_digests"
		);
	}

	/// The 1-byte allowance is strictly historical: above the legacy cutoff
	/// every digest byte must be inside the hash-committed window, so the
	/// same 111-byte shape that imports below the cutoff is rejected.
	#[test]
	fn verifier_rejects_environment_updated_digest_above_legacy_cutoff() {
		let mut digest = canonical_digest();
		digest.logs.insert(1, DigestItem::RuntimeEnvironmentUpdated);
		assert_eq!(digest.encode().len(), qp_header::MAX_ENCODED_DIGEST_SIZE);

		let number = u32::try_from(qp_header::LEGACY_DIGEST_CUTOFF + 1).expect("cutoff fits u32");
		let params = BlockImportParams::<TestBlock>::new(
			BlockOrigin::NetworkBroadcast,
			sealed_header_at(number, digest),
		);
		let result = futures::executor::block_on(extract_pow_seal::<TestBlock>(params));

		let err = result.err().expect("111-byte digest above the cutoff must be rejected");
		assert!(
			err.contains("commitment window"),
			"expected the digest-window rejection, got: {err}"
		);
	}

	/// The compat allowance is exactly one byte: anything past it is rejected.
	#[test]
	fn verifier_rejects_digest_past_compat_allowance() {
		let mut digest = canonical_digest();
		digest.logs.insert(1, DigestItem::RuntimeEnvironmentUpdated);
		digest.logs.insert(1, DigestItem::RuntimeEnvironmentUpdated);
		assert_eq!(digest.encode().len(), qp_header::MAX_ENCODED_DIGEST_SIZE + 1);

		let params = BlockImportParams::<TestBlock>::new(
			BlockOrigin::NetworkBroadcast,
			sealed_header(digest),
		);
		let result = futures::executor::block_on(extract_pow_seal::<TestBlock>(params));

		let err = result.err().expect("digest past the allowance must be rejected");
		assert!(
			err.contains("commitment window"),
			"expected the digest-window rejection, got: {err}"
		);
	}

	/// The canonical digest fits the window exactly and must pass the length
	/// check, with the seal popped into `post_digests`.
	#[test]
	fn verifier_accepts_window_sized_digest_and_extracts_seal() {
		let digest = canonical_digest();
		assert_eq!(digest.encode().len(), qp_header::DIGEST_LOGS_SIZE);

		let params = BlockImportParams::<TestBlock>::new(
			BlockOrigin::NetworkBroadcast,
			sealed_header(digest),
		);
		let result = futures::executor::block_on(extract_pow_seal::<TestBlock>(params))
			.expect("window-sized sealed header must pass");

		assert_eq!(
			result.post_digests.last(),
			Some(&DigestItem::Seal(POW_ENGINE_ID, vec![2u8; 64])),
			"seal must be moved into post_digests"
		);
		assert!(
			!result.header.digest().logs.iter().any(|l| matches!(l, DigestItem::Seal(..))),
			"seal must be removed from the pre-seal header"
		);
	}

	// The mock macro references the block type as `Block` in a few of the
	// common trait impls it generates, so alias it here.
	type Block = TestBlock;

	/// Mock runtime API whose seal verdict is fixed at construction, so the
	/// verifier can be exercised without a real client or runtime.
	#[derive(Clone)]
	struct MockRuntimeApi {
		/// `None` makes the call fail, as it does on a node that cannot run the runtime.
		seal_valid: Option<bool>,
		runtime_calls: Arc<std::sync::atomic::AtomicUsize>,
		info: sp_blockchain::Info<Block>,
		headers: std::collections::HashMap<H256, TestHeader>,
		canonical: std::collections::HashMap<u32, H256>,
		header_query_error: bool,
	}

	impl MockRuntimeApi {
		fn new(seal_valid: Option<bool>) -> Self {
			let mut headers = std::collections::HashMap::new();
			let mut canonical = std::collections::HashMap::new();
			headers.insert(H256::zero(), sealed_header_at(0, Digest::default()));
			canonical.insert(0, H256::zero());
			Self {
				seal_valid,
				runtime_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
				info: sp_blockchain::Info {
					best_hash: H256::zero(),
					best_number: 0,
					genesis_hash: H256::zero(),
					finalized_hash: H256::zero(),
					finalized_number: 0,
					finalized_state: None,
					number_leaves: 1,
					block_gap: None,
				},
				headers,
				canonical,
				header_query_error: false,
			}
		}

		fn with_chain(best: u32, finalized: u32, seal_valid: Option<bool>) -> Self {
			let mut headers = std::collections::HashMap::new();
			let mut canonical = std::collections::HashMap::new();
			let mut parent_hash = H256::zero();
			let mut genesis_hash = H256::zero();

			for number in 0..=best {
				let header = <TestHeader as HeaderT>::new(
					number,
					Default::default(),
					Default::default(),
					parent_hash,
					canonical_digest(),
				);
				let hash = header.hash();
				if number == 0 {
					genesis_hash = hash;
				}
				headers.insert(hash, header);
				canonical.insert(number, hash);
				parent_hash = hash;
			}

			let best_hash = canonical[&best];
			let finalized_hash = canonical[&finalized];
			Self {
				seal_valid,
				runtime_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
				info: sp_blockchain::Info {
					best_hash,
					best_number: best,
					genesis_hash,
					finalized_hash,
					finalized_number: finalized,
					finalized_state: None,
					number_leaves: 1,
					block_gap: None,
				},
				headers,
				canonical,
				header_query_error: false,
			}
		}

		fn add_fork_block(&mut self, number: u32, parent_hash: H256, tag: u8) -> H256 {
			let header = <TestHeader as HeaderT>::new(
				number,
				H256::repeat_byte(tag),
				Default::default(),
				parent_hash,
				canonical_digest(),
			);
			let hash = header.hash();
			self.headers.insert(hash, header);
			hash
		}

		fn runtime_calls(&self) -> usize {
			self.runtime_calls.load(std::sync::atomic::Ordering::SeqCst)
		}
	}

	fn sealed_header_with_parent(number: u32, parent_hash: H256, digest: Digest) -> TestHeader {
		<TestHeader as HeaderT>::new(
			number,
			Default::default(),
			Default::default(),
			parent_hash,
			digest,
		)
	}

	sp_api::mock_impl_runtime_apis! {
		impl QPoWApi<Block> for MockRuntimeApi {
			fn get_max_reorg_depth() -> u32 { 0 }
			fn get_max_difficulty() -> U512 { U512::one() }
			fn get_difficulty() -> U512 { U512::one() }
			fn get_last_block_time() -> u64 { 0 }
			fn get_last_block_duration() -> u64 { 0 }
			fn get_chain_height() -> u32 { 0 }
			fn verify_nonce_on_import_block(&self, _block_hash: [u8; 32], _nonce: [u8; 64]) -> bool {
				self.seal_valid == Some(true)
			}
			fn verify_nonce_local_mining(&self, _block_hash: [u8; 32], _nonce: [u8; 64]) -> bool {
				self.seal_valid == Some(true)
			}
			#[advanced]
			fn verify_and_get_achieved_difficulty(
				&self,
				_at: <Block as BlockT>::Hash,
				_block_hash: [u8; 32],
				_nonce: [u8; 64],
			) -> Result<(bool, U512), sp_api::ApiError> {
				self.runtime_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
				self.seal_valid
					.map(|valid| (valid, U512::one()))
					.ok_or_else(|| sp_api::ApiError::UnknownBlock("no state".into()))
			}
		}

		impl BlockBuilderApi<Block> for MockRuntimeApi {
			fn apply_extrinsic(
				_extrinsic: <Block as BlockT>::Extrinsic,
			) -> sp_runtime::ApplyExtrinsicResult {
				Ok(Ok(()))
			}

			fn finalize_block() -> <Block as BlockT>::Header {
				sealed_header(Digest::default())
			}

			fn inherent_extrinsics(
				_inherent: sp_inherents::InherentData,
			) -> Vec<<Block as BlockT>::Extrinsic> {
				Vec::new()
			}

			fn check_inherents(
				_block: <Block as BlockT>::LazyBlock,
				_data: sp_inherents::InherentData,
			) -> sp_inherents::CheckInherentsResult {
				sp_inherents::CheckInherentsResult::new()
			}
		}
	}

	impl BlockOf for MockRuntimeApi {
		type Type = Block;
	}

	impl AuxStore for MockRuntimeApi {
		fn insert_aux<
			'a,
			'b: 'a,
			'c: 'a,
			I: IntoIterator<Item = &'a (&'c [u8], &'c [u8])>,
			D: IntoIterator<Item = &'a &'b [u8]>,
		>(
			&self,
			_insert: I,
			_delete: D,
		) -> sp_blockchain::Result<()> {
			Ok(())
		}

		fn get_aux(&self, _key: &[u8]) -> sp_blockchain::Result<Option<Vec<u8>>> {
			Ok(None)
		}
	}

	impl BlockBackend<Block> for MockRuntimeApi {
		fn block_body(
			&self,
			_hash: H256,
		) -> sp_blockchain::Result<Option<Vec<<Block as BlockT>::Extrinsic>>> {
			Ok(None)
		}

		fn block_indexed_body(&self, _hash: H256) -> sp_blockchain::Result<Option<Vec<Vec<u8>>>> {
			Ok(None)
		}

		fn block(
			&self,
			_hash: H256,
		) -> sp_blockchain::Result<Option<sp_runtime::generic::SignedBlock<Block>>> {
			Ok(None)
		}

		fn block_status(&self, hash: H256) -> sp_blockchain::Result<sp_consensus::BlockStatus> {
			Ok(if self.headers.contains_key(&hash) {
				sp_consensus::BlockStatus::InChainWithState
			} else {
				sp_consensus::BlockStatus::Unknown
			})
		}

		fn justifications(
			&self,
			_hash: H256,
		) -> sp_blockchain::Result<Option<sp_runtime::Justifications>> {
			Ok(None)
		}

		fn block_hash(&self, number: u32) -> sp_blockchain::Result<Option<H256>> {
			Ok(self.canonical.get(&number).copied())
		}

		fn indexed_transaction(&self, _hash: H256) -> sp_blockchain::Result<Option<Vec<u8>>> {
			Ok(None)
		}

		fn requires_full_sync(&self) -> bool {
			false
		}
	}

	impl sc_client_api::Finalizer<Block, sc_client_db::Backend<Block>> for MockRuntimeApi {
		fn apply_finality(
			&self,
			_operation: &mut sc_client_api::backend::ClientImportOperation<
				Block,
				sc_client_db::Backend<Block>,
			>,
			_block: H256,
			_justification: Option<sp_runtime::Justification>,
			_notify: bool,
		) -> sp_blockchain::Result<()> {
			Ok(())
		}

		fn finalize_block(
			&self,
			_block: H256,
			_justification: Option<sp_runtime::Justification>,
			_notify: bool,
		) -> sp_blockchain::Result<()> {
			Ok(())
		}
	}

	struct NoopBlockImport;

	#[async_trait::async_trait]
	impl BlockImport<Block> for NoopBlockImport {
		type Error = ConsensusError;

		async fn check_block(
			&self,
			_block: BlockCheckParams<Block>,
		) -> Result<ImportResult, Self::Error> {
			Ok(ImportResult::imported(false))
		}

		async fn import_block(
			&self,
			_block: BlockImportParams<Block>,
		) -> Result<ImportResult, Self::Error> {
			Ok(ImportResult::imported(false))
		}
	}

	struct CountingInherentProviders(Arc<std::sync::atomic::AtomicUsize>);

	#[async_trait::async_trait]
	impl CreateInherentDataProviders<Block, ()> for CountingInherentProviders {
		type InherentDataProviders = sp_timestamp::InherentDataProvider;

		async fn create_inherent_data_providers(
			&self,
			_parent: H256,
			_extra_args: (),
		) -> Result<Self::InherentDataProviders, Box<dyn std::error::Error + Send + Sync>> {
			self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
			Ok(sp_timestamp::InherentDataProvider::new(sp_timestamp::Timestamp::new(1_000_000)))
		}
	}

	fn test_block_import(
		client: Arc<MockRuntimeApi>,
		inherent_calls: Arc<std::sync::atomic::AtomicUsize>,
	) -> PowBlockImport<
		Block,
		NoopBlockImport,
		MockRuntimeApi,
		CountingInherentProviders,
		sc_client_db::Backend<Block>,
		100,
	> {
		PowBlockImport::new(
			NoopBlockImport,
			client,
			0,
			CountingInherentProviders(inherent_calls),
			false,
		)
	}

	// The mock implements the API traits on the value itself; wire up
	// `ProvideRuntimeApi` so it can stand in for a client.
	impl ProvideRuntimeApi<Block> for MockRuntimeApi {
		type Api = Self;

		fn runtime_api(&self) -> sp_api::ApiRef<'_, Self::Api> {
			self.clone().into()
		}
	}

	impl HeaderBackend<Block> for MockRuntimeApi {
		fn header(&self, hash: H256) -> sp_blockchain::Result<Option<TestHeader>> {
			if self.header_query_error {
				return Err(sp_blockchain::Error::Backend("header read failed".into()));
			}
			Ok(self.headers.get(&hash).cloned())
		}

		fn info(&self) -> sp_blockchain::Info<Block> {
			self.info.clone()
		}

		fn status(&self, hash: H256) -> sp_blockchain::Result<sp_blockchain::BlockStatus> {
			if self.header_query_error {
				return Err(sp_blockchain::Error::Backend("status read failed".into()));
			}
			Ok(if self.headers.contains_key(&hash) {
				sp_blockchain::BlockStatus::InChain
			} else {
				sp_blockchain::BlockStatus::Unknown
			})
		}

		fn number(&self, hash: H256) -> sp_blockchain::Result<Option<u32>> {
			if self.header_query_error {
				return Err(sp_blockchain::Error::Backend("number read failed".into()));
			}
			Ok(self.headers.get(&hash).map(|header| *header.number()))
		}

		fn hash(&self, number: u32) -> sp_blockchain::Result<Option<H256>> {
			if self.header_query_error {
				return Err(sp_blockchain::Error::Backend("hash read failed".into()));
			}
			Ok(self.canonical.get(&number).copied())
		}
	}

	impl sp_blockchain::HeaderMetadata<Block> for MockRuntimeApi {
		type Error = sp_blockchain::Error;

		fn header_metadata(
			&self,
			hash: H256,
		) -> sp_blockchain::Result<sp_blockchain::CachedHeaderMetadata<Block>> {
			if self.header_query_error {
				return Err(sp_blockchain::Error::Backend("metadata read failed".into()));
			}
			self.headers
				.get(&hash)
				.map(sp_blockchain::CachedHeaderMetadata::from)
				.ok_or_else(|| sp_blockchain::Error::UnknownBlock(format!("{hash:?}")))
		}

		fn insert_header_metadata(
			&self,
			_hash: H256,
			_header_metadata: sp_blockchain::CachedHeaderMetadata<Block>,
		) {
		}

		fn remove_header_metadata(&self, _hash: H256) {}
	}

	fn verify_canonical(
		seal_valid: Option<bool>,
		local_wasm_overrides: bool,
	) -> Result<BlockImportParams<TestBlock>, String> {
		let params = BlockImportParams::<TestBlock>::new(
			BlockOrigin::NetworkBroadcast,
			sealed_header(canonical_digest()),
		);
		let verifier =
			PowVerifier::new(Arc::new(MockRuntimeApi::new(seal_valid)), local_wasm_overrides);
		futures::executor::block_on(verifier.verify(params))
	}

	/// The core regression test for report 88219: a block whose proof-of-work
	/// does not verify must be rejected *by the verifier*, so the failure
	/// surfaces as `VerificationFailed` and the peer can be penalised.
	#[test]
	fn verifier_rejects_invalid_pow() {
		let err = verify_canonical(Some(false), false)
			.err()
			.expect("invalid PoW must be rejected");
		assert!(err.contains("invalid seal"), "expected the seal rejection, got: {err}");
	}

	/// A block with valid proof-of-work passes the verifier, with the seal
	/// moved into `post_digests` for `import_block`.
	#[test]
	fn verifier_accepts_valid_pow() {
		let result = verify_canonical(Some(true), false).expect("valid PoW must pass the verifier");
		assert_eq!(
			result.post_digests.last(),
			Some(&DigestItem::Seal(POW_ENGINE_ID, vec![2u8; 64])),
			"seal must be moved into post_digests"
		);
	}

	/// A failed runtime call is a failure of this node. Rejecting the block here would
	/// disconnect the peer that sent it, so the verifier leaves the block to `import_block`,
	/// which repeats the call.
	#[test]
	fn verifier_passes_the_block_on_when_the_runtime_call_fails() {
		let result =
			verify_canonical(None, false).expect("a failed call must not reject the block");
		assert_eq!(
			result.post_digests.last(),
			Some(&DigestItem::Seal(POW_ENGINE_ID, vec![2u8; 64]))
		);
	}

	/// The on-chain runtime may accept a seal that a local override refuses. Rejecting the
	/// block here would disconnect the peer that sent it, so the verifier leaves the block to
	/// `import_block`, which fails the import without a penalty.
	#[test]
	fn verifier_passes_the_block_on_when_a_possible_local_override_refuses_the_seal() {
		let result = verify_canonical(Some(false), true)
			.expect("a seal refused under a local override must not reject the block");
		assert_eq!(
			result.post_digests.last(),
			Some(&DigestItem::Seal(POW_ENGINE_ID, vec![2u8; 64]))
		);
	}

	/// A seal that is not exactly 64 bytes is rejected before the runtime call,
	/// so a malformed seal cannot reach proof-of-work verification.
	#[test]
	fn verifier_rejects_wrong_length_seal() {
		// Window-sized encoding so the digest-shape check cannot be the
		// rejection: a 64-byte preimage + 32-byte seal fills the 110-byte
		// window, then the seal-length check must fire.
		let digest = Digest {
			logs: vec![
				DigestItem::PreRuntime(POW_ENGINE_ID, vec![1u8; 64]),
				DigestItem::Seal(POW_ENGINE_ID, vec![2u8; 32]),
			],
		};
		assert_eq!(digest.encode().len(), qp_header::DIGEST_LOGS_SIZE);
		let params = BlockImportParams::<TestBlock>::new(
			BlockOrigin::NetworkBroadcast,
			sealed_header(digest),
		);
		let verifier = PowVerifier::new(Arc::new(MockRuntimeApi::new(Some(true))), false);
		let err = futures::executor::block_on(verifier.verify(params))
			.err()
			.expect("a wrong-length seal must be rejected");
		assert!(err.contains("64 bytes"), "expected the length rejection, got: {err}");
	}

	#[test]
	fn verifier_leaves_old_finalized_parent_to_import_without_calling_runtime() {
		let client = Arc::new(MockRuntimeApi::with_chain(10, 5, Some(true)));
		let old_parent = client.canonical[&2];
		let header = <TestHeader as HeaderT>::new(
			3,
			H256::repeat_byte(7),
			Default::default(),
			old_parent,
			canonical_digest(),
		);
		let params = BlockImportParams::<TestBlock>::new(BlockOrigin::NetworkBroadcast, header);
		let verifier = PowVerifier::new(Arc::clone(&client), false);

		futures::executor::block_on(verifier.verify(params))
			.expect("finality-race parent must be left to import without disconnecting the peer");
		assert_eq!(client.runtime_calls(), 0);
	}

	#[test]
	fn verifier_rejects_forged_height_on_finalized_parent_without_calling_runtime() {
		let client = Arc::new(MockRuntimeApi::with_chain(10, 5, Some(true)));
		let old_parent = client.canonical[&2];
		let params = BlockImportParams::<TestBlock>::new(
			BlockOrigin::NetworkBroadcast,
			sealed_header_with_parent(11, old_parent, canonical_digest()),
		);
		let verifier = PowVerifier::new(Arc::clone(&client), false);

		let err = futures::executor::block_on(verifier.verify(params))
			.err()
			.expect("block whose number skips past parent must be rejected");
		assert!(err.contains("follow its parent"), "unexpected error: {err}");
		assert_eq!(client.runtime_calls(), 0);
	}

	#[test]
	fn verifier_leaves_non_finalized_sibling_and_dead_fork_to_import_without_calling_runtime() {
		let mut mock = MockRuntimeApi::with_chain(10, 5, Some(true));
		let pre_finalized = mock.canonical[&4];
		let sibling = mock.add_fork_block(5, pre_finalized, 1);
		let dead_fork = mock.add_fork_block(6, sibling, 2);
		let client = Arc::new(mock);
		let verifier = PowVerifier::new(Arc::clone(&client), false);

		for (number, parent) in [(6, sibling), (7, dead_fork)] {
			let params = BlockImportParams::<TestBlock>::new(
				BlockOrigin::NetworkBroadcast,
				sealed_header_with_parent(number, parent, canonical_digest()),
			);
			futures::executor::block_on(verifier.verify(params))
				.expect("non-finalized fork must be left to import without disconnecting the peer");
		}
		assert_eq!(client.runtime_calls(), 0);
	}

	#[test]
	fn verifier_accepts_finalized_canonical_and_live_fork_parents() {
		let mut mock = MockRuntimeApi::with_chain(10, 5, Some(true));
		let finalized = mock.canonical[&5];
		let canonical_above = mock.canonical[&8];
		let best = mock.canonical[&10];
		let live_fork = mock.add_fork_block(9, canonical_above, 3);
		let client = Arc::new(mock);
		let verifier = PowVerifier::new(Arc::clone(&client), false);

		for (number, parent) in [(6, finalized), (9, canonical_above), (11, best), (10, live_fork)]
		{
			let header = <TestHeader as HeaderT>::new(
				number,
				H256::repeat_byte(9),
				Default::default(),
				parent,
				canonical_digest(),
			);
			let params = BlockImportParams::<TestBlock>::new(BlockOrigin::NetworkBroadcast, header);
			futures::executor::block_on(verifier.verify(params))
				.expect("block extending finalized chain must pass");
		}
		assert_eq!(client.runtime_calls(), 4);
	}

	#[test]
	fn verifier_allows_gap_block_below_finality() {
		let mut mock = MockRuntimeApi::with_chain(10, 10, Some(true));
		mock.info.block_gap = Some(sp_blockchain::BlockGap {
			start: 3,
			end: 9,
			gap_type: sp_blockchain::BlockGapType::MissingHeaderAndBody,
		});
		let parent = mock.canonical[&2];
		let client = Arc::new(mock);
		let verifier = PowVerifier::new(Arc::clone(&client), false);

		let header = <TestHeader as HeaderT>::new(
			3,
			H256::repeat_byte(4),
			Default::default(),
			parent,
			canonical_digest(),
		);
		let params = BlockImportParams::<TestBlock>::new(BlockOrigin::NetworkInitialSync, header);
		futures::executor::block_on(verifier.verify(params))
			.expect("gap-sync block must be allowed");
		assert_eq!(client.runtime_calls(), 1);
	}

	#[test]
	fn verifier_skips_runtime_call_when_block_already_in_chain() {
		let client = Arc::new(MockRuntimeApi::with_chain(10, 5, Some(true)));
		let existing_header = client.headers[&client.canonical[&3]].clone();
		let params =
			BlockImportParams::<TestBlock>::new(BlockOrigin::NetworkBroadcast, existing_header);
		let verifier = PowVerifier::new(Arc::clone(&client), false);

		futures::executor::block_on(verifier.verify(params))
			.expect("already-imported block must not be rejected as bad");
		assert_eq!(client.runtime_calls(), 0);
	}

	#[test]
	fn verifier_leaves_header_query_failure_to_import_without_calling_runtime() {
		let mut mock = MockRuntimeApi::with_chain(10, 5, Some(true));
		let old_parent = mock.canonical[&2];
		mock.header_query_error = true;
		let client = Arc::new(mock);
		let verifier = PowVerifier::new(Arc::clone(&client), false);

		let params = BlockImportParams::<TestBlock>::new(
			BlockOrigin::NetworkBroadcast,
			sealed_header_with_parent(3, old_parent, canonical_digest()),
		);
		futures::executor::block_on(verifier.verify(params))
			.expect("local header lookup error must not disconnect the peer");
		assert_eq!(client.runtime_calls(), 0);
	}

	#[test]
	fn parent_error_peer_blame_semantics() {
		assert!(!reported_as_invalid_block(Error::NotInFinalizedChain));
		assert!(reported_as_invalid_block(Error::ParentNumberMismatch));
	}

	#[test]
	fn import_block_rejects_unextendable_parent_without_calling_runtime_or_banning() {
		let client = Arc::new(MockRuntimeApi::with_chain(10, 5, Some(true)));
		let inherent_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
		let block_import = test_block_import(Arc::clone(&client), Arc::clone(&inherent_calls));
		let old_parent = client.canonical[&2];
		let header = <TestHeader as HeaderT>::new(
			3,
			H256::repeat_byte(8),
			Default::default(),
			old_parent,
			canonical_digest(),
		);
		let mut params = BlockImportParams::<TestBlock>::new(BlockOrigin::NetworkBroadcast, header);
		params.body = Some(Vec::new());
		let params = futures::executor::block_on(extract_pow_seal::<TestBlock>(params)).unwrap();

		let err = futures::executor::block_on(block_import.import_block(params))
			.err()
			.expect("block on old finalized parent must be rejected");
		assert!(!is_invalid_block(&err), "finality race must not ban peer: {err:?}");
		assert!(err.to_string().contains("finalized chain"), "unexpected error: {err}");
		assert_eq!(client.runtime_calls(), 0);
		assert_eq!(inherent_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
	}

	#[test]
	fn import_block_rejects_forged_parent_number_as_invalid_block_without_calling_runtime() {
		let client = Arc::new(MockRuntimeApi::with_chain(10, 5, Some(true)));
		let inherent_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
		let block_import = test_block_import(Arc::clone(&client), Arc::clone(&inherent_calls));
		let old_parent = client.canonical[&2];
		let mut params = BlockImportParams::<TestBlock>::new(
			BlockOrigin::NetworkBroadcast,
			sealed_header_with_parent(11, old_parent, canonical_digest()),
		);
		params.body = Some(Vec::new());
		let params = futures::executor::block_on(extract_pow_seal::<TestBlock>(params)).unwrap();

		let err = futures::executor::block_on(block_import.import_block(params))
			.err()
			.expect("block with mismatched parent number must be rejected");
		assert!(is_invalid_block(&err), "forged height must be reported as invalid: {err:?}");
		assert_eq!(client.runtime_calls(), 0);
		assert_eq!(inherent_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
	}

	#[test]
	fn import_block_rejects_invalid_seal_before_creating_inherents() {
		let client = Arc::new(MockRuntimeApi::with_chain(10, 5, Some(false)));
		let inherent_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
		let block_import = test_block_import(Arc::clone(&client), Arc::clone(&inherent_calls));
		let best = client.canonical[&10];
		let mut params = BlockImportParams::<TestBlock>::new(
			BlockOrigin::NetworkBroadcast,
			sealed_header_with_parent(11, best, canonical_digest()),
		);
		params.body = Some(Vec::new());
		let params = futures::executor::block_on(extract_pow_seal::<TestBlock>(params)).unwrap();

		let err = futures::executor::block_on(block_import.import_block(params))
			.err()
			.expect("invalid seal must be rejected");
		assert!(is_invalid_block(&err), "invalid seal must be reported as invalid: {err:?}");
		assert_eq!(client.runtime_calls(), 1);
		assert_eq!(inherent_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
	}

	#[test]
	fn import_block_skips_already_imported_block_unless_import_existing() {
		let client = Arc::new(MockRuntimeApi::with_chain(10, 5, Some(false)));
		let inherent_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
		let block_import = test_block_import(Arc::clone(&client), Arc::clone(&inherent_calls));
		let existing_header = client.headers[&client.canonical[&3]].clone();

		let mut params = BlockImportParams::<TestBlock>::new(
			BlockOrigin::NetworkBroadcast,
			existing_header.clone(),
		);
		params.body = Some(Vec::new());
		let params = futures::executor::block_on(extract_pow_seal::<TestBlock>(params)).unwrap();
		let res = futures::executor::block_on(block_import.import_block(params)).unwrap();
		assert!(matches!(res, ImportResult::AlreadyInChain));
		assert_eq!(client.runtime_calls(), 0);
		assert_eq!(inherent_calls.load(std::sync::atomic::Ordering::SeqCst), 0);

		let mut params =
			BlockImportParams::<TestBlock>::new(BlockOrigin::NetworkBroadcast, existing_header);
		params.import_existing = true;
		params.body = Some(Vec::new());
		let params = futures::executor::block_on(extract_pow_seal::<TestBlock>(params)).unwrap();
		let err = futures::executor::block_on(block_import.import_block(params))
			.err()
			.expect("import_existing must proceed past already-in-chain short circuit");
		assert!(is_invalid_block(&err));
		assert_eq!(client.runtime_calls(), 1);
		assert_eq!(inherent_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
	}

	fn is_invalid_block(error: &ConsensusError) -> bool {
		matches!(error, ConsensusError::Other(inner) if inner.is::<InvalidBlock>())
	}

	fn is_future_block(error: &ConsensusError) -> bool {
		matches!(error, ConsensusError::Other(inner) if inner.is::<FutureBlock>())
	}

	fn reported_as_invalid_block(error: Error<TestBlock>) -> bool {
		is_invalid_block(&error.into())
	}

	/// `import_block` checks inherents after the verifier has passed the block, so the
	/// failure reaches sync as an import error. It must name the block as the cause, or sync
	/// restarts with the sender still connected.
	#[test]
	fn failed_inherent_check_is_reported_as_an_invalid_block() {
		assert!(reported_as_invalid_block(Error::CheckInherents(
			sp_inherents::Error::FatalErrorReported
		)));
		assert!(reported_as_invalid_block(Error::InvalidSeal));
	}

	/// The on-chain runtime may accept a block that a local override rejects.
	#[test]
	fn rejection_by_a_runtime_that_may_be_a_local_override_is_not_an_invalid_block() {
		let too_early = || {
			Error::<TestBlock>::CheckInherents(sp_inherents::Error::Application(Box::new(
				sp_timestamp::InherentError::TooEarly,
			)))
		};
		assert!(is_invalid_block(&runtime_verdict(too_early(), false)));
		assert!(!is_invalid_block(&runtime_verdict(too_early(), true)));
		assert!(!is_invalid_block(&runtime_verdict(Error::<TestBlock>::InvalidSeal, true)));
	}

	/// What `check_inherents` returns for a timestamp the runtime refused. The error goes
	/// through the timestamp provider the node uses, as it does in `check_inherents`.
	fn refused_timestamp(error: sp_timestamp::InherentError) -> ConsensusError {
		let clock =
			sp_timestamp::InherentDataProvider::new(sp_timestamp::Timestamp::new(1_000_000));
		let handled = futures::executor::block_on(
			clock.try_handle_error(&sp_timestamp::INHERENT_IDENTIFIER, &error.encode()),
		)
		.expect("the timestamp provider handles its own identifier")
		.expect_err("the provider reports every timestamp error");
		refused_inherent_error::<TestBlock>(handled).into()
	}

	/// The same block passes once the local clock catches up, so the sender is not blamed.
	#[test]
	fn timestamp_ahead_of_the_local_clock_is_reported_as_a_future_block() {
		let error = refused_timestamp(sp_timestamp::InherentError::TooFarInFuture);
		assert!(is_future_block(&error));
		assert!(!is_invalid_block(&error));
	}

	/// The minimum gap to the parent's timestamp does not depend on the local clock.
	#[test]
	fn timestamp_too_close_to_the_parent_is_reported_as_an_invalid_block() {
		let error = refused_timestamp(sp_timestamp::InherentError::TooEarly);
		assert!(is_invalid_block(&error));
		assert!(!is_future_block(&error));
	}

	/// The shape the runtime API returns for a failed call: `call_api_at` hands the client
	/// error over as `ApiError::Application`.
	fn failed_call(error: sc_executor::error::Error) -> sp_api::ApiError {
		sp_api::ApiError::from(sp_blockchain::Error::Execution(Box::new(error)))
	}

	#[test]
	fn runtime_panic_during_inherent_check_is_reported_as_an_invalid_block() {
		let panic = sc_executor::error::Error::AbortedDueToPanic(
			sc_executor::error::MessageWithBacktrace {
				message: "check_extrinsics(): Unable to decode extrinsic".into(),
				backtrace: None,
			},
		);
		assert!(reported_as_invalid_block(inherent_check_call_error(failed_call(panic))));
	}

	#[test]
	fn local_failure_during_inherent_check_is_not_reported_as_an_invalid_block() {
		let instantiation =
			sc_executor::error::Error::RuntimeConstruction(sc_executor::error::WasmError::Other(
				"failed to instantiate a new WASM module instance".into(),
			));
		assert!(!reported_as_invalid_block(inherent_check_call_error(failed_call(instantiation))));
		let missing_code = sp_blockchain::Error::RuntimeCode("failed to read :code");
		assert!(!reported_as_invalid_block(inherent_check_call_error(missing_code.into())));
		assert!(!reported_as_invalid_block(inherent_check_call_error(
			sp_api::ApiError::UnknownBlock("pruned".into())
		)));
	}

	#[test]
	fn local_failure_is_not_reported_as_an_invalid_block() {
		assert!(!reported_as_invalid_block(Error::Client(sp_blockchain::Error::Backend(
			"read failed".into()
		))));
		assert!(!reported_as_invalid_block(Error::CreateInherents(
			sp_inherents::Error::FatalErrorReported
		)));
		assert!(!reported_as_invalid_block(Error::Runtime("runtime API call failed".into())));
	}

	/// The runtime refused an inherent this node has no provider for, which happens when the
	/// node is older than the runtime. The node cannot tell what was refused or why.
	#[test]
	fn inherent_error_the_node_cannot_read_is_not_reported_as_an_invalid_block() {
		assert!(!reported_as_invalid_block(Error::CheckInherentsUnknownError(*b"newinhr0")));
	}
}
