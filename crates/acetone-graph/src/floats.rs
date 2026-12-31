//! Integers where the schema declares a float (ADR-0116).
//!
//! A write stores the float. Versions before that ADR stored the integer as it
//! came, so a graph may hold one still, in a property or in a key. A write that
//! names such a node or relationship by either number reaches the one stored,
//! and does not make a second beside it.
//!
//! For a property of a node, every label the node bears has a say (ADR-0130).
//! For a value in its key only the primary label does, since a relationship
//! names the node by that label and key alone.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use acetone_model::Value;
use acetone_model::coerce::{CoercionError, equal_number};
use acetone_model::display::{format_edge_key, format_label, format_node_key};
use acetone_model::graph_keys::{EdgeKey, NodeKey};
use acetone_model::records::{EdgeRecord, NodeRecord};
use acetone_model::schema::{LabelDef, PropertyType, RelTypeDef, SchemaEntry};
use acetone_prolly::BatchOp;

use crate::constraints::labels_borne;
use crate::error::GraphError;

type Types = BTreeMap<String, PropertyType>;

/// How many of a key's columns are tried as either number at once. A key with
/// more whole numbers in float columns is looked for as it is written, as all
/// floats, and as all integers.
const MIXED_COLUMNS: usize = 4;

/// `value` as a property of type `declared` stores it.
fn stored_form(declared: Option<PropertyType>, value: Value) -> Result<Value, CoercionError> {
    match declared {
        Some(declared) => declared.stored_form(value),
        None => Ok(value),
    }
}

fn is_float(types: &Types, property: &str) -> bool {
    types.get(property) == Some(&PropertyType::Float)
}

/// The key values that name what `key` names, `key` itself first. They differ
/// from it only in being the integer or the float equal to it, in columns
/// declared `float`.
pub(crate) fn spellings(names: &[String], types: &Types, key: &[Value]) -> Vec<Vec<Value>> {
    let others: Vec<(usize, Value)> = names
        .iter()
        .zip(key)
        .enumerate()
        .filter(|(_, (name, _))| is_float(types, name))
        .filter_map(|(at, (_, value))| Some((at, equal_number(value)?)))
        .collect();
    let mut all = vec![key.to_vec()];
    if others.len() <= MIXED_COLUMNS {
        for (at, other) in others {
            for i in 0..all.len() {
                let mut next = all[i].clone();
                next[at] = other.clone();
                all.push(next);
            }
        }
    } else {
        for integers in [false, true] {
            let mut next = key.to_vec();
            for (at, other) in &others {
                if matches!(other, Value::Int(_)) == integers {
                    next[*at] = other.clone();
                }
            }
            all.push(next);
        }
    }
    all
}

/// The encoded keys of the nodes that `key` may name, its own first.
pub(crate) fn node_spellings(key: &NodeKey, def: &LabelDef) -> Result<Vec<NodeKey>, GraphError> {
    spellings(def.key(), def.types(), key.key())
        .into_iter()
        .map(|values| Ok(NodeKey::new(key.label(), values)?))
        .collect()
}

/// The keys of the relationships that `key` may name, its own first.
pub(crate) fn edge_spellings(key: &EdgeKey, def: &RelTypeDef) -> Result<Vec<EdgeKey>, GraphError> {
    let other = match def.discriminator() {
        Some(name) if is_float(def.types(), name) => equal_number(key.disc()),
        _ => None,
    };
    let mut all = vec![key.clone()];
    if let Some(disc) = other {
        let (src, dst) = (key.src().clone(), key.dst().clone());
        all.push(EdgeKey::new(src, key.rtype(), dst, disc)?);
    }
    Ok(all)
}

/// `key` as a new node has it: with floats in its float columns.
pub(crate) fn new_node_key(key: &NodeKey, def: &LabelDef) -> Result<NodeKey, GraphError> {
    let mut values = key.key().to_vec();
    for (name, value) in def.key().iter().zip(&mut values) {
        *value = stored_form(def.types().get(name).copied(), value.clone())
            .map_err(|reason| refusal(format!("node {}", format_node_key(key)), name, reason))?;
    }
    Ok(NodeKey::new(key.label(), values)?)
}

fn refusal(place: String, property: &str, reason: CoercionError) -> GraphError {
    GraphError::InexactFloat {
        place,
        property: property.to_owned(),
        reason,
    }
}

