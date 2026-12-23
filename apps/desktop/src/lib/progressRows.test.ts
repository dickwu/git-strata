import { describe, expect, test } from 'bun:test';
import {
  appProgress,
  canCancel,
  daemonProgress,
  progressView,
  wantsFastPoll,
} from './progressRows';
import type { DaemonStatus, ProgressRow, UpdateState } from './types';

const NOW = Date.parse('2026-12-02T12:00:00Z');
const ago = (ms: number) => new Date(NOW - ms).toISOString();

function status(extra: Partial<DaemonStatus>): DaemonStatus {
  return {
    holds: [],
    reconcile: { runs: 0, last: null },
    repo_waiting: {},
    verify: null,
    warnings: [],
    ...extra,
  };
}

const scanRow = (over: Partial<ProgressRow> = {}): ProgressRow => ({
  id: 'du_scan',
  source: 'daemon',
  kind: 'du_scan',
  done: 120,
  total: 300,
  unit: 'units',
  elapsed_ms: 130_000,
  cancel: 'cancel',
  ...over,
});

describe('daemon rows', () => {
  test('a new daemon sends the rows; Cancel needs the du.cancel feature too', () => {
    const s = status({ progress: [scanRow()], features: ['daemon_status.progress', 'du.cancel'] });
    const v = progressView(s, undefined, NOW)!;
    expect(v.label).toBe('Measuring storage');
    expect(v.detail).toBe('120 of 300 · 2 min 10 s');
    expect(v.percent).toBe(40);
    expect(v.cancel).toBe(true);
    expect(canCancel(scanRow(), status({ features: ['daemon_status.progress'] }))).toBe(false);
  });

  test('0.3.8 scan row: the private bytes measured so far show beside the unit count', () => {
    const s = status({
      progress: [scanRow({ measured_bytes: 3_500_000_000_000 })],
      features: ['daemon_status.progress', 'du.cancel', 'du.measured_private'],
    });
    expect(progressView(s, undefined, NOW)!.detail).toBe(
      '120 of 300 · 3.2 TB private · 2 min 10 s'
    );
    // A 0.3.8 daemon sends the allocated size under that name and does not list the feature:
    // the bytes are left out rather than labelled "private".
    const old = status({
      progress: [scanRow({ measured_bytes: 3_500_000_000_000 })],
      features: ['daemon_status.progress', 'du.cancel'],
    });
    expect(progressView(old, undefined, NOW)!.detail).toBe('120 of 300 · 2 min 10 s');
    // Zero or junk is left out, even when the daemon lists the feature.
    const none = status({
      progress: [scanRow({ measured_bytes: 0 })],
      features: ['du.measured_private'],
    });
    expect(progressView(none, undefined, NOW)!.detail).toBe('120 of 300 · 2 min 10 s');
  });

  test('a snapshot sweep reads as words, not as the name of the pass', () => {
    const row = scanRow({ id: 'snapshot_sweep', kind: 'snapshot_sweep', done: null, total: null });
    const s = status({ progress: [row], features: ['daemon_status.progress'] });
    expect(progressView(s, undefined, NOW)!.label).toBe('Releasing snapshots');
  });

  test('an old daemon (no progress key) gets the scan row from scan and seal_check, without Cancel', () => {
    const s = status({
      features: ['daemon.seal_check'],
      scan: { running: true, active: 4, queued: 176, done: 120, full: false, unresolved_n: 0 },
      seal_check: {
        idle: false,
        blockers: [{ kind: 'background_pass', name: 'du_scan', started_at: ago(75 * 60_000) }],
        more: 0,
      },
    });
    const rows = daemonProgress(s, NOW);
    expect(rows).toHaveLength(1);
    expect(rows[0]).toMatchObject({ done: 120, total: 300, cancel: null });
    expect(rows[0].elapsed_ms).toBe(75 * 60_000);
    const v = progressView(s, undefined, NOW)!;
    expect(v.detail).toBe('120 of 300 · 75 min');
    expect(v.cancel).toBe(false);
    expect(wantsFastPoll(s, NOW)).toBe(true);
  });

  test('a short scan does not flash the bar; a full pass shows at once', () => {
    const short = status({ progress: [scanRow({ elapsed_ms: 3_000 })] });
    expect(progressView(short, undefined, NOW)).toBeNull();
    expect(wantsFastPoll(short, NOW)).toBe(false);
    const full = status({
      progress: [scanRow({ elapsed_ms: 3_000 })],
      scan: { running: true, active: 1, queued: 9, done: 0, full: true, unresolved_n: 0 },
    });
    expect(progressView(full, undefined, NOW)?.row.kind).toBe('du_scan');
  });

  test('a paused scan row is shown without fast polling', () => {
    const features = ['daemon_status.progress', 'du.cancel'];
    const s = status({
      features,
      progress: [scanRow({ paused: true })],
      scan: {
        running: true,
        paused: true,
        active: 0,
        queued: 180,
        done: 120,
        full: true,
        unresolved_n: 0,
      },
    });
    const v = progressView(s, undefined, NOW)!;
    expect(v.label).toBe('Measuring storage');
    expect(v.detail).toBe('Paused · 120 of 300 · 2 min 10 s');
    expect(v.cancel).toBe(true);
    expect(wantsFastPoll(s, NOW)).toBe(false);
    // An old daemon without progress rows: the paused flag comes from scan.
    const old = status({
      scan: {
        running: true,
        paused: true,
        active: 0,
        queued: 180,
        done: 120,
        full: true,
        unresolved_n: 0,
      },
    });
    expect(daemonProgress(old, NOW)[0].paused).toBe(true);
    expect(wantsFastPoll(old, NOW)).toBe(false);
    // A 0.3.6 daemon never sends paused: the row is a running one.
    const legacy = status({ progress: [scanRow()] });
    expect(daemonProgress(legacy, NOW)[0].paused).toBeUndefined();
    expect(wantsFastPoll(legacy, NOW)).toBe(true);
  });

  test('an idle daemon has no bar and no fast poll', () => {
    for (const s of [status({ progress: [] }), status({}), undefined]) {
      expect(progressView(s, undefined, NOW)).toBeNull();
      expect(wantsFastPoll(s, NOW)).toBe(false);
    }
  });

  test('other passes have no figure, show after a minute and never ask for the fast poll', () => {
    const pass = (elapsed: number): ProgressRow => ({
      ...scanRow({ id: 'reconcile', kind: 'reconcile', done: null, total: null, cancel: null }),
      unit: 's',
      elapsed_ms: elapsed,
    });
    expect(progressView(status({ progress: [pass(20_000)] }), undefined, NOW)).toBeNull();
    const v = progressView(status({ progress: [pass(90_000)] }), undefined, NOW)!;
    expect([v.label, v.detail, v.percent]).toEqual(['Reconciling workspaces', '1 min 30 s', null]);
    expect(wantsFastPoll(status({ progress: [pass(90_000)] }), NOW)).toBe(false);
  });

  test('malformed rows from a newer daemon are dropped or normalized, never thrown on', () => {
    const s = status({
      progress: [
        { nope: 1 } as unknown as ProgressRow,
        scanRow({ total: -1, unit: 7 as unknown as string }),
      ],
    });
    const rows = daemonProgress(s, NOW);
    expect(rows).toHaveLength(1);
    expect(rows[0]).toMatchObject({ total: null, unit: '' });
  });
});

describe('app rows and priority', () => {
  test('a download shows bytes, or percent when the size is unknown', () => {
    const bytes = appProgress({
      phase: 'downloading',
      pct: 50,
      received: 5_000_000,
      total: 10_000_000,
    } as UpdateState);
    expect(bytes[0]).toMatchObject({
      source: 'app',
      done: 5_000_000,
      total: 10_000_000,
      unit: 'bytes',
    });
    const pct = appProgress({ phase: 'downloading', pct: 30 } as UpdateState);
    expect(pct[0]).toMatchObject({ done: 30, total: 100, unit: '%' });
  });

  test('the app row comes first and the scan goes behind +1', () => {
    const s = status({ progress: [scanRow()], features: ['du.cancel'] });
    const drain = {
      phase: 'draining',
      inflight: [],
      background: [],
      waited_s: 45,
    } as unknown as UpdateState;
    const v = progressView(s, drain, NOW)!;
    expect(v.row.kind).toBe('update_drain');
    expect([v.label, v.detail, v.more, v.others]).toEqual([
      'Waiting for daemon work',
      '45 s',
      1,
      ['Measuring storage'],
    ]);
    expect(v.cancel).toBe(false);
  });
});
