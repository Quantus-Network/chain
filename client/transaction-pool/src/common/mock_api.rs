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

//! Minimal mock of [`ChainApi`] for unit tests that cannot rely on the substrate test
//! runtime (not available in this vendored crate).

use crate::{
	api::is_rpc_submission,
	common::validation_budget,
	graph::{self, ExtrinsicFor, ExtrinsicHash, RawExtrinsicFor},
	ValidateTransactionPriority,
};
use async_trait::async_trait;
use codec::Encode;
use parking_lot::Mutex;
use sc_transaction_pool_api::error::Error as TxPoolApiError;
use sp_blockchain::{HashAndNumber, TreeRoute};
use sp_core::H256;
use sp_runtime::{
	generic::BlockId,
	testing::MockCallU64,
	traits::{BlakeTwo256, Block as BlockT, Hash as _, Header as _},
	transaction_validity::{
		InvalidTransaction, TransactionSource, TransactionValidity, UnknownTransaction,
		ValidTransaction,
	},
};
use std::{
	collections::HashMap,
	sync::atomic::{AtomicUsize, Ordering},
};
use tokio::sync::watch;

/// Extrinsic type used with [`MockChainApi`].
pub(crate) type Extrinsic = sp_runtime::testing::TestXt<MockCallU64, ()>;

/// Block type used with [`MockChainApi`].
pub(crate) type TestBlock = sp_runtime::testing::Block<Extrinsic>;

type Header = <TestBlock as BlockT>::Header;

/// Transactions with a call value at or above this threshold are reported as invalid by
/// [`MockChainApi`].
pub(crate) const INVALID_CALL_THRESHOLD: u64 = 1000;

/// Creates a test extrinsic with the given call value.
pub(crate) fn xt(value: u64) -> Extrinsic {
	Extrinsic::new_bare(MockCallU64(value))
}

/// Creates a distinct extrinsic for the same call value, so two of them share a `provides` tag.
pub(crate) fn signed_xt(value: u64, signer: u64) -> Extrinsic {
	Extrinsic::new_signed(MockCallU64(value), signer, (), ())
}

/// Minimal `ChainApi` mock: treats every block hash as existing, the registered blocks as the
/// best chain, and validates transactions based on their call value. A transaction is `Stale`
/// at a block that includes one with its call value, which provides the same tag, and at the
/// descendants of that block.
#[derive(Default)]
pub(crate) struct MockChainApi {
	/// Number of performed `validate_transaction` calls.
	validation_count: AtomicUsize,
	/// Number of performed `validate_transaction` calls that took a turn of a validation budget.
	budgeted_validation_count: AtomicUsize,
	/// Number of performed `validate_transaction` calls that an RPC submission made.
	rpc_validation_count: AtomicUsize,
	/// Number of performed `validate_transaction` calls that pool maintenance made.
	maintained_validation_count: AtomicUsize,
	/// Number of performed `validate_transaction` calls that background revalidation made.
	revalidated_validation_count: AtomicUsize,
	/// Number of performed `validate_transaction` calls grouped by target block hash.
	validations_by_block: Mutex<HashMap<H256, usize>>,
	/// Known blocks: hash to parent hash and body.
	blocks: Mutex<HashMap<H256, (H256, Vec<Extrinsic>)>>,
	/// Block at which `validate_transaction` calls wait instead of returning.
	held_validations: watch::Sender<Option<H256>>,
	/// Block at which `validate_transaction` calls cannot tell whether a transaction is valid.
	unknown_validity_block: Mutex<Option<H256>>,
}

impl MockChainApi {
	/// Returns the number of performed `validate_transaction` calls.
	pub(crate) fn validation_count(&self) -> usize {
		self.validation_count.load(Ordering::Relaxed)
	}

	/// Returns the number of `validate_transaction` calls that took a turn of a validation budget.
	pub(crate) fn budgeted_validation_count(&self) -> usize {
		self.budgeted_validation_count.load(Ordering::Relaxed)
	}

