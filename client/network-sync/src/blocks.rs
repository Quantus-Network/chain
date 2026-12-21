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

use crate::LOG_TARGET;
use codec::Encode;
use log::{debug, trace};
use sc_network_common::sync::message;
use sc_network_types::PeerId;
use sp_arithmetic::traits::Saturating;
use sp_runtime::{
	generic::DigestItem,
	traits::{Block as BlockT, Header as _, NumberFor, One, SaturatedConversion},
};
use std::{
	cmp,
	collections::{BTreeMap, HashMap},
	mem,
	ops::Range,
};

/// Soft per-peer decoded block buffer watermark above which upper ranges are no longer assigned.
///
/// Leaves 20 MiB of headroom below [`MAX_BUFFERED_BYTES_PER_PEER`] (more than the worst-case
/// decoded size of a single 16 MiB response), preventing an assign/evict/re-request thrash loop.
pub(crate) const SOFT_BUFFERED_BYTES_PER_PEER: usize = 12 * 1024 * 1024;

/// Maximum decoded block bytes held before import for a single peer.
pub(crate) const MAX_BUFFERED_BYTES_PER_PEER: usize = 32 * 1024 * 1024;

/// Soft total decoded block buffer watermark above which upper ranges are no longer assigned.
pub(crate) const SOFT_BUFFERED_BYTES: usize = 96 * 1024 * 1024;

/// Maximum decoded block bytes held before import across all peers combined.
pub(crate) const MAX_BUFFERED_BYTES: usize = 128 * 1024 * 1024;

fn block_memory_size<B: BlockT>(block: &message::BlockData<B>) -> usize {
	let header = block.header.as_ref().map_or(0, |header| {
		header
			.encoded_size()
			.saturating_add(header.digest().logs.len().saturating_mul(mem::size_of::<DigestItem>()))
	});
	let body = block.body.as_ref().map_or(0, |extrinsics| {
		extrinsics.len().saturating_mul(mem::size_of::<B::Extrinsic>()).saturating_add(
			extrinsics.iter().fold(0usize, |acc, xt| acc.saturating_add(xt.encoded_size())),
		)
	});
	let indexed_body = block.indexed_body.as_ref().map_or(0, |entries| {
		entries.len().saturating_mul(mem::size_of::<Vec<u8>>()).saturating_add(
			entries.iter().fold(0usize, |acc, entry| acc.saturating_add(entry.len())),
		)
	});
	let receipt = block.receipt.as_ref().map_or(0, Vec::len);
	let message_queue = block.message_queue.as_ref().map_or(0, Vec::len);
	let justification = block.justification.as_ref().map_or(0, Vec::len);
	let justifications = block.justifications.as_ref().map_or(0, Encode::encoded_size);

	mem::size_of::<BlockData<B>>()
		.saturating_add(header)
		.saturating_add(body)
		.saturating_add(indexed_body)
		.saturating_add(receipt)
		.saturating_add(message_queue)
		.saturating_add(justification)
		.saturating_add(justifications)
}

/// Block data with origin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockData<B: BlockT> {
	/// The Block Message from the wire
	pub block: message::BlockData<B>,
	/// The peer, we received this from
	pub origin: Option<PeerId>,
}

#[derive(Debug)]
enum BlockRangeState<B: BlockT> {
	Downloading { len: NumberFor<B>, downloading: u32 },
	Complete { blocks: Vec<BlockData<B>>, origin: Option<PeerId>, bytes: usize },
	Queued { len: NumberFor<B> },
}

impl<B: BlockT> BlockRangeState<B> {
	pub fn len(&self) -> NumberFor<B> {
		match *self {
			Self::Downloading { len, .. } => len,
			Self::Complete { ref blocks, .. } => (blocks.len() as u32).into(),
			Self::Queued { len } => len,
		}
	}
}

/// A collection of blocks being downloaded.
pub struct BlockCollection<B: BlockT> {
	/// Downloaded blocks.
	blocks: BTreeMap<NumberFor<B>, BlockRangeState<B>>,
	peer_requests: HashMap<PeerId, NumberFor<B>>,
	/// Block ranges downloaded and queued for import.
	/// Maps start_hash => (start_num, end_num).
	queued_blocks: HashMap<B::Hash, (NumberFor<B>, NumberFor<B>)>,
	/// Estimated decoded bytes currently held in `Complete` ranges per peer.
	peer_bytes: HashMap<PeerId, usize>,
	/// Total estimated decoded bytes currently held in `Complete` ranges.
	total_bytes: usize,
	soft_bytes_per_peer: usize,
	max_bytes_per_peer: usize,
	soft_total_bytes: usize,
	max_total_bytes: usize,
	/// Lowest block number not yet queued for import, when known from the caller.
	next_ready_block: Option<NumberFor<B>>,
}

impl<B: BlockT> Default for BlockCollection<B> {
	fn default() -> Self {
		Self::new()
	}
}

impl<B: BlockT> BlockCollection<B> {
	/// Create a new instance.
	pub fn new() -> Self {
		Self::with_byte_limits(
			SOFT_BUFFERED_BYTES_PER_PEER,
			MAX_BUFFERED_BYTES_PER_PEER,
			SOFT_BUFFERED_BYTES,
			MAX_BUFFERED_BYTES,
		)
	}

	pub(crate) fn with_byte_limits(
		soft_bytes_per_peer: usize,
		max_bytes_per_peer: usize,
		soft_total_bytes: usize,
		max_total_bytes: usize,
	) -> Self {
		debug_assert!(soft_bytes_per_peer <= max_bytes_per_peer);
		debug_assert!(soft_total_bytes <= max_total_bytes);
		Self {
			blocks: BTreeMap::new(),
			peer_requests: HashMap::new(),
			queued_blocks: HashMap::new(),
			peer_bytes: HashMap::new(),
			total_bytes: 0,
			soft_bytes_per_peer,
			max_bytes_per_peer,
			soft_total_bytes,
			max_total_bytes,
			next_ready_block: None,
		}
	}

	/// Record the lowest block number that still needs to be imported so eviction can tell when
	/// a buffered range sits above an unclaimed lower gap.
	pub fn set_next_ready_block(&mut self, next: NumberFor<B>) {
		self.next_ready_block = Some(next);
	}

	pub(crate) fn peer_buffered_bytes(&self, who: &PeerId) -> usize {
		self.peer_bytes.get(who).copied().unwrap_or(0)
	}

	#[cfg(test)]
	pub(crate) fn buffered_bytes(&self) -> usize {
		self.total_bytes
	}

