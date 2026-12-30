//! Check the pack files themselves, for `fsck`.
//!
//! Git finds an object in a pack through the pack's index. When either file is
//! damaged the objects in it look missing or unreadable one by one, and
//! nothing says that one file is the cause. [`GitStore::check_packs`] reads
//! each file whole and names the ones that are not what they were written as.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::error::{StoreError, reason};
use crate::git::GitStore;

/// What is wrong with a file in a pack directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackFaultKind {
    /// The file cannot be read, does not match its own checksum, or does not
    /// belong with the other half of its pair.
    Damaged,
    /// A pack has no index, so git and acetone ignore it. An interrupted `gc`
    /// or fetch leaves one, and then nothing is lost.
    NoIndex,
}

/// One faulty file found by [`GitStore::check_packs`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackFault {
    /// The file.
    pub path: PathBuf,
    /// What kind of fault.
    pub kind: PackFaultKind,
    /// Human-readable detail.
    pub reason: String,
}

/// The end of a file, once the file is known to match its checksum: for a pack
/// its checksum, for an index the pack's checksum and then its own.
struct Trailer(Vec<u8>);

impl GitStore {
    /// Read every pack, pack index and multi-pack index this repository uses,
    /// those it borrows through `alternates` included, and return the faulty
    /// ones.
    ///
    /// Each file is compared with the checksum at its end, and each index with
    /// the pack it was made for. Objects are not decoded. A file another
    /// process deletes meanwhile is not a fault.
    pub fn check_packs(&self) -> Result<Vec<PackFault>, StoreError> {
        let mut stores = vec![self.common_dir().join("objects")];
        stores.extend(
            self.repo()
                .objects
                .store_ref()
                .alternate_db_paths()
                .map_err(|e| StoreError::backend("reading alternates", e))?,
        );
        let mut faults = Vec::new();
        let mut unindexed = Vec::new();
        for objects in stores {
            self.check_pack_dir(&objects.join("pack"), &mut faults, &mut unindexed)?;
        }
        // Git puts the pack in place just before its index, and removes the
        // index just before the pack: look again before saying one is alone.
        if !unindexed.is_empty() {
            std::thread::sleep(Duration::from_millis(200));
        }
        for path in unindexed {
            if path.exists() && !path.with_extension("idx").exists() {
                faults.push(PackFault {
                    path,
                    kind: PackFaultKind::NoIndex,
                    reason: "the pack has no index, so nothing in it can be read".to_owned(),
                });
            }
        }
        Ok(faults)
    }

    fn check_pack_dir(
        &self,
        dir: &Path,
        faults: &mut Vec<PackFault>,
        unindexed: &mut Vec<PathBuf>,
    ) -> Result<(), StoreError> {
        let listing = |e| StoreError::backend("listing packs", e);
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(listing(e)),
        };
        // The extensions present for each stem. `BTreeMap` for a steady order.
        let mut stems: BTreeMap<OsString, BTreeSet<&'static str>> = BTreeMap::new();
        for entry in entries {
            let path = PathBuf::from(entry.map_err(listing)?.file_name());
            let extension = match path.extension().and_then(OsStr::to_str) {
                Some("pack") => "pack",
                Some("idx") => "idx",
                _ if path.as_os_str() == "multi-pack-index" => "",
                _ => continue,
            };
            let stem = path.file_stem().unwrap_or_default().to_owned();
            stems.entry(stem).or_default().insert(extension);
        }

        for (stem, extensions) in stems {
            let path = dir.join(&stem);
            if extensions.contains("") {
                self.checked_trailer(&path, 1, faults);
                continue;
            }
            // Not `with_extension`: that would cut a stem that has a dot in it.
            let file = |extension: &str| {
                let mut name = stem.clone();
                name.push(".");
                name.push(extension);
                dir.join(name)
            };
            let (pack, idx) = (file("pack"), file("idx"));
            let has = |extension| extensions.contains(extension);
            let idx_trailer = has("idx").then(|| self.checked_trailer(&idx, 2, faults));
            let pack_trailer = has("pack").then(|| self.checked_trailer(&pack, 1, faults));
            match (idx_trailer.flatten(), pack_trailer.flatten()) {
                (Some(Trailer(idx_end)), Some(Trailer(pack_end))) => {
                    if !idx_end.starts_with(&pack_end) {
                        faults.push(PackFault {
                            path: idx,
                            kind: PackFaultKind::Damaged,
                            reason: "the index was made for another pack".to_owned(),
                        });
                    }
                }
                _ if !has("idx") => unindexed.push(pack),
                _ if !has("pack") && idx.exists() && !pack.exists() => faults.push(PackFault {
                    path: pack,
                    kind: PackFaultKind::Damaged,
                    reason: "the pack is absent, though its index is there".to_owned(),
                }),
                _ => {}
            }
        }
        Ok(())
    }

    /// Read `path`, whose last `hashes` checksums end with its own, and return
    /// those. `None` if it is faulty, which is recorded, or gone.
    fn checked_trailer(
        &self,
        path: &Path,
        hashes: usize,
        faults: &mut Vec<PackFault>,
    ) -> Option<Trailer> {
        let reason = match self.read_trailer(path, hashes) {
            Ok(Ok(trailer)) => return Some(trailer),
            Ok(Err(reason)) => reason.to_owned(),
            Err(e) if e.kind() == ErrorKind::NotFound => return None,
            Err(e) => format!("the file cannot be read: {e}"),
        };
        faults.push(PackFault {
            path: path.to_owned(),
            kind: PackFaultKind::Damaged,
            reason,
        });
        None
    }

    /// Hash all but the last checksum of `path`, holding one buffer of it at a
    /// time. The inner error says how the file is wrong.
    fn read_trailer(
        &self,
        path: &Path,
        hashes: usize,
    ) -> std::io::Result<Result<Trailer, &'static str>> {
        let hash_len = self.object_hash().len_in_bytes();
        let keep = hash_len * hashes;
        let mut file = File::open(path)?;
        let mut hasher = gix::hash::hasher(self.object_hash());
        // The bytes read and not yet hashed: always the last `keep` of them.
        let mut held: Vec<u8> = Vec::new();
        let mut buffer = vec![0u8; 1 << 20];
        loop {
            let read = match file.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => read,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            held.extend_from_slice(&buffer[..read]);
            let done = held.len().saturating_sub(keep);
            hasher.update(&held[..done]);
            held.drain(..done);
        }
        if held.len() < keep {
            return Ok(Err("the file is too short to be whole"));
        }
        hasher.update(&held[..keep - hash_len]);
        let sum = hasher
            .try_finalize()
            .map_err(|e| std::io::Error::other(reason(&e)))?;
        if sum.as_slice() != &held[keep - hash_len..] {
            return Ok(Err(
                "the file does not match its checksum: it was cut short or changed",
            ));
        }
        Ok(Ok(Trailer(held)))
    }
}
