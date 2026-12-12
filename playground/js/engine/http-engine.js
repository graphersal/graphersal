// The engine over HTTP: a Graphersal host, recognized by `GET /api/info` `api`
// (`isEngineInfo`): the DEV server of the CLI (`graphersal --graph <src> --server`, see the book
// page "Dev Server and MCP"; DEV mode, unstable, local only; `info().dev`) or another host built
// on graphersal-serve. It implements the interface of
// engine.js with one request per method; the server answers every method with the structure the
// WebAssembly engine returns (both run the same Rust session code, crate graphersal-session).
//
// Differences to the WebAssembly engine, by design:
// - the server serves ONE graph, the one it was started with: `listSampleGraphs()` is empty and
//   `loadGraph()` rejects (the UI hides the graph choice in this mode);
// - `stop(runId)` cancels the query on the server (`POST /api/cancel`): the run `runId` given to
//   `execute` (or, without one, every run of this page); it stops at its next check, or at once
//   when it still waits for the server, and rolls back; nothing restarts and no other page's
//   or AI Chat's query is touched;
// - `saveToSource()` writes the graph back to its `--graph` file (`info().saveable`);
// - on a Store directory (`--graph <dir>`, `info().store`): every commit is persisted, and
//   `storeInfo()`, `checkpoint(name)`, `mark(name)` and `snapshotUrl(commit)` (a `.gsnap`
//   download of a stored snapshot) drive the Store menu, and so do its time-travel actions on a
//   target (`{commit}`, `{mark}`, `{time}`): `openView`/`closeView` (a read-only view of a past
//   state), `fork`, `rollback`, and the attic (`atticChanges`, `atticRestore`, `atticFork`,
//   `atticRemove`);
// - every request names this page (`X-Graphersal-Client`, one id per page load), so the server's
//   change feed (`changes()`, `GET /api/changes`) tells this page's own changes from those of
//   another tab or of an AI agent over MCP (`info().mcp`: the server was started with `--mcp`);
// - the AI Chat (`info().ai`: the server was started with `--ai FILE`, not covered by the compatibility policy): the
//   `ai*` methods drive `/api/ai/conversations*` (js/ai-chat.js); the agent runs in the server;
// - a host page may add request headers (not covered by the compatibility policy), e.g. `Authorization: Bearer <token>`
//   for a server that requires a token: a classic script that runs before the playground's
//   modules sets `window.GRAPHERSAL_ENGINE = {headers: {...}}`; it is read ONCE, when the engine
//   is detected (`hostHeaders`), and every request of this engine carries the headers (the
//   engine's own headers win on a clash). The values are never logged nor put into a URL; with
//   host headers `snapshotUrl` answers null (a plain link cannot carry a header, so the Store
//   menu hides those download links). Unused, nothing changes.
// - a host that requires a login (not covered by the compatibility policy): an API answer `401` whose JSON body names a
//   same-origin login path (a problem document with `details.login`, e.g. `"/"`) sends the page there with a
//   return path (`?next=<pathname+search>`, `loginRedirect`), from `probe` (instead of falling
//   back to the WebAssembly playground) and from every request; a 401 without `login` (a host's
//   own token filter) is an error as before.

import { Engine } from './engine.js';
import { newClientId } from '../change-feed.js';
import { packGraphView } from '../graph-data.js';
import { adminRunsOf } from '../admin-runs.js';

/**
 * The API ids of the HTTP API this engine speaks: a Graphersal host names its API in every
 * `GET /api/info` answer (`api`, graphersal-serve's `API`). The number is the API's major
 * version; a breaking API change bumps it.
 */
export const PROTOCOLS = Object.freeze(['graphersal-database/1']);

/**
 * Whether a `GET /api/info` answer comes from a Graphersal host this engine talks to: it names a
 * API id of `PROTOCOLS` (`api: 'graphersal-database/1'`), whatever host it is (the CLI's dev server,
 * a multi-database server, a third-party host built on graphersal-serve). The host's name
 * (`server.name`) only names it: it never decides. An answer without `api` (a static file server,
 * an older host) is no engine; the WebAssembly playground is used then.
 * @param {*} info
 */
export function isEngineInfo(info) {
  if (!info || typeof info !== 'object' || Array.isArray(info)) return false;
  return typeof info.api === 'string' && PROTOCOLS.includes(info.api);
}

/**
 * The login target of a host's answer, or null: `response` a 401 whose problem `body` has `details.login`,
 * a path of the page's own origin (starts with `/`, not `//`, no backslash, control character
 * or space; resolved against `location` it keeps its origin) that is not the page's own path
 * (no loop). The target is `login` plus `next=<pathname+search>` of `location` (`?next=`, or
 * `&next=` when `login` has a query already). Pure: `loginRedirect` navigates.
 * @param {{status: number}|null} response
 * @param {*} body  The parsed JSON body (null when it was none).
 * @param {{href: string, origin?: string, pathname: string, search: string}|null} location
 * @returns {string|null}
 */
export function loginTarget(response, body, location) {
  if (!response || response.status !== 401) return null;
  if (!location || typeof location.href !== 'string') return null;
  if (!body || typeof body !== 'object' || Array.isArray(body)) return null;
  // A problem document carries it in `details` (RFC 9457 extensions), an older host at the top.
  const login = body.details && body.details.login;
  if (typeof login !== 'string' || !login.startsWith('/') || login.startsWith('//')) return null;
  if (/[\\\s\u0000-\u001f\u007f]/.test(login)) return null;
  let url;
  try {
    url = new URL(login, location.href);
  } catch (err) {
    return null;
  }
  const origin = typeof location.origin === 'string' ? location.origin : new URL(location.href).origin;
  if (url.origin !== origin) return null;
  if (url.pathname === location.pathname) return null;
  const here = `${location.pathname || '/'}${location.search || ''}`;
  const hash = login.indexOf('#');
  const path = hash < 0 ? login : login.slice(0, hash);
  const fragment = hash < 0 ? undefined : login.slice(hash + 1);
  const joiner = path.includes('?') ? '&' : '?';
  const target = `${path}${path.endsWith('?') || path.endsWith('&') ? '' : joiner}next=${encodeURIComponent(here)}`;
  return fragment === undefined ? target : `${target}#${fragment}`;
}

