import { describe, expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { renderToStaticMarkup } from 'react-dom/server';
import type { UseQueryResult } from '@tanstack/react-query';
import { copy } from '../lib/copy';
import type { DaemonStatus, StatusReply } from '../lib/types';
import { SessionsScreen } from './SessionsScreen';

const fixture = <T,>(name: string): T =>
  JSON.parse(
    readFileSync(join(import.meta.dir, '../../src-tauri/tests/fixtures/p1', `${name}.json`), 'utf8')
  );

describe('session completion rendering', () => {
  test('done is neutral and note markup stays escaped in the ticket tooltip', () => {
    const reply = fixture<StatusReply>('status_all');
    reply.sessions[0].status.mark = {
      state: 'done',
      note: '<img src=x onerror="alert(1)"> review',
      by: { kind: 'agent' },
      at: '2026-11-04T12:00:00Z',
    };
    const sessions = {
      data: reply,
      isError: false,
      isPending: false,
    } as UseQueryResult<StatusReply>;
    const daemon = {
      data: fixture<DaemonStatus>('daemon_status'),
      isError: false,
    } as UseQueryResult<DaemonStatus>;
    const html = renderToStaticMarkup(
      <SessionsScreen sessions={sessions} daemon={daemon} legacy={false} />
    );
    expect(html).toContain('title="&lt;img src=x onerror=&quot;alert(1)&quot;&gt; review"');
    expect(html).not.toContain('<img src=x');
    expect(html).toMatch(/ant-tag[^>]*>Done<\/span>/);
    expect(html).not.toContain('ant-tag-success');
    expect(html).toContain('Show sessions with any selected completion mark');
  });
});

const globals = readFileSync(join(import.meta.dir, '../app/globals.css'), 'utf8');

function screen(edit?: (reply: StatusReply, daemon: DaemonStatus) => void) {
  const reply = fixture<StatusReply>('status_all');
  const status = fixture<DaemonStatus>('daemon_status');
  edit?.(reply, status);
  const sessions = { data: reply, isError: false, isPending: false } as UseQueryResult<StatusReply>;
  const daemon = { data: status, isError: false } as UseQueryResult<DaemonStatus>;
  return renderToStaticMarkup(
    <SessionsScreen sessions={sessions} daemon={daemon} legacy={false} />
  );
}

describe('Sessions screen details', () => {
  test('the empty state renders its command as inline code, with no literal backticks', () => {
    const html = screen((r) => {
      r.sessions = [];
    });
    expect(html).toContain('<code class="inline-code">git-strata new</code>');
    expect(html).not.toContain('`');
  });

  test('a zero in a numeric column is muted, a count is plain, a conflict is a tag', () => {
    const html = screen((r) => {
      const w = r.sessions[0].status.workspaces;
      const first = Object.keys(w)[0]!;
      w[first].pending = [{}, {}, {}] as never;
      w[first].conflicts = [{}] as never;
    });
    expect(html).toContain('<td class="ant-table-cell num"');
    expect(html).toMatch(/class="[^"]*\bnum\b[^"]*"[^>]*>3<\/td>/);
    expect(html).toMatch(/<span class="muted">0<\/span>/);
    expect(html).toMatch(/ant-tag-error[^>]*>1<\/span>/);
  });

  test('a missing ticket is a muted dash; a ticket clips with an ellipsis', () => {
    const html = screen((r) => {
      r.sessions[1].status.manifest.ticket = null;
    });
    expect(html).toContain('<span class="ticket">T-101</span>');
    expect(html).toContain('<span class="muted">—</span>');
    expect(html).not.toContain('font-family:var(--font-title)');
    const rule = globals.slice(
      globals.indexOf('.ticket {'),
      globals.indexOf('}', globals.indexOf('.ticket {'))
    );
    expect(rule).toContain('text-overflow: ellipsis');
    expect(rule).toContain('var(--font-title)');
  });

  test('unavailable ids are mono inline links on one wrapping line', () => {
    const html = screen((r, d) => {
      (d as unknown as { features: string[] }).features = ['status.upstream'];
      for (const x of r.sessions) delete (x.status as { upstream?: unknown }).upstream;
    });
    expect(html).toMatch(/<div role="status" class="muted unavailable">/);
    // The id sits in an inner span: the link keeps antd's pointer, the span is the mono text.
    expect(
      html.match(/ant-btn[^"]*unavailable-id[^>]*><span class="mono">S\d<\/span>/g)?.length
    ).toBe(2);
    expect(html).not.toContain('mono unavailable-id');
  });

  test('the behind wording is exact; the tag text is 12px or more', () => {
    const html = screen((r, d) => {
      (d as unknown as { features: string[] }).features = ['status.upstream'];
      r.sessions[0].status.upstream = {
        clean: true,
        repos: { tool: { behind: 3 } },
      } as never;
    });
    expect(html).toContain('title="3 commits behind main"');
    expect(html).toContain('aria-label="3 commits behind main"');
    expect(html).toContain('↓3');
    expect(html).not.toContain('Commits behind main');
    expect(copy.sessions.behind(1)).toBe('1 commit behind main');
    expect(copy.sessions.behind(3)).toBe('3 commits behind main');
    expect(copy.sessions.behind(30, true)).toBe('30+ commits behind main');
    for (const sel of ['.repo-tag {', '\n.filter-tag-count {', '.agent-badge {']) {
      const at = globals.indexOf(sel);
      const body = globals.slice(at, globals.indexOf('}', at));
      expect(body).toMatch(/font-size:\s*12px/);
    }
  });

  test('the ticket and stacked cells share one rule; the toolbar styles are classes, not inline', () => {
    expect(globals).toContain('.stacked-cell,\n.ticket-cell {');
    expect(globals).not.toContain('\n.stacked-cell {');
    const html = screen();
    expect(html).toMatch(/class="[^"]*\bfilter-input\b/);
    expect(html).toContain('filter-clear');
    expect(html).not.toContain('margin-left:auto');
    expect(html).not.toContain('style="display:grid');
  });
});
