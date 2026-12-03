//! Change capture: the undo log of [`TraversalGraph`] read forward as a list of
//! [`Mutation`]s with before AND after values (`book/src/users_guide/transactions.md`).
//!
//! The log holds the before-values only (what rollback needs). The after-values are derived at
//! commit by walking the log backwards over a *shadow* of the touched elements: the shadow
//! starts as the graph's current state (the end of the unit) and each entry's inverse is
//! applied to the shadow, never to the graph. The after-value of an entry is the shadow's value
//! right before its inverse is applied. Nothing is recorded during the mutations themselves, so
//! a graph without capture pays nothing; the walk runs once per committed unit while capture is
//! on.
//!
//! The shadow copies nothing it can borrow (performance wave 3, stage E2): an element's state
//! at a position of the walk is a reference to a property map (the graph's stored one, or the
//! image of a drop entry), the chain of property restorations the walk has passed for it
//! (references to the undo entries' old values) and a reference to its labels. The value of a
//! key is the newest restoration of that key in the chain, else the map's. A whole property map
//! is built only where a mutation carries one (`AddVertex`, `AddEdge`): the map is cloned and
//! the chain applied to the clone in walk order, exactly as the restorations would have been
//! applied to a full copy. A stored map is never unshaped to answer a property entry.

use std::collections::HashMap;

use compact_str::CompactString;
use fnv::FnvBuildHasher;

use crate::graph::change::{EdgeState, ElementRef, Mutation, VertexState};
use crate::graph::definition::{Definition, DefinitionKind};
use crate::graph::schema::GraphSchema;
use crate::graph::undo::{EdgeImage, OldProperty, UndoEntry, restore_property};
use crate::graph::{EdgeIndex, TraversalGraph};
use crate::value::{ElementProperty, PropertyMap};

/// The end of a restoration chain.
const NO_RESTORE: usize = usize::MAX;

/// One property restoration the walk passed: before the entry, the element's property `key`
/// was `old`. `previous` is the restoration of the same element passed before this one
/// (`NO_RESTORE`: none).
struct Restore<'a> {
    key: &'a str,
    old: &'a OldProperty,
    previous: usize,
}

/// The property map of an element at one position of the walk: `base` (`None`: no map, read
/// as empty) with the restorations from `chain` on (the newest first) on top.
#[derive(Clone, Copy)]
struct Props<'a> {
    base: Option<&'a PropertyMap>,
    chain: usize,
}

impl<'a> Props<'a> {
    /// The map `base` as it is.
    fn of(base: Option<&'a PropertyMap>) -> Self {
        Self {
            base,
            chain: NO_RESTORE,
        }
    }

    /// The value of `key` here: the newest restoration of `key`, else the base map's.
    fn get(&self, key: &str, restores: &[Restore<'a>]) -> Option<ElementProperty> {
        let mut at = self.chain;
        while let Some(restore) = restores.get(at) {
            if restore.key == key {
                return restore.old.as_ref().map(|(_, value)| value.to_value());
            }
            at = restore.previous;
        }
        self.base.and_then(|map| map.get(key)).cloned()
    }

    /// Passes the restoration of `key` to `old`.
    fn restore(&mut self, key: &'a str, old: &'a OldProperty, restores: &mut Vec<Restore<'a>>) {
        let at = restores.len();
        restores.push(Restore {
            key,
            old,
            previous: self.chain,
        });
        self.chain = at;
    }

    /// The whole map here: a clone of the base with the restorations applied in walk order
    /// (the oldest restoration of the chain first), as [`restore_property`] restores a map.
    fn materialize(&self, restores: &[Restore<'a>]) -> PropertyMap {
        let mut map = self.base.cloned().unwrap_or_default();
        if self.chain == NO_RESTORE {
            return map;
        }
        let mut chain = Vec::new();
        let mut at = self.chain;
        while let Some(restore) = restores.get(at) {
            chain.push(restore);
            at = restore.previous;
        }
        for restore in chain.into_iter().rev() {
            let old = restore
                .old
                .as_ref()
                .map(|(position, value)| (*position, value.to_value()));
            restore_property(&mut map, restore.key, old);
        }
        map
    }
}

/// A vertex as the walk sees it at one position of the log.
#[derive(Clone, Copy)]
struct ShadowVertex<'a> {
    labels: &'a [CompactString],
    properties: Props<'a>,
}

/// Where the endpoint ids of an edge come from.
#[derive(Clone, Copy)]
enum Ends<'a> {
    /// The live edge in this slot (resolved only when an `AddEdge` needs them).
    Graph(EdgeIndex),
    /// A drop entry's image.
    Image(&'a EdgeImage),
}

/// An edge as the walk sees it at one position of the log.
#[derive(Clone, Copy)]
struct ShadowEdge<'a> {
    label: Option<&'a CompactString>,
    properties: Props<'a>,
    ends: Ends<'a>,
}

