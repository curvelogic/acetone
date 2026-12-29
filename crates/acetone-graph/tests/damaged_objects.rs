//! Objects that are well formed but wrong: the bytes stored under an address
//! are another valid object, so git's checks on read pass and only hashing
//! finds them (ADR-0012). `fsck` must name each one, and `gc` must refuse
//! before it writes a pack or deletes any object, whether the object is loose or
//! packed. `migrate` must refuse too, or it would copy the damage under a new,
//! valid hash.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use acetone_graph::fsck::{self, FindingKind, FsckReport};
use acetone_graph::repo::{InitOptions, Repository};
use acetone_graph::{GraphError, MigrateReport, Rechunk, rewrite_history};
use acetone_model::Value;
use acetone_model::graph_keys::{EdgeKey, NodeKey};
use acetone_model::records::{EdgeRecord, NodeRecord};
use acetone_store::{Hash, RefStore};

/// A repository with two commits, and the objects each one added.
struct Fixture {
    _dir: tempfile::TempDir,
    git_dir: PathBuf,
    old: Version,
    new: Version,
}

struct Version {
    commit: Hash,
    manifest: Hash,
    nodes: Hash,
}

fn commit_node(repo: &Repository, key: &str) -> Version {
    let mut tx = repo.begin_write().expect("begin");
    let key = NodeKey::new("Host", vec![Value::String(key.to_owned())]).expect("key");
    tx.put_node(&key, &NodeRecord::new([], BTreeMap::new()))
        .expect("put");
    let commit = tx.commit("add a host", &[], None).expect("commit");
    let store = repo.store();
    Version {
        commit,
        manifest: store
            .commit_manifest_id(&commit)
            .expect("read")
            .expect("manifest"),
        nodes: repo.workspace_manifest().expect("manifest").nodes.hash,
    }
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = Repository::init(&dir.path().join("graph.git"), InitOptions::default()).expect("i");
    let old = commit_node(&repo, "a");
    let new = commit_node(&repo, "b");
    assert!(fsck::check(&repo).expect("fsck").is_clean());
    Fixture {
        git_dir: repo.store().common_dir().to_owned(),
        _dir: dir,
        old,
        new,
    }
}

impl Fixture {
    fn open(&self) -> Repository {
        Repository::open(&self.git_dir).expect("open")
    }

    fn loose(&self, hash: &Hash) -> PathBuf {
        let hex = hash.to_hex();
        self.git_dir.join("objects").join(&hex[..2]).join(&hex[2..])
    }

    /// Store the loose object `from` under `to`'s name as well.
    fn overwrite_loose(&self, from: &Hash, to: &Hash) {
        let bytes = std::fs::read(self.loose(from)).expect("read loose");
        std::fs::remove_file(self.loose(to)).expect("remove loose");
        std::fs::write(self.loose(to), bytes).expect("write loose");
    }

    /// Point `to`'s entry in the only pack index at `from`'s object.
    fn redirect_packed(&self, from: &Hash, to: &Hash) {
        let pack_dir = self.git_dir.join("objects/pack");
        let idx = std::fs::read_dir(pack_dir)
            .expect("pack dir")
            .map(|entry| entry.expect("entry").path())
            .find(|path| path.extension().is_some_and(|x| x == "idx"))
            .expect("an index");
        let mut bytes = std::fs::read(&idx).expect("read index");
        // Version 2: header, fanout, ids, CRCs, offsets.
        let ids = 8 + 256 * 4;
        let count = u32::from_be_bytes(bytes[ids - 4..ids].try_into().expect("four")) as usize;
        let position = |hash: &Hash| {
            (0..count)
                .find(|i| bytes[ids + i * 20..ids + (i + 1) * 20] == *hash.as_bytes())
                .expect("packed")
        };
        let offset = |i: usize| ids + count * 24 + i * 4;
        let (from, to) = (offset(position(from)), offset(position(to)));
        bytes.copy_within(from..from + 4, to);
        std::fs::remove_file(&idx).expect("remove index");
        std::fs::write(&idx, bytes).expect("write index");
    }

    fn workspace_tree(&self) -> Hash {
        let repo = self.open();
        let target = repo.store().read_ref("refs/worktree/acetone/workspace");
        target.expect("read").expect("workspace")
    }

