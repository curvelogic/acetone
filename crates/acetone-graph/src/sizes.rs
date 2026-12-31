//! The size limits on what is stored (ADR-0137).
//!
//! A chunk holds two entries whatever their size, and a store refuses one that
//! is too big. So an entry has a size limit of its own, kept where entries are
//! made: by a save, by a merge that puts two records together, and by an index.
//! What a graph already holds is under no limit, and neither is anything that
//! only copies it, such as `migrate` or `reindex`.

use acetone_model::display::{format_label, format_node_key};
use acetone_model::graph_keys::{EdgeKey, IndexEntry, NodeKey};
use acetone_model::keys::encode_key;
use acetone_model::manifest::Manifest;
use acetone_model::records::{EdgeRecord, NodeRecord};
use acetone_model::schema::{IndexDef, LabelDef, RelTypeDef, SchemaEntry};
use acetone_model::values::encode_value;
use acetone_model::{MAX_ENTRY_KEY_BYTES, MAX_ENTRY_VALUE_BYTES, Value};
use acetone_store::ChunkStore;

use crate::constraints::Definitions;
use crate::error::GraphError;
use crate::index::LabelKeys;
use crate::merge::ConflictMap;

/// The most characters of a key that a refusal shows.
const SHOWN_CHARS: usize = 80;

/// What would have been stored over the size limit.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum LargeEntry {
    /// A node's key.
    NodeKey(NodeKey),
    /// A node's labels and properties.
    Node(NodeKey),
    /// A relationship's key, which holds the keys of both its nodes.
    RelationshipKey(EdgeKey),
    /// A relationship's properties.
    Relationship(EdgeKey),
    /// A node's entry in an index, which holds the values indexed and the
    /// node's key.
    IndexEntry {
        /// The index.
        index: String,
        /// The node.
        node: NodeKey,
    },
    /// A node's entry in the list of the nodes that bear a secondary label,
    /// which holds the label and the node's key.
    SecondaryLabel {
        /// The label.
        label: String,
        /// The node.
        node: NodeKey,
    },
    /// The name of a label, relationship type or index.
    DeclaredName(String),
    /// The declaration of a label, relationship type or index of this name.
    Declaration(String),
}

/// An entry over the size limit for its key or its value (ADR-0137).
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct TooLarge {
    /// What it is.
    pub entry: LargeEntry,
    /// The property that takes the most of it. `None` if none does: a label or
    /// a type can be the largest part, and a node's key has only values where
    /// its label is not declared.
    pub property: Option<String>,
    /// Its size as stored, in bytes.
    pub size: usize,
    /// The most it may have.
    pub limit: usize,
}

impl From<TooLarge> for GraphError {
    fn from(refusal: TooLarge) -> Self {
        GraphError::TooLarge(Box::new(refusal))
    }
}

/// `text`, cut short if it is long.
fn shown(text: String) -> String {
    match text.char_indices().nth(SHOWN_CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
    }
}

impl std::fmt::Display for TooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let node = |key: &NodeKey| format!("node {}", shown(format_node_key(key)));
        let edge = |key: &EdgeKey| {
            format!(
                "relationship {} from {} to {}",
                shown(format_label(key.rtype())),
                node(key.src()),
                node(key.dst())
            )
        };
        let (what, holds) = match &self.entry {
            LargeEntry::NodeKey(key) => (format!("the key of {}", node(key)), ""),
            LargeEntry::Node(key) => (node(key), "its labels and properties together take "),
            LargeEntry::RelationshipKey(key) => (
                format!("the key of {}", edge(key)),
                "with the keys of both nodes it takes ",
            ),
            LargeEntry::Relationship(key) => (edge(key), "its properties together take "),
            LargeEntry::IndexEntry { index, node: key } => (
                format!(
                    "the entry of {} in index {}",
                    node(key),
                    shown(format_label(index))
                ),
                "with the node's key it takes ",
            ),
            LargeEntry::SecondaryLabel { label, node: key } => (
                format!(
                    "secondary label {} of {}",
                    shown(format_label(label)),
                    node(key)
                ),
                "with the node's key it takes ",
            ),
            LargeEntry::DeclaredName(name) => {
                (format!("the name {}", shown(format_label(name))), "")
            }
            LargeEntry::Declaration(name) => (
                format!("the declaration of {}", shown(format_label(name))),
                "",
            ),
        };
        write!(
            f,
            "{what} is too large to store: {holds}{} bytes, and the limit is {} ({} MiB)",
            self.size,
            self.limit,
            self.limit / (1024 * 1024)
        )?;
        match &self.property {
            Some(property) => write!(
                f,
                ". The largest part is property {}",
                shown(format_label(property))
            ),
            None => Ok(()),
        }
    }
}

/// Whether either part of an entry is over its limit.
pub(crate) fn is_large(key: &[u8], value: &[u8]) -> bool {
    key.len() > MAX_ENTRY_KEY_BYTES || value.len() > MAX_ENTRY_VALUE_BYTES
}

/// A part of an entry: the property it is, if it is one, and its size.
type Part<'a> = (Option<&'a str>, usize);

fn refusal<'a>(
    entry: LargeEntry,
    size: usize,
    limit: usize,
    parts: impl Iterator<Item = Part<'a>>,
) -> TooLarge {
    let largest = parts.max_by_key(|(_, size)| *size);
    TooLarge {
        entry,
        property: largest.and_then(|(name, _)| name).map(str::to_owned),
        size,
        limit,
    }
}

/// A value's size in a key. One that no key can hold is not in one.
fn key_size(value: &Value) -> usize {
    encode_key(std::slice::from_ref(value)).map_or(0, |bytes| bytes.len())
}

