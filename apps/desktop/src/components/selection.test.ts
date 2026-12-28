import { describe, expect, test } from 'bun:test';
import { readdirSync, readFileSync, statSync } from 'node:fs';
import { join } from 'node:path';
import { bindSelectionGuards } from '../lib/selection';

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
    selector: m[1]!.replace(/\s+/g, ' ').replace(/\( /g, '(').replace(/ \)/g, ')').trim(),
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
      "[contenteditable='']",
      "[contenteditable='true']",
      "[contenteditable='plaintext-only']",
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

  test('controls and their code stay unselectable except for explicit copy labels', () => {
    const ownSelector =
      ":is(button, a, summary, label:not(.selectable), [role='option'], [role='button'])";
    const own = rules(globals).find((r) => r.selector === ownSelector);
    expect(own).toBeDefined();
    expect(sets(own!.body, 'none')).toBe(true);
    const inner = rules(globals).find((r) => r.selector.includes(':is(code, pre, kbd, .mono'));
    expect(inner).toBeDefined();
    expect(inner!.selector).toBe(
      ":is(button, a, summary, label:not(.selectable), [role='option'], [role='button'], .sessions-table .ant-table-row) :is(code, pre, kbd, .mono, .inline-code)"
    );
    expect(sets(inner!.body, 'none')).toBe(true);
  });

  test('the control rules follow the opt-in rule, so they win equal specificity', () => {
    const at = (needle: string) => globals.indexOf(needle);
    expect(
      at(":is(button, a, summary, label:not(.selectable), [role='option'], [role='button'])")
    ).toBeGreaterThan(at('input,\ntextarea,'));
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

// Bun has no browser DOM. Keep the actual listeners and model just the computed
// style and selection that WebKit supplies, including events on a text node.
function page() {
  const listeners = new Map<string, (event: Event) => void>();
  const selection = {
    anchorNode: null as Node | null,
    selected: null as Node | null,
    selectAllChildren(node: Node) {
      this.selected = node;
    },
  };
  const doc = {
    defaultView: { getComputedStyle: (element: HTMLElement) => element.style },
    getSelection: () => selection,
    addEventListener: (name: string, listener: (event: Event) => void) =>
      listeners.set(name, listener),
    removeEventListener: (name: string, listener: (event: Event) => void) => {
      if (listeners.get(name) === listener) listeners.delete(name);
    },
  } as unknown as Document;
  function element(userSelect: string, parentElement?: HTMLElement, tagName = 'SPAN') {
    return {
      nodeType: 1,
      tagName,
      parentElement,
      style: { userSelect },
      matches: (selector: string) => selector.split(', ').includes(tagName.toLowerCase()),
      contains(node: Node | null) {
        for (let n = node; n; n = n.parentElement) if (n === this) return true;
        return false;
      },
    } as HTMLElement;
  }
  function fire(type: string, target: Node, keys: Partial<KeyboardEvent> = {}) {
    const event = new Event(type, { cancelable: true });
    Object.defineProperty(event, 'target', { value: target });
    Object.assign(event, keys);
    listeners.get(type)?.(event);
    return event.defaultPrevented;
  }
  const unbind = bindSelectionGuards(doc);
  const body = element('none', undefined, 'BODY');
  return { element, body, selection, fire, unbind, listeners };
}

describe('document selection guards', () => {
  const selectAll = { key: 'a', metaKey: true };

  test('chrome blocks drag and select-all only, and unmount removes both listeners', () => {
    const { fire, body, listeners, unbind } = page();
    expect(fire('selectstart', body)).toBe(true);
    expect(fire('keydown', body, selectAll)).toBe(true);
    expect(fire('keydown', body, { key: 'A', ctrlKey: true })).toBe(true);
    expect(fire('keydown', body, { key: 'a' })).toBe(false);
    expect(fire('keydown', body, { key: 'k', metaKey: true })).toBe(false);
    expect(fire('keydown', body, { key: 'c', metaKey: true })).toBe(false);
    unbind();
    expect(listeners.size).toBe(0);
  });

  test('fields and editable descendants retain native selection', () => {
    const { element, fire, body } = page();
    const editable = Object.assign(element('text', body), { isContentEditable: true });
    for (const field of [
      element('text', body, 'INPUT'),
      element('text', body, 'TEXTAREA'),
      editable,
    ]) {
      expect(fire('keydown', field, selectAll)).toBe(false);
      expect(fire('selectstart', field)).toBe(false);
    }
  });

  test('select-all stays in the focused log or the block containing a selection', () => {
    const { element, fire, body, selection } = page();
    const log = element('text', body);
    const line = element('auto', log);
    const text = { nodeType: 3, parentElement: line } as Node;
    expect(fire('selectstart', text)).toBe(false);
    expect(fire('selectstart', element('none', log, 'BUTTON'))).toBe(true);
    selection.anchorNode = text;
    expect(fire('keydown', body, selectAll)).toBe(true);
    expect(selection.selected).toBe(log);
    const other = element('text', body);
    expect(fire('keydown', other, selectAll)).toBe(true);
    expect(selection.selected).toBe(other);
  });

  test('select-all on a path excludes the adjacent Copy button and its live feedback', () => {
    const { element, fire, body, selection } = page();
    const fact = element('text', body, 'DD');
    const path = element('text', fact, 'CODE');
    selection.anchorNode = element('text', path);
    expect(fire('keydown', body, selectAll)).toBe(true);
    expect(selection.selected).toBe(path);
  });
});
