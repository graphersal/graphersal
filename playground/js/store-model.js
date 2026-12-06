// The data model of the Store menu (dev server on a Store directory, `graphersal --graph <dir>
// --server`, or the WebAssembly playground's store in memory): targets (a snapshot, a mark, a
// commit number, a time), what each action does to them, the texts of the confirmation dialogs,
// the attic rows, the pages of an attic entry's changes, and the databases of the session.
// Pure functions, no Vue, no DOM (tested under Node: tests/store-model.test.mjs).
//
// A target is the JSON the server takes: `{commit: N}`, `{mark: "name"}` or `{time: "RFC 3339"}`
// (crates/graphersal-serve/src/api/store.rs). Every commit can be a target, not only the
// snapshots and marks; a snapshot only makes loading that state fast.

/** The one-line explanations shown in the menu. */
export const EXPLAIN = Object.freeze({
  snapshot: 'Snapshot: a full copy of the graph at a commit (fast start).',
  mark: 'Mark: a name for a position in the history; any commit can be restored, not only snapshots.',
  attic: 'Attic: the history a rollback moved aside. Restore it while nothing new was committed or marked; fork it any time.',
  database: 'Database: the store you loaded and the forks made from it, each in memory with its own history. Switch to one to query it.',
  model: 'Embedding models kept in the store with their licences: every copy carries them, so handing the store or a snapshot on redistributes them.',
});

/** The line that says where the store lives (memory: lost on reload; disk: durable). */
export function storeWhere(store) {
  if (store && store.backup) return 'A backup on disk: read-only, nothing here changes it.';
  if (store && store.memory) return 'In memory: everything is lost on page reload. Download a .gsnap to keep it.';
  if (store && store.kind === 'file') {
    return 'One file on disk (a single-file store): every commit is in it before its query answers; it survives a restart.';
  }
  return 'Every commit is on disk before its query answers; it survives a restart.';
}

/**
 * The keys the Store menu's second call fills in (`storeDetails()`, `GET /api/store/details`):
 * the first call (`storeSummary()`, `GET /api/store/summary`) answers them `null` with
 * `details_pending: true`, so the menu shows at once without walking the graph or weighing the
 * history.
 */
export const STORE_DETAIL_KEYS = Object.freeze([
  'compaction', 'compaction_error', 'store_bytes', 'store_bytes_text', 'graph_bytes', 'graph_bytes_text',
]);

/**
 * The menu's info: the `summary` with the figures of `details` filled in (`details` null: the
 * summary as it is, its figures pending). A `details` of another commit than the summary's is
 * left out (the store moved between the two calls; the next refresh brings both again). A
 * complete info (`storeInfo()`, no `details_pending`) is returned as it is.
 */
export function withStoreDetails(summary, details) {
  if (!summary || !summary.details_pending || !details) return summary;
  if (details.commit_seq !== undefined && details.commit_seq !== summary.commit_seq) return summary;
  const out = { ...summary, details_pending: false };
  for (const key of STORE_DETAIL_KEYS) if (key in details) out[key] = details[key];
  return out;
}

/** A size of the menu: its text, `…` while the second call is pending, else `?`. */
export function pendingText(store, text) {
  if (text) return text;
  return store && store.details_pending ? '…' : '?';
}

const percent = (ratio) => `${Math.round((Number(ratio) || 0) * 100)} %`;

/**
 * The "Disk space" block of the Store menu, from the store's compaction advice
 * (`store.compaction`, see `GET /api/store/compaction`): a headline, the reason, the numbers,
 * and whether the Compact button is enabled (only when a compaction is recommended). `null`
 * without an advice.
 */
