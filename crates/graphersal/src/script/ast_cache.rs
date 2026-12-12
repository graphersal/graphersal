//! The per-thread cache of compiled scripts (perf wave 3 E4, roadmap F.1): what the `eval_*`
//! entries would otherwise parse again on every call. A host that binds its values as
//! parameters (`eval_value_with_limits(graph, script, params, ..)`, the Python binding's
//! `execute(script, params)`) sends the same text again and again; with the cache it is parsed
//! once per thread.
//!
//! The key is the script text plus every engine setting the parser or Rhai's compile-time
//! optimizer reads ([`ParseSettings`]): the string, array and map size limits (a literal past
//! one is a parse error, and the optimizer folds a constant string operation only within the
//! string limit), the expression depths, the function count limit, the optimization level and
//! the language options. Nothing else that varies between calls reaches the compiled form:
//!
//! - the DSL registrations are built once per thread from the same code (`register/registry.rs`
//!   `SHARED`) and the keyword-token rewriting is the same closure on every engine
//!   (`engine.rs`); function calls, saved queries (`g.query(..)` reads the catalog when it
//!   runs, and compiles the body through its own cache, `saved_query.rs` `COMPILED`), GQL texts,
//!   parameters, the graph, the authorizer, the presets, the clock and the run-time limits
//!   (operations, call levels) are all read when the AST runs;
//! - the scope reaches the optimizer in two ways only, and a scope that does either bypasses
//!   the cache: a scope CONSTANT is folded into the AST (the `eval_*` scopes hold none: the
//!   tokens are plain variables, see `scope_with_access`), and a scope variable named like a
//!   variable of a global module (the visualizer formats `Json`, `Table`, ..., which the
//!   optimizer otherwise folds as constants) shadows it. Every other scope variable, the bound
//!   parameters included, leaves the compiled form as it is.
//!
//! Not cached: a text that fails to compile (its error is raised again on the next call, by
//! compiling again) and a text longer than [`MAX_CACHED_TEXT`]. One cache per thread (Rhai's
//! AST is not `Send`), like the compiled saved-query bodies and the GQL plan cache: no lock, each
//! worker thread warms its own entries. It holds at most
//! [`crate::exec::query_cache_capacity`] texts (256 unless the host sets it, at run time) and
//! evicts the least recently used one when full (`query_cache.rs`); a text compiled under other
//! settings replaces its entry. Every lookup of a
//! cacheable text emits a `trace` event (target `graphersal::script::ast_cache`, field `hit`).

use std::cell::RefCell;
use std::rc::Rc;

use crate::query_cache::Lru;
use rhai::{AST, Dynamic, Engine, EvalAltResult, OptimizationLevel, Scope};

/// How many compiled scripts one thread keeps by default (the GQL plan cache's capacity,
/// decided 2026-12-04); [`crate::exec::set_query_cache_capacity`] changes it at run time.
#[cfg(test)]
pub(crate) const CACHE_CAPACITY: usize = crate::query_cache::DEFAULT_CAPACITY;

/// The longest script text (in bytes) the cache keeps; a longer one is compiled on every call.
/// Equal to the GQL plan cache's `MAX_CACHED_TEXT` (decided 2026-12-04; test
/// `the_text_bound_equals_the_gql_cache_bound`).
pub(crate) const MAX_CACHED_TEXT: usize = 16 * 1024;

/// Every engine setting the compiled form of a text depends on (module docs).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct ParseSettings {
    max_string_size: usize,
    max_array_size: usize,
    max_map_size: usize,
    max_expr_depth: usize,
    max_function_expr_depth: usize,
    max_functions: usize,
    optimization_level: OptimizationLevel,
    language: u16,
}

impl ParseSettings {
    fn of(engine: &Engine) -> Self {
        let flags = [
            engine.allow_if_expression(),
            engine.allow_switch_expression(),
            engine.allow_loop_expressions(),
            engine.allow_statement_expression(),
            engine.allow_anonymous_fn(),
            engine.allow_looping(),
            engine.allow_shadowing(),
            engine.strict_variables(),
            engine.fail_on_invalid_map_property(),
            engine.fast_operators(),
        ];
        let language = flags
            .iter()
            .enumerate()
            .fold(0u16, |bits, (at, on)| bits | (u16::from(*on) << at));
        Self {
            max_string_size: engine.max_string_size(),
            max_array_size: engine.max_array_size(),
            max_map_size: engine.max_map_size(),
            max_expr_depth: engine.max_expr_depth(),
            max_function_expr_depth: engine.max_function_expr_depth(),
            max_functions: engine.max_functions(),
            optimization_level: engine.optimization_level(),
            language,
        }
    }
}