/**
 * Sends the page to the host's login page when `response` is a 401 naming one (`loginTarget`):
 * `location.assign(target)`; answers the target, or null when nothing happened (the caller then
 * reports the error as before). `location` defaults to the page's (`globalThis.location`; none
 * in Node, so nothing happens there unless a test passes one).
 * @param {{status: number}|null} response
 * @param {*} body
 * @param {{href: string, pathname: string, search: string, assign: Function}} [location]
 * @returns {string|null}
 */
export function loginRedirect(response, body, location = globalThis.location) {
  const target = loginTarget(response, body, location);
  if (target === null || typeof location.assign !== 'function') return null;
  location.assign(target);
  return target;
}

/**
 * Whether `body` is a problem document of the HTTP API (RFC 9457, `application/problem+json`):
 * an object with a numeric `code` and a `detail`.
 */
export function isProblem(body) {
  return !!body && typeof body === 'object' && !Array.isArray(body)
    && typeof body.code === 'number' && typeof body.detail === 'string';
}

/**
 * The text of a failed answer: a problem's `detail` and its `help` on the next line; the
 * `error` of another host's JSON (a host's own `{error}` answer); else null.
 */
export function errorText(body) {
  if (isProblem(body)) return body.help ? `${body.detail}\n${body.help}` : body.detail;
  if (body && typeof body === 'object' && typeof body.error === 'string') return body.error;
  return null;
}

/**
 * The in-band failure answer (`{ok: false, error, errors?, code}`) of a problem document, the form
 * the WebAssembly engine answers for the same call.
 */
export function inBandOf(problem) {
  const answer = { ok: false, error: errorText(problem), code: problem.code };
  const errors = problem.details && problem.details.errors;
  if (Array.isArray(errors)) answer.errors = errors;
  return answer;
}

/** A body text as JSON, or null when it is none. */
function jsonOrNull(text) {
  try {
    return text ? JSON.parse(text) : null;
  } catch (err) {
    return null;
  }
}

/** The playground root (the directory of index.html): the dev server serves it at `/`. */
const DEFAULT_BASE = new URL('../../', import.meta.url);

/** The global a host page sets before the playground's modules run (see the header). */
export const HOST_CONFIG_GLOBAL = 'GRAPHERSAL_ENGINE';

