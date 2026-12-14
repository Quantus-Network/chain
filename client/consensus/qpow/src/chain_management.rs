use codec::{Decode, Encode};
use primitive_types::{H256, U512};
use sc_client_api::{AuxStore, Finalizer};
use sp_api::ProvideRuntimeApi;
use sp_blockchain::{Backend as _, HeaderBackend, HeaderMetadata};
use sp_consensus::Error as ConsensusError;
use sp_consensus_qpow::QPoWApi;
use sp_runtime::traits::{AtLeast32BitUnsigned, Block as BlockT, Header, NumberFor, One, Zero};
use std::{
	collections::{BTreeMap, HashSet},
	fmt,
	time::{Duration, SystemTime, UNIX_EPOCH},
};

const ACHIEVED_WORK_PREFIX: &[u8] = b"QPow:AchievedWork:";

/// How long a block must have been canonical in this node's own view before it
/// may be finalized. Finalization is irreversible — once a block is final the
/// long-range-attack check rejects any chain that forks below it — so a node
/// must not commit to a block that only just became canonical. While a node is
/// catching up it downloads height ranges from whichever peer answers first, so
/// a minority of peers can briefly make their own branch the local best at the
/// heights just above a fork; this delay gives the heavier chain for those same
/// heights time to arrive and win fork choice before anything is committed. In
/// steady state the block `max_reorg_depth` behind the tip is already far older
/// than this (about 20 minutes at a 12 s target), so finalization is unaffected.
/// During catch-up finality trails the tip by this much instead of stopping. It
/// does not protect a fully eclipsed node, whose entire view is
/// attacker-controlled, and nothing at this layer can.
pub const MIN_FINALIZATION_AGE: Duration = Duration::from_secs(300);

/// While finality trails the tip, how long each step of it waits for the next.
/// Finalizing a block walks every unfinalized block to find displaced leaves (and
/// the client does so twice), so while finality trails the tip by minutes of
/// fast catch-up imports, advancing it after every import would cost a walk of
/// that whole lag per import and throttle sync. Advancing in steps bounds the
/// walks to one per step; each step finalizes everything that has aged since the
/// last. Once the target itself has aged, finality is at most a block or so
/// behind and advances on every import as before.
pub const TRAILING_FINALIZATION_STEP: Duration = Duration::from_secs(30);

fn achieved_work_key<H: AsRef<[u8]>>(block_hash: H) -> Vec<u8> {
	[ACHIEVED_WORK_PREFIX, block_hash.as_ref()].concat()
}

pub(crate) fn now_millis() -> u64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.map(|d| d.as_millis() as u64)
		.unwrap_or(0)
}

/// When each unfinalized canonical height entered the canonical chain, by this
/// node's wall clock. A height with no entry became canonical before this
/// process started and counts from then. Held in memory only: after a restart
/// every unfinalized block is treated as canonical since start-up, so finality
/// pauses once for [`MIN_FINALIZATION_AGE`], which is the safe direction and
/// well within the steady-state finality lag.
pub struct CanonicalSince<N> {
	started_millis: u64,
	since_millis: BTreeMap<N, u64>,
}

impl<N: AtLeast32BitUnsigned + Copy> CanonicalSince<N> {
	pub fn new(started_millis: u64) -> Self {
		Self { started_millis, since_millis: BTreeMap::new() }
	}

	/// Record that heights `first..=last` became canonical at `now_millis`,
	/// replacing whatever was canonical there before, so a branch that is
	/// retracted and later enacted again gets the full window afresh. Lower
	/// heights recorded later than `now_millis`, left by a clock that has since
	/// stepped back, are lowered to it: they have been canonical at least as
	/// long as the heights above them.
	pub fn enacted(&mut self, first: N, last: N, now_millis: u64) {
		self.started_millis = self.started_millis.min(now_millis);
		for (_, since) in self.since_millis.range_mut(..first).rev() {
			if *since <= now_millis {
				break;
			}
			*since = now_millis;
		}
		let mut height = first;
		while height <= last {
			self.since_millis.insert(height, now_millis);
			height += One::one();
		}
	}