/// The parts of a node's key: its label, and a value for each of `names`.
fn node_key_parts<'a>(key: &'a NodeKey, names: Option<&'a [String]>) -> Vec<Part<'a>> {
    let name = |at: usize| names?.get(at).map(String::as_str);
    let values = key.key().iter().enumerate();
    let values = values.map(|(at, value)| (name(at), key_size(value)));
    std::iter::once((None, key.label().len()))
        .chain(values)
        .collect()
}

/// The refusal of a new entry of `map` whose key is over the limit. `defs` is
/// the schema, for the names of the key's properties.
pub(crate) fn large_key(
    map: ConflictMap,
    key: &[u8],
    value: &[u8],
    defs: &Definitions,
) -> Result<Option<TooLarge>, GraphError> {
    let (size, limit) = (key.len(), MAX_ENTRY_KEY_BYTES);
    if size <= limit {
        return Ok(None);
    }
    let names = |node: &NodeKey| defs.labels.get(node.label()).map(LabelDef::key);
    Ok(Some(match map {
        ConflictMap::Schema => {
            let name = LargeEntry::DeclaredName(SchemaEntry::decode(key, value)?.name().to_owned());
            refusal(name, size, limit, std::iter::empty())
        }
        ConflictMap::Nodes => {
            let node = NodeKey::decode(key)?;
            let parts = node_key_parts(&node, names(&node)).into_iter();
            refusal(LargeEntry::NodeKey(node.clone()), size, limit, parts)
        }
        ConflictMap::Edges => {
            let edge = EdgeKey::decode_fwd(key)?;
            let mut parts = node_key_parts(edge.src(), names(edge.src()));
            parts.extend(node_key_parts(edge.dst(), names(edge.dst())));
            parts.push((None, edge.rtype().len()));
            let def = defs.rel_types.get(edge.rtype());
            let disc = def.and_then(RelTypeDef::discriminator);
            parts.push((disc, key_size(edge.disc())));
            let entry = LargeEntry::RelationshipKey(edge.clone());
            refusal(entry, size, limit, parts.into_iter())
        }
    }))
}

/// The refusal of a new entry of `map` whose value is over the limit.
pub(crate) fn large_value(
    map: ConflictMap,
    key: &[u8],
    value: &[u8],
) -> Result<Option<TooLarge>, GraphError> {
    let (size, limit) = (value.len(), MAX_ENTRY_VALUE_BYTES);
    if size <= limit {
        return Ok(None);
    }
    let (entry, properties, labels) = match map {
        ConflictMap::Schema => {
            let entry = LargeEntry::Declaration(SchemaEntry::decode(key, value)?.name().to_owned());
            return Ok(Some(refusal(entry, size, limit, std::iter::empty())));
        }
        ConflictMap::Nodes => {
            let record = NodeRecord::decode(value)?;
            let labels = record.secondary_labels().iter().map(String::len).sum();
            let entry = LargeEntry::Node(NodeKey::decode(key)?);
            (entry, record.properties().clone(), labels)
        }
        ConflictMap::Edges => {
            let record = EdgeRecord::decode(value)?;
            let entry = LargeEntry::Relationship(EdgeKey::decode_fwd(key)?);
            (entry, record.properties().clone(), 0)
        }
    };
    // A property's name is stored with its value.
    let sized = |(name, value): (&'_ String, &Value)| -> Result<usize, GraphError> {
        Ok(name.len() + encode_value(value)?.len())
    };
    let mut parts = vec![(None, labels)];
    for property in &properties {
        parts.push((Some(property.0.as_str()), sized(property)?));
    }
    Ok(Some(refusal(entry, size, limit, parts.into_iter())))
}

/// The refusal of the entry `key` of `node` in the index `name`, if it is over
/// the limit.
pub(crate) fn large_index_entry(
    name: &str,
    def: &IndexDef,
    node: &NodeKey,
    label_keys: &LabelKeys,
    key: &[u8],
) -> Result<Option<TooLarge>, GraphError> {
    let (size, limit) = (key.len(), MAX_ENTRY_KEY_BYTES);
    if size <= limit {
        return Ok(None);
    }
    let decoded = IndexEntry::decode(key)?;
    let names = label_keys.get(node.label()).map(Vec::as_slice);
    let mut parts = node_key_parts(node, names);
    let values = decoded.values().iter().map(key_size);
    parts.extend(
        def.properties()
            .iter()
            .map(|p| Some(p.as_str()))
            .zip(values),
    );
    let entry = LargeEntry::IndexEntry {
        index: name.to_owned(),
        node: node.clone(),
    };
    Ok(Some(refusal(entry, size, limit, parts.into_iter())))
}

/// The refusal of the entry, of `size` bytes, that says that `node` bears
/// `label` as a secondary one.
pub(crate) fn large_label_entry(
    label: String,
    node: NodeKey,
    size: usize,
    defs: &Definitions,
) -> TooLarge {
    let names = defs.labels.get(node.label()).map(LabelDef::key);
    let mut parts = node_key_parts(&node, names);
    parts.push((None, label.len()));
    let entry = LargeEntry::SecondaryLabel {
        label,
        node: node.clone(),
    };
    refusal(entry, size, MAX_ENTRY_KEY_BYTES, parts.into_iter())
}

/// Whether one of `manifests` has this entry in its index `name`.
pub(crate) fn has_index_entry<S: ChunkStore>(
    store: &S,
    manifests: &[&Manifest],
    name: &str,
    key: &[u8],
) -> Result<bool, GraphError> {
    for manifest in manifests {
        if let Some(root) = manifest.indexes.get(name) {
            let root = root.to_root(manifest.chunk_params)?;
            if acetone_prolly::get(store, &root, key)?.is_some() {
                return Ok(true);
            }
        }
    }
    Ok(false)
}
