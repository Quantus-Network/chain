//! Block import while finality trails the tip during catch-up, on a real ParityDB backend with
//! Poseidon-hashed headers. Run in release:
//! `cargo test --release -p sc-consensus-qpow --test finality_lag -- --ignored --nocapture`.

use sc_client_api::backend::{Backend as _, BlockImportOperation as _, NewBlockState};
use sc_client_db::{Backend, BlocksPruning, DatabaseSettings, DatabaseSource, PruningMode};
use sc_consensus_qpow::{CanonicalSince, MIN_FINALIZATION_AGE};
use sp_blockchain::{Backend as _, HeaderBackend as _};
use sp_core::H256;
use sp_runtime::{
	generic::{Digest, DigestItem},
	traits::{BlakeTwo256, Header as _},
	OpaqueExtrinsic,
};
use std::time::Instant;

type Header = qp_header::Header<u32, BlakeTwo256>;
type Block = sp_runtime::generic::Block<Header, OpaqueExtrinsic>;

/// Blocks a mainnet full sync imports in `MIN_FINALIZATION_AGE`.
const FAST_BLOCKS: u32 = 90_000;
/// Execution time of one mainnet block at ~300 blocks/s, which this test does not run.
const IMPORT_SECS: f64 = 1.0 / 300.0;
/// `MaxReorgDepth` of the runtime.
const MAX_REORG_DEPTH: u32 = 100;

fn header(number: u32, parent: H256, fork: u64) -> Header {
	let digest = Digest {
		logs: vec![
			DigestItem::PreRuntime(*b"pow_", vec![7; 32]),
			DigestItem::Seal(*b"pow_", vec![9; 64]),
		],
	};
	let root = H256::from_low_u64_be(number as u64 | fork << 32);
	Header::new(number, root, root, parent, digest)
}

fn backend(path: &std::path::Path) -> Backend<Block> {
	let settings = DatabaseSettings {
		trie_cache_maximum_size: None,
		state_pruning: Some(PruningMode::ArchiveCanonical),
		source: DatabaseSource::ParityDb { path: path.into() },
		blocks_pruning: BlocksPruning::KeepFinalized,
		metrics_registry: None,
	};
	Backend::new(settings, 0).unwrap()
}

fn import(backend: &Backend<Block>, number: u32, parent: H256, fork: u64) -> H256 {
	let header = header(number, parent, fork);
	let hash = header.hash();
	let state = match (number, fork) {
		(0, _) => NewBlockState::Final,
		(_, 0) => NewBlockState::Best,
		_ => NewBlockState::Normal,
	};
	let mut op = backend.begin_operation().unwrap();
	op.set_block_data(header, Some(vec![]), None, None, state).unwrap();
	backend.commit_operation(op).unwrap();
	hash
}

fn import_chain(backend: &Backend<Block>, blocks: u32) -> Vec<H256> {
	let mut hashes = vec![import(backend, 0, H256::zero(), 0)];
	for n in 1..=blocks {
		hashes.push(import(backend, n, hashes[n as usize - 1], 0));
	}
	hashes
}

/// The backend work of `Client::finalize_block` for `from..=to` (routes, notification walk,
/// commit), then the achieved-work cleanup of `finalize_canonical_at_depth`.
fn finalize(backend: &Backend<Block>, hashes: &[H256], from: u32, to: u32) {
	let chain = backend.blockchain();
	let target = hashes[to as usize];
	sp_blockchain::tree_route(chain, hashes[from as usize], target).unwrap();
	if chain.leaves().unwrap().len() > 1 {
		sc_client_db::finalized_off_best_chain(chain, chain.info().best_hash, target, to).unwrap();
	}
	let parent = *chain.header(target).unwrap().unwrap().parent_hash();
	chain.displaced_leaves_after_finalizing(target, to, parent).unwrap();
	let mut op = backend.begin_operation().unwrap();
	for n in from + 1..=to {
		op.mark_finalized(hashes[n as usize], None).unwrap();
	}
	backend.commit_operation(op).unwrap();
	for n in from..to {
		chain.hash(n).unwrap().unwrap();
	}
}

fn millis(secs: f64) -> u64 {
	(secs * 1000.0) as u64
}