	fn account_bytes(&mut self, origin: Option<PeerId>, bytes: usize) {
		if bytes == 0 {
			return
		}
		self.total_bytes = self.total_bytes.saturating_add(bytes);
		if let Some(peer) = origin {
			let entry = self.peer_bytes.entry(peer).or_insert(0);
			*entry = entry.saturating_add(bytes);
		}
	}

	fn unaccount_bytes(&mut self, origin: Option<PeerId>, bytes: usize) {
		if bytes == 0 {
			return
		}
		self.total_bytes = self.total_bytes.saturating_sub(bytes);
		if let Some(peer) = origin {
			if let Some(held) = self.peer_bytes.get_mut(&peer) {
				*held = held.saturating_sub(bytes);
				if *held == 0 {
					self.peer_bytes.remove(&peer);
				}
			}
		}
	}

	fn remove_range(&mut self, start: &NumberFor<B>) -> Option<BlockRangeState<B>> {
		let removed = self.blocks.remove(start);
		if let Some(BlockRangeState::Complete { origin, bytes, .. }) = &removed {
			self.unaccount_bytes(*origin, *bytes);
		}
		removed
	}

	fn has_unimported_below(&self, start: NumberFor<B>) -> bool {
		if self.next_ready_block.is_some_and(|next| start > next) {
			return true
		}
		let mut prev_end: Option<NumberFor<B>> = None;
		for (&range_start, state) in self.blocks.range(..start) {
			if !matches!(state, BlockRangeState::Queued { .. }) {
				return true
			}
			if prev_end.is_some_and(|end| range_start > end) {
				return true
			}
			prev_end = Some(range_start.saturating_add(state.len()));
		}
		prev_end.is_some_and(|end| start > end)
	}

	fn highest_evictable_range_of(&self, peer: &PeerId) -> Option<NumberFor<B>> {
		self.blocks.iter().rev().find_map(|(&start, state)| match state {
			BlockRangeState::Complete { origin, .. }
				if origin.as_ref() == Some(peer) && self.has_unimported_below(start) =>
				Some(start),
			_ => None,
		})
	}

	/// Evict upper `Complete` ranges while `who` or the collection exceeds its byte cap.
	///
	/// Never evicts the lowest unimported range so forward progress is preserved.
	fn enforce_byte_limits(&mut self, who: PeerId) {
		while self.peer_buffered_bytes(&who) > self.max_bytes_per_peer {
			let Some(start) = self.highest_evictable_range_of(&who) else { break };
			debug!(
				target: LOG_TARGET,
				"Evicting buffered range #{start} from {who} to stay within per-peer byte limit",
			);
			self.remove_range(&start);
		}

		while self.total_bytes > self.max_total_bytes {
			let heaviest = self
				.peer_bytes
				.iter()
				.filter_map(|(peer, &bytes)| {
					self.highest_evictable_range_of(peer).map(|start| (bytes, start))
				})
				.max_by_key(|&(bytes, start)| (bytes, start));
			let Some((_, start)) = heaviest else { break };
			debug!(
				target: LOG_TARGET,
				"Evicting buffered range #{start} to stay within total buffered byte limit",
			);
			self.remove_range(&start);
		}
	}

	/// Clear everything.
	pub fn clear(&mut self) {
		self.blocks.clear();
		self.peer_requests.clear();
		self.peer_bytes.clear();
		self.total_bytes = 0;
		self.next_ready_block = None;
	}

	/// Insert a set of blocks into collection.
	pub fn insert(
		&mut self,
		start: NumberFor<B>,
		mut blocks: Vec<message::BlockData<B>>,
		who: PeerId,
	) {
		if blocks.is_empty() {
			return
		}

		let end = start + (blocks.len() as u32).into();
		match self.blocks.range_mut(..start).next_back() {
			// A truncated response is the top of its range. Keep downloading only the blocks
			// below it.
			Some((&range_start, BlockRangeState::Downloading { len, .. })) => {
				*len = cmp::min(*len, start - range_start);
			},
			Some((&range_start, range)) if range_start + range.len() >= end => {
				trace!(target: LOG_TARGET, "Ignored block data already downloaded: {}", start);
				return
			},
			_ => (),
		}
		// A response to a request made before its range was split reaches into the ranges
		// above. Those still being downloaded give way to it; a complete one ends it.
		while let Some((&next_start, next)) = self.blocks.range(start + One::one()..end).next() {
			match next {
				BlockRangeState::Downloading { len, .. } if next_start + *len <= end => {
					self.blocks.remove(&next_start);
				},
				_ => {
					blocks.truncate((next_start - start).saturated_into());
					break
				},
			}
		}

		match self.blocks.get(&start) {
			Some(&BlockRangeState::Downloading { .. }) => {
				trace!(target: LOG_TARGET, "Inserting block data still marked as being downloaded: {}", start);
			},
			Some(BlockRangeState::Complete { blocks: existing, .. })
				if existing.len() >= blocks.len() =>
			{
				trace!(target: LOG_TARGET, "Ignored block data already downloaded: {}", start);
				return
			},
			_ => (),
		}

		let bytes = blocks
			.iter()
			.fold(0usize, |acc, block| acc.saturating_add(block_memory_size::<B>(block)));
		let previous = self.blocks.insert(
			start,
			BlockRangeState::Complete {
				blocks: blocks
					.into_iter()
					.map(|b| BlockData { origin: Some(who), block: b })
					.collect(),
				origin: Some(who),
				bytes,
			},
		);
		if let Some(BlockRangeState::Complete { origin, bytes: old_bytes, .. }) = previous {
			self.unaccount_bytes(origin, old_bytes);
		}
		self.account_bytes(Some(who), bytes);
		self.enforce_byte_limits(who);
	}

