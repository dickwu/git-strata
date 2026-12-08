import { describe, expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { renderToStaticMarkup } from 'react-dom/server';
import type { Verdict } from '../lib/approve';
import type { Proposal } from '../lib/types';
import facts from './Facts.module.css';
import css from './ReviewModal.module.css';
import { ConflictFacts, ConflictPaths, ProposalFacts, ResultView } from './ReviewModal';

const here = import.meta.dir;
const sheet = readFileSync(join(here, 'ReviewModal.module.css'), 'utf8');
const source = readFileSync(join(here, 'ReviewModal.tsx'), 'utf8');

function rule(selector: string): string {
  const esc = selector.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
  const m = sheet.match(new RegExp(`(?:^|\\n)${esc} \\{([^}]*)\\}`));
  if (!m) throw new Error(`rule ${selector} not found`);
  return m[1].replace(/\/\*[\s\S]*?\*\//g, '');
}

const FROM = 'a'.repeat(64);
const TO = 'b'.repeat(64);
const HEAD = 'c'.repeat(40);
const proposal = (over: Partial<Proposal> = {}): Proposal => ({
  id: 7,
  repo: 'web',
  created: '2026-12-08T17:05:00Z',
  origin: { kind: 'Main' },
  state: { kind: 'Pending' },
  from: FROM,
  to: TO,
  head: HEAD,
  from_inputs: 'x',
  to_inputs: 'y',
  ...over,
});

describe('review modal facts', () => {
  test('ProposalFacts: labels without colons, full hashes as titles, short hashes shown', () => {
    const html = renderToStaticMarkup(<ProposalFacts p={proposal()} />);
    expect(html).toContain('>Main at</dt>');
    expect(html).toContain('>Dependencies</dt>');
    expect(html).not.toMatch(/<dt[^>]*>[^<]*[:：]/);
    expect(html).toContain(`<span class="mono" title="${HEAD}">${HEAD.slice(0, 7)}</span>`);
    expect(html).toContain(`<span class="mono" title="${FROM}">${FROM.slice(0, 8)}</span>`);
    expect(html).toContain(`<span class="mono" title="${TO}">${TO.slice(0, 8)}</span>`);
    expect(html).toContain('aria-hidden="true"');
    expect(html).toContain('install inputs changed');
  });

  test('ProposalFacts: no Main-at row without a head, no inputs note without hashes', () => {
    const html = renderToStaticMarkup(
      <ProposalFacts p={proposal({ head: null, from_inputs: undefined, to_inputs: undefined })} />
    );
    expect(html).not.toContain('Main at');
    expect(html).not.toContain('install inputs');
  });

  test('ConflictFacts keeps session and repo in mono', () => {
    const html = renderToStaticMarkup(<ConflictFacts session="S1" repo="web" />);
    expect(html).toContain('>Session</dt>');
    expect(html).toContain('<span class="mono">S1</span>');
    expect(html).toContain('<span class="mono">web</span>');
  });
});

describe('review modal conflict paths', () => {
  const full = (rel: string) => `/sandbox/web/${rel}`;
  const html = renderToStaticMarkup(
    <ConflictPaths paths={['src/a.rs', 'docs/b c.md']} full={full} />
  );

  test('one icon button per path, named by the full path it copies', () => {
    expect(html.match(/<button /g)?.length).toBe(2);
    expect(html).toContain('aria-label="Copy /sandbox/web/src/a.rs"');
    expect(html).toContain('aria-label="Copy /sandbox/web/docs/b c.md"');
    expect(html).not.toContain('Copy path');
    expect(html).not.toContain('ant-btn');
  });

  test('the path wraps after slashes and the full path is its tooltip', () => {
    expect(html).toContain('title="/sandbox/web/src/a.rs"');
    expect(html).toContain(`<span class="${facts.seg}">`);
    expect(html).toContain(`<code class="mono ${facts.path}">`);
  });
});

describe('review modal result rows', () => {
  const v: Verdict = {
    tone: 'error',
    title: 'Something failed.',
    notes: [],
    again: false,
    replacement: null,
    rows: [
      {
        session: 'S1',
        state: 'failed',
        label: '✗ Failed',
        detail: 'disk <b>full</b>',
        conflicts: 2,
      },
      { session: 'S2', state: 'moved', label: '✓ Moved', detail: null, conflicts: 0 },
    ],
  };
  const html = renderToStaticMarkup(<ResultView v={v} onOpen={() => {}} />);

  test('the error detail is selectable and stays escaped', () => {
    expect(html).toContain(
      `<span class="${css.rowDetail} selectable">disk &lt;b&gt;full&lt;/b&gt;</span>`
    );
  });

  test('both the session id and the conflict count render', () => {
    expect(html).toContain('<span class="mono">S1</span>');
    expect(html).toContain('2 conflicts');
  });
});

describe('review modal styles and flow pins', () => {
  test('red words use --sev-red; --danger stays on the banner rules only', () => {
    expect(
      rule(".rows li[data-state='failed'] .rowState,\n.rows li[data-state='unknown'] .rowState")
    ).toContain('var(--sev-red)');
    expect(rule('.rowConflicts')).toContain('var(--sev-red)');
    const uses = sheet
      .split('}')
      .filter((block) => block.includes('var(--danger)'))
      .map((block) => block.trim().split('{')[0]);
    expect(uses.length).toBeGreaterThan(0);
    for (const selector of uses) expect(selector).toMatch(/^\.banner\[data-tone=/);
  });

  test('section headings are 13px/600 without the letter-spaced eyebrow', () => {
    const h = rule('.h');
    expect(h).toMatch(/font-size:\s*13px/);
    expect(h).toMatch(/font-weight:\s*600/);
    expect(h).not.toMatch(/letter-spacing|var\(--text-muted\)/);
  });

  test('the state line is a baseline row without a negative margin', () => {
    const line = rule('.stateLine');
    expect(line).toMatch(/display:\s*flex/);
    expect(line).toMatch(/align-items:\s*baseline/);
    expect(line).not.toMatch(/margin/);
    expect(source).toMatch(
      /<Tag className=\{css\.tag\}>\{t\.pending\}<\/Tag>\s*<Origin p=\{p\} \/>/
    );
  });

  test('no local grid, chip style or copy implementation is left', () => {
    expect(sheet).not.toMatch(/\.facts dt|\.facts dd|\.terminal code|\.paths \.mono/);
    expect(rule('.facts')).not.toMatch(/grid-template-columns/);
    expect(source).not.toMatch(/useCopy|copyLabel|setTimeout\(\(\) => setDone/);
    expect(source).not.toMatch(/<dl\b|<dt\b|<dd\b/);
  });

  test('the terminal command sits in a CopyCommand under its sentence; the footer has no copy button', () => {
    const pair =
      /<p className=\{css\.terminal\}>\{t\.terminal\}<\/p>\s*<CopyCommand command=\{t\.command\((?:target|p)\.id\)\} \/>/g;
    expect(source.match(pair)?.length).toBe(2);
    expect(source).not.toContain('commandButton');
    expect(source).not.toMatch(/<code className="mono">\{t\.command/);
    for (const m of source.matchAll(/footer = (?:phase\.slow \?)?[\s\S]*?;\n/g))
      expect(m[0]).not.toMatch(/CopyCommand|CopyButton|Copyable/);
  });

  test('the shared pieces the modal renders have no key handlers, autofocus or Enter (§4.7)', () => {
    for (const file of ['Facts.tsx', 'CopyCommand.tsx']) {
      const c = readFileSync(join(here, file), 'utf8')
        .replace(/\/\*[\s\S]*?\*\//g, '')
        .replace(/\/\/.*$/gm, '');
      expect([
        file,
        /autoFocus|onKey(Down|Up|Press)|['"]Enter['"]|htmlType="submit"/.test(c),
      ]).toEqual([file, false]);
    }
  });
});