	/// The newest height in `(finalized, target]` such that it and every height
	/// below it have been canonical for [`MIN_FINALIZATION_AGE`] at `now_millis`.
	///
	/// While `target` itself is too young, finality is trailing the tip and
	/// advances in steps: nothing is returned until the oldest unfinalized height
	/// has been old enough for [`TRAILING_FINALIZATION_STEP`] as well. Each step
	/// then takes every height that has aged in the meantime.
	pub fn newest_old_enough_to_finalize(
		&self,
		finalized: N,
		target: N,
		now_millis: u64,
	) -> Option<N> {
		let min_age = MIN_FINALIZATION_AGE.as_millis() as u64;
		let age = |height: N| {
			let since = self.since_millis.get(&height).copied().unwrap_or(self.started_millis);
			now_millis.saturating_sub(since)
		};
		let first = finalized + One::one();
		let trailing = age(target) < min_age;
		if trailing && age(first) < min_age + TRAILING_FINALIZATION_STEP.as_millis() as u64 {
			return None;
		}
		let mut newest = None;
		let mut height = first;
		while height <= target && age(height) >= min_age {
			newest = Some(height);
			height += One::one();
		}
		newest
	}

	/// Forget heights at or below `finalized`.
	pub fn finalized(&mut self, finalized: N) {
		self.since_millis = self.since_millis.split_off(&(finalized + One::one()));
	}
}

#[derive(Debug)]
pub enum ChainManagementError {
	ChainLookup(String),
	FinalizationFailed(String),
	RuntimeApiError(String),
}

impl fmt::Display for ChainManagementError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::ChainLookup(msg) => write!(f, "Chain lookup error: {}", msg),
			Self::FinalizationFailed(msg) => write!(f, "Finalization failed: {}", msg),
			Self::RuntimeApiError(msg) => write!(f, "Runtime API error: {}", msg),
		}
	}
}

impl std::error::Error for ChainManagementError {}

impl From<ChainManagementError> for ConsensusError {
	fn from(err: ChainManagementError) -> Self {
		match err {
			ChainManagementError::ChainLookup(msg) => ConsensusError::ChainLookup(msg),
			other => ConsensusError::Other(Box::new(other)),
		}
	}
}

/// Store cumulative achieved work for a block in auxiliary storage.
/// This is used for chain selection based on achieved difficulty.
pub fn store_cumulative_achieved_work<B: BlockT, C: AuxStore>(
	client: &C,
	block_hash: B::Hash,
	cumulative_work: U512,
) -> Result<(), sp_blockchain::Error> {
	let key = achieved_work_key(block_hash);
	client.insert_aux(&[(&key[..], &cumulative_work.encode()[..])], &[])?;
	log::debug!(
		target: "qpow",
		"Stored cumulative achieved work {} for block {:?}",
		cumulative_work,
		block_hash
	);
	Ok(())
}

/// Get cumulative achieved work for a block from auxiliary storage.
/// Returns U512::zero() if not found (e.g., for genesis block before initialization).
pub fn get_cumulative_achieved_work<B: BlockT, C: AuxStore>(
	client: &C,
	block_hash: B::Hash,
) -> Result<U512, sp_blockchain::Error> {
	let key = achieved_work_key(block_hash);
	match client.get_aux(&key)? {
		Some(bytes) => {
			let work = U512::decode(&mut &bytes[..]).map_err(|e| {
				sp_blockchain::Error::Backend(format!(
					"Failed to decode cumulative work for {:?}: {:?}",
					block_hash, e
				))
			})?;
			Ok(work)
		},
		None => {
			log::trace!(
				target: "qpow",
				"No cumulative achieved work found for block {:?}, returning zero",
				block_hash
			);
			Ok(U512::zero())
		},
	}
}

/// Delete cumulative achieved work for a block from auxiliary storage.
/// Used to clean up entries for finalized blocks that no longer need fork choice data.
pub fn delete_cumulative_achieved_work<B: BlockT, C: AuxStore>(
	client: &C,
	block_hash: B::Hash,
) -> Result<(), sp_blockchain::Error> {
	let key = achieved_work_key(block_hash);
	client.insert_aux(&[], &[&key[..]])?;
	log::trace!(
		target: "qpow",
		"Deleted cumulative achieved work for block {:?}",
		block_hash
	);
	Ok(())
}

