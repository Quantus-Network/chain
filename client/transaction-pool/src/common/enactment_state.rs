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

//! Substrate transaction pool implementation.

use crate::LOG_TARGET;
use sc_transaction_pool_api::ChainEvent;
use sp_blockchain::{HashAndNumber, TreeRoute};
use sp_runtime::traits::{Block as BlockT, NumberFor, One, Saturating};
use tracing::{debug, trace};

/// The threshold since the last update where we will skip any maintenance for blocks.
///
/// This includes tracking re-orgs and sending out certain notifications. In general this shouldn't
/// happen and may only happen when the node is doing a full sync.
const SKIP_MAINTENANCE_THRESHOLD: u16 = 20;

/// Helper struct for keeping track of the current state of processed new best
/// block and finalized events. The main purpose of keeping track of this state
/// is to figure out which phases (enactment / finalization) of transaction pool
/// maintenance are needed.
///
/// Example: given the following chain:
///
///   B1-C1-D1-E1
///  /
/// A
///  \
///   B2-C2-D2-E2
///
/// the list presents scenarios and expected behavior for sequence of `NewBestBlock` (`nbb`)
/// and `Finalized` (`f`) events. true/false means if enactiment is required:
///
/// - `nbb(C1)`, `f(C1)` -> false (enactment was already performed in `nbb(C1))`
/// - `f(C1)`, `nbb(C1)` -> false (enactment was already performed in `f(C1))`
/// - `f(C1)`, `nbb(D2)` -> false (enactment was already performed in `f(C1)`,
/// we should not retract finalized block)
/// - `f(C1)`, `f(C2)`, `nbb(C1)` -> false
/// - `nbb(C1)`, `nbb(C2)` -> true (switching fork is OK)
/// - `nbb(B1)`, `nbb(B2)` -> true
/// - `nbb(B1)`, `nbb(C1)`, `f(C1)` -> false (enactment was already performed in `nbb(B1)`)
/// - `nbb(C1)`, `f(B1)` -> false (enactment was already performed in `nbb(B2)`)
pub struct EnactmentState<Block>
where
	Block: BlockT,
{
	recent_best_block: Block::Hash,
	recent_finalized_block: Block::Hash,
}

/// Enactment action that should be performed after processing the `ChainEvent`
#[derive(Debug)]
pub enum EnactmentAction<Block: BlockT> {
	/// Both phases of maintenance shall be skipped
	Skip,
	/// Both phases of maintenance shall be performed, but the enacted blocks shall not be
	/// pruned. The route to a block that is too far to compute one holds only that block.
	HandleRetraction(TreeRoute<Block>),
	/// Both phases of maintenance shall be performed
	HandleEnactment(TreeRoute<Block>),
	/// Enactment phase of maintenance shall be skipped
	HandleFinalization,
}

