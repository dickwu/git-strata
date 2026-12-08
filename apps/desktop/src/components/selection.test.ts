import { describe, expect, test } from 'bun:test';
import { readdirSync, readFileSync, statSync } from 'node:fs';
import { join } from 'node:path';

const src = join(import.meta.dir, '..');
const globals = readFileSync(join(src, 'app/globals.css'), 'utf8');

function sheets(dir: string): string[] {
  return readdirSync(dir).flatMap((name) => {
    const p = join(dir, name);
    if (statSync(p).isDirectory()) return sheets(p);
    return p.endsWith('.css') ? [p] : [];
  });
}

/** The declaration block of the first rule whose selector list starts with `start`. */
function block(css: string, start: string): string {
  const at = css.indexOf(start);
  expect(at).toBeGreaterThanOrEqual(0);
  const open = css.indexOf('{', at);
  return css.slice(open + 1, css.indexOf('}', open));
}

describe('selection policy (globals.css)', () => {
  test('the page is unselectable, in both spellings', () => {
    const rule = block(globals, 'html,\nbody {\n  user-select: none');
    expect(rule).toMatch(/(?<!-)user-select:\s*none/);
    expect(rule).toMatch(/-webkit-user-select:\s*none/);
    expect(rule).toMatch(/cursor:\s*default/);
  });

  test('form fields, code and identifiers opt back in, in both spellings', () => {
    const at = globals.indexOf('input,\ntextarea,');
    expect(at).toBeGreaterThan(0);
    const open = globals.indexOf('{', at);
    const selectors = globals.slice(at, open);
    for (const s of [
      'input',
      'textarea',
      "[contenteditable='true']",
      'code',
      'pre',
      '.mono',
      '.inline-code',
      '.selectable',
      "[role='alert']",
    ]) {
      expect(selectors).toContain(s);
    }
    const rule = globals.slice(open + 1, globals.indexOf('}', open));
    expect(rule).toMatch(/(?<!-)user-select:\s*text/);
    expect(rule).toMatch(/-webkit-user-select:\s*text/);
  });

  test('text inside a clickable control stays unselectable', () => {
    const at = globals.indexOf(':is(button, a, summary, label');
    expect(at).toBeGreaterThan(0);
    const rule = block(globals, ':is(button, a, summary, label');
    expect(rule).toMatch(/(?<!-)user-select:\s*none/);
    expect(rule).toMatch(/-webkit-user-select:\s*none/);
    expect(globals.slice(at, globals.indexOf('{', at))).toContain(':is(code, .mono, .inline-code)');
  });

  test('the clickable-control rule comes after the opt-in rule, so it wins', () => {
    expect(globals.indexOf(':is(button, a, summary, label')).toBeGreaterThan(
      globals.indexOf('input,\ntextarea,')
    );
  });

  test('every user-select in any sheet has its -webkit- twin', () => {
    for (const file of sheets(src)) {
      const css = readFileSync(file, 'utf8');
      const plain = css.match(/(?<!-)user-select:\s*[\w-]+/g) ?? [];
      const prefixed = css.match(/-webkit-user-select:\s*[\w-]+/g) ?? [];
      expect({ file, n: prefixed.length }).toEqual({ file, n: plain.length });
    }
  });
});
