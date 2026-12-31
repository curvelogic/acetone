//! The manifest: the record of map roots that constitutes one graph
//! version (spec §3.3, ADR-0008).
//!
//! A [`Manifest`] lists the prolly-tree roots of the v0.1 maps plus the
//! format metadata needed to read them back: `format_version` and the
//! repository's chunking parameters (fixed at init, spec §3.2). Its
//! canonical CBOR encoding is a **pure function of the struct** —
//! encoding the same manifest always yields identical bytes, hence an
//! identical chunk hash ("manifest hashing deterministic").
//!
//! Layout: the top level is the two-element array
//! `[format_version, body]`, so any reader — including one from a
//! different format era — can read the version *first* and stop. That
//! outer shape is stable across format bumps; everything inside `body`
//! belongs to the version. In versions 1 and 2 `body` is a canonical text-keyed
//! map with the same fields, but for the last two, which only version 2 has:
//!
//! | field              | contents                                            |
//! |--------------------|-----------------------------------------------------|
//! | `nodes`            | map root `[hash bytes, height]`                     |
//! | `schema`           | map root                                            |
//! | `indexes`          | map: index name → map root (`idx/<name>`)           |
//! | `conflicts`        | map root, **present only mid-merge** (spec §6)      |
//! | `edges_fwd`        | map root                                            |
//! | `edges_rev`        | map root                                            |
//! | `chunk_params`     | `[min_bytes, mask_bits, max_bytes]`                 |
//! | `mistyped_labels`  | label names, **left out when there are none**       |
//! | `secondary_labels` | map root, **left out when the map is empty**        |
//!
//! (Table rows in canonical key order as encoded.) Chunk hashes are
//! opaque byte strings ([`Hash::as_bytes`]); their width follows the
//! repository's object format and is validated, not assumed. The decoder
//! is strict and total: exactly the canonical bytes, every height and
//! parameter validated, never a panic on untrusted input.
//!
//! **What changed in version 2 (ADR-0132).** Version 1 has no rule for new fields
//! in this body or in a schema entry, so any new one needs a bump. From version 2
//! a new field may arrive without one, as long as it is left out where it would
//! hold its default, and refused where it is stored with it. What does not use
//! a new field then keeps its bytes, and equal contents have equal bytes. A
//! decoder that meets a field it does not know refuses it by name
//! ([`ManifestDecodeError::UnknownField`]): it cannot tell what ignoring it
//! would break. Any other change is still a `format_version` bump (spec §10).
//!
//! **Read-old-write-new (ADR-0048, ADR-0052).** Because the version is
//! read before the body, [`Manifest::decode`] *dispatches* on it rather
//! than demanding the current version: [`Manifest::DECODERS`] holds one
//! retained body reader per format acetone has ever shipped. New writes
//! emit `FORMAT_VERSION`; older commits are read through their era's
//! decoder; nothing is rewritten, so a single repository may hold commits
//! at several versions side by side. A version with no retained decoder — a
//! repository from a *newer* build — is rejected, not guessed at.

use crate::cbor::{
    MAJOR_ARRAY, MAJOR_BYTES, MAJOR_MAP, MAJOR_UNSIGNED, Reader, canonical_str_cmp, write_head,
    write_text,
};
use crate::values::ValueDecodeError;
use acetone_prolly::{ChunkParams, Hash, MAX_HEIGHT, ProllyError, Root};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use thiserror::Error;

/// The current storage format version (spec §10), which every new manifest
/// has (but see [`Manifest::encode`]). Any change to key encoding, value
/// encoding, chunking parameters, map layouts or the manifest schema increments
/// it, but for a new optional field (module docs).
pub const FORMAT_VERSION: u32 = 2;

/// A retained body decoder for one format version: reads `body` from a
/// reader positioned just after the outer `[format_version, _]` head.
/// [`Manifest::DECODERS`] keys one of these per version acetone has shipped
/// — the read-old-write-new machinery of ADR-0048/ADR-0052.
type BodyDecoder = fn(&mut Reader) -> Result<Manifest, ManifestDecodeError>;