	/// Returns a set of block hashes that require a header download. The returned set is marked as
	/// being downloaded.
	pub fn needed_blocks(
		&mut self,
		who: PeerId,
		count: u32,
		peer_best: NumberFor<B>,
		common: NumberFor<B>,
		max_parallel: u32,
		max_ahead: u32,
	) -> Option<Range<NumberFor<B>>> {
		if peer_best <= common {
			// Bail out early
			return None
		}
		// First block number that we need to download
		let first_different = common + <NumberFor<B>>::one();
		let count = (count as u32).into();
		let (mut range, mut downloading) = {
			// Iterate through the ranges in `self.blocks` looking for a range to download
			let mut downloading_iter = self.blocks.iter().peekable();
			let mut prev: Option<(&NumberFor<B>, &BlockRangeState<B>)> = None;
			loop {
				let next = downloading_iter.next();
				break match (prev, next) {
					// If we are already downloading this range, request it from `max_parallel`
					// peers (`max_parallel = 5` by default).
					// Do not request already downloading range from peers with common number above
					// the range start.
					(Some((start, &BlockRangeState::Downloading { ref len, downloading })), _)
						if downloading < max_parallel && *start >= first_different =>
						(*start..*start + *len, downloading),
					// If there is a gap between ranges requested, download this gap unless the peer
					// has common number above the gap start
					(Some((start, r)), Some((next_start, _)))
						if *start + r.len() < *next_start &&
							*start + r.len() >= first_different =>
						(*start + r.len()..cmp::min(*next_start, *start + r.len() + count), 0),
					// Download `count` blocks after the last range requested unless the peer
					// has common number above this new range
					(Some((start, r)), None) if *start + r.len() >= first_different =>
						(*start + r.len()..*start + r.len() + count, 0),
					// If there are no ranges currently requested, download `count` blocks after
					// `common` number
					(None, None) => (first_different..first_different + count, 0),
					// If the first range starts above `common + 1`, download the gap at the start
					(None, Some((start, _))) if *start > first_different =>
						(first_different..cmp::min(first_different + count, *start), 0),
					// Move on to the next range pair
					_ => {
						prev = next;
						continue
					},
				}
			}
		};
		// crop to peers best
		if range.start > peer_best {
			trace!(target: LOG_TARGET, "Out of range for peer {} ({} vs {})", who, range.start, peer_best);
			return None
		}
		range.end = cmp::min(peer_best.saturating_add(One::one()), range.end);

		if self
			.blocks
			.iter()
			.next()
			.map_or(false, |(n, _)| range.start > n.saturating_add(max_ahead.into()))
		{
			trace!(target: LOG_TARGET, "Too far ahead for peer {} ({})", who, range.start);
			return None
		}

		if range.end <= range.start {
			debug_assert!(
				false,
				"Empty range {:?}, count={}, peer_best={}, common={}, blocks={:?}",
				range, count, peer_best, common, self.blocks
			);
			trace!(
				target: LOG_TARGET,
				"Empty range for peer {who}: {range:?}, count={count}, peer_best={peer_best}, common={common}",
			);
			return None
		}

		let at_byte_limit = self.peer_buffered_bytes(&who) >= self.soft_bytes_per_peer ||
			self.total_bytes >= self.soft_total_bytes;
		let has_lower_gap = range.start > first_different || self.has_unimported_below(range.start);
		if at_byte_limit && has_lower_gap {
			trace!(
				target: LOG_TARGET,
				"Buffered byte watermark reached for peer {} (peer={} total={})",
				who,
				self.peer_buffered_bytes(&who),
				self.total_bytes,
			);
			return None
		}

		// A range already being downloaded in a bigger request is split: its top `count` blocks
		// become this peer's own range, the rest stays with the peers downloading it.
		if downloading > 0 && range.end - range.start > count {
			if at_byte_limit {
				trace!(
					target: LOG_TARGET,
					"Buffered byte limit prevents splitting upper range for peer {}",
					who,
				);
				return None
			}
			if let Some(BlockRangeState::Downloading { len, .. }) =
				self.blocks.get_mut(&range.start)
			{
				*len = range.end - count - range.start;
			}
			range.start = range.end - count;
			downloading = 0;
		}

		self.peer_requests.insert(who, range.start);
		self.blocks.insert(
			range.start,
			BlockRangeState::Downloading {
				len: range.end - range.start,
				downloading: downloading + 1,
			},
		);
		Some(range)
	}

	/// Get a valid chain of blocks ordered in descending order and ready for importing into
	/// the blockchain.
	/// `from` is the maximum block number for the start of the range that we are interested in,
	/// and `is_known` tells whether we have a block, in the chain or queued for import.
	///
	/// A range is drained only if its lowest block extends the range drained before it or a
	/// block we have. The first range that extends neither is removed instead, and the peer
	/// that sent it is returned with the blocks drained below it. Nothing above it is drained.
	///
	/// The function will return empty Vec if the first block ready is higher than `from`.
	/// For each returned block hash `clear_queued` must be called at some later stage.
	pub fn ready_blocks(
		&mut self,
		from: NumberFor<B>,
		is_known: impl Fn(&B::Hash) -> bool,
	) -> (Vec<BlockData<B>>, Option<PeerId>) {
		let mut ready = Vec::new();

		let mut prev = from;
		let mut prev_hash = None;
		let mut disconnected = None;
		let mut drained_bytes = Vec::new();
		for (&start, range_data) in &mut self.blocks {
			if start > prev {
				break
			}
			let len = match range_data {
				BlockRangeState::Complete { blocks, origin, bytes } => {
					let parent_hash = blocks
						.first()
						.and_then(|b| b.block.header.as_ref())
						.map(|header| header.parent_hash());
					if parent_hash.is_some_and(|parent_hash| {
						Some(parent_hash) != prev_hash.as_ref() && !is_known(parent_hash)
					}) {
						disconnected = Some(start);
						break
					}
					let len = (blocks.len() as u32).into();
					prev = start + len;
					if let Some(BlockData { block, .. }) = blocks.first() {
						self.queued_blocks.insert(block.hash, (start, prev));
					}
					prev_hash = blocks.last().map(|b| b.block.hash);
					drained_bytes.push((*origin, *bytes));
					// Remove all elements from `blocks` and add them to `ready`
					ready.append(blocks);
					len
				},
				BlockRangeState::Queued { .. } => continue,
				_ => break,
			};
			*range_data = BlockRangeState::Queued { len };
		}
		for (origin, bytes) in drained_bytes {
			self.unaccount_bytes(origin, bytes);
		}
		let disconnected_peer = disconnected.and_then(|start| match self.remove_range(&start) {
			Some(BlockRangeState::Complete { blocks, .. }) => {
				let peer = blocks.first().and_then(|b| b.origin);
				debug!(target: LOG_TARGET, "Blocks from #{start} sent by {peer:?} connect to nothing we have");
				peer
			},
			_ => None,
		});
		self.next_ready_block = Some(prev);
		trace!(target: LOG_TARGET, "{} blocks ready for import", ready.len());
		(ready, disconnected_peer)
	}

	pub fn clear_queued(&mut self, hash: &B::Hash) {
		if let Some((from, to)) = self.queued_blocks.remove(hash) {
			let mut block_num = from;
			while block_num < to {
				self.remove_range(&block_num);
				block_num += One::one();
			}
			trace!(target: LOG_TARGET, "Cleared blocks from {:?} to {:?}", from, to);
		}
	}

	pub fn clear_peer_download(&mut self, who: &PeerId) {
		if let Some(start) = self.peer_requests.remove(who) {
			let remove = match self.blocks.get_mut(&start) {
				Some(&mut BlockRangeState::Downloading { ref mut downloading, .. })
					if *downloading > 1 =>
				{
					*downloading -= 1;
					false
				},
				Some(&mut BlockRangeState::Downloading { .. }) => true,
				_ => false,
			};
			if remove {
				self.blocks.remove(&start);
			}
		}
	}