/// Put `properties` in the form they are stored in, by the type `declared` for
/// each.
fn settle_properties(
    declared: impl Fn(&str) -> Option<PropertyType>,
    properties: &mut BTreeMap<String, Value>,
    place: impl Fn(&str) -> String,
) -> Result<(), GraphError> {
    for (name, value) in properties {
        if matches!(value, Value::Int(_)) {
            *value = stored_form(declared(name), value.clone())
                .map_err(|reason| refusal(place(name), name, reason))?;
        }
    }
    Ok(())
}

/// The definitions of a schema that declares a float.
pub(crate) struct Declared {
    labels: BTreeMap<String, LabelDef>,
    /// The labels that declare a float.
    float_labels: BTreeSet<String>,
    /// The relationship types that declare a float.
    rel_types: BTreeMap<String, RelTypeDef>,
}

impl Declared {
    /// `None` if `schema` declares no float.
    pub(crate) fn of(schema: impl IntoIterator<Item = SchemaEntry>) -> Option<Declared> {
        let has = |types: &Types| types.values().any(|ty| *ty == PropertyType::Float);
        let mut declared = Declared {
            labels: BTreeMap::new(),
            float_labels: BTreeSet::new(),
            rel_types: BTreeMap::new(),
        };
        for entry in schema {
            match entry {
                SchemaEntry::Label { name, def } => {
                    if has(def.types()) {
                        declared.float_labels.insert(name.clone());
                    }
                    declared.labels.insert(name, def);
                }
                SchemaEntry::RelType { name, def } if has(def.types()) => {
                    declared.rel_types.insert(name, def);
                }
                _ => {}
            }
        }
        (!declared.float_labels.is_empty() || !declared.rel_types.is_empty()).then_some(declared)
    }

    /// The definition of `label` if it declares a float.
    fn float_label(&self, label: &str) -> Option<&LabelDef> {
        self.labels
            .get(label)
            .filter(|_| self.float_labels.contains(label))
    }
}

/// One map as the operations staged on it leave it.
struct Staged<'a> {
    stored: &'a dyn Fn(&[u8]) -> Result<bool, GraphError>,
    /// The keys written so far: whether each is there now.
    written: HashMap<Vec<u8>, bool>,
    /// Every key a caller deletes by its own spelling, now or later.
    deleted: HashSet<Vec<u8>>,
}

impl<'a> Staged<'a> {
    fn new(stored: &'a dyn Fn(&[u8]) -> Result<bool, GraphError>, ops: &[BatchOp]) -> Self {
        let deleted = ops
            .iter()
            .filter_map(|op| match op {
                BatchOp::Delete(key) => Some(key.clone()),
                BatchOp::Put(..) => None,
            })
            .collect();
        Staged {
            stored,
            written: HashMap::new(),
            deleted,
        }
    }

    fn has(&self, key: &[u8]) -> Result<bool, GraphError> {
        match self.written.get(key) {
            Some(there) => Ok(*there),
            None => (self.stored)(key),
        }
    }

    /// Whether `key` is there and is another spelling to write to. One that the
    /// caller deletes is not: the delete and the write are a repair.
    fn takes_over(&self, key: &[u8]) -> Result<bool, GraphError> {
        Ok(!self.deleted.contains(key) && self.has(key)?)
    }

    fn wrote(&mut self, op: &BatchOp) {
        match op {
            BatchOp::Put(key, _) => self.written.insert(key.clone(), true),
            BatchOp::Delete(key) => self.written.insert(key.clone(), false),
        };
    }
}

/// Keys that were changed, from the bytes staged to the bytes to write.
pub(crate) type Renamed = HashMap<Vec<u8>, Vec<u8>>;

/// The first secondary label that `declares` something of a node, for a refusal
/// to name (ADR-0130): none if the primary label, the first of `borne`, does.
pub(crate) fn secondary_that<'a>(
    borne: impl IntoIterator<Item = &'a str>,
    declares: impl Fn(&str) -> bool,
) -> Option<&'a str> {
    let at = borne.into_iter().enumerate().find(|(_, l)| declares(l));
    at.filter(|(at, _)| *at > 0).map(|(_, label)| label)
}

/// The type that the labels a node bears agree on for one of its properties.
pub(crate) fn agreed_type(
    labels: &BTreeMap<String, LabelDef>,
    key: &NodeKey,
    record: &NodeRecord,
    property: &str,
) -> Option<PropertyType> {
    let defs = labels_borne(key, record).filter_map(|label| labels.get(label));
    LabelDef::agreed_type(defs, property)
}