	/// Returns the number of `validate_transaction` calls that an RPC submission made.
	pub(crate) fn rpc_validation_count(&self) -> usize {
		self.rpc_validation_count.load(Ordering::Relaxed)
	}

	/// Returns the number of `validate_transaction` calls that pool maintenance made.
	pub(crate) fn maintained_validation_count(&self) -> usize {
		self.maintained_validation_count.load(Ordering::Relaxed)
	}

	/// Returns the number of `validate_transaction` calls that background revalidation made.
	pub(crate) fn revalidated_validation_count(&self) -> usize {
		self.revalidated_validation_count.load(Ordering::Relaxed)
	}

	/// Returns the number of `validate_transaction` calls performed against `block`.
	pub(crate) fn validations_at(&self, block: H256) -> usize {
		self.validations_by_block.lock().get(&block).copied().unwrap_or(0)
	}

	/// Makes `validate_transaction` calls at `block` wait until this is called with another
	/// block or `None`.
	pub(crate) fn hold_validations_at(&self, block: Option<H256>) {
		self.held_validations.send_replace(block);
	}

	/// Makes `validate_transaction` calls at `block` report the validity as unknown.
	pub(crate) fn make_validity_unknown_at(&self, block: H256) {
		*self.unknown_validity_block.lock() = Some(block);
	}

	/// Registers a block so `block_body` and `block_header` know it.
	pub(crate) fn add_block(&self, block: H256, parent: H256, body: Vec<Extrinsic>) {
		self.blocks.lock().insert(block, (parent, body));
	}

	/// Registers the fork `G - R1[txs[0]] - .. - Rn[txs[n - 1]]` of `retracted` blocks and the
	/// empty competing fork `G - E1 - .. - Em` of `enacted` blocks. Returns the retracted
	/// transactions in execution order together with the tips `Rn` and `Em`.
	pub(crate) fn reorg(&self, retracted: u64, enacted: u64) -> (Vec<Extrinsic>, H256, H256) {
		let txs: Vec<_> = (1..=retracted).map(xt).collect();
		let add_fork = |numbers: std::ops::RangeInclusive<u64>, bodies: Vec<Vec<Extrinsic>>| {
			numbers.map(H256::from_low_u64_be).zip(bodies).fold(
				H256::from_low_u64_be(0),
				|parent, (block, body)| {
					self.add_block(block, parent, body);
					block
				},
			)
		};
		let old_tip = add_fork(1..=retracted, txs.iter().map(|tx| vec![tx.clone()]).collect());
		let new_tip = add_fork(retracted + 1..=retracted + enacted, vec![vec![]; enacted as usize]);
		(txs, old_tip, new_tip)
	}
}

#[async_trait]
impl graph::ChainApi for MockChainApi {
	type Block = TestBlock;
	type Error = TxPoolApiError;

	async fn validate_transaction(
		&self,
		at: <Self::Block as BlockT>::Hash,
		_source: TransactionSource,
		uxt: ExtrinsicFor<Self>,
		priority: ValidateTransactionPriority,
	) -> Result<TransactionValidity, Self::Error> {
		match priority {
			ValidateTransactionPriority::Maintained => {
				self.maintained_validation_count.fetch_add(1, Ordering::Relaxed);
			},
			ValidateTransactionPriority::Revalidated => {
				self.revalidated_validation_count.fetch_add(1, Ordering::Relaxed);
			},
			ValidateTransactionPriority::Submitted => {},
		}
		*self.validations_by_block.lock().entry(at).or_default() += 1;
		let mut turn = validation_budget::ValidationBudget::turn().await;
		self.budgeted_validation_count.fetch_add(turn.iter().count(), Ordering::Relaxed);
		self.rpc_validation_count
			.fetch_add(is_rpc_submission().into(), Ordering::Relaxed);
		self.validation_count.fetch_add(1, Ordering::Relaxed);
		let _ = self.held_validations.subscribe().wait_for(|held| *held != Some(at)).await;
		let value = uxt.function.0;
		let tag_is_included = {
			let blocks = self.blocks.lock();
			std::iter::successors(blocks.get(&at), |(parent, _)| blocks.get(parent))
				.flat_map(|(_, body)| body)
				.any(|included| included.function == uxt.function)
		};
		let validity = if *self.unknown_validity_block.lock() == Some(at) {
			Err(UnknownTransaction::CannotLookup.into())
		} else if tag_is_included {
			Err(InvalidTransaction::Stale.into())
		} else if value >= INVALID_CALL_THRESHOLD {
			Err(InvalidTransaction::Custom(0).into())
		} else {
			Ok(ValidTransaction {
				priority: 4,
				requires: vec![],
				provides: vec![value.encode()],
				longevity: 64,
				propagate: true,
			})
		};
		if let (Some(turn), Ok(_)) = (&mut turn, &validity) {
			turn.verified();
		}
		Ok(validity)
	}

