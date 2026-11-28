import { expect, test } from 'bun:test';
import {
  describeBlockers,
  drainErrorCopy,
  drainRefusal,
  drainingText,
  errorBlockers,
  passName,
} from './drainBlockers';
import type { Blocker, GuiError, UpdateState } from './types';

const NOW = Date.parse('2026-11-27T12:10:00Z');
const scan: Blocker = { kind: 'background_pass', name: 'du_scan', started_at: '2026-11-27T12:07:00Z' };
const sweep: Blocker = { kind: 'background_pass', name: 'old_tree_sweep', started_at: '2026-11-27T12:09:30Z' };
const lock: Blocker = {
  kind: 'repo_lock',
  repo: 'tool',
  method: 'fetch',
  since: '2026-11-27T12:08:00Z',
  configured: true,
};
const queue: Blocker = { kind: 'session_queue', session: 's-abc', method: 'gc_trash', since: '2026-11-27T12:09:00Z' };

const draining = (extra: object): Extract<UpdateState, { phase: 'draining' }> => ({
  phase: 'draining',
  inflight: [],
  background: [],
  ...extra,
});

test('blockers read as names with their age in minutes once a minute has passed', () => {
  expect(describeBlockers([scan, sweep, lock, queue], NOW)).toBe(
    'size scan (3 min), old-tree sweep, fetch on tool (2 min), gc_trash for s-abc (1 min)'
  );
});

test('an unknown pass shows its raw name and an unknown kind does not throw', () => {
  expect(passName('future_pass')).toBe('future_pass');
  const odd = { kind: 'something_new' } as unknown as Blocker;
  expect(describeBlockers([odd], NOW)).toBe('something_new');
});

test('a request blocker names its method and repo and takes the serde time shape of a hold', () => {
  const request: Blocker = {
    kind: 'request',
    method: 'publish',
    repo: 'tool',
    phase: 'running',
    started_at: '2026-11-27T12:00:00Z',
  };
  expect(describeBlockers([request], NOW)).toBe('publish tool (10 min)');
  const held = { ...lock, since: { secs_since_epoch: NOW / 1000 - 300, nanos_since_epoch: 0 } };
  expect(describeBlockers([held as unknown as Blocker], NOW)).toBe('fetch on tool (5 min)');
});

test('the draining line lists blockers, then the hidden-work note, else falls back', () => {
  expect(drainingText(draining({ blockers: [scan] }), NOW)).toBe('Waiting for: size scan (3 min).');
  expect(drainingText(draining({ blockers: [], hidden: true }), NOW)).toBe(
    "The daemon reports work this version can't list."
  );
  expect(drainingText(draining({}), NOW)).toBeNull();
  expect(drainingText(draining({ blockers: [] }), NOW)).toBeNull();
});

const refusal = (reason: string, rest: object = {}): GuiError => ({
  code: 'Busy',
  message: 'The daemon did not become idle in time. No changes were made.',
  detail: { reason, ...rest },
});

test('drain refusals are recognised by reason, on the error or inside a restored move', () => {
  expect(drainRefusal(refusal('drain_timeout'))).toBe('drain_timeout');
  expect(drainRefusal(refusal('daemon_busy'))).toBe('daemon_busy');
  expect(drainRefusal(refusal('move_restored', { drain: { reason: 'move_drain_timeout' } }))).toBe(
    'move_drain_timeout'
  );
  expect(drainRefusal(refusal('move_restored'))).toBeNull();
  expect(drainRefusal(refusal('store_unavailable'))).toBeNull();
  expect(drainRefusal(null)).toBeNull();
});

test('error copy appends what blocked, from the error or from detail.drain', () => {
  const timeout = refusal('drain_timeout', { blockers: [scan], waited_s: 180 });
  expect(errorBlockers(timeout)).toEqual([scan]);
  expect(drainErrorCopy(timeout, NOW)).toBe(
    'The daemon did not become idle in time. No changes were made. Blocked by: size scan (3 min).'
  );
  const moved = refusal('move_restored', { drain: { reason: 'move_daemon_busy', blockers: [sweep] } });
  expect(drainErrorCopy(moved, NOW)).toContain('Blocked by: old-tree sweep.');
  expect(drainErrorCopy(refusal('drain_timeout'), NOW)).toBe(
    'The daemon did not become idle in time. No changes were made.'
  );
  expect(drainErrorCopy(refusal('store_unavailable'), NOW)).toBeNull();
});
