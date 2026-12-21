use codec::Encode;
use qp_header::{check_digest_commitment_window, digest_within_max_size, Header};
use sp_runtime::{
	generic::{Digest, DigestItem},
	traits::BlakeTwo256,
};
use std::{
	alloc::{GlobalAlloc, Layout, System},
	sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

struct TrackingAllocator;

static TRACKING: AtomicBool = AtomicBool::new(false);
static TOTAL_BYTES: AtomicUsize = AtomicUsize::new(0);
static MAX_ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for TrackingAllocator {
	unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
		if TRACKING.load(Ordering::Relaxed) {
			let size = layout.size();
			TOTAL_BYTES.fetch_add(size, Ordering::Relaxed);
			MAX_ALLOC_BYTES.fetch_max(size, Ordering::Relaxed);
		}
		System.alloc(layout)
	}

	unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
		System.dealloc(ptr, layout)
	}

	unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
		if TRACKING.load(Ordering::Relaxed) {
			TOTAL_BYTES.fetch_add(new_size, Ordering::Relaxed);
			MAX_ALLOC_BYTES.fetch_max(new_size, Ordering::Relaxed);
		}
		System.realloc(ptr, layout, new_size)
	}
}

#[global_allocator]
static ALLOCATOR: TrackingAllocator = TrackingAllocator;

fn measure_allocations<R>(f: impl FnOnce() -> R) -> (R, usize, usize) {
	TOTAL_BYTES.store(0, Ordering::SeqCst);
	MAX_ALLOC_BYTES.store(0, Ordering::SeqCst);
	TRACKING.store(true, Ordering::SeqCst);
	let result = f();
	TRACKING.store(false, Ordering::SeqCst);
	(result, TOTAL_BYTES.load(Ordering::SeqCst), MAX_ALLOC_BYTES.load(Ordering::SeqCst))
}

fn header_with(digest: Digest) -> Header<u32, BlakeTwo256> {
	Header::new_with_zk_root(
		1,
		Default::default(),
		Default::default(),
		Default::default(),
		Default::default(),
		digest,
	)
}

#[test]
fn oversized_digest_paths_do_not_allocate_payload() {
	let canonical = Digest {
		logs: vec![
			DigestItem::PreRuntime(*b"pow_", vec![0u8; 32]),
			DigestItem::Seal(*b"pow_", vec![0u8; 64]),
		],
	};
	let large_single_item = Digest { logs: vec![DigestItem::Other(vec![0x41; 900 * 1024])] };
	let many_items = Digest { logs: vec![DigestItem::RuntimeEnvironmentUpdated; 500] };

	let expected_large_len = large_single_item.encode().len();
	let expected_many_len = many_items.encode().len();

	let canonical_header = header_with(canonical);
	let large_header = header_with(large_single_item.clone());
	let many_header = header_with(many_items.clone());

	// Warm up any one-time initialization inside the Poseidon hasher before measuring.
	let _ = canonical_header.hash();
	let (_, baseline_total, baseline_max) = measure_allocations(|| canonical_header.hash());

	let (within, total, max) =
		measure_allocations(|| digest_within_max_size(&large_single_item, 1));
	assert!(!within);
	assert_eq!((total, max), (0, 0), "digest_within_max_size must not allocate");

	let (window, total, max) =
		measure_allocations(|| check_digest_commitment_window(&large_single_item, 1));
	assert_eq!(window, Err(expected_large_len));
	assert_eq!((total, max), (0, 0), "check_digest_commitment_window must not allocate");

	let (_, total, max) = measure_allocations(|| large_header.hash());
	assert_eq!(
		(total, max),
		(baseline_total, baseline_max),
		"Header::hash allocation must not scale with digest payload size"
	);

	let (within, total, max) = measure_allocations(|| digest_within_max_size(&many_items, 1));
	assert!(!within);
	assert_eq!((total, max), (0, 0));

	let (window, total, max) =
		measure_allocations(|| check_digest_commitment_window(&many_items, 1));
	assert_eq!(window, Err(expected_many_len));
	assert_eq!((total, max), (0, 0));

	let (_, total, max) = measure_allocations(|| many_header.hash());
	assert_eq!((total, max), (baseline_total, baseline_max));
}
