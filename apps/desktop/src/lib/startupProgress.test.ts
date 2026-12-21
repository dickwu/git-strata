import { describe, expect, test } from 'bun:test';
import {
  formatStartupElapsed,
  isDaemonStarting,
  parseStartupProgress,
  startupProgressSummary,
  startupProgressToBarRow,
} from './startupProgress';

const busyStarting = (startup_progress?: Record<string, unknown>) => ({
  code: 'Busy',
  message: 'git-stratad is starting',
  detail: {
    reason: 'starting',
    state: 'starting',
    ...(startup_progress ? { startup_progress } : {}),
  },
});

describe('startupProgress helpers', () => {
  test('isDaemonStarting matches only Busy with reason starting', () => {
    expect(isDaemonStarting(busyStarting())).toBe(true);
    expect(
      isDaemonStarting({ code: 'Busy', message: 'm', detail: { reason: 'store_unavailable' } })
    ).toBe(false);
    expect(
      isDaemonStarting({ code: 'NoSuchPath', message: 'down', detail: { reason: 'daemon_down' } })
    ).toBe(false);
    expect(isDaemonStarting(null)).toBe(false);
  });

  test('parseStartupProgress handles indeterminate quick_check with store size and elapsed', () => {
    const p = parseStartupProgress(
      busyStarting({
        stage: 'quick_check',
        label: 'Checking store integrity',
        detail: '2.3 GiB store.db',
        elapsed_ms: 14_200,
        indeterminate: true,
      })
    );
    expect(p).toEqual({
      stage: 'quick_check',
      label: 'Checking store integrity',
      current: null,
      total: null,
      percent: null,
      detail: '2.3 GiB store.db',
      elapsed_ms: 14_200,
      indeterminate: true,
    });
    const s = startupProgressSummary(p!);
    expect(s.indeterminate).toBe(true);
    expect(s.percent).toBeNull();
    expect(s.countText).toBeNull();
    expect(s.metaText).toBe('2.3 GiB store.db · 14s');
    const row = startupProgressToBarRow(p!);
    expect(row.percent).toBeNull();
    expect(row.label).toBe('Checking store integrity');
    expect(row.detail).toBe('2.3 GiB store.db · 14s');
  });

  test('parseStartupProgress handles determinate scanning_sessions with counts and percent', () => {
    const p = parseStartupProgress(
      busyStarting({
        stage: 'scanning_sessions',
        label: 'Scanning sessions',
        current: 12,
        total: 48,
        percent: 25,
        elapsed_ms: 65_000,
        indeterminate: false,
      })
    );
    expect(p?.percent).toBe(25);
    expect(p?.indeterminate).toBe(false);
    const s = startupProgressSummary(p!);
    expect(s.countText).toBe('12 / 48 (25%)');
    expect(s.metaText).toBe('1m 5s');
    const row = startupProgressToBarRow(p!);
    expect(row.percent).toBe(25);
    expect(row.detail).toBe('12 / 48 (25%)');
  });

  test('older daemon without startup_progress returns null cleanly', () => {
    expect(parseStartupProgress(busyStarting())).toBeNull();
  });

  test('formatStartupElapsed formats seconds and minutes', () => {
    expect(formatStartupElapsed(900)).toBe('0s');
    expect(formatStartupElapsed(14_900)).toBe('14s');
    expect(formatStartupElapsed(60_000)).toBe('1m');
    expect(formatStartupElapsed(125_000)).toBe('2m 5s');
  });
});
