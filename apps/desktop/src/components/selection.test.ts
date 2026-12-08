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

/** Every `selector { declarations }` pair in a sheet with no nesting or at-rules inside. */
function rules(css: string): { selector: string; body: string }[] {
  const flat = css.replace(/\/\*[\s\S]*?\*\//g, '');
  return [...flat.matchAll(/([^{}]+)\{([^{}]*)\}/g)].map((m) => ({
    selector: m[1]!.replace(/\s+/g, ' ').trim(),
    body: m[2]!,
  }));
}

/** The rule whose selector list contains `member` as one whole entry, in order of appearance. */
function ruleWith(member: string) {
  const hit = rules(globals).filter(
    (r) =>
      r.selector.split(/,\s*(?![^()]*\))/).some((s) => s.trim() === member) &&
      /user-select/.test(r.body)
  );
  expect(hit.length).toBeGreaterThan(0);
  return hit[0]!;
}

const sets = (body: string, value: string) =>
  new RegExp(`(?<!-)user-select:\\s*${value}`).test(body) &&
  new RegExp(`-webkit-user-select:\\s*${value}`).test(body);

describe('selection policy (globals.css)', () => {
  test('the page is unselectable, in both spellings', () => {
    const rule = ruleWith('body');
    expect(rule.selector).toBe('html, body');
    expect(sets(rule.body, 'none')).toBe(true);
    expect(rule.body).toMatch(/cursor:\s*default/);
  });

  test('form fields, code and identifiers opt back in, one whole selector each', () => {
    const rule = ruleWith('input');
    const members = rule.selector.split(/,\s*/);
    for (const s of [
      'input',
      'textarea',
      "[contenteditable='true']",
      'code',
      'pre',
      'kbd',
      '.mono',
      '.inline-code',
      '.selectable',
      "[role='alert']",
    ]) {
      expect(members).toContain(s);
    }
    expect(sets(rule.body, 'text')).toBe(true);
  });

  test('a clickable control, and code inside one, is never selectable', () => {
    const ownSelector = ":is(button, a, summary, label, [role='option'], [role='button'])";
    const own = rules(globals).find((r) => r.selector === ownSelector);
    expect(own).toBeDefined();
    expect(sets(own!.body, 'none')).toBe(true);
    const inner = rules(globals).find((r) => r.selector.includes(':is(code, pre, kbd, .mono'));
    expect(inner).toBeDefined();
    expect(inner!.selector).toContain("[role='option']");
    expect(inner!.selector).toContain('.sessions-table .ant-table-row');
    expect(inner!.selector).toContain(':is(code, pre, kbd, .mono, .inline-code)');
    expect(sets(inner!.body, 'none')).toBe(true);
  });

  test('the control rules follow the opt-in rule, so they win equal specificity', () => {
    const at = (needle: string) => globals.indexOf(needle);
    expect(at(":is(button, a, summary, label, [role='option'], [role='button'])")).toBeGreaterThan(
      at('input,\ntextarea,')
    );
  });

  test('every rule that sets user-select sets its -webkit- twin with the same value', () => {
    let seen = 0;
    for (const file of sheets(src)) {
      for (const r of rules(readFileSync(file, 'utf8'))) {
        const plain = [...r.body.matchAll(/(?<!-)user-select:\s*([\w-]+)/g)].map((m) => m[1]);
        const prefixed = [...r.body.matchAll(/-webkit-user-select:\s*([\w-]+)/g)].map((m) => m[1]);
        seen += plain.length;
        expect({ file, selector: r.selector, prefixed }).toEqual({
          file,
          selector: r.selector,
          prefixed: plain,
        });
      }
    }
    expect(seen).toBeGreaterThan(8);
  });
});
