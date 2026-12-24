/**
 * Progress rows for the status bar (gui.md "Progress bar"): the daemon's `daemon_status.progress`
 * (feature `daemon_status.progress`), the same size-scan row derived from `scan` for a daemon
 * without it, and the app's own long work (an update download, a drain wait) from the update
 * store. The bar shows one row, by priority, plus "+N" for the rest.
 */
import { bytes } from './copy';
import { formatWaited } from './drainBlockers';
import type { Blocker, DaemonStatus, ProgressRow, UpdateState } from './types';

/** A size scan shows once it has run this long, or at once when it is a full pass. */
export const SCAN_SHOW_AFTER_MS = 10_000;
/** Other background passes have no figure; they show only when they run this long. */
export const PASS_SHOW_AFTER_MS = 60_000;

const KIND_LABEL: Record<string, string> = {
  du_scan: 'Measuring storage',
  old_tree_sweep: 'Checking old trees',
  old_tree_check: 'Checking old trees',
  catch_up: 'Catching up',
  reconcile: 'Reconciling workspaces',
  refresh_seeds: 'Refreshing seeds',
  watch_tracked: 'Watching workspaces',
  deps_auto_install: 'Installing dependencies',
  periodic_fetch: 'Fetching',
  deps_summary: 'Summarizing dependencies',
  config_poll: 'Reading config',
  volume_sample: 'Checking free space',
  snapshot_sweep: 'Releasing snapshots',
  trash_purge: 'Deleting trash',
  update_download: 'Downloading update',
  update_drain: 'Waiting for daemon work',
};

export function progressLabel(row: ProgressRow): string {
  return KIND_LABEL[row.kind] ?? row.kind.replace(/_/g, ' ');
}

function num(v: unknown): number | null {
  return typeof v === 'number' && Number.isFinite(v) && v >= 0 ? v : null;
}

function valid(v: unknown): v is ProgressRow {
  if (typeof v !== 'object' || v === null) return false;
  const r = v as Record<string, unknown>;
  return typeof r.id === 'string' && typeof r.kind === 'string';
}

function normal(r: ProgressRow): ProgressRow {
  return {
    id: r.id,
    source: r.source === 'app' ? 'app' : 'daemon',
    kind: r.kind,
    done: num(r.done),
    total: num(r.total),
    unit: typeof r.unit === 'string' ? r.unit : '',
    elapsed_ms: num(r.elapsed_ms),
    cancel: typeof r.cancel === 'string' ? r.cancel : null,
    ...(r.paused === true ? { paused: true } : {}),
    ...(num(r.measured_bytes) ? { measured_bytes: num(r.measured_bytes) as number } : {}),
  };
}

export function isDeterminate(row: ProgressRow): boolean {
  return row.done !== null && row.total !== null && row.total > 0;
}

/** 0–100, or null for work without a figure. */
export function percent(row: ProgressRow): number | null {
  if (!isDeterminate(row)) return null;
  return Math.min(100, Math.max(0, Math.floor(((row.done ?? 0) / (row.total ?? 1)) * 100)));
}

/** Whether the bar may offer Cancel for this row: the daemon names the action and lists the feature. */
export function canCancel(row: ProgressRow, status: DaemonStatus | undefined): boolean {
  return (
    row.source === 'daemon' &&
    row.kind === 'du_scan' &&
    row.cancel === 'cancel' &&
    (status?.features ?? []).includes('du.cancel')
  );
}

/**
 * The daemon's rows. A daemon without `progress` (0.3.6 and older) still reports the scan in
 * `scan`; its age comes from the `du_scan` blocker in `seal_check` when there is one.
 */
export function daemonProgress(status: DaemonStatus | undefined, now: number): ProgressRow[] {
  if (!status) return [];
  if (Array.isArray(status.progress)) return status.progress.filter(valid).map(normal);
  const scan = status.scan;
  if (!scan?.running && scan?.paused !== true) return [];
  const blocker = status.seal_check?.blockers.find(
    (b): b is Extract<Blocker, { kind: 'background_pass' }> =>
      b.kind === 'background_pass' && b.name === 'du_scan'
  );
  const started = blocker ? Date.parse(blocker.started_at) : NaN;
  return [
    {
      id: 'du_scan',
      source: 'daemon',
      kind: 'du_scan',
      done: scan.done,
      total: scan.done + scan.queued + scan.active,
      unit: 'units',
      elapsed_ms: Number.isFinite(started) ? Math.max(0, now - started) : null,
      cancel: null,
      ...(scan.paused === true ? { paused: true } : {}),
    },
  ];
}

