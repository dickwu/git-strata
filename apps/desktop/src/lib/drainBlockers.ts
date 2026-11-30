import type { Blocker, GuiError, UpdateState } from './types';

/** Short names for the daemon's named background passes (`Drain::background`). Unknown names show raw. */
const PASS_NAMES: Record<string, string> = {
  du_scan: 'size scan',
  old_tree_sweep: 'old-tree sweep',
  old_tree_check: 'old-tree check',
  catch_up: 'catch-up',
  reconcile: 'reconcile',
  refresh_seeds: 'seed refresh',
  watch_tracked: 'tracked-repo watch',
  deps_auto_install: 'dependency install',
  periodic_fetch: 'periodic fetch',
  deps_summary: 'dependency summary',
  config_poll: 'config check',
  volume_sample: 'volume sample',
  trash_purge: 'trash purge',
};

export function passName(name: string): string {
  return PASS_NAMES[name] ?? name;
}

/** `since` is RFC 3339, or serde's `{ secs_since_epoch }` object on older rows. */
function startedMs(value: unknown): number | null {
  if (typeof value === 'string') {
    const ms = Date.parse(value);
    return Number.isNaN(ms) ? null : ms;
  }
  if (value && typeof value === 'object' && 'secs_since_epoch' in value) {
    const secs = (value as { secs_since_epoch: unknown }).secs_since_epoch;
    return typeof secs === 'number' ? secs * 1000 : null;
  }
  return null;
}

/** "(3 min)" once a minute has passed, "" before that or when the start is unknown. */
function age(blocker: Blocker, nowMs: number): string {
  const at = startedMs('started_at' in blocker ? blocker.started_at : blocker.since);
  if (at === null) return '';
  const minutes = Math.floor((nowMs - at) / 60_000);
  return minutes >= 1 ? ` (${minutes} min)` : '';
}

function label(blocker: Blocker): string {
  switch (blocker.kind) {
    case 'background_pass':
      return passName(blocker.name);
    case 'request':
      return [blocker.method, blocker.repo, blocker.session].filter(Boolean).join(' ');
    case 'repo_lock':
      return [blocker.method, 'on', blocker.repo].join(' ');
    case 'session_queue':
      return `${blocker.method} for ${blocker.session}`;
    default:
      // A kind a newer daemon added.
      return String((blocker as { kind?: unknown }).kind ?? 'unknown work');
  }
}

/** "size scan (3 min), old-tree sweep" */
export function describeBlockers(blockers: Blocker[], nowMs: number = Date.now()): string {
  return blockers.map((blocker) => `${label(blocker)}${age(blocker, nowMs)}`).join(', ');
}

/** The "Draining" line of the restart, update and move dialogs. `null` falls back to each dialog's older sentence. */
export function drainingText(
  state: Extract<UpdateState, { phase: 'draining' }>,
  nowMs: number = Date.now()
): string | null {
  if (state.blockers?.length) return `Waiting for: ${describeBlockers(state.blockers, nowMs)}.`;
  if (state.hidden) return "The daemon reports work this version can't list.";
  return null;
}

/** The blockers of a refused or timed-out drain: the error's own, or the move's `detail.drain`. */
export function errorBlockers(error: GuiError | null | undefined): Blocker[] {
  const detail = error?.detail;
  if (!detail || typeof detail !== 'object') return [];
  const own = (detail as { blockers?: unknown }).blockers;
  const moved = (detail as { drain?: { blockers?: unknown } | null }).drain?.blockers;
  const list = Array.isArray(own) ? own : Array.isArray(moved) ? moved : [];
  return list as Blocker[];
}

const DRAIN_REASONS = new Set(['drain_timeout', 'daemon_busy', 'move_drain_timeout', 'move_daemon_busy']);

/** Reasons that mean "work blocked the drain, nothing was changed". For `move_restored` the cause is in `detail.drain`. */
export function drainRefusal(error: GuiError | null | undefined): string | null {
  const detail = error?.detail as { reason?: unknown; drain?: { reason?: unknown } | null } | undefined;
  const why = typeof detail?.reason === 'string' ? detail.reason : null;
  if (why && DRAIN_REASONS.has(why)) return why;
  const inner = detail?.drain?.reason;
  return typeof inner === 'string' && DRAIN_REASONS.has(inner) ? inner : null;
}

/** The error message plus what blocked, e.g. "...writes are open again. Waiting on: size scan (3 min)". */
export function drainErrorCopy(error: GuiError, nowMs: number = Date.now()): string | null {
  if (!drainRefusal(error)) return null;
  const blockers = errorBlockers(error);
  return blockers.length
    ? `${error.message} Blocked by: ${describeBlockers(blockers, nowMs)}.`
    : error.message;
}
