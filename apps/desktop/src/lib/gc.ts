/**
 * Garbage collection from the app (gui.md §5.5, D11): what a gc would take, whether one may run
 * now, how far the background deletion is, and what the last run did. Pure; the numbers come from
 * the daemon's dry run, `du` and `daemon_status.purge`.
 */
import { daemonCopy, type GcBlocked, type UnknownWork } from './daemonCopy';
import type { StorageView, TrashSize } from './daemonPanel';
import { warningParts } from './statusBar';
import { reason } from './tauri';
import type { DaemonStatus, GcPreviewReply, GcReply, GuiError } from './types';

const t = daemonCopy.gc;

/**
 * The daemon stages trash for its background deletion and reports how that goes (`gc.purge`).
 * An older one deletes before it answers, which can take an hour, so it keeps the CLI's command.
 */
export function canPreviewGc(status: DaemonStatus | undefined): boolean {
  return status?.features?.includes('gc.purge') === true;
}

export function canRunGc(status: DaemonStatus | undefined): boolean {
  return canPreviewGc(status) && status?.features?.includes('gc.guarded') === true;
}

/** The requests that publish or push (daemon.rs has the same list). */
const PUBLISHING = ['publish', 'publish_execute', 'push', 'chain_resolve'];

/**
 * Why the daemon's status says that no gc may start now, or null. After an unknown publish or push
 * outcome nothing may be removed that could show how it ended. The back end checks again at
 * the click and the daemon guards the collection itself. `gcFailed` handles either refusal.
 */
export function gcBlocked(status: DaemonStatus | undefined): GcBlocked | null {
  const { warnings, inflight, catch_up } = status ?? {};
  // `inflight` has everybody's requests, and no dry run.
  const runs = (method: string) =>
    Array.isArray(inflight) && inflight.some((r) => r.method === method);
  if (runs('gc')) return { kind: 'running' };
  // `catch_up` is null when the daemon could not read its store, which has the unknown publishes.
  if (!Array.isArray(warnings) || !Array.isArray(inflight) || catch_up === null)
    return { kind: 'unsure' };
  const parts = warnings.map(warningParts);
  const named = (kind: string, field: string) =>
    parts.filter((w) => w.kind === kind).map((w) => String(w.payload[field] ?? ''));
  const publishes = named('UnknownPublish', 'id');
  const pushes = named('UnknownPush', 'repo');
  if (publishes.length + pushes.length > 0) return { kind: 'unknown', publishes, pushes };
  return PUBLISHING.some(runs) ? { kind: 'publishing' } : null;
}

/** Why no gc may start now, in words, or null. `running`: this app's own call is out. */
export function gcOff(status: DaemonStatus | undefined, running: boolean): string | null {
  if (running) return t.running;
  const why = gcBlocked(status);
  if (why) return t.blocked(why);
  return canRunGc(status) ? null : t.upgrade;
}

export interface ReclaimView {
  /** Trash entries a gc would take now, or while not `exact` all that are old enough. */
  eligible: number;
  /** The dry run has counted them, so the `refused` ones are known and left out. */
  exact: boolean;
  /** Too young: a later gc takes them. */
  young: number;
  /** Old entries that something still points to. */
  refused: string[];
  floorSecs: number;
  /** An estimate for all old entries that have been measured, the `refused` ones included. */
  size: TrashSize | null;
  /** Entries the size leaves out. */
  unmeasured: number;
}

/**
 * What the trash holds. The dry run knows exactly what gc would take; until it has answered,
 * `du` gives the entries by age, the ones gc would refuse included. Sizes come from `du` only.
 */
export function reclaimView(
  trash: StorageView['trash'],
  reply: GcPreviewReply | undefined
): ReclaimView | null {
  const preview = reply?.preview;
  const exact = typeof preview?.trash_eligible === 'number' ? preview : undefined;
  const eligible = exact?.trash_eligible ?? trash?.eligible;
  const floorSecs = exact?.floor_secs ?? trash?.floorSecs;
  if (eligible === undefined || floorSecs === undefined) return null;
  return {
    eligible,
    exact: exact !== undefined,
    young: exact?.trash_young ?? trash?.young ?? 0,
    refused: exact?.trash_refused ?? [],
    floorSecs,
    size: eligible > 0 ? (trash?.size ?? null) : null,
    unmeasured: trash?.unmeasured ?? 0,
  };
}

