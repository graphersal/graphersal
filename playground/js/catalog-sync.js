// The one place that keeps the page's copy of the graph info (its counts: vertices, edges and the
// catalog's definitions by kind, which the Catalog dropdown shows) and the loaded catalog lists
// (saved queries, compression rules, property indexes, jobs) in step with the engine.
//
// Every action that may change the catalog says so here, instead of re-reading the info itself:
// - an answer that carries the info (`execute`'s `graph`, a store swap's `graph`, a layer's
//   `info`) is OFFERED with the ticket taken before its request was sent;
// - a change made through the page (a manager's Save/Drop, Optimize's Apply, Load catalog) or
//   one seen in the change feed calls `changed(kinds)`: the info is re-read once (coalesced with
//   a read in flight) and the lists of those kinds that the page has loaded reload;
// - a run whose answer says `changes.definitions` reloads the loaded lists (its info came with
//   the answer).
//
// Ordering: the engines answer in the order they received the requests (the dev server's
// session thread, the single worker), so the info of the request SENT last is the newest. Every
// info carries the ticket taken when its request was sent; an info older than the one applied is
// dropped, so a slow re-read can never put back counts from before a change.
//
// Pure (no Vue, no DOM): tested under Node (tests/catalog-sync.test.mjs); store.js wires it to the
// engine and the reactive state.

/** The catalog kinds whose lists the page keeps (DefinitionKind names). */
export const LIST_KINDS = Object.freeze(['query', 'compression', 'property_index', 'job']);

/**
 * The list kind of a catalog kind or of an Optimize recommendation kind (`add_compression`,
 * `drop_index`, ...): `property_index_ext` is listed with the property indexes. Null for a kind
 * the page keeps no list of.
 */
export function listKind(kind) {
  const k = String(kind || '');
  if (k === 'query' || k === 'compression' || k === 'job') return k;
  if (k === 'property_index' || k === 'property_index_ext') return 'property_index';
  if (/compression/u.test(k)) return 'compression';
  if (/index/u.test(k)) return 'property_index';
  if (/query/u.test(k)) return 'query';
  if (/job/u.test(k)) return 'job';
  return null;
}

/**
 * Whether an engine answer says the catalog changed: `execute`'s and `runSavedQuery`'s
 * `changes.definitions` (graphersal_session's `Changes`; a failed `runSavedQuery` rejects, so
 * only a success's envelope comes here).
 */
export function definitionsChanged(answer) {
  return !!(answer && answer.changes && answer.changes.definitions === true);
}

/**
 * The sync. Options:
 * - `fetchInfo()`: the engine's graph info (a Promise);
 * - `applyInfo(info)`: puts it into the page's state;
 * - `reload`: `{kind: () => Promise}` per list kind;
 * - `isLoaded(kind)`: whether the page holds that list (a list never loaded is read when its
 *   manager opens, so nothing reloads it before).
 * @returns {{ticket: () => number, offer: (info: object|null, ticket?: number) => boolean,
 *   refreshInfo: () => Promise<void>, reloadLists: (kinds?: string[]|null) => Promise<void>,
 *   changed: (kinds?: string[]|null, options?: {info?: boolean}) => Promise<void>,
 *   answered: (answer: object, ticket: number, options?: {info?: boolean}) => Promise<void>,
 *   appliedTicket: () => number}}
 */
export function createCatalogSync({ fetchInfo, applyInfo, reload = {}, isLoaded = () => true }) {
  let issued = 0; // the last ticket handed out
  let applied = 0; // the ticket of the info in the state
  let inFlight = null; // the running re-read (a Promise), or null
  let again = false; // a change came while it ran: one more re-read when it ends

  const ticket = () => ++issued;

  /** Applies `info` unless an info of a later request is already applied. */
  function offer(info, t = ticket()) {
    if (!info || t < applied) return false;
    applied = t;
    applyInfo(info);
    return true;
  }

  async function readOnce() {
    const t = ticket();
    offer(await fetchInfo(), t);
  }

  /**
   * Re-reads the info. A read already running was sent before this call's change, so it may
   * miss it: one more read follows it (shared by every call made meanwhile).
   */
  function refreshInfo() {
    if (inFlight) {
      again = true;
      return inFlight;
    }
    const run = async () => {
      try {
        do {
          again = false;
          // A failed read keeps the counts; the next change reads again.
          try {
            await readOnce();
          } catch (err) {
            /* the counts in the info are cosmetic */
          }
        } while (again);
      } finally {
        inFlight = null;
      }
    };
    inFlight = run();
    return inFlight;
  }

  /** Reloads the lists of `kinds` (null: every kind) that the page holds. */
  async function reloadLists(kinds = null) {
    const wanted = kinds == null ? LIST_KINDS : [...new Set(kinds.map(listKind).filter(Boolean))];
    await Promise.all(wanted
      .filter((k) => typeof reload[k] === 'function' && isLoaded(k))
      .map((k) => Promise.resolve().then(reload[k]).catch(() => {})));
  }

  /**
   * The catalog changed (kinds known: the page's own managers; null: unknown, e.g. a change made
   * elsewhere): the info re-reads (unless `info: false`, when the caller offered a fresh one)
   * and the loaded lists of those kinds reload, in parallel.
   */
  function changed(kinds = null, { info = true } = {}) {
    return Promise.all([info ? refreshInfo() : null, reloadLists(kinds)]).then(() => {});
  }

  /**
   * A run's answer (`execute`, `runSavedQuery`): its info (`graph`, sent with `ticket`) is
   * offered; a mutating answer without one re-reads it (`info: true` asks for that even without
   * the answer saying it mutated); `changes.definitions` reloads the loaded lists.
   */
  function answered(answer, t, { info = false } = {}) {
    const carried = !!(answer && answer.graph);
    // An info that came too late (a later one is applied) needs no re-read either.
    if (carried) offer(answer.graph, t);
    const reread = !carried && (info || !!(answer && answer.mutated));
    const lists = definitionsChanged(answer);
    if (!reread && !lists) return Promise.resolve();
    return Promise.all([reread ? refreshInfo() : null, lists ? reloadLists(null) : null]).then(() => {});
  }

  return { ticket, offer, refreshInfo, reloadLists, changed, answered, appliedTicket: () => applied };
}