impl<Block> EnactmentState<Block>
where
	Block: BlockT,
{
	/// Returns a new `EnactmentState` initialized with the given parameters.
	pub fn new(recent_best_block: Block::Hash, recent_finalized_block: Block::Hash) -> Self {
		EnactmentState { recent_best_block, recent_finalized_block }
	}

	/// Returns the recently finalized block.
	pub fn recent_finalized_block(&self) -> Block::Hash {
		self.recent_finalized_block
	}

	/// Updates the state according to the given `ChainEvent`, returning
	/// `Some(tree_route)` with a tree route including the blocks that need to
	/// be enacted/retracted. If no enactment is needed then `None` is returned.
	///
	/// `number_to_hash` gives the hash of the block of the best chain at a height.
	pub fn update<TreeRouteF, BlockNumberF, BlockHashF>(
		&mut self,
		event: &ChainEvent<Block>,
		tree_route: &TreeRouteF,
		hash_to_number: &BlockNumberF,
		number_to_hash: &BlockHashF,
	) -> Result<EnactmentAction<Block>, String>
	where
		TreeRouteF: Fn(Block::Hash, Block::Hash) -> Result<TreeRoute<Block>, String>,
		BlockNumberF: Fn(Block::Hash) -> Result<Option<NumberFor<Block>>, String>,
		BlockHashF: Fn(NumberFor<Block>) -> Result<Option<Block::Hash>, String>,
	{
		let new_hash = event.hash();
		let finalized = event.is_finalized();

		let numbers = match (hash_to_number(new_hash), hash_to_number(self.recent_best_block)) {
			(Ok(Some(new)), Ok(Some(current))) => Some((new, current)),
			_ => None,
		};

		// Finality is notified apart from best blocks and can come first. The pool must not
		// then go to the best blocks up to the finalized one.
		let behind_finalized = !finalized &&
			matches!(
				(numbers, hash_to_number(self.recent_finalized_block)),
				(Some((new, _)), Ok(Some(finalized))) if new <= finalized
			);
		if behind_finalized {
			trace!(target: LOG_TARGET, ?new_hash, "skip maintain: best block behind finalized");
			return Ok(EnactmentAction::Skip);
		}

		// do not proceed with txpool maintain if block distance is too high. The
		// absolute height distance is a lower bound on the tree route length, so this
		// cheaply rejects deep forward jumps (full sync) and deep backward reorgs
		// without computing the route. A finalized block at or below the best height is
		// exempt: it may be an ancestor of the best block, which only the route can tell.
		let skip_maintenance = numbers.map_or(true, |(new, current)| {
			!(finalized && new <= current) &&
				new.saturating_sub(current).max(current.saturating_sub(new)) >
					SKIP_MAINTENANCE_THRESHOLD.into()
		});

		if skip_maintenance {
			debug!(target: LOG_TARGET, "skip maintain: tree_route would be too long");
			return Ok(match numbers {
				Some((number, _)) if !finalized => self.handle_retraction(
					event,
					TreeRoute::new(vec![HashAndNumber { hash: new_hash, number }], 0)?,
					number_to_hash,
				),
				_ => {
					self.force_update(event);
					EnactmentAction::Skip
				},
			});
		}

		// block was already finalized
		if self.recent_finalized_block == new_hash {
			trace!(target: LOG_TARGET, "handle_enactment: block already finalized");
			return Ok(EnactmentAction::Skip);
		}

		// compute actual tree route from best_block to notified block, and use
		// it instead of tree_route provided with event
		let tree_route = tree_route(self.recent_best_block, new_hash)?;

		// check if recently finalized block is on retracted path. this could be
		// happening if we first received a finalization event and then a new
		// best event for some old stale best head.
		let retracts_finalized =
			tree_route.retracted().iter().any(|x| x.hash == self.recent_finalized_block);

		// The block-number check above cannot see deep same-height fork transitions
		// (the height delta is zero while the route through the common ancestor may be
		// arbitrarily long), so also bound the length of the actual route before the
		// pools do per-block prune work on it. A switch to the tip of the best chain that
		// is skipped here still has its retraction handled.
		let route_len = tree_route.enacted().len() + tree_route.retracted().len();
		// A finalized ancestor of the best block needs no such work, and its watchers are
		// only told about finality here, so it is handled however long the route is.
		let finalizes_ancestor_of_best = finalized && tree_route.enacted().is_empty();
		if route_len > SKIP_MAINTENANCE_THRESHOLD as usize && !finalizes_ancestor_of_best {
			debug!(target: LOG_TARGET, route_len, "skip maintain: tree_route too long");
			return Ok(if finalized || retracts_finalized {
				self.force_update(event);
				EnactmentAction::Skip
			} else {
				self.handle_retraction(event, tree_route, number_to_hash)
			});
		}

		trace!(
			target: LOG_TARGET,
			?new_hash,
			?finalized,
			common_block = ?tree_route.common_block(),
			last_block = ?tree_route.last(),
			best_block = ?self.recent_best_block,
			finalized_block = ?self.recent_finalized_block,
			"resolve hash"
		);

		if retracts_finalized {
			trace!(
				target: LOG_TARGET,
				recent_finalized_block = ?self.recent_finalized_block,
				?new_hash,
				"Recently finalized block would be retracted by ChainEvent, skipping"
			);
			return Ok(EnactmentAction::Skip);
		}

		if finalized {
			self.recent_finalized_block = new_hash;

			// if there are no enacted blocks in best_block -> hash tree_route,
			// it means that block being finalized was already enacted (this
			// case also covers best_block == new_hash), recent_best_block
			// remains valid.
			if tree_route.enacted().is_empty() {
				trace!(target: LOG_TARGET, "handle_enactment: no newly enacted blocks since recent best block");
				return Ok(EnactmentAction::HandleFinalization);
			}

			// otherwise enacted finalized block becomes best block...
		}

		self.recent_best_block = new_hash;

		Ok(EnactmentAction::HandleEnactment(tree_route))
	}

	/// Moves the best block to the last block of `tree_route`, whose blocks are not pruned, if
	/// that block is the tip of the best chain. Skips the best block `event` otherwise.
	///
	/// The pool revalidates what it holds at a block that it reaches without pruning. At a
	/// block that another has followed on the best chain, it would drop the transactions that
	/// are only valid since. A block that has left the best chain may be on a fork that
	/// finality has left behind.
	fn handle_retraction<BlockHashF>(
		&mut self,
		event: &ChainEvent<Block>,
		tree_route: TreeRoute<Block>,
		number_to_hash: &BlockHashF,
	) -> EnactmentAction<Block>
	where
		BlockHashF: Fn(NumberFor<Block>) -> Result<Option<Block::Hash>, String>,
	{
		let is_best_chain_tip = tree_route.last().is_some_and(|block| {
			number_to_hash(block.number) == Ok(Some(block.hash)) &&
				number_to_hash(block.number + One::one()) == Ok(None)
		});
		if !is_best_chain_tip {
			return EnactmentAction::Skip;
		}

		self.force_update(event);
		EnactmentAction::HandleRetraction(tree_route)
	}

	/// Forces update of the state according to the given `ChainEvent`. Intended to be used as a
	/// fallback when tree_route cannot be computed.
	pub fn force_update(&mut self, event: &ChainEvent<Block>) {
		match event {
			ChainEvent::NewBestBlock { hash, .. } => self.recent_best_block = *hash,
			ChainEvent::Finalized { hash, .. } => self.recent_finalized_block = *hash,
		};
		trace!(
			target: LOG_TARGET,
			recent_best_block = ?self.recent_best_block,
			recent_finalized_block = ?self.recent_finalized_block,
			"forced update"
		);
	}
}