/** The background deletion, counted since the daemon started. */
export interface PurgeView {
  pending: number;
  running: boolean;
  entries: number;
  files: number;
  stuck: string[];
  /** The last thing that went wrong, or why the queue cannot be read. */
  error: string | null;
}

export function purgeView(status: DaemonStatus | undefined): PurgeView | null {
  const p = status?.purge;
  if (!p) return null;
  if ('error' in p)
    return { pending: 0, running: false, entries: 0, files: 0, stuck: [], error: p.error };
  return {
    pending: p.pending_entries,
    running: p.running,
    entries: p.entries_removed,
    files: p.files_removed,
    stuck: p.stuck,
    error: p.last_error ?? null,
  };
}

/** How the last gc this app started ended. */
export interface GcOutcome {
  ok: boolean;
  /** False when it was refused before it began. */
  ran: boolean;
  /** Epoch ms of the answer. */
  at: number;
  title: string;
  /** One line per repo with news, then the leftover directories. */
  lines: string[];
}

export function gcDone(reply: GcReply, at: number): GcOutcome {
  const r = t.result;
  const staged = reply.trash?.staged ?? 0;
  const orphans = reply.orphans?.length ?? 0;
  const repos = (reply.done ?? []).flatMap(({ repo, report }) => {
    const bases = report?.base_gens ?? 0;
    const deps = report?.deps_sets ?? 0;
    const stuck = report?.stuck?.length ?? 0;
    return bases + deps + stuck > 0 ? [r.repo(repo, bases, deps, stuck)] : [];
  });
  return {
    ok: true,
    ran: true,
    at,
    title: staged > 0 ? r.queued(staged) : r.nothing,
    lines: [
      ...repos,
      ...(reply.skipped ?? []).map((s) => r.skipped(s.repo, s.error?.message ?? 'Busy')),
      ...(orphans > 0 ? [r.orphans(orphans)] : []),
      ...(reply.orphan_warnings ?? []).map((w) => w.message),
    ],
  };
}

/** The back end's refusal `unknown_outcome` names them as `gcBlocked` does. */
function unknownWork(detail: unknown): UnknownWork {
  const { publishes, pushes } = (detail ?? {}) as { publishes?: unknown; pushes?: unknown };
  const names = (v: unknown) => (Array.isArray(v) ? v.map((x) => String(x ?? '')) : []);
  return { publishes: names(publishes), pushes: names(pushes) };
}

/** The back end marks what stopped a gc before it was sent (error.rs `not_sent`). */
const notSent = (e: GuiError): boolean =>
  (e.detail as { not_sent?: unknown } | null)?.not_sent === true;

export function gcFailed(e: GuiError, at: number): GcOutcome {
  const r = t.result;
  const ended = (ran: boolean, title: string): GcOutcome => ({
    ok: false,
    ran,
    at,
    title,
    lines: [],
  });
  switch (reason(e)) {
    // The second: this app's own, from before its window was loaded again.
    case 'gc_running':
    case 'request_in_flight':
      return ended(false, r.busy);
    case 'unknown_outcome':
      return ended(false, r.unknown(unknownWork(e.detail)));
    case 'publishing':
      return ended(false, r.publishing);
    case 'unsure':
      return ended(false, r.refused(e.message));
    case 'rpc_failed':
      // An older daemon can reject the field after a restart. A broken
      // reply also carries rpc_failed, but gives no proof of refusal.
      return (e.detail as { rpc?: string } | null)?.rpc === 'Failed'
        ? ended(false, r.refused(e.message))
        : ended(true, r.failed(e.message));
    case 'daemon_down':
      return ended(false, r.down);
    case 'socket_closed':
      return ended(true, r.lost);
    default:
      return notSent(e) ? ended(false, r.refused(e.message)) : ended(true, r.failed(e.message));
  }
}