impl<'a> ShadowEdge<'a> {
    fn of(edge: &'a EdgeImage) -> Self {
        Self {
            label: edge.label.as_ref(),
            properties: Props::of(edge.properties.as_ref()),
            ends: Ends::Image(edge),
        }
    }
}

/// The touched elements and the schema at the current position of the backwards walk; `None`
/// means "absent there". An element is looked up in the graph on first touch.
struct Shadow<'a> {
    graph: &'a TraversalGraph,
    vertices: HashMap<&'a str, Option<ShadowVertex<'a>>, FnvBuildHasher>,
    edges: HashMap<&'a str, Option<ShadowEdge<'a>>, FnvBuildHasher>,
    schema: Option<GraphSchema>,
    definitions: HashMap<(DefinitionKind, CompactString), Option<Box<Definition>>>,
}

impl<'a> Shadow<'a> {
    /// A shadow with room for the elements `entries` can touch.
    fn new(graph: &'a TraversalGraph, entries: &[UndoEntry]) -> Self {
        let (mut vertices, mut edges) = (0usize, 0usize);
        for entry in entries {
            match entry {
                UndoEntry::AddedVertex { .. }
                | UndoEntry::VertexProperty { .. }
                | UndoEntry::VertexLabels { .. }
                | UndoEntry::CompletedStub { .. } => vertices += 1,
                UndoEntry::DroppedVertex { edges: dropped, .. } => {
                    vertices += 1;
                    edges = edges.saturating_add(dropped.len());
                }
                UndoEntry::AddedEdge { .. }
                | UndoEntry::DroppedEdge(_)
                | UndoEntry::EdgeProperty { .. }
                | UndoEntry::EdgeLabel { .. } => edges += 1,
                UndoEntry::Schema(_) | UndoEntry::Definition { .. } => {}
            }
        }
        Self {
            graph,
            vertices: HashMap::with_capacity_and_hasher(vertices, FnvBuildHasher::default()),
            edges: HashMap::with_capacity_and_hasher(edges, FnvBuildHasher::default()),
            schema: None,
            definitions: HashMap::new(),
        }
    }

