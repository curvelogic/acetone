//! What everyday operations cost, in chunks read and written, on the lab's
//! asset registry at the chunk parameters acetone ships. Unlike a time, a count
//! is the same on every machine, so it can fail a test.

use std::collections::BTreeMap;
use std::path::Path;

use acetone_cypher::session::Session;
use acetone_graph::import::{ImportOptions, ImportOutcome, ImportRecord, Provenance, VecExtractor};
use acetone_graph::merge::MergeOutcome;
use acetone_graph::repo::default_chunk_params;
use acetone_graph::{InitOptions, Repository, import};
use acetone_lab::Shape;
use acetone_model::Value;
use acetone_model::graph_keys::NodeKey;
use acetone_model::records::NodeRecord;

/// 11,020 nodes and about 22,000 relationships, in some 460 chunks: about 370
/// of nodes, 30 of relationships each way round, and 11 or 12 for each index.
const HOSTS: usize = 5_000;

fn build(path: &Path) {
    let repo = Repository::init(path, InitOptions::default()).expect("init");
    acetone_lab::build(&repo, Shape::from_scale(HOSTS)).expect("build");
    let manifest = repo.workspace_manifest().expect("manifest");
    assert_eq!(manifest.chunk_params, default_chunk_params());
}

fn text(value: &str) -> Value {
    Value::String(value.to_owned())
}

/// Set `property` on each of `hosts` and commit.
fn change(
    repo: &Repository,
    hosts: impl IntoIterator<Item = usize>,
    property: &str,
    value: impl Fn(usize) -> Value,
) {
    let snapshot = repo.workspace_snapshot().expect("snapshot");
    let mut tx = repo.begin_write().expect("begin");
    for i in hosts {
        let key = NodeKey::new("Host", vec![text(&format!("host-{i}"))]).expect("key");
        let record = snapshot.get_node(&key).expect("get").expect("a host");
        let mut properties = record.properties().clone();
        properties.insert(property.to_owned(), value(i));
        tx.put_node(&key, &NodeRecord::new([], properties))
            .expect("put");
    }
    tx.commit("change", &[], None).expect("commit");
}

/// Import ten hosts whose `os` is `os`, and say whether it made a commit.
fn import_ten(repo: &Repository, os: &str) -> bool {
    let records = (0..10)
        .map(|i| ImportRecord::Node {
            label: "Host".into(),
            labels: Vec::new(),
            properties: BTreeMap::from([
                ("hostname".to_owned(), text(&format!("host-{}", i * 450))),
                ("os".to_owned(), text(os)),
            ]),
        })
        .collect();
    let options = ImportOptions {
        branch: None,
        message: None,
        provenance: Provenance {
            source: "ten hosts".into(),
            extractor: "bench".into(),
            source_hash: "00".into(),
        },
        author: None,
        batch_size: None,
        schema: Vec::new(),
        autodeclare: false,
    };
    let outcome = import::run(repo, &mut VecExtractor::new("bench", records), options);
    matches!(outcome.expect("import"), ImportOutcome::Committed { .. })
}

/// How far from its expected cost an operation may be, in chunks. It is less
/// than the smallest index takes, so that reading or writing any whole map where a
/// path would do is caught, and more than a small change to a record's size
/// moves.
const TOLERANCE: u64 = 5;

/// Runs operations, each on a handle that has read nothing yet, and collects
/// those that did not cost what they should.
struct Costs<'a> {
    path: &'a Path,
    table: String,
    wrong: Vec<&'static str>,
}

impl Costs<'_> {
    /// Run `operation` and compare the chunks it reads and writes with those
    /// given. One that costs less is wrong too, or the test would come to allow
    /// more than it says.
    fn check(
        &mut self,
        name: &'static str,
        (reads, writes): (u64, u64),
        operation: impl FnOnce(&Repository),
    ) {
        let repo = Repository::open(self.path).expect("open");
        operation(&repo);
        let (read, written) = (repo.store().chunks_read(), repo.store().chunks_written());
        self.table +=
            &format!("{name}: read {read}, expected {reads}; wrote {written}, expected {writes}\n");
        let near =
            |cost: u64, expected: u64| cost.abs_diff(expected) <= TOLERANCE.max(expected / 20);
        if !near(read, reads) || !near(written, writes) {
            self.wrong.push(name);
        }
    }

    fn query(&mut self, name: &'static str, reads: u64, rows: usize, cypher: &str) {
        self.check(name, (reads, 0), |repo| {
            let outcome = Session::new(repo).run(cypher).expect(name);
            assert_eq!(outcome.result().rows.len(), rows, "{name}");
        });
    }
}