export function compactionModel(store) {
  const a = store && store.compaction;
  if (!a) return null;
  const lines = [];
  if (a.compactable) {
    // The store's size (the whole file) is shown once, in the block above (`store_bytes_text`,
    // the same figure as the advice's total): here only how it splits.
    lines.push(`live ${a.live_bytes_text} · free space inside ${a.garbage_bytes_text} (${percent(a.garbage_ratio)})`);
  } else {
    lines.push(`${store.memory ? 'In memory' : 'A directory'}: Compact is a prune (a removal frees its space at once).`);
  }
  if (a.prune_first) {
    const snapshots = (a.prune_snapshots || []).length;
    lines.push(`A prune frees ${a.prune_bytes_text} first (${snapshots} snapshot(s), ${a.prune_segments} WAL segment(s)).`);
  }
  const lost = a.prune_marks_unreachable || [];
  if (lost.length) {
    lines.push(`Its history is gone afterwards for the mark(s) ${lost.map((m) => `"${m}"`).join(', ')}: they can no longer be opened, forked or rolled back to.`);
  }
  if (a.compactable) {
    lines.push(`A compaction needs ${a.space_needed_text} of free disk space${a.free_space_text ? `; ${a.free_space_text} are free` : ''}.`);
  }
  return {
    recommended: !!a.recommended,
    headline: a.recommended ? 'Compact recommended' : 'No compaction needed',
    reason: a.reason,
    lines,
    title: a.recommended
      ? `Prune up to the current commit${a.compactable ? ', then rewrite the file without its free space (queries wait meanwhile)' : ''}: gives back about ${a.reclaimable_bytes_text}.${lost.length ? ` The mark(s) ${lost.join(', ')} become unreachable (Compact asks first).` : ''}`
      : `Not recommended now: ${a.reason}. Compact anyway asks first.`,
    // The question Compact asks before running (null: run at once): always when marks become
    // unreachable (recommended or not; a mark is never lost without a question), and when the
    // advice does not recommend it.
    confirm: compactQuestion(a, lost),
    // Marks the confirmed Compact drops: the request carries `drop_marks` then (the session
    // refuses with 409 and the list without it).
    drop_marks: lost.length > 0,
  };
}

/** The question of `compactionModel(..).confirm`. */
function compactQuestion(a, lost) {
  if (!lost.length && a.recommended) return null;
  const parts = [];
  if (lost.length) {
    parts.push(
      `Compacting makes the mark(s) ${lost.map((m) => `"${m}"`).join(', ')} unreachable: the history they need is removed, ` +
      'so they cannot be opened, forked or rolled back to afterwards (only from a backup that holds older snapshots).',
    );
  }
  if (!a.recommended) {
    parts.push(`${lost.length ? 'It frees' : 'Compacting frees'} about ${a.reclaimable_bytes_text || '0 B'}; not recommended: ${a.reason}.`);
  } else {
    parts.push(`It frees about ${a.reclaimable_bytes_text || '0 B'}.`);
  }
  parts.push('Compact anyway?');
  return parts.join(' ');
}

/**
 * The actions on a target, in menu order; `memory`: forks are databases in memory; `readOnly`:
 * a backup directory, which offers nothing that writes (no rollback).
 */
export function actionsFor(memory, readOnly = false) {
  const actions = [
    { id: 'view', label: 'Open read-only here', short: 'View', title: 'Show the state at this point, read-only (queries run on it; writes are refused). The live graph is not changed.' },
    memory
      ? { id: 'fork', label: 'Fork into a new database…', short: 'Fork…', title: 'Copy the state at this point into a NEW database in memory (a branch, listed under Databases); this one is not changed.' }
      : { id: 'fork', label: 'Fork to a new directory…', short: 'Fork…', title: 'Copy the state at this point into a NEW store directory (a branch); this store is not changed.' },
    { id: 'rollback', label: 'Roll back here…', short: 'Roll back…', title: 'Take THIS store back to this point; what comes after moves to the attic (asks first).' },
  ];
  return readOnly ? actions.filter((a) => a.id !== 'rollback') : actions;
}

