import { describe, expect, test } from 'bun:test';
import { renderToStaticMarkup } from 'react-dom/server';
import { DaemonStarting, DaemonStartingInline } from './DaemonStarting';
import { ErrorNote } from './ErrorNote';

describe('DaemonStarting UI', () => {
  test('renders determinate session scan progress bar with counts and percentage', () => {
    const html = renderToStaticMarkup(
      <DaemonStarting
        error={{
          code: 'Busy',
          message: 'git-stratad is starting',
          detail: {
            reason: 'starting',
            startup_progress: {
              stage: 'scanning_sessions',
              label: 'Scanning sessions',
              current: 12,
              total: 48,
              percent: 25,
              elapsed_ms: 8_000,
              indeterminate: false,
            },
          },
        }}
      />
    );
    expect(html).toContain('data-testid="daemon-starting"');
    expect(html).toContain('data-stage="scanning_sessions"');
    expect(html).toContain('Scanning sessions');
    expect(html).toContain('12 / 48 (25%)');
    expect(html).toContain('value="25"');
    expect(html).toContain('8s');
  });

  test('renders indeterminate progress bar during quick_check with store size and elapsed time', () => {
    const html = renderToStaticMarkup(
      <DaemonStarting
        error={{
          code: 'Busy',
          message: 'git-stratad is starting',
          detail: {
            reason: 'starting',
            startup_progress: {
              stage: 'quick_check',
              label: 'Checking store integrity',
              detail: '2.3 GiB store.db',
              elapsed_ms: 14_200,
              indeterminate: true,
            },
          },
        }}
      />
    );
    expect(html).toContain('Checking store integrity');
    expect(html).toContain('2.3 GiB store.db · 14s');
    // Indeterminate <progress> has no value attribute.
    expect(html).not.toContain('value="');
  });

  test('ErrorNote renders DaemonStarting (not warning alert) for Busy starting, including older daemons', () => {
    const html = renderToStaticMarkup(
      <ErrorNote
        error={{
          code: 'Busy',
          message: 'git-stratad is starting',
          detail: { reason: 'starting' },
        }}
      />
    );
    expect(html).toContain('data-testid="daemon-starting"');
    expect(html).toContain('Opening store and recovering sessions');
    expect(html).not.toContain('ant-alert-warning');
  });

  test('DaemonStartingInline renders compact progress bar', () => {
    const html = renderToStaticMarkup(
      <DaemonStartingInline
        progress={{
          stage: 'reconciling',
          label: 'Reconciling repositories',
          current: 2,
          total: 4,
          percent: 50,
          elapsed_ms: 3_000,
          indeterminate: false,
        }}
      />
    );
    expect(html).toContain('data-testid="daemon-starting-inline"');
    expect(html).toContain('Reconciling repositories');
    expect(html).toContain('2 / 4 (50%)');
    expect(html).toContain('value="50"');
  });
});
