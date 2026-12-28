import { describe, expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { renderToStaticMarkup } from 'react-dom/server';
import {
  Copyable,
  CopyButton,
  CopyIdentifier,
  copyText,
  Entries,
  Facts,
  Figure,
  PathMiddle,
  PathText,
  Row,
  Section,
} from './Facts';
import css from './Facts.module.css';

const sheet = readFileSync(join(import.meta.dir, 'Facts.module.css'), 'utf8');

describe('shared fact primitives', () => {
  test('PathText wraps only after a slash and adds no characters', () => {
    const html = renderToStaticMarkup(<PathText path="/Applications/GIT STRATA.app/git-stratad" />);
    const pieces = [...html.matchAll(new RegExp(`<span class="${css.seg}">([^<]*)</span>`, 'g'))];
    expect(pieces.map((m) => m[1])).toEqual(['/Applications/', 'GIT STRATA.app/', 'git-stratad']);
    expect(pieces.map((m) => m[1]).join('')).toBe('/Applications/GIT STRATA.app/git-stratad');
    expect(html).toContain(`<code class="mono ${css.path}">`);
  });

  test('PathText takes an extra class after its own', () => {
    const html = renderToStaticMarkup(<PathText path="/a/b" className="extra" />);
    expect(html).toContain(`<code class="mono ${css.path} extra">`);
  });

  test('the quiet modifier is a two-class rule, so it out-ranks .path whatever the load order', () => {
    expect(sheet).toMatch(/\.path\.quiet \{[^}]*color: var\(--text-muted\);/);
    const html = renderToStaticMarkup(<PathText path="/a/b" className={css.quiet} />);
    expect(html).toContain(`<code class="mono ${css.path} ${css.quiet}">`);
  });

  test('PathMiddle keeps the last component whole and adds no characters', () => {
    const text = (html: string) => html.replace(/<[^>]*>/g, '');
    const html = renderToStaticMarkup(<PathMiddle path="/a/b/c d/" className="muted" />);
    expect(html).toContain(
      `<code class="mono ${css.middle} muted" style="--tail:4ch" title="/a/b/c d/">`
    );
    expect(html).toContain(`<span class="${css.head}">/a/b/</span>c d/</code>`);
    expect(text(html)).toBe('/a/b/c d/');
    const bare = renderToStaticMarkup(<PathMiddle path="name" />);
    expect(bare).not.toContain(css.head);
    expect(text(bare)).toBe('name');
    expect(sheet).toMatch(/\.head \{[^}]*text-overflow: ellipsis;/);
    // Flex items are block boxes: a selection across them copies with a line break.
    const middle = sheet.match(/\.middle \{[^}]*\}/)![0];
    expect(middle).not.toMatch(/display:\s*(flex|inline-flex|grid)/);
    expect(sheet.match(/\.head \{[^}]*\}/)![0]).toContain('display: inline-block');
  });

  test('CopyButton has one label and one empty live region', () => {
    const html = renderToStaticMarkup(<CopyButton text="357" label="Copy PID" />);
    expect(html.match(/<button /g)?.length).toBe(1);
    expect(html).toContain('aria-label="Copy PID"');
    expect(html).toContain('<output class="sr-only"></output>');
  });

  test('Copyable keeps the text beside, not inside, its button', () => {
    const html = renderToStaticMarkup(
      <Copyable copy="357" label="Copy PID">
        <span className="mono">357</span>
      </Copyable>
    );
    expect(html).toContain('<span class="mono">357</span></span><button type="button"');
  });

  test('an identifier label activates one native button with feedback and selectable text', () => {
    const html = renderToStaticMarkup(
      <CopyIdentifier value="123456789" label="Copy head">
        <span className="mono">1234567</span>
      </CopyIdentifier>
    );
    const id = html.match(/<label for="([^"]+)" class="selectable">/)?.[1];
    expect(id).toBeTruthy();
    expect(html).toContain(`<button type="button" id="${id}"`);
    expect(html).toContain('aria-label="Copy head"');
    expect(html).toContain('data-state="idle"');
    expect(html).toContain('<output class="sr-only"></output>');
    expect(html).toContain('>1234567</span></label>');
    expect(html.match(/<button /g)).toHaveLength(1);
    for (const value of [null, undefined, '', '   ']) {
      expect(renderToStaticMarkup(<CopyIdentifier value={value} label="Copy head" />)).toBe(
        '<span class="muted">—</span>'
      );
    }
  });

  test('the clipboard gets the exact value and a refused or missing writer reports failure', async () => {
    const original = Object.getOwnPropertyDescriptor(navigator, 'clipboard');
    const seen: string[] = [];
    const clipboard = (writeText?: (value: string) => Promise<void>) =>
      Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText } });
    try {
      clipboard(async (value) => {
        seen.push(value);
      });
      const values = ['abcdef0'.repeat(6), ' /sandbox/path with spaces/ '];
      for (const value of values) expect(await copyText(value)).toBe('copied');
      expect(seen).toEqual(values);
      clipboard(() => Promise.reject(new Error('denied')));
      expect(await copyText('denied')).toBe('failed');
      clipboard();
      expect(await copyText('missing')).toBe('failed');
    } finally {
      if (original) Object.defineProperty(navigator, 'clipboard', original);
      else Reflect.deleteProperty(navigator, 'clipboard');
    }
  });

  test('Row takes an element as its label', () => {
    const html = renderToStaticMarkup(
      <Facts>
        <Row label={<span title="why">Label</span>}>Value</Row>
      </Facts>
    );
    expect(html).toContain(`<dt class="${css.label}"><span title="why">Label</span></dt>`);
  });

  test('Row has no colon and Facts widens only on request', () => {
    const grid = renderToStaticMarkup(
      <Section title="Group">
        <Facts>
          <Row label="Label">Value</Row>
        </Facts>
      </Section>
    );
    expect(grid).toContain('>Group</h2>');
    expect(grid).toContain('<dt class="' + css.label + '">Label</dt>');
    expect(grid).not.toMatch(/<dt[^>]*>[^<]*[:：]/);
    expect(grid).toContain(`<dl class="${css.grid}">`);
    const wide = renderToStaticMarkup(
      <Facts wide>
        <Row label="Label">Value</Row>
      </Facts>
    );
    expect(wide).toContain(`<dl class="${css.grid} ${css.wide}">`);
    expect(sheet).toMatch(/\.wide \{\s*grid-template-columns:\s*152px minmax\(0, 1fr\);/);
  });

  test('Entries lists its values one per line and is selectable on its own', () => {
    const html = renderToStaticMarkup(
      <Entries>
        <Copyable copy="/a" label="Copy /a">
          <PathText path="/a" /> · this app
        </Copyable>
      </Entries>
    );
    expect(html).toContain(`<div class="${css.entries}"><div class="${css.copyable}">`);
    expect(sheet).toMatch(
      /\.entries \{[^}]*user-select: text;[^}]*-webkit-user-select: text;[^}]*cursor: auto;/
    );
  });

  test('Figure is tabular; zero is a muted word, "0" unless given one', () => {
    expect(renderToStaticMarkup(<Figure n={1234} />)).toBe(
      `<span class="${css.figure}">1,234</span>`
    );
    expect(renderToStaticMarkup(<Figure n={0} />)).toBe(
      `<span class="${css.figure}"><span class="muted">0</span></span>`
    );
    expect(renderToStaticMarkup(<Figure n={0} none="None yet" />)).toContain(
      '<span class="muted">None yet</span>'
    );
  });

  test('every user-select in the sheet has its -webkit- twin', () => {
    const plain = sheet.match(/(?<!-)user-select:\s*\w+/g) ?? [];
    const prefixed = sheet.match(/-webkit-user-select:\s*\w+/g) ?? [];
    expect(plain.length).toBeGreaterThan(0);
    expect(prefixed.length).toBe(plain.length);
  });
});
