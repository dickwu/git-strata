import { describe, expect, test } from 'bun:test';
import type { UpdateState, UpdateTarget } from './types';
import { schemaRow, versionUpdateView } from './versionView';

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