/// Put the staged node operations in the form they are stored in.
pub(crate) fn settle_nodes(
    declared: &Declared,
    stored: &dyn Fn(&[u8]) -> Result<bool, GraphError>,
    ops: &mut [BatchOp],
) -> Result<Renamed, GraphError> {
    let mut renamed = Renamed::new();
    if declared.float_labels.is_empty() {
        return Ok(renamed);
    }
    let mut staged = Staged::new(stored, ops);
    for op in ops {
        let bytes = match op {
            BatchOp::Put(key, _) | BatchOp::Delete(key) => key,
        };
        let given = NodeKey::decode(bytes)?;
        let own = declared.float_label(given.label());
        let key = match own {
            Some(def) => settle_node_key(&staged, def, &given, matches!(op, BatchOp::Delete(_)))?,
            None => given,
        };
        if let BatchOp::Put(_, record) = op
            && (own.is_some()
                || NodeRecord::decode_secondary_labels(record)?
                    .iter()
                    .any(|label| declared.float_labels.contains(label)))
        {
            let decoded = NodeRecord::decode(record)?;
            let mut properties = decoded.properties().clone();
            let names = declared
                .labels
                .get(key.label())
                .map_or(&[][..], |d| d.key());
            // A record may repeat a key property (ADR-0094): it follows the
            // key.
            for (name, value) in names.iter().zip(key.key()) {
                if own.is_some_and(|def| is_float(def.types(), name))
                    && let Some(held) = properties.get_mut(name)
                    && equal_number(held).as_ref() == Some(value)
                {
                    *held = value.clone();
                }
            }
            let of_key: Vec<(String, Value)> = names
                .iter()
                .filter_map(|name| properties.remove_entry(name))
                .collect();
            settle_properties(
                |name| agreed_type(&declared.labels, &key, &decoded, name),
                &mut properties,
                |name| {
                    let mut borne = labels_borne(&key, &decoded);
                    let types = |label: &str| {
                        let def = declared.labels.get(label);
                        def.is_some_and(|def| def.types().contains_key(name))
                    };
                    let with = match secondary_that(&mut borne, types) {
                        Some(label) => format!(" with the label {}", format_label(label)),
                        None => String::new(),
                    };
                    format!("node {}{with}", format_node_key(&key))
                },
            )?;
            properties.extend(of_key);
            if properties != *decoded.properties() {
                let labels = decoded.secondary_labels().iter().cloned();
                *record = NodeRecord::new(labels, properties).encode()?;
            }
        }
        if own.is_some() {
            let (BatchOp::Put(bytes, _) | BatchOp::Delete(bytes)) = op;
            let encoded = key.encode()?;
            if encoded != *bytes {
                renamed.insert(std::mem::replace(bytes, encoded.clone()), encoded);
            }
        }
        staged.wrote(op);
    }
    Ok(renamed)
}

fn settle_node_key(
    staged: &Staged<'_>,
    def: &LabelDef,
    given: &NodeKey,
    deletes: bool,
) -> Result<NodeKey, GraphError> {
    let mut spellings = node_spellings(given, def)?.into_iter();
    let given = spellings.next().expect("a key's own spelling");
    if staged.has(&given.encode()?)? {
        return Ok(given);
    }
    for other in spellings {
        if staged.takes_over(&other.encode()?)? {
            return Ok(other);
        }
    }
    if deletes {
        return Ok(given);
    }
    new_node_key(&given, def)
}

/// Whether a node is there: after the save, and before it or at some point in it.
pub(crate) struct NodeThere<'a> {
    pub(crate) after: &'a dyn Fn(&[u8]) -> Result<bool, GraphError>,
    pub(crate) before: &'a dyn Fn(&[u8]) -> Result<bool, GraphError>,
}

/// Put the staged relationship operations in the form they are stored in, with
/// the ends that `nodes` finds. Those in `moved` keep their discriminator: a
/// move that changed it could bring two relationships together.
pub(crate) fn settle_edges(
    declared: &Declared,
    stored: &dyn Fn(&[u8]) -> Result<bool, GraphError>,
    nodes: &NodeThere<'_>,
    moved: &HashSet<Vec<u8>>,
    ops: &mut [BatchOp],
) -> Result<Renamed, GraphError> {
    let mut renamed = Renamed::new();
    let mut staged = Staged::new(stored, ops);
    for op in ops {
        let deletes = matches!(op, BatchOp::Delete(_));
        let bytes = match op {
            BatchOp::Put(key, _) | BatchOp::Delete(key) => &*key,
        };
        let given = EdgeKey::decode_fwd(bytes)?;
        let def = declared.rel_types.get(given.rtype());
        let keeps = moved.contains(bytes) || (deletes && staged.has(bytes)?);
        let key = if keeps {
            given
        } else {
            let end = |key: &NodeKey| settle_end(declared, nodes, key);
            let (src, dst) = (end(given.src())?, end(given.dst())?);
            settle_disc(&staged, def, &given, (src, dst), deletes)?
        };
        if let (BatchOp::Put(_, record), Some(def)) = (&mut *op, def) {
            let decoded = EdgeRecord::decode(record)?;
            let mut properties = decoded.properties().clone();
            settle_properties(
                |name| def.types().get(name).copied(),
                &mut properties,
                |_| format!("relationship {}", format_edge_key(&key)),
            )?;
            if properties != *decoded.properties() {
                *record = EdgeRecord::new(properties).encode()?;
            }
        }
        let (BatchOp::Put(bytes, _) | BatchOp::Delete(bytes)) = op;
        let encoded = key.encode_fwd()?;
        if encoded != *bytes {
            renamed.insert(std::mem::replace(bytes, encoded.clone()), encoded);
        }
        staged.wrote(op);
    }
    Ok(renamed)
}