	/// Drop the peer's in-flight download and every unimported complete range it supplied.
	pub fn clear_peer(&mut self, who: &PeerId) {
		self.clear_peer_download(who);
		let to_remove: Vec<_> = self
			.blocks
			.iter()
			.filter_map(|(&start, state)| match state {
				BlockRangeState::Complete { origin, .. } if origin.as_ref() == Some(who) =>
					Some(start),
				_ => None,
			})
			.collect();
		for start in to_remove {
			self.remove_range(&start);
		}
	}
}

#[cfg(test)]
mod test {
	use super::{BlockCollection, BlockData, BlockRangeState};
	use crate::strategy::chain_sync::security_tests::chained_blocks;
	use sc_network_common::sync::message;
	use sc_network_types::PeerId;
	use sp_core::H256;
	use sp_runtime::testing::{Block as RawBlock, MockCallU64, TestXt};

	type Block = RawBlock<TestXt<MockCallU64, ()>>;

	fn is_empty(bc: &BlockCollection<Block>) -> bool {
		bc.blocks.is_empty() &&
			bc.peer_requests.is_empty() &&
			bc.peer_bytes.is_empty() &&
			bc.total_bytes == 0
	}

	fn generate_blocks(n: usize) -> Vec<message::BlockData<Block>> {
		(0..n)
			.map(|_| message::generic::BlockData {
				hash: H256::random(),
				header: None,
				body: None,
				indexed_body: None,
				message_queue: None,
				receipt: None,
				justification: None,
				justifications: None,
			})
			.collect()
	}

	#[test]
	fn create_clear() {
		let mut bc = BlockCollection::new();
		assert!(is_empty(&bc));
		bc.insert(1, generate_blocks(100), PeerId::random());
		assert!(!is_empty(&bc));
		bc.clear();
		assert!(is_empty(&bc));
	}

	#[test]
	fn insert_blocks() {
		let mut bc = BlockCollection::new();
		assert!(is_empty(&bc));
		let peer0 = PeerId::random();
		let peer1 = PeerId::random();
		let peer2 = PeerId::random();

		let blocks = generate_blocks(150);
		assert_eq!(bc.needed_blocks(peer0, 40, 150, 0, 1, 200), Some(1..41));
		assert_eq!(bc.needed_blocks(peer1, 40, 150, 0, 1, 200), Some(41..81));
		assert_eq!(bc.needed_blocks(peer2, 40, 150, 0, 1, 200), Some(81..121));

		bc.clear_peer_download(&peer1);
		bc.insert(41, blocks[41..81].to_vec(), peer1);
		assert_eq!(bc.ready_blocks(1, |_| false).0, vec![]);
		assert_eq!(bc.needed_blocks(peer1, 40, 150, 0, 1, 200), Some(121..151));
		bc.clear_peer_download(&peer0);
		bc.insert(1, blocks[1..11].to_vec(), peer0);

		assert_eq!(bc.needed_blocks(peer0, 40, 150, 0, 1, 200), Some(11..41));
		assert_eq!(
			bc.ready_blocks(1, |_| false).0,
			blocks[1..11]
				.iter()
				.map(|b| BlockData { block: b.clone(), origin: Some(peer0) })
				.collect::<Vec<_>>()
		);

		bc.clear_peer_download(&peer0);
		bc.insert(11, blocks[11..41].to_vec(), peer0);

		let ready = bc.ready_blocks(12, |_| false).0;
		assert_eq!(
			ready[..30],
			blocks[11..41]
				.iter()
				.map(|b| BlockData { block: b.clone(), origin: Some(peer0) })
				.collect::<Vec<_>>()[..]
		);
		assert_eq!(
			ready[30..],
			blocks[41..81]
				.iter()
				.map(|b| BlockData { block: b.clone(), origin: Some(peer1) })
				.collect::<Vec<_>>()[..]
		);

		bc.clear_peer_download(&peer2);
		assert_eq!(bc.needed_blocks(peer2, 40, 150, 80, 1, 200), Some(81..121));
		bc.clear_peer_download(&peer2);
		bc.insert(81, blocks[81..121].to_vec(), peer2);
		bc.clear_peer_download(&peer1);
		bc.insert(121, blocks[121..150].to_vec(), peer1);

		assert_eq!(bc.ready_blocks(80, |_| false).0, vec![]);
		let ready = bc.ready_blocks(81, |_| false).0;
		assert_eq!(
			ready[..40],
			blocks[81..121]
				.iter()
				.map(|b| BlockData { block: b.clone(), origin: Some(peer2) })
				.collect::<Vec<_>>()[..]
		);
		assert_eq!(
			ready[40..],
			blocks[121..150]
				.iter()
				.map(|b| BlockData { block: b.clone(), origin: Some(peer1) })
				.collect::<Vec<_>>()[..]
		);
	}

	#[test]
	fn large_gap() {
		let mut bc: BlockCollection<Block> = BlockCollection::new();
		bc.blocks.insert(100, BlockRangeState::Downloading { len: 128, downloading: 1 });
		let blocks = generate_blocks(10)
			.into_iter()
			.map(|b| BlockData { block: b, origin: None })
			.collect();
		bc.blocks
			.insert(114305, BlockRangeState::Complete { blocks, origin: None, bytes: 0 });

		let peer0 = PeerId::random();
		assert_eq!(bc.needed_blocks(peer0, 128, 10000, 0, 1, 200), Some(1..100));
		assert_eq!(bc.needed_blocks(peer0, 128, 10000, 0, 1, 200), None); // too far ahead
		assert_eq!(
			bc.needed_blocks(peer0, 128, 10000, 0, 1, 200000),
			Some(100 + 128..100 + 128 + 128)
		);
	}

	#[test]
	fn no_duplicate_requests_on_fork() {
		let mut bc = BlockCollection::new();
		assert!(is_empty(&bc));
		let peer = PeerId::random();

		let blocks = generate_blocks(10);

		// count = 5, peer_best = 50, common = 39, max_parallel = 0, max_ahead = 200
		assert_eq!(bc.needed_blocks(peer, 5, 50, 39, 0, 200), Some(40..45));

		// got a response on the request for `40..45`
		bc.clear_peer_download(&peer);
		bc.insert(40, blocks[..5].to_vec(), peer);

		// our "node" started on a fork, with its current best = 47, which is > common
		let ready = bc.ready_blocks(48, |_| false).0;
		assert_eq!(
			ready,
			blocks[..5]
				.iter()
				.map(|b| BlockData { block: b.clone(), origin: Some(peer) })
				.collect::<Vec<_>>()
		);

		assert_eq!(bc.needed_blocks(peer, 5, 50, 39, 0, 200), Some(45..50));
	}