#[test]
fn everyday_operations_stay_near_their_expected_cost() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("repo");
    build(&path);
    let mut costs = Costs {
        path: &path,
        table: String::new(),
        wrong: Vec::new(),
    };

    costs.query(
        "query by key",
        5,
        1,
        "MATCH (h:Host {hostname: 'host-77'}) RETURN h.os",
    );
    costs.query(
        "query by index",
        20,
        14,
        "MATCH (c:Certificate {not_after: 3}) RETURN c.cn",
    );
    costs.query(
        "query by index range",
        18,
        14,
        "MATCH (c:Certificate) WHERE c.not_after < 1 RETURN c.cn",
    );
    costs.query(
        "query one hop",
        11,
        3,
        "MATCH (:Host {hostname: 'host-77'})-[:RUNS]->(s) RETURN s.name",
    );
    costs.query(
        "query one hop backwards",
        11,
        1,
        "MATCH (:Certificate {serial: 'cert-77'})<-[:HAS_CERT]-(h) RETURN h.os",
    );
    costs.query(
        "query two hops, one of them backwards",
        82,
        1,
        "MATCH (:Host {hostname: 'host-77'})-[:RUNS]->()<-[:RUNS]-(o) RETURN count(o)",
    );
    costs.check("save one SET", (13, 5), |repo| {
        Session::new(repo)
            .run("MATCH (h:Host {hostname: 'host-77'}) SET h.decommissioned = true")
            .expect("set");
        repo.reset_workspace_to_head().expect("reset");
    });
    costs.check("commit, no index touched", (13, 4), |repo| {
        change(repo, [100], "decommissioned", |_| Value::Bool(true));
    });
    // Host.os and (Host.os, Host.criticality).
    costs.check("commit, two indexes touched", (24, 13), |repo| {
        change(repo, [200], "os", |_| text("plan9"));
    });

    let repo = Repository::open(&path).expect("open");
    repo.create_branch("side", None).expect("branch");
    change(&repo, [300], "os", |_| text("ours"));
    repo.checkout_branch("side").expect("checkout");
    change(&repo, [1_700], "os", |_| text("theirs"));
    costs.check("diff", (10, 0), |repo| {
        let diff = repo.diff("main", "side").expect("diff");
        assert_eq!(diff.nodes.len(), 2);
    });
    // Validating a merge reads the whole graph and builds its indexes again.
    costs.check("merge", (420, 73), |repo| {
        let outcome = repo.merge("main", "merge").expect("merge");
        assert!(matches!(outcome, MergeOutcome::Merged(_)), "{outcome:?}");
    });
    costs.check("import ten changed nodes", (48, 25), |repo| {
        assert!(import_ten(repo, "imported"));
    });
    costs.check("import them again", (16, 11), |repo| {
        assert!(!import_ten(repo, "imported"));
    });

    assert!(
        costs.wrong.is_empty(),
        "not at the expected cost: {:?}\n{}",
        costs.wrong,
        costs.table
    );
}

/// The bytes of every loose object.
fn loose_bytes(repo: &Repository) -> u64 {
    let mut total = 0;
    for shard in std::fs::read_dir(repo.store().git_dir().join("objects")).expect("objects") {
        let shard = shard.expect("entry");
        if shard.file_name().len() != 2 {
            continue; // info/ and pack/
        }
        for object in std::fs::read_dir(shard.path()).expect("shard") {
            total += object.expect("entry").metadata().expect("metadata").len();
        }
    }
    total
}

/// Sixty-four hex digits, as a serial number or digest might be: the lab's own
/// records are so alike that they compress to a tenth, and hide what is kept.
fn serial(host: usize, version: usize) -> Value {
    let mut state = (host * 1_000 + version) as u64;
    let mut word = || {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mixed = (state ^ (state >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        let mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        mixed ^ (mixed >> 31)
    };
    text(&format!(
        "{:016x}{:016x}{:016x}{:016x}",
        word(),
        word(),
        word(),
        word()
    ))
}

/// The retention that docs/notes/pack-on-write-validation.md measured rests on
/// `gc` storing a rewritten chunk as a delta against the one it replaced, and the
/// trees that anchor a version's chunks likewise.
#[test]
fn history_packs_small() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("repo");
    build(&path);
    let repo = Repository::open(&path).expect("open");
    change(&repo, 0..HOSTS, "serial", |i| serial(i, 0));
    let base = repo.gc().expect("gc");

    let loose = loose_bytes(&repo);
    for round in 1..=20 {
        // 1% of the hosts, spread out, and different ones each time.
        let hosts = (0..HOSTS / 100).map(|i| (i * 97 + round * 31) % HOSTS);
        change(&repo, hosts, "serial", |i| serial(i, round));
    }
    let loose = loose_bytes(&repo) - loose;
    let after = repo.gc().expect("gc");

    let deltas = after.deltas - base.deltas;
    let objects = after.objects - base.objects;
    let packed = after.pack_bytes - base.pack_bytes;
    println!("{objects} objects, {deltas} deltas; {loose} bytes loose, {packed} packed");
    // 1,100 of them are chunks and 1,340 anchor trees. What has no predecessor, or
    // is too small for a delta to pay, is whole.
    assert!(
        deltas * 100 >= objects * 75,
        "{deltas} deltas for {objects} objects"
    );
    assert!(
        packed * 4 <= loose,
        "{packed} bytes packed from {loose} loose"
    );
}