/// The key of the node at one end: the one there under any spelling, or the one
/// that this save deletes, with this relationship. Failing both, `key` as it is,
/// for the save to find missing.
fn settle_end(
    declared: &Declared,
    nodes: &NodeThere<'_>,
    key: &NodeKey,
) -> Result<NodeKey, GraphError> {
    if let Some(def) = declared.float_label(key.label()) {
        let spellings = node_spellings(key, def)?;
        for there in [nodes.after, nodes.before] {
            for spelling in &spellings {
                if there(&spelling.encode()?)? {
                    return Ok(spelling.clone());
                }
            }
        }
    }
    Ok(key.clone())
}

fn settle_disc(
    staged: &Staged<'_>,
    def: Option<&RelTypeDef>,
    given: &EdgeKey,
    (src, dst): (NodeKey, NodeKey),
    deletes: bool,
) -> Result<EdgeKey, GraphError> {
    let with = |disc: Value| EdgeKey::new(src.clone(), given.rtype(), dst.clone(), disc);
    let own = with(given.disc().clone())?;
    let Some((def, name)) = def.and_then(|def| Some((def, def.discriminator()?))) else {
        return Ok(own);
    };
    if !is_float(def.types(), name) || staged.has(&own.encode_fwd()?)? {
        return Ok(own);
    }
    if let Some(other) = equal_number(given.disc()) {
        let other = with(other)?;
        if staged.takes_over(&other.encode_fwd()?)? {
            return Ok(other);
        }
    }
    if deletes {
        return Ok(own);
    }
    let disc = stored_form(def.types().get(name).copied(), given.disc().clone())
        .map_err(|e| refusal(format!("relationship {}", format_edge_key(&own)), name, e))?;
    Ok(with(disc)?)
}

/// The integers a node holds where a write would store a float: each property
/// with its value, and whether it is of the key.
pub(crate) fn integers_in_node(
    key: &NodeKey,
    record: &NodeRecord,
    labels: &BTreeMap<String, LabelDef>,
) -> Vec<(String, i64, bool)> {
    let primary = labels.get(key.label());
    let names = primary.map_or(&[][..], |def| def.key());
    let of_key = names.iter().zip(key.key()).map(|(n, v)| (n, v, true));
    let of_record = record
        .properties()
        .iter()
        .filter(|(name, _)| !names.contains(name))
        .map(|(n, v)| (n, v, false));
    let declared = |name: &str, of_key: bool| match of_key {
        true => primary.and_then(|def| def.types().get(name).copied()),
        false => agreed_type(labels, key, record, name),
    };
    integers(declared, of_key.chain(of_record))
}

/// As [`integers_in_node`], for a relationship and its discriminator.
pub(crate) fn integers_in_edge(
    key: &EdgeKey,
    record: &EdgeRecord,
    def: &RelTypeDef,
) -> Vec<(String, i64, bool)> {
    let name = def.discriminator().map(str::to_owned);
    let of_key = name.iter().map(|name| (name, key.disc(), true));
    let of_record = record
        .properties()
        .iter()
        .filter(|(other, _)| name.as_ref() != Some(other))
        .map(|(n, v)| (n, v, false));
    let declared = |name: &str, _| def.types().get(name).copied();
    integers(declared, of_key.chain(of_record))
}

fn integers<'a>(
    declared: impl Fn(&str, bool) -> Option<PropertyType>,
    held: impl Iterator<Item = (&'a String, &'a Value, bool)>,
) -> Vec<(String, i64, bool)> {
    held.filter_map(|(name, value, of_key)| match value {
        Value::Int(i) if declared(name, of_key) == Some(PropertyType::Float) => {
            Some((name.clone(), *i, of_key))
        }
        _ => None,
    })
    .collect()
}
