//! `chunk_set_change` against the sets it stands for.

mod common;

use std::collections::BTreeSet;

use acetone_prolly::{
    BatchOp, ChunkParams, Root, apply_batch, bulk_load, chunk_set_change, empty, reachable_chunks,
};
use acetone_store::Hash;
use common::{Map, MemStore, bulk_entries};
use proptest::prelude::*;

type Pairs = Vec<(Option<Root>, Option<Root>)>;

fn build(store: &MemStore, map: &Map) -> Root {
    let params = ChunkParams::new(64, 6, 1024).expect("params");
    bulk_load(store, params, map.clone()).expect("bulk_load")
}

fn chunks<'a>(store: &MemStore, roots: impl Iterator<Item = &'a Option<Root>>) -> BTreeSet<Hash> {
    roots
        .flatten()
        .flat_map(|root| reachable_chunks(store, root).expect("walk"))
        .collect()
}

/// The two promises: what is removed is exactly what is gone, and the old set
/// so changed is the new one.
fn check(store: &MemStore, pairs: &Pairs) {
    let change = chunk_set_change(store, pairs).expect("change");
    let old = chunks(store, pairs.iter().map(|(old, _)| old));
    let new = chunks(store, pairs.iter().map(|(_, new)| new));
    let gone: Vec<Hash> = old.difference(&new).copied().collect();
    assert_eq!(change.removed, gone);
    let mut changed: BTreeSet<Hash> = old.intersection(&new).copied().collect();
    changed.extend(change.added);
    assert_eq!(changed, new);
}

/// A map cut and edited from one shared pool, so that maps share runs of
/// entries, and so chunks, at different places and heights.
fn arb_map() -> impl Strategy<Value = Option<Map>> {
    let edits = proptest::collection::vec((0..3000usize, any::<Option<u8>>()), 0..4);
    prop_oneof![
        1 => Just(None),
        1 => Just(Some(Map::new())),
        8 => (0..3000usize, 0..3000usize, edits).prop_map(|(a, b, edits)| {
            let pool = bulk_entries(3000, 7);
            let keys: Vec<Vec<u8>> = pool.keys().cloned().collect();
            let (from, to) = (a.min(b), a.max(b));
            let mut map: Map = pool.into_iter().skip(from).take(to - from).collect();
            for (at, value) in edits {
                match value {
                    Some(byte) => map.insert(keys[at].clone(), vec![byte]),
                    None => map.remove(&keys[at]),
                };
            }
            Some(map)
        }),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 64, ..ProptestConfig::default() })]

    #[test]
    fn the_change_is_exact(maps in proptest::collection::vec((arb_map(), arb_map()), 1..4)) {
        let store = MemStore::new();
        let pairs: Pairs = maps
            .iter()
            .map(|(old, new)| {
                let root = |map: &Option<Map>| map.as_ref().map(|map| build(&store, map));
                (root(old), root(new))
            })
            .collect();
        check(&store, &pairs);
    }
}

/// Two maps with the same content are the same chunks. Those that leave one
/// are still in the other, wherever in it they are.
#[test]
fn a_chunk_that_another_map_still_holds_is_not_removed() {
    let store = MemStore::new();
    let all = bulk_entries(3000, 7);
    let part: Map = all.clone().into_iter().take(40).collect();
    let (big, small) = (build(&store, &all), build(&store, &part));
    assert!(big.height() > small.height() && small.height() > 1);
    let none = build(&store, &Map::new());
    let some = |root: &Root| Some(root.clone());
    for gone in [None, some(&none), some(&small)] {
        for (left, kept) in [
            (&big, (some(&big), some(&big))),
            (&small, (some(&big), some(&big))),
            (&big, (None, some(&big))),
            (&none, (some(&big), some(&none))),
        ] {
            check(&store, &vec![(some(left), gone.clone()), kept.clone()]);
            check(&store, &vec![kept, (some(left), gone.clone())]);
        }
    }
}

/// One changed entry costs the same few reads whatever the size of the map.
#[test]
fn reads_follow_the_change_and_not_the_map() {
    let store = MemStore::new();
    let params = ChunkParams::default();
    let nothing = Some(empty(&store, params).expect("empty"));
    let entries = bulk_entries(50_000, 3);
    let key = entries.keys().nth(20_000).expect("key").clone();
    let old = bulk_load(&store, params, entries).expect("bulk_load");
    let new = apply_batch(&store, &old, vec![BatchOp::Put(key, b"new".to_vec())]).expect("put");
    assert_ne!(old, new);
    let total = reachable_chunks(&store, &old).expect("walk").len();
    assert!(total > 200, "{total}");
    let height = u64::from(old.height());
    let pairs = [
        (Some(old.clone()), Some(new)),
        (Some(old.clone()), Some(old)),
        (nothing.clone(), nothing),
    ];

    store.reset_counters();
    chunk_set_change(&store, &pairs).expect("change");
    assert!(store.reads() <= 5 * height, "{} reads", store.reads());

    store.reset_counters();
    chunk_set_change(&store, &pairs[1..]).expect("change");
    assert_eq!(store.reads(), 0);
}

/// A whole small map can be one node of a larger one.
#[test]
fn a_root_that_is_a_node_of_another_map_is_not_removed() {
    let store = MemStore::new();
    let all = bulk_entries(3000, 7);
    let big = build(&store, &all);
    let nodes = chunks(&store, [Some(big.clone())].iter());
    let small = (1..200)
        .map(|n| build(&store, &all.clone().into_iter().take(n).collect()))
        .find(|root| nodes.contains(&root.hash()))
        .expect("a prefix that is one leaf of the larger map");
    let pairs = vec![(Some(small), None), (Some(big.clone()), Some(big))];
    check(&store, &pairs);
    let change = chunk_set_change(&store, &pairs).expect("change");
    assert!(change.removed.is_empty());
}
