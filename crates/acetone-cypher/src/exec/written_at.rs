//! Where in a query each node and relationship was written, so that an error
//! found while its changes are saved can point there (ADR-0127).

use std::collections::HashMap;

use crate::exec::value::EntityId;
use crate::span::Span;

/// Estimated bytes of one changed entity here, and of one property of it, with
/// its text.
const ENTRY_BYTES: u64 = 160;
const PROPERTY_BYTES: u64 = 40;

/// What a refusal is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum About {
    /// The node or relationship as a whole.
    Entity,
    Labels,
    Property(String),
}

/// Where every entity that a query wrote was written.
#[derive(Debug, Default)]
pub(crate) struct WrittenAt {
    /// The part of the query that runs now.
    pub(super) now: Option<Span>,
    nodes: Places,
    rels: Places,
    /// Where each created entity sits among the created of its kind. Filled in
    /// when the query ends.
    pub(super) created_index: HashMap<EntityId, usize>,
}

/// The places for one kind of entity.
#[derive(Debug, Default)]
struct Places {
    /// Where each was created, in order.
    created: Vec<Option<Span>>,
    changed: HashMap<EntityId, Changed>,
}

/// Where an entity was last changed, in each respect.
#[derive(Debug)]
struct Changed {
    last: Span,
    /// Where all its properties were replaced.
    replaced: Option<Span>,
    labels: Option<Span>,
    /// Where each property was written since, in order of name.
    properties: Vec<(Box<str>, Span)>,
}

impl Places {
    fn change(&mut self, id: &EntityId, span: Span) -> (&mut Changed, u64) {
        let mut added = 0;
        let changed = self.changed.entry(id.clone()).or_insert_with(|| {
            added = ENTRY_BYTES;
            Changed {
                last: span,
                replaced: None,
                labels: None,
                properties: Vec::new(),
            }
        });
        changed.last = span;
        (changed, added)
    }

    fn write_properties<'k>(
        &mut self,
        id: &EntityId,
        span: Span,
        properties: impl IntoIterator<Item = &'k String>,
        replaced: bool,
    ) -> u64 {
        let (changed, mut added) = self.change(id, span);
        if replaced {
            changed.replaced = Some(span);
            changed.properties.clear();
            return added;
        }
        for name in properties {
            let place = changed
                .properties
                .binary_search_by(|(known, _)| (**known).cmp(name.as_str()));
            match place {
                Ok(at) => changed.properties[at].1 = span,
                Err(at) => {
                    changed.properties.insert(at, (name.as_str().into(), span));
                    added += PROPERTY_BYTES + name.len() as u64;
                }
            }
        }
        added
    }

    fn find(&self, id: &EntityId, created: Option<&usize>, about: &About) -> Option<Span> {
        let created = created.and_then(|at| self.created.get(*at).copied().flatten());
        let Some(changed) = self.changed.get(id) else {
            return created;
        };
        let part = match about {
            About::Entity => None,
            About::Labels => changed.labels,
            About::Property(name) => changed
                .properties
                .binary_search_by(|(known, _)| (**known).cmp(name))
                .ok()
                .map(|at| changed.properties[at].1)
                .or(changed.replaced),
        };
        part.or(created).or(Some(changed.last))
    }
}

impl WrittenAt {
    /// Note that a node was created. The returned bytes, here and below, are
    /// what the note adds to the pending changes.
    pub(super) fn node_created(&mut self) {
        self.nodes.created.push(self.now);
    }

    pub(super) fn rel_created(&mut self) {
        self.rels.created.push(self.now);
    }

    pub(super) fn node_properties<'k>(
        &mut self,
        id: &EntityId,
        properties: impl IntoIterator<Item = &'k String>,
        replaced: bool,
    ) -> u64 {
        let span = self.now;
        span.map_or(0, |span| {
            self.nodes.write_properties(id, span, properties, replaced)
        })
    }

    pub(super) fn rel_properties<'k>(
        &mut self,
        id: &EntityId,
        properties: impl IntoIterator<Item = &'k String>,
        replaced: bool,
    ) -> u64 {
        let span = self.now;
        span.map_or(0, |span| {
            self.rels.write_properties(id, span, properties, replaced)
        })
    }

    pub(super) fn node_label(&mut self, id: &EntityId) -> u64 {
        let Some(span) = self.now else { return 0 };
        let (changed, added) = self.nodes.change(id, span);
        changed.labels = Some(span);
        added
    }

    /// Where the query wrote the part of the node that a refusal is about.
    pub(crate) fn node(&self, id: &EntityId, about: &About) -> Option<Span> {
        self.nodes.find(id, self.created_index.get(id), about)
    }

    /// The relationship counterpart of [`Self::node`].
    pub(crate) fn rel(&self, id: &EntityId, about: &About) -> Option<Span> {
        self.rels.find(id, self.created_index.get(id), about)
    }
}