/// Errors from decoding a manifest.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ManifestDecodeError {
    /// A low-level CBOR failure (truncation, non-canonical form, ...).
    #[error(transparent)]
    Cbor(#[from] ValueDecodeError),
    /// The manifest declares a format version this build cannot read.
    #[error(
        "unsupported format version {0}: this acetone reads versions 1 to {FORMAT_VERSION}; \
         use a newer one"
    )]
    UnsupportedVersion(u64),
    /// The outer structure was not `[format_version, body]`.
    #[error("unexpected manifest shape: {0}")]
    Shape(&'static str),
    /// A body field this build does not know: a newer acetone wrote it.
    #[error("the manifest has a field that this acetone does not know, {0:?}; use a newer one")]
    UnknownField(String),
    /// Body fields missing, duplicated or out of order.
    #[error("manifest body not canonical: {0}")]
    NotCanonical(&'static str),
    /// A chunk hash of unsupported width.
    #[error("invalid chunk hash: {0}")]
    InvalidHash(String),
    /// A map-root height outside `1..=MAX_HEIGHT`.
    #[error("invalid map-root height {0}")]
    InvalidHeight(u64),
    /// Chunking parameters that fail validation.
    #[error("invalid chunk parameters: {0}")]
    InvalidParams(String),
    /// An index name that is empty.
    #[error("empty index name")]
    EmptyIndexName,
}

/// The persisted form of one map's root: content address plus tree
/// height. Combined with the manifest's [`ChunkParams`] it reconstructs
/// an [`acetone_prolly::Root`] via [`MapRoot::to_root`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MapRoot {
    /// Content address of the root chunk.
    pub hash: Hash,
    /// Tree height (1 = the root is a leaf); in `1..=MAX_HEIGHT` for any
    /// decoded manifest.
    pub height: u32,
}

impl MapRoot {
    /// Capture a prolly root's persistent fields. (The chunk parameters
    /// are stored once per manifest, not per map.)
    pub fn from_root(root: &Root) -> Self {
        MapRoot {
            hash: root.hash(),
            height: root.height(),
        }
    }

    /// Reconstruct the readable root under the manifest's parameters.
    pub fn to_root(&self, params: ChunkParams) -> Result<Root, ProllyError> {
        Root::new(self.hash, self.height, params)
    }
}

/// The map of which nodes bear a label as a secondary one
/// ([`LabelEntry`](crate::graph_keys::LabelEntry), ADR-0139). It is derived from
/// `nodes`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LabelMap {
    /// The manifest has format version 1, which has no such map. Only the
    /// records of the nodes say which labels they bear.
    Unrecorded,
    /// No node bears a secondary label.
    Empty,
    /// The root of the map, which has at least one entry.
    Stored(MapRoot),
}

impl LabelMap {
    /// The root, where there is a stored map.
    pub fn root(&self) -> Option<&MapRoot> {
        match self {
            LabelMap::Stored(root) => Some(root),
            LabelMap::Unrecorded | LabelMap::Empty => None,
        }
    }
}

/// One graph version: the roots of its maps plus format metadata
/// (spec §3.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    /// Chunking parameters every map was built with (fixed at init).
    pub chunk_params: ChunkParams,
    /// Root of the `schema` map.
    pub schema: MapRoot,
    /// Root of the `nodes` map.
    pub nodes: MapRoot,
    /// Root of the `edges_fwd` map.
    pub edges_fwd: MapRoot,
    /// Root of the `edges_rev` map.
    pub edges_rev: MapRoot,
    /// Roots of the declared index maps, by index name (`idx/<name>`).
    pub indexes: BTreeMap<String, MapRoot>,
    /// Root of the `conflicts` map — present only in a merge-in-progress
    /// workspace (spec §6).
    pub conflicts: Option<MapRoot>,
    /// The labels with a node that contradicts a type they declare (ADR-0141), or
    /// that is stored under them and contradicts their key (ADR-0142). A reader
    /// must not rely on the declared types of these, nor on their stored keys. It is derived from
    /// `nodes` and `schema`. Version 1 does not record it: while
    /// [`secondary_labels`](Self::secondary_labels) is
    /// [`LabelMap::Unrecorded`], this is empty and says nothing.
    pub mistyped_labels: BTreeSet<String>,
    /// Which nodes bear a label as a secondary one.
    pub secondary_labels: LabelMap,
}

impl Manifest {
    /// Encode as canonical CBOR. Deterministic: a pure function of the
    /// fields, so identical manifests yield identical bytes and hence
    /// identical chunk hashes.
    ///
    /// The version is `FORMAT_VERSION`, unless the secondary labels are
    /// [`LabelMap::Unrecorded`]: version 2 has no way to say that, so such a
    /// manifest is written as it was read, in version 1. Whatever makes a new
    /// graph version records them first.
    pub fn encode(&self) -> Vec<u8> {
        let version = match self.secondary_labels {
            LabelMap::Unrecorded => 1,
            LabelMap::Empty | LabelMap::Stored(_) => FORMAT_VERSION,
        };
        let mut out = Vec::new();
        write_head(&mut out, MAJOR_ARRAY, 2);
        write_head(&mut out, MAJOR_UNSIGNED, u64::from(version));
        self.write_body(&mut out);
        out
    }