/// Every block strictly above `number` that is an ancestor-or-self of one of
/// `leaves`, across all branches.
///
/// Any metadata lookup failure is returned: silently skipping a leaf would leave
/// its achieved-work entries behind after the backend removes the blocks.
fn blocks_above<B, M>(
	metadata: &M,
	leaves: impl IntoIterator<Item = B::Hash>,
	number: NumberFor<B>,
) -> Result<Vec<B::Hash>, sp_blockchain::Error>
where
	B: BlockT,
	M: HeaderMetadata<B, Error = sp_blockchain::Error>,
{
	let mut seen = HashSet::new();
	let mut out = Vec::new();
	for leaf in leaves {
		let mut hash = leaf;
		loop {
			let meta = metadata.header_metadata(hash)?;
			if meta.number <= number || !seen.insert(hash) {
				break;
			}
			out.push(hash);
			hash = meta.parent;
		}
	}
	Ok(out)
}

/// Revert up to `blocks` non-finalized blocks and drop the cumulative achieved
/// work of every block the backend actually removed.
///
/// `sc_client_db::Backend::revert` starts from the highest leaf on any branch,
/// may stop early (e.g. once it reaches state it can no longer roll back), and
/// afterwards prunes only the leaf blocks above where it stopped, leaving
/// orphaned fork ancestors in the database. The set of removed blocks is
/// therefore only known after the fact, so the candidates (everything above the
/// lowest block the backend could rewind to) are enumerated first and only
/// those whose header is gone afterwards have their entry deleted. Entries for
/// surviving blocks, including the resulting best, are kept: they are the
/// parent work source for the next import on top of them.
///
/// Logs match `sc_service::chain_ops::revert_chain`, which this replaces for
/// the `revert` subcommand.
pub fn revert<B, BE>(backend: &BE, blocks: NumberFor<B>) -> Result<(), sp_blockchain::Error>
where
	B: BlockT,
	BE: sc_client_api::Backend<B>,
{
	let blockchain = backend.blockchain();
	let info = blockchain.info();
	let revertible = blocks.min(info.best_number - info.finalized_number);
	let revert_up_to_number = info.best_number - revertible;
	let candidates = blocks_above::<B, _>(blockchain, blockchain.leaves()?, revert_up_to_number)?;

	let (reverted, _) = backend.revert(blocks, false)?;
	let info = blockchain.info();
	if reverted.is_zero() {
		log::info!("There aren't any non-finalized blocks to revert.");
	} else {
		log::info!(
			"Reverted {} blocks. Best: #{} ({})",
			reverted,
			info.best_number,
			info.best_hash
		);
		if reverted > blocks {
			log::info!(
				"Number of reverted blocks is higher than requested \
				because of reverted leaves higher than the best block."
			);
		}
	}

	let mut keys: Vec<Vec<u8>> = Vec::new();
	let mut removed = 0usize;
	for hash in candidates {
		if blockchain.header(hash)?.is_none() {
			keys.push(achieved_work_key(hash));
			removed += 1;
		}
	}
	let key_refs: Vec<&[u8]> = keys.iter().map(|k| k.as_slice()).collect();
	AuxStore::insert_aux(backend, &[], key_refs.iter())?;
	log::info!(target: "qpow", "Removed fork-choice aux for {} reverted blocks", removed);
	Ok(())
}

