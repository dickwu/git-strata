import { describe, expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { QueryClient, QueryClientProvider, type UseQueryResult } from '@tanstack/react-query';
import { renderToStaticMarkup } from 'react-dom/server';
import type { DaemonStatus, DuReply } from '@/lib/types';
import { StoragePanelContent } from './StoragePanel';

const fixture = <T,>(name: string): T =>
  JSON.parse(
    readFileSync(
      join(import.meta.dir, '../../../src-tauri/tests/fixtures/p1', `${name}.json`),
      'utf8'
    )
  ) as T;

const answered = <T,>(data: T) =>
  ({
    data,
    isSuccess: true,
    isError: false,
    isPending: false,
    error: null,
    dataUpdatedAt: 0,
  }) as unknown as UseQueryResult<T>;
const failed = <T,>() =>
  ({
    data: undefined,
    isSuccess: false,
    isError: true,
    isPending: false,
    error: { code: 'Busy', message: 'Unavailable', detail: { reason: 'daemon_down' } },
    dataUpdatedAt: 0,
  }) as unknown as UseQueryResult<T>;

const NOW = Date.parse('2026-11-27T20:00:00Z');
const status = (): DaemonStatus => ({
  ...fixture<DaemonStatus>('daemon_status'),
  features: ['daemon_status.activity', 'daemon_status.volume_name'],
  volume: {
    free: 80e9,
    size: 1e12,
    as_of: new Date(NOW - 1000).toISOString(),
    name: 'GWD',
    mount: '/Volumes/GWD',
    path: '/Volumes/GWD/data',
  },
});
const render = (p: Partial<Parameters<typeof StoragePanelContent>[0]> = {}) =>
  renderToStaticMarkup(
    <QueryClientProvider client={new QueryClient()}>
      <StoragePanelContent
        status={answered(status())}
        du={answered(fixture<DuReply>('du'))}
        now={NOW}
        {...p}
      />
    </QueryClientProvider>
  );

describe('StoragePanelContent', () => {
  test('volume first, then projects, then git-strata data; no savings essay', () => {
    const html = render();
    const order = ['GWD: ', '>Projects<', '>git-strata data<'].map((m) => html.indexOf(m));
    expect(order.every((i) => i >= 0)).toBe(true);
    expect([...order].sort((a, b) => a - b)).toEqual(order);
    expect(html).toContain('data-testid="storage-projects"');
    expect(html).toContain('>tool<');
    expect(html).toContain('>web<');
    expect(html).not.toContain('Compared with git worktree');
    expect(html).toContain('can share disk blocks');
  });

  test('an old daemon says it does not report project-folder sizes', () => {
    expect(render()).toContain('does not report project-folder sizes');
  });

  test('an unreachable daemon shows no cached sizes', () => {
    const html = render({ status: failed() });
    expect(html).not.toContain('data-testid="storage-projects"');
    expect(html).not.toContain('>git-strata data<');
    expect(html).toContain('not reachable');
  });

  test('no du reply yet still shows the volume', () => {
    const html = render({ du: { ...answered(undefined), isSuccess: false } as never });
    expect(html).toContain('GWD: ');
    expect(html).not.toContain('>Projects<');
  });
});
