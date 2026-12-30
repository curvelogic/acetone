//! Deleting unreachable objects (ADR-0095): what goes, what stays, and that a
//! writer running beside `gc` never loses an object it relies on.

mod common;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use acetone_store::{
    ChunkStore, CommitStore, ConsolidateOptions, ConsolidateStats, GitStore, Hash, NewCommit,
    RefStore,
};
use common::{git, git_stdin, new_store, repo_path};

const DAY: Duration = Duration::from_secs(24 * 60 * 60);
const LIST: &str = "acetone-unreachable";

fn gc(store: &GitStore) -> ConsolidateStats {
    store
        .consolidate(ConsolidateOptions::default())
        .expect("consolidate")
}

/// `gc` of the graph on `refs/heads/graph` beside code on every other ref.
fn co_tenant_gc(store: &GitStore) -> ConsolidateStats {
    store
        .consolidate_scoped(ConsolidateOptions::default(), &|name| {
            name == "refs/heads/graph"
        })
        .expect("consolidate")
}

/// Commit one chunk with no parent and point `name` at it, so that whatever
/// `name` reached before is dropped. Returns the chunk and the commit.
fn commit(store: &GitStore, name: &str, chunk: &str) -> (Hash, Hash) {
    let hash = store.put(chunk.as_bytes()).expect("put");
    let mut new = NewCommit::new(chunk.as_bytes(), "summary\n", chunk);
    let anchors = [hash];
    new.anchors = &anchors;
    let commit = store.create_commit(&new).expect("commit");
    store.overwrite_ref(name, &commit).expect("ref");
    (hash, commit)
}

fn loose_path(repo: &Path, hex: &str) -> PathBuf {
    repo.join("objects").join(&hex[..2]).join(&hex[2..])
}

fn loose(repo: &Path) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    for shard in std::fs::read_dir(repo.join("objects")).expect("objects") {
        let shard = shard.expect("entry");
        let name = shard.file_name().into_string().expect("utf-8");
        if name.len() == 2 {
            for object in std::fs::read_dir(shard.path()).expect("shard") {
                let rest = object.expect("entry").file_name();
                found.insert(format!("{name}{}", rest.to_str().expect("utf-8")));
            }
        }
    }
    found
}

fn set_age(path: &Path, age: Duration) {
    std::fs::File::open(path)
        .and_then(|f| f.set_modified(SystemTime::now() - age))
        .expect("set age");
}

fn age_files(repo: &Path, age: Duration) {
    for hex in loose(repo) {
        set_age(&loose_path(repo, &hex), age);
    }
}

fn age_list(repo: &Path, age: Duration) {
    let path = repo.join(LIST);
    let aged: String = std::fs::read_to_string(&path)
        .expect("list")
        .lines()
        .map(|line| {
            let (hex, at) = line.split_once(' ').expect("two fields");
            let at: u64 = at.parse().expect("seconds");
            format!("{hex} {}\n", at - age.as_secs())
        })
        .collect();
    std::fs::write(path, aged).expect("write list");
}

/// As if `age` had passed since the last run.
fn pass_time(repo: &Path, age: Duration) {
    for hex in loose(repo) {
        let path = loose_path(repo, &hex);
        let at = std::fs::metadata(&path).and_then(|m| m.modified());
        set_age(&path, at.expect("mtime").elapsed().expect("past") + age);
    }
    age_list(repo, age);
}

#[test]
fn an_unreachable_object_goes_after_the_grace_period_and_not_before() {
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    let (old, _) = commit(&store, "refs/heads/main", "old");
    gc(&store);
    let (new, _) = commit(&store, "refs/heads/main", "new");

    let stats = gc(&store);
    assert!(stats.unpacked > 0);
    assert_eq!((stats.expired, stats.unexpired), (0, stats.unpacked));
    let waiting = stats.unexpired;

    pass_time(&repo, 13 * DAY);
    assert_eq!(gc(&store).expired, 0);
    pass_time(&repo, 2 * DAY);
    let stats = gc(&store);
    assert_eq!((stats.expired, stats.unexpired), (waiting, 0));

    assert!(loose(&repo).is_empty(), "{:?}", loose(&repo));
    assert!(!repo.join("objects/acetone-gc").exists());
    let store = GitStore::open(&repo).expect("reopen");
    assert!(store.get(&old).expect("get").is_none());
    assert!(store.get(&new).expect("get").is_some());
    git(&repo, &["fsck", "--strict"]);
}