/// Initialize the genesis block's achieved work if not already set.
/// Genesis block has achieved work = 1 (no mining, but represents the start of the chain).
/// This should be called during node startup.
pub fn initialize_genesis_achieved_work<B: BlockT, C: AuxStore + HeaderBackend<B>>(
	client: &C,
) -> Result<(), sp_blockchain::Error> {
	// Get genesis hash
	let genesis_hash = client
		.hash(Zero::zero())?
		.ok_or_else(|| sp_blockchain::Error::Backend("Genesis block not found".to_string()))?;

	// Check if already initialized
	let existing = get_cumulative_achieved_work::<B, C>(client, genesis_hash)?;
	if existing != U512::zero() {
		log::debug!(
			target: "qpow",
			"Genesis achieved work already initialized to {}",
			existing
		);
		return Ok(());
	}

	// Initialize genesis achieved work to 1
	let genesis_work = U512::one();
	store_cumulative_achieved_work::<B, C>(client, genesis_hash, genesis_work)?;
	log::info!(
		target: "qpow",
		"Initialized genesis block {:?} achieved work to {}",
		genesis_hash,
		genesis_work
	);

	Ok(())
}

/// Get chain work using achieved difficulty from auxiliary storage.
/// This is the new chain selection metric based on actual work done.
pub fn get_chain_work<B, C>(client: &C, at_hash: B::Hash) -> Result<U512, sp_consensus::Error>
where
	B: BlockT,
	C: AuxStore,
{
	get_cumulative_achieved_work::<B, C>(client, at_hash).map_err(|e| {
		sp_consensus::Error::Other(
			format!("Failed to get cumulative achieved work: {:?}", e).into(),
		)
	})
}

pub fn is_heavier<N: PartialOrd>(
	candidate_work: U512,
	candidate_number: N,
	current_work: U512,
	current_number: N,
) -> bool {
	candidate_work > current_work ||
		(candidate_work == current_work && candidate_number > current_number)
}

