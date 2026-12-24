import { describe, expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { daemonCopy } from './daemonCopy';
import { canRunGc, gcBlocked, gcDone, gcFailed, purgeView, reclaimView } from './gc';
import type { DaemonStatus, GcPreviewReply, GcReply, Inflight } from './types';
import type { StorageView } from './daemonPanel';

const fx = <T>(name: string): T =>
  JSON.parse(
    readFileSync(join(import.meta.dir, '../../src-tauri/tests/fixtures/p1', `${name}.json`), 'utf8')
  ) as T;

const status = (o: Partial<DaemonStatus> = {}): DaemonStatus => ({
  ...fx<DaemonStatus>('daemon_status'),
  features: ['daemon_status.activity', 'daemon.seal_check', 'gc.purge'],
  ...o,
});

const trash = (o: Partial<NonNullable<StorageView['trash']>> = {}): StorageView['trash'] => ({
  entries: 1796,
  eligible: 1790,
  young: 6,
  unmeasured: 0,
  floorSecs: 3600,
  gc: 'git-strata gc',
  size: { min: 12, max: 33, asOf: '2026-12-24T10:00:00Z' },
  queued: null,
  ...o,
});

const request = (method: string): Inflight => ({
  method,
  phase: 'running',
  started_at: '2026-12-24T10:00:00Z',
});

describe('canRunGc', () => {
  test('only for a daemon that deletes in the background and reports it', () => {
    expect(canRunGc(status())).toBe(true);
    expect(canRunGc(status({ features: ['daemon_status.activity'] }))).toBe(false);
    expect(canRunGc(undefined)).toBe(false);
  });
});

describe('gcBlocked', () => {
  test('nothing in the way', () => {
    expect(gcBlocked(status(), false)).toBeNull();
    expect(
      gcBlocked(status({ warnings: ['StorePoisoned', { LongHold: { repo: 'web' } }] }), false)
    ).toBeNull();
  });

  test('an unknown publish or push outcome names what is unknown', () => {
    const warnings = [
      { UnknownPublish: { id: 12 } },
      { UnknownPush: { repo: 'web', commit: 'c', scene: null } },
      { UnknownPublish: { id: 15 } },
    ];
    const why = gcBlocked(status({ warnings }), false);
    expect(why).toEqual({ kind: 'unknown', publishes: ['12', '15'], pushes: ['web'] });
    expect(daemonCopy.gc.blocked(why!)).toBe(
      'Off while the result of publishes 12 and 15 and a push to web is unknown, so that nothing is removed that could show how it ended. The daemon status lists it under Warnings.'
    );
    expect(
      daemonCopy.gc.blocked(
        gcBlocked(status({ warnings: [{ UnknownPublish: { id: 7 } }] }), false)!
      )
    ).toStartWith('Off while the result of publish 7 is unknown, so');
    // A warning without its id still blocks.
    const unnamed = gcBlocked(status({ warnings: [{ UnknownPublish: null }] }), false);
    expect(unnamed).toEqual({ kind: 'unknown', publishes: [''], pushes: [] });
    expect(daemonCopy.gc.blocked(unnamed!)).toContain('the result of a publish is unknown');
  });

  test('a gc that runs: this app started it, or anybody else did', () => {
    expect(gcBlocked(status(), true)).toEqual({ kind: 'running' });
    const inflight = [request('publish'), request('gc')];
    expect(gcBlocked(status({ inflight }), false)).toEqual({ kind: 'running' });
    expect(gcBlocked(status({ inflight: [request('publish')] }), false)).toBeNull();
  });

  test('seal_check, which lists only the first 20 requests, is not asked', () => {
    const seal_check = { idle: false, blockers: [], more: 1 };
    expect(gcBlocked(status({ seal_check, inflight: [request('gc')] }), false)).toEqual({
      kind: 'running',
    });
  });

  test('a status without a list of warnings is no permission', () => {
    for (const warnings of [undefined, null, {}]) {
      const why = gcBlocked(status({ warnings: warnings as unknown as unknown[] }), false);
      expect(why).toEqual({ kind: 'unsure' });
      expect(daemonCopy.gc.blocked(why!)).toBe(
        'Off, because the daemon does not say whether the result of a publish or push is unknown.'
      );
    }
    expect(gcBlocked(undefined, false)).toEqual({ kind: 'unsure' });
  });

  test('a running gc and an unknown outcome: the outcome is the reason that stays', () => {
    const warnings = [{ UnknownPublish: { id: 12 } }];
    expect(gcBlocked(status({ warnings }), true)).toMatchObject({ kind: 'unknown' });
  });
});

describe('reclaimView', () => {
  test("the daemon's dry run counts what gc really takes; du has the sizes", () => {
    const preview: GcPreviewReply = {
      dry_run: true,
      preview: {
        floor_secs: 3600,
        trash_eligible: 1788,
        trash_young: 7,
        trash_refused: ['/d/store/trash/1-a', '/d/store/trash/2-b'],
      },
    };
    expect(reclaimView(trash(), preview)).toEqual({
      eligible: 1788,
      exact: true,
      young: 7,
      refused: ['/d/store/trash/1-a', '/d/store/trash/2-b'],
      floorSecs: 3600,
      size: { min: 12, max: 33, asOf: '2026-12-24T10:00:00Z' },
      unmeasured: 0,
    });
  });

  test('until the dry run answers, du has the counts by age, what gc would refuse included', () => {
    expect(reclaimView(trash(), undefined)).toEqual({
      eligible: 1790,
      exact: false,
      young: 6,
      refused: [],
      floorSecs: 3600,
      size: { min: 12, max: 33, asOf: '2026-12-24T10:00:00Z' },
      unmeasured: 0,
    });
  });

  test('the dry run alone is enough while du has not answered', () => {
    const v = reclaimView(null, fx<GcPreviewReply>('gc_preview'))!;
    expect(v.floorSecs).toBe(3600);
    expect([v.eligible, v.refused, v.size, v.unmeasured]).toEqual([0, [], null, 0]);
    expect(v.young).toBeGreaterThan(0);
  });

  test('neither answer, or a dry run without counts: nothing to show', () => {
    expect(reclaimView(null, undefined)).toBeNull();
    expect(reclaimView(null, { dry_run: true, preview: {} })).toBeNull();
    expect(reclaimView(trash(), { dry_run: true, preview: {} })!.eligible).toBe(1790);
  });

  test('no size once nothing is eligible', () => {
    const preview: GcPreviewReply = {
      dry_run: true,
      preview: { floor_secs: 3600, trash_eligible: 0, trash_young: 3, trash_refused: [] },
    };
    expect(reclaimView(trash(), preview)!.size).toBeNull();
  });
});

describe('purgeView', () => {
  const purge = (o: object = {}) => ({
    pending_entries: 0,
    running: false,
    entries_removed: 0,
    files_removed: 0,
    stuck: [],
    steps: 1,
    ...o,
  });

  test('live counts of the background deletion', () => {
    const v = purgeView(
      status({
        purge: purge({
          pending_entries: 1204,
          running: true,
          entries_removed: 3100,
          files_removed: 1_204_500,
        }),
      })
    );
    expect(v).toEqual({
      pending: 1204,
      running: true,
      entries: 3100,
      files: 1_204_500,
      stuck: [],
      error: null,
    });
  });

  test('stuck entries and the last error; a queue that cannot be read', () => {
    expect(
      purgeView(
        status({ purge: purge({ stuck: ['/d/store/trash-purge/1-a'], last_error: 'EPERM' }) })
      )
    ).toMatchObject({ stuck: ['/d/store/trash-purge/1-a'], error: 'EPERM' });
    expect(purgeView(status({ purge: { error: 'no such directory' } }))).toEqual({
      pending: 0,
      running: false,
      entries: 0,
      files: 0,
      stuck: [],
      error: 'no such directory',
    });
  });

  test('a daemon that does not report it', () => {
    expect(purgeView(status())).toBeNull();
    expect(purgeView(undefined)).toBeNull();
  });
});

describe('gcDone and gcFailed', () => {
  const AT = Date.parse('2026-12-24T10:00:00Z');
  const report = (base_gens: number, deps_sets: number, stuck: string[] = []) => ({
    base_gens,
    base_trees: base_gens,
    deps_sets,
    stuck,
  });

  test('what went to the queue, then one line per repo that has news', () => {
    const reply: GcReply = {
      done: [
        { repo: 'tool', report: report(2, 1) },
        { repo: 'web', report: report(0, 0) },
        { repo: 'admin', report: report(0, 1, ['/d/bases/admin/x']) },
      ],
      skipped: [
        {
          repo: 'hub',
          error: { code: 'Busy', message: 'the repo is locked', detail: { reason: 'locked' } },
        },
      ],
      trash: { staged: 1790, young: 6, refused: [], stuck: [], removed: 0 },
      orphans: [{ path: '/d/sessions/s-1', trash: '/d/store/trash/3-c' }],
      orphan_warnings: [],
    };
    expect(gcDone(reply, AT)).toEqual({
      ok: true,
      at: AT,
      title: '1,790 trash entries are queued. The daemon deletes them in the background.',
      lines: [
        'tool: 2 base generations and 1 dependency set moved to the trash',
        'admin: 1 dependency set moved to the trash; 1 directory could not be moved',
        'hub: skipped (the repo is locked)',
        '1 leftover session directory moved to the trash',
      ],
    });
  });

  test('nothing to do says so', () => {
    const reply: GcReply = {
      done: [{ repo: 'web', report: report(0, 0) }],
      skipped: [],
      trash: { staged: 0, young: 4, refused: [], stuck: [] },
      orphans: [],
      orphan_warnings: [],
    };
    expect(gcDone(reply, AT)).toEqual({
      ok: true,
      at: AT,
      title: 'Nothing in the trash can be deleted yet.',
      lines: [],
    });
  });

  test('a leftover directory that stays gives its reason', () => {
    const reply: GcReply = {
      done: [],
      skipped: [],
      trash: { staged: 1, young: 0, refused: [], stuck: [] },
      orphans: [],
      orphan_warnings: [{ code: 'OpenFiles', message: 'orphan /d/s kept: processes 7 hold files' }],
    };
    expect(gcDone(reply, AT).lines).toEqual(['orphan /d/s kept: processes 7 hold files']);
  });

  test('another gc runs: say when to try again', () => {
    const busy = {
      code: 'Busy',
      message: 'another gc is running',
      detail: { reason: 'gc_running' },
    };
    expect(gcFailed(busy, AT)).toEqual({
      ok: false,
      at: AT,
      title: 'Another garbage collection is running. Try again when it has finished.',
      lines: [],
    });
  });

  test('no answer is an unknown result, never a failure to retry at once', () => {
    const lost = { code: 'Unknown', message: 'x', detail: { reason: 'socket_closed' } };
    expect(gcFailed(lost, AT).title).toBe(
      'The daemon went away before it answered, so the result is unknown. Check the numbers here before you run it again.'
    );
  });

  test('an outcome that was found unknown at the click is named as beside the button', () => {
    const refused = (detail: object) =>
      gcFailed({ code: 'Busy', message: 'x', detail: { reason: 'unknown_outcome', ...detail } }, AT)
        .title;
    expect(refused({ publishes: [12, 15], pushes: ['web'] })).toBe(
      'Garbage collection did not run, because the result of publishes 12 and 15 and a push to web is unknown. The daemon status lists it under Warnings.'
    );
    expect(refused({ publishes: [null], pushes: [] })).toContain(
      'because the result of a publish is unknown.'
    );
  });

  test("anything else keeps the daemon's own words and does not say how far it came", () => {
    const failed = (code: string, message: string, reason: string) =>
      gcFailed({ code, message, detail: { reason } }, AT);
    expect(failed('Busy', 'the daemon is draining', 'draining')).toEqual({
      ok: false,
      at: AT,
      title: 'Garbage collection failed: the daemon is draining',
      lines: [],
    });
    // The daemon answered this one: it did not go away.
    const died = 'gc panicked after it may have written; nothing is replayed';
    expect(failed('Unknown', died, 'handler_panicked').title).toBe(
      `Garbage collection failed: ${died}`
    );
  });
});