/// The file of an object can be years old when the object becomes unreachable,
/// so its age alone says nothing about who is still reading it. And an object
/// long on the list may just have been wanted again.
#[test]
fn both_the_file_and_the_first_sighting_must_be_old() {
    for (files, list) in [(true, false), (false, true)] {
        let (dir, store) = new_store();
        let repo = repo_path(&dir);
        commit(&store, "refs/heads/main", "old");
        commit(&store, "refs/heads/main", "new");
        gc(&store);
        let before = loose(&repo);
        assert!(!before.is_empty());
        if files {
            age_files(&repo, 100 * DAY);
        }
        if list {
            age_list(&repo, 100 * DAY);
        }
        assert_eq!(gc(&store).expired, 0, "files {files}, list {list}");
        assert_eq!(loose(&repo), before);
    }
}

#[test]
fn the_grace_period_can_be_changed_or_the_deletion_turned_off() {
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    commit(&store, "refs/heads/main", "old");
    commit(&store, "refs/heads/main", "new");
    gc(&store);
    pass_time(&repo, 100 * DAY);

    let mut options = ConsolidateOptions::default();
    options.expire_unreachable = None;
    assert_eq!(store.consolidate(options.clone()).expect("gc").expired, 0);
    options.expire_unreachable = Some(200 * DAY);
    assert_eq!(store.consolidate(options.clone()).expect("gc").expired, 0);
    options.expire_unreachable = Some(50 * DAY);
    assert!(store.consolidate(options.clone()).expect("gc").expired > 0);

    // With no grace period one run is enough.
    commit(&store, "refs/heads/main", "newer");
    gc(&store);
    commit(&store, "refs/heads/main", "newest");
    options.expire_unreachable = Some(Duration::ZERO);
    assert!(store.consolidate(options).expect("gc").expired > 0);
    assert!(loose(&repo).is_empty());
}