/// Finalizes blocks that are `max_reorg_depth` blocks behind the current best block,
/// keeping exactly `max_reorg_depth` blocks reorganizable to match the configured window.
/// This should be called synchronously after each block import to ensure finalization
/// happens before the next block is imported.
///
/// Cleans up achieved work entries for canonical blocks that are now finalized.
/// Note: Non-canonical fork blocks are not cleaned up since we cannot enumerate them
/// by height. This is acceptable because fork blocks require valid PoW to create,
/// making accumulation attacks expensive, and the entries are small (~96 bytes each).
pub fn finalize_canonical_at_depth<B, C, BE>(
	client: &C,
	canonical_since: &mut CanonicalSince<NumberFor<B>>,
) -> Result<(), ConsensusError>
where
	B: BlockT<Hash = H256>,
	C: ProvideRuntimeApi<B> + HeaderBackend<B> + AuxStore + Finalizer<B, BE>,
	C::Api: QPoWApi<B>,
	BE: sc_client_api::Backend<B>,
{
	log::debug!("✓✓✓ Starting finalization process");

	// Get the current best block
	let best_hash = client.info().best_hash;
	log::debug!("Current best hash: {:?}", best_hash);

	if best_hash == Default::default() {
		log::debug!("✓ No blocks to finalize - best hash is default");
		return Ok(()); // No blocks to finalize
	}

	let best_header = client
		.header(best_hash)
		.map_err(|e| {
			log::error!("Failed to get header for best hash: {:?}, error: {:?}", best_hash, e);
			ChainManagementError::ChainLookup(format!("Blockchain error: {:?}", e))
		})?
		.ok_or_else(|| {
			log::error!("Missing header for best hash: {:?}", best_hash);
			ChainManagementError::ChainLookup("Missing current best header".into())
		})?;

	let best_number = *best_header.number();
	log::debug!("Current best block number: {:?}", best_number);

	let max_reorg_depth = client.runtime_api().get_max_reorg_depth(best_hash).map_err(|e| {
		log::error!("Failed to get max reorg depth: {:?}", e);
		ChainManagementError::RuntimeApiError(format!("Failed to get max reorg depth: {:?}", e))
	})?;

	// Keep the full maximum reorganization window unfinalized.
	let finalize_depth = max_reorg_depth;

	// Only finalize if we have enough blocks
	if best_number <= finalize_depth.into() {
		log::debug!(
			"✓ Chain not long enough for finalization. Best number: {:?}, Required: > {}",
			best_number,
			finalize_depth
		);
		return Ok(()); // Chain not long enough yet
	}

	let target_number = best_number - finalize_depth.into();
	let last_finalized_before = client.info().finalized_number;
	log::debug!(
		"Finalization target: #{:?}, last finalized: #{:?}",
		target_number,
		last_finalized_before
	);

	// Do not finalize a block that only just became canonical. Committing is
	// irreversible, so during catch-up a block must first have survived as
	// canonical in our view long enough for the heavier chain at these heights
	// to arrive and win fork choice. Finalize the newest block at or below the
	// target that has, so finality trails a fast-moving tip by the window rather
	// than waiting for it to slow down. See [`MIN_FINALIZATION_AGE`].
	let Some(finalize_number) = canonical_since.newest_old_enough_to_finalize(
		last_finalized_before,
		target_number,
		now_millis(),
	) else {
		log::debug!(
			"✓ Deferring finalization: nothing above #{:?} has been canonical long enough",
			last_finalized_before
		);
		return Ok(());
	};

	let finalize_hash = client
		.hash(finalize_number)
		.map_err(|e| {
			log::error!("Failed to get hash for block #{:?}: {:?}", finalize_number, e);
			ChainManagementError::ChainLookup(format!(
				"Failed to get hash at #{:?}: {:?}",
				finalize_number, e
			))
		})?
		.ok_or_else(|| {
			log::error!("No block found at #{:?} for finalization", finalize_number);
			ChainManagementError::ChainLookup(format!("No block found at #{:?}", finalize_number))
		})?;
	log::debug!("✓ Finalization candidate: #{:?} ({:?})", finalize_number, finalize_hash);

	// Finalize the block
	client.finalize_block(finalize_hash, None, true).map_err(|e| {
		log::error!(
			"Failed to finalize block #{:?} ({:?}): {:?}",
			finalize_number,
			finalize_hash,
			e
		);
		ChainManagementError::FinalizationFailed(format!(
			"Failed to finalize block #{:?}: {:?}",
			finalize_number, e
		))
	})?;

	// Check if finalization was successful
	let last_finalized_after = client.info().finalized_number;
	canonical_since.finalized(last_finalized_after);

	log::debug!(
		"✓ Finalization stats: best={:?}, finalized={:?}, finalize_depth={}, target_finalize={:?}",
		best_number,
		last_finalized_after,
		finalize_depth,
		finalize_number
	);

	log::debug!("✓ Finalized block #{:?} ({:?})", finalize_number, finalize_hash);

	// Clean up achieved work entries for blocks that are now below the finalized tip,
	// from last_finalized_before up to (not including) last_finalized_after, in one
	// write. The finalized tip's entry must be preserved as it's the parent work
	// source for children. Non-fatal: finalization has already happened.
	let mut stale_work_keys = Vec::new();
	let mut height_to_clean = last_finalized_before;
	while height_to_clean < last_finalized_after {
		if let Ok(Some(hash_to_clean)) = client.hash(height_to_clean) {
			stale_work_keys.push(achieved_work_key(hash_to_clean));
		}
		height_to_clean += One::one();
	}
	let stale_work_keys: Vec<&[u8]> = stale_work_keys.iter().map(|key| key.as_slice()).collect();
	if let Err(e) = client.insert_aux(&[], stale_work_keys.iter()) {
		log::warn!(
			target: "qpow",
			"Failed to clean up achieved work for blocks #{:?}..#{:?}: {:?}",
			last_finalized_before,
			last_finalized_after,
			e
		);
	}

	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use sc_client_api::{
		backend::{Backend as _, BlockImportOperation as _, NewBlockState, TrieCacheContext},
		StateBackend,
	};
	use sc_client_db::Backend;
	use sp_blockchain::CachedHeaderMetadata;
	use sp_runtime::{
		testing::{Block as RawBlock, Header, MockCallU64, TestXt},
		traits::{BlakeTwo256, Hash as HashT},
		StateVersion,
	};
	use std::collections::HashMap;

	type TestBlock = RawBlock<TestXt<MockCallU64, ()>>;

	/// Insert a block with its own (trivial) state so the backend can roll it back.
	/// `salt` keeps same-height fork blocks distinct.
	fn insert_block(
		backend: &Backend<TestBlock>,
		number: u64,
		parent: H256,
		salt: u64,
		state: NewBlockState,
	) -> H256 {
		let mut op = backend.begin_operation().unwrap();
		backend
			.begin_state_operation(&mut op, if number == 0 { Default::default() } else { parent })
			.unwrap();
		let state_root = if number == 0 {
			BlakeTwo256::hash(&[0u8])
		} else {
			let key = salt.to_le_bytes();
			let (root, overlay) = backend
				.state_at(parent, TrieCacheContext::Untrusted)
				.unwrap()
				.storage_root(std::iter::once((&key[..], Some(&key[..]))), StateVersion::V1);
			op.update_db_storage(overlay).unwrap();
			root
		};
		let header = Header {
			parent_hash: parent,
			number,
			state_root,
			extrinsics_root: H256::from_low_u64_be(salt),
			digest: Default::default(),
		};
		op.set_block_data(header.clone(), Some(Vec::new()), None, None, state).unwrap();
		backend.commit_operation(op).unwrap();
		header.hash()
	}

	fn has_work(backend: &Backend<TestBlock>, hash: H256) -> bool {
		AuxStore::get_aux(backend, &achieved_work_key(hash)).unwrap().is_some()
	}

	fn has_header(backend: &Backend<TestBlock>, hash: H256) -> bool {
		backend.blockchain().header(hash).unwrap().is_some()
	}

	/// Genesis plus a canonical chain of `len` blocks, each with an achieved-work entry.
	fn canonical_chain(backend: &Backend<TestBlock>, len: u64) -> Vec<H256> {
		let mut hashes =
			vec![insert_block(backend, 0, Default::default(), 0, NewBlockState::Final)];
		for n in 1..=len {
			hashes.push(insert_block(backend, n, hashes[n as usize - 1], n, NewBlockState::Best));
		}
		for (n, hash) in hashes.iter().enumerate() {
			store_cumulative_achieved_work::<TestBlock, _>(backend, *hash, U512::from(100 + n))
				.unwrap();
		}
		hashes
	}

	#[test]
	fn revert_drops_work_for_reverted_blocks_and_keeps_the_rest() {
		let backend = Backend::<TestBlock>::new_test(1024, 1024);
		let chain = canonical_chain(&backend, 5);

		revert::<TestBlock, _>(&backend, 2).unwrap();

		assert_eq!(backend.blockchain().info().best_hash, chain[3]);
		for (n, hash) in chain.iter().enumerate() {
			assert_eq!(has_header(&backend, *hash), n <= 3, "header #{n}");
			assert_eq!(has_work(&backend, *hash), n <= 3, "work #{n}");
		}
		assert_eq!(
			get_cumulative_achieved_work::<TestBlock, _>(&backend, chain[3]).unwrap(),
			U512::from(103)
		);
	}

	#[test]
	fn partial_backend_revert_keeps_work_for_surviving_blocks() {
		// With a short canonicalization delay the oldest blocks are already
		// canonicalized, so the backend stops rolling back before reaching the
		// requested depth. Whatever survives must keep its achieved work.
		let backend = Backend::<TestBlock>::new_test(1024, 2);
		let chain = canonical_chain(&backend, 5);

		revert::<TestBlock, _>(&backend, 5).unwrap();

		let best = backend.blockchain().info().best_number as usize;
		assert!(best > 0 && best < 5, "backend must have stopped early, best=#{best}");
		for (n, hash) in chain.iter().enumerate() {
			assert_eq!(has_header(&backend, *hash), n <= best, "header #{n}");
			assert_eq!(has_work(&backend, *hash), n <= best, "work #{n}");
		}
	}

	#[test]
	fn revert_covers_taller_fork_that_diverges_below_the_target() {
		// Canonical G -> A1 -> A2 -> A3 (best), fork A1 -> F2 -> F3 -> F4 (taller leaf).
		// Reverting one block targets A2: the backend removes A3 and the fork leaf F4
		// but leaves F2/F3 orphaned in the database, so only A3 and F4 lose their work.
		let backend = Backend::<TestBlock>::new_test(1024, 1024);
		let canonical = canonical_chain(&backend, 3);
		let mut fork = vec![canonical[1]];
		for n in 2..=4u64 {
			let hash =
				insert_block(&backend, n, fork[n as usize - 2], 100 + n, NewBlockState::Normal);
			store_cumulative_achieved_work::<TestBlock, _>(&backend, hash, U512::from(200 + n))
				.unwrap();
			fork.push(hash);
		}
		let (a3, f2, f3, f4) = (canonical[3], fork[1], fork[2], fork[3]);
		assert_eq!(backend.blockchain().info().best_hash, a3);

		revert::<TestBlock, _>(&backend, 1).unwrap();

		assert_eq!(backend.blockchain().info().best_hash, canonical[2]);
		for hash in [a3, f4] {
			assert!(!has_header(&backend, hash));
			assert!(!has_work(&backend, hash), "removed block must lose its work");
		}
		for hash in [canonical[0], canonical[1], canonical[2], f2, f3] {
			assert!(has_header(&backend, hash));
			assert!(has_work(&backend, hash), "surviving block must keep its work");
		}
	}

	struct MetadataMap(HashMap<H256, CachedHeaderMetadata<TestBlock>>);

	impl HeaderMetadata<TestBlock> for MetadataMap {
		type Error = sp_blockchain::Error;

		fn header_metadata(
			&self,
			hash: H256,
		) -> Result<CachedHeaderMetadata<TestBlock>, Self::Error> {
			self.0
				.get(&hash)
				.cloned()
				.ok_or_else(|| sp_blockchain::Error::UnknownBlock(format!("{hash:?}")))
		}

		fn insert_header_metadata(&self, _: H256, _: CachedHeaderMetadata<TestBlock>) {}

		fn remove_header_metadata(&self, _: H256) {}
	}

	fn metadata_tree() -> (MetadataMap, Vec<H256>, Vec<H256>) {
		let mut map = HashMap::new();
		let mut add = |number: u64, parent: H256, salt: u64| {
			let header = Header {
				parent_hash: parent,
				number,
				state_root: Default::default(),
				extrinsics_root: H256::from_low_u64_be(salt),
				digest: Default::default(),
			};
			let hash = header.hash();
			map.insert(hash, CachedHeaderMetadata::from(&header));
			hash
		};
		let g = add(0, Default::default(), 0);
		let a1 = add(1, g, 1);
		let a2 = add(2, a1, 2);
		let a3 = add(3, a2, 3);
		let f2 = add(2, a1, 102);
		let f3 = add(3, f2, 103);
		(MetadataMap(map), vec![g, a1, a2, a3], vec![f2, f3])
	}

	#[test]
	fn blocks_above_walks_every_branch_once() {
		let (map, canonical, fork) = metadata_tree();
		let found = blocks_above::<TestBlock, _>(&map, [canonical[3], fork[1]], 1).unwrap();
		let expected: HashSet<_> = [canonical[2], canonical[3], fork[0], fork[1]].into();
		assert_eq!(found.len(), expected.len());
		assert_eq!(found.into_iter().collect::<HashSet<_>>(), expected);
	}

	const WINDOW: u64 = MIN_FINALIZATION_AGE.as_millis() as u64;
	const STEP: u64 = TRAILING_FINALIZATION_STEP.as_millis() as u64;

	#[test]
	fn heights_finalize_once_canonical_for_the_window() {
		let mut since = CanonicalSince::<u64>::new(0);
		since.enacted(1, 5, 1_000);
		assert_eq!(since.newest_old_enough_to_finalize(0, 5, 1_000 + WINDOW - 1), None);
		assert_eq!(since.newest_old_enough_to_finalize(0, 5, 1_000 + WINDOW), Some(5));
		assert_eq!(since.newest_old_enough_to_finalize(0, 3, 1_000 + WINDOW), Some(3));

		// A younger target does not hold back the heights below it that have aged.
		since.enacted(6, 6, 2 * STEP);
		assert_eq!(since.newest_old_enough_to_finalize(0, 6, 1_000 + WINDOW + STEP), Some(5));
		assert_eq!(since.newest_old_enough_to_finalize(5, 6, 1_000 + WINDOW + STEP), None);
		assert_eq!(since.newest_old_enough_to_finalize(0, 6, 2 * STEP + WINDOW), Some(6));
	}

	/// A branch that becomes best after sitting non-canonical, or a branch
	/// enacted again after being retracted, gets the full window from the reorg;
	/// the common prefix keeps its time.
	#[test]
	fn a_reorg_restarts_the_clock_for_the_heights_it_enacts() {
		let mut since = CanonicalSince::<u64>::new(0);
		since.enacted(1, 5, 1_000);
		since.enacted(3, 6, 2 * STEP);
		assert_eq!(since.newest_old_enough_to_finalize(0, 6, 1_000 + WINDOW + STEP), Some(2));
		assert_eq!(since.newest_old_enough_to_finalize(0, 6, 2 * STEP + WINDOW), Some(6));
	}

	/// Behind a tip that outruns the window, finality advances in steps rather
	/// than on every import, each step taking everything that has aged since the
	/// last; once the target itself has aged it catches up at once.
	#[test]
	fn trailing_finality_advances_in_steps() {
		let mut since = CanonicalSince::<u64>::new(0);
		for height in 1..=100u64 {
			since.enacted(height, height, height * 1_000);
		}

		let first_step = 1_000 + WINDOW + STEP;
		assert_eq!(since.newest_old_enough_to_finalize(0, 100, first_step - 1), None);
		assert_eq!(since.newest_old_enough_to_finalize(0, 100, first_step), Some(31));
		since.finalized(31);

		// Height 32 ages a second after the step and waits a full step more.
		assert_eq!(since.newest_old_enough_to_finalize(31, 100, first_step + 1_000), None);
		assert_eq!(
			since.newest_old_enough_to_finalize(31, 100, first_step + 1_000 + STEP),
			Some(62)
		);
		since.finalized(62);

		assert_eq!(since.newest_old_enough_to_finalize(62, 100, 100_000 + WINDOW), Some(100));
	}

	#[test]
	fn heights_from_before_start_up_count_from_start_up() {
		let since = CanonicalSince::<u64>::new(7_000);
		assert_eq!(since.newest_old_enough_to_finalize(0, 100, 7_000 + WINDOW - 1), None);
		assert_eq!(since.newest_old_enough_to_finalize(0, 100, 7_000 + WINDOW), Some(100));
	}

	/// Times recorded before a backwards clock step would otherwise hold finality
	/// until that future arrives; enacting at the corrected time lowers them.
	#[test]
	fn a_clock_that_stepped_back_does_not_stall_finality() {
		let mut since = CanonicalSince::<u64>::new(900_000);
		since.enacted(1, 6, 1_000_000);
		since.enacted(7, 12, 100_000);
		assert_eq!(since.newest_old_enough_to_finalize(0, 12, 100_000 + WINDOW - 1), None);
		assert_eq!(since.newest_old_enough_to_finalize(0, 12, 100_000 + WINDOW), Some(12));

		let mut since = CanonicalSince::<u64>::new(900_000);
		since.enacted(5, 5, 100_000);
		assert_eq!(since.newest_old_enough_to_finalize(0, 5, 100_000 + WINDOW), Some(5));
	}

	#[test]
	fn finalized_heights_are_forgotten() {
		let mut since = CanonicalSince::<u64>::new(0);
		since.enacted(1, 5, 1_000);
		since.finalized(3);
		assert_eq!(since.since_millis.keys().copied().collect::<Vec<_>>(), vec![4, 5]);
	}

	#[test]
	fn blocks_above_propagates_lookup_failures() {
		let (mut map, canonical, fork) = metadata_tree();
		map.0.remove(&fork[0]);
		let err = blocks_above::<TestBlock, _>(&map, [canonical[3], fork[1]], 1).unwrap_err();
		assert!(matches!(err, sp_blockchain::Error::UnknownBlock(_)), "{err:?}");
	}
}
