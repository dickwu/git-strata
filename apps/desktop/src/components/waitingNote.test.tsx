import { describe, expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { renderToStaticMarkup } from 'react-dom/server';
import { CopyCommand } from './CopyCommand';
import { WaitingList, WaitingNote } from './WaitingNote';
import { conflictItems, type WaitingGroup } from '@/lib/view';

const css = readFileSync(join(import.meta.dir, '../app/globals.css'), 'utf8');

function rule(selector: string): string {
  const start = css.indexOf(`${selector} {`);
  expect(start).toBeGreaterThanOrEqual(0);
  const end = css.indexOf('\n}', start);
  return css.slice(start, end + 2);
}

describe('Waiting for you panel layout', () => {
  test('the list sizes to its client box and keeps the title sticky', () => {
    const list = rule('.waiting-list');
    expect(list).toContain('overflow-x: hidden');
    expect(list).toContain('overflow-y: auto');
    expect(list).toContain('scrollbar-gutter: stable');
    expect(list).toContain('max-width: 100%');
    expect(list).toContain('min-width: 0');

    const title = rule('.waiting-list-title');
    expect(title).toContain('position: sticky');
    expect(title).toContain('top: 0');
    expect(title).toContain('background: var(--bg-panel)');

    const time = rule('.waiting-head time');
    expect(time).toContain('flex: none');
    expect(time).toContain('white-space: nowrap');

    const review = rule('.waiting-origin .waiting-review');
    expect(review).toContain('flex: none');

    const summary = rule('.waiting-summary');
    expect(summary).toContain('overflow-wrap: break-word');
    expect(summary).not.toContain('white-space: nowrap');
    expect(summary).not.toContain('text-overflow: ellipsis');

    const applying = rule('.applying-list');
    expect(applying).toContain('overflow-x: hidden');
    expect(applying).toContain('scrollbar-gutter: stable');
  });

  test('the sync command wraps on spaces and Copy keeps the full text', () => {
    const command = 'cd ~ && git-strata sync --session s-jntjynfp --repo admin';
    const block = rule('.copy-command code');
    expect(block).toContain('white-space: pre-wrap');
    const token = rule('.copy-command-token');
    expect(token).toContain('display: inline-block');
    expect(token).toContain('max-width: 100%');

    const html = renderToStaticMarkup(<CopyCommand command={command} />);
    // React escapes "&&" as "&amp;&amp;" in the Copy label; the visible command
    // is split into nowrap tokens so flags like --repo stay on one line.
    expect(html).toContain('class="copy-command-token"');
    expect(html).toContain('--session');
    expect(html).toContain('s-jntjynfp');
    expect(html).toContain('--repo');
    expect(html).toContain(
      'aria-label="Copy cd ~ &amp;&amp; git-strata sync --session s-jntjynfp --repo admin"'
    );
  });

  test('CopyCommand is the command plus one labelled icon button on a sunken row', () => {
    const command = 'cd ~ && git-strata sync --session s-jntjynfp --repo admin';
    const html = renderToStaticMarkup(<CopyCommand command={command} />);
    expect(html.match(/<button /g)?.length).toBe(1);
    expect(html).toContain('<output class="sr-only"></output>');
    expect(html).not.toContain('role="status"');
    expect(html).toContain('<code class="mono">');
    // The visible tokens, joined, are the command exactly (nothing added or lost by splitting).
    const code = html.slice(html.indexOf('<code'), html.indexOf('</code>'));
    const text = code
      .replace(/<[^>]*>/g, '')
      .replace(/&amp;/g, '&')
      .replace(/&gt;/g, '>');
    expect(text).toBe(command);
    // The surface: a row with the button beside the command, not under it.
    const surface = rule('.copy-command');
    expect(surface).toContain('display: flex');
    expect(surface).not.toContain('flex-direction: column');
    expect(surface).toContain('width: fit-content');
    expect(surface).toContain('var(--bg-sunken)');
    expect(surface).toContain('border: 1px solid var(--border)');
  });
});

describe('Waiting list rendering', () => {
  test('a retained file gives the rule and verification step before the command', () => {
    const items = conflictItems('S1', 'web', 'owner', {
      behind: 0,
      conflicts: ['gen/map.json'],
      retained_generated: [
        {
          path: 'gen/map.json',
          pattern: 'gen/**',
          target: 'b'.repeat(40),
          retained_at: '2026-12-08T17:05:00Z',
        },
      ],
    });
    const html = renderToStaticMarkup(
      <WaitingList groups={[{ repo: 'web', applying: [], items }]} />
    );
    expect(html).toContain('Matched gen/** · kept at bbbbbbbb');
    expect(html).toContain('Verify the output');
    expect(html).toContain('--repo web --resolved gen/map.json');
    expect(html.indexOf('Verify the output')).toBeLessThan(html.indexOf('--resolved'));
  });

  test('a preview alone opens the list without counting as a human task or a conflict', () => {
    const groups: WaitingGroup[] = [
      {
        repo: 'tool',
        applying: [],
        items: [
          {
            kind: 'edits',
            key: 'edits:S1:tool',
            session: 'S1',
            repo: 'tool',
            number: 2,
            since: null,
            agent: 'grok-bot',
            affected: [{ id: 'S1', ticket: null }],
            title: 'Main changed 2 files you also changed',
            summary: 'Overlapping edits in src/a',
          },
        ],
      },
    ];
    const trigger = renderToStaticMarkup(<WaitingNote groups={groups} />);
    expect(trigger).toContain('1 repo with shared edits');
    expect(trigger).not.toContain('waiting for you');
    expect(trigger).not.toContain('needs an agent');
    const list = renderToStaticMarkup(<WaitingList groups={groups} />);
    expect(list).toContain('Shared edits');
    expect(list).not.toContain('Waiting for you');
    expect(list).toContain('Overlapping edits in src/a');
    expect(list).toContain('grok-bot');
    expect(list).toContain('S1');
    expect(list).not.toContain('Review');
  });

  test('a blocked repo shows the owner, elapsed wait, attempts and paths', () => {
    const since = new Date(Date.now() - 53 * 60_000).toISOString();
    const html = renderToStaticMarkup(
      <WaitingList
        groups={[
          {
            repo: 'staff-api',
            applying: [],
            items: [
              {
                kind: 'conflict',
                key: 'blocked',
                session: 'S1',
                repo: 'staff-api',
                since,
                title: 'Auto-sync blocked · 3 commits behind',
                agent: 'grok-bot',
                paths: ['src/a', 'src/b'],
                number: 4,
                attempts: 5,
              },
            ],
          },
        ]}
      />
    );
    for (const text of [
      '3 commits behind',
      'Waiting 53m',
      'grok-bot',
      '5 attempts',
      'src/a',
      'src/b',
      '+2 more',
    ])
      expect(html).toContain(text);
    expect(html).toContain(`dateTime="${since}"`);
  });
  const groups: WaitingGroup[] = [
    {
      repo: 'admin',
      applying: [],
      items: [
        {
          key: 'deps:7',
          kind: 'deps',
          number: 7,
          repo: 'admin',
          session: 's-abc',
          since: null,
          summary: '3 packages changed',
          summarySince: 'session_base',
          mode: 'confirm',
          affected: [{ id: 's-def', ticket: null }],
        },
        { key: 'relax', kind: 'relax', number: 0, repo: 'admin', session: null, since: null },
        {
          key: 'deferred:2',
          kind: 'deferred',
          number: 2,
          repo: 'admin',
          session: 's-old',
          since: null,
        },
      ],
    },
  ];
  const html = renderToStaticMarkup(<WaitingList groups={groups} stale />);

  test('session ids are mono, with a ticket fallback; the base note joins the summary line', () => {
    expect(html).toContain('<span class="mono">s-abc</span>');
    expect(html).toContain('No ticket · <span class="mono">s-def</span>');
    expect(html).toMatch(
      /3 packages changed<span class="muted"> · since session base<\/span><\/p>/
    );
  });

  test('Review, Open Daemon and Open oldest session share one end-of-line action class', () => {
    expect(html.match(/waiting-action/g)?.length).toBe(3);
    expect(html).toContain('waiting-action waiting-review');
    const action = rule('.waiting-action');
    expect(action).toContain('margin-left: auto');
    expect(action).toContain('flex: none');
  });

  test('stale text is the red severity token; repo headings are 13px semibold; the dot is amber', () => {
    expect(html).toContain('class="waiting-stale"');
    expect(rule('.waiting-stale')).toContain('color: var(--sev-red)');
    expect(rule('.waiting-group h3')).toMatch(/font-size: 13px;\s+font-weight: 600/);
    expect(rule(".dot[data-state='waiting']")).toContain('var(--sev-amber)');
  });

  test('the trigger dot is amber in markup; a summary-less base note keeps its words', () => {
    const trigger = renderToStaticMarkup(<WaitingNote groups={groups} />);
    expect(trigger).toContain('class="dot" data-state="waiting"');
    expect(trigger).not.toContain('data-state="down"');
    const bare = renderToStaticMarkup(
      <WaitingList
        groups={[
          {
            repo: 'admin',
            applying: [],
            items: [
              {
                key: 'deps:9',
                kind: 'deps',
                number: 9,
                repo: 'admin',
                session: null,
                since: null,
                summarySince: 'session_base',
                mode: 'apply',
              },
            ],
          },
        ]}
      />
    );
    expect(bare).toContain('<span class="muted">since session base</span>');
  });

  test('the applying list clears the summary by a gap, not a fixed offset', () => {
    expect(rule('.applying-list')).toContain('top: calc(100% + 4px)');
  });
});
