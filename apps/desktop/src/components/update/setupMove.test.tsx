import { describe, expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { renderToStaticMarkup } from 'react-dom/server';
import { BusyLine } from './BusyLine';
import { MoveDaemon } from './MoveDaemon';
import { SetupDaemon } from './SetupDaemon';
import css from './UpdateDialog.module.css';

const read = (file: string) => readFileSync(join(import.meta.dir, file), 'utf8');
const move = read('MoveDaemon.tsx');
const setup = read('SetupDaemon.tsx');
const sheet = read('UpdateDialog.module.css');

// The Move and Setup dialogs live in closed modals that static markup cannot reach, so their
// bodies are checked at the source, as modals.test.ts does for destroyOnHidden.
describe('Move and Setup dialogs', () => {
  test('BusyLine is a status line: the breathing dot (hidden from readers), then the words', () => {
    const html = renderToStaticMarkup(<BusyLine>Checking the saved move…</BusyLine>);
    expect(html).toBe(
      `<output class="${css.line}"><span class="${css.pulse}" aria-hidden="true"></span>Checking the saved move…</output>`
    );
    expect(sheet).toMatch(/\.pulse \{[^}]*animation: breathe 1\.4s/);
  });

  test('each modal body sits in the stack, and the progress lines are BusyLines', () => {
    expect(move).toContain('<div className={css.stack}>');
    expect(setup).toContain('<div className={css.stack}>');
    expect(move).toMatch(/<BusyLine>\s*\{cancelling/);
    expect(setup).toContain('<BusyLine>{progressText(phase)}</BusyLine>');
    // No bare progress paragraph or <output> is left for a running state.
    expect(move).not.toContain('aria-live');
    expect(setup).not.toMatch(/<output>\{progressText/);
  });

  test('code is inline-code and the manual steps are a numbered list', () => {
    for (const src of [move, setup]) {
      expect(src).not.toMatch(/<code>/);
      expect(src.match(/<code\b/g)?.length).toBe(
        src.match(/<code className="inline-code">/g)?.length
      );
    }
    expect(move).toContain('<ol className={css.steps}>');
    expect(move).not.toMatch(/<ol>/);
    expect(move.match(/<div className=\{css\.alertBody\}>/g)?.length).toBe(3);
    expect(move).not.toContain('<>\n                  <p>');
    expect(sheet).toMatch(/\.alertBody \{\s*display: grid;\s*gap: 8px;/);
  });

  test('the Setup consent is "Confirm store upgrade", titled as the other consent dialogs', () => {
    expect(setup).toContain('<span className={css.title}>Confirm store upgrade</span>');
    expect(setup).not.toContain('Confirm store migration');
  });

  test('Setup is a grid of controls, not Space, and its trigger is a plain button', () => {
    expect(setup).not.toMatch(/\bSpace\b/);
    const html = renderToStaticMarkup(<SetupDaemon />);
    expect(html.startsWith('<div class="setup-actions"><button type="button" class="ant-btn')).toBe(
      true
    );
    expect(html).toContain('Set up daemon');
    expect(html).not.toContain('ant-btn-primary');
  });

  test('a closed Move dialog is its button only', () => {
    const html = renderToStaticMarkup(<MoveDaemon mode="resume" />);
    expect(html).toContain('Resume daemon move');
    expect(html).not.toContain('ant-modal');
  });
});