/// Git records names in many places besides refs. Each case drops a commit from
/// its branch and leaves its hash in one of them.
#[test]
fn whatever_git_still_names_is_kept() {
    type Leave = fn(&Path, &str);
    let cases: [(&str, Leave); 9] = [
        ("nothing", |_, _| {}),
        ("a reflog", |repo, hash| {
            let null = "0".repeat(40);
            std::fs::create_dir_all(repo.join("logs/refs/heads")).expect("dir");
            let line = format!("{hash} {null} A <a@example.invalid> 1 +0000\tmoved\n");
            std::fs::write(repo.join("logs/refs/heads/main"), line).expect("reflog");
        }),
        ("ORIG_HEAD", |repo, hash| {
            std::fs::write(repo.join("ORIG_HEAD"), format!("{hash}\n")).expect("write");
        }),
        ("FETCH_HEAD", |repo, hash| {
            let line = format!("{hash}\tnot-for-merge\tbranch 'x' of somewhere\n");
            std::fs::write(repo.join("FETCH_HEAD"), line).expect("write");
        }),
        ("a rebase in another worktree", |repo, hash| {
            let rebase = repo.join("worktrees/wt/rebase-merge");
            git(repo, &["worktree", "add", "--detach", "../wt", "main"]);
            std::fs::create_dir_all(&rebase).expect("dir");
            std::fs::write(rebase.join("orig-head"), hash).expect("write");
        }),
        ("a bisect in another worktree", |repo, hash| {
            git(repo, &["worktree", "add", "--detach", "../wt", "main"]);
            let refs = repo.join("worktrees/wt/refs/bisect");
            std::fs::create_dir_all(&refs).expect("dir");
            std::fs::write(refs.join("bad"), format!("{hash}\n")).expect("write");
        }),
        ("a reflog of another worktree", |repo, hash| {
            git(repo, &["worktree", "add", "--detach", "../wt", "main"]);
            let logs = repo.join("worktrees/wt/logs");
            std::fs::create_dir_all(&logs).expect("dir");
            let line = format!("{hash} {hash} A <a@example.invalid> 1 +0000\tmoved\n");
            std::fs::write(logs.join("HEAD"), line).expect("write");
        }),
        ("a commit-graph", |repo, hash| {
            let write = ["commit-graph", "write", "--stdin-commits"];
            git_stdin(repo, &write, format!("{hash}\n").as_bytes());
        }),
        ("a split commit-graph", |repo, hash| {
            let write = ["commit-graph", "write", "--split", "--stdin-commits"];
            git_stdin(repo, &write, format!("{hash}\n").as_bytes());
        }),
    ];
    for (place, leave) in cases {
        let (dir, store) = new_store();
        let repo = repo_path(&dir);
        let (chunk, dropped) = commit(&store, "refs/heads/main", "old");
        commit(&store, "refs/heads/main", "new");
        gc(&store);
        leave(&repo, &dropped.to_hex());
        pass_time(&repo, 15 * DAY);
        let stats = gc(&store);
        assert_eq!(stats.expired > 0, place == "nothing", "{place}");
        // Named, so not on the list either: its grace period has not begun.
        assert_eq!(stats.unexpired, 0, "{place}");
        let there = GitStore::open(&repo)
            .expect("open")
            .get(&chunk)
            .expect("get");
        assert_eq!(there.is_some(), place != "nothing", "{place}");
        git(&repo, &["fsck", "--strict"]);
    }
}

/// The start of a workspace and the journal of a `migrate` name commits in the
/// text of a blob, where no walk of the object graph sees them.
#[test]
fn a_commit_that_acetones_own_records_name_is_kept() {
    for record in ["none", "workspace", "journal"] {
        let (dir, store) = new_store();
        let repo = repo_path(&dir);
        let (chunk, dropped) = commit(&store, "refs/heads/main", "old");
        commit(&store, "refs/heads/main", "new");
        match record {
            "workspace" => {
                let start = acetone_store::WorkspaceStart::Commit(dropped);
                let tree = store
                    .write_workspace_tree_from(b"manifest", &[], Some(&start))
                    .expect("tree");
                let name = "refs/worktree/acetone/workspace";
                store.overwrite_ref(name, &tree).expect("ref");
            }
            "journal" => {
                let text = format!("refs/heads/main {dropped} {dropped}\n");
                let blob = store.put(text.as_bytes()).expect("put");
                let name = "refs/acetone/migrate-journal";
                store.overwrite_ref(name, &blob).expect("ref");
            }
            _ => {}
        }
        gc(&store);
        pass_time(&repo, 15 * DAY);
        assert_eq!(gc(&store).expired > 0, record == "none", "{record}");
        let there = GitStore::open(&repo).expect("open");
        let there = there.get(&chunk).expect("get").is_some();
        assert_eq!(there, record != "none", "{record}");
    }
}

