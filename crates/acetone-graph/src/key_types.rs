//! The types of key properties (ADR-0136).
//!
//! Keys are stored exactly as typed, so where a label gives a key property no
//! type, `1` and `1.0` name two nodes, though a query takes them for one value.
//! So a label that is declared, or whose declaration changes, must type every
//! key property. One that an earlier version stored works as it did, and
//! `fsck` says how to type it.

use std::collections::{BTreeMap, BTreeSet};

use acetone_model::Value;
use acetone_model::coerce::equal_number;
use acetone_model::display::{
    format_declare_label_as, format_label, format_node_key, format_shell_word,
};
use acetone_model::graph_keys::NodeKey;
use acetone_model::schema::{LabelDef, PropertyType};

use crate::constraints::REPORT_LIMIT;
use crate::error::GraphError;
use crate::fsck::Origin;
use crate::repo::Snapshot;

/// A key property that its label gives no type.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct UntypedColumn {
    /// The property.
    pub property: String,
    /// The types of the values that stored nodes have for it.
    pub held: Vec<PropertyType>,
    /// The type that takes every stored value; `None` if none does, or if no
    /// node is stored.
    pub suggested: Option<PropertyType>,
}

impl UntypedColumn {
    /// Why no type can be named, for a property whose values share none.
    fn mixed(&self) -> Option<String> {
        if self.suggested.is_some() || self.held.is_empty() {
            return None;
        }
        let held: Vec<&str> = self.held.iter().map(|ty| ty.as_str()).collect();
        Some(format!(
            "no one type takes the stored values of {}, which are {}: rekey nodes until one does",
            format_label(&self.property),
            held.join(" and ")
        ))
    }
}

/// What the stored values of one key property have in common.
#[derive(Default)]
struct Held {
    types: BTreeSet<&'static str>,
    /// An integer that no float equals.
    inexact: bool,
}

/// The key properties that `def` gives no type, with what the nodes of `label`
/// hold for each. It reads those nodes only if there is such a property.
pub(crate) fn untyped_columns(
    version: &Snapshot<'_>,
    label: &str,
    def: &LabelDef,
) -> Result<Vec<UntypedColumn>, GraphError> {
    let mut columns: Vec<(usize, &str, Held)> = def
        .key()
        .iter()
        .enumerate()
        .filter(|(_, name)| !def.types().contains_key(*name))
        .map(|(at, name)| (at, name.as_str(), Held::default()))
        .collect();
    if columns.is_empty() {
        return Ok(Vec::new());
    }
    for node in version.nodes_of_label(label)? {
        let (key, _) = node?;
        for (at, _, held) in &mut columns {
            let Some(value) = key.key().get(*at) else {
                continue;
            };
            if let Some(ty) = PropertyType::of(value) {
                held.types.insert(ty.as_str());
            }
            held.inexact |= matches!(value, Value::Int(_)) && equal_number(value).is_none();
        }
    }
    let read = |name: &&str| PropertyType::parse(name).ok();
    Ok(columns
        .into_iter()
        .map(|(_, property, held)| {
            let types: Vec<PropertyType> = held.types.iter().filter_map(read).collect();
            let suggested = match types.as_slice() {
                [one] => Some(*one),
                // In the order of their names.
                [PropertyType::Float, PropertyType::Int] if !held.inexact => {
                    Some(PropertyType::Float)
                }
                _ => None,
            };
            UntypedColumn {
                property: property.to_owned(),
                held: types,
                suggested,
            }
        })
        .collect())
}

