import { describe, expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { QueryClient, QueryClientProvider, type UseQueryResult } from '@tanstack/react-query';
import { renderToStaticMarkup } from 'react-dom/server';
import { copy } from '../lib/copy';
import type { DaemonStatus, DuReply, StatusReply } from '../lib/types';
import { StartStatus } from './DaemonStart';
import { DaemonStarting, DaemonStartingInline } from './DaemonStarting';
import { DaemonStatusContent } from './DaemonStatusModal';
import { ErrorNote } from './ErrorNote';
import { DetailBody } from './SessionDetail';
import { SessionsScreen } from './SessionsScreen';
import { StoragePanelContent } from './storage/StoragePanel';

/** What a screen reader is told: the text of the one live region in `html`. */
const announced = (html: string) => {
  const regions = [...html.matchAll(/<(\w+)[^>]*\srole="status"[^>]*>/g)];
  expect(regions).toHaveLength(1);
  expect(html.match(/aria-live=/g)).toHaveLength(1);
  const [tag, name] = regions[0]!;
  let text = '';
  let depth = 1;
  for (const m of html.slice(regions[0]!.index + tag.length).matchAll(/<(\/?)(\w+)[^>]*>|[^<]+/g)) {
    if (!m[2]) text += m[0];
    else if (m[2] === name) depth += m[1] ? -1 : 1;
    if (depth === 0) break;
  }
  return text;
};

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

  test('only the stage label is announced, not the figures that change on every poll', () => {
    const html = renderToStaticMarkup(
      <DaemonStarting
        progress={{
          stage: 'scanning_sessions',
          label: 'Scanning sessions',
          current: 12,
          total: 48,
          percent: 25,
          detail: 'S12',
          elapsed_ms: 8_000,
          indeterminate: false,
        }}
      />
    );
    expect(html).toContain('12 / 48 (25%)');
    expect(html).toContain('S12 · 8s');
    expect(announced(html)).toBe('Scanning sessions');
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

  test('the line beside Start announces each phase or stage, not its figures', () => {
    const startup_progress = {
      stage: 'reconciling',
      label: 'Reconciling repositories',
      current: 2,
      total: 4,
      percent: 50,
      elapsed_ms: 3_000,
      indeterminate: false,
    };
    const html = renderToStaticMarkup(
      <StartStatus running progress={{ phase: 'recovering', startup_progress }} />
    );
    expect(html).toContain('2 / 4 (50%) · 3s');
    expect(html).toContain('value="50"');
    expect(announced(html)).toBe('Reconciling repositories');
    const at = (progress: Parameters<typeof StartStatus>[0]['progress'], running = true) =>
      announced(renderToStaticMarkup(<StartStatus running={running} progress={progress} />));
    expect(at(null)).toBe(copy.start.phase.kickstart);
    expect(at({ phase: 'waiting' })).toBe(copy.start.phase.waiting);
    // The region stays mounted while idle, so the first phase is a change it can announce.
    expect(at(null, false)).toBe('');
  });
});

describe('a starting answer that outlived the start', () => {
  const card = 'data-testid="daemon-starting"';
  const starting = (label: string) => ({
    code: 'Busy',
    message: 'git-stratad is starting',
    detail: { reason: 'starting', startup_progress: { stage: 'x', label, elapsed_ms: 0 } },
  });
  const other = { code: 'Busy', message: 'The lock is taken', detail: { reason: 'locked' } };
  const fixture = <T,>(name: string): T =>
    JSON.parse(
      readFileSync(
        join(import.meta.dir, '../../src-tauri/tests/fixtures/p1', `${name}.json`),
        'utf8'
      )
    );
  const failed = (error: unknown, data?: unknown) =>
    ({ isError: true, isSuccess: false, isPending: false, error, data }) as never;
  const served = { isError: false, isSuccess: true, data: fixture('daemon_status') };
  const up = served as UseQueryResult<DaemonStatus>;

  const screen = (daemon: UseQueryResult<DaemonStatus>, sessions: UseQueryResult<StatusReply>) =>
    renderToStaticMarkup(<SessionsScreen sessions={sessions} daemon={daemon} legacy={false} />);

  test('the session list waits for its own answer instead of showing the card or an empty list', () => {
    const html = screen(up, failed(starting('Opening store')));
    expect(html).not.toContain(card);
    expect(html).toContain('ant-spin-spinning');
    expect(screen(up, failed(other))).toContain('The lock is taken');
    // While the daemon does start, its own answer is on the card.
    const live = screen(failed(starting('Scanning sessions')), failed(starting('Opening store')));
    expect(live).toContain(card);
    expect(live).toContain('Scanning sessions');
    expect(live).not.toContain('Opening store');
  });

  test('so does an open session', () => {
    const id = 'S1';
    const detail = (error: unknown, daemonError?: unknown, data?: StatusReply) => {
      const qc = new QueryClient();
      qc.getQueryCache()
        .build(qc, { queryKey: ['session', id] })
        .setState({ status: 'error', error: error as Error, data });
      return renderToStaticMarkup(
        <QueryClientProvider client={qc}>
          <DetailBody id={id} interval={false} daemonError={daemonError} />
        </QueryClientProvider>
      );
    };
    const waiting = detail(starting('Opening store'), null);
    expect(waiting).not.toContain(card);
    expect(waiting).toContain('ant-spin-spinning');
    expect(detail(other, null)).toContain('The lock is taken');
    const live = detail(starting('Opening store'), starting('Scanning sessions'));
    expect(live).toContain('Scanning sessions');
    expect(live).not.toContain('Opening store');
    expect(live).not.toContain('ant-spin-spinning');
  });

  test('and the storage sections of a daemon that serves', () => {
    const wrap = (node: React.ReactNode) =>
      renderToStaticMarkup(
        <QueryClientProvider client={new QueryClient()}>{node}</QueryClientProvider>
      );
    const both = (du: UseQueryResult<DuReply>) => [
      wrap(<StoragePanelContent status={up} du={du} now={0} />),
      wrap(
        <DaemonStatusContent status={up} du={du} now={0} sessions={undefined} socket={undefined} />
      ),
    ];
    for (const html of both(failed(starting('Opening store')))) expect(html).not.toContain(card);
    for (const html of both(failed(other))) expect(html).toContain('The lock is taken');
  });
});
