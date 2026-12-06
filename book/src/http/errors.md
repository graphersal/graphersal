# HTTP API Errors

<!-- Generated from crates/graphersal-session/src/problem.rs: do not edit by hand. Regenerate with GRAPHERSAL_UPDATE_BOOK=1 cargo test -p graphersal-session --lib problem -->

Every error answer of the HTTP API (the dev server, `graphersal --server`, and every host built on its engine) is a problem document of [RFC 9457](https://www.rfc-editor.org/rfc/rfc9457) with the media type `application/problem+json`:

```json
{"type": "https://graphersal.dev/http/errors.html#1001", "title": "Syntax error", "status": 400,
 "detail": "GQL syntax error at line 1, column 1: unexpected `RETRUN`", "code": 1001,
 "retryable": false, "help": "..."}
```

| Key | Meaning |
|---|---|
| `type` | this page and the code's anchor |
| `title` | the code's title: stable, a promise like the code (changed only in a minor release, with a note) |
| `status` | the HTTP status; every answer of a code has the same status |
| `detail` | what went wrong in this occurrence (free text) |
| `instance` | the occurrence, where known (a run) |
| `code` | the number below: test it instead of reading texts |
| `retryable` | whether the same request can succeed later; a `503` also sends `Retry-After` |
| `help` | how to fix it: free text that improves from release to release |
| `details` | structured data of the code, named in its row |

Codes are grouped by their thousands: `0001`-`0999` general and protocol, `1000` validation before execution, `2000` security, `3000` execution, `4000` persistence and durability, `5000` data integrity and schema, `6000` resources and limits, `7000` database state, `8000` transactions and `9000` administration (both reserved). The `x000` code of a group is its generic code: an error of the group without a more specific code. New codes may be added at any time; a code never changes its meaning. The sub-ranges `x500`-`x999` of each group and `9500`-`9999` belong to servers built on the engine (graphersal-server documents its own codes).

| Code | Name | Title | Status | Retryable | Meaning |
|---|---|---|---|---|---|
| <a id="0001"></a>`0001` | `internal_error` | Internal error | 500 | no | An unexpected failure. |
| <a id="0002"></a>`0002` | `malformed_json` | Malformed JSON body | 400 | no | The body is not valid JSON. |
| <a id="0003"></a>`0003` | `unsupported_media_type` | Unsupported media type | 415 | no | The body's media type is not accepted (`Content-Type: application/json`). |
| <a id="0004"></a>`0004` | `unknown_field` | Unknown field | 400 | no | The body or its options hold a key the endpoint does not know. |
| <a id="0005"></a>`0005` | `invalid_request_body` | Invalid request body | 400 | no | The body lacks a field, has one of the wrong type or is not an object; a malformed request header. |
| <a id="0006"></a>`0006` | `body_too_large` | Request body too large | 413 | no | The body is larger than the endpoint accepts. |
| <a id="0007"></a>`0007` | `unknown_endpoint` | Unknown endpoint | 404 | no | No endpoint at this path. |
| <a id="0008"></a>`0008` | `method_not_allowed` | Method not allowed | 405 | no | The endpoint does not answer this method. |
| <a id="0009"></a>`0009` | `endpoint_moved` | Endpoint served at another path | 404 | no | The endpoint is served under the other prefix (`/api/v1/` or `/api/ui/`). |
| <a id="0010"></a>`0010` | `feature_off` | Feature switched off | 404 | no | The feature behind the endpoint is switched off (MCP, the run administration). |
| <a id="0011"></a>`0011` | `invalid_query_parameter` | Invalid query parameter | 400 | no | A URL query parameter is missing or invalid. |
| <a id="0012"></a>`0012` | `not_found` | Not found | 404 | no | Nothing at this path. |
| <a id="1000"></a>`1000` | `invalid_request` | Invalid request | 400 | no | A request that cannot be served as asked. |
| <a id="1001"></a>`1001` | `syntax_error` | Syntax error | 400 | no | The query text does not parse (Rhai, GQL). GQL: `details.gqlstatus`, `details.line`, `details.column`. |
| <a id="1002"></a>`1002` | `unknown_function` | Unknown function | 400 | no | The query calls a function or step the DSL does not have. |
| <a id="1003"></a>`1003` | `gql_semantic_error` | Semantic error in the GQL query | 400 | no | The GQL query parses but means nothing (an unknown variable, a misplaced aggregate). |
| <a id="1004"></a>`1004` | `invalid_parameter` | Invalid parameter | 400 | no | A query parameter is invalid (name, reserved name, depth, value). |
| <a id="1005"></a>`1005` | `missing_parameter` | Missing parameter | 400 | no | The saved query needs a parameter the call does not give. |
| <a id="1006"></a>`1006` | `unknown_parameter` | Unknown parameter | 400 | no | The saved query does not declare a parameter the call gives. |
| <a id="1007"></a>`1007` | `invalid_argument` | Invalid argument | 400 | no | A parameter value does not fit its declaration. |
| <a id="1010"></a>`1010` | `unknown_saved_query` | Unknown saved query | 404 | no | No saved query of this name. |
| <a id="1011"></a>`1011` | `invalid_saved_query` | Invalid saved query | 400 | no | The saved query's definition is invalid. `details.errors`: `[{field, message}]`. |
| <a id="1012"></a>`1012` | `unknown_definition` | Unknown definition | 404 | no | No catalog definition (index, job, rule) of this name. |
| <a id="1020"></a>`1020` | `invalid_schema_document` | Invalid schema document | 400 | no | The schema document is not valid. |
| <a id="1030"></a>`1030` | `invalid_option` | Invalid option | 400 | no | An option is invalid, locked or above its ceiling. |
| <a id="1040"></a>`1040` | `invalid_definition` | Invalid definition | 400 | no | A definition has invalid fields. `details.errors`: `[{field, message}]`. |
| <a id="1041"></a>`1041` | `invalid_run_id` | Invalid run id | 400 | no | A run id is malformed, or a cancel lacks what identifies its runs. |
| <a id="1050"></a>`1050` | `invalid_traversal` | Invalid traversal | 400 | no | The traversal is built wrongly: a misplaced step or modulator, an undeclared step label. |
| <a id="2000"></a>`2000` | `forbidden` | Forbidden | 403 | no | A request refused for a security reason. |
| <a id="2004"></a>`2004` | `permission_denied` | Permission denied | 403 | no | The access policy denies the operation. |
| <a id="2005"></a>`2005` | `host_rejected` | Host not allowed | 403 | no | The `Host` header names no host the server answers for (DNS rebinding protection). |
| <a id="2006"></a>`2006` | `origin_rejected` | Cross-origin request refused | 403 | no | The `Origin` header names another site. |
| <a id="2007"></a>`2007` | `not_offered` | Not offered by this server | 403 | no | The server does not offer this endpoint or saved query (allow-list mode). |
| <a id="2008"></a>`2008` | `admin_token_invalid` | Admin token missing or invalid | 403 | no | The run administration's token is missing or wrong. |
| <a id="2009"></a>`2009` | `outside_file_root` | Path outside the file root | 403 | no | A path lies outside the server's file root. |
| <a id="2010"></a>`2010` | `read_only_request` | Request may only read | 403 | no | The request may only read (the host gave it read access) and it would write. |
| <a id="3000"></a>`3000` | `operation_failed` | Operation failed | 422 | no | An operation failed while it ran. |
| <a id="3001"></a>`3001` | `type_error` | Type error | 422 | no | A value of the wrong type for the operation. |
| <a id="3002"></a>`3002` | `property_not_found` | Property not found | 422 | no | A property the element does not have. |
| <a id="3003"></a>`3003` | `unsupported` | Not supported | 422 | no | A step, construct or operation that is not supported. |
| <a id="3004"></a>`3004` | `merge_vertex_unresolved` | Merge vertex unresolved | 422 | no | A `merge_v` whose vertex cannot be resolved. |
| <a id="3005"></a>`3005` | `invalid_merge` | Invalid merge | 422 | no | An invalid merge map or override. |
| <a id="3006"></a>`3006` | `element_not_found` | Element not found | 422 | no | A vertex or edge that does not exist. |
| <a id="3007"></a>`3007` | `arithmetic_error` | Arithmetic error | 422 | no | Overflow, division by zero, a failing `math()` expression. |
| <a id="3008"></a>`3008` | `invalid_value` | Invalid value | 422 | no | An invalid value for the operation (a JSON path, a pattern, a temporal value). |
| <a id="3009"></a>`3009` | `fail_step` | fail() step reached | 422 | no | The query reached a `fail()` step. |
| <a id="3010"></a>`3010` | `script_error` | Script error | 422 | no | Any other failure of a script. |
| <a id="3011"></a>`3011` | `embedder_error` | Embedder error | 422 | no | An embedding model or embedder failed or is missing. |
| <a id="3012"></a>`3012` | `file_error` | File error | 422 | no | A file a script reads or writes failed. |
| <a id="4000"></a>`4000` | `persistence_failed` | Persistence failed | 500 | no | A persistence failure. |
| <a id="4001"></a>`4001` | `storage_failed` | Storage failed | 500 | no | The storage or the file system failed. |
| <a id="4002"></a>`4002` | `disk_full` | Disk full | 507 | yes | The disk is full. |
| <a id="4003"></a>`4003` | `store_damaged` | Store damaged | 500 | no | The store is damaged or in maintenance mode. |
| <a id="4004"></a>`4004` | `commit_failed` | Commit failed | 500 | no | A commit could not be made durable (journal, sync). |
| <a id="4005"></a>`4005` | `rollback_failed` | Rollback failed | 500 | no | A rollback failed; the graph is poisoned until it is reopened. |
| <a id="4006"></a>`4006` | `store_locked` | Store locked | 409 | yes | Another process holds the store's lock. |
| <a id="4007"></a>`4007` | `unsupported_format` | Unsupported format | 500 | no | A format or version this release cannot read or write. |
| <a id="4008"></a>`4008` | `backup_failed` | Backup failed | 500 | no | A backup stopped on damage (of the store or of the copy). |
| <a id="5000"></a>`5000` | `data_conflict` | Data conflict | 409 | no | A data integrity conflict. |
| <a id="5001"></a>`5001` | `schema_violation` | Schema violation | 422 | no | A write the schema refuses. |
| <a id="5002"></a>`5002` | `existing_data_violates_schema` | Existing data violates the schema | 422 | no | The graph's existing data violates the schema. `details.groups`. |
| <a id="5003"></a>`5003` | `element_removed` | Element removed | 422 | no | The element was removed in the meantime. |
| <a id="5004"></a>`5004` | `duplicate_id` | Duplicate id | 409 | no | The id is already taken. |
| <a id="5005"></a>`5005` | `unique_violation` | Unique constraint violated | 409 | no | A unique index already holds the value. |
| <a id="5006"></a>`5006` | `derived_property` | Derived property | 422 | no | A write of a property a vector rule computes. |
| <a id="5007"></a>`5007` | `invalid_property_value` | Invalid property value | 422 | no | An invalid property value, property path or label. |
| <a id="5008"></a>`5008` | `commit_rejected` | Commit rejected | 409 | no | A commit hook vetoed the commit. |
| <a id="5009"></a>`5009` | `revision_mismatch` | Revision mismatch | 412 | no | `If-Match` names another revision than the current one. `details.current_revision`. |
| <a id="5010"></a>`5010` | `already_exists` | Already exists | 412 | no | `If-None-Match: *` and the document exists already. |
| <a id="5011"></a>`5011` | `definition_conflict` | Definition conflict | 409 | no | A definition conflicts with another one (or with the data, for a unique index). |
| <a id="5012"></a>`5012` | `vector_rule_failed` | Vector rule failed | 422 | no | A vector rule could not fill its property. |
| <a id="6000"></a>`6000` | `limit_exceeded` | Limit exceeded | 422 | no | A limit was reached. |
| <a id="6001"></a>`6001` | `cancelled` | Cancelled | 409 | no | The run was cancelled (Stop, a cancel request, a client that went away); a write rolled back. |
| <a id="6002"></a>`6002` | `timeout` | Timeout | 422 | no | The run took longer than its time budget. |
| <a id="6003"></a>`6003` | `memory_budget` | Memory budget exceeded | 422 | no | The memory budget was exceeded. |
| <a id="6004"></a>`6004` | `script_limit` | Script limit reached | 422 | no | A script or traversal limit was reached (operations, sizes, depth, repeats). |
| <a id="6005"></a>`6005` | `result_too_large` | Result too large | 422 | no | The result is larger than the request's or the host's limit. |
| <a id="6006"></a>`6006` | `busy` | Busy | 503 | yes | The host's job queue cannot take the request now. |
| <a id="6007"></a>`6007` | `too_many_definitions` | Too many definitions | 422 | no | Too many definitions of one kind. |
| <a id="6008"></a>`6008` | `too_many_connections` | Too many connections | 503 | yes | The server's connection limit is reached. |
| <a id="7000"></a>`7000` | `state_conflict` | State conflict | 409 | no | An operation the database's state does not allow. |
| <a id="7002"></a>`7002` | `loading` | Loading | 503 | yes | The database is still loading. |
| <a id="7003"></a>`7003` | `read_only` | Database is read-only | 409 | no | The database is read-only (its mode, a read-only store, a backup). |
| <a id="7004"></a>`7004` | `stopping` | Stopping | 503 | yes | The server is stopping. |
| <a id="7006"></a>`7006` | `not_saveable` | Nothing to save to | 409 | no | The graph has no source file to save to. |
| <a id="7007"></a>`7007` | `operation_running` | Operation running | 409 | yes | An operation running now conflicts (a backup, a job, a prune). |
| <a id="7008"></a>`7008` | `no_store` | No store | 409 | no | The endpoint needs a store and the graph is not served from one. |
| <a id="7009"></a>`7009` | `run_id_in_use` | Run id in use | 409 | no | A run with this run id is in flight already. |