/// Refuse a definition that makes a key property `float` where two stored nodes
/// have the integer and the float equal to it: they would be one node, and a
/// write by either number would reach only one of them. `had` is the definition
/// before.
pub(crate) fn check_one_identity(
    version: &Snapshot<'_>,
    label: &str,
    had: Option<&LabelDef>,
    def: &LabelDef,
) -> Result<(), GraphError> {
    let is_float =
        |def: &LabelDef, name: &String| def.types().get(name) == Some(&PropertyType::Float);
    let newly: Vec<usize> = (0..def.key().len())
        .filter(|at| {
            let name = &def.key()[*at];
            is_float(def, name) && !had.is_some_and(|had| is_float(had, name))
        })
        .collect();
    if newly.is_empty() {
        return Ok(());
    }
    // Each node by the key it would have. All are held, not looked up by the
    // other ways to write a key, which are too many to try in a long key.
    let mut seen: BTreeMap<Vec<u8>, Vec<NodeKey>> = BTreeMap::new();
    for node in version.nodes_of_label(label)? {
        let (key, _) = node?;
        let mut values = key.key().to_vec();
        for (name, value) in def.key().iter().zip(&mut values) {
            if is_float(def, name)
                && matches!(value, Value::Int(_))
                && let Some(float) = equal_number(value)
            {
                *value = float;
            }
        }
        let float_key = NodeKey::new(label, values)?.encode()?;
        seen.entry(float_key).or_default().push(key);
    }
    // Nodes that differ only in what was float before are equal already.
    let made_equal = |same: &Vec<NodeKey>| {
        // A key from before 0.8.0 may have fewer values than the label declares.
        let value = |key: &NodeKey, at: usize| key.key().get(at).cloned();
        let differs = |at: &usize| {
            same.iter()
                .any(|key| value(key, *at) != value(&same[0], *at))
        };
        newly.iter().any(differs)
    };
    let found: Vec<Vec<NodeKey>> = seen.into_values().filter(made_equal).collect();
    if found.is_empty() {
        return Ok(());
    }
    Err(GraphError::KeysBecomeEqual {
        label: label.to_owned(),
        total: found.len(),
        nodes: found.into_iter().take(REPORT_LIMIT).collect(),
    })
}

/// Why a declaration is refused, with what to add to it.
pub(crate) fn refusal(label: &str, columns: &[UntypedColumn]) -> String {
    let each: Vec<String> = columns
        .iter()
        .map(|column| {
            if let Some(why) = column.mixed() {
                return why;
            }
            let property = format_label(&column.property);
            match column.suggested {
                Some(ty) => format!(
                    "declare {property} {0}, which takes every value stored",
                    ty.as_str()
                ),
                None => format!("declare what {property} holds"),
            }
        })
        .collect();
    let example = columns.iter().find(|column| column.mixed().is_none());
    let how = example.map_or(String::new(), |column| {
        let ty = column.suggested.map_or("<type>", PropertyType::as_str);
        let listed = match column.suggested {
            Some(_) => String::new(),
            None => format!("; types are {}", PropertyType::names().join(", ")),
        };
        let word = format_shell_word(&format!("{}:{ty}", column.property));
        let word = word.unwrap_or_else(|| format!("<property>:{ty}"));
        format!(" (`--type {word}`, or \"types\" in a schema document{listed})")
    });
    format!(
        "label {} needs a type for every property of its key: {}{how}",
        format_label(label),
        each.join("; ")
    )
}

pub(crate) fn shared_identity(label: &str, groups: &[Vec<NodeKey>], total: usize) -> String {
    let each: Vec<String> = groups
        .iter()
        .map(|nodes| {
            let nodes: Vec<String> = nodes.iter().map(format_node_key).collect();
            nodes.join(" and ")
        })
        .collect();
    let more = match total.saturating_sub(groups.len()) {
        0 => String::new(),
        n => format!("; and {n} more"),
    };
    format!(
        "cannot declare the key of label {} float: these are different nodes now, and would \
         have one key: {}{more}. Delete or rekey all but one of each first",
        format_label(label),
        each.join("; ")
    )
}

/// What `fsck` says of a label with such properties.
pub(crate) fn advice(
    origin: &Origin,
    label: &str,
    def: &LabelDef,
    columns: &[UntypedColumn],
) -> String {
    let names: Vec<String> = columns.iter().map(|c| format_label(&c.property)).collect();
    let mut steps: Vec<String> = Vec::new();
    if matches!(origin, Origin::Commit { .. }) {
        steps.push("check that branch out".to_owned());
    }
    steps.extend(columns.iter().filter_map(UntypedColumn::mixed));
    steps.push(if def.is_surrogate() {
        "give the output of `acetone schema --json` to `acetone schema apply`".to_owned()
    } else {
        let known = columns
            .iter()
            .filter_map(|c| Some((c.property.clone(), c.suggested?)))
            .collect();
        format!(
            "declare it with `{}`",
            format_declare_label_as(label, def, &known)
        )
    });
    format!(
        "label {} gives no type to {} in its key; {}",
        format_label(label),
        names.join(", "),
        steps.join(", then ")
    )
}
