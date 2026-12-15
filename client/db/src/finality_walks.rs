//! Finalization checks that avoid walking from the best block down to the finalized block.
//!
//! While a node syncs, finality can trail the best block by a hundred thousand blocks. Each step
//! of an ancestry walk reads a header and recomputes its Poseidon hash, so a walk over that gap
//! takes about half a second, and block import waits for every finalization. The canonical
//! number index answers the same questions with a few lookups: up to the best height it holds
//! one chain, so a block it holds at or above a canonical height descends from the block there.
//! Above the best height it may hold entries that a revert left behind, so those are not trusted.

use sp_blockchain::{
	tree_route, Backend, BlockStatus, CachedHeaderMetadata, DisplacedLeavesAfterFinalization,
	HeaderBackend, HeaderMetadata, Info, Result,
};
use sp_runtime::{
	traits::{Block as BlockT, NumberFor},
	Justifications,
};
use std::collections::HashMap;

fn is_canonical<Block: BlockT, B: HeaderBackend<Block>>(
	chain: &B,
	hash: Block::Hash,
	number: NumberFor<Block>,
	best_number: NumberFor<Block>,
) -> Result<bool> {
	Ok(number <= best_number && chain.hash(number)? == Some(hash))
}

/// [`Backend::displaced_leaves_after_finalizing`] that walks only the leaves the canonical index
/// does not show to descend from the finalized block. The others add nothing to the result.
pub(crate) fn displaced_leaves_after_finalizing<Block: BlockT, B: Backend<Block>>(
	chain: &B,
	finalized_hash: Block::Hash,
	finalized_number: NumberFor<Block>,
	finalized_parent_hash: Block::Hash,
) -> Result<DisplacedLeavesAfterFinalization<Block>> {
	let mut leaves = chain.leaves()?;
	let best_number = chain.info().best_number;
	if is_canonical(chain, finalized_hash, finalized_number, best_number)? {
		let mut known = HashMap::new();
		let mut suspects = Vec::new();
		for leaf in leaves {
			if !rejoins_canonical_chain(chain, leaf, finalized_number, best_number, &mut known)? {
				suspects.push(leaf);
			}
		}
		leaves = suspects;
	}
	if leaves.is_empty() {
		return Ok(DisplacedLeavesAfterFinalization::default());
	}
	WithLeaves { chain, leaves }.displaced_leaves_after_finalizing(
		finalized_hash,
		finalized_number,
		finalized_parent_hash,
	)
}

/// Whether `leaf` descends from the canonical block at `finalized_number`: walk back until a
/// canonical block, a block at or below that height, or a block already classified. Every block
/// visited shares the leaf's answer, and `known` carries it to the other leaves of the same fork,
/// which would otherwise each walk the shared prefix. A fork block at the finalized height is
/// settled without reading its parent: the upstream walk gets by without that header too, and
/// after a warp sync it may not exist.
fn rejoins_canonical_chain<Block: BlockT, B: Backend<Block>>(
	chain: &B,
	leaf: Block::Hash,
	finalized_number: NumberFor<Block>,
	best_number: NumberFor<Block>,
	known: &mut HashMap<Block::Hash, bool>,
) -> Result<bool> {
	let mut visited = Vec::new();
	let mut hash = leaf;
	let rejoins = loop {
		if let Some(&rejoins) = known.get(&hash) {
			break rejoins;
		}
		let header = chain.header_metadata(hash)?;
		visited.push(hash);
		if header.number >= finalized_number &&
			is_canonical(chain, hash, header.number, best_number)?
		{
			break true;
		}
		if header.number <= finalized_number {
			break false;
		}
		hash = header.parent;
	};
	known.extend(visited.into_iter().map(|hash| (hash, rejoins)));
	Ok(rejoins)
}

/// Whether the block to finalize is not an ancestor of the best block, so finalizing it must
/// also make it the best block.
pub fn finalized_off_best_chain<Block: BlockT, B>(
	chain: &B,
	best_hash: Block::Hash,
	hash: Block::Hash,
	number: NumberFor<Block>,
) -> Result<bool>
where
	B: HeaderBackend<Block> + HeaderMetadata<Block, Error = sp_blockchain::Error>,
{
	if is_canonical(chain, hash, number, chain.info().best_number)? {
		return Ok(false);
	}
	Ok(tree_route(chain, best_hash, hash)?.common_block().hash != hash)
}

/// `chain` with only `leaves` as its leaves, so the upstream walk runs over those alone.
struct WithLeaves<'a, Block: BlockT, B> {
	chain: &'a B,
	leaves: Vec<Block::Hash>,
}