    fn fsck(&self) -> FsckReport {
        fsck::check_path(&self.git_dir).expect("fsck")
    }

    /// Run gc, which must fail naming `hash` and leave every file as it was.
    fn gc_refuses(&self, hash: &Hash) {
        let before = files(&self.git_dir);
        let err = self.open().gc().expect_err("gc must refuse").to_string();
        assert!(
            err.contains(&format!("object {hash} is damaged")),
            "gc must name the object: {err}"
        );
        assert_eq!(before, files(&self.git_dir), "gc changed the repository");
    }
}

/// Rebuild all history with chunks of another size, so every commit changes.
fn migrate(repo: &Repository) -> Result<MigrateReport, GraphError> {
    let rechunk = Rechunk::from_raw(256, 8, 4096).expect("params");
    rewrite_history(repo, &rechunk)
}

impl Fixture {
    fn refs(&self) -> Vec<(String, Hash)> {
        self.open().store().list_refs("refs/").expect("list refs")
    }

    /// Run migrate, which must fail naming `hash` and leave every ref alone.
    fn migrate_refuses(&self, hash: &Hash) {
        let before = self.refs();
        let err = migrate(&self.open()).expect_err("migrate must refuse");
        let err = err.to_string();
        assert!(
            err.contains(&format!("object {hash} is damaged")),
            "migrate must name the object: {err}"
        );
        assert_eq!(before, self.refs(), "migrate moved a ref");
    }
}

/// Every file under `dir` with its contents.
fn files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    for entry in std::fs::read_dir(dir).expect("read_dir") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            found.extend(files(&path));
        } else {
            let bytes = std::fs::read(&path).expect("read");
            found.insert(path, bytes);
        }
    }
    found
}

/// `report` has an error of `kind` that says `hash` is damaged.
fn assert_names(report: &FsckReport, kind: FindingKind, hash: &Hash) {
    let wanted = format!("object {hash} is damaged");
    assert!(
        report
            .errors()
            .any(|f| f.kind == kind && f.detail.contains(&wanted)),
        "no {kind:?} error saying {wanted:?} in {:?}",
        report.findings
    );
}

type Pick = fn(&Version) -> &Hash;

const CASES: [(Pick, FindingKind); 3] = [
    (|v| &v.nodes, FindingKind::CorruptChunk),
    (|v| &v.manifest, FindingKind::Commit),
    (|v| &v.commit, FindingKind::Commit),
];

#[test]
fn a_loose_object_with_another_objects_contents_is_found() {
    for (pick, kind) in CASES {
        let f = fixture();
        let (from, to) = (pick(&f.old), pick(&f.new));
        f.overwrite_loose(from, to);
        assert_names(&f.fsck(), kind, to);
        f.gc_refuses(to);
        f.migrate_refuses(to);
    }
}

#[test]
fn a_packed_object_with_another_objects_contents_is_found() {
    for (pick, kind) in CASES {
        let f = fixture();
        f.open().gc().expect("gc");
        let (from, to) = (pick(&f.old), pick(&f.new));
        assert!(
            !f.loose(to).exists(),
            "the only copy must be the packed one"
        );
        f.redirect_packed(from, to);
        assert_names(&f.fsck(), kind, to);
        f.gc_refuses(to);
        f.migrate_refuses(to);
    }
}

/// The damaged chunk's own finding carries its address, for tools.
#[test]
fn a_damaged_chunk_is_named_in_the_finding() {
    let f = fixture();
    f.overwrite_loose(&f.old.nodes, &f.new.nodes);
    let report = f.fsck();
    assert!(
        report
            .errors()
            .any(|e| e.kind == FindingKind::CorruptChunk && e.chunk == Some(f.new.nodes)),
        "{:?}",
        report.findings
    );
    // Ordinary reads do not hash, so the branch still resolves.
    assert!(f.open().store().read_ref("refs/heads/main").is_ok());
}

/// Damage in an older version, which a branch names, behind a sound head.
#[test]
fn migrate_finds_a_damaged_object_in_an_older_version() {
    for (pick, _) in CASES {
        let f = fixture();
        let repo = f.open();
        repo.store()
            .write_ref("refs/heads/old", None, &f.old.commit)
            .expect("ref");
        let (from, to) = (pick(&f.new), pick(&f.old));
        f.overwrite_loose(from, to);
        f.migrate_refuses(to);
    }
}

