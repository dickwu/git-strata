import { describe, expect, test } from 'bun:test';
import type { UpdateState, UpdateTarget } from './types';
import {
  formatCheckedAt,
  restartOffer,
  schemaRow,
  shouldRecheckOnOpen,
  STALE_CHECK_MS,
  upToDateLabel,
  versionUpdateView,
} from './versionView';

const target: UpdateTarget = { version: '0.4.0', store_schema: 8 };
const idle: UpdateState = { phase: 'idle' };
const view = (p: Partial<Parameters<typeof versionUpdateView>[0]>) =>
  versionUpdateView({ snapshot: idle, hasOperation: false, ...p });

describe('versionUpdateView', () => {
  test('nothing checked yet', () => {
    expect(view({})).toEqual({ kind: 'unchecked' });
  });

  test('up to date, from the snapshot or from the last manual check', () => {
    expect(view({ snapshot: { phase: 'up_to_date' } })).toEqual({ kind: 'up_to_date' });
    expect(view({ lastCheck: { phase: 'up_to_date' } })).toEqual({ kind: 'up_to_date' });
    const checkedAt = Date.parse('2026-12-01T15:05:00-06:00');
    expect(view({ snapshot: { phase: 'up_to_date' }, appVersion: '0.3.5', checkedAt })).toEqual({
      kind: 'up_to_date',
      version: '0.3.5',
      checkedAt,
    });
  });

  test('a failed check carries the error message when one is present', () => {
    expect(view({ snapshot: { phase: 'check_failed' } })).toEqual({ kind: 'failed' });
    expect(
      view({
        lastCheck: { phase: 'check_failed' },
        checkError: { code: 'Network', message: 'GitHub did not respond', detail: null },
      })
    ).toEqual({ kind: 'failed', error: 'GitHub did not respond' });
  });

  test('an offer is available with its target', () => {
    expect(view({ snapshot: { phase: 'available', target }, offer: target })).toEqual({
      kind: 'available',
      target,
    });
    // The stored offer can outlive a snapshot that went back to idle.
    expect(view({ offer: target })).toEqual({ kind: 'available', target });
  });

  test('a skipped offer is not an Update button', () => {
    expect(view({ snapshot: { phase: 'available', target }, offer: undefined })).toEqual({
      kind: 'skipped',
      version: '0.4.0',
    });
  });

  test('checking and failed come before an old offer', () => {
    expect(view({ offer: target, lastCheck: { phase: 'checking' } })).toEqual({ kind: 'checking' });
    expect(view({ offer: target, snapshot: { phase: 'checking' } })).toEqual({ kind: 'checking' });
    expect(view({ offer: target, lastCheck: { phase: 'check_failed' } })).toEqual({
      kind: 'failed',
    });
    expect(view({ snapshot: { phase: 'check_failed' } })).toEqual({ kind: 'failed' });
  });

  test('a running operation or active install phase means in progress, never a second Update', () => {
    expect(view({ offer: target, hasOperation: true })).toEqual({ kind: 'in_progress' });
    for (const snapshot of [
      { phase: 'downloading', pct: 10 },
      { phase: 'draining', inflight: [], background: [] },
      { phase: 'installing' },
      { phase: 'waiting_daemon', since: 'x' },
    ] as UpdateState[])
      expect(view({ snapshot, offer: target })).toEqual({ kind: 'in_progress' });
  });
});

describe('schemaRow', () => {
  test('names the upgrade only when the offer moves the store forward', () => {
    expect(schemaRow(7, target)).toEqual({ live: 7, upgradeTo: 8 });
    expect(schemaRow(8, target)).toEqual({ live: 8, upgradeTo: undefined });
    expect(schemaRow(9, target)).toEqual({ live: 9, upgradeTo: undefined });
    expect(schemaRow(7, { version: '0.4.0' })).toEqual({ live: 7, upgradeTo: undefined });
    expect(schemaRow(undefined, target)).toEqual({ live: undefined, upgradeTo: 8 });
  });
});

describe('upToDateLabel', () => {
  test('includes the version and the last check time when they are known', () => {
    expect(upToDateLabel({ kind: 'up_to_date' })).toBe('Up to date');
    expect(upToDateLabel({ kind: 'up_to_date', version: '0.3.5' })).toBe('Up to date (0.3.5)');
    const checkedAt = Date.parse('2026-12-01T15:05:00-06:00');
    expect(upToDateLabel({ kind: 'up_to_date', checkedAt })).toBe(
      `Up to date (checked ${formatCheckedAt(checkedAt)})`
    );
    expect(upToDateLabel({ kind: 'up_to_date', version: '0.3.5', checkedAt })).toBe(
      `Up to date (0.3.5, checked ${formatCheckedAt(checkedAt)})`
    );
  });
});

describe('shouldRecheckOnOpen', () => {
  const now = Date.parse('2026-12-01T15:05:00-06:00');

  test('a cached result from a previous session, or one older than an hour, is stale', () => {
    expect(shouldRecheckOnOpen(undefined, now)).toBe(true);
    expect(shouldRecheckOnOpen(now - STALE_CHECK_MS, now)).toBe(true);
    expect(shouldRecheckOnOpen(now - STALE_CHECK_MS - 1, now)).toBe(true);
    expect(shouldRecheckOnOpen(now - STALE_CHECK_MS + 1, now)).toBe(false);
    expect(shouldRecheckOnOpen(now, now)).toBe(false);
  });
});

describe('restartOffer', () => {
  const base = { busy: false, live: true, appVersion: '0.3.7', daemonVersion: '0.3.7' };
  test('a matching live daemon offers nothing', () => {
    expect(restartOffer(base)).toBeUndefined();
  });
  test('a live mismatch offers Restart', () => {
    expect(restartOffer({ ...base, daemonVersion: '0.3.6' })).toBe('restart');
  });
  test('a pending restart stays finishable after dismissal, even with no live daemon', () => {
    expect(restartOffer({ ...base, live: false, restartPending: true })).toBe('finish');
  });
  test('nothing while another operation runs', () => {
    expect(restartOffer({ ...base, busy: true, restartPending: true })).toBeUndefined();
  });
});
