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

/// 11,020 nodes and about 22,000 relationships, in some 430 chunks: an
/// operation that reads or writes a whole map where it needs a path goes well
/// over its budget.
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

/// The most chunks an operation may read and write.
struct Budget {
    reads: u64,
    writes: u64,
}

/// Runs operations, each on a handle that has read nothing yet, and collects
/// those that are off budget.
struct Costs<'a> {
    path: &'a Path,
    table: String,
    wrong: Vec<&'static str>,
}

impl Costs<'_> {
    /// The budgets are about half as much again as was measured. One at three
    /// times the cost or more would let too much through, so it is wrong too.
    fn check(&mut self, name: &'static str, budget: Budget, operation: impl FnOnce(&Repository)) {
        let repo = Repository::open(self.path).expect("open");
        operation(&repo);
        let (reads, writes) = (repo.store().chunks_read(), repo.store().chunks_written());
        self.table += &format!(
            "{name}: read {reads} (budget {}), wrote {writes} (budget {})\n",
            budget.reads, budget.writes
        );
        let fits = |cost: u64, budget: u64| cost <= budget && budget <= 3 * cost;
        if !fits(reads, budget.reads) || !fits(writes, budget.writes) {
            self.wrong.push(name);
        }
    }

    fn query(&mut self, name: &'static str, reads: u64, rows: usize, cypher: &str) {
        self.check(name, Budget { reads, writes: 0 }, |repo| {
            let outcome = Session::new(repo).run(cypher).expect(name);
            assert_eq!(outcome.result().rows.len(), rows, "{name}");
        });
    }
}

#[test]
fn everyday_operations_stay_within_their_chunk_budgets() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("repo");
    build(&path);
    let mut costs = Costs {
        path: &path,
        table: String::new(),
        wrong: Vec::new(),
    };
    let budget = |reads, writes| Budget { reads, writes };

    costs.query(
        "query by key",
        8,
        1,
        "MATCH (h:Host {hostname: 'host-77'}) RETURN h.os",
    );
    costs.query(
        "query by index",
        30,
        14,
        "MATCH (c:Certificate {not_after: 3}) RETURN c.cn",
    );
    costs.query(
        "query by index range",
        27,
        14,
        "MATCH (c:Certificate) WHERE c.not_after < 1 RETURN c.cn",
    );
    costs.query(
        "query one hop",
        17,
        3,
        "MATCH (:Host {hostname: 'host-77'})-[:RUNS]->(s) RETURN s.name",
    );
    costs.query(
        "query two hops, one of them backwards",
        125,
        1,
        "MATCH (:Host {hostname: 'host-77'})-[:RUNS]->()<-[:RUNS]-(o) RETURN count(o)",
    );
    costs.check("save one SET", budget(26, 11), |repo| {
        Session::new(repo)
            .run("MATCH (h:Host {hostname: 'host-77'}) SET h.decommissioned = true")
            .expect("set");
        repo.reset_workspace_to_head().expect("reset");
    });
    costs.check("commit, no index touched", budget(20, 6), |repo| {
        change(repo, [100], "decommissioned", |_| Value::Bool(true));
    });
    // Host.os and (Host.os, Host.criticality).
    costs.check("commit, two indexes touched", budget(36, 20), |repo| {
        change(repo, [200], "os", |_| text("plan9"));
    });

    let repo = Repository::open(&path).expect("open");
    repo.create_branch("side", None).expect("branch");
    change(&repo, [300], "os", |_| text("ours"));
    repo.checkout_branch("side").expect("checkout");
    change(&repo, [1_700], "os", |_| text("theirs"));
    costs.check("diff", budget(15, 0), |repo| {
        let diff = repo.diff("main", "side").expect("diff");
        assert_eq!(diff.nodes.len(), 2);
    });
    // Validating a merge reads the whole graph and builds its indexes again, so
    // this budget holds it to about one pass.
    costs.check("merge", budget(630, 110), |repo| {
        let outcome = repo.merge("main", "merge").expect("merge");
        assert!(matches!(outcome, MergeOutcome::Merged(_)), "{outcome:?}");
    });
    costs.check("import ten changed nodes", budget(75, 40), |repo| {
        assert!(import_ten(repo, "imported"));
    });
    costs.check("import them again", budget(24, 16), |repo| {
        assert!(!import_ten(repo, "imported"));
    });

    assert!(
        costs.wrong.is_empty(),
        "off budget: {:?}\n{}",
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
/// `gc` storing a rewritten chunk as a delta against the one it replaced.
#[test]
fn history_packs_small() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("repo");
    build(&path);
    let repo = Repository::open(&path).expect("open");
    change(&repo, 0..HOSTS, "serial", |i| serial(i, 0));
    let base = repo.gc().expect("gc");

    let (loose, written) = (loose_bytes(&repo), repo.store().chunks_written());
    for round in 1..=20 {
        // 1% of the hosts, spread out, and different ones each time.
        let hosts = (0..HOSTS / 100).map(|i| (i * 97 + round * 31) % HOSTS);
        change(&repo, hosts, "serial", |i| serial(i, round));
    }
    let loose = loose_bytes(&repo) - loose;
    let written = repo.store().chunks_written() - written;
    let after = repo.gc().expect("gc");

    let deltas = (after.deltas - base.deltas) as u64;
    let packed = after.pack_bytes - base.pack_bytes;
    println!("{written} chunks written, {deltas} deltas; {loose} bytes loose, {packed} packed");
    // A chunk that a split adds replaces nothing, so not all of them are.
    assert!(
        deltas * 100 >= written * 80,
        "{deltas} deltas for {written} chunks written"
    );
    assert!(
        packed * 2 <= loose,
        "{packed} bytes packed from {loose} loose"
    );
}