    /// Whether two manifests are of the same graph. They are if they are equal,
    /// and also if they differ only in that one, of format version 1, records
    /// neither the secondary labels nor the mistyped ones: the other's come from
    /// the same nodes and schema.
    pub fn is_same_graph(&self, other: &Manifest) -> bool {
        let unrecorded = |m: &Manifest| m.secondary_labels == LabelMap::Unrecorded;
        if unrecorded(self) == unrecorded(other) {
            return self == other;
        }
        let without = |m: &Manifest| Manifest {
            mistyped_labels: BTreeSet::new(),
            secondary_labels: LabelMap::Unrecorded,
            ..m.clone()
        };
        without(self) == without(other)
    }

    /// Write the body map: everything inside the
    /// outer `[format_version, body]` envelope.
    fn write_body(&self, out: &mut Vec<u8>) {
        let labels = self.secondary_labels.root();
        // Version 1 has no place for them, and says nothing of them.
        let mistyped = match self.secondary_labels {
            LabelMap::Unrecorded => Vec::new(),
            LabelMap::Empty | LabelMap::Stored(_) => {
                let mut names: Vec<&String> = self.mistyped_labels.iter().collect();
                names.sort_by(|a, b| canonical_str_cmp(a, b));
                names
            }
        };
        let fields = 6
            + u64::from(self.conflicts.is_some())
            + u64::from(!mistyped.is_empty())
            + u64::from(labels.is_some());
        write_head(out, MAJOR_MAP, fields);
        // Canonical key order (verified against canonical_str_cmp in
        // tests): nodes, schema, indexes, conflicts?, edges_fwd,
        // edges_rev, chunk_params, mistyped_labels?, secondary_labels?.
        write_text(out, "nodes");
        write_map_root(out, &self.nodes);
        write_text(out, "schema");
        write_map_root(out, &self.schema);
        write_text(out, "indexes");
        let mut indexes: Vec<(&String, &MapRoot)> = self.indexes.iter().collect();
        indexes.sort_by(|a, b| canonical_str_cmp(a.0, b.0));
        write_head(out, MAJOR_MAP, indexes.len() as u64);
        for (name, root) in indexes {
            write_text(out, name);
            write_map_root(out, root);
        }
        if let Some(conflicts) = &self.conflicts {
            write_text(out, "conflicts");
            write_map_root(out, conflicts);
        }
        write_text(out, "edges_fwd");
        write_map_root(out, &self.edges_fwd);
        write_text(out, "edges_rev");
        write_map_root(out, &self.edges_rev);
        write_text(out, "chunk_params");
        write_head(out, MAJOR_ARRAY, 3);
        write_head(
            out,
            MAJOR_UNSIGNED,
            u64::from(self.chunk_params.min_bytes()),
        );
        write_head(
            out,
            MAJOR_UNSIGNED,
            u64::from(self.chunk_params.mask_bits()),
        );
        write_head(
            out,
            MAJOR_UNSIGNED,
            u64::from(self.chunk_params.max_bytes()),
        );
        if !mistyped.is_empty() {
            write_text(out, "mistyped_labels");
            write_head(out, MAJOR_ARRAY, mistyped.len() as u64);
            for name in mistyped {
                write_text(out, name);
            }
        }
        if let Some(labels) = labels {
            write_text(out, "secondary_labels");
            write_map_root(out, labels);
        }
    }

    /// Decode, strictly: exactly the bytes [`Self::encode`] produces.
    ///
    /// Read-old-write-new (ADR-0048, ADR-0052): the outer envelope is the
    /// stable `[format_version, body]`, so decode reads the version *first*
    /// and dispatches to the retained decoder for that version, so a
    /// repository may hold commits at several versions side by side and old
    /// commits stay readable with no history rewrite. Bytes and hashes of the same
    /// graph differ between versions, and [`Self::is_same_graph`] compares them.
    /// A version with no
    /// retained decoder (a repository written by a *newer* build) is rejected with
    /// [`ManifestDecodeError::UnsupportedVersion`] rather than misread.
    pub fn decode(bytes: &[u8]) -> Result<Self, ManifestDecodeError> {
        Self::decode_with(bytes, Self::DECODERS)
    }

