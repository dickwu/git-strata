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
  snapshot_sweep: 'snapshot release',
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

/** "45 s", "4 min", "4 min 10 s". */
export function formatWaited(seconds: number): string {
  const s = Math.max(0, Math.floor(seconds));
  if (s < 60) return `${s} s`;
  const rest = s % 60;
  return rest ? `${Math.floor(s / 60)} min ${rest} s` : `${Math.floor(s / 60)} min`;
}

function confirming(blockers: Blocker[]): Blocker | undefined {
  return blockers.find((b) => b.kind === 'request' && b.phase === 'confirming');
}

/** The "Draining" line of the restart, update and move dialogs. `null` falls back to each dialog's older sentence. */
export function drainingText(
  state: Extract<UpdateState, { phase: 'draining' }>,
  nowMs: number = Date.now()
): string | null {
  const waited =
    state.waited_s && state.waited_s >= 5 ? ` Waited ${formatWaited(state.waited_s)}.` : '';
  if (state.blockers?.length) {
    const person = confirming(state.blockers);
    const prompt = person ? ` ${label(person)} is waiting for a Touch ID prompt.` : '';
    return `Waiting for: ${describeBlockers(state.blockers, nowMs)}.${waited}${prompt}`;
  }
  if (state.hidden) return `The daemon reports work this version can't list.${waited}`;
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

const DRAIN_REASONS = new Set([
  'drain_timeout',
  'daemon_busy',
  'move_drain_timeout',
  'move_daemon_busy',
]);

/** Reasons that mean "work blocked the drain, nothing was changed". For `move_restored` the cause is in `detail.drain`. */
export function drainRefusal(error: GuiError | null | undefined): string | null {
  const detail = error?.detail as
    { reason?: unknown; drain?: { reason?: unknown } | null } | undefined;
  const why = typeof detail?.reason === 'string' ? detail.reason : null;
  if (why && DRAIN_REASONS.has(why)) return why;
  const inner = detail?.drain?.reason;
  return typeof inner === 'string' && DRAIN_REASONS.has(inner) ? inner : null;
}

/**
 * What a refused or timed-out drain means, in full: why, what changed
 * (nothing), and what is still running. `null` for any other error.
 */
export function drainErrorCopy(error: GuiError, nowMs: number = Date.now()): string | null {
  const why = drainRefusal(error);
  if (!why) return null;
  const move = why.startsWith('move_');
  const blockers = errorBlockers(error);
  const still = blockers.length ? ` Still running: ${describeBlockers(blockers, nowMs)}.` : '';
  const person = confirming(blockers);
  if (person) {
    return `The daemon can’t ${move ? 'move' : 'restart'} while a request is waiting for you: ${label(person)} is waiting for a Touch ID prompt. Answer or cancel that prompt, then try again. Nothing was changed.`;
  }
  if (why === 'drain_timeout' || why === 'move_drain_timeout') {
    const detail = (error.detail ?? {}) as {
      waited_s?: unknown;
      drain?: { waited_s?: unknown } | null;
    };
    const raw = typeof detail.waited_s === 'number' ? detail.waited_s : detail.drain?.waited_s;
    const waited = typeof raw === 'number' ? formatWaited(raw) : '3 min';
    return `The daemon stayed busy for ${waited} after new writes were paused, so the ${move ? 'move' : 'restart'} was called off. Nothing was changed and writes are open again.${still}`;
  }
  return `The daemon can’t ${move ? 'move' : 'restart'} yet: this daemon can’t pause its work first. Nothing was changed and writes stayed open.${still}`;
}