/** The app's own long work, from the update store's state (already pushed by `strata://update-state`). */
export function appProgress(state: UpdateState | undefined): ProgressRow[] {
  if (state?.phase === 'downloading') {
    const received = num(state.received);
    const total = num(state.total);
    const bytes = received !== null && total !== null && total > 0;
    const pct = num(state.pct);
    return [
      {
        id: 'update_download',
        source: 'app',
        kind: 'update_download',
        done: bytes ? received : pct,
        total: bytes ? total : pct === null ? null : 100,
        unit: bytes ? 'bytes' : '%',
        elapsed_ms: null,
        cancel: null,
      },
    ];
  }
  if (state?.phase === 'draining')
    return [
      {
        id: 'update_drain',
        source: 'app',
        kind: 'update_drain',
        done: null,
        total: null,
        unit: 's',
        elapsed_ms: state.waited_s === undefined ? null : state.waited_s * 1000,
        cancel: null,
      },
    ];
  return [];
}

function shown(row: ProgressRow, scanFull: boolean): boolean {
  if (row.source === 'app') return true;
  if (row.kind === 'du_scan')
    return scanFull || row.elapsed_ms === null || row.elapsed_ms >= SCAN_SHOW_AFTER_MS;
  return isDeterminate(row) || (row.elapsed_ms ?? 0) >= PASS_SHOW_AFTER_MS;
}

/** Priority: the app's own work first (the person started it), then work with a figure, then the rest. */
function rank(row: ProgressRow): number {
  if (row.source === 'app') return 0;
  return isDeterminate(row) ? 1 : 2;
}

export interface ProgressView {
  row: ProgressRow;
  label: string;
  /** "120 of 300 · 2 min 10 s", or the elapsed time alone. */
  detail: string;
  percent: number | null;
  /** How many other rows are hidden behind "+N". */
  more: number;
  /** Labels of the rows behind "+N", for the tooltip. */
  others: string[];
  cancel: boolean;
}

function figure(row: ProgressRow): string {
  if (!isDeterminate(row)) return '';
  if (row.unit === '%') return `${row.done} %`;
  if (row.unit === 'bytes') {
    const mb = (n: number) => (n / 1_000_000).toFixed(1);
    return `${mb(row.done ?? 0)} of ${mb(row.total ?? 0)} MB`;
  }
  return `${row.done} of ${row.total}`;
}

/**
 * `privateBytes`: the daemon lists `du.measured_private`, so the scan row's `measured_bytes` is
 * the private size. A 0.3.8 daemon sends the allocated size under that name, which counts a
 * shared clone extent once per file, so without the feature the bytes are left out.
 */
export function progressDetail(row: ProgressRow, privateBytes = false): string {
  // A paused scan (a drain holds it back) says so; it keeps its figure and Cancel.
  const parts = [row.paused ? 'Paused' : '', figure(row)];
  // 0.3.8: the size scan also says how much it has measured so far (units are uneven, so this
  // is a running total, not a percentage). The bytes are the private size (APFS private size),
  // not the allocated size, which counts shared clone extents once per file.
  if (row.kind === 'du_scan' && privateBytes && row.measured_bytes)
    parts.push(`${bytes(row.measured_bytes)} private`);
  if (row.elapsed_ms !== null) parts.push(formatWaited(row.elapsed_ms / 1000));
  return parts.filter(Boolean).join(' · ');
}

/** The one row the bar shows, or null when nothing long runs. */
export function progressView(
  status: DaemonStatus | undefined,
  update: UpdateState | undefined,
  now: number
): ProgressView | null {
  const scanFull = status?.scan?.full === true;
  const rows = [...appProgress(update), ...daemonProgress(status, now)]
    .filter((r) => shown(r, scanFull))
    .sort((a, b) => rank(a) - rank(b));
  const [row, ...rest] = rows;
  if (!row) return null;
  return {
    row,
    label: progressLabel(row),
    detail: progressDetail(row, (status?.features ?? []).includes('du.measured_private')),
    percent: percent(row),
    more: rest.length,
    others: rest.map(progressLabel),
    cancel: canCancel(row, status),
  };
}

/**
 * Poll `daemon_status` fast (1 s) only while a daemon row with a figure shows and moves: a paused
 * scan does not move until the drain ends, so it keeps the normal pace.
 */
export function wantsFastPoll(status: DaemonStatus | undefined, now: number): boolean {
  const scanFull = status?.scan?.full === true;
  return daemonProgress(status, now).some(
    (r) => isDeterminate(r) && !r.paused && shown(r, scanFull)
  );
}
