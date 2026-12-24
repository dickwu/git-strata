/**
 * Garbage collection from the app (gui.md §5.5, D11): what a gc would take, whether one may run
 * now, how far the background deletion is, and what the last run did. Pure; the numbers come from
 * the daemon's dry run, `du` and `daemon_status.purge`.
 */
import { daemonCopy, type GcBlocked } from './daemonCopy';
import type { StorageView, TrashSize } from './daemonPanel';
import { warningParts } from './statusBar';
import { reason } from './tauri';
import type { DaemonStatus, GcPreviewReply, GcReply, GuiError } from './types';

const t = daemonCopy.gc;

/**
 * The daemon stages trash for its background deletion and reports how that goes (`gc.purge`).
 * An older one deletes before it answers, which can take an hour, so it keeps the CLI's command.
 */
export function canRunGc(status: DaemonStatus | undefined): boolean {
  return status?.features?.includes('gc.purge') === true;
}

/**
 * Why no gc may start now, or null. After an unknown publish or push outcome nothing may be
 * removed that could show how it ended (skills/git-strata: no gc after `Unknown`), and the
 * daemon itself does not refuse one.
 *
 * `running`: this app's own call is out. Somebody else's gc shows as a blocker of `seal_check`.
 * `inflight` would not do: it also lists dry runs, the app's own included.
 */
export function gcBlocked(status: DaemonStatus | undefined, running: boolean): GcBlocked | null {
  const warnings = (Array.isArray(status?.warnings) ? status.warnings : []).map(warningParts);
  const named = (kind: string, field: string) =>
    warnings.filter((w) => w.kind === kind).map((w) => String(w.payload[field] ?? ''));
  const publishes = named('UnknownPublish', 'id');
  const pushes = named('UnknownPush', 'repo');
  if (publishes.length + pushes.length > 0) return { kind: 'unknown', publishes, pushes };
  const other = status?.seal_check?.blockers.some((b) => b.kind === 'request' && b.method === 'gc');
  return running || other ? { kind: 'running' } : null;
}

export interface ReclaimView {
  /** Trash entries a gc would take now. */
  eligible: number;
  /** Too young: a later gc takes them. */
  young: number;
  /** Old entries that something still points to. */
  refused: string[];
  floorSecs: number;
  /** An estimate for the eligible entries that have been measured. */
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

export function gcFailed(e: GuiError, at: number): GcOutcome {
  const r = t.result;
  const ended = (title: string): GcOutcome => ({ ok: false, at, title, lines: [] });
  if (reason(e) === 'gc_running') return ended(r.busy);
  if (e.code === 'Unknown') return ended(r.unknown);
  return ended(r.failed(e.message));
}