#[cfg(all(test, feature = "test-helpers"))]
mod enactment_state_tests {
	use super::{EnactmentAction, EnactmentState};
	use sc_transaction_pool_api::ChainEvent;
	use sp_blockchain::{HashAndNumber, TreeRoute};
	use sp_runtime::traits::NumberFor;
	use std::sync::Arc;
	use substrate_test_runtime_client::runtime::{Block, Hash};

	// some helpers for convenient blocks' hash naming
	fn a() -> HashAndNumber<Block> {
		HashAndNumber { number: 1, hash: Hash::from([0xAA; 32]) }
	}
	fn b1() -> HashAndNumber<Block> {
		HashAndNumber { number: 2, hash: Hash::from([0xB1; 32]) }
	}
	fn c1() -> HashAndNumber<Block> {
		HashAndNumber { number: 3, hash: Hash::from([0xC1; 32]) }
	}
	fn d1() -> HashAndNumber<Block> {
		HashAndNumber { number: 4, hash: Hash::from([0xD1; 32]) }
	}
	fn e1() -> HashAndNumber<Block> {
		HashAndNumber { number: 5, hash: Hash::from([0xE1; 32]) }
	}
	fn x1() -> HashAndNumber<Block> {
		HashAndNumber { number: 22, hash: Hash::from([0x1E; 32]) }
	}
	fn b2() -> HashAndNumber<Block> {
		HashAndNumber { number: 2, hash: Hash::from([0xB2; 32]) }
	}
	fn c2() -> HashAndNumber<Block> {
		HashAndNumber { number: 3, hash: Hash::from([0xC2; 32]) }
	}
	fn d2() -> HashAndNumber<Block> {
		HashAndNumber { number: 4, hash: Hash::from([0xD2; 32]) }
	}
	fn e2() -> HashAndNumber<Block> {
		HashAndNumber { number: 5, hash: Hash::from([0xE2; 32]) }
	}
	fn x2() -> HashAndNumber<Block> {
		HashAndNumber { number: 22, hash: Hash::from([0x2E; 32]) }
	}

	fn test_chain() -> Vec<HashAndNumber<Block>> {
		vec![x1(), e1(), d1(), c1(), b1(), a(), b2(), c2(), d2(), e2(), x2()]
	}

	fn block_hash_to_block_number(hash: Hash) -> Result<Option<NumberFor<Block>>, String> {
		Ok(test_chain().iter().find(|x| x.hash == hash).map(|x| x.number))
	}

	/// The best chain is the first fork.
	fn block_number_to_block_hash(number: NumberFor<Block>) -> Result<Option<Hash>, String> {
		Ok(test_chain().iter().find(|x| x.number == number).map(|x| x.hash))
	}

	/// mock tree_route computing function for simple two-forks chain
	fn tree_route(from: Hash, to: Hash) -> Result<TreeRoute<Block>, String> {
		let chain = test_chain();
		let pivot = chain.iter().position(|x| x.number == a().number).unwrap();

		let from = chain
			.iter()
			.position(|bn| bn.hash == from)
			.ok_or("existing block should be given")?;
		let to = chain
			.iter()
			.position(|bn| bn.hash == to)
			.ok_or("existing block should be given")?;

		//    B1-C1-D1-E1-..-X1
		//   /
		//  A
		//   \
		//    B2-C2-D2-E2-..-X2
		//
		//  [X1 E1 D1 C1 B1 A B2 C2 D2 E2 X2]

		let vec: Vec<HashAndNumber<Block>> = if from < to {
			chain.into_iter().skip(from).take(to - from + 1).collect()
		} else {
			chain.into_iter().skip(to).take(from - to + 1).rev().collect()
		};

		let pivot = if from <= pivot && to <= pivot {
			if from < to {
				to - from
			} else {
				0
			}
		} else if from >= pivot && to >= pivot {
			if from < to {
				0
			} else {
				from - to
			}
		} else {
			if from < to {
				pivot - from
			} else {
				from - pivot
			}
		};

		TreeRoute::new(vec, pivot)
	}

	mod mock_tree_route_tests {
		use super::*;

		/// asserts that tree routes are equal
		fn assert_tree_route_eq(
			expected: Result<TreeRoute<Block>, String>,
			result: Result<TreeRoute<Block>, String>,
		) {
			let expected = expected.unwrap();
			let result = result.unwrap();
			assert_eq!(result.common_block().hash, expected.common_block().hash);
			assert_eq!(result.enacted().len(), expected.enacted().len());
			assert_eq!(result.retracted().len(), expected.retracted().len());
			assert!(result
				.enacted()
				.iter()
				.zip(expected.enacted().iter())
				.all(|(a, b)| a.hash == b.hash));
			assert!(result
				.retracted()
				.iter()
				.zip(expected.retracted().iter())
				.all(|(a, b)| a.hash == b.hash));
		}

		// some tests for mock tree_route function