/// One cached script: the settings it was compiled under and its AST.
struct Entry {
    settings: ParseSettings,
    ast: Rc<AST>,
}

thread_local! {
    /// The compiled scripts of this thread, by text.
    static COMPILED: RefCell<Lru<Entry>> = RefCell::new(Lru::default());
    /// The variables of this thread's global modules (`register::global_module_variables`).
    static GLOBAL_VARIABLES: Box<[Box<str>]> = crate::script::register::global_module_variables()
        .into_iter()
        .map(String::into_boxed_str)
        .collect();
}

/// Whether a scope variable `name` shadows a variable of a global module (module docs).
fn shadows_global(name: &str) -> bool {
    GLOBAL_VARIABLES.with(|names| names.iter().any(|global| &**global == name))
}

/// Evaluates `script` on `engine` in `scope` exactly as `engine.eval_with_scope(scope, script)`
/// does (the same compile, the same errors), with the compiled form taken from this thread's
/// cache when the same text was compiled under the same settings before.
pub(crate) fn eval_with_scope(
    engine: &Engine,
    scope: &mut Scope<'_>,
    script: &str,
) -> Result<Dynamic, Box<EvalAltResult>> {
    let ast = compiled(engine, scope, script)?;
    engine.eval_ast_with_scope::<Dynamic>(scope, &ast)
}

/// The compiled form of `script` for `engine` and `scope`: cached, or compiled (and kept when
/// it may be).
fn compiled(
    engine: &Engine,
    scope: &Scope<'_>,
    script: &str,
) -> Result<Rc<AST>, Box<EvalAltResult>> {
    let cacheable = script.len() <= MAX_CACHED_TEXT
        && !scope
            .iter_raw()
            .any(|(name, constant, _)| constant || shadows_global(name));
    if !cacheable {
        return compile(engine, scope, script).map(Rc::new);
    }
    let settings = ParseSettings::of(engine);
    let hit = COMPILED.with(|cache| {
        cache
            .borrow_mut()
            .get(script)
            .filter(|entry| entry.settings == settings)
            .map(|entry| entry.ast.clone())
    });
    #[cfg(test)]
    stats::count(if hit.is_some() {
        stats::Event::Hit
    } else {
        stats::Event::Miss
    });
    // A host's own diagnostics (and the tests of the crates above this one) see the cache work
    // through this event; without a subscriber that wants it, it costs a cached level check.
    tracing::trace!(hit = hit.is_some(), "compiled script cache");
    if let Some(ast) = hit {
        return Ok(ast);
    }
    let ast = Rc::new(compile(engine, scope, script)?);
    COMPILED.with(|cache| {
        cache.borrow_mut().insert(
            script,
            Entry {
                settings,
                ast: ast.clone(),
            },
            crate::query_cache::capacity(),
        );
    });
    Ok(ast)
}

/// The compile of `eval_with_scope`: the scope's constants feed the optimizer, the engine's
/// optimization level applies.
fn compile(engine: &Engine, scope: &Scope<'_>, script: &str) -> Result<AST, Box<EvalAltResult>> {
    #[cfg(test)]
    stats::count(stats::Event::Compile);
    Ok(engine.compile_with_scope(scope, script)?)
}

/// The number of texts this thread holds (tests).
#[cfg(test)]
pub(crate) fn len() -> usize {
    COMPILED.with(|cache| cache.borrow().len())
}

/// Empties this thread's cache (tests).
#[cfg(test)]
pub(crate) fn clear() {
    COMPILED.with(|cache| cache.borrow_mut().clear());
}

/// Per-thread counters of cache events (tests).
#[cfg(test)]
pub(crate) mod stats {
    use std::cell::Cell;

    /// A cache event.
    #[derive(Clone, Copy)]
    pub(crate) enum Event {
        /// A cacheable text found with the same settings.
        Hit,
        /// A cacheable text not found (or found with other settings).
        Miss,
        /// A compile (a miss, an uncacheable text).
        Compile,
    }

    thread_local! {
        static COUNTS: Cell<[u64; 3]> = const { Cell::new([0; 3]) };
    }

    pub(crate) fn count(event: Event) {
        COUNTS.with(|counts| {
            let mut all = counts.get();
            all[event as usize] += 1;
            counts.set(all);
        });
    }

    /// `[hits, misses, compiles]` of this thread so far.
    pub(crate) fn get() -> [u64; 3] {
        COUNTS.with(Cell::get)
    }
}

#[cfg(test)]
mod tests;