/// Outside a bare repository git's settings have every save of the workspace
/// logged. Such a line keeps nothing, and goes with what it names; one that
/// names something still there stays.
#[test]
fn the_log_of_a_private_ref_keeps_nothing_and_stays_valid() {
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    git(&repo, &["config", "core.logAllRefUpdates", "always"]);
    let store_ = GitStore::open(&repo).expect("reopen");
    drop(store);
    let store = store_;
    let name = "refs/worktree/acetone/workspace";
    let save = |text: &str| {
        let chunk = store.put(text.as_bytes()).expect("put");
        let tree = store
            .write_workspace_tree(text.as_bytes(), &[chunk])
            .expect("tree");
        store.overwrite_ref(name, &tree).expect("ref");
        tree
    };
    let (first, second) = (save("one"), save("two"));
    let log = repo.join("logs").join(name);
    let read = || std::fs::read_to_string(&log).expect("reflog");
    assert_eq!(read().lines().count(), 2);
    gc(&store);
    pass_time(&repo, 15 * DAY);
    let (third, last) = (save("three"), save("four"));

    // While its ref is locked the log cannot be changed, so nothing goes.
    let lock = repo.join(format!("{name}.lock"));
    std::fs::write(&lock, "").expect("lock");
    assert_eq!(gc(&store).expired, 0);
    std::fs::remove_file(&lock).expect("unlock");

    assert!(gc(&store).expired > 0);
    assert!(!loose_path(&repo, &first.to_hex()).exists());
    let left = read();
    assert!(!left.contains(&first.to_hex()), "{left}");
    // `second` was only dropped after the first run, so it stays.
    for kept in [second, third, last] {
        assert!(left.contains(&kept.to_hex()), "{left}");
    }
    git(&repo, &["fsck", "--strict"]);
}

#[test]
fn a_file_staged_in_an_index_is_kept() {
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    commit(&store, "refs/heads/main", "kept");
    git(&repo, &["worktree", "add", "--detach", "../wt", "main"]);
    let staged = git_stdin(&repo, &["hash-object", "-w", "--stdin"], b"staged");
    let staged = staged.trim();
    let entry = format!("100644,{staged},notes.txt");
    let wt = dir.path().join("wt");
    git(&wt, &["update-index", "--add", "--cacheinfo", &entry]);
    let other = git_stdin(&repo, &["hash-object", "-w", "--stdin"], b"not staged");
    gc(&store);
    pass_time(&repo, 15 * DAY);
    assert_eq!(gc(&store).expired, 1);
    assert!(loose_path(&repo, staged).exists());
    assert!(!loose_path(&repo, other.trim()).exists());
}

/// A new tree over old chunks is a save whose ref has yet to move.
#[test]
fn what_a_young_object_refers_to_is_kept() {
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    let (chunk, _) = commit(&store, "refs/heads/main", "old");
    commit(&store, "refs/heads/main", "new");
    gc(&store);
    pass_time(&repo, 15 * DAY);
    let tree = store
        .write_workspace_tree(b"manifest", &[chunk])
        .expect("tree");
    // The writer found the chunk stored and did not write it again.
    set_age(&loose_path(&repo, &chunk.to_hex()), 15 * DAY);
    assert!(gc(&store).expired > 0, "the old trees and commit go");
    assert!(loose_path(&repo, &chunk.to_hex()).exists());
    store
        .overwrite_ref("refs/worktree/acetone/workspace", &tree)
        .expect("ref");
    git(&repo, &["fsck", "--strict"]);
}

/// git's own `gc` moves unreachable objects into a cruft pack, where they last
/// for its own grace period. What they refer to must last as long.
#[test]
fn what_a_packed_unreachable_object_refers_to_is_kept() {
    for co_tenant in [false, true] {
        let run = if co_tenant { co_tenant_gc } else { gc };
        let (dir, store) = new_store();
        let repo = repo_path(&dir);
        let (shared, _) = commit(&store, "refs/heads/graph", "shared");
        run(&store);
        let mut new = NewCommit::new(b"b", "summary\n", "b");
        let anchors = [shared, store.put(b"other").expect("put")];
        new.anchors = &anchors;
        let dropped = store.create_commit(&new).expect("commit").to_hex();
        commit(&store, "refs/heads/graph", "base");
        git(&repo, &["gc", "--cruft"]);
        assert!(!loose_path(&repo, &dropped).exists());
        let packed = git(&repo, &["cat-file", "-t", &dropped]);
        assert_eq!(packed.trim(), "commit");

        // Retires the pack that holds the chunk, which is then loose.
        assert!(run(&store).unpacked > 0);
        assert!(loose_path(&repo, &shared.to_hex()).exists());
        pass_time(&repo, 15 * DAY);
        assert!(run(&store).expired > 0, "the first commit goes");
        git(&repo, &["update-ref", "refs/heads/back", &dropped]);
        git(&repo, &["fsck", "--strict"]);
        assert!(store.get(&shared).expect("get").is_some());
    }
}