/** A header name: an HTTP token (RFC 9110). */
const HEADER_NAME = /^[!#$%&'*+.^_`|~0-9A-Za-z-]+$/;

/** Headers the engine sets itself; a host cannot replace them. */
const OWN_HEADERS = Object.freeze(['accept', 'content-type', 'x-graphersal-client']);

/**
 * The request headers a host asks for (`config.headers`, `config` being
 * `window.GRAPHERSAL_ENGINE` unless given): a frozen copy of the valid entries and the problems of
 * the others. An entry is valid when its name is an HTTP token not set by the engine itself
 * (`Accept`, `Content-Type`, `X-Graphersal-Client`) and its value a string without line breaks.
 * A problem names the header, never its value (a value can be a secret).
 * @param {*} [config]
 * @returns {{headers: Readonly<Object<string,string>>, problems: string[]}}
 */
export function hostHeaders(config = globalThis[HOST_CONFIG_GLOBAL]) {
  const headers = {};
  const problems = [];
  if (config === undefined || config === null) return { headers: Object.freeze(headers), problems };
  if (typeof config !== 'object' || Array.isArray(config)) {
    return { headers: Object.freeze(headers), problems: [`window.${HOST_CONFIG_GLOBAL} must be an object`] };
  }
  const given = config.headers;
  if (given === undefined || given === null) return { headers: Object.freeze(headers), problems };
  if (typeof given !== 'object' || Array.isArray(given)) {
    return { headers: Object.freeze(headers), problems: [`window.${HOST_CONFIG_GLOBAL}.headers must be an object of header names and texts`] };
  }
  for (const [name, value] of Object.entries(given)) {
    if (!HEADER_NAME.test(name)) {
      problems.push(`the header name ${JSON.stringify(name)} is not valid`);
    } else if (OWN_HEADERS.includes(name.toLowerCase())) {
      problems.push(`the header ${name} is set by the engine itself`);
    } else if (typeof value !== 'string' || /[\r\n\0]/.test(value)) {
      problems.push(`the header ${name} must be a text without line breaks`);
    } else {
      headers[name] = value;
    }
  }
  return { headers: Object.freeze(headers), problems };
}

/** The header that carries the run administration's token (graphersal-serve `api/admin.rs`). */
export const ADMIN_TOKEN_HEADER = 'X-Graphersal-Admin-Token';

/** The run administration's token as request headers (none without one). */
function adminTokenHeader(token) {
  const text = typeof token === 'string' ? token.trim() : '';
  return text ? { [ADMIN_TOKEN_HEADER]: text } : {};
}

/** The host headers of the page, read once; problems warned by header name only. */
function readHostHeaders() {
  const { headers, problems } = hostHeaders();
  if (problems.length && typeof console !== 'undefined') {
    console.warn(`window.${HOST_CONFIG_GLOBAL}: ${problems.join('; ')} (ignored)`);
  }
  return headers;
}

/** A schema or patch as JSON text: objects are serialized, strings pass unchanged. */
function asJson(value) {
  return typeof value === 'string' ? value : JSON.stringify(value);
}

/**
 * The endpoints only Graphersal's own UI uses (graphersal-serve `api/version.rs` `class_of`,
 * `openapi-ui.json`): served under `api/ui/`; every other endpoint is public, under `api/v1/`.
 * The AI Chat's `ai/...` endpoints are UI endpoints too.
 */
export const UI_ENDPOINTS = Object.freeze(new Set([
  'graph-view', 'graph-filter-query', 'neighbourhood', 'sample', 'meta-graph', 'layout',
  'layout/step', 'layout/cancel', 'completions', 'token-values', 'execute', 'element',
  'element/edit', 'element/update', 'element/labels', 'element/create', 'element/delete',
  'schema', 'schema/view', 'queries/preview', 'queries/call-text',
]));

/**
 * The request path of an engine call relative to `api/`: `endpoint` (with its query, e.g.
 * `graph-view?maxNodes=3`) under `v1/` (public) or `ui/` (UI-internal). The unversioned
 * `api/<endpoint>` aliases were removed in graphersal-serve 0.12; only `api/info` (the
 * version-neutral discovery endpoint, read by `probe`) is unversioned.
 * @param {string} endpoint
 */
export function apiPath(endpoint) {
  const name = endpoint.split('?')[0];
  const ui = UI_ENDPOINTS.has(name) || name === 'ai' || name.startsWith('ai/');
  return (ui ? 'ui/' : 'v1/') + endpoint;
}

/** A layout status of the server with its `positions` array as a Float32Array. */
export function withPositions(status) {
  if (status && Array.isArray(status.positions)) status.positions = Float32Array.from(status.positions);
  return status;
}

export class HttpEngine extends Engine {
  /**
   * @param {Object} info  The answer of `GET /api/info`.
   * @param {{base?: URL|string, fetch?: Function, headers?: Object<string,string>}} [options]
   *   `base`: the server root; `fetch`: the fetch implementation (tests pass a fake);
   *   `headers`: the host's request headers (default: `window.GRAPHERSAL_ENGINE.headers`, read
   *   now; checked by `hostHeaders`).
   */
  constructor(info, options = {}) {
    super();
    this.base = new URL('api/', options.base || DEFAULT_BASE);
    this.fetch = options.fetch || globalThis.fetch.bind(globalThis);
    /** The host's headers, sent with every request (never logged). */
    this.hostHeaders = options.headers !== undefined
      ? hostHeaders({ headers: options.headers }).headers
      : readHostHeaders();
    this.serverInfo = info;
    this.graph = null;
    this.stopRequested = false;
    /** This page's id in the server's change feed. */
    this.clientId = options.clientId || newClientId();
    /** The page's location for `loginRedirect` (tests pass a fake; default the page's). */
    this.location = options.location || globalThis.location;
  }

  /** The URL of the engine call `endpoint` (relative to `api/`, query included): `apiPath`. */
  url(endpoint) {
    return new URL(apiPath(endpoint), this.base);
  }

  /** On a 401 naming a login page: goes there (`loginRedirect`); the target or null. */
  loginRedirect(response, body) {
    return loginRedirect(response, body, this.location);
  }

  /**
   * Fetches `GET api/info` of the serving origin once: `{info, fetch, headers}` (`info` the
   * parsed JSON object, whatever server sent it), or null when there is no JSON answer (a static
   * file server answers 404 or HTML). `fromProbe` builds the engine from it. A 401 naming a
   * login page (`loginRedirect`) sends the page there and answers `{redirect: target}` (no
   * engine, and no WebAssembly fallback either: the page is leaving); a 401 without one answers
   * null as before.
   * @param {{base?: URL|string, fetch?: Function, headers?: Object<string,string>, location?: Object}} [options]
   * @returns {Promise<{info: Object, fetch: Function, headers: Object<string,string>}|{redirect: string}|null>}
   */
  static async probe(options = {}) {
    const fetchImpl = options.fetch || (typeof fetch === 'function' ? fetch.bind(globalThis) : null);
    if (!fetchImpl) return null;
    const headers = options.headers !== undefined
      ? hostHeaders({ headers: options.headers }).headers
      : readHostHeaders();
    try {
      // `GET /api/info` is the version-neutral discovery endpoint (the one unversioned path).
      const url = new URL('api/info', options.base || DEFAULT_BASE);
      const r = await fetchImpl(url, { cache: 'no-store', headers: { ...headers, Accept: 'application/json' } });
      if (r.status === 401) {
        const target = loginRedirect(r, jsonOrNull(await r.text()), options.location || globalThis.location);
        return target === null ? null : { redirect: target };
      }
      if (!r.ok) return null;
      const info = JSON.parse(await r.text());
      if (!info || typeof info !== 'object') return null;
      return { info, fetch: fetchImpl, headers };
    } catch (err) {
      return null;
    }
  }

  /**
   * The engine of a `probe` answer when it names a Graphersal protocol (`isEngineInfo`), else
   * null.
   */
  static fromProbe(probe, options = {}) {
    if (!probe || probe.redirect || !isEngineInfo(probe.info)) return null;
    return new HttpEngine(probe.info, { ...options, fetch: probe.fetch, headers: probe.headers });
  }

  /**
   * Asks the serving origin whether it is a Graphersal host (its `GET /api/info` names a
   * protocol of `PROTOCOLS`, `isEngineInfo`). Resolves to an HttpEngine, or null when it is not
   * (a static file server answers 404 or HTML, an older host names no protocol; the WebAssembly
   * playground is used then).
   * @param {{base?: URL|string, fetch?: Function, headers?: Object<string,string>}} [options]
   * @returns {Promise<HttpEngine|null>}
   */
  static async detect(options = {}) {
    return HttpEngine.fromProbe(await HttpEngine.probe(options), options);
  }

  /** The headers of a request: the host's, then `own`, then this page's client id. */
  headers(own = {}) {
    return { ...this.hostHeaders, ...own, 'X-Graphersal-Client': this.clientId };
  }

  /**
   * One request; resolves to the parsed JSON answer, rejects with the server's error text.
   * `own`: headers of this request alone (the run administration's token).
   */
  async request(method, path, body, own = {}) {
    const init = { method, cache: 'no-store', headers: this.headers({ ...own, Accept: 'application/json' }) };
    if (method !== 'GET') {
      init.headers['Content-Type'] = 'application/json';
      init.body = body === undefined ? '' : body;
    }
    let r;
    try {
      r = await this.fetch(this.url(path), init);
    } catch (err) {
      throw new Error(`The dev server is not reachable (${err && err.message ? err.message : err}); is graphersal --server still running?`);
    }
    const text = await r.text();
    let data;
    try {
      data = text ? JSON.parse(text) : null;
    } catch (err) {
      throw new Error(`The dev server sent no JSON (HTTP ${r.status})`);
    }
    if (!r.ok) {
      const err = new Error(errorText(data) || `HTTP ${r.status}`);
      err.status = r.status;
      if (isProblem(data)) err.problem = data;
      // A host's login page: the page goes there; the call still rejects.
      this.loginRedirect(r, data);
      throw err;
    }
    return data;
  }

  /**
   * One request of an endpoint whose WebAssembly twin answers its failures in-band (`{ok:
   * false, error | errors}`): the server answers them as problem documents with their status,
   * resolved here to that in-band form (`errors` from the problem's `details.errors`, `code`
   * kept), and a success (no `ok` member on the wire) to `{ok: true, ...}`, so the panels read both
   * engines alike. Other failures reject like `request`.
   */
  async requestInBand(method, path, body, own = {}) {
    try {
      // A public answer has no `ok` member (0.12.0: a failure is a problem document); the panels
      // read the in-band form of the WebAssembly twin, so a success gets `ok: true` back here.
      const answer = await this.request(method, path, body, own);
      return answer && typeof answer === 'object' && !Array.isArray(answer) && !('ok' in answer)
        ? { ok: true, ...answer }
        : answer;
    } catch (err) {
      if (!err || !err.problem || err.status === 401) throw err;
      return inBandOf(err.problem);
    }
  }

  async info() {
    const i = this.serverInfo;
    return {
      name: 'server',
      version: i.engine_version,
      memoryTracked: !!i.memory_tracked,
      server: true,
      // A development server (`GET /api/info` `dev`, the CLI's dev server): the DEV badge.
      dev: i.dev === true,
      saveable: !!i.saveable,
      source: i.source || null,
      store: i.store || null,
      // The store is on disk (the browser keeps its stores in memory).
      storeMemory: false,
      // A damaged store opened read-only (maintenance mode): its damage report.
      maintenance: i.maintenance || null,
      // Damage found on disk while the store is open: {text, frozen, foundBy, policy}, or null.
      damageFound: i.damage_found || null,
      // A backup directory served read-only: its marker (commit, time, the restore command).
      backup: i.backup || null,
      // A read-only view of a past state of the store (openView), or null: the live graph.
      view: i.view || null,
      // The MCP endpoint (`--mcp`): {endpoint, read_only, client}, or null.
      mcp: i.mcp || null,
      // The AI Chat (`--ai FILE`): {provider, model, read_only, sends_data_to, max_tool_calls_per_turn},
      // or null (the server runs without --ai).
      ai: i.ai || null,
      // Read-only for this request (`read_only`: --read-only, a Store this process may not write,
      // the runtime toggle, or a request the host marked): every write is refused.
      readOnly: !!i.read_only,
      // The database's own mode (`database_read_only`), without the request's mark.
      databaseReadOnly: !!i.database_read_only,
      // What the host offers (`capabilities`: gql, gremlin, saved_queries, ...).
      capabilities: Array.isArray(i.capabilities) ? i.capabilities.slice() : [],
      // Discard all changes of a layer (`POST /api/layer/reset`): every server of this UI has it.
      layerReset: true,
      // The UI profile the server names (`--ui-profile`, `ContextBuilder::ui_profile`): a
      // built-in name or a profile object (js/ui-profiles.js validates it), or null: `full`.
      uiProfile: i.ui_profile === undefined ? null : i.ui_profile,
      // 'allow-list' (`ContextBuilder::api_allow_list`): the server answers only `info`,
      // `changes` and `query` (runSavedQuery) of its selected saved queries; else 'full'.
      apiMode: i.api_mode === 'allow-list' ? 'allow-list' : 'full',
      // The run administration (`--admin-runs`, `ContextBuilder::admin_runs`): {token_required},
      // or null while the host has it off (js/admin-runs.js).
      adminRuns: adminRunsOf(i),
      // The URL prefix a multi-database server serves this graph under (`/db/<name>`), or null
      // at the root (the dev server): it namespaces the page's storage (js/util.js).
      mountPath: typeof i.mount_path === 'string' && i.mount_path ? i.mount_path : null,
      // The database name that server gives (optional; js/server-mode.js `databaseName`).
      database: typeof i.database === 'string' && i.database ? i.database : null,
      // The host's home page (not covered by the compatibility policy): a path from the server root, e.g. `/`; the header's
      // database badge links there (js/server-mode.js `homeHref`), or null.
      home: typeof i.home === 'string' && i.home ? i.home : null,
      // The whole `/api/info` answer as the host sent it (not covered by the compatibility policy; a copy): fields of the
      // host's own (e.g. `upload_bytes`) for a UI profile's modules (`api.info.host`).
      host: JSON.parse(JSON.stringify(i)),
    };
  }

  /**
   * The change feed: `{version, commit_seq, recent: [{version, by, commit_seq}], view, mcp}`
   * (js/change-feed.js reads it); answered by the server without waiting for a running query.
   */
  async changes() {
    return this.request('GET', 'changes');
  }

  /** The MCP endpoint's usage statistics (`--mcp`; memory only, since the server started). */
  async mcpStats() {
    return this.request('GET', 'mcp/stats');
  }

  /**
   * The run administration (only when `info().adminRuns` is set: the host turned it on): every
   * queued or running run of the served graph, whatever its client: `{runs: [{id, client,
   * run_id, kind, state, cancelled, started_at, duration_ms, text, identity, mount}],
   * text_head_chars}`. `token`: the administration's token when `adminRuns.tokenRequired`.
   */
  async adminRuns(token = '') {
    return this.request('GET', 'admin/runs', undefined, adminTokenHeader(token));
  }

  /** The run administration's kill of the run `id` (any client's): `{cancelled}`. */
  async adminKillRun(id, token = '') {
    return this.request('POST', 'admin/runs/cancel', JSON.stringify({ id }), adminTokenHeader(token));
  }

  /** AI Chat: a new conversation owned by this page; resolves to `{id}`. */
  async aiCreateConversation() {
    return this.request('POST', 'ai/conversations', '{}');
  }

  /** AI Chat: starts a turn with the person's message; resolves to `{turn}` (409 while one runs). */
  async aiSend(id, text) {
    return this.request('POST', `ai/conversations/${encodeURIComponent(id)}/messages`, JSON.stringify({ text }));
  }

  /** AI Chat: the events after `after`: `{events, running, last}`. */
  async aiEvents(id, after = 0) {
    return this.request('GET', `ai/conversations/${encodeURIComponent(id)}/events?after=${Number(after) || 0}`);
  }

  /** AI Chat: stops this conversation's running turn only; resolves to `{stopped}`. */
  async aiStop(id) {
    return this.request('POST', `ai/conversations/${encodeURIComponent(id)}/stop`, '{}');
  }

  /** AI Chat: deletes the conversation on the server. */
  async aiDelete(id) {
    return this.request('DELETE', `ai/conversations/${encodeURIComponent(id)}`);
  }

  /** One GET of binary data (a `.gsnap` download); rejects with the server's error text. */
  async requestBytes(path) {
    let r;
    try {
      r = await this.fetch(this.url(path), { method: 'GET', cache: 'no-store', headers: { ...this.hostHeaders } });
    } catch (err) {
      throw new Error(`The dev server is not reachable (${err && err.message ? err.message : err}); is graphersal --server still running?`);
    }
    if (!r.ok) {
      const body = jsonOrNull(await r.text().catch(() => ''));
      this.loginRedirect(r, body);
      const err = new Error(errorText(body) || `HTTP ${r.status}`);
      err.status = r.status;
      throw err;
    }
    return new Uint8Array(await r.arrayBuffer());
  }

  /**
   * The Store of the server (`--graph <dir>`): `{dir, graph_id, commit_seq, last_commit_text,
   * snapshots: [{commit_seq, name, last_commit_text, vertex_count, edge_count}], marks: [{name,
   * commit_seq, time_text}], wal_segments, wal_bytes, ...}`, or null when the server has none.
   */
  async storeInfo() {
    const res = await this.request('GET', 'store');
    return res ? res.store : null;
  }

  /**
   * The Store menu's first call: `storeInfo()` without the figures that weigh the store or walk
   * the graph (`compaction`, `store_bytes`, `graph_bytes` null, `details_pending: true`), or null
   * without a store.
   */
  async storeSummary() {
    const res = await this.request('GET', 'store/summary');
    return res ? res.store : null;
  }

  /** Its second call: `{commit_seq, compaction, compaction_error, store_bytes, graph_bytes, ...}`. */
  async storeDetails() {
    const res = await this.request('GET', 'store/details');
    return res ? res.details : null;
  }

  /** Writes a snapshot of the current state (optionally named); resolves to its listing. */
  async checkpoint(name = '') {
    const res = await this.request('POST', 'store/checkpoint', JSON.stringify({ name }));
    return res.snapshot;
  }

  /** Sets a mark at the current position; resolves to `{name, commit_seq, time_text}`. */
  async mark(name) {
    const res = await this.request('POST', 'store/mark', JSON.stringify({ name }));
    return res.mark;
  }

  /**
   * The download URL of the stored snapshot at `commit` (packed `.gsnap`), with the store's
   * embedding models unless `withModels` is false. Null when the host sets request headers: a
   * plain download link cannot carry them (the Store menu then hides the link).
   */
  snapshotUrl(commit, withModels = true) {
    if (Object.keys(this.hostHeaders).length) return null;
    const without = withModels ? '' : '&models=without';
    return this.url(`store/snapshot?commit=${encodeURIComponent(String(commit))}${without}`).href;
  }

  /**
   * Serves a read-only view of the state at `target` (`{commit}`, `{mark}` or `{time}`, see
   * js/store-model.js) instead of the live graph: queries read it, writes are refused. Resolves
   * to `{view: {commit_seq, label, time_text, target}, graph}`.
   */
  async openView(target) {
    const res = await this.request('POST', 'store/view', JSON.stringify({ target }));
    this.serverInfo = { ...this.serverInfo, view: res.view };
    if (res.graph) this.graph = res.graph;
    return res;
  }

  /** Back to the live graph after `openView`; resolves to `{view: null, graph}`. */
  async closeView() {
    const res = await this.request('POST', 'store/live', '{}');
    this.serverInfo = { ...this.serverInfo, view: null };
    if (res.graph) this.graph = res.graph;
    return res;
  }

  /**
   * Forks the state at `target` into a NEW store directory: `dir` (a relative path is next to
   * the store; empty: `<store>-fork-<target>`). Resolves to `{fork: {dir, commit_seq, open, undo}}`.
   */
  async fork(target, dir = '') {
    return this.request('POST', 'store/fork', JSON.stringify({ target, dir }));
  }

  /**
   * Rolls the store back in place to `target` (the server cancels the running query first);
   * `deleteHistory`: delete what comes after instead of moving it to the attic. Resolves to
   * `{rollback: {target, previous_commit_seq, attic, undo}, graph, store}`.
   */
  async rollback(target, deleteHistory = false) {
    const res = await this.request('POST', 'store/rollback', JSON.stringify({ target, delete: !!deleteHistory }));
    this.serverInfo = { ...this.serverInfo, view: null };
    if (res.graph) this.graph = res.graph;
    return res;
  }

  /**
   * One page of what attic entry `id` holds: commits `offset..offset + limit` (default 100)
   * and the totals over all of them: `{commit_count, mutation_count, totals, offset, limit,
   * commits, has_more}`.
   */
  async atticChanges(id, offset = 0, limit = 100) {
    return this.request('GET', `store/attic/changes?id=${encodeURIComponent(id)}&offset=${Number(offset) || 0}&limit=${Number(limit) || 100}`);
  }

  /** Scrubs the store: `{verify: {ok, problems, notes, snapshots_checked, records_checked}}`. */
  async verifyStore() {
    return this.request('POST', 'store/verify', '{}');
  }

  /**
   * A backup of the store on the server: `{dir}` (default `<store>-backup` next to it; an
   * existing backup of the store takes an increment), `full`, `from_memory` (the graph in
   * memory, only when damage was found). Resolves to `{backup: {dir, incremental, from_memory,
   * commit_seq, bytes_text, warnings, restore}, store}`.
   */
  async backupStore(body) {
    return this.request('POST', 'store/backup', JSON.stringify(body || {}));
  }

  /**
   * Whether Compact is worth it now, cheaply (no data is read): `{compaction: {recommended,
   * reason, decided_by, total_bytes, live_bytes, garbage_bytes, prune_bytes, reclaimable_bytes, ...}}`.
   */
  async compactionAdvice() {
    return this.request('GET', 'store/compaction');
  }

  /**
   * Compact: a prune up to the current commit, then (a single-file store) the file rewritten
   * without its garbage: `{compact: {snapshots_removed, segments_removed, bytes_freed, ...},
   * compaction}`. `drop_marks`: the user confirmed that marks become unreachable (without it
   * the server refuses such a Compact with 409 and the list `marks_unreachable`).
   */
  async compactStore({ drop_marks = false } = {}) {
    return this.request('POST', 'store/compact', JSON.stringify({ drop_marks: !!drop_marks }));
  }

  /** Undoes the rollback of attic entry `id`; resolves to `{restored: {commit_seq}, graph, store}`. */
  async atticRestore(id) {
    const res = await this.request('POST', 'store/attic/restore', JSON.stringify({ id }));
    this.serverInfo = { ...this.serverInfo, view: null };
    if (res.graph) this.graph = res.graph;
    return res;
  }

  /** The rolled-back history of attic entry `id` as a new store (`dir` as in `fork`). */
  async atticFork(id, dir = '') {
    return this.request('POST', 'store/attic/fork', JSON.stringify({ id, dir }));
  }

  /** Deletes attic entry `id` for good. */
  async atticRemove(id) {
    return this.request('POST', 'store/attic/remove', JSON.stringify({ id }));
  }

  // Saved queries (`/api/queries*`): the catalog of the served graph; a change is a commit and
  // shows in the change feed like any other.

  async listQueries(folder) {
    const q = folder ? `?folder=${encodeURIComponent(folder)}` : '';
    return this.request('GET', `queries${q}`);
  }

  async getQuery(name) {
    return this.request('GET', `queries/get?name=${encodeURIComponent(name)}`);
  }

  async defineQuery(spec) {
    return this.requestInBand('POST', 'queries/define', JSON.stringify(spec));
  }

  async dropQuery(name) {
    return this.request('POST', 'queries/drop', JSON.stringify({ name }));
  }

  async moveQuery(name, folder) {
    return this.request('POST', 'queries/move', JSON.stringify({ name, folder: folder || '' }));
  }

  async queryCallText(name, args) {
    return (await this.request('POST', 'queries/call-text', JSON.stringify({ name, args: args || {} }))).text;
  }

  async previewQuery(name, args) {
    return this.request('POST', 'queries/preview', JSON.stringify({ name, args: args || {} }));
  }

  /**
   * `POST /api/v1/query`: also the only query endpoint of a server in allow-list mode
   * (`info().apiMode`). Resolves to the one answer envelope (`{results, columns?, mutated,
   * changes, counters, commit_seq}`); every failure (a refusal of the server, 403 for a saved
   * query it does not offer, and the query's own failure with the status of its code) rejects
   * like every request, with the problem's text, `status` and `problem`.
   */
  async runSavedQuery(name, params) {
    return this.request('POST', 'query', JSON.stringify({ name, params: params || {} }));
  }

  /** The catalog file's text (every kind) exactly as the server writes it. */
  async saveCatalog() {
    let r;
    try {
      r = await this.fetch(this.url('catalog/export'), { method: 'GET', cache: 'no-store', headers: this.headers() });
    } catch (err) {
      throw new Error(`The dev server is not reachable (${err && err.message ? err.message : err}); is graphersal --server still running?`);
    }
    if (!r.ok) {
      if (r.status === 401) this.loginRedirect(r, jsonOrNull(await r.text().catch(() => '')));
      const err = new Error(`HTTP ${r.status}`);
      err.status = r.status;
      throw err;
    }
    return r.text();
  }

  async loadCatalog(file) {
    if (!file) throw new Error('No file given');
    if (!/\.json$/i.test(file.name)) {
      throw new Error(`"${file.name}" is not a catalog file: it is JSON (.json)`);
    }
    const res = await this.request('POST', 'catalog/load', await file.text());
    if (res && res.graph) this.graph = res.graph;
    return res;
  }

  // Compression rules (`/api/compression*`): a define or drop is a commit and shows in the
  // change feed like any other.

  async listCompressions() {
    return this.request('GET', 'compression');
  }

  async defineCompression(spec) {
    return this.requestInBand('POST', 'compression/define', JSON.stringify(spec));
  }

  async dropCompression(name) {
    return this.request('POST', 'compression/drop', JSON.stringify({ name }));
  }

  async dropCompressions(names) {
    return this.request('POST', 'compression/drop-many', JSON.stringify({ names }));
  }

  async recompress(name) {
    return this.request('POST', 'compression/recompress', JSON.stringify({ name }));
  }

  // Read-only: an estimate changes nothing and commits nothing.
  async estimateCompression(spec) {
    return this.requestInBand('POST', 'compression/estimate', JSON.stringify(spec));
  }

  // Property indexes (`/api/indexes*`): a create or drop is a commit and shows in the change
  // feed like any other.

  async listIndexes() {
    return this.request('GET', 'indexes');
  }

  async createIndex(spec) {
    return this.requestInBand('POST', 'indexes/create', JSON.stringify(spec));
  }

  async dropIndex(name) {
    return this.request('POST', 'indexes/drop', JSON.stringify({ name }));
  }

  // Scheduled jobs (`/api/jobs*`): a define, drop or switch of a user job is a commit.

  async jobs() {
    return this.request('GET', 'jobs');
  }

  async defineJob(spec) {
    return this.requestInBand('POST', 'jobs/define', JSON.stringify(spec));
  }

  async dropJob(name) {
    return this.request('POST', 'jobs/drop', JSON.stringify({ name }));
  }

  async setJobEnabled(name, enabled) {
    return this.request('POST', 'jobs/enable', JSON.stringify({ name, enabled: !!enabled }));
  }

  async setJobSchedule(name, schedule) {
    return this.request('POST', 'jobs/schedule', JSON.stringify({ name, schedule: schedule || null }));
  }

  async runJobNow(name) {
    return this.request('POST', 'jobs/run', JSON.stringify({ name }));
  }

  async jobHistory(name, tier) {
    return this.request('GET', `jobs/history?name=${encodeURIComponent(name)}&tier=${encodeURIComponent(tier || 'minutes')}`);
  }

  // The Optimize panel (`/api/memory/report`, `/api/workload`, `/api/advise*`): reading, but
  // applying a recommendation is a commit and shows in the change feed.

  async memoryReport(spec) {
    return this.requestInBand('POST', 'memory/report', JSON.stringify(spec || {}));
  }

  async workloadReport(history) {
    return this.request('GET', history ? `workload?history=${encodeURIComponent(history)}` : 'workload');
  }

  /** A layer's diff (`POST /api/layer/diff`; the layer comes from the server's --layer flags). */
  async layerDiff(spec) {
    return this.requestInBand('POST', 'layer/diff', JSON.stringify(spec || {}));
  }

  /** Discards every change of the served layer (`POST /api/layer/reset`, one commit). */
  async resetLayer() {
    return this.requestInBand('POST', 'layer/reset', '{}');
  }

  async advise(spec) {
    return this.requestInBand('POST', 'advise', JSON.stringify(spec || {}));
  }

  // The System journal panel (`GET /api/journal`, the request keys as query parameters).

  async journal(spec) {
    const params = new URLSearchParams();
    for (const [key, value] of Object.entries(spec || {})) {
      if (value !== undefined && value !== null && value !== '') params.set(key, String(value));
    }
    const query = params.toString();
    return this.request('GET', query ? `journal?${query}` : 'journal');
  }

  async dismissRecommendation(id, days) {
    return this.requestInBand('POST', 'advise/dismiss', JSON.stringify(days == null ? { id } : { id, days }));
  }

  async restoreRecommendation(id) {
    return this.requestInBand('POST', 'advise/restore', JSON.stringify({ id }));
  }

  async applyRecommendation(id, spec) {
    return this.requestInBand('POST', 'advise/apply', JSON.stringify({ id, spec: spec || {} }));
  }

  async applyRecommendations(ids, spec) {
    return this.requestInBand('POST', 'advise/apply', JSON.stringify({ ids: ids || [], spec: spec || {} }));
  }

  async listSampleGraphs() {
    return [];
  }

  async loadGraph() {
    throw new Error('The dev server serves the graph it was started with (graphersal --graph <src> --server); restart it with another --graph to change the graph.');
  }

  async graphInfo() {
    this.graph = await this.request('GET', 'graph');
    return this.graph;
  }

  async execute(script, opts = {}, { runId } = {}) {
    this.stopRequested = false;
    const body = runId != null ? { script, options: opts, run_id: runId } : { script, options: opts };
    const res = await this.request('POST', 'execute', JSON.stringify(body));
    if (res && res.graph) this.graph = res.graph;
    if (res) packGraphView(res.subgraph);
    // A query cancelled by Stop comes back as a failed run (rolled back); flag it like the
    // WebAssembly engine's StoppedError, so "Run all tabs" ends the series.
    if (this.stopRequested && res && !res.ok) res.stopped = true;
    this.stopRequested = false;
    return res;
  }

  async schema() {
    return this.request('GET', 'schema');
  }

  async schemaViewOf(schema) {
    return this.request('POST', 'schema/view', asJson(schema));
  }

  async getSchema() {
    return this.request('GET', 'schema/stored');
  }

  async setSchema(schema, mode) {
    const path = mode ? `schema/set?mode=${encodeURIComponent(mode)}` : 'schema/set';
    this.graph = await this.request('POST', path, asJson(schema));
    return this.graph;
  }

  async patchSchema(patch) {
    const schema = await this.request('POST', 'schema/patch', asJson(patch));
    await this.graphInfo();
    return schema;
  }

  async validateSchema(schema) {
    return this.request('POST', 'schema/validate', asJson(schema));
  }

  async validateSchemaPatch(patch) {
    return this.request('POST', 'schema/validate-patch', asJson(patch));
  }

  async inferSchema() {
    return this.request('GET', 'schema/infer');
  }

  async diffSchema(schema) {
    return this.request('POST', 'schema/diff', asJson(schema));
  }

  async graphView(limits = {}, filter = null) {
    const maxNodes = limits.maxNodes ?? 500;
    const maxEdges = limits.maxEdges ?? 1000;
    let view;
    if (!filter && !limits.degrees) {
      const q = new URLSearchParams({ maxNodes: String(maxNodes), maxEdges: String(maxEdges) });
      view = await this.request('GET', `graph-view?${q}`);
    } else {
      const request = { maxNodes, maxEdges, degrees: !!limits.degrees };
      if (filter) request.filter = filter;
      view = await this.request('POST', 'graph-view', JSON.stringify(request));
    }
    packGraphView(view); // the same typed index columns as the WebAssembly engine
    return view;
  }

  async graphFilterQuery(filter) {
    const res = await this.request('POST', 'graph-filter-query', JSON.stringify(filter || {}));
    return res.query;
  }

  async neighbourhood(request, filter = null) {
    const body = filter ? { ...(request || {}), filter } : (request || {});
    const view = await this.request('POST', 'neighbourhood', JSON.stringify(body));
    packGraphView(view);
    return view;
  }

  async labelSample(request) {
    const view = await this.request('POST', 'sample', JSON.stringify(request || {}));
    packGraphView(view);
    return view;
  }

  async metaGraph() {
    return this.request('GET', 'meta-graph');
  }

  async element(kind, id) {
    const q = new URLSearchParams({ kind, id: String(id) });
    return this.request('GET', `element?${q}`);
  }

  async elementForEdit(kind, id) {
    const q = new URLSearchParams({ kind, id: String(id) });
    return this.request('GET', `element/edit?${q}`);
  }

  // A saved edit is a commit: the change feed records it as this page's.
  async updateElement(request) {
    return this.request('POST', 'element/update', JSON.stringify(request || {}));
  }

  async labelChoices(request) {
    return this.request('POST', 'element/labels', JSON.stringify(request || {}));
  }

  // Creating and deleting are commits: the change feed records them as this page's.
  async createElement(request) {
    return this.request('POST', 'element/create', JSON.stringify(request || {}));
  }

  async deleteElement(request) {
    return this.request('POST', 'element/delete', JSON.stringify(request || {}));
  }

  /**
   * The engine's force layout on the server (`POST /api/layout`, one slice per request; see
   * engine.js). The positions (a JSON array) become a Float32Array, as in the WebAssembly engine.
   */
  async layoutStart(input, options = {}) {
    const body = {
      ...options,
      vertexCount: input.vertexCount,
      edgeSource: Array.from(input.edgeSource),
      edgeTarget: Array.from(input.edgeTarget),
    };
    return withPositions(await this.request('POST', 'layout', JSON.stringify(body)));
  }

  async layoutStep(job, budgetMs) {
    const body = budgetMs === undefined ? { job } : { job, budgetMs };
    return withPositions(await this.request('POST', 'layout/step', JSON.stringify(body)));
  }

  async layoutCancel(job) {
    return withPositions(await this.request('POST', 'layout/cancel', JSON.stringify({ job })));
  }

  async completions() {
    return this.request('GET', 'completions');
  }

  async tokenValues() {
    return this.request('GET', 'token-values');
  }

  async memoryUsage() {
    return this.request('GET', 'memory');
  }

  async statistics() {
    return this.request('GET', 'statistics');
  }

  /**
   * "Save graph" (download): the same `{format, text, schema, warnings}` as the wasm engine. A
   * snapshot carries the store's embedding models unless `options.withModels` is false.
   */
  async saveGraph(format = 'graphson', { withModels = true } = {}) {
    if (format === 'snapshot') {
      const bytes = await this.requestBytes(`export?format=gsnap${withModels ? '' : '&models=without'}`);
      return { format: 'snapshot', bytes, schema: null, warnings: [], withoutModels: !withModels };
    }
    const f = format === 'graphml' ? 'graphml' : 'graphson';
    const saved = await this.request('GET', `export?format=${f}`);
    return { ...saved, format: f };
  }

  /**
   * "Save to file": writes the graph back to the server's `--graph` file (atomically), and the
   * schema to the `--schema` file when the server was started with one (`schema_path`).
   * `warning` is set when a stored schema could not be saved (GraphML/GraphSON without
   * `--schema`).
   * @returns {Promise<{path:string, format:string, bytes:number, warnings:string[],
   *   schema_path?:string, warning?:string}>}
   */
  async saveToSource() {
    return this.request('POST', 'save');
  }

  async loadSchema(file) {
    if (!file) throw new Error('No file given');
    if (!/\.json$/i.test(file.name)) {
      throw new Error(`"${file.name}" is not a schema file: a schema is JSON (.json)`);
    }
    return this.setSchema(await file.text());
  }

  /**
   * Stop: cancels the query `runId` of this page on the server (without one: every run of this
   * page); it rolls back, the graph stays as before it.
   * @param {number} [runId] the page's integer run id
   * @returns {Promise<{restored: null, cancelled: boolean}>}
   */
  async stop(runId) {
    this.stopRequested = true;
    const res = await this.request('POST', 'cancel', runId != null ? JSON.stringify({ run_id: runId }) : undefined);
    return { restored: null, cancelled: !!(res && res.cancelled) };
  }
}
