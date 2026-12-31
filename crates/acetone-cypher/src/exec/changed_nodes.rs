//! Lookups among the nodes a statement has changed (ADR-0123).

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::exec::adapter::{cartesian_probes, encode_index_value, in_value_range};
use crate::exec::value::{EntityId, NodeValue, Value};

/// Estimated bytes of one entry, without its value and id.
const ENTRY_BYTES: u64 = 96;

/// The nodes with each combination of values, by the encoding that
/// [`GraphSnapshot`](crate::exec::GraphSnapshot) looks values up by.
pub(crate) type ByValue = BTreeMap<Vec<u8>, BTreeSet<EntityId>>;

/// The changed nodes, in their present state, by the values of the properties
/// that have been looked up. A property list is filed the first time it is
/// asked for and kept up to date from then on.
#[derive(Default)]
pub(crate) struct ChangedNodes {
    filed: HashMap<Vec<String>, ByValue>,
    bytes: u64,
}

impl ChangedNodes {
    /// File `node`, new or in its new state.
    pub(crate) fn add(&mut self, node: &NodeValue) {
        for (properties, by_value) in &mut self.filed {
            self.bytes = self.bytes.saturating_add(file(node, properties, by_value));
        }
    }

    /// Take out `node`, given in the state it was filed in.
    pub(crate) fn remove(&mut self, node: &NodeValue) {
        for (properties, by_value) in &mut self.filed {
            let Some(value) = values_of(node, properties) else {
                continue;
            };
            let Some(ids) = by_value.get_mut(&value) else {
                continue;
            };
            if ids.remove(&node.id) {
                self.bytes = self.bytes.saturating_sub(entry_bytes(&value, &node.id));
            }
            if ids.is_empty() {
                by_value.remove(&value);
            }
        }
    }

    /// Estimated bytes held (ADR-0087).
    pub(crate) fn held_bytes(&self) -> u64 {
        self.bytes
    }

    /// Those whose `properties` equal `values`, or `None` if a lookup cannot
    /// tell and a scan must. `changed` gives every changed node, should
    /// `properties` not be filed yet.
    pub(crate) fn equal<'n>(
        &mut self,
        properties: &[String],
        values: &[&Value],
        changed: impl Iterator<Item = &'n NodeValue>,
    ) -> Option<BTreeSet<EntityId>> {
        if properties.len() != values.len() {
            return None;
        }
        let probes = cartesian_probes(values)?;
        let by_value = self.by_value(properties, changed);
        let found = probes.iter().filter_map(|probe| by_value.get(probe));
        Some(found.flatten().cloned().collect())
    }

    /// Those whose `property` lies between the bounds; else as [`Self::equal`].
    pub(crate) fn between<'n>(
        &mut self,
        property: &str,
        lower: Option<(&Value, bool)>,
        upper: Option<(&Value, bool)>,
        changed: impl Iterator<Item = &'n NodeValue>,
    ) -> Option<BTreeSet<EntityId>> {
        let by_value = self.by_value(&[property.to_owned()], changed);
        let found = in_value_range(by_value, lower, upper)?;
        Some(found.into_iter().flatten().cloned().collect())
    }

    fn by_value<'n>(
        &mut self,
        properties: &[String],
        changed: impl Iterator<Item = &'n NodeValue>,
    ) -> &ByValue {
        if !self.filed.contains_key(properties) {
            let mut by_value = ByValue::new();
            for node in changed {
                self.bytes = self
                    .bytes
                    .saturating_add(file(node, properties, &mut by_value));
            }
            self.filed.insert(properties.to_vec(), by_value);
        }
        &self.filed[properties]
    }
}

/// Add `node` to `by_value`, and give the bytes that takes.
pub(crate) fn file(node: &NodeValue, properties: &[String], by_value: &mut ByValue) -> u64 {
    let Some(value) = values_of(node, properties) else {
        return 0;
    };
    let bytes = entry_bytes(&value, &node.id);
    let new = by_value.entry(value).or_default().insert(node.id.clone());
    if new { bytes } else { 0 }
}

/// The encoding of the values of `properties`, or `None` if one is absent or
/// equals nothing.
fn values_of(node: &NodeValue, properties: &[String]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    for property in properties {
        out.extend(encode_index_value(node.properties.get(property)?)?);
    }
    Some(out)
}

fn entry_bytes(value: &[u8], id: &EntityId) -> u64 {
    ENTRY_BYTES
        .saturating_add(value.len() as u64)
        .saturating_add(id.bytes().len() as u64)
}