	fn validate_transaction_blocking(
		&self,
		_at: <Self::Block as BlockT>::Hash,
		_source: TransactionSource,
		_uxt: ExtrinsicFor<Self>,
	) -> Result<TransactionValidity, Self::Error> {
		unimplemented!()
	}

	fn block_id_to_number(
		&self,
		at: &BlockId<Self::Block>,
	) -> Result<Option<graph::NumberFor<Self>>, Self::Error> {
		Ok(match at {
			BlockId::Number(num) => Some(*num),
			BlockId::Hash(hash) => Some(hash.to_low_u64_be()),
		})
	}

	fn block_id_to_hash(
		&self,
		at: &BlockId<Self::Block>,
	) -> Result<Option<<Self::Block as BlockT>::Hash>, Self::Error> {
		Ok(match at {
			BlockId::Number(num) => Some(H256::from_low_u64_be(*num))
				.filter(|hash| *num == 0 || self.blocks.lock().contains_key(hash)),
			BlockId::Hash(hash) => Some(*hash),
		})
	}

	fn hash_and_length(&self, uxt: &RawExtrinsicFor<Self>) -> (ExtrinsicHash<Self>, usize) {
		let encoded = uxt.encode();
		(BlakeTwo256::hash(&encoded), encoded.len())
	}

	async fn block_body(
		&self,
		at: <Self::Block as BlockT>::Hash,
	) -> Result<Option<Vec<<Self::Block as BlockT>::Extrinsic>>, Self::Error> {
		Ok(self.blocks.lock().get(&at).map(|(_, body)| body.clone()))
	}

	fn block_header(
		&self,
		at: <Self::Block as BlockT>::Hash,
	) -> Result<Option<<Self::Block as BlockT>::Header>, Self::Error> {
		Ok(self.blocks.lock().get(&at).map(|(parent, _)| {
			Header::new(
				at.to_low_u64_be(),
				Default::default(),
				Default::default(),
				*parent,
				Default::default(),
			)
		}))
	}

	fn tree_route(
		&self,
		from: <Self::Block as BlockT>::Hash,
		to: <Self::Block as BlockT>::Hash,
	) -> Result<TreeRoute<Self::Block>, Self::Error> {
		let blocks = self.blocks.lock();
		let ancestry = |mut hash: H256| {
			let mut path = vec![hash];
			while let Some((parent, _)) = blocks.get(&hash) {
				hash = *parent;
				path.push(hash);
			}
			path
		};
		let (from_path, to_path) = (ancestry(from), ancestry(to));
		let pivot = from_path.iter().position(|hash| to_path.contains(hash)).ok_or_else(|| {
			TxPoolApiError::InvalidBlockId(format!("{from:?} and {to:?} have no common ancestor"))
		})?;
		let enacted = to_path.iter().take_while(|hash| **hash != from_path[pivot]).count();
		let route = from_path[..=pivot]
			.iter()
			.chain(to_path[..enacted].iter().rev())
			.map(|hash| HashAndNumber { hash: *hash, number: hash.to_low_u64_be() })
			.collect();
		TreeRoute::new(route, pivot).map_err(TxPoolApiError::InvalidBlockId)
	}
}
