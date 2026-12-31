//! What a save holds while it brings the indexes up to date (ADR-0087).
//!
//! A query's memory limit counts the index entries that change, and not the
//! records they come from, so the save must not keep those. This measures its
//! peak allocation with a counting global allocator, and is alone in this file
//! so that no other test's thread adds to the count.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};

use acetone_graph::repo::{InitOptions, Repository};
use acetone_model::Value;
use acetone_model::graph_keys::NodeKey;
use acetone_model::records::NodeRecord;
use acetone_model::schema::{IndexDef, LabelDef, PropertyType, SchemaEntry};

/// Bytes currently allocated through the global allocator.
static CURRENT: AtomicUsize = AtomicUsize::new(0);
/// High-water mark of `CURRENT` since the last reset.
static PEAK: AtomicUsize = AtomicUsize::new(0);

struct CountingAlloc;

// SAFETY (and the repo's no-unsafe rule): implementing `GlobalAlloc`
// requires `unsafe`; this impl only delegates verbatim to `System` and
// updates atomic counters, adding no memory manipulation of its own. It
// exists solely so this test can observe a save's peak allocation —
// the test below exercises it on every run.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            let now = CURRENT.fetch_add(layout.size(), Ordering::SeqCst) + layout.size();
            PEAK.fetch_max(now, Ordering::SeqCst);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        CURRENT.fetch_sub(layout.size(), Ordering::SeqCst);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() {
            CURRENT.fetch_sub(layout.size(), Ordering::SeqCst);
            let now = CURRENT.fetch_add(new_size, Ordering::SeqCst) + new_size;
            PEAK.fetch_max(now, Ordering::SeqCst);
        }
        new_ptr
    }
}

#[global_allocator]
static ALLOCATOR: CountingAlloc = CountingAlloc;

/// Run `f`, returning its result and the peak allocation growth (bytes
/// above the level current when `f` started).
fn peak_growth_during<R>(f: impl FnOnce() -> R) -> (R, usize) {
    let baseline = CURRENT.load(Ordering::SeqCst);
    PEAK.store(baseline, Ordering::SeqCst);
    let result = f();
    let peak = PEAK.load(Ordering::SeqCst);
    (result, peak.saturating_sub(baseline))
}

const NODES: usize = 20;
const TEXT_BYTES: usize = 1 << 20;

#[test]
fn a_save_does_not_keep_the_records_of_the_nodes_it_touches() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo =
        Repository::init(&dir.path().join("graph.git"), InitOptions::default()).expect("init");
    let key = |i: usize| NodeKey::new("N", vec![Value::Int(i as i64)]).expect("key");
    let mut txn = repo.begin_write().expect("begin");
    txn.put_schema(&SchemaEntry::Label {
        name: "N".into(),
        def: LabelDef::new(
            vec!["id".into()],
            [("id".to_owned(), PropertyType::Int)].into(),
            [],
            [],
        )
        .expect("label"),
    })
    .expect("schema");
    txn.put_schema(&SchemaEntry::Index {
        name: "by_size".into(),
        def: IndexDef::new("N", vec!["size".into()]).expect("index"),
    })
    .expect("schema");
    for i in 0..NODES {
        let properties = BTreeMap::from([
            ("size".to_owned(), Value::Int(i as i64)),
            ("text".to_owned(), Value::String("x".repeat(TEXT_BYTES))),
        ]);
        txn.put_node(&key(i), &NodeRecord::new(vec![], properties))
            .expect("put");
    }
    txn.save().expect("save");

    // A delete stages only keys, so whatever text is held was read back.
    let mut txn = repo.begin_write().expect("begin");
    for i in 0..NODES {
        txn.delete_node(&key(i)).expect("delete");
    }
    let (saved, peak) = peak_growth_during(|| txn.save());
    saved.expect("save");
    assert!(
        peak < NODES * TEXT_BYTES / 2,
        "{peak} bytes held at once, of {NODES} records of {TEXT_BYTES}"
    );
}