	#[test]
	fn clear_queued_subsequent_ranges() {
		let mut bc = BlockCollection::new();
		assert!(is_empty(&bc));
		let peer = PeerId::random();

		let blocks = generate_blocks(10);

		// Request 2 ranges
		assert_eq!(bc.needed_blocks(peer, 5, 50, 39, 0, 200), Some(40..45));
		assert_eq!(bc.needed_blocks(peer, 5, 50, 39, 0, 200), Some(45..50));

		// got a response on the request for `40..50`
		bc.clear_peer_download(&peer);
		bc.insert(40, blocks.to_vec(), peer);

		// request any blocks starting from 1000 or lower.
		let ready = bc.ready_blocks(1000, |_| false).0;
		assert_eq!(
			ready,
			blocks
				.iter()
				.map(|b| BlockData { block: b.clone(), origin: Some(peer) })
				.collect::<Vec<_>>()
		);

		bc.clear_queued(&blocks[0].hash);
		assert!(bc.blocks.is_empty());
		assert!(bc.queued_blocks.is_empty());
	}

	#[test]
	fn downloaded_range_is_requested_from_max_parallel_peers() {
		let mut bc = BlockCollection::new();
		assert!(is_empty(&bc));

		let count = 5;
		// identical ranges requested from 2 peers
		let max_parallel = 2;
		let max_ahead = 200;

		let peer1 = PeerId::random();
		let peer2 = PeerId::random();
		let peer3 = PeerId::random();

		// common for all peers
		let best = 100;
		let common = 10;

		assert_eq!(
			bc.needed_blocks(peer1, count, best, common, max_parallel, max_ahead),
			Some(11..16)
		);
		assert_eq!(
			bc.needed_blocks(peer2, count, best, common, max_parallel, max_ahead),
			Some(11..16)
		);
		assert_eq!(
			bc.needed_blocks(peer3, count, best, common, max_parallel, max_ahead),
			Some(16..21)
		);
	}
	#[test]
	fn downloaded_range_not_requested_from_peers_with_higher_common_number() {
		// A peer connects with a common number falling behind our best number
		// (either a fork or lagging behind).
		// We request a range from this peer starting at its common number + 1.
		// Even though we have less than `max_parallel` downloads, we do not request
		// this range from peers with a common number above the start of this range.

		let mut bc = BlockCollection::new();
		assert!(is_empty(&bc));

		let count = 5;
		let max_parallel = 2;
		let max_ahead = 200;

		let peer1 = PeerId::random();
		let peer1_best = 20;
		let peer1_common = 10;

		// `peer2` has first different above the start of the range downloaded from `peer1`
		let peer2 = PeerId::random();
		let peer2_best = 20;
		let peer2_common = 11; // first_different = 12

		assert_eq!(
			bc.needed_blocks(peer1, count, peer1_best, peer1_common, max_parallel, max_ahead),
			Some(11..16),
		);
		assert_eq!(
			bc.needed_blocks(peer2, count, peer2_best, peer2_common, max_parallel, max_ahead),
			Some(16..21),
		);
	}

	#[test]
	fn gap_above_common_number_requested() {
		let mut bc = BlockCollection::new();
		assert!(is_empty(&bc));

		let count = 5;
		let best = 30;
		// We need at least 3 ranges requested to have a gap, so to minimize the number of peers
		// set `max_parallel = 1`
		let max_parallel = 1;
		let max_ahead = 200;

		let peer1 = PeerId::random();
		let peer2 = PeerId::random();
		let peer3 = PeerId::random();

		let common = 10;
		assert_eq!(
			bc.needed_blocks(peer1, count, best, common, max_parallel, max_ahead),
			Some(11..16),
		);
		assert_eq!(
			bc.needed_blocks(peer2, count, best, common, max_parallel, max_ahead),
			Some(16..21),
		);
		assert_eq!(
			bc.needed_blocks(peer3, count, best, common, max_parallel, max_ahead),
			Some(21..26),
		);

		// For some reason there is now a gap at 16..21. We just disconnect `peer2`, but it might
		// also happen that 16..21 received first and got imported if our best is actually >= 15.
		bc.clear_peer_download(&peer2);

		// Some peer connects with common number below the gap. The gap is requested from it.
		assert_eq!(
			bc.needed_blocks(peer2, count, best, common, max_parallel, max_ahead),
			Some(16..21),
		);
	}

	#[test]
	fn gap_below_common_number_not_requested() {
		let mut bc = BlockCollection::new();
		assert!(is_empty(&bc));

		let count = 5;
		let best = 30;
		// We need at least 3 ranges requested to have a gap, so to minimize the number of peers
		// set `max_parallel = 1`
		let max_parallel = 1;
		let max_ahead = 200;

		let peer1 = PeerId::random();
		let peer2 = PeerId::random();
		let peer3 = PeerId::random();

		let common = 10;
		assert_eq!(
			bc.needed_blocks(peer1, count, best, common, max_parallel, max_ahead),
			Some(11..16),
		);
		assert_eq!(
			bc.needed_blocks(peer2, count, best, common, max_parallel, max_ahead),
			Some(16..21),
		);
		assert_eq!(
			bc.needed_blocks(peer3, count, best, common, max_parallel, max_ahead),
			Some(21..26),
		);

		// For some reason there is now a gap at 16..21. We just disconnect `peer2`, but it might
		// also happen that 16..21 received first and got imported if our best is actually >= 15.
		bc.clear_peer_download(&peer2);

		// Some peer connects with common number above the gap. The gap is not requested from it.
		let common = 23;
		assert_eq!(
			bc.needed_blocks(peer2, count, best, common, max_parallel, max_ahead),
			Some(26..31), // not 16..21
		);
	}

	#[test]
	fn range_at_the_end_above_common_number_requested() {
		let mut bc = BlockCollection::new();
		assert!(is_empty(&bc));

		let count = 5;
		let best = 30;
		let max_parallel = 1;
		let max_ahead = 200;

		let peer1 = PeerId::random();
		let peer2 = PeerId::random();

		let common = 10;
		assert_eq!(
			bc.needed_blocks(peer1, count, best, common, max_parallel, max_ahead),
			Some(11..16),
		);
		assert_eq!(
			bc.needed_blocks(peer2, count, best, common, max_parallel, max_ahead),
			Some(16..21),
		);
	}

