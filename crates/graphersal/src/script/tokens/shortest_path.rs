//! The `ShortestPath` token (`ShortestPath.target`, `ShortestPath.maxDistance`, ...): the option
//! keys of `shortest_path()`, set with the step-level `with()`.

use crate::script::*;

/// Scope marker that makes the dotted spelling `ShortestPath.target` resolve.
///
/// Mirrors [`ScriptWithOptions`]; the static module gives `ShortestPath::target`. No bare
/// constants. The token itself is [`crate::value::ShortestPath`], registered with Rhai as
/// `ShortestPath`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScriptShortestPath;

#[export_module]
#[allow(non_snake_case, non_upper_case_globals)]
pub(crate) mod ShortestPathModule {
    use crate::value::ShortestPath;
    use crate::value::literal::TokenLiteral;

    /// `ShortestPath.target`: the traversal that keeps the target vertices.
    pub const target: ShortestPath = ShortestPath::Target;
    /// `ShortestPath.edges`: the direction or edge traversal walked from a vertex.
    pub const edges: ShortestPath = ShortestPath::Edges;
    /// `ShortestPath.distance`: the edge property key (or edge traversal) of the weights.
    pub const distance: ShortestPath = ShortestPath::Distance;
    /// `ShortestPath.maxDistance`: the largest distance a path may have.
    pub const maxDistance: ShortestPath = ShortestPath::MaxDistance;
    /// `ShortestPath.includeEdges`: whether the paths hold the edges.
    pub const includeEdges: ShortestPath = ShortestPath::IncludeEdges;

    /// Printing
    #[rhai_fn(global, name = "to_string", name = "to_debug", pure)]
    pub fn to_string(option: &mut ShortestPath) -> String {
        option.token_literal()
    }

    /// Equality
    #[rhai_fn(global, name = "==", pure)]
    pub fn eq(left: &mut ShortestPath, right: ShortestPath) -> bool {
        *left == right
    }

    /// Inequality
    #[rhai_fn(global, name = "!=", pure)]
    pub fn ne(left: &mut ShortestPath, right: ShortestPath) -> bool {
        *left != right
    }
}