		#[test]
		fn tree_route_mock_test_01() {
			let result = tree_route(b1().hash, a().hash);
			let expected = TreeRoute::new(vec![b1(), a()], 1);
			assert_tree_route_eq(result, expected);
		}

		#[test]
		fn tree_route_mock_test_02() {
			let result = tree_route(a().hash, b1().hash);
			let expected = TreeRoute::new(vec![a(), b1()], 0);
			assert_tree_route_eq(result, expected);
		}

		#[test]
		fn tree_route_mock_test_03() {
			let result = tree_route(a().hash, c2().hash);
			let expected = TreeRoute::new(vec![a(), b2(), c2()], 0);
			assert_tree_route_eq(result, expected);
		}

		#[test]
		fn tree_route_mock_test_04() {
			let result = tree_route(e2().hash, a().hash);
			let expected = TreeRoute::new(vec![e2(), d2(), c2(), b2(), a()], 4);
			assert_tree_route_eq(result, expected);
		}

		#[test]
		fn tree_route_mock_test_05() {
			let result = tree_route(d1().hash, b1().hash);
			let expected = TreeRoute::new(vec![d1(), c1(), b1()], 2);
			assert_tree_route_eq(result, expected);
		}

		#[test]
		fn tree_route_mock_test_06() {
			let result = tree_route(d2().hash, b2().hash);
			let expected = TreeRoute::new(vec![d2(), c2(), b2()], 2);
			assert_tree_route_eq(result, expected);
		}

		#[test]
		fn tree_route_mock_test_07() {
			let result = tree_route(b1().hash, d1().hash);
			let expected = TreeRoute::new(vec![b1(), c1(), d1()], 0);
			assert_tree_route_eq(result, expected);
		}

		#[test]
		fn tree_route_mock_test_08() {
			let result = tree_route(b2().hash, d2().hash);
			let expected = TreeRoute::new(vec![b2(), c2(), d2()], 0);
			assert_tree_route_eq(result, expected);
		}

		#[test]
		fn tree_route_mock_test_09() {
			let result = tree_route(e2().hash, e1().hash);
			let expected =
				TreeRoute::new(vec![e2(), d2(), c2(), b2(), a(), b1(), c1(), d1(), e1()], 4);
			assert_tree_route_eq(result, expected);
		}

		#[test]
		fn tree_route_mock_test_10() {
			let result = tree_route(e1().hash, e2().hash);
			let expected =
				TreeRoute::new(vec![e1(), d1(), c1(), b1(), a(), b2(), c2(), d2(), e2()], 4);
			assert_tree_route_eq(result, expected);
		}
		#[test]
		fn tree_route_mock_test_11() {
			let result = tree_route(b1().hash, c2().hash);
			let expected = TreeRoute::new(vec![b1(), a(), b2(), c2()], 1);
			assert_tree_route_eq(result, expected);
		}

		#[test]
		fn tree_route_mock_test_12() {
			let result = tree_route(d2().hash, b1().hash);
			let expected = TreeRoute::new(vec![d2(), c2(), b2(), a(), b1()], 3);
			assert_tree_route_eq(result, expected);
		}

		#[test]
		fn tree_route_mock_test_13() {
			let result = tree_route(c2().hash, e1().hash);
			let expected = TreeRoute::new(vec![c2(), b2(), a(), b1(), c1(), d1(), e1()], 2);
			assert_tree_route_eq(result, expected);
		}

		#[test]
		fn tree_route_mock_test_14() {
			let result = tree_route(b1().hash, b1().hash);
			let expected = TreeRoute::new(vec![b1()], 0);
			assert_tree_route_eq(result, expected);
		}

		#[test]
		fn tree_route_mock_test_15() {
			let result = tree_route(b2().hash, b2().hash);
			let expected = TreeRoute::new(vec![b2()], 0);
			assert_tree_route_eq(result, expected);
		}

		#[test]
		fn tree_route_mock_test_16() {
			let result = tree_route(a().hash, a().hash);
			let expected = TreeRoute::new(vec![a()], 0);
			assert_tree_route_eq(result, expected);
		}

		#[test]
		fn tree_route_mock_test_17() {
			let result = tree_route(x2().hash, b1().hash);
			let expected = TreeRoute::new(vec![x2(), e2(), d2(), c2(), b2(), a(), b1()], 5);
			assert_tree_route_eq(result, expected);
		}
	}

	fn trigger_new_best_block(
		state: &mut EnactmentState<Block>,
		from: HashAndNumber<Block>,
		acted_on: HashAndNumber<Block>,
	) -> EnactmentAction<Block> {
		let (from, acted_on) = (from.hash, acted_on.hash);

		let event_tree_route = tree_route(from, acted_on).expect("Tree route exists");

		state
			.update(
				&ChainEvent::NewBestBlock {
					hash: acted_on,
					tree_route: Some(Arc::new(event_tree_route)),
				},
				&tree_route,
				&block_hash_to_block_number,
				&block_number_to_block_hash,
			)
			.unwrap()
	}

