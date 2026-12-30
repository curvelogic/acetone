//! `GitStore::check_packs`: a damaged pack file is named, whatever the damage,
//! and a sound directory gives nothing.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use acetone_store::{ChunkStore, GitStore, PackFault, PackFaultKind};
use common::{git, new_store, repo_path};

/// A repository with two packs of different chunks, made by git.
fn two_packs() -> (tempfile::TempDir, PathBuf, Vec<String>) {
    let (dir, store) = new_store();
    let repo = repo_path(&dir);
    let mut stems = Vec::new();
    for body in ["first", "second"] {
        let hash = store.put(body.as_bytes()).expect("put");
        git(
            &repo,
            &["update-ref", &format!("refs/keep/{body}"), &hash.to_hex()],
        );
        git(&repo, &["repack", "-d", "-q"]);
        for path in pack_files(&repo, "idx") {
            let stem = path.file_stem().unwrap().to_str().unwrap().to_owned();
            if !stems.contains(&stem) {
                stems.push(stem);
            }
        }
    }
    assert_eq!(stems.len(), 2);
    (dir, repo, stems)
}

fn pack_dir(repo: &Path) -> PathBuf {
    repo.join("objects/pack")
}

fn pack_files(repo: &Path, extension: &str) -> Vec<PathBuf> {
    fs::read_dir(pack_dir(repo))
        .expect("pack dir")
        .map(|e| e.expect("entry").path())
        .filter(|p| p.extension().is_some_and(|e| e == extension))
        .collect()
}

fn faults(repo: &Path) -> Vec<PackFault> {
    GitStore::open(repo)
        .expect("open")
        .check_packs()
        .expect("check")
}

/// Replace a file git made read-only.
fn replace(path: &Path, bytes: &[u8]) {
    fs::remove_file(path).expect("remove");
    fs::write(path, bytes).expect("write");
}

#[test]
fn sound_packs_and_other_files_give_no_fault() {
    let (_dir, repo, _) = two_packs();
    git(&repo, &["multi-pack-index", "write"]);
    fs::write(pack_dir(&repo).join("tmp_pack_x1"), b"half").expect("write");
    fs::write(pack_dir(&repo).join("x.pack.tmp"), b"half").expect("write");
    assert_eq!(faults(&repo), []);
}

#[test]
fn a_store_without_a_pack_directory_gives_no_fault() {
    let (dir, _store) = new_store();
    let repo = repo_path(&dir);
    fs::remove_dir_all(pack_dir(&repo)).expect("remove");
    assert_eq!(faults(&repo), []);
}

#[test]
fn each_kind_of_damage_names_the_one_file() {
    type Damage = fn(Vec<u8>) -> Vec<u8>;
    let damages: [(&str, Damage); 4] = [
        ("cut short", |b| b[..b.len() - 7].to_vec()),
        ("cut to nothing", |_| Vec::new()),
        ("one byte changed", |mut b| {
            let at = b.len() / 2;
            b[at] ^= 1;
            b
        }),
        ("the last byte changed", |mut b| {
            *b.last_mut().unwrap() ^= 1;
            b
        }),
    ];
    for file in ["idx", "pack", "multi-pack-index"] {
        for (what, damage) in damages {
            let (_dir, repo, stems) = two_packs();
            git(&repo, &["multi-pack-index", "write"]);
            let path = match file {
                "multi-pack-index" => pack_dir(&repo).join(file),
                extension => pack_dir(&repo).join(format!("{}.{extension}", stems[0])),
            };
            replace(&path, &damage(fs::read(&path).expect("read")));
            let found = faults(&repo);
            assert_eq!(found.len(), 1, "{file} {what}: {found:?}");
            assert_eq!(found[0].path, path, "{file} {what}");
            assert_eq!(found[0].kind, PackFaultKind::Damaged, "{file} {what}");
        }
    }
}

#[test]
fn an_index_made_for_another_pack_is_named() {
    let (_dir, repo, stems) = two_packs();
    let index = |i: usize| pack_dir(&repo).join(format!("{}.idx", stems[i]));
    let other = fs::read(index(1)).expect("read");
    replace(&index(0), &other);
    let found = faults(&repo);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].path, index(0));
    assert!(found[0].reason.contains("another pack"), "{found:?}");
}

#[test]
fn a_pack_or_index_without_its_other_half_is_named() {
    let (_dir, repo, stems) = two_packs();
    let file = |i: usize, extension| pack_dir(&repo).join(format!("{}.{extension}", stems[i]));
    fs::remove_file(file(0, "pack")).expect("remove");
    fs::remove_file(file(1, "idx")).expect("remove");
    let mut found = faults(&repo);
    found.sort_by_key(|f| f.kind == PackFaultKind::NoIndex);
    let kinds: Vec<_> = found.iter().map(|f| (f.path.clone(), f.kind)).collect();
    assert_eq!(
        kinds,
        [
            (file(0, "pack"), PackFaultKind::Damaged),
            (file(1, "pack"), PackFaultKind::NoIndex),
        ]
    );
}

#[test]
fn a_damaged_pack_in_a_borrowed_store_is_named() {
    let (_dir, lender, stems) = two_packs();
    let (dir, _store) = new_store();
    let borrower = repo_path(&dir);
    let line = format!("{}\n", lender.join("objects").display());
    fs::write(borrower.join("objects/info/alternates"), line).expect("alternates");
    let path = pack_dir(&lender).join(format!("{}.idx", stems[0]));
    replace(&path, b"short");
    let found = faults(&borrower);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(
        found[0].path.canonicalize().expect("path"),
        path.canonicalize().expect("path")
    );
}

/// What the recovery runbook says to do about a damaged index.
#[test]
fn git_rebuilds_a_damaged_index_from_its_pack() {
    let (_dir, repo, stems) = two_packs();
    let index = pack_dir(&repo).join(format!("{}.idx", stems[0]));
    replace(&index, b"short");
    assert_eq!(faults(&repo).len(), 1);
    fs::remove_file(&index).expect("remove");
    let pack = index.with_extension("pack");
    git(&repo, &["index-pack", pack.to_str().unwrap()]);
    assert_eq!(faults(&repo), []);
}