	#[test]
	fn range_at_the_end_below_common_number_not_requested() {
		let mut bc = BlockCollection::new();
		assert!(is_empty(&bc));

		let count = 5;
		let best = 30;
		let max_parallel = 1;
		let max_ahead = 200;

		let peer1 = PeerId::random();
		let peer2 = PeerId::random();

		let common = 10;
		assert_eq!(
			bc.needed_blocks(peer1, count, best, common, max_parallel, max_ahead),
			Some(11..16),
		);

		let common = 20;
		assert_eq!(
			bc.needed_blocks(peer2, count, best, common, max_parallel, max_ahead),
			Some(21..26), // not 16..21
		);
	}

	#[test]
	fn needed_blocks_handles_max_peer_best_without_panicking() {
		let mut bc = BlockCollection::<Block>::new();
		let peer = PeerId::random();

		// A peer advertising the maximum possible best block number must not overflow when
		// cropping the request range to the peer's best, nor produce an empty range.
		assert_eq!(bc.needed_blocks(peer, 40, u64::MAX, 0, 1, 200), Some(1..41));
	}

	fn ready_hashes(bc: &mut BlockCollection<Block>, from: u64) -> Vec<H256> {
		bc.ready_blocks(from, |_| false).0.iter().map(|b| b.block.hash).collect()
	}

	fn hashes(blocks: &[message::BlockData<Block>]) -> Vec<H256> {
		blocks.iter().map(|b| b.hash).collect()
	}

	#[test]
	fn range_connecting_to_nothing_we_have_is_dropped_and_its_sender_returned() {
		let mut bc = BlockCollection::<Block>::new();
		let peer = PeerId::random();
		let _ = bc.needed_blocks(peer, 10, 100, 0, 1, 200);
		bc.clear_peer_download(&peer);
		bc.insert(1, chained_blocks(H256::random(), 10, 10), peer);

		assert_eq!(bc.ready_blocks(1, |_| false), (vec![], Some(peer)));
		assert!(is_empty(&bc));
		assert_eq!(bc.needed_blocks(peer, 10, 100, 0, 1, 200), Some(1..11));
	}

	#[test]
	fn range_extending_a_block_we_have_is_drained() {
		let mut bc = BlockCollection::<Block>::new();
		let peer = PeerId::random();
		let parent = H256::random();
		bc.insert(1, chained_blocks(parent, 10, 10), peer);

		let (ready, disconnected) = bc.ready_blocks(1, |hash| *hash == parent);
		assert_eq!((ready.len(), disconnected), (10, None));
	}

	#[test]
	fn range_not_extending_the_range_below_it_is_dropped_after_that_range_is_drained() {
		let mut bc = BlockCollection::<Block>::new();
		let honest = PeerId::random();
		let forger = PeerId::random();
		let best = H256::random();
		let lower = chained_blocks(best, 10, 10);
		bc.insert(1, lower.clone(), honest);
		bc.insert(11, chained_blocks(H256::random(), 20, 10), forger);

		let (ready, disconnected) = bc.ready_blocks(1, |hash| *hash == best);
		assert!(ready.iter().map(|b| b.block.hash).eq(hashes(&lower)));
		assert_eq!(disconnected, Some(forger));
		assert_eq!(bc.needed_blocks(forger, 10, 100, 10, 1, 200), Some(11..21));
	}

	/// Several peers download the same range. A copy arriving after the range was queued
	/// replaces it, so it is checked like any other range rather than trusted for being low.
	#[test]
	fn late_copy_of_a_queued_range_is_checked() {
		let mut bc = BlockCollection::<Block>::new();
		let honest = PeerId::random();
		let forger = PeerId::random();
		let best = H256::random();
		let _ = bc.needed_blocks(honest, 10, 100, 0, 5, 200);
		let _ = bc.needed_blocks(forger, 10, 100, 0, 5, 200);
		let lower = chained_blocks(best, 10, 10);
		bc.clear_peer_download(&honest);
		bc.insert(1, lower.clone(), honest);
		assert_eq!(bc.ready_blocks(1, |hash| *hash == best).0.len(), 10);

		bc.clear_peer_download(&forger);
		bc.insert(1, chained_blocks(H256::random(), 10, 10), forger);
		let known = hashes(&lower);
		assert_eq!(bc.ready_blocks(11, |hash| known.contains(hash)), (vec![], Some(forger)));
	}

	/// Blocks 1 to 64 are downloaded from two peers, and `peer0` could only fit the top 57 in its
	/// response.
	fn shared_range_truncated_by_peer0(
	) -> (BlockCollection<Block>, Vec<message::BlockData<Block>>, PeerId, PeerId) {
		let mut bc = BlockCollection::new();
		let (peer0, peer1) = (PeerId::random(), PeerId::random());
		let blocks = generate_blocks(65);

		assert_eq!(bc.needed_blocks(peer0, 64, 1000, 0, 5, 200), Some(1..65));
		assert_eq!(bc.needed_blocks(peer1, 64, 1000, 0, 5, 200), Some(1..65));
		bc.clear_peer_download(&peer0);
		bc.insert(8, blocks[8..65].to_vec(), peer0);

		(bc, blocks, peer0, peer1)
	}

	#[test]
	fn truncated_response_shrinks_a_shared_range_to_the_missing_blocks() {
		let (mut bc, blocks, peer0, peer1) = shared_range_truncated_by_peer0();
		let peer2 = PeerId::random();

		assert_eq!(bc.ready_blocks(1, |_| false).0, vec![]);
		assert_eq!(bc.needed_blocks(peer0, 64, 1000, 0, 5, 200), Some(1..8));
		assert_eq!(bc.needed_blocks(peer2, 64, 1000, 0, 5, 200), Some(1..8));

		// The in-flight request of `peer1` for the whole range gets the same truncated response.
		bc.clear_peer_download(&peer1);
		bc.insert(8, blocks[8..65].to_vec(), peer1);
		assert_eq!(bc.needed_blocks(peer1, 64, 1000, 0, 5, 200), Some(1..8));

		bc.clear_peer_download(&peer2);
		bc.insert(1, blocks[1..8].to_vec(), peer2);
		assert_eq!(ready_hashes(&mut bc, 1), hashes(&blocks[1..65]));

		// The other holders of the missing blocks have nothing left to release.
		bc.clear_peer_download(&peer0);
		bc.clear_peer_download(&peer1);
		assert_eq!(bc.needed_blocks(peer0, 64, 1000, 64, 5, 200), Some(65..129));
	}

	#[test]
	fn response_truncated_again_shrinks_the_range_further() {
		let (mut bc, blocks, peer0, _) = shared_range_truncated_by_peer0();

		assert_eq!(bc.needed_blocks(peer0, 64, 1000, 0, 5, 200), Some(1..8));
		bc.clear_peer_download(&peer0);
		bc.insert(5, blocks[5..8].to_vec(), peer0);

		assert_eq!(bc.needed_blocks(peer0, 64, 1000, 0, 5, 200), Some(1..5));
		bc.clear_peer_download(&peer0);
		bc.insert(1, blocks[1..5].to_vec(), peer0);
		assert_eq!(ready_hashes(&mut bc, 1), hashes(&blocks[1..65]));
	}