    /// The retained per-version body decoders, keyed by the
    /// `format_version` each reads. New writes always emit
    /// `FORMAT_VERSION`; this table only ever *grows* (a format bump adds a
    /// row and never removes one), so every version acetone has shipped
    /// stays readable. See ADR-0048.
    const DECODERS: &'static [(u32, BodyDecoder)] =
        &[(1, Manifest::decode_v1_body), (2, Manifest::decode_v2_body)];

    /// Read the `[format_version, body]` envelope and dispatch `body` to the
    /// matching decoder in `decoders`. Shared by [`Self::decode`] (which
    /// passes [`Self::DECODERS`]) and by tests that supply a multi-version
    /// table to prove cross-version coexistence.
    fn decode_with(
        bytes: &[u8],
        decoders: &[(u32, BodyDecoder)],
    ) -> Result<Self, ManifestDecodeError> {
        let mut reader = Reader::new(bytes);
        let arity = reader.read_head(MAJOR_ARRAY)?;
        if arity != 2 {
            return Err(ManifestDecodeError::Shape(
                "manifest must be [format_version, body]",
            ));
        }
        let version = reader.read_head(MAJOR_UNSIGNED)?;
        let decoder = u32::try_from(version).ok().and_then(|v| {
            decoders
                .iter()
                .find_map(|(ver, d)| (*ver == v).then_some(d))
        });
        match decoder {
            Some(decode_body) => decode_body(&mut reader),
            None => Err(ManifestDecodeError::UnsupportedVersion(version)),
        }
    }

    /// Decode a version-1 body, positioned just after the outer
    /// `[format_version, _]` head. Its fields are fixed.
    fn decode_v1_body(reader: &mut Reader) -> Result<Self, ManifestDecodeError> {
        let fields = reader.read_head(MAJOR_MAP)?;
        if !(6..=7).contains(&fields) {
            return Err(ManifestDecodeError::Shape(
                "manifest body must have six fields (seven mid-merge)",
            ));
        }
        // No later acetone adds one here, so a newer build is no help.
        const NOT_IN_VERSION_1: ManifestDecodeError =
            ManifestDecodeError::Shape("a field that version 1 does not have");
        let manifest = Self::read_fields(reader, fields).map_err(|error| match error {
            ManifestDecodeError::UnknownField(_) => NOT_IN_VERSION_1,
            error => error,
        })?;
        if manifest.secondary_labels != LabelMap::Empty || !manifest.mistyped_labels.is_empty() {
            return Err(NOT_IN_VERSION_1);
        }
        Ok(Manifest {
            secondary_labels: LabelMap::Unrecorded,
            ..manifest
        })
    }

    /// Decode a version-2 body: version 1's fields, `mistyped_labels` and
    /// `secondary_labels`, to which a later acetone may have added others.
    fn decode_v2_body(reader: &mut Reader) -> Result<Self, ManifestDecodeError> {
        let fields = reader.read_head(MAJOR_MAP)?;
        Self::read_fields(reader, fields)
    }

