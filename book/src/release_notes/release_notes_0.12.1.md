# Release 0.12.1 (unreleased)

A patch release of the 0.12 line. It changes how Graphersal labels itself and adds one run-time
setting. Nothing here breaks existing code, data or clients; formats are untouched.

## Added

- `exec::set_query_cache_capacity` / `query_cache_capacity`: the size of the per-thread caches of compiled scripts and prepared GQL queries (256 by default) changes at run time, `0` turns them off; a full cache now evicts the least recently used text instead of emptying itself ([the query text caches](../users_guide/resource_limits.md#the-query-text-caches)).

## Changed

- Graphersal and GQL are no longer labelled experimental; items without a compatibility promise say so plainly (the [Compatibility Policy](../compatibility.md) lists them: the `GraphStorage` trait and its facade, `LayeredGraph`, the internal crates and the HTTP endpoints only the playground uses).