impl<Block: BlockT, B: Backend<Block>> HeaderBackend<Block> for WithLeaves<'_, Block, B> {
	fn header(&self, hash: Block::Hash) -> Result<Option<Block::Header>> {
		self.chain.header(hash)
	}
	fn info(&self) -> Info<Block> {
		self.chain.info()
	}
	fn status(&self, hash: Block::Hash) -> Result<BlockStatus> {
		self.chain.status(hash)
	}
	fn number(&self, hash: Block::Hash) -> Result<Option<NumberFor<Block>>> {
		self.chain.number(hash)
	}
	fn hash(&self, number: NumberFor<Block>) -> Result<Option<Block::Hash>> {
		self.chain.hash(number)
	}
}

impl<Block: BlockT, B: Backend<Block>> HeaderMetadata<Block> for WithLeaves<'_, Block, B> {
	type Error = sp_blockchain::Error;

	fn header_metadata(&self, hash: Block::Hash) -> Result<CachedHeaderMetadata<Block>> {
		self.chain.header_metadata(hash)
	}
	fn insert_header_metadata(&self, hash: Block::Hash, metadata: CachedHeaderMetadata<Block>) {
		self.chain.insert_header_metadata(hash, metadata)
	}
	fn remove_header_metadata(&self, hash: Block::Hash) {
		self.chain.remove_header_metadata(hash)
	}
}

impl<Block: BlockT, B: Backend<Block>> Backend<Block> for WithLeaves<'_, Block, B> {
	fn body(&self, hash: Block::Hash) -> Result<Option<Vec<Block::Extrinsic>>> {
		self.chain.body(hash)
	}
	fn justifications(&self, hash: Block::Hash) -> Result<Option<Justifications>> {
		self.chain.justifications(hash)
	}
	fn last_finalized(&self) -> Result<Block::Hash> {
		self.chain.last_finalized()
	}
	fn leaves(&self) -> Result<Vec<Block::Hash>> {
		Ok(self.leaves.clone())
	}
	fn children(&self, parent_hash: Block::Hash) -> Result<Vec<Block::Hash>> {
		self.chain.children(parent_hash)
	}
	fn indexed_transaction(&self, hash: Block::Hash) -> Result<Option<Vec<u8>>> {
		self.chain.indexed_transaction(hash)
	}
	fn block_indexed_body(&self, hash: Block::Hash) -> Result<Option<Vec<Vec<u8>>>> {
		self.chain.block_indexed_body(hash)
	}
}

#[cfg(test)]
mod tests {
	use super::WithLeaves;
	use crate::{
		columns,
		tests::{insert_disconnected_header, insert_header, Block},
		utils, Backend, BlockchainDb,
	};
	use sc_client_api::{
		backend::{Backend as _, BlockImportOperation as _},
		NewBlockState,
	};
	use sp_blockchain::{
		tree_route, Backend as _, BlockStatus, CachedHeaderMetadata, HeaderBackend, HeaderMetadata,
		Info, Result,
	};
	use sp_core::H256;
	use sp_runtime::{
		traits::{Header as _, NumberFor},
		Justifications,
	};
	use std::sync::atomic::{AtomicUsize, Ordering};