/**
 * Whether an action on the point at `commit_seq` is disabled: everything while `locked` (a store
 * action or a query runs), and Roll back in maintenance mode or at or after the store's commit
 * (nothing to roll back). The menu and the history calendar share it. `compact` (the Disk space
 * block's button, no point: `commit_seq` is ignored) is disabled in maintenance mode, on a backup,
 * on a store frozen by damage and while `viewing` a read-only view; never because the compaction
 * advice does not recommend it (the button asks first then, `compactionModel(..).confirm`).
 */
export function actionDisabled(store, actionId, commit_seq, locked, viewing = false) {
  if (locked) return true;
  if (actionId === 'compact') {
    return !store || !!viewing || !!store.maintenance || !!store.backup || !!store.frozen_by_damage;
  }
  if (actionId !== 'rollback') return false;
  return !!(store && store.maintenance) || !store || Number(commit_seq) >= Number(store.commit_seq);
}

/**
 * The banner text of a backup directory served read-only (`backup` from the server's info or
 * store answer: `commit_seq`, `taken_text`, `restore`).
 */
export function backupBanner(backup) {
  if (!backup) return '';
  return `A BACKUP, read-only: it holds the store up to commit ${backup.commit_seq} (taken ${backup.taken_text}). ` +
    'Queries read it; writes, checkpoints, marks and rollbacks are refused. ' +
    `To continue from it as the live store, stop the server and run: ${backup.restore}`;
}

/** The actions of a store on disk (the dev server). */
export const ACTIONS = Object.freeze(actionsFor(false));

/** A commit target. */
export function commitTarget(commit_seq) {
  return { commit: Number(commit_seq) };
}

/** A mark target. */
export function markTarget(name) {
  return { mark: String(name) };
}

/** How a target reads in texts: `commit 5`, `mark "before-import"`, `2026-10-08T02:43:00Z`. */
export function targetText(target) {
  if (!target) return '';
  if ('commit' in target) return `commit ${target.commit}`;
  if ('mark' in target) return `mark "${target.mark}"`;
  if ('time' in target) return `the last commit at or before ${target.time}`;
  return JSON.stringify(target);
}

/** A short, file-name-safe label (the server's default fork directory uses the same). */
export function targetLabel(target) {
  if ('commit' in target) return `commit-${target.commit}`;
  if ('mark' in target) return `mark-${target.mark}`;
  if ('time' in target) return `time-${String(target.time).replace(/[-:]/g, '')}`;
  return 'target';
}

/** Letters, digits, `.`, `_`, `-` stay; anything else becomes `-` (as on the server). */
export function fileSafe(text) {
  return String(text).replace(/[^A-Za-z0-9._-]/g, '-');
}

/** The last part of a path (`/a/b/data` -> `data`). */
export function baseName(path) {
  const parts = String(path).split(/[\\/]+/).filter(Boolean);
  return parts.length ? parts[parts.length - 1] : 'store';
}

/**
 * The directory the server forks into when none is given: `<store>-fork-<target>` next to the
 * store (the server adds `-2`, `-3`, ... when it exists).
 */
export function defaultForkDir(storeDir, label) {
  return `${baseName(storeDir)}-fork-${fileSafe(label)}`;
}

/**
 * "Go to commit #...": the target of a typed commit number, or `{error}`. `current` is the
 * store's commit (a later one does not exist).
 */