	fn trigger_finalized(
		state: &mut EnactmentState<Block>,
		from: HashAndNumber<Block>,
		acted_on: HashAndNumber<Block>,
	) -> EnactmentAction<Block> {
		let (from, acted_on) = (from.hash, acted_on.hash);

		let v = tree_route(from, acted_on)
			.expect("Tree route exists")
			.enacted()
			.iter()
			.map(|h| h.hash)
			.collect::<Vec<_>>();

		state
			.update(
				&ChainEvent::Finalized { hash: acted_on, tree_route: v.into() },
				&tree_route,
				&block_hash_to_block_number,
				&block_number_to_block_hash,
			)
			.unwrap()
	}

	fn assert_es_eq(
		es: &EnactmentState<Block>,
		expected_best_block: HashAndNumber<Block>,
		expected_finalized_block: HashAndNumber<Block>,
	) {
		assert_eq!(es.recent_best_block, expected_best_block.hash);
		assert_eq!(es.recent_finalized_block, expected_finalized_block.hash);
	}

	#[test]
	fn test_enactment_helper() {
		sp_tracing::try_init_simple();
		let mut es = EnactmentState::new(a().hash, a().hash);

		//   B1-C1-D1-E1
		//  /
		// A
		//  \
		//   B2-C2-D2-E2

		let result = trigger_new_best_block(&mut es, a(), d1());
		assert!(matches!(result, EnactmentAction::HandleEnactment { .. }));
		assert_es_eq(&es, d1(), a());

		let result = trigger_new_best_block(&mut es, d1(), e1());
		assert!(matches!(result, EnactmentAction::HandleEnactment { .. }));
		assert_es_eq(&es, e1(), a());

		let result = trigger_finalized(&mut es, a(), d2());
		assert!(matches!(result, EnactmentAction::HandleEnactment { .. }));
		assert_es_eq(&es, d2(), d2());

		let result = trigger_new_best_block(&mut es, d2(), e1());
		assert!(matches!(result, EnactmentAction::Skip));
		assert_es_eq(&es, d2(), d2());

		let result = trigger_finalized(&mut es, a(), b2());
		assert!(matches!(result, EnactmentAction::Skip));
		assert_es_eq(&es, d2(), d2());

		let result = trigger_finalized(&mut es, a(), b1());
		assert!(matches!(result, EnactmentAction::Skip));
		assert_es_eq(&es, d2(), d2());

		let result = trigger_new_best_block(&mut es, a(), d2());
		assert!(matches!(result, EnactmentAction::Skip));
		assert_es_eq(&es, d2(), d2());

		let result = trigger_finalized(&mut es, a(), d2());
		assert!(matches!(result, EnactmentAction::Skip));
		assert_es_eq(&es, d2(), d2());

		let result = trigger_new_best_block(&mut es, a(), c2());
		assert!(matches!(result, EnactmentAction::Skip));
		assert_es_eq(&es, d2(), d2());

		let result = trigger_new_best_block(&mut es, a(), c1());
		assert!(matches!(result, EnactmentAction::Skip));
		assert_es_eq(&es, d2(), d2());

		let result = trigger_new_best_block(&mut es, d2(), e2());
		assert!(matches!(result, EnactmentAction::HandleEnactment { .. }));
		assert_es_eq(&es, e2(), d2());

		let result = trigger_finalized(&mut es, d2(), e2());
		assert!(matches!(result, EnactmentAction::HandleFinalization));
		assert_es_eq(&es, e2(), e2());
	}

	#[test]
	fn test_enactment_helper_2() {
		sp_tracing::try_init_simple();
		let mut es = EnactmentState::new(a().hash, a().hash);

		// A-B1-C1-D1-E1

		let result = trigger_new_best_block(&mut es, a(), b1());
		assert!(matches!(result, EnactmentAction::HandleEnactment { .. }));
		assert_es_eq(&es, b1(), a());

		let result = trigger_new_best_block(&mut es, b1(), c1());
		assert!(matches!(result, EnactmentAction::HandleEnactment { .. }));
		assert_es_eq(&es, c1(), a());

		let result = trigger_new_best_block(&mut es, c1(), d1());
		assert!(matches!(result, EnactmentAction::HandleEnactment { .. }));
		assert_es_eq(&es, d1(), a());

		let result = trigger_new_best_block(&mut es, d1(), e1());
		assert!(matches!(result, EnactmentAction::HandleEnactment { .. }));
		assert_es_eq(&es, e1(), a());

		let result = trigger_finalized(&mut es, a(), c1());
		assert!(matches!(result, EnactmentAction::HandleFinalization));
		assert_es_eq(&es, e1(), c1());

		let result = trigger_finalized(&mut es, c1(), e1());
		assert!(matches!(result, EnactmentAction::HandleFinalization));
		assert_es_eq(&es, e1(), e1());
	}

	#[test]
	fn test_enactment_helper_3() {
		sp_tracing::try_init_simple();
		let mut es = EnactmentState::new(a().hash, a().hash);

		// A-B1-C1-D1-E1

		let result = trigger_new_best_block(&mut es, a(), e1());
		assert!(matches!(result, EnactmentAction::HandleEnactment { .. }));
		assert_es_eq(&es, e1(), a());

		let result = trigger_finalized(&mut es, a(), b1());
		assert!(matches!(result, EnactmentAction::HandleFinalization));
		assert_es_eq(&es, e1(), b1());
	}