	#[test]
	fn shrunk_range_is_released_with_its_last_holder() {
		let (mut bc, _, peer0, peer1) = shared_range_truncated_by_peer0();

		// With one download per range the missing blocks stay reserved for `peer1`.
		assert_eq!(bc.needed_blocks(peer0, 64, 1000, 0, 1, 200), Some(65..129));
		bc.clear_peer_download(&peer1);
		assert_eq!(bc.needed_blocks(peer1, 64, 1000, 0, 1, 200), Some(1..8));
	}

	#[test]
	fn truncated_response_from_the_only_holder_leaves_other_ranges_alone() {
		let mut bc = BlockCollection::<Block>::new();
		let (peer0, peer1) = (PeerId::random(), PeerId::random());
		let blocks = generate_blocks(129);

		assert_eq!(bc.needed_blocks(peer0, 64, 1000, 0, 1, 200), Some(1..65));
		assert_eq!(bc.needed_blocks(peer1, 64, 1000, 0, 1, 200), Some(65..129));
		bc.clear_peer_download(&peer1);
		bc.insert(72, blocks[72..129].to_vec(), peer1);

		assert_eq!(bc.needed_blocks(peer1, 64, 1000, 0, 1, 200), Some(65..72));
		assert_eq!(bc.needed_blocks(PeerId::random(), 64, 1000, 0, 2, 200), Some(1..65));
	}

	/// Blocks 1 to 64 are being downloaded by `peer0` when `peer1`, asking for 32 blocks,
	/// takes the top half of that range as its own.
	fn range_split_by_a_smaller_request(
	) -> (BlockCollection<Block>, Vec<message::BlockData<Block>>, PeerId, PeerId) {
		let mut bc = BlockCollection::new();
		let (peer0, peer1) = (PeerId::random(), PeerId::random());
		let blocks = generate_blocks(65);

		assert_eq!(bc.needed_blocks(peer0, 64, 1000, 0, 5, 200), Some(1..65));
		assert_eq!(bc.needed_blocks(peer1, 32, 1000, 0, 5, 200), Some(33..65));
		assert_eq!(bc.needed_blocks(PeerId::random(), 32, 1000, 0, 5, 200), Some(1..33));

		(bc, blocks, peer0, peer1)
	}

	/// `peer0` answers its whole request first: the split-off range is still outstanding, so
	/// the response fills it and `peer1`'s later answer has nothing to add.
	#[test]
	fn full_response_fills_a_split_off_range_still_being_downloaded() {
		let (mut bc, blocks, peer0, peer1) = range_split_by_a_smaller_request();

		bc.clear_peer_download(&peer0);
		bc.insert(1, blocks[1..65].to_vec(), peer0);
		assert_eq!(ready_hashes(&mut bc, 1), hashes(&blocks[1..65]));

		bc.clear_peer_download(&peer1);
		bc.insert(33, blocks[33..65].to_vec(), peer1);
		assert_eq!(ready_hashes(&mut bc, 65), vec![]);
		assert_eq!(bc.needed_blocks(peer1, 64, 1000, 64, 5, 200), Some(65..129));
	}

	/// `peer1` answers first: `peer0`'s response then stops below the complete range.
	#[test]
	fn full_response_stops_below_a_split_off_range_already_complete() {
		let (mut bc, blocks, peer0, peer1) = range_split_by_a_smaller_request();

		bc.clear_peer_download(&peer1);
		bc.insert(33, blocks[33..65].to_vec(), peer1);
		assert_eq!(ready_hashes(&mut bc, 1), vec![]);

		bc.clear_peer_download(&peer0);
		bc.insert(1, blocks[1..65].to_vec(), peer0);
		assert_eq!(ready_hashes(&mut bc, 1), hashes(&blocks[1..65]));
	}

	fn sized_blocks(n: usize, payload_bytes: usize) -> Vec<message::BlockData<Block>> {
		(0..n)
			.map(|_| message::generic::BlockData {
				hash: H256::random(),
				header: None,
				body: None,
				indexed_body: None,
				message_queue: None,
				receipt: Some(vec![0u8; payload_bytes]),
				justification: None,
				justifications: None,
			})
			.collect()
	}

	#[test]
	fn per_peer_byte_limit_gates_upper_ranges_and_evicts_overshoot() {
		let unit = super::block_memory_size::<Block>(&sized_blocks(1, 1024)[0]);
		let soft_per_peer = unit * 2;
		let hard_per_peer = unit * 3;
		let mut bc = BlockCollection::<Block>::with_byte_limits(
			soft_per_peer,
			hard_per_peer,
			unit * 6,
			unit * 8,
		);
		let holder = PeerId::random();
		let attacker = PeerId::random();

		// Lowest range is being downloaded by `holder`; `attacker` fills upper ranges.
		assert_eq!(bc.needed_blocks(holder, 10, 1000, 0, 1, 200), Some(1..11));
		assert_eq!(bc.needed_blocks(attacker, 10, 1000, 0, 1, 200), Some(11..21));
		bc.clear_peer_download(&attacker);
		bc.insert(20, sized_blocks(1, 1024), attacker);
		assert_eq!(bc.peer_buffered_bytes(&attacker), unit);

		assert_eq!(bc.needed_blocks(attacker, 10, 1000, 0, 1, 200), Some(11..20));
		bc.clear_peer_download(&attacker);
		bc.insert(19, sized_blocks(1, 1024), attacker);
		assert_eq!(bc.peer_buffered_bytes(&attacker), soft_per_peer);

		// At its soft watermark, the peer is refused further upper ranges.
		assert_eq!(bc.needed_blocks(attacker, 10, 1000, 0, 1, 200), None);
		// An extra in-flight range fits up to the hard cap without eviction; pushing past hard
		// evicts the highest upper range back within the hard cap.
		bc.insert(18, sized_blocks(1, 1024), attacker);
		assert_eq!(bc.peer_buffered_bytes(&attacker), hard_per_peer);
		bc.insert(17, sized_blocks(1, 1024), attacker);
		assert!(bc.peer_buffered_bytes(&attacker) <= hard_per_peer);
		assert!(!bc.blocks.contains_key(&20));

		// The lowest missing range is still handed out so syncing cannot deadlock.
		bc.clear_peer_download(&holder);
		assert_eq!(bc.needed_blocks(attacker, 10, 1000, 0, 1, 200), Some(1..11));
	}