#[test]
fn storing_an_object_again_starts_its_grace_period_again() {
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    let chunk = store.put(b"a chunk").expect("put");
    let other = store.put(b"another").expect("put");
    gc(&store);
    pass_time(&repo, 15 * DAY);
    assert_eq!(store.put(b"a chunk").expect("put again"), chunk);
    assert_eq!(gc(&store).expired, 1);
    assert!(loose_path(&repo, &chunk.to_hex()).exists());
    assert!(!loose_path(&repo, &other.to_hex()).exists());
}

/// A changed anchor tree that is stored already counts as written again, shards
/// included.
#[test]
fn changing_an_anchor_tree_touches_what_it_finds_stored() {
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    let chunks = [b"one", b"two"].map(|c| store.put(c).expect("put"));
    let base = store.write_anchor_tree(&chunks[..1]).expect("anchors");
    let base = base.expect("not empty");
    let before = loose(&repo);
    let change = || store.change_anchor_tree(base, &[], &chunks[1..]);
    let changed = change().expect("change");
    // The new shard and the new top.
    let written: Vec<String> = loose(&repo).difference(&before).cloned().collect();
    assert_eq!(written.len(), 2);

    age_files(&repo, 15 * DAY);
    assert_eq!(change().expect("change"), changed);
    for hex in written {
        let path = loose_path(&repo, &hex);
        let at = std::fs::metadata(path).and_then(|m| m.modified());
        let age = at.expect("mtime").elapsed().expect("past");
        assert!(age < DAY, "{hex}");
    }
}

/// A handle goes on using a pack index it has loaded. Asked whether an object is
/// stored, it can say yes long after the pack and then the object are gone.
#[test]
fn a_long_lived_writer_does_not_trust_a_pack_that_is_gone() {
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    let (chunk, _) = commit(&store, "refs/heads/main", "old");
    gc(&store);
    let writer = GitStore::open(&repo).expect("open");
    assert!(writer.get(&chunk).expect("get").is_some(), "from the pack");
    writer.put(b"old").expect("put, stored already");
    assert!(
        loose(&repo).is_empty(),
        "a packed object is not written again"
    );

    commit(&store, "refs/heads/main", "new");
    gc(&store);
    pass_time(&repo, 15 * DAY);
    assert!(gc(&store).expired > 0);
    writer.put(b"old").expect("put");
    let reader = GitStore::open(&repo).expect("reopen");
    assert!(reader.get(&chunk).expect("get").is_some());
}

/// If a ref needs a tree that is missing, whatever that tree held looks
/// unreachable, and deleting it would make the damage permanent.
#[test]
fn nothing_is_deleted_while_a_needed_object_is_missing() {
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    let (chunk, dropped) = commit(&store, "refs/heads/main", "kept");
    let tree = git(&repo, &["rev-parse", &format!("{dropped}^{{tree}}")]);
    std::fs::remove_file(loose_path(&repo, tree.trim())).expect("damage");
    age_files(&repo, 15 * DAY);
    let mut options = ConsolidateOptions::default();
    options.expire_unreachable = Some(Duration::ZERO);
    let stats = store.consolidate(options).expect("gc");
    assert!(stats.expiry_skipped.expect("skipped").contains("missing"));
    assert_eq!(stats.expired, 0);
    assert!(loose_path(&repo, &chunk.to_hex()).exists());
}