/// Replays the catch-up phase that stalled mainnet full sync. `FAST_BLOCKS` were imported
/// over the last `MIN_FINALIZATION_AGE` and none are final. Each loop imports one block and
/// finalizes what `CanonicalSince` releases, as the QPoW import path does. A one-block fork
/// near the tip stays a leaf, as forks did during sync. The clock is real time spent plus the
/// block execution time the test skips. Each step must cost what it finalizes, not the gap: one
/// walk over the gap alone takes about half a second.
#[test]
#[ignore]
fn finality_lag_stall() {
	let dir = tempfile::tempdir().unwrap();
	let backend = backend(dir.path());
	let mut hashes = import_chain(&backend, FAST_BLOCKS);
	import(&backend, FAST_BLOCKS, hashes[FAST_BLOCKS as usize - 1], 1);
	let age = MIN_FINALIZATION_AGE.as_secs_f64();
	let mut since = CanonicalSince::<u32>::new(0);
	for n in 1..=FAST_BLOCKS {
		since.enacted(n, n, millis(n as f64 * age / FAST_BLOCKS as f64));
	}

	let (start, mut longest) = (Instant::now(), 0f64);
	let (mut now, mut finalized, mut imported, mut steps) = (age, 0u32, 0u32, 0u32);
	while finalized < FAST_BLOCKS {
		let step = Instant::now();
		let n = hashes.len() as u32;
		hashes.push(import(&backend, n, hashes[n as usize - 1], 0));
		since.enacted(n, n, millis(now));
		imported += 1;
		let target = n - MAX_REORG_DEPTH;
		if let Some(to) = since.newest_old_enough_to_finalize(finalized, target, millis(now)) {
			let t = Instant::now();
			finalize(&backend, &hashes, finalized, to);
			let secs = t.elapsed().as_secs_f64();
			eprintln!("finalized #{}..#{to} with #{n} best: {secs:.3}s", finalized + 1);
			longest = longest.max(secs);
			since.finalized(to);
			finalized = to;
			steps += 1;
		}
		now += step.elapsed().as_secs_f64() + IMPORT_SECS;
	}
	let window = now - age;
	eprintln!(
		"stall replay: {:.0}s real, {window:.0}s simulated, {imported} blocks imported \
		 ({:.1} blocks/s), {steps} finalize steps, longest {longest:.3}s",
		start.elapsed().as_secs_f64(),
		imported as f64 / window,
	);
	assert!(longest < 0.5, "a finalize step held up block import for {longest:.3}s");
}

/// Prints the cost of one header lookup, of one ancestry walk over a `FAST_BLOCKS` gap, and of
/// one finalize step at that gap.
#[test]
#[ignore]
fn finality_lag_breakdown() {
	let dir = tempfile::tempdir().unwrap();
	let backend = backend(dir.path());
	let hashes = import_chain(&backend, FAST_BLOCKS);
	let chain = backend.blockchain();

	let headers: Vec<Header> = hashes.iter().map(|h| chain.header(*h).unwrap().unwrap()).collect();
	let t = Instant::now();
	let read: Vec<Header> = hashes.iter().map(|h| chain.header(*h).unwrap().unwrap()).collect();
	let read_secs = t.elapsed().as_secs_f64();
	let t = Instant::now();
	let hashed: Vec<H256> = headers.iter().map(|h| h.hash()).collect();
	let hash_secs = t.elapsed().as_secs_f64();
	assert_eq!(hashed, hashes);
	assert_eq!(read.len(), headers.len());

	let walk = || {
		let t = Instant::now();
		sp_blockchain::tree_route(chain, hashes[FAST_BLOCKS as usize], hashes[1]).unwrap();
		t.elapsed().as_secs_f64()
	};
	let (walk1, walk2) = (walk(), walk());
	let t = Instant::now();
	chain.displaced_leaves_after_finalizing(hashes[1], 1, hashes[0]).unwrap();
	let displaced_secs = t.elapsed().as_secs_f64();
	let t = Instant::now();
	finalize(&backend, &hashes, 0, 9_000);
	let step_secs = t.elapsed().as_secs_f64();

	let per = |s: f64| s * 1e6 / FAST_BLOCKS as f64;
	eprintln!(
		"per header: db read {:.2}us, poseidon hash {:.2}us\n\
		 one ancestry walk over {FAST_BLOCKS} blocks: {walk1:.3}s, again {walk2:.3}s \
		 ({:.2}us/step)\n\
		 displaced leaves after finalizing #1: {displaced_secs:.3}s\n\
		 one finalize step of 9000 blocks: {step_secs:.3}s",
		per(read_secs),
		per(hash_secs),
		per(walk2),
	);
}