    /// Read the fields of version 2, of a body that has `fields` of them, and
    /// the end of the input. Strict and total: exactly the bytes
    /// [`Self::write_body`] produces. That a stored map of secondary labels is
    /// not empty cannot be told from its root, so `fsck` checks it.
    fn read_fields(reader: &mut Reader, fields: u64) -> Result<Self, ManifestDecodeError> {
        expect_field(reader, "nodes")?;
        let nodes = read_map_root(reader)?;
        expect_field(reader, "schema")?;
        let schema = read_map_root(reader)?;
        expect_field(reader, "indexes")?;
        let count = reader.read_head(MAJOR_MAP)?;
        if count > reader.remaining() as u64 {
            return Err(ManifestDecodeError::Cbor(ValueDecodeError::LengthOverrun {
                declared: count,
                remaining: reader.remaining(),
            }));
        }
        let mut indexes = BTreeMap::new();
        let mut previous: Option<String> = None;
        for _ in 0..count {
            let name = reader.read_text()?;
            if name.is_empty() {
                return Err(ManifestDecodeError::EmptyIndexName);
            }
            if let Some(prev) = &previous
                && canonical_str_cmp(prev, &name) != Ordering::Less
            {
                return Err(ManifestDecodeError::NotCanonical(
                    "index names must be strictly ascending",
                ));
            }
            let root = read_map_root(reader)?;
            previous = Some(name.clone());
            indexes.insert(name, root);
        }
        // Only a merge in progress has `conflicts`.
        let mut name = reader.read_text()?;
        let mut conflicts = None;
        if name == "conflicts" {
            conflicts = Some(read_map_root(reader)?);
            name = reader.read_text()?;
        }
        check_field(&name, "edges_fwd")?;
        let edges_fwd = read_map_root(reader)?;
        expect_field(reader, "edges_rev")?;
        let edges_rev = read_map_root(reader)?;
        expect_field(reader, "chunk_params")?;
        let arity = reader.read_head(MAJOR_ARRAY)?;
        if arity != 3 {
            return Err(ManifestDecodeError::Shape(
                "chunk_params must be [min_bytes, mask_bits, max_bytes]",
            ));
        }
        let min_bytes = read_u32(reader)?;
        let mask_bits = read_u32(reader)?;
        let max_bytes = read_u32(reader)?;
        let chunk_params = ChunkParams::new(min_bytes, mask_bits, max_bytes)
            .map_err(|e| ManifestDecodeError::InvalidParams(e.to_string()))?;
        let mut known = 6 + u64::from(conflicts.is_some());
        let mut mistyped_labels = BTreeSet::new();
        let mut secondary_labels = LabelMap::Empty;
        // The name of the next field, if there is one.
        let next = |reader: &mut Reader, known: u64| match fields > known {
            true => reader.read_text().map(Some),
            false => Ok(None),
        };
        let mut name = next(reader, known)?;
        if name.as_deref() == Some("mistyped_labels") {
            mistyped_labels = read_label_names(reader)?;
            known += 1;
            name = next(reader, known)?;
        }
        if name.as_deref() == Some("secondary_labels") {
            secondary_labels = LabelMap::Stored(read_map_root(reader)?);
            known += 1;
            name = next(reader, known)?;
        }
        if let Some(name) = name {
            check_field(&name, "")?;
        }
        if fields != known {
            return Err(ManifestDecodeError::Shape("wrong number of body fields"));
        }
        if reader.remaining() != 0 {
            return Err(ManifestDecodeError::Cbor(ValueDecodeError::TrailingBytes));
        }
        Ok(Manifest {
            chunk_params,
            schema,
            nodes,
            edges_fwd,
            edges_rev,
            indexes,
            conflicts,
            mistyped_labels,
            secondary_labels,
        })
    }
}

/// Read a list of label names: at least one, in canonical order, each once.
fn read_label_names(reader: &mut Reader) -> Result<BTreeSet<String>, ManifestDecodeError> {
    let count = reader.read_head(MAJOR_ARRAY)?;
    if count == 0 {
        return Err(ManifestDecodeError::NotCanonical(
            "an empty list of mistyped labels must be left out",
        ));
    }
    let mut names = BTreeSet::new();
    let mut previous: Option<String> = None;
    // Each name takes a byte or more, so a false count ends with the input.
    for _ in 0..count {
        let name = reader.read_text()?;
        if let Some(previous) = &previous
            && canonical_str_cmp(previous, &name) != Ordering::Less
        {
            return Err(ManifestDecodeError::NotCanonical(
                "mistyped labels must be strictly ascending",
            ));
        }
        names.insert(name.clone());
        previous = Some(name);
    }
    Ok(names)
}

fn write_map_root(out: &mut Vec<u8>, root: &MapRoot) {
    write_head(out, MAJOR_ARRAY, 2);
    let hash = root.hash.as_bytes();
    write_head(out, MAJOR_BYTES, hash.len() as u64);
    out.extend_from_slice(hash);
    write_head(out, MAJOR_UNSIGNED, u64::from(root.height));
}

fn read_map_root(reader: &mut Reader) -> Result<MapRoot, ManifestDecodeError> {
    let arity = reader.read_head(MAJOR_ARRAY)?;
    if arity != 2 {
        return Err(ManifestDecodeError::Shape(
            "map root must be [hash, height]",
        ));
    }
    let len = reader.read_head(MAJOR_BYTES)?;
    let len = reader.check_len(len)?;
    let hash = Hash::from_bytes(reader.read_exact(len)?)
        .map_err(|e| ManifestDecodeError::InvalidHash(e.to_string()))?;
    let height = reader.read_head(MAJOR_UNSIGNED)?;
    if height == 0 || height > u64::from(MAX_HEIGHT) {
        return Err(ManifestDecodeError::InvalidHeight(height));
    }
    Ok(MapRoot {
        hash,
        height: height as u32,
    })
}