#[test]
fn migrate_finds_a_damaged_tag() {
    let f = fixture();
    let tags = ["one", "two"].map(|name| {
        let repo = f.open();
        repo.create_tag(name, None, Some("a tag")).expect("tag");
        let tag = repo.store().read_ref(&format!("refs/tags/{name}"));
        tag.expect("read").expect("present")
    });
    f.overwrite_loose(&tags[0], &tags[1]);
    f.migrate_refuses(&tags[1]);
}

/// The dirty check reads both without hashing, so without an earlier check
/// the damage would be reported as an uncommitted change.
#[test]
fn migrate_finds_a_damaged_detached_head_and_workspace() {
    let f = fixture();
    let head = f.new.commit.to_hex();
    std::fs::write(f.git_dir.join("HEAD"), format!("{head}\n")).expect("detach");
    f.overwrite_loose(&f.old.commit, &f.new.commit);
    f.migrate_refuses(&f.new.commit);

    let f = fixture();
    let workspace = f.workspace_tree();
    commit_node(&f.open(), "c");
    f.overwrite_loose(&workspace, &f.workspace_tree());
    f.migrate_refuses(&f.workspace_tree());
}

/// A ref's own commit whose stored copy is an object of another kind, or does
/// not inflate, is damage, and not a ref to something else.
#[test]
fn migrate_tells_a_damaged_commit_from_a_ref_to_something_else() {
    let old_branch = || {
        let f = fixture();
        let store = f.open();
        let store = store.store();
        store
            .write_ref("refs/heads/old", None, &f.old.commit)
            .expect("ref");
        f
    };
    let f = old_branch();
    f.overwrite_loose(&f.old.manifest, &f.old.commit);
    f.migrate_refuses(&f.old.commit);

    let f = old_branch();
    f.overwrite_loose(&f.workspace_tree(), &f.old.commit);
    f.migrate_refuses(&f.old.commit);

    for damaged in [|f: &Fixture| f.old.commit, |f: &Fixture| f.old.manifest] {
        let f = old_branch();
        let path = f.loose(&damaged(&f));
        std::fs::remove_file(&path).expect("remove");
        std::fs::write(&path, b"not a zlib stream").expect("write");
        let before = f.refs();
        let err = migrate(&f.open()).expect_err("migrate must refuse");
        assert!(matches!(err, GraphError::Store(_)), "{err:?}");
        assert_eq!(before, f.refs());
    }

    let f = fixture();
    for sound in [f.old.manifest, f.workspace_tree()] {
        let repo = f.open();
        let store = repo.store();
        store
            .write_ref("refs/heads/odd", None, &sound)
            .expect("ref");
        let err = migrate(&repo).expect_err("migrate must refuse");
        assert!(matches!(err, GraphError::NotACommit { .. }), "{err:?}");
        store.delete_ref("refs/heads/odd").expect("delete");
    }
}

/// The old reverse edge map is not read, but the rebuilt one can be the same
/// object, and writing it again does not replace the damaged copy.
#[test]
fn migrate_finds_a_damaged_object_the_new_history_would_use() {
    let f = fixture();
    let repo = f.open();
    let reverse = |from: &str| {
        let host =
            |key: &str| NodeKey::new("Host", vec![Value::String(key.to_owned())]).expect("key");
        let mut tx = repo.begin_write().expect("begin");
        let edge = EdgeKey::new(host(from), "LINKS", host("a"), Value::Null).expect("edge");
        tx.put_edge(&edge, &EdgeRecord::new(BTreeMap::new()))
            .expect("put");
        tx.commit("link", &[], None).expect("commit");
        repo.workspace_manifest().expect("manifest").edges_rev.hash
    };
    let (old, new) = (reverse("a"), reverse("b"));
    f.overwrite_loose(&old, &new);
    f.migrate_refuses(&new);
}

/// The refusals above come from the damage and not from the fixture.
#[test]
fn migrate_rewrites_a_sound_repository() {
    let f = fixture();
    let before = f.refs();
    assert_eq!(migrate(&f.open()).expect("migrate").commits_rewritten, 2);
    assert_ne!(before, f.refs());
    assert!(f.fsck().is_clean());
}
