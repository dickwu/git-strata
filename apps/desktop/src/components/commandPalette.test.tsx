import { describe, expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { renderToStaticMarkup } from 'react-dom/server';
import type { Entry } from '@/lib/palette';
import { copy } from '@/lib/copy';
import { PaletteList } from './CommandPalette';
import { Titlebar } from './Titlebar';

const globals = readFileSync(join(import.meta.dir, '../app/globals.css'), 'utf8');
const rule = (selector: string) => {
  const head = `\n${selector} {`;
  expect(globals.split(head).length).toBe(2);
  const from = globals.indexOf(head) + head.length;
  return globals.slice(from, globals.indexOf('}', from));
};

const entry = (key: string, label: string, hint?: string): Entry => ({
  key,
  label,
  hint,
  keywords: [],
  action: { kind: 'refresh' },
});

const render = (entries: Entry[], active = 0) =>
  renderToStaticMarkup(
    <PaletteList entries={entries} active={active} onActive={() => {}} onRun={() => {}} />
  );

describe('command palette', () => {
  const entries = [
    entry('a', 'Sessions', 'screen'),
    entry('b', 'A very long session title that cannot fit on one row of the palette'),
  ];

  test('rows keep the listbox roles; the active one is selected and marked', () => {
    const html = render(entries, 1);
    expect(html).toContain('<div id="palette-list" role="listbox" class="palette-list">');
    expect(html).toContain('id="palette-a" role="option" aria-selected="false"');
    expect(html).toContain(
      'id="palette-b" role="option" aria-selected="true" class="nav-item" data-active="true"'
    );
    expect(html.match(/data-active="true"/g)?.length).toBe(1);
  });

  test('the hint is quiet by colour, not by opacity, and a label carries its full text', () => {
    const html = render(entries);
    expect(html).toContain('<span class="mono muted palette-hint">screen</span>');
    expect(html).not.toContain('opacity');
    expect(rule('.palette-hint')).not.toMatch(/opacity/);
    expect(html.match(/class="palette-label" title="/g)?.length).toBe(entries.length);
    expect(html).not.toContain('style=');
    expect(html).toContain(`<span class="palette-label" title="${entries[1].label}">`);
    // No hint, no hint element; a hint that repeats the label (a session with no ticket) is dropped.
    expect(render([entry('d', 'abc123', 'abc123')])).not.toContain('palette-hint');
    expect(render([entry('c', 'Refresh')])).not.toContain('palette-hint');
  });

  test('no match shows the empty line, still inside the listbox', () => {
    const html = render([]);
    expect(html).toContain(`<div class="muted palette-empty">${copy.palette.empty}</div>`);
    expect(html).not.toContain('role="option"');
  });

  test('the list scrolls down only, a long label gives way and the hint stays whole', () => {
    expect(rule('.palette-list')).toMatch(/overflow: hidden auto;/);
    expect(rule('.palette-list')).toMatch(/max-height: 320px;/);
    const label = rule('.palette-label');
    expect(label).toMatch(/min-width: 0;/);
    expect(label).toMatch(/overflow: hidden;/);
    expect(label).toMatch(/text-overflow: ellipsis;/);
    expect(rule('.palette-hint')).toMatch(/flex: none;/);
    expect(rule('.palette-hint')).toMatch(/margin-left: auto;/);
    // On the active tint the muted hint is 4.1:1 in dark, under the 4.5 floor: it takes the row's colour.
    expect(rule(".nav-item[data-active='true'] .palette-hint")).toMatch(/color: inherit;/);
  });
});

describe('title bar', () => {
  test('the search button and the drag spacer use classes, not inline styles', () => {
    const html = renderToStaticMarkup(<Titlebar />);
    expect(html).not.toContain('style=');
    expect(html).toContain('class="nav-item titlebar-search"');
    expect(html).toContain('data-tauri-drag-region="true" class="titlebar-spacer"');
    expect(html).toContain(`aria-label="${copy.palette.open}"`);
    expect(html).toContain('<span class="muted">⌘K</span>');
  });

  test('.nav-item is one rule; the search override comes after it and is the same specificity', () => {
    expect(globals.match(/(?:^|\n)\.nav-item \{/g)?.length).toBe(1);
    expect(rule('.nav-item')).toMatch(/white-space: nowrap;/);
    expect(globals.indexOf('\n.titlebar-search {')).toBeGreaterThan(
      globals.indexOf('\n.nav-item {')
    );
    expect(rule('.titlebar-search')).toMatch(/width: auto;\s*height: 24px;\s*gap: 6px;/);
  });
});