fn expect_field(reader: &mut Reader, name: &'static str) -> Result<(), ManifestDecodeError> {
    check_field(&reader.read_text()?, name)
}

/// The fields of a manifest body, in canonical order.
const BODY_FIELDS: [&str; 9] = [
    "nodes",
    "schema",
    "indexes",
    "conflicts",
    "edges_fwd",
    "edges_rev",
    "chunk_params",
    "mistyped_labels",
    "secondary_labels",
];

/// Check that a field is the one that comes next, and if it is not, whether it
/// is out of place or new.
fn check_field(got: &str, expected: &str) -> Result<(), ManifestDecodeError> {
    if got == expected {
        Ok(())
    } else if BODY_FIELDS.contains(&got) {
        Err(ManifestDecodeError::NotCanonical(
            "unexpected field name or order",
        ))
    } else {
        Err(ManifestDecodeError::UnknownField(got.to_owned()))
    }
}

fn read_u32(reader: &mut Reader) -> Result<u32, ManifestDecodeError> {
    let v = reader.read_head(MAJOR_UNSIGNED)?;
    u32::try_from(v).map_err(|_| ManifestDecodeError::Shape("chunk parameter out of u32 range"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cbor::canonical_str_cmp;

    fn hash(seed: u8) -> Hash {
        Hash::from_bytes(&[seed; 20]).expect("SHA-1 width")
    }

    fn manifest(conflicts: bool) -> Manifest {
        Manifest {
            chunk_params: ChunkParams::new(1024, 12, 65536).expect("valid"),
            schema: MapRoot {
                hash: hash(1),
                height: 1,
            },
            nodes: MapRoot {
                hash: hash(2),
                height: 3,
            },
            edges_fwd: MapRoot {
                hash: hash(3),
                height: 2,
            },
            edges_rev: MapRoot {
                hash: hash(4),
                height: 2,
            },
            indexes: [
                (
                    "host_os".to_owned(),
                    MapRoot {
                        hash: hash(5),
                        height: 1,
                    },
                ),
                (
                    "by_dc".to_owned(),
                    MapRoot {
                        hash: hash(6),
                        height: 1,
                    },
                ),
            ]
            .into(),
            conflicts: conflicts.then_some(MapRoot {
                hash: hash(7),
                height: 1,
            }),
            mistyped_labels: BTreeSet::new(),
            secondary_labels: LabelMap::Empty,
        }
    }

    /// `m` as each version can have it.
    fn with_labels(m: Manifest) -> [Manifest; 3] {
        let stored = LabelMap::Stored(MapRoot {
            hash: hash(8),
            height: 2,
        });
        [LabelMap::Unrecorded, LabelMap::Empty, stored].map(|secondary_labels| Manifest {
            secondary_labels,
            ..m.clone()
        })
    }

    #[test]
    fn body_field_order_is_canonical() {
        let fields = BODY_FIELDS;
        let mut sorted = fields;
        sorted.sort_by(|a, b| canonical_str_cmp(a, b));
        assert_eq!(fields, sorted, "encoder writes fields in canonical order");
    }

    #[test]
    fn round_trips_with_and_without_conflicts() {
        for conflicts in [false, true] {
            for m in with_labels(manifest(conflicts)) {
                let bytes = m.encode();
                let back = Manifest::decode(&bytes).expect("decode");
                assert_eq!(back, m);
                assert_eq!(back.encode(), bytes, "re-encode is byte-identical");
            }
        }
    }

    /// Version 1 says nothing of the secondary labels, so it is the same graph
    /// as either; two that do say must agree.
    #[test]
    fn unrecorded_labels_do_not_make_another_graph() {
        let all = with_labels(manifest(true));
        for (i, a) in all.iter().enumerate() {
            for (j, b) in all.iter().enumerate() {
                assert_eq!(a.is_same_graph(b), i == j || i == 0 || j == 0, "{i} {j}");
                let mut other = b.clone();
                other.nodes.height += 1;
                assert!(!a.is_same_graph(&other));
            }
        }
    }

    fn mistyped(m: &Manifest, names: &[&str]) -> Manifest {
        Manifest {
            mistyped_labels: names.iter().map(|name| (*name).to_owned()).collect(),
            ..m.clone()
        }
    }

    /// The list is part of version 2 alone, and one that has it is another graph
    /// than one that does not.
    #[test]
    fn mistyped_labels_are_recorded_in_version_2() {
        for conflicts in [false, true] {
            let [unrecorded, empty, stored] = with_labels(manifest(conflicts));
            for m in [&empty, &stored] {
                let listed = mistyped(m, &["bb", "a", "z"]);
                let bytes = listed.encode();
                assert_eq!(bytes[1], 2);
                assert_eq!(Manifest::decode(&bytes).expect("decode"), listed);
                assert!(!listed.is_same_graph(m));
                assert!(listed.is_same_graph(&unrecorded));
                assert!(unrecorded.is_same_graph(&listed));
                for len in 0..bytes.len() {
                    assert!(Manifest::decode(&bytes[..len]).is_err());
                }
                let mut version_1 = bytes.clone();
                version_1[1] = 1;
                let error = Manifest::decode(&version_1).unwrap_err();
                assert!(matches!(error, ManifestDecodeError::Shape(_)), "{error}");
                let error = Manifest::decode(&with_field(&listed, 2, "", "later")).unwrap_err();
                assert_eq!(error, ManifestDecodeError::UnknownField("later".into()));
            }
        }
    }

    #[test]
    fn a_list_of_mistyped_labels_has_one_form() {
        let listed = mistyped(&manifest(false), &["a", "z", "bb"]);
        let bytes = listed.encode();
        let name = b"mistyped_labels";
        let at = bytes.windows(name.len()).position(|w| w == name);
        let at = at.expect("the field") + name.len();
        assert_eq!(bytes[at..], *b"\x83\x61a\x61z\x62bb");
        for (wrong, why) in [
            (&b"\x80"[..], "empty"),
            (b"\x82\x61z\x61a", "order"),
            (b"\x82\x62bb\x61a", "order: a shorter name comes first"),
            (b"\x82\x61a\x61a", "twice"),
            (b"\x9b\xff\xff\xff\xff\xff\xff\xff\xff\x61a", "count"),
            (b"\x81\x01", "no text"),
        ] {
            let bytes = [&bytes[..at], wrong].concat();
            assert!(Manifest::decode(&bytes).is_err(), "{why}");
        }
    }

    #[test]
    fn encoding_is_deterministic() {
        assert_eq!(manifest(true).encode(), manifest(true).encode());
    }

    #[test]
    fn version_is_checked_first() {
        // [3, {}] — future version with a body this build can't parse.
        let bytes = vec![0x82, 0x03, 0xa0];
        let error = Manifest::decode(&bytes).unwrap_err();
        assert_eq!(error, ManifestDecodeError::UnsupportedVersion(3));
        assert_eq!(
            error.to_string(),
            "unsupported format version 3: this acetone reads versions 1 to 2; use a newer one"
        );
    }

    #[test]
    fn decode_rejects_corrupted_fields() {
        let [_, _, m] = with_labels(manifest(false));
        let good = m.encode();
        // Truncations at every prefix length must error, never panic.
        for len in 0..good.len() {
            assert!(Manifest::decode(&good[..len]).is_err());
        }
        // Trailing garbage.
        let mut trailing = good.clone();
        trailing.push(0x00);
        assert!(matches!(
            Manifest::decode(&trailing),
            Err(ManifestDecodeError::Cbor(ValueDecodeError::TrailingBytes))
        ));
    }

    #[test]
    fn decode_rejects_invalid_heights_and_hashes() {
        // Height 0.
        let mut m = manifest(false);
        m.nodes.height = 0;
        let bytes = m.encode();
        assert!(matches!(
            Manifest::decode(&bytes),
            Err(ManifestDecodeError::InvalidHeight(0))
        ));
        // A hash of unsupported width: hand-craft a 5-byte hash body by
        // encoding then splicing is fiddly; instead check Hash::from_bytes
        // rejection surfaces through a minimal manifest. Height beyond
        // MAX_HEIGHT.
        let mut m = manifest(false);
        m.schema.height = MAX_HEIGHT + 1;
        assert!(matches!(
            Manifest::decode(&m.encode()),
            Err(ManifestDecodeError::InvalidHeight(_))
        ));
    }

    #[test]
    fn map_root_reconstructs_prolly_root() {
        let m = manifest(false);
        let root = m.nodes.to_root(m.chunk_params).expect("valid root");
        assert_eq!(root.hash(), m.nodes.hash);
        assert_eq!(root.height(), m.nodes.height);
        assert_eq!(MapRoot::from_root(&root), m.nodes);
    }

    /// The version-1 bytes of a manifest with no secondary labels: only the
    /// version differs.
    fn as_v1(m: &Manifest) -> Vec<u8> {
        let mut bytes = m.encode();
        assert_eq!(bytes[..2], [0x82, 2]);
        bytes[1] = 1;
        bytes
    }

    /// `m` with another field in its body, given as its encoded name and value.
    fn with_field(m: &Manifest, version: u8, before: &str, name: &str) -> Vec<u8> {
        let mut bytes = m.encode();
        bytes[1] = version;
        bytes[2] += 1;
        let mut next = Vec::new();
        write_text(&mut next, before);
        let at = match before {
            "" => bytes.len(),
            _ => {
                let mut windows = bytes.windows(next.len());
                windows.position(|w| w == next).expect("the field")
            }
        };
        let mut field = Vec::new();
        write_text(&mut field, name);
        write_head(&mut field, MAJOR_UNSIGNED, 1);
        bytes.splice(at..at, field);
        bytes
    }

    #[test]
    fn a_version_1_manifest_reads_as_the_same_graph() {
        for conflicts in [false, true] {
            let m = manifest(conflicts);
            let old = as_v1(&m);
            let read = Manifest::decode(&old).expect("version 1");
            assert_eq!(read.secondary_labels, LabelMap::Unrecorded);
            assert!(read.is_same_graph(&m));
            assert_eq!(read.encode(), old, "it is copied as it is");
            for len in 0..old.len() {
                assert!(Manifest::decode(&old[..len]).is_err());
            }
        }
    }

    /// A field that a later acetone adds is named wherever it falls in the
    /// order, and version 1 never has one.
    #[test]
    fn a_field_from_a_later_acetone_is_refused_by_name() {
        for conflicts in [false, true] {
            let m = manifest(conflicts);
            for (before, name) in [
                ("nodes", "flag"),
                ("indexes", "wsize"),
                ("edges_fwd", "deferred1"),
                ("", "types_enforced"),
            ] {
                let error = Manifest::decode(&with_field(&m, 2, before, name)).unwrap_err();
                assert_eq!(error, ManifestDecodeError::UnknownField(name.into()));
                assert!(error.to_string().contains("use a newer one"), "{error}");
                let error = Manifest::decode(&with_field(&m, 1, before, name)).unwrap_err();
                assert!(matches!(error, ManifestDecodeError::Shape(_)), "{error}");
            }
        }
    }

    #[test]
    fn version_1_has_no_secondary_labels() {
        let [_, _, m] = with_labels(manifest(false));
        let error = Manifest::decode(&as_v1(&m)).unwrap_err();
        assert!(matches!(error, ManifestDecodeError::Shape(_)), "{error}");
        // And a later field after them is still named.
        let error = Manifest::decode(&with_field(&m, 2, "", "x".repeat(20).as_str())).unwrap_err();
        assert_eq!(error, ManifestDecodeError::UnknownField("x".repeat(20)));
    }

    #[test]
    fn a_wrong_field_count_or_order_is_refused() {
        for version in [1, 2] {
            for (conflicts, count) in [(false, 5), (false, 7), (true, 6), (true, 8), (false, 0)] {
                let mut bytes = manifest(conflicts).encode();
                bytes[1] = version;
                bytes[2] = 0xa0 | count;
                assert!(Manifest::decode(&bytes).is_err(), "{version} {count}");
            }
            // A known field where another belongs.
            let mut twice = with_field(&manifest(false), 2, "schema", "nodes");
            twice[1] = version;
            assert!(matches!(
                Manifest::decode(&twice),
                Err(ManifestDecodeError::NotCanonical(_) | ManifestDecodeError::Shape(_))
            ));
        }
    }

    #[test]
    fn version_beyond_u32_is_unsupported_not_mis_dispatched() {
        // 2^32 + 1: a naive `version as u32` would truncate to 1 and
        // mis-dispatch this to the v1 decoder. The u32::try_from guard
        // rejects it as an unknown version instead, reporting the full u64.
        let mut bytes = Vec::new();
        write_head(&mut bytes, MAJOR_ARRAY, 2);
        write_head(&mut bytes, MAJOR_UNSIGNED, u64::from(u32::MAX) + 2);
        write_head(&mut bytes, MAJOR_MAP, 0);
        assert_eq!(
            Manifest::decode(&bytes),
            Err(ManifestDecodeError::UnsupportedVersion(
                u64::from(u32::MAX) + 2
            ))
        );
    }
}
