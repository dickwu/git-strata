import { describe, expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { QueryClient, QueryClientProvider, type UseQueryResult } from '@tanstack/react-query';
import { renderToStaticMarkup } from 'react-dom/server';
import type { DaemonStatus, DuReply } from '@/lib/types';
import css from '../DaemonStatusModal.module.css';
import facts from '../Facts.module.css';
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

/** Markup with each path's wrap pieces joined again (PathText renders one span per component). */
const joined = (html: string) =>
  html
    .split(`<span class="${facts.seg}">`)
    .map((part, i) => (i === 0 ? part : part.replace('</span>', '')))
    .join('');

/** The declarations of the rule with exactly this selector in a sheet. */
const rule = (sheet: string, selector: string) => {
  const flat = sheet.replace(/\/\*[\s\S]*?\*\//g, '');
  const hit = [...flat.matchAll(/([^{}]+)\{([^{}]*)\}/g)].filter(
    (m) => m[1]!.replace(/\s+/g, ' ').trim() === selector
  );
  expect(hit.length).toBe(1);
  return hit[0]![2]!;
};
const sheetOf = (name: string) => readFileSync(join(import.meta.dir, '..', name), 'utf8');

const agg = (o: object = {}) => ({
  allocated: 0,
  logical: 0,
  private: 0,
  shared: 0,
  as_of: '2026-11-27T20:00:00Z',
  complete: true,
  pending: 0,
  stale: 0,
  exact: true,
  units: 1,
  ...o,
});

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
    const order = ['>Volume<', 'GWD: ', '>Projects<', '>git-strata data<'].map((m) =>
      html.indexOf(m)
    );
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

  describe('a daemon with du.checkouts', () => {
    const features = ['daemon_status.activity', 'daemon_status.volume_name', 'du.checkouts'];
    const du = (): DuReply =>
      ({
        ...fixture<DuReply>('du'),
        projects: {
          all: agg(),
          repos: {
            web: { path: '/Volumes/GWD/code/web', ...agg({ private: 5 * 1024 ** 3 }) },
            tool: { path: '/Volumes/GWD/code/tool', ...agg({ private: 9 * 1024 ** 3 }) },
            fresh: {
              path: '/Volumes/GWD/code/fresh',
              ...agg({ pending: 1, complete: false, as_of: null }),
            },
          },
        },
      }) as DuReply;
    const html = () => render({ status: answered({ ...status(), features }), du: answered(du()) });

    test('lists the checkout folders biggest first, with their paths', () => {
      const out = html();
      expect(out).not.toContain('does not report project-folder sizes');
      expect(joined(out)).toContain('/Volumes/GWD/code/tool');
      const order = ['>tool<', '>web<', '>fresh<'].map((m) => out.indexOf(m));
      expect(order.every((i) => i >= 0)).toBe(true);
      expect([...order].sort((a, b) => a - b)).toEqual(order);
      expect(out).toContain('9.0 GB');
      expect(out).toContain('Measuring…');
      expect(out).toContain('Bases and dependencies by project');
      // Three folders have a Copy button; the "by project" table has rows but no folders.
      expect(out.match(/aria-label="Copy /g)).toHaveLength(3);
    });

    test('the feature without a projects field shows an empty-state note, not the old-daemon note', () => {
      const out = render({
        status: answered({ ...status(), features }),
        du: answered(fixture<DuReply>('du')),
      });
      expect(out).toContain('No project folder sizes reported yet.');
      expect(out).not.toContain('does not report project-folder sizes');
    });
  });

  test('the volume has its own heading; the panel title is a plain span', () => {
    const html = render();
    expect(html).toMatch(
      /<section aria-labelledby="storage-volume-h"><h2 id="storage-volume-h"[^>]*>Volume<\/h2><p/
    );
    expect(readFileSync(join(import.meta.dir, 'StoragePanel.tsx'), 'utf8')).toContain(
      'title={<span className={css.title}>{s.title}</span>}'
    );
  });

  describe('project folders', () => {
    const features = ['daemon_status.activity', 'daemon_status.volume_name', 'du.checkouts'];
    const du = (): DuReply =>
      ({
        ...fixture<DuReply>('du'),
        projects: {
          all: agg(),
          repos: {
            tool: {
              path: '/Volumes/GWD/code/git strata/tool',
              ...agg({ private: 9 * 1024 ** 3 }),
            },
          },
        },
      }) as DuReply;
    const out = () => render({ status: answered({ ...status(), features }), du: answered(du()) });

    test('a folder is a quiet path with a Copy button, in the row under its name; no tooltip', () => {
      const html = out();
      expect(html).toContain(`<code class="mono ${facts.path} ${facts.quiet}">`);
      expect(html).toContain('aria-label="Copy tool path"');
      expect(html).toMatch(new RegExp(`<th scope="row">tool<div class="${facts.copyable}">`));
      expect(html).not.toMatch(/<th[^>]*title=/);
      // The space in "git strata" is not a wrap point.
      expect(html).toContain(`<span class="${facts.seg}">git strata/</span>`);
    });

    test('the project table is full width with a fixed figure column', () => {
      expect(out()).toContain(`class="${css.groupTable} ${css.projects}"`);
      const sheet = sheetOf('DaemonStatusModal.module.css');
      expect(rule(sheet, '.projects')).toMatch(/width:\s*100%/);
      expect(rule(sheet, '.projects .num')).toMatch(/width:\s*96px/);
      expect(rule(sheet, '.projects .num')).toMatch(/white-space:\s*nowrap/);
      expect(rule(sheet, '.projects td:last-child')).toMatch(/width:\s*88px/);
    });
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