	/// `chain`, counting the header reads and canonical-index lookups made through it.
	struct Counting<'a> {
		chain: &'a BlockchainDb<Block>,
		header_reads: AtomicUsize,
		index_lookups: AtomicUsize,
	}

	impl HeaderBackend<Block> for Counting<'_> {
		fn header(
			&self,
			hash: H256,
		) -> Result<Option<<Block as sp_runtime::traits::Block>::Header>> {
			self.chain.header(hash)
		}
		fn info(&self) -> Info<Block> {
			self.chain.info()
		}
		fn status(&self, hash: H256) -> Result<BlockStatus> {
			self.chain.status(hash)
		}
		fn number(&self, hash: H256) -> Result<Option<NumberFor<Block>>> {
			self.chain.number(hash)
		}
		fn hash(&self, number: NumberFor<Block>) -> Result<Option<H256>> {
			self.index_lookups.fetch_add(1, Ordering::Relaxed);
			self.chain.hash(number)
		}
	}

	impl HeaderMetadata<Block> for Counting<'_> {
		type Error = sp_blockchain::Error;

		fn header_metadata(&self, hash: H256) -> Result<CachedHeaderMetadata<Block>> {
			self.header_reads.fetch_add(1, Ordering::Relaxed);
			self.chain.header_metadata(hash)
		}
		fn insert_header_metadata(&self, hash: H256, metadata: CachedHeaderMetadata<Block>) {
			self.chain.insert_header_metadata(hash, metadata)
		}
		fn remove_header_metadata(&self, hash: H256) {
			self.chain.remove_header_metadata(hash)
		}
	}

	impl sp_blockchain::Backend<Block> for Counting<'_> {
		fn body(
			&self,
			hash: H256,
		) -> Result<Option<Vec<<Block as sp_runtime::traits::Block>::Extrinsic>>> {
			self.chain.body(hash)
		}
		fn justifications(&self, hash: H256) -> Result<Option<Justifications>> {
			self.chain.justifications(hash)
		}
		fn last_finalized(&self) -> Result<H256> {
			self.chain.last_finalized()
		}
		fn leaves(&self) -> Result<Vec<H256>> {
			self.chain.leaves()
		}
		fn children(&self, parent_hash: H256) -> Result<Vec<H256>> {
			self.chain.children(parent_hash)
		}
		fn indexed_transaction(&self, hash: H256) -> Result<Option<Vec<u8>>> {
			self.chain.indexed_transaction(hash)
		}
		fn block_indexed_body(&self, hash: H256) -> Result<Option<Vec<Vec<u8>>>> {
			self.chain.block_indexed_body(hash)
		}
	}

	/// A fork block at the finalized height cannot be canonical there, and its parent is not
	/// read to find that out. After a warp sync that parent may be missing, which the upstream
	/// walk tolerates; the shortcut must not fail where upstream succeeds.
	#[test]
	fn a_fork_at_the_finalized_height_does_not_need_its_parent() {
		let backend = Backend::<Block>::new_test(1000, 100);
		insert_header(&backend, 0, H256::zero(), None, H256::zero());
		let missing = H256::repeat_byte(0xaa);
		let a3 = insert_disconnected_header(&backend, 3, missing, H256::from_low_u64_be(1), true);
		insert_disconnected_header(&backend, 4, a3, H256::from_low_u64_be(2), true);
		insert_disconnected_header(&backend, 3, missing, H256::from_low_u64_be(3), false);

		let chain = backend.blockchain();
		let fast = chain.displaced_leaves_after_finalizing(a3, 3, missing).unwrap();
		let walk = WithLeaves { chain, leaves: chain.leaves().unwrap() }
			.displaced_leaves_after_finalizing(a3, 3, missing)
			.unwrap();
		assert_eq!(fast.displaced_leaves, walk.displaced_leaves);
		assert_eq!(fast.displaced_blocks, walk.displaced_blocks);
	}

	/// A revert before this release left the reverted block's number index entry in place. Such
	/// an entry sits above the best height, and must not pass a reimported fork block off as
	/// canonical: finalizing on the new best chain must still displace that fork, as upstream does.
	#[test]
	fn a_stale_index_entry_above_best_is_not_canonical() {
		let backend = Backend::<Block>::new_test(1000, 100);
		let genesis = insert_header(&backend, 0, H256::zero(), None, H256::zero());
		let a1 = insert_header(&backend, 1, genesis, None, H256::zero());
		let a2 = insert_header(&backend, 2, a1, None, H256::zero());
		let a3 = insert_header(&backend, 3, a2, None, H256::zero());
		let header3 = backend.blockchain().header(a3).unwrap().unwrap();
		backend.revert(1, false).unwrap();
		let mut legacy = sp_database::Transaction::new();
		utils::insert_number_to_key_mapping(&mut legacy, columns::KEY_LOOKUP, 3u64, a3).unwrap();
		backend.storage.db.commit(legacy).unwrap();

		let b1 = insert_disconnected_header(&backend, 1, genesis, H256::from_low_u64_be(1), true);
		insert_disconnected_header(&backend, 2, b1, H256::from_low_u64_be(2), true);
		let mut op = backend.begin_operation().unwrap();
		op.set_block_data(header3, Some(vec![]), None, None, NewBlockState::Normal)
			.unwrap();
		backend.commit_operation(op).unwrap();

		let chain = backend.blockchain();
		assert_eq!(chain.info().best_number, 2);
		assert_eq!(chain.hash(3).unwrap(), Some(a3));
		let fast = chain.displaced_leaves_after_finalizing(b1, 1, genesis).unwrap();
		let walk = WithLeaves { chain, leaves: chain.leaves().unwrap() }
			.displaced_leaves_after_finalizing(b1, 1, genesis)
			.unwrap();
		assert_eq!(fast.displaced_leaves, vec![(3, a3)]);
		assert_eq!(fast.displaced_leaves, walk.displaced_leaves);
		assert_eq!(fast.displaced_blocks, walk.displaced_blocks);
		assert!(super::finalized_off_best_chain(chain, chain.info().best_hash, a3, 3).unwrap());
	}

	/// Leaves of one fork share its walk: the fork tree is read about once in total, however
	/// many leaves it has, even when it is longer than the header cache. Without sharing, each
	/// leaf would read the whole shared prefix again.
	#[test]
	fn leaves_of_one_fork_share_its_walk() {
		let backend = Backend::<Block>::new_test(1000, 100);
		let mut canonical = vec![insert_header(&backend, 0, H256::zero(), None, H256::zero())];
		for n in 1..=10 {
			canonical.push(insert_header(
				&backend,
				n,
				canonical[n as usize - 1],
				None,
				H256::zero(),
			));
		}
		let fork_length = 5_200u64;
		let mut fork_tip = canonical[5];
		for n in 6..6 + fork_length {
			fork_tip =
				insert_disconnected_header(&backend, n, fork_tip, H256::from_low_u64_be(1), false);
		}
		let leaf_count = 8u64;
		let leaves: Vec<H256> = (0..leaf_count)
			.map(|salt| {
				insert_disconnected_header(
					&backend,
					6 + fork_length,
					fork_tip,
					H256::from_low_u64_be(100 + salt),
					false,
				)
			})
			.collect();

		let counting = Counting {
			chain: backend.blockchain(),
			header_reads: AtomicUsize::new(0),
			index_lookups: AtomicUsize::new(0),
		};
		let displaced =
			super::displaced_leaves_after_finalizing(&counting, canonical[8], 8, canonical[7])
				.unwrap();

		let fork_blocks = fork_length + leaf_count;
		assert_eq!(displaced.displaced_leaves.len(), leaf_count as usize);
		assert!(leaves
			.iter()
			.all(|leaf| displaced.displaced_leaves.iter().any(|(_, hash)| hash == leaf)));
		assert_eq!(displaced.displaced_blocks.len(), fork_blocks as usize);
		// Once by the prefilter and once by the upstream walk over the remaining leaves, plus a
		// handful of canonical blocks around the fork point.
		let about_once = fork_blocks as usize + 16;
		assert!(
			counting.header_reads.load(Ordering::Relaxed) <= 2 * about_once,
			"{} header reads",
			counting.header_reads.load(Ordering::Relaxed)
		);
		assert!(
			counting.index_lookups.load(Ordering::Relaxed) <= about_once,
			"{} index lookups",
			counting.index_lookups.load(Ordering::Relaxed)
		);
	}

	#[test]
	fn match_the_walks_they_replace() {
		let backend = Backend::<Block>::new_test(1000, 100);
		let mut canonical = vec![(0, insert_header(&backend, 0, H256::zero(), None, H256::zero()))];
		for n in 1..=10 {
			let parent = canonical[n as usize - 1].1;
			canonical.push((n, insert_header(&backend, n, parent, None, H256::zero())));
		}
		let branch = |fork: u64, (number, mut parent): (u64, H256), len: u64| {
			(number + 1..=number + len)
				.map(|n| {
					let root = H256::from_low_u64_be(fork);
					parent = insert_disconnected_header(&backend, n, parent, root, false);
					(n, parent)
				})
				.collect::<Vec<_>>()
		};
		let below_tip = branch(1, canonical[5], 3);
		let above_tip = branch(2, canonical[8], 4);
		let fork_of_fork = branch(3, below_tip[1], 1);

		let chain = backend.blockchain();
		let best = chain.info().best_hash;
		let upstream = WithLeaves { chain, leaves: chain.leaves().unwrap() };
		for (number, hash) in [canonical, below_tip, above_tip, fork_of_fork].concat() {
			let parent = *chain.header(hash).unwrap().unwrap().parent_hash();
			let fast = chain.displaced_leaves_after_finalizing(hash, number, parent).unwrap();
			let walk = upstream.displaced_leaves_after_finalizing(hash, number, parent).unwrap();
			assert_eq!(fast.displaced_leaves, walk.displaced_leaves, "finalizing #{number}");
			assert_eq!(fast.displaced_blocks, walk.displaced_blocks, "finalizing #{number}");
			let off_best = tree_route(chain, best, hash).unwrap().common_block().hash != hash;
			assert_eq!(
				super::finalized_off_best_chain(chain, best, hash, number).unwrap(),
				off_best
			);
		}
	}
}
