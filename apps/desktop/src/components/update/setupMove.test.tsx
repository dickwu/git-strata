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
    expect(move).toMatch(/<div className=\{css\.stack\}>[\s\S]*<\/div>\s*<\/Modal>/);
    expect(setup).toMatch(/\{warning && \(\s*<div className=\{css\.stack\}>/);
    expect(move).toMatch(/<BusyLine>\s*\{cancelling/);
    expect(setup).toContain('<BusyLine>{progressText(state)}</BusyLine>');
    // No bare progress paragraph or <output> is left for a running state.
    expect(move).not.toContain('aria-live');
    expect(setup).not.toMatch(/<output>\{progressText/);
  });

  test('code is inline-code and the manual steps are a numbered list', () => {
    for (const src of [move, setup]) expect(src).not.toMatch(/<code>/);
    expect(move.match(/<code className="inline-code">/g)?.length).toBe(2);
    expect(setup.match(/<code className="inline-code">/g)?.length).toBe(1);
    expect(move.match(/<code\b/g)?.length).toBe(2);
    expect(setup.match(/<code\b/g)?.length).toBe(1);
    expect(move).toContain('<ol className={css.steps}>');
    expect(move).not.toMatch(/<ol>/);
    expect(move.match(/<div className=\{css\.alertBody\}>/g)?.length).toBe(3);
    expect(move).not.toMatch(/description=\{\s*<>|\?\s*\(\s*<>/);
    expect(sheet).toMatch(/\.alertBody \{\s*display: grid;\s*gap: 8px;/);
  });

  test('the stack cannot outgrow the dialog, and a consent checkbox ticks only on its label', () => {
    expect(sheet).toMatch(/\.stack \{[^}]*grid-template-columns: minmax\(0, 1fr\);/);
    expect(sheet).toMatch(/\.line \{[^}]*overflow-wrap: anywhere;/);
    expect(sheet).toMatch(
      /\.stack > :global\(\.ant-checkbox-wrapper\),\s*\.alertBody > :global\(\.ant-checkbox-wrapper\) \{\s*justify-self: start;/
    );
  });

  test('an Alert body cannot outgrow its alert (a long plist path wraps)', () => {
    expect(sheet).toMatch(/\.alertBody \{[^}]*grid-template-columns: minmax\(0, 1fr\);/);
  });

  test('both dialog titles are the plain title span; the busy line hides once the move is finished', () => {
    expect(move).toContain(
      "<span className={css.title}>{resume ? 'Resume daemon move' : title}</span>"
    );
    expect(move).toMatch(/\{running && !finished && \(\s*<BusyLine>/);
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

  test('a Setup that waits for its Finish click after the panel was opened again blames nothing', () => {
    // Native code keeps only that it waits, not whether for macOS or for a slow start.
    const html = renderToStaticMarkup(<SetupDaemon pending />);
    expect(html).toContain('>Finish setup<');
    expect(html).toContain('The daemon was not ready yet.');
    expect(html).not.toContain('is waiting for macOS permission');
    // Allowing access may still be what is missing.
    expect(html).toContain('Privacy &amp; Security → Files and Folders');
    for (const src of [move, setup]) expect(src).toMatch(/pendingCopy\('(move|setup)', pending/);
  });

  test('a closed Move dialog is its button only', () => {
    const html = renderToStaticMarkup(<MoveDaemon mode="resume" />);
    expect(html).toContain('Resume daemon move');
    expect(html).not.toContain(css.stack);
  });
});
