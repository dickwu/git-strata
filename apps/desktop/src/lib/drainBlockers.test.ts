import { expect, test } from 'bun:test';
import {
  describeBlockers,
  drainErrorCopy,
  drainRefusal,
  drainingText,
  errorBlockers,
  formatWaited,
  passName,
} from './drainBlockers';
import type { Blocker, GuiError, UpdateState } from './types';

const NOW = Date.parse('2026-11-27T12:10:00Z');
const scan: Blocker = {
  kind: 'background_pass',
  name: 'du_scan',
  started_at: '2026-11-27T12:07:00Z',
};
const sweep: Blocker = {
  kind: 'background_pass',
  name: 'old_tree_sweep',
  started_at: '2026-11-27T12:09:30Z',
};
const lock: Blocker = {
  kind: 'repo_lock',
  repo: 'tool',
  method: 'fetch',
  since: '2026-11-27T12:08:00Z',
  configured: true,
};
const queue: Blocker = {
  kind: 'session_queue',
  session: 's-abc',
  method: 'gc_trash',
  since: '2026-11-27T12:09:00Z',
};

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

test('the snapshot sweep has a name', () => {
  expect(passName('snapshot_sweep')).toBe('snapshot release');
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

test('the draining line lists blockers and the time waited, then the hidden-work note, else falls back', () => {
  expect(drainingText(draining({ blockers: [scan] }), NOW)).toBe('Waiting for: size scan (3 min).');
  expect(drainingText(draining({ blockers: [scan], waited_s: 250 }), NOW)).toBe(
    'Waiting for: size scan (3 min). Waited 4 min 10 s.'
  );
  const touch: Blocker = {
    kind: 'request',
    method: 'rm',
    session: 's-a',
    phase: 'confirming',
    started_at: '2026-11-27T12:09:00Z',
  };
  expect(drainingText(draining({ blockers: [touch] }), NOW)).toBe(
    'Waiting for: rm s-a (1 min). rm s-a is waiting for a Touch ID prompt.'
  );
  expect(drainingText(draining({ blockers: [], hidden: true }), NOW)).toBe(
    "The daemon reports work this version can't list."
  );
  expect(drainingText(draining({}), NOW)).toBeNull();
  expect(drainingText(draining({ blockers: [] }), NOW)).toBeNull();
});

test('waited times read in seconds, then minutes', () => {
  expect(formatWaited(45)).toBe('45 s');
  expect(formatWaited(240)).toBe('4 min');
  expect(formatWaited(250)).toBe('4 min 10 s');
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

test('error copy says why, that nothing changed, how long it waited and what still runs', () => {
  const timeout = refusal('drain_timeout', { blockers: [scan], waited_s: 180 });
  expect(errorBlockers(timeout)).toEqual([scan]);
  expect(drainErrorCopy(timeout, NOW)).toBe(
    'The daemon stayed busy for 3 min after new writes were paused, so the restart was called off. Nothing was changed and writes are open again. Still running: size scan (3 min).'
  );
  const moved = refusal('move_restored', {
    drain: { reason: 'move_daemon_busy', blockers: [sweep] },
  });
  expect(drainErrorCopy(moved, NOW)).toBe(
    'The daemon can’t move yet: this daemon can’t pause its work first. Nothing was changed and writes stayed open. Still running: old-tree sweep.'
  );
  const touch: Blocker = {
    kind: 'request',
    method: 'rm',
    session: 's-a',
    phase: 'confirming',
    started_at: '2026-11-27T12:09:00Z',
  };
  expect(drainErrorCopy(refusal('daemon_busy', { blockers: [touch] }), NOW)).toBe(
    'The daemon can’t restart while a request is waiting for you: rm s-a is waiting for a Touch ID prompt. Answer or cancel that prompt, then try again. Nothing was changed.'
  );
  expect(drainErrorCopy(refusal('drain_timeout'), NOW)).toBe(
    'The daemon stayed busy for 3 min after new writes were paused, so the restart was called off. Nothing was changed and writes are open again.'
  );
  expect(drainErrorCopy(refusal('store_unavailable'), NOW)).toBeNull();
});