/// What a pack holds, and so what it needs, cannot be told from a bad index.
#[test]
fn nothing_is_deleted_while_a_pack_has_a_damaged_index() {
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    commit(&store, "refs/heads/main", "base");
    store.put(b"unreachable").expect("put");
    let pack = repo.join("objects/pack");
    let stem = format!("pack-{}", "0".repeat(40));
    std::fs::write(pack.join(format!("{stem}.idx")), "not an index").expect("write");
    let mut options = ConsolidateOptions::default();
    options.expire_unreachable = Some(Duration::ZERO);
    let stats = store.consolidate(options.clone()).expect("gc");
    let why = stats.expiry_skipped.expect("skipped");
    assert!(why.contains("index of a pack"), "{why}");
    assert_eq!(stats.expired, 0);
    std::fs::remove_file(pack.join(format!("{stem}.idx"))).expect("remove");
    assert_eq!(store.consolidate(options).expect("gc").expired, 1);
}

#[test]
fn a_repository_whose_objects_are_precious_loses_none() {
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    store.put(b"unreachable").expect("put");
    git(&repo, &["config", "core.repositoryFormatVersion", "1"]);
    git(&repo, &["config", "extensions.preciousObjects", "true"]);
    let store = GitStore::open(&repo).expect("reopen");
    let mut options = ConsolidateOptions::default();
    options.expire_unreachable = Some(Duration::ZERO);
    let stats = store.consolidate(options).expect("gc");
    let why = stats.expiry_skipped.expect("skipped");
    assert!(why.contains("preciousObjects"), "{why}");
    assert_eq!(stats.expired, 0);
    assert_eq!(loose(&repo).len(), 1);
}

/// Beside code, only what has the shape of a graph's own objects goes.
#[test]
fn beside_code_only_acetones_own_objects_go() {
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    let blob = |text: &str| {
        let hex = git_stdin(&repo, &["hash-object", "-w", "--stdin"], text.as_bytes());
        hex.trim().to_owned()
    };
    let make_tree = |listing: String| {
        let hex = git_stdin(&repo, &["mktree"], listing.as_bytes());
        hex.trim().to_owned()
    };

    let (_, dropped) = commit(&store, "refs/heads/graph", "dropped");
    let graph_objects = loose(&repo);
    let tag = store
        .create_tag(
            "gone",
            &dropped,
            "a tag",
            &acetone_store::Signature {
                name: "a".into(),
                email: "a@example.invalid".into(),
            },
        )
        .expect("tag");
    store
        .write_workspace_tree(b"workspace", &[store.put(b"in a workspace").expect("put")])
        .expect("workspace");
    let mine = loose(&repo);

    // The user's own garbage: a file, a commit of it, and a commit of a
    // checkout that holds a copy of a graph beside a file.
    let file = blob("the user's file\n");
    let plain = make_tree(format!("100644 blob {file}\tfile\n"));
    git(&repo, &["commit-tree", &plain, "-m", "dropped code"]);
    let (_, copied) = commit(&store, "refs/heads/graph", "copied");
    let copied_root = git(&repo, &["rev-parse", &format!("{copied}^{{tree}}")]);
    let inner = git(&repo, &["rev-parse", &format!("{copied}:.acetone")]);
    let mixed = make_tree(format!(
        "040000 tree {}\t.acetone\n100644 blob {file}\tfile\n",
        inner.trim()
    ));
    git(
        &repo,
        &["commit-tree", &mixed, "-m", "a copy beside a file"],
    );
    // Shaped like a graph, but an anchor is not filed under its own hash.
    let shard = make_tree(format!("100644 blob {file}\t{}\n", "0".repeat(38)));
    let anchors = make_tree(format!("040000 tree {shard}\t00\n"));
    let fake = make_tree(format!(
        "040000 tree {anchors}\tchunks\n100644 blob {file}\tmanifest\n"
    ));
    make_tree(format!("040000 tree {fake}\t.acetone\n"));
    let users: BTreeSet<_> = loose(&repo).difference(&mine).cloned().collect();

    // `copied` is dropped too, but the user's mixed commit still holds it.
    commit(&store, "refs/heads/graph", "current");
    co_tenant_gc(&store);
    pass_time(&repo, 15 * DAY);
    let before = loose(&repo);
    let stats = co_tenant_gc(&store);
    let after = loose(&repo);
    let gone: BTreeSet<_> = before.difference(&after).cloned().collect();
    assert_eq!(stats.expired, gone.len());

    // The summary is the same text in every commit, so the live one holds it.
    let summary = git_stdin(&repo, &["hash-object", "--stdin"], b"summary\n");
    for hex in graph_objects.iter().filter(|hex| *hex != summary.trim()) {
        assert!(gone.contains(hex), "{hex} should have gone");
    }
    assert!(gone.contains(&tag.to_hex()));
    assert!(gone.contains(&store.hash_of(b"in a workspace")));
    for hex in &users {
        let of_the_graph = *hex == copied.to_hex() || hex == copied_root.trim();
        assert_eq!(gone.contains(hex), of_the_graph, "{hex}");
    }
    git(&repo, &["fsck", "--strict"]);
}

