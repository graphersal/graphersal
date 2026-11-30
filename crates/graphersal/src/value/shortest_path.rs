use std::fmt;

/// The Apache TinkerPop `ShortestPath` tokens: the option keys of the `shortest_path()` step,
/// set with the step-level `with()` modulator
/// ([`with_shortest_path`](crate::GraphTraversalSource::with_shortest_path) in Rust,
/// `.with(ShortestPath.target, __.has("name", "marko"))` in the Rhai DSL).
///
/// TinkerPop spells each key as a string (`"~tinkerpop.shortestPath.target"`, [`key`](Self::key));
/// the DSL takes that string as well.
///
/// - [`Target`](ShortestPath::Target): a traversal that keeps the target vertices (default: every
///   vertex is a target).
/// - [`Edges`](ShortestPath::Edges): a `Direction` or an edge traversal such as
///   `__.out_e("knows")` that yields the edges to walk from a vertex (default: `Direction.BOTH`).
/// - [`Distance`](ShortestPath::Distance): an edge property key (or an edge traversal) whose
///   number is the edge's weight (default: every edge counts 1; an edge without one counts 0, a
///   negative or non-numeric weight fails the query).
/// - [`MaxDistance`](ShortestPath::MaxDistance): the largest distance a path may have.
/// - [`IncludeEdges`](ShortestPath::IncludeEdges): whether the paths hold the edges between the
///   vertices (default `false`; `with(ShortestPath.includeEdges)` alone means `true`).
///
/// ```rust
/// use graphersal::prelude::*;
///
/// let graph = GraphSource::tinkerpop_modern();
/// let lock = graph.read();
/// let paths = lock
///     .traversal()
///     .v("1")
///     .shortest_path()
///     .with_shortest_path(ShortestPath::Target, __::has("name", "ripple"))
///     .to_list()
///     .unwrap();
/// assert_eq!(paths.len(), 1);
/// assert_eq!(ShortestPath::MaxDistance.key(), "~tinkerpop.shortestPath.maxDistance");
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ShortestPath {
    /// `ShortestPath.target`: the traversal that keeps the target vertices.
    Target,
    /// `ShortestPath.edges`: the direction or edge traversal walked from a vertex.
    Edges,
    /// `ShortestPath.distance`: the edge property key (or edge traversal) giving the weights.
    Distance,
    /// `ShortestPath.maxDistance`: the largest distance a path may have.
    MaxDistance,
    /// `ShortestPath.includeEdges`: whether the paths hold the edges.
    IncludeEdges,
}

impl ShortestPath {
    /// The TinkerPop member name (`target`, `edges`, `distance`, `maxDistance`,
    /// `includeEdges`).
    pub fn name(self) -> &'static str {
        match self {
            ShortestPath::Target => "target",
            ShortestPath::Edges => "edges",
            ShortestPath::Distance => "distance",
            ShortestPath::MaxDistance => "maxDistance",
            ShortestPath::IncludeEdges => "includeEdges",
        }
    }

    /// The TinkerPop configuration key (`"~tinkerpop.shortestPath.target"`, ...), the string
    /// TinkerPop's `ShortestPath.target` constant holds.
    pub fn key(self) -> &'static str {
        match self {
            ShortestPath::Target => "~tinkerpop.shortestPath.target",
            ShortestPath::Edges => "~tinkerpop.shortestPath.edges",
            ShortestPath::Distance => "~tinkerpop.shortestPath.distance",
            ShortestPath::MaxDistance => "~tinkerpop.shortestPath.maxDistance",
            ShortestPath::IncludeEdges => "~tinkerpop.shortestPath.includeEdges",
        }
    }

    /// The option of a TinkerPop configuration key ([`key`](Self::key)), `None` for any other
    /// string.
    pub fn from_key(key: &str) -> Option<ShortestPath> {
        Self::ALL.into_iter().find(|option| option.key() == key)
    }

    /// Every member, in TinkerPop's order (the DSL registers one getter per member).
    pub(crate) const ALL: [ShortestPath; 5] = [
        ShortestPath::Target,
        ShortestPath::Edges,
        ShortestPath::Distance,
        ShortestPath::MaxDistance,
        ShortestPath::IncludeEdges,
    ];
}

impl fmt::Display for ShortestPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ShortestPath.{}", self.name())
    }
}

#[cfg(test)]
mod tests {
    use super::ShortestPath;

    #[test]
    fn keys_round_trip() {
        for option in ShortestPath::ALL {
            assert_eq!(ShortestPath::from_key(option.key()), Some(option));
            assert!(option.key().ends_with(option.name()));
        }
        assert_eq!(
            ShortestPath::from_key("~tinkerpop.shortestPath.other"),
            None
        );
        assert_eq!(ShortestPath::Target.to_string(), "ShortestPath.target");
    }
}