	#[test]
	fn test_enactment_helper_4() {
		sp_tracing::try_init_simple();
		let mut es = EnactmentState::new(a().hash, a().hash);

		// A-B1-C1-D1-E1

		let result = trigger_finalized(&mut es, a(), e1());
		assert!(matches!(result, EnactmentAction::HandleEnactment { .. }));
		assert_es_eq(&es, e1(), e1());

		let result = trigger_finalized(&mut es, e1(), b1());
		assert!(matches!(result, EnactmentAction::Skip));
		assert_es_eq(&es, e1(), e1());
	}

	#[test]
	fn test_enactment_helper_5() {
		sp_tracing::try_init_simple();
		let mut es = EnactmentState::new(a().hash, a().hash);

		//   B1-C1-D1-E1
		//  /
		// A
		//  \
		//   B2-C2-D2-E2

		let result = trigger_finalized(&mut es, a(), e1());
		assert!(matches!(result, EnactmentAction::HandleEnactment { .. }));
		assert_es_eq(&es, e1(), e1());

		let result = trigger_finalized(&mut es, e1(), e2());
		assert!(matches!(result, EnactmentAction::Skip));
		assert_es_eq(&es, e1(), e1());
	}

	#[test]
	fn test_enactment_helper_6() {
		sp_tracing::try_init_simple();
		let mut es = EnactmentState::new(a().hash, a().hash);

		// A-B1-C1-D1-E1

		let result = trigger_new_best_block(&mut es, a(), b1());
		assert!(matches!(result, EnactmentAction::HandleEnactment { .. }));
		assert_es_eq(&es, b1(), a());

		let result = trigger_finalized(&mut es, a(), d1());
		assert!(matches!(result, EnactmentAction::HandleEnactment { .. }));
		assert_es_eq(&es, d1(), d1());

		let result = trigger_new_best_block(&mut es, a(), e1());
		assert!(matches!(result, EnactmentAction::HandleEnactment { .. }));
		assert_es_eq(&es, e1(), d1());

		let result = trigger_new_best_block(&mut es, a(), c1());
		assert!(matches!(result, EnactmentAction::Skip));
		assert_es_eq(&es, e1(), d1());
	}

	#[test]
	fn test_enactment_forced_update_best_block() {
		sp_tracing::try_init_simple();
		let mut es = EnactmentState::new(a().hash, a().hash);

		es.force_update(&ChainEvent::NewBestBlock { hash: b1().hash, tree_route: None });
		assert_es_eq(&es, b1(), a());
	}

	#[test]
	fn test_enactment_forced_update_finalize() {
		sp_tracing::try_init_simple();
		let mut es = EnactmentState::new(a().hash, a().hash);

		es.force_update(&ChainEvent::Finalized { hash: b1().hash, tree_route: Arc::from([]) });
		assert_es_eq(&es, a(), b1());
	}

	#[test]
	fn test_enactment_skip_long_enacted_path() {
		sp_tracing::try_init_simple();
		let mut es = EnactmentState::new(a().hash, a().hash);

		// A-B1-C1-..-X1
		let result = trigger_new_best_block(&mut es, a(), x1());
		assert!(matches!(
			result,
			EnactmentAction::HandleRetraction(route)
				if route.retracted().is_empty() && route.enacted().is_empty() && route.last() == Some(&x1())
		));
		assert_es_eq(&es, x1(), a());
	}

	#[test]
	fn test_enactment_proceed_with_enacted_path_at_threshold() {
		sp_tracing::try_init_simple();
		let mut es = EnactmentState::new(b1().hash, b1().hash);

		// A-B1-C1-..-X1
		let result = trigger_new_best_block(&mut es, b1(), x1());
		assert!(matches!(result, EnactmentAction::HandleEnactment { .. }));
		assert_es_eq(&es, x1(), b1());
	}
}

/// Tests for routes that are long even though the block-number distance between the
/// current best block and the notified block is small (or zero): deep same-height
/// fork switches and deep backward reorgs.
///
/// Unlike `enactment_state_tests` above, this module does not depend on
/// `substrate_test_runtime_client` (unavailable in this vendored workspace), so it runs
/// as part of the regular `#[cfg(test)]` suite.
#[cfg(test)]
mod long_route_tests {
	use super::{EnactmentAction, EnactmentState};
	use crate::common::mock_api::TestBlock as Block;
	use sc_transaction_pool_api::ChainEvent;
	use sp_blockchain::{HashAndNumber, TreeRoute};
	use sp_runtime::traits::NumberFor;
	use std::sync::Arc;

	type Hash = <Block as sp_runtime::traits::Block>::Hash;

	/// Common ancestor of the two forks, at height 1.
	fn ancestor() -> HashAndNumber<Block> {
		HashAndNumber { number: 1, hash: Hash::from([0xFF; 32]) }
	}

	/// `i`-th block (1-based) on fork `fork_id`, at height `1 + i`.
	fn fork_block(fork_id: u8, i: u64) -> HashAndNumber<Block> {
		let mut bytes = [fork_id; 32];
		bytes[8..16].copy_from_slice(&i.to_be_bytes());
		HashAndNumber { number: 1 + i, hash: Hash::from(bytes) }
	}

