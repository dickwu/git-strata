import { describe, expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import type { ReactNode } from 'react';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { renderToStaticMarkup } from 'react-dom/server';
import type { DaemonStatus, StatusReply, UpstreamRepo } from '../lib/types';
import { DetailBody, DetailTitle, UpstreamDetails } from './SessionDetail';
import facts from './Facts.module.css';
import { fullTime } from '../lib/copy';
import { short } from '../lib/view';

const fixture = <T,>(name: string): T =>
  JSON.parse(
    readFileSync(join(import.meta.dir, '../../src-tauri/tests/fixtures/p1', `${name}.json`), 'utf8')
  );
const globals = readFileSync(join(import.meta.dir, '../app/globals.css'), 'utf8');

const NOW = new Date('2026-12-08T18:00:00Z');

function body(edit?: (reply: StatusReply) => void, daemon?: DaemonStatus) {
  const reply = fixture<StatusReply>('status_session');
  edit?.(reply);
  const id = reply.sessions[0].status.manifest.id;
  const client = new QueryClient();
  client.setQueryData(['session', id], reply);
  const wrap = (node: ReactNode) =>
    renderToStaticMarkup(<QueryClientProvider client={client}>{node}</QueryClientProvider>);
  return {
    reply,
    id,
    html: wrap(<DetailBody id={id} interval={false} daemon={daemon} />),
    title: wrap(<DetailTitle id={id} interval={false} />),
  };
}

function withUpstream(): { daemon: DaemonStatus; edit: (r: StatusReply) => void } {
  const daemon = fixture<DaemonStatus>('daemon_status');
  daemon.features = [...(daemon.features ?? []), 'status.upstream'];
  const upstream: UpstreamRepo = { behind: 1, commits: [], following: true };
  return {
    daemon,
    edit: (r) => {
      const repo = Object.keys(r.sessions[0].status.manifest.repos)[0];
      r.sessions[0].status.upstream = { clean: false, repos: { [repo]: upstream } };
    },
  };
}

const upstream = (over: Partial<UpstreamRepo> = {}): UpstreamRepo => ({
  behind: 2,
  following: true,
  diverged: true,
  commits: [{ oid: 'a'.repeat(40), subject: 'Fix it', author: 'Ann', own: true }],
  base_only: ['b'.repeat(40)],
  deps: {
    proposal: 7,
    mode: 'confirm',
    state: 'install_failed',
    from: 'x',
    to: 'y',
    error: { message: 'It failed.', detail: { staging: '/tmp/stage dir' } },
  },
  auto: {
    source: 's',
    state: 'waiting',
    reason: 'conflicts',
    since: '2026-12-08T17:05:00Z',
    attempts: 2,
  },
  conflicts: ['src/a.rs'],
  ...over,
});

const upHtml = (u: UpstreamRepo) =>
  renderToStaticMarkup(<UpstreamDetails repo="web" session="S1" upstream={u} now={NOW} />);

describe('session detail', () => {
  test('the root is a labelled, copyable, slash-wrapping path', () => {
    const { html, reply } = body();
    const root = reply.sessions[0].status.manifest.root;
    expect(html).toContain('>Root</dt>');
    expect(html).toContain('aria-label="Copy session root"');
    expect(html).toContain(`<code class="mono ${facts.path}">`);
    expect(html).toContain(`<span class="${facts.seg}">/${root.split('/')[1]}/</span>`);
    expect(html).not.toContain('<div class="mono muted">');
  });

  test('the ticket and session ID each activate their own native Copy button', () => {
    const { title, id } = body();
    expect(title).toContain('<span class="screen-title">T-101</span>');
    expect(title).toContain(`<span class="mono muted">${id}</span>`);
    expect(title).toContain('aria-label="Copy ticket name"');
    expect(title).toContain('aria-label="Copy session ID"');
    const labels = [...title.matchAll(/<label [^>]*for="([^"]+)"/g)].map((m) => m[1]);
    expect(new Set(labels).size).toBe(2);
    for (const label of labels) expect(title).toContain(`<button type="button" id="${label}"`);
  });

  test('a missing ticket leaves one copyable session ID as the title', () => {
    const { title, id } = body((r) => {
      r.sessions[0].status.manifest.ticket = null;
    });
    expect(title).toContain(`class="screen-title">${id}</span>`);
    expect(title.split(`>${id}</span>`)).toHaveLength(2);
    expect(title.match(/<button /g)).toHaveLength(1);
    expect(title).toContain('aria-label="Copy session ID"');
    expect(title).not.toContain('Copy ticket name');
  });

  test('every panel heading carries panel-title and none keeps inline style', () => {
    const { edit, daemon } = withUpstream();
    const { html } = body(edit, daemon);
    const h2 = html.match(/<h2[^>]*>/g) ?? [];
    expect(h2.length).toBe(3);
    for (const tag of h2) expect(tag).toBe('<h2 class="panel-title">');
    expect(html).not.toContain('margin:0 0 8px');
    expect(html).toContain('>From main</h2>');
    expect(globals).toMatch(
      /\.panel-title \{\s*margin: 0 0 8px;\s*font-size: 14px;\s*font-weight: 600;\s*line-height: 22px;/
    );
    expect(globals).not.toContain('.upstream-section h2');
    expect(globals).toMatch(/\.detail-table \.num \{\s*font-variant-numeric: tabular-nums;/);
  });

  test('oids carry their full value; the path column keeps the last component and copies', () => {
    const { html, reply } = body();
    const first = Object.values(reply.sessions[0].status.manifest.repos)[0];
    expect(html).toContain(`<span class="mono" title="${first.head}">${short(first.head)}`);
    const tail = first.path.split('/').pop()!;
    expect(html).toContain(
      `<code class="mono ${facts.middle} muted" style="--tail:${tail.length}ch" title="${first.path}">`
    );
    expect(html).toContain(`</span>${tail}</code>`);
    for (const repo of Object.keys(reply.sessions[0].status.manifest.repos)) {
      for (const field of ['head', 'base tree', 'deps set', 'branch', 'path'])
        expect(html).toContain(`aria-label="Copy ${repo} ${field}"`);
      expect(html).toContain(`aria-label="Copy repo name ${repo}"`);
    }
    expect(html).toContain('aria-label="Copy checkpoint ID 1"');
  });

  test('empty identifiers are dashes without a copy action', () => {
    const { html } = body((r) => {
      r.sessions[0].status.manifest.repos.tool.base.deps = '';
      r.sessions[0].status.manifest.repos.tool.path = '';
    });
    expect(html).not.toContain('Copy tool deps set');
    expect(html).not.toContain('Copy tool path');
    expect(html).toContain('Copy web deps set');
    expect(html).toContain('<span class="muted">—</span>');
  });

  test('a repo without a chain shows a muted dash; zero counts are muted', () => {
    const { html } = body((r) => {
      r.chains = {};
    });
    expect(html).toContain('<span class="muted">—</span>');
    expect(html).toMatch(/class="ant-table-cell num"[^>]*><span class="muted">0<\/span>/);
  });

  test('checkpoint times are <time> elements with the full time as a title', () => {
    const { html } = body();
    const times = html.match(/<time [^>]*>/g) ?? [];
    expect(times.length).toBe(2);
    for (const t of times) {
      expect(t).toMatch(/dateTime="\d{4}-\d\d-\d\dT[\d:.]+Z"/);
      expect(t).toMatch(/title="[A-Z][a-z]{2} \d+, \d{4}, /);
    }
  });
});

describe('upstream details', () => {
  test('commits on both sides, proposal, staging and conflict paths have copy actions', () => {
    const html = upHtml(upstream());
    for (const field of [
      'repo name web',
      'commit aaaaaaa',
      'commit bbbbbbb',
      'proposal ID 7',
      'staging path',
      'conflict path src/a.rs',
    ])
      expect(html).toContain(`aria-label="Copy ${field}"`);
    expect(html).toContain('<code class="inline-code">/tmp/stage dir</code>');
  });

  test('shared paths do not imply a blocked move or confirmed overlap', () => {
    const u = { behind: 1, shared_paths: ['a.ts', 'b.ts'] };
    expect(upHtml({ behind: 1 })).not.toContain('you also changed');
    expect(upHtml(u)).toContain('Main changed 2 files you also changed');
    expect(upHtml(u)).not.toContain('Overlapping edits');
    const html = upHtml({ ...u, overlap_paths: ['b.ts'] });
    expect(html).toContain('Overlapping edits in b.ts');
    expect(html).not.toContain('Auto-sync blocked');
    expect(html).not.toContain('--resolved');
  });

  test('a current workspace with kept files never falls back to plain sync', () => {
    const html = upHtml({
      behind: 0,
      conflicts: ['src/map.json'],
      conflicts_regenerable: true,
      fix: 'cd ~ && git-strata sync --session S1 --repo web',
    });
    expect(html).toContain('Up to date · generated file needs review');
    expect(html).toContain('Regenerate');
    expect(html).toContain('--repo web --resolved src/map.json');
    expect(html).not.toContain('--repo web"');
  });

  test('retained generated paths show the matched rule, retention commit and acknowledgement', () => {
    const html = upHtml({
      behind: 0,
      conflicts: ['src/map.json'],
      retained_generated: [
        {
          path: 'src/map.json',
          pattern: 'src/*.json',
          target: 'a'.repeat(40),
          retained_at: '2026-12-08T17:05:00Z',
        },
      ],
    });
    expect(html).toContain('Matched src/*.json · kept at aaaaaaaa');
    expect(html).toContain('dateTime="2026-12-08T17:05:00.000Z"');
    expect(html).toContain('Regenerate against the new base');
    expect(html).toContain('--repo web --resolved src/map.json');
    expect(html).not.toContain('Auto-sync blocked');
  });

  test('behind uses the shared wording: singular, plural, capped, unchecked', () => {
    expect(upHtml(upstream({ behind: 1 }))).toContain('1 commit behind main');
    expect(upHtml(upstream({ behind: 2 }))).toContain('2 commits behind main');
    expect(upHtml(upstream({ behind: 1, capped: true }))).toContain('1+ commits behind main');
    expect(upHtml(upstream({ behind: null }))).toContain('Behind not checked yet');
  });

  test('a session held by its forks says so and gets a command only for a move of its own', () => {
    const held = { behind: 3, following: false, held_by_forks: true };
    expect(upHtml(held)).toContain('Does not follow main while it has forks');
    expect(upHtml(held)).not.toContain('git-strata sync');
    const fix = 'cd ~ && git-strata sync --session S1 --repo web';
    expect(upHtml({ ...held, fix })).toContain('--session S1 --repo web');
    expect(upHtml({ behind: 3, following: false })).toContain('Not following main');
  });

  test('a session that nobody uses says what it waits for, and counts no attempts', () => {
    const html = upHtml(
      upstream({
        auto: {
          source: 'main',
          state: 'waiting',
          reason: 'session_idle',
          since: '2026-12-08T17:05:00Z',
          attempts: 0,
        },
      })
    );
    expect(html).toContain('Stays behind main until somebody uses this session again');
    expect(html).not.toContain('attempt 0');
  });

  test('no <code> is bare, and lists show their bullets', () => {
    const html = upHtml(upstream());
    expect(html).toContain('<code');
    expect(html).not.toMatch(/<code>/);
    for (const tag of html.match(/<code[^>]*>/g) ?? [])
      expect(tag).toMatch(/class="(mono|inline-code)"/);
    expect(html).toContain('<code class="inline-code">git-strata deps approve 7</code>');
    expect(html).toContain(`<code class="mono" title="${'a'.repeat(40)}">`);
    expect(globals).toMatch(/\.upstream-repo ul \{[^}]*list-style: disc;/);
  });

  test('the deps error text is selectable', () => {
    expect(upHtml(upstream())).toContain('<p class="muted selectable">It failed.');
  });

  test('the auto-sync time is a <time> with its full time; a bad timestamp stays quiet', () => {
    const html = upHtml(upstream());
    expect(html).toContain(
      `since <time dateTime="2026-12-08T17:05:00.000Z" title="${fullTime(new Date('2026-12-08T17:05:00Z'))}">`
    );
    const bad = upHtml(
      upstream({ auto: { source: 's', state: 'waiting', since: 'nope', attempts: 1 } })
    );
    expect(bad).toContain('since <span class="muted">—</span>');
  });
});