export function parseCommit(text, current) {
  const raw = String(text ?? '').trim().replace(/^#/, '');
  if (!/^\d+$/.test(raw)) return { error: 'Type a commit number (0, 1, 2, ...).' };
  const n = Number(raw);
  if (!Number.isSafeInteger(n)) return { error: 'That commit number is too large.' };
  if (typeof current === 'number' && n > current) return { error: `The store is at commit ${current}; commit ${n} does not exist yet.` };
  return { target: commitTarget(n) };
}

/** `-120` -> `-02:00`, `330` -> `+05:30`. */
function offsetText(minutes) {
  const sign = minutes < 0 ? '-' : '+';
  const abs = Math.abs(minutes);
  const pad = (n) => String(n).padStart(2, '0');
  return `${sign}${pad(Math.floor(abs / 60))}:${pad(abs % 60)}`;
}

/**
 * "Go to time...": the target of a time typed in a `datetime-local` input (`2026-10-08T04:43`
 * or `...T04:43:10`, the browser's local time) or as RFC 3339 text with a zone. The local time
 * gets this machine's offset at that date (`offsetMinutes`, east of UTC, from
 * `-new Date(value).getTimezoneOffset()`), and keeps the precision typed: the server takes a
 * minute (second) as the whole minute (second), so a time copied from a listing includes its
 * commit. Returns `{target}` or `{error}`.
 */
export function parseTime(text, offsetMinutes) {
  const raw = String(text ?? '').trim();
  if (!raw) return { error: 'Choose a date and time.' };
  if (/^\d+$/.test(raw)) return { target: { time: Number(raw) } };
  const m = /^(\d{4}-\d{2}-\d{2})[T ](\d{2}:\d{2}(?::\d{2}(?:[.,]\d+)?)?)(Z|z|[+-]\d{2}(?::?\d{2})?)?$/.exec(raw);
  if (!m) return { error: `"${raw}" is not a date-time like 2026-10-08T02:43:00Z.` };
  const [, date, time, zone] = m;
  if (zone) return { target: { time: `${date}T${time}${zone.toUpperCase() === 'Z' ? 'Z' : zone}` } };
  if (typeof offsetMinutes !== 'number' || !Number.isFinite(offsetMinutes)) {
    return { error: 'Add a zone: Z for UTC or an offset like +02:00.' };
  }
  return { target: { time: `${date}T${time}${offsetText(offsetMinutes)}` } };
}

/**
 * What a rollback to `target` will do, for the confirmation dialog: `{title, lines, commit}`.
 * `store` is the `GET /api/store` answer (its position, marks, snapshots); `deleteHistory` the
 * dialog's "delete instead of keeping in the attic" option.
 */
export function rollbackPlan(store, target, deleteHistory = false) {
  const current = store ? store.commit_seq : null;
  let commit = null;
  if ('commit' in target) commit = target.commit;
  else if ('mark' in target && store) {
    const mark = (store.marks || []).find((m) => m.name === target.mark);
    if (mark) commit = mark.commit_seq;
  }
  const where = commit === null ? targetText(target) : `commit ${commit}`;
  const after = commit === null ? `everything after ${where}` : `everything after commit ${commit}`;
  const range = commit !== null && current !== null && current > commit
    ? ` (commits ${commit + 1}..${current})`
    : '';
  const lines = [
    deleteHistory
      ? `${after[0].toUpperCase()}${after.slice(1)}${range} is DELETED for good. This cannot be undone.`
      : `${after[0].toUpperCase()}${after.slice(1)}${range} moves to the attic. You can restore it as long as nothing new is committed or marked; after that you can still fork it into a new ${store && store.memory ? 'database' : 'directory'}.`,
    `The live graph switches to ${where}; the query that runs now is cancelled, and every tab's result may be stale.`,
    'The store continues as a new lineage from there (its marks before that point stay).',
  ];
  return {
    title: `Roll back the store to ${where}?`,
    lines,
    commit,
    nothingToDo: commit !== null && current !== null && commit >= current,
  };
}

/**
 * The attic rows of the menu: `{id, range, when, size, reason, restorable, blocked}` newest
 * first. `blocked` says why Restore is disabled (then the row offers Fork instead).
 */
export function atticRows(store) {
  const entries = (store && store.attic) || [];
  return entries.slice().reverse().map((a) => ({
    id: a.id,
    range: a.first_commit_seq === a.last_commit_seq ? `commit ${a.last_commit_seq}` : `commits ${a.first_commit_seq ?? a.target + 1}..${a.last_commit_seq}`,
    when: a.time_text,
    size: a.bytes_text || '',
    reason: a.reason,
    restorable: !!a.restorable,
    blocked: a.restorable ? null : (a.restore_blocked || 'not possible now'),
  }));
}

const KIND_TEXT = {
  add_vertex: ['vertex added', 'vertices added'],
  drop_vertex: ['vertex dropped', 'vertices dropped'],
  add_edge: ['edge added', 'edges added'],
  drop_edge: ['edge dropped', 'edges dropped'],
  set_property: ['property written', 'properties written'],
  remove_property: ['property removed', 'properties removed'],
  add_label: ['label added', 'labels added'],
  remove_label: ['label removed', 'labels removed'],
  set_schema: ['schema change', 'schema changes'],
  other: ['other change', 'other changes'],
};

/** `{add_vertex: 2, set_property: 1}` -> `2 vertices added, 1 property written`. */
export function countsText(counts) {
  return Object.entries(counts || {})
    .filter(([, n]) => n > 0)
    .map(([kind, n]) => {
      const [one, many] = KIND_TEXT[kind] || [kind, kind];
      return `${n} ${n === 1 ? one : many}`;
    })
    .join(', ') || 'no changes';
}

/** The commits one page of "Show changes" asks for. */
export const CHANGES_PAGE = 100;

/**
 * The "Show changes" view of one page of an attic entry (`GET /api/store/attic/changes?id=
 * &offset=&limit=`): a headline over ALL its commits (the totals the engine streams), the page
 * (`commits 19..118 of 250`), one row per commit `{commit, when, by, what, samples}`, and the
 * offsets of the previous and next page (`null`: none).
 */
export function changesModel(summary) {
  const commits = (summary && summary.commits) || [];
  const n = summary ? summary.commit_count : 0;
  const offset = (summary && summary.offset) || 0;
  const limit = (summary && summary.limit) || CHANGES_PAGE;
  const page = commits.length
    ? `commits ${commits[0].commit_seq}..${commits[commits.length - 1].commit_seq} of ${n}`
    : (n ? `no commits from #${offset + 1} on (${n} in all)` : 'no commits');
  return {
    headline: `${n} commit${n === 1 ? '' : 's'}, ${summary ? summary.mutation_count : 0} change${summary && summary.mutation_count === 1 ? '' : 's'}: ${countsText(summary && summary.totals)}`,
    page,
    rows: commits.map((c) => ({
      commit: c.commit_seq,
      when: c.time_text,
      by: c.principal || '',
      what: countsText(c.counts),
      samples: c.samples || [],
    })),
    prevOffset: offset > 0 ? Math.max(0, offset - limit) : null,
    nextOffset: summary && summary.has_more ? offset + commits.length : null,
  };
}

/** An SPDX licence id as people write it (`mit` -> `MIT`); an unknown one stays as it is. */
function licenceName(id) {
  const known = { mit: 'MIT', 'apache-2.0': 'Apache-2.0' };
  return known[String(id || '').toLowerCase()] || id || 'unknown';
}

/**
 * Where the licence text a store keeps beside a model comes from (the CLI's `licence text`
 * row): the repository's own licence file, the unchanged standard text of the
 * licence the model card names (the repository has none), or none. Graphersal never writes a
 * licence.
 */
export function licenceTextOf(m) {
  if (m.license_text === 'file') {
    return 'from the repository (its own licence file)';
  }
  if (m.license_text === 'template') {
    return `standard ${licenceName(m.license)} text (the repository has no licence file)`;
  }
  return 'none (no standard text for this licence)';
}

/**
 * The embedding models of the store (`store.models`, format spec 4.5) as the Store menu lists
 * them: `{id, identity, repo, size, licence, licenceText, gated, used, isDefault, problem}`; then
 * one row per model the schema names that the store does not keep (`missing: true`). Empty
 * without models.
 */
export function modelRows(store) {
  const rows = ((store && store.models) || []).map((m) => ({
    id: m.id,
    identity: m.identity || m.id,
    repo: m.repo || '',
    isDefault: !!m.default,
    // `size_text`: in memory when loaded, else on disk (the session decides).
    size: m.size_text || m.bytes_text || '',
    licence: m.license_text === 'template'
      ? `${m.license || 'unknown'} (named in the model card)` : (m.license || 'unknown'),
    licenceText: licenceTextOf(m),
    gated: !!m.gated,
    used: !!m.used_by_schema,
    problem: m.problem || null,
    missing: false,
  }));
  for (const identity of (store && store.missing_models) || []) {
    rows.push({
      id: identity, identity, repo: '', isDefault: false, size: '', licence: '', licenceText: '',
      gated: false, used: true,
      problem: 'the schema names it, the store does not keep it', missing: true,
    });
  }
  return rows;
}

/**
 * The note of a store that holds embedding models but none is the default (`store.models_note`,
 * the session's text; the CLI prints the same): `embed()` without a name then uses
 * hash-ngram/1. Empty when there is nothing to say.
 */
export function models_note(store) {
  return (store && store.models_note) || '';
}

/** Whether the snapshot downloads offer a copy without the models (the store keeps some). */
export function offersWithoutModels(store) {
  return !!(store && store.models && store.models.length);
}

/**
 * What "Download current state" asks when the store keeps embedding models: `null` when it keeps
 * none (nothing to ask), else `{rows: [{id, repo, size, problem}], canInclude}`. A model the store
 * cannot hand on (`problem`) would refuse the download with models, so only the one without is
 * offered then. A model the schema names but the store does not keep is not in the file either way.
 */
export function snapshotModelChoice(store) {
  const rows = modelRows(store).filter((row) => !row.missing).map((row) => ({
    id: row.id, repo: row.repo || row.identity, size: row.size, problem: row.problem,
  }));
  return rows.length ? { rows, canInclude: rows.every((row) => !row.problem) } : null;
}

/** The file name of a snapshot download (`graph-N.gsnap`, `graph-N-without-models.gsnap`). */
export function snapshotFileName(commit_seq, withModels = true) {
  return withModels ? `graph-${commit_seq}.gsnap` : `graph-${commit_seq}-without-models.gsnap`;
}

/**
 * The databases of the session (the store in memory and its forks): `{id, label, commit, active,
 * canClose}` in the order they were made; the one in use cannot be closed.
 */
export function databaseRows(store) {
  return ((store && store.databases) || []).map((db) => ({
    id: db.id,
    label: db.label,
    commit: db.commit_seq,
    active: !!db.active,
    canClose: !db.active,
  }));
}

/** The banner text of a read-only view (`GET /api/info` `view`). */
export function viewBanner(view) {
  if (!view) return '';
  const when = view.time_text && view.time_text !== '-' ? ` (last commit ${view.time_text})` : '';
  return `${view.label || `Read-only view of commit ${view.commit_seq}`}${when}`;
}

/**
 * The store actions whose run the menu shows (the item's running form, the Store button's busy
 * state, the live region): `label` the idle text of the item, `running` its text while it runs,
 * `short` the Store button's word ("Store · verifying… 0:42").
 */
export const STORE_TASKS = Object.freeze({
  checkpoint: { label: 'Checkpoint', running: 'Writing a snapshot…', short: 'checkpointing' },
  mark: { label: 'Mark', running: 'Marking…', short: 'marking' },
  verify: { label: 'Verify the store', running: 'Verifying the store…', short: 'verifying' },
  compact: { label: 'Compact', running: 'Compacting…', short: 'compacting' },
  backup: { label: 'Back up', running: 'Backing up…', short: 'backing up' },
  backup_from_memory: { label: 'Back up from memory', running: 'Backing up from memory…', short: 'backing up' },
  view: { label: 'Open read-only here', running: 'Opening the view…', short: 'opening a view' },
  live: { label: 'Back to the live graph', running: 'Going back…', short: 'going back' },
  fork: { label: 'Fork', running: 'Forking…', short: 'forking' },
  atticFork: { label: 'Fork', running: 'Forking…', short: 'forking' },
  rollback: { label: 'Roll back', running: 'Rolling back…', short: 'rolling back' },
  restore: { label: 'Restore', running: 'Restoring…', short: 'restoring' },
  atticRemove: { label: 'Remove', running: 'Removing…', short: 'removing' },
  switch: { label: 'Switch to', running: 'Switching…', short: 'switching' },
  close: { label: 'Close', running: 'Closing…', short: 'closing' },
});

/** The entry of `STORE_TASKS` for `id` (an unknown id reads as itself). */
export function storeTask(id) {
  return STORE_TASKS[id] || { label: String(id), running: `${id}…`, short: String(id) };
}

/** Elapsed time as a clock: `0:07`, `0:42`, `12:05`, `1:02:03`. */
export function elapsedText(ms) {
  const total = Math.max(0, Math.floor((Number(ms) || 0) / 1000));
  const h = Math.floor(total / 3600);
  const m = Math.floor((total % 3600) / 60);
  const s = String(total % 60).padStart(2, '0');
  return h ? `${h}:${String(m).padStart(2, '0')}:${s}` : `${m}:${s}`;
}

/**
 * The running store action as the menu shows it, or `null`: `task` is `state.storeTask`
 * (`{id, key, startedAt, now}`, milliseconds).
 */
export function runningTask(task) {
  if (!task || !task.id) return null;
  const t = storeTask(task.id);
  const elapsed = elapsedText((task.now ?? task.startedAt) - task.startedAt);
  return { id: task.id, label: t.label, running: t.running, short: t.short, elapsed };
}

/**
 * Whether the item of action `id` shows its running form; `key` tells the items of one action
 * apart (the Restore of one attic entry among several): with a key, only the item whose key the
 * running action carries (`state.storeTask.key`).
 */
export function isRunning(task, id, key = undefined) {
  return !!(task && task.id === id && (key === undefined || task.key === key));
}

/**
 * The tooltip of an item: its own `title`, or, while a store action runs (every item that could
 * start another one is disabled then), `Wait for "Verify the store" to finish (0:42).`
 */
export function waitTitle(task, title) {
  const r = runningTask(task);
  return r ? `Wait for "${r.label}" to finish (${r.elapsed}).` : title;
}

/**
 * The attributes of the button of action `id` (bound with `v-bind`): the class `store-running`
 * and `aria-busy` while it runs, the tooltip (its running text with the elapsed time; while
 * another action runs, `waitTitle`; else `title`); `key` as in `isRunning`.
 */
export function taskButton(task, id, title, key = undefined) {
  const running = isRunning(task, id, key);
  const r = runningTask(task);
  return {
    class: { 'store-running': running },
    'aria-busy': String(running),
    title: running ? `${r.running} ${r.elapsed}` : waitTitle(task, title),
  };
}

/**
 * The text of the Store button in the top bar (`info` the `GET /api/store` answer, `view` the
 * read-only view, `task` the running action): `Store · #12 ▾`, `Store · verifying… 0:42 ▾`.
 */
export function storeButtonText(info, view, task) {
  const r = runningTask(task);
  const parts = ['Store'];
  if (r) parts.push(`${r.short}… ${r.elapsed}`);
  else if (info) parts.push(`#${info.commit_seq}`);
  if (view) parts.push(`viewing #${view.commit_seq}`);
  if (info && (info.maintenance || (info.damage_found && info.damage_found.length))) parts.push('DAMAGED');
  if (info && info.backup) parts.push('BACKUP');
  if (info && info.stopped) parts.push('STOPPED');
  return `${parts.join(' · ')} ▾`;
}

/** What the live region says when action `id` starts. */
export function taskStartText(id) {
  return `${storeTask(id).running.replace(/…$/, '')} started.`;
}

/** What the live region says when action `id` ended after `ms` (`ok`: without an error). */
export function taskEndText(id, ms, ok) {
  return `${storeTask(id).label} ${ok ? 'finished' : 'failed'} after ${elapsedText(ms)}.`;
}