	#[test]
	fn non_multiple_byte_cap_does_not_thrash_evict_and_rerequest() {
		let unit = super::block_memory_size::<Block>(&sized_blocks(1, 1024)[0]);
		// Response size is 3 units; hard caps (5 and 8 units) are not multiples of 3.
		// Hysteresis keeps soft <= hard - response_size so eviction never re-opens scheduling.
		let response_size = unit * 3;
		let soft_per_peer = unit * 2;
		let hard_per_peer = unit * 5;
		let soft_total = unit * 5;
		let hard_total = unit * 8;
		let mut bc = BlockCollection::<Block>::with_byte_limits(
			soft_per_peer,
			hard_per_peer,
			soft_total,
			hard_total,
		);
		let holder = PeerId::random();
		let peer_a = PeerId::random();
		let peer_b = PeerId::random();

		assert_eq!(bc.needed_blocks(holder, 10, 1000, 0, 1, 200), Some(1..11));

		// `peer_a` receives a 3-unit response, crossing its 2-unit soft watermark while staying
		// below its 5-unit hard cap — no eviction and no further upper range is assigned.
		let range_a = bc.needed_blocks(peer_a, 10, 1000, 0, 1, 200).unwrap();
		bc.clear_peer_download(&peer_a);
		bc.insert(range_a.start, sized_blocks(3, 1024), peer_a);
		assert_eq!(bc.peer_buffered_bytes(&peer_a), response_size);
		assert_eq!(bc.needed_blocks(peer_a, 10, 1000, 0, 1, 200), None);

		// Even if an overshoot occurs globally (e.g. concurrent in-flight responses), eviction
		// leaves `total_bytes >= soft_total`, so `needed_blocks` does not re-request the evicted
		// range in a loop.
		let range_b1 = bc.needed_blocks(peer_b, 10, 1000, 0, 1, 200).unwrap();
		bc.clear_peer_download(&peer_b);
		bc.insert(range_b1.start, sized_blocks(3, 1024), peer_b);
		assert_eq!(bc.buffered_bytes(), unit * 6);
		assert_eq!(bc.needed_blocks(PeerId::random(), 10, 1000, 0, 1, 200), None);

		// Force a global overshoot of 9 > 8 units; evicting one 3-unit range lands at 6 >= 5.
		bc.insert(51, sized_blocks(3, 1024), PeerId::random());
		assert_eq!(bc.buffered_bytes(), unit * 6);
		assert_eq!(bc.needed_blocks(PeerId::random(), 10, 1000, 0, 1, 200), None);
	}

	#[test]
	fn unclaimed_lower_gap_still_allows_evicting_buffered_upper_range() {
		let unit = super::block_memory_size::<Block>(&sized_blocks(1, 1024)[0]);
		let mut bc = BlockCollection::<Block>::with_byte_limits(unit, unit * 2, unit * 4, unit * 8);
		let holder = PeerId::random();
		let peer = PeerId::random();

		bc.set_next_ready_block(1);
		assert_eq!(bc.needed_blocks(holder, 10, 1000, 0, 1, 200), Some(1..11));
		bc.insert(11, sized_blocks(2, 1024), peer);
		assert_eq!(bc.peer_buffered_bytes(&peer), unit * 2);

		// `holder` disconnects before delivering 1..11, leaving an unclaimed lower gap.
		bc.clear_peer_download(&holder);
		assert!(!bc.blocks.contains_key(&1));

		// Range 11..13 is now the sole entry in `self.blocks`, yet still sits above the
		// unclaimed 1..11 gap, so inserting an oversized upper range evicts it instead of
		// treating the lowest buffered range as unevictable.
		bc.clear_peer(&peer);
		bc.insert(11, sized_blocks(3, 1024), peer);
		assert_eq!(bc.peer_buffered_bytes(&peer), 0);
		assert!(!bc.blocks.contains_key(&11));
	}

	#[test]
	fn total_byte_limit_evicts_heaviest_peer_upper_range_first() {
		let unit = super::block_memory_size::<Block>(&sized_blocks(1, 1024)[0]);
		let mut bc =
			BlockCollection::<Block>::with_byte_limits(unit * 4, unit * 4, unit * 3, unit * 3);
		let holder = PeerId::random();
		let honest = PeerId::random();
		let heavy = PeerId::random();

		assert_eq!(bc.needed_blocks(holder, 10, 1000, 0, 1, 200), Some(1..11));
		bc.insert(11, sized_blocks(1, 1024), honest);
		bc.insert(21, sized_blocks(1, 1024), heavy);
		bc.insert(31, sized_blocks(1, 1024), heavy);
		assert_eq!(bc.buffered_bytes(), unit * 3);

		// Pushing total bytes over the cap evicts the heaviest peer's highest upper range first.
		bc.insert(41, sized_blocks(1, 1024), heavy);
		assert!(bc.buffered_bytes() <= unit * 3);
		assert!(bc.blocks.contains_key(&11));
		assert!(!bc.blocks.contains_key(&41));
	}

	#[test]
	fn clear_peer_frees_unimported_complete_ranges_and_accounting() {
		let mut bc = BlockCollection::<Block>::new();
		let attacker = PeerId::random();
		let honest = PeerId::random();

		assert_eq!(bc.needed_blocks(attacker, 10, 1000, 0, 1, 200), Some(1..11));
		bc.insert(20, sized_blocks(2, 1024), attacker);
		bc.insert(30, sized_blocks(1, 1024), honest);
		let honest_bytes = bc.peer_buffered_bytes(&honest);
		assert!(bc.peer_buffered_bytes(&attacker) > 0);

		bc.clear_peer(&attacker);
		assert_eq!(bc.peer_buffered_bytes(&attacker), 0);
		assert!(!bc.peer_bytes.contains_key(&attacker));
		assert!(!bc.blocks.contains_key(&1));
		assert!(!bc.blocks.contains_key(&20));
		assert!(bc.blocks.contains_key(&30));
		assert_eq!(bc.buffered_bytes(), honest_bytes);
	}

	#[test]
	fn ready_blocks_and_disconnected_range_unaccount_bytes() {
		let mut bc = BlockCollection::<Block>::new();
		let peer = PeerId::random();
		let genesis = H256::random();
		let chain = chained_blocks(genesis, 5, 5);
		let disconnected = chained_blocks(H256::random(), 7, 2);

		bc.insert(1, chain.clone(), peer);
		bc.insert(6, disconnected, peer);
		assert!(bc.buffered_bytes() > 0);

		let (ready, bad_peer) = bc.ready_blocks(1, |hash| *hash == genesis);
		assert_eq!(ready.len(), 5);
		assert_eq!(bad_peer, Some(peer));
		assert_eq!(bc.buffered_bytes(), 0);
		assert_eq!(bc.peer_buffered_bytes(&peer), 0);
	}
}