	fn fork(fork_id: u8, len: u64) -> Vec<HashAndNumber<Block>> {
		(1..=len).map(|i| fork_block(fork_id, i)).collect()
	}

	/// Tree route for switching from the tip of fork 1 to the tip of fork 2
	/// (both of length `len`), through the common ancestor.
	fn fork_switch_route(len: u64) -> TreeRoute<Block> {
		let mut route: Vec<_> = fork(1, len).into_iter().rev().collect();
		route.push(ancestor());
		route.extend(fork(2, len));
		TreeRoute::new(route, len as usize).unwrap()
	}

	/// Tree route from the tip of fork 1 (of length `len`) back to its first block.
	fn backward_route(len: u64) -> TreeRoute<Block> {
		let route: Vec<_> = fork(1, len).into_iter().rev().collect();
		TreeRoute::new(route, (len - 1) as usize).unwrap()
	}

	fn hash_to_number(len: u64) -> impl Fn(Hash) -> Result<Option<NumberFor<Block>>, String> {
		move |hash| {
			let mut chain = vec![ancestor()];
			chain.extend(fork(1, len));
			chain.extend(fork(2, len));
			Ok(chain.iter().find(|x| x.hash == hash).map(|x| x.number))
		}
	}

	/// The best chain is the first `len` blocks of fork `fork_id`.
	fn best_chain(
		fork_id: u8,
		len: u64,
	) -> impl Fn(NumberFor<Block>) -> Result<Option<Hash>, String> {
		move |number| {
			let mut chain = std::iter::once(ancestor()).chain(fork(fork_id, len));
			Ok(chain.find(|x| x.number == number).map(|x| x.hash))
		}
	}

	fn assert_es_eq(
		es: &EnactmentState<Block>,
		expected_best_block: HashAndNumber<Block>,
		expected_finalized_block: HashAndNumber<Block>,
	) {
		assert_eq!(es.recent_best_block, expected_best_block.hash);
		assert_eq!(es.recent_finalized_block, expected_finalized_block.hash);
	}

	/// Switching between two same-height fork tips must only handle the retraction when
	/// the actual route exceeds the maintenance threshold, even though the block-number
	/// distance between the tips is zero.
	#[test]
	fn test_enactment_skip_long_same_height_fork_route() {
		sp_tracing::try_init_simple();
		const LEN: u64 = 25;

		let f1_tip = fork_block(1, LEN);
		let f2_tip = fork_block(2, LEN);
		let mut es = EnactmentState::new(f1_tip.hash, ancestor().hash);

		let tree_route_fn =
			|_: Hash, _: Hash| -> Result<TreeRoute<Block>, String> { Ok(fork_switch_route(LEN)) };

		let event = ChainEvent::NewBestBlock { hash: f2_tip.hash, tree_route: None };

		// Another block has followed the tip of fork 2 on the best chain.
		let result = es
			.update(&event, &tree_route_fn, &hash_to_number(LEN), &best_chain(2, LEN + 1))
			.unwrap();
		assert!(matches!(result, EnactmentAction::Skip));
		assert_es_eq(&es, f1_tip.clone(), ancestor());

		let result = es
			.update(&event, &tree_route_fn, &hash_to_number(LEN), &best_chain(2, LEN))
			.unwrap();

		// 25 retracted + 25 enacted blocks: way above the threshold.
		assert!(matches!(result, EnactmentAction::HandleRetraction { .. }));
		assert_es_eq(&es, f2_tip, ancestor());
	}

	/// A long fork switch that would retract the recently finalized block must not have
	/// its retraction handled.
	#[test]
	fn test_enactment_skip_long_fork_route_retracting_finalized() {
		sp_tracing::try_init_simple();
		const LEN: u64 = 25;

		let f1_tip = fork_block(1, LEN);
		let f1_first = fork_block(1, 1);
		let f2_tip = fork_block(2, LEN);
		let mut es = EnactmentState::new(f1_tip.hash, f1_first.hash);

		let tree_route_fn =
			|_: Hash, _: Hash| -> Result<TreeRoute<Block>, String> { Ok(fork_switch_route(LEN)) };

		let result = es
			.update(
				&ChainEvent::NewBestBlock { hash: f2_tip.hash, tree_route: None },
				&tree_route_fn,
				&hash_to_number(LEN),
				&best_chain(2, LEN),
			)
			.unwrap();

		assert!(matches!(result, EnactmentAction::Skip));
		assert_es_eq(&es, f2_tip, f1_first);
	}

	/// A new-best notification for a deep ancestor of the current best block must have
	/// no route handled: the forward block-number delta is zero but the route retracts
	/// many blocks.
	#[test]
	fn test_enactment_skip_long_backward_route() {
		sp_tracing::try_init_simple();
		const LEN: u64 = 25;

		let f1_tip = fork_block(1, LEN);
		let f1_first = fork_block(1, 1);
		let mut es = EnactmentState::new(f1_tip.hash, ancestor().hash);

		// f1 tip down to f1 first block: 24 retracted blocks.
		let tree_route_fn =
			|_: Hash, _: Hash| -> Result<TreeRoute<Block>, String> { Ok(backward_route(LEN)) };

		let result = es
			.update(
				&ChainEvent::NewBestBlock { hash: f1_first.hash, tree_route: None },
				&tree_route_fn,
				&hash_to_number(LEN),
				&best_chain(1, 1),
			)
			.unwrap();

		assert!(matches!(
			result,
			EnactmentAction::HandleRetraction(route)
				if route.retracted().is_empty() && route.enacted().is_empty()
		));
		assert_es_eq(&es, f1_first, ancestor());
	}