    fn vertex(&mut self, id: &'a str) -> Option<&mut ShadowVertex<'a>> {
        let graph = self.graph;
        self.vertices
            .entry(id)
            .or_insert_with(|| {
                let vertex = graph.vertex_weight(graph.index.get_node(&graph.graph, id)?)?;
                Some(ShadowVertex {
                    labels: graph.labels.set(vertex.1),
                    properties: Props::of(Some(&vertex.2)),
                })
            })
            .as_mut()
    }

    fn edge(&mut self, id: &'a str) -> Option<&mut ShadowEdge<'a>> {
        let graph = self.graph;
        self.edges
            .entry(id)
            .or_insert_with(|| {
                let handle = graph.index.get_edge(&graph.graph, id)?;
                let edge = graph.edge_weight(handle)?;
                Some(ShadowEdge {
                    label: graph.labels.name(edge.1),
                    properties: Props::of(edge.2.as_ref()),
                    ends: Ends::Graph(handle.index()),
                })
            })
            .as_mut()
    }

    /// Marks a vertex absent and returns its state (the state right after it was added).
    fn take_vertex(&mut self, id: &'a str) -> Option<ShadowVertex<'a>> {
        self.vertex(id)?;
        self.vertices.insert(id, None).flatten()
    }

    /// Edge counterpart of [`Self::take_vertex`].
    fn take_edge(&mut self, id: &'a str) -> Option<ShadowEdge<'a>> {
        self.edge(id)?;
        self.edges.insert(id, None).flatten()
    }

    /// The endpoint ids of an edge.
    fn ends(&self, ends: Ends<'a>) -> Option<(&'a CompactString, &'a CompactString)> {
        match ends {
            Ends::Image(edge) => Some((&edge.source, &edge.target)),
            Ends::Graph(index) => {
                let graph = self.graph;
                let (from, to) = graph.graph.edge_endpoints(index)?;
                Some((
                    &graph.graph.node_weight(from)?.0,
                    &graph.graph.node_weight(to)?.0,
                ))
            }
        }
    }

    /// The definition of `kind` named `name` at the current position (`None`: absent there).
    fn definition(
        &mut self,
        kind: DefinitionKind,
        name: &CompactString,
    ) -> &mut Option<Box<Definition>> {
        let graph = self.graph;
        self.definitions
            .entry((kind, name.clone()))
            .or_insert_with(|| graph.definitions.get(kind, name).cloned().map(Box::new))
    }

    fn schema(&mut self) -> &mut GraphSchema {
        let graph = self.graph;
        self.schema
            .get_or_insert_with(|| graph.schema.read().clone())
    }
}

fn strings(labels: &[CompactString]) -> Vec<String> {
    labels.iter().map(|l| l.to_string()).collect()
}

fn edge_state(edge: &EdgeImage) -> EdgeState {
    EdgeState {
        label: edge.label.as_ref().map(|l| l.to_string()),
        out_id: edge.source.to_string(),
        in_id: edge.target.to_string(),
        properties: edge.properties.clone().unwrap_or_default(),
    }
}

/// The before-value an undo entry's old property holds.
fn old_value(old: &OldProperty) -> Option<ElementProperty> {
    old.as_ref().map(|(_, value)| value.to_value())
}

/// The mutation of one property entry: nothing when the property was absent before and after.
fn property_mutation(
    element: ElementRef,
    key: &str,
    before: Option<ElementProperty>,
    after: Option<ElementProperty>,
) -> Option<Mutation> {
    match (before, after) {
        (before, Some(after)) => Some(Mutation::SetProperty {
            element,
            key: key.to_string(),
            before,
            after,
        }),
        (Some(before), None) => Some(Mutation::RemoveProperty {
            element,
            key: key.to_string(),
            before,
        }),
        (None, None) => None,
    }
}

impl TraversalGraph {
    /// The mutations recorded in the undo log from position `from` on (`0`: the whole log, the
    /// outermost unit), in execution order (see the module docs). The walk starts at the
    /// current state and only goes back to `from`, so a suffix (a savepoint, a nested dry run)
    /// derives exactly its own mutations.
    pub(crate) fn derive_mutations_since(&self, from: usize) -> Vec<Mutation> {
        let entries = self.undo.entries();
        let entries = entries.get(from..).unwrap_or_default();
        let mut shadow = Shadow::new(self, entries);
        let mut restores: Vec<Restore<'_>> = Vec::new();
        // Built newest first, reversed at the end: every multi-mutation entry pushes its
        // mutations in reverse forward order.
        let mut out: Vec<Mutation> = Vec::with_capacity(entries.len());
        // Stubs completed in the walked range: their state right after the completion, which
        // their `AddVertex` reports (a stub never shows in a change set).
        let mut completed: HashMap<&str, ShadowVertex<'_>, FnvBuildHasher> = HashMap::default();
        for entry in entries.iter().rev() {
            match entry {
                UndoEntry::CompletedStub { id } => match shadow.vertex(id) {
                    Some(vertex) => {
                        completed.insert(id, *vertex);
                        *vertex = ShadowVertex {
                            labels: &[],
                            properties: Props::of(None),
                        };
                    }
                    None => tracing::error!(%id, "capture: completed stub not found"),
                },
                UndoEntry::AddedVertex { id, .. } => match shadow
                    .take_vertex(id)
                    .map(|stub| completed.remove(id.as_str()).unwrap_or(stub))
                {
                    Some(vertex) => out.push(Mutation::AddVertex {
                        id: id.to_string(),
                        labels: strings(vertex.labels),
                        properties: vertex.properties.materialize(&restores),
                    }),
                    None => tracing::error!(%id, "capture: added vertex not found"),
                },
                UndoEntry::AddedEdge { id, .. } => match shadow
                    .take_edge(id)
                    .and_then(|edge| Some((edge, shadow.ends(edge.ends)?)))
                {
                    Some((edge, (source, target))) => out.push(Mutation::AddEdge {
                        id: id.to_string(),
                        label: edge.label.map(|l| l.to_string()),
                        out_id: source.to_string(),
                        in_id: target.to_string(),
                        properties: edge.properties.materialize(&restores),
                    }),
                    None => tracing::error!(%id, "capture: added edge not found"),
                },
                UndoEntry::DroppedVertex { vertex, edges } => {
                    // Forward order: the cascaded edge drops in removal order, then the vertex.
                    out.push(Mutation::DropVertex {
                        id: vertex.id.to_string(),
                        before: VertexState {
                            labels: strings(&vertex.labels),
                            properties: vertex.properties.clone(),
                        },
                    });
                    shadow.vertices.insert(
                        &vertex.id,
                        Some(ShadowVertex {
                            labels: &vertex.labels,
                            properties: Props::of(Some(&vertex.properties)),
                        }),
                    );
                    for edge in edges.iter().rev() {
                        out.push(Mutation::DropEdge {
                            id: edge.id.to_string(),
                            before: edge_state(edge),
                        });
                        shadow.edges.insert(&edge.id, Some(ShadowEdge::of(edge)));
                    }
                }
                UndoEntry::DroppedEdge(edge) => {
                    out.push(Mutation::DropEdge {
                        id: edge.id.to_string(),
                        before: edge_state(edge),
                    });
                    shadow.edges.insert(&edge.id, Some(ShadowEdge::of(edge)));
                }
                UndoEntry::VertexProperty { id, key, old } => {
                    let Some(vertex) = shadow.vertex(id) else {
                        tracing::error!(%id, "capture: vertex of a property write not found");
                        continue;
                    };
                    let after = vertex.properties.get(key, &restores);
                    vertex.properties.restore(key, old, &mut restores);
                    out.extend(property_mutation(
                        ElementRef::vertex(id.as_str()),
                        key,
                        old_value(old),
                        after,
                    ));
                }
                UndoEntry::EdgeProperty {
                    id,
                    key,
                    old,
                    map_was_none,
                } => {
                    let Some(edge) = shadow.edge(id) else {
                        tracing::error!(%id, "capture: edge of a property write not found");
                        continue;
                    };
                    let after = edge.properties.get(key, &restores);
                    if *map_was_none {
                        edge.properties = Props::of(None);
                    } else {
                        edge.properties.restore(key, old, &mut restores);
                    }
                    out.extend(property_mutation(
                        ElementRef::edge(id.as_str()),
                        key,
                        old_value(old),
                        after,
                    ));
                }
                UndoEntry::VertexLabels { id, old } => {
                    let Some(vertex) = shadow.vertex(id) else {
                        tracing::error!(%id, "capture: vertex of a label change not found");
                        continue;
                    };
                    let after = std::mem::replace(&mut vertex.labels, old.as_slice());
                    // Forward order: removals, then additions.
                    for label in after.iter().filter(|l| !old.contains(l)).rev() {
                        out.push(Mutation::AddLabel {
                            id: id.to_string(),
                            label: label.to_string(),
                        });
                    }
                    for label in old.iter().filter(|l| !after.contains(l)).rev() {
                        out.push(Mutation::RemoveLabel {
                            id: id.to_string(),
                            label: label.to_string(),
                        });
                    }
                }
                UndoEntry::EdgeLabel { id, old } => {
                    let Some(edge) = shadow.edge(id) else {
                        tracing::error!(%id, "capture: edge of a label change not found");
                        continue;
                    };
                    let after = std::mem::replace(&mut edge.label, old.as_ref());
                    match after {
                        Some(after) => out.push(Mutation::SetEdgeLabel {
                            id: id.to_string(),
                            before: old.as_ref().map(|l| l.to_string()),
                            after: after.to_string(),
                        }),
                        None => tracing::error!(%id, "capture: edge label change to no label"),
                    }
                }
                UndoEntry::Schema(old) => {
                    let after = std::mem::replace(shadow.schema(), (**old).clone());
                    out.push(Mutation::SetSchema {
                        before: old.clone(),
                        after: Box::new(after),
                    });
                }
                UndoEntry::Definition { kind, name, old } => {
                    let after = std::mem::replace(shadow.definition(*kind, name), old.clone());
                    out.push(Mutation::SetDefinition {
                        kind: *kind,
                        name: name.to_string(),
                        before: old.clone(),
                        after,
                    });
                }
            }
        }
        out.reverse();
        // A change set holds logical values only (D5, D10): compressed strings of the undo log
        // and the shadow are decompressed here.
        out.iter_mut().for_each(Mutation::make_logical);
        out
    }
}