trait HashOf {
    fn hash_of(&self, data: &[u8]) -> String;
}
impl HashOf for GitStore {
    fn hash_of(&self, data: &[u8]) -> String {
        self.chunk_hasher().put(data).expect("hash").to_hex()
    }
}

/// What comes out of a pack that acetone wrote is acetone's, whatever its shape:
/// an old workspace ref names a bare manifest, not a tree.
#[test]
fn beside_code_what_a_retired_pack_held_goes_too() {
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    let bare = store.put(b"a bare manifest").expect("put");
    store.overwrite_ref("refs/heads/graph", &bare).expect("ref");
    co_tenant_gc(&store);
    commit(&store, "refs/heads/graph", "current");
    let stats = co_tenant_gc(&store);
    assert_eq!((stats.unpacked, stats.unexpired), (1, 1));
    pass_time(&repo, 15 * DAY);
    assert_eq!(co_tenant_gc(&store).expired, 1);
    assert!(!loose_path(&repo, &bare.to_hex()).exists());
}

/// Once a run that was killed has deleted the root of a tree, only the list
/// says that the rest is acetone's.
#[test]
fn an_interrupted_deletion_is_finished_by_the_next_run() {
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    let (chunk, dropped) = commit(&store, "refs/heads/graph", "dropped");
    commit(&store, "refs/heads/graph", "current");
    co_tenant_gc(&store);
    let tree = git(&repo, &["rev-parse", &format!("{dropped}^{{tree}}")]);
    pass_time(&repo, 15 * DAY);
    // Killed after deleting the commit and the root, with a chunk set aside.
    std::fs::remove_file(loose_path(&repo, &dropped.to_hex())).expect("remove");
    std::fs::remove_file(loose_path(&repo, tree.trim())).expect("remove");
    let aside = repo.join("objects/acetone-gc");
    std::fs::create_dir(&aside).expect("dir");
    let chunk = chunk.to_hex();
    std::fs::rename(loose_path(&repo, &chunk), aside.join(&chunk)).expect("rename");

    // A run that deletes nothing puts it back.
    let mut options = ConsolidateOptions::default();
    options.expire_unreachable = None;
    store
        .consolidate_scoped(options, &|name| name == "refs/heads/graph")
        .expect("gc");
    assert!(loose_path(&repo, &chunk).exists());
    assert!(!aside.exists());

    co_tenant_gc(&store);
    assert!(loose(&repo).is_empty(), "{:?}", loose(&repo));
}