	/// A far finalized block is skipped and leaves the best block in place. So do the best
	/// blocks that finality has passed, that have left the best chain or that another block has
	/// followed on it, until the tip of the best chain.
	#[test]
	fn test_enactment_skip_best_block_that_is_not_best_chain_tip() {
		sp_tracing::try_init_simple();
		const LEN: u64 = 55;

		let (finalized, best) = (fork_block(1, 25), fork_block(1, LEN));
		let (passed, obsolete, followed) =
			(fork_block(1, 2), fork_block(2, LEN), fork_block(1, LEN - 1));
		let mut es = EnactmentState::new(ancestor().hash, ancestor().hash);
		let tree_route_fn =
			|_: Hash, _: Hash| -> Result<TreeRoute<Block>, String> { Err("too long".into()) };
		let mut update = |event| {
			es.update(&event, &tree_route_fn, &hash_to_number(LEN), &best_chain(1, LEN))
				.unwrap()
		};
		let new_best = |hash| ChainEvent::NewBestBlock { hash, tree_route: None };

		let result =
			update(ChainEvent::Finalized { hash: finalized.hash, tree_route: Arc::from([]) });
		assert!(matches!(result, EnactmentAction::Skip));
		for skipped in [passed, obsolete, followed] {
			assert!(matches!(update(new_best(skipped.hash)), EnactmentAction::Skip));
		}
		assert!(matches!(
			update(new_best(best.hash)),
			EnactmentAction::HandleRetraction(route) if route.last() == Some(&best)
		));
		assert_es_eq(&es, best, finalized);
	}

	/// A finalized notification for an ancestor of the best block must be handled however
	/// far behind the best block it is, and must leave the best block in place.
	#[test]
	fn test_enactment_finalize_deep_ancestor_of_best() {
		sp_tracing::try_init_simple();
		const LEN: u64 = 101;

		let f1_tip = fork_block(1, LEN);
		let f1_first = fork_block(1, 1);
		let mut es = EnactmentState::new(f1_tip.hash, ancestor().hash);

		let tree_route_fn =
			|_: Hash, _: Hash| -> Result<TreeRoute<Block>, String> { Ok(backward_route(LEN)) };

		let result = es
			.update(
				&ChainEvent::Finalized { hash: f1_first.hash, tree_route: Arc::from([]) },
				&tree_route_fn,
				&hash_to_number(LEN),
				&best_chain(1, LEN),
			)
			.unwrap();

		assert!(matches!(result, EnactmentAction::HandleFinalization));
		assert_es_eq(&es, f1_tip, f1_first);
	}

	/// A finalized notification for a block on another fork still switches forks, so it
	/// must be skipped when the route exceeds the maintenance threshold.
	#[test]
	fn test_enactment_skip_long_route_to_finalized_fork() {
		sp_tracing::try_init_simple();
		const LEN: u64 = 25;

		let f1_tip = fork_block(1, LEN);
		let f2_tip = fork_block(2, LEN);
		let mut es = EnactmentState::new(f1_tip.hash, ancestor().hash);

		let tree_route_fn =
			|_: Hash, _: Hash| -> Result<TreeRoute<Block>, String> { Ok(fork_switch_route(LEN)) };

		let result = es
			.update(
				&ChainEvent::Finalized { hash: f2_tip.hash, tree_route: Arc::from([]) },
				&tree_route_fn,
				&hash_to_number(LEN),
				&best_chain(1, LEN),
			)
			.unwrap();

		assert!(matches!(result, EnactmentAction::Skip));
		assert_es_eq(&es, f1_tip, f2_tip);
	}

	/// Guard: a same-height fork switch whose route is exactly at the threshold must
	/// still be maintained.
	#[test]
	fn test_enactment_proceed_with_same_height_fork_route_at_threshold() {
		sp_tracing::try_init_simple();
		const LEN: u64 = 10; // 10 retracted + 10 enacted = threshold (20)

		let f1_tip = fork_block(1, LEN);
		let f2_tip = fork_block(2, LEN);
		let mut es = EnactmentState::new(f1_tip.hash, ancestor().hash);

		let tree_route_fn =
			|_: Hash, _: Hash| -> Result<TreeRoute<Block>, String> { Ok(fork_switch_route(LEN)) };

		let result = es
			.update(
				&ChainEvent::NewBestBlock { hash: f2_tip.hash, tree_route: None },
				&tree_route_fn,
				&hash_to_number(LEN),
				&best_chain(1, LEN),
			)
			.unwrap();

		assert!(matches!(result, EnactmentAction::HandleEnactment { .. }));
		assert_es_eq(&es, f2_tip, ancestor());
	}
}