#[test]
fn leftover_files_go_and_others_stay() {
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    commit(&store, "refs/heads/main", "kept");
    gc(&store);
    let pack = repo.join("objects/pack");
    let keep = std::fs::read_dir(&pack)
        .expect("pack")
        .map(|e| e.expect("entry").path())
        .find(|p| p.extension().is_some_and(|e| e == "keep"))
        .expect("keep");
    let current = keep.file_stem().expect("stem").to_str().expect("utf-8");

    // A pack an earlier version installed but was killed before tracking, and
    // one that someone else keeps.
    let orphan = format!("pack-{}", "ab".repeat(20));
    let foreign = format!("pack-{}", "cd".repeat(20));
    for (stem, extensions) in [
        (&orphan, &["pack", "idx", "keep"][..]),
        (&foreign, &["pack", "idx"]),
    ] {
        for extension in extensions {
            let from = pack.join(format!("{current}.{extension}"));
            std::fs::copy(from, pack.join(format!("{stem}.{extension}"))).expect("copy");
        }
    }
    std::fs::write(pack.join(format!("{foreign}.keep")), "mine\n").expect("write");
    let stale = [
        pack.join(format!("{orphan}.pack.tmp")),
        pack.join(format!("{orphan}.idx.tmp")),
        repo.join("objects/.tmpAb12Cd"),
    ];
    let others = [
        pack.join("notes.pack.tmp"),
        repo.join("objects/.tmpfile"),
        repo.join("objects/.tmpYoung12"),
    ];
    for path in stale.iter().chain(&others) {
        std::fs::write(path, "x").expect("write");
        set_age(path, 15 * DAY);
    }
    let writing = repo.join("objects/.tmpZy98Xw");
    std::fs::write(&writing, "x").expect("write");

    let stats = gc(&store);
    assert_eq!(stats.pruned_packs, 1);
    for extension in ["pack", "idx", "keep"] {
        assert!(!pack.join(format!("{orphan}.{extension}")).exists());
        assert!(pack.join(format!("{foreign}.{extension}")).exists());
        assert!(pack.join(format!("{current}.{extension}")).exists());
    }
    for path in &stale {
        assert!(!path.exists(), "{path:?}");
    }
    for path in others.iter().chain([&writing]) {
        assert!(path.exists(), "{path:?}");
    }
}

/// `gc` deletes with no grace period but one tick, while a writer keeps storing
/// the same objects and pointing a ref at them. Whatever the ref reaches must
/// be there each time.
#[test]
fn a_writer_beside_gc_never_loses_what_it_stored() {
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    commit(&store, "refs/heads/main", "base");
    let done = std::sync::atomic::AtomicBool::new(false);
    // Stops the collector even if an assertion below fails.
    struct Stop<'a>(&'a std::sync::atomic::AtomicBool);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
    let expired = std::thread::scope(|scope| {
        let collector = scope.spawn(|| {
            let store = GitStore::open(&repo).expect("open");
            let mut options = ConsolidateOptions::default();
            // Far longer than one save takes, far shorter than the test.
            options.expire_unreachable = Some(Duration::from_millis(300));
            let mut expired = 0;
            while !done.load(std::sync::atomic::Ordering::Relaxed) {
                expired += store.consolidate(options.clone()).expect("gc").expired;
            }
            expired
        });
        let stop = Stop(&done);
        let writer = GitStore::open(&repo).expect("open");
        let start = std::time::Instant::now();
        let mut round = 0;
        while start.elapsed() < Duration::from_secs(6) {
            // Forty workspaces in turn: each is garbage for most of a second.
            let name = format!("workspace {}", round % 40);
            let chunk = writer.put(name.as_bytes()).expect("put");
            let tree = writer
                .write_workspace_tree(name.as_bytes(), &[chunk])
                .expect("tree");
            writer
                .overwrite_ref("refs/worktree/acetone/workspace", &tree)
                .expect("ref");
            let reader = GitStore::open(&repo).expect("open");
            let manifest = reader.workspace_manifest_hash(&tree).expect("manifest");
            for hash in [chunk, manifest] {
                let got = reader.get(&hash).expect("get").expect("present");
                assert_eq!(&got[..], name.as_bytes(), "round {round}");
            }
            round += 1;
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(stop);
        collector.join().expect("collector")
    });
    assert!(expired > 0, "gc deleted nothing, so the test shows nothing");
    assert!(
        store
            .read_ref("refs/worktree/acetone/workspace")
            .expect("read")
            .is_some()
    );
    git(&repo, &["fsck", "--strict"]);
}
