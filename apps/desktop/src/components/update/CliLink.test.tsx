import { expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { renderToStaticMarkup } from 'react-dom/server';
import { CliLink, hasFormulaLink } from './CliLink';

const app = [{ path: '/opt/homebrew/bin/git-strata', label: 'this app' }];
const formula = [{ path: '/opt/homebrew/bin/git-strata', label: 'Homebrew formula 0.3.3' }];

test('a Homebrew formula link offers the confirmed replacement, not a plain install', () => {
  const html = renderToStaticMarkup(<CliLink labels={formula} />);
  expect(html).toContain('Replace Homebrew command links');
  expect(html).toContain('frozen at 0.3.3');
  expect(html).not.toContain('Install command-line tool');
});

test('without a formula link the button installs the app links', () => {
  for (const labels of [undefined, [], app]) {
    const html = renderToStaticMarkup(<CliLink labels={labels} />);
    expect(html).toContain('Install command-line tool');
    expect(html).not.toContain('Replace Homebrew command links');
  }
});

test('only a formula label counts as a formula link', () => {
  expect(hasFormulaLink(formula)).toBe(true);
  expect(hasFormulaLink([{ path: '/usr/local/bin/git-strata', label: 'Homebrew formula' }])).toBe(
    true
  );
  expect(hasFormulaLink(app)).toBe(false);
  expect(hasFormulaLink([{ path: '/x/git-strata', label: 'other' }])).toBe(false);
});

test('each link is a path with its origin and its own Copy button, not a Descriptions table', () => {
  const two = [...formula, { path: '/usr/local/bin/git-stratad', label: 'other' as const }];
  const html = renderToStaticMarkup(<CliLink labels={two} />);
  expect(html).not.toContain('ant-descriptions');
  expect(html).toContain('aria-label="Copy /opt/homebrew/bin/git-strata"');
  expect(html).toContain('aria-label="Copy /usr/local/bin/git-stratad"');
  expect(html).toContain('· Homebrew formula 0.3.3');
  expect(html).toContain('· other');
  // The path is one piece of mono text (its pieces join to the exact path), then the origin.
  const text = html.replace(/<span class="[^"]*seg[^"]*">([^<]*)<\/span>/g, '$1');
  expect(text).toContain('/opt/homebrew/bin/git-strata</code> · Homebrew formula 0.3.3');
  expect(html.startsWith('<div class="setup-actions">')).toBe(true);
});

test('the Setup section is a grid of controls, not antd Space', () => {
  const src = (f: string) => readFileSync(join(import.meta.dir, '..', f), 'utf8');
  expect(src('Shell.tsx')).not.toMatch(/<Space\b/);
  expect(src('update/CliLink.tsx')).not.toMatch(/<Space\b|Descriptions/);
  const globals = readFileSync(join(import.meta.dir, '../../app/globals.css'), 'utf8');
  expect(globals).toMatch(
    /\.setup-actions \{\s*display: grid;\s*gap: 12px;\s*justify-items: start;/
  );
  expect(globals).toMatch(
    /\.setup-actions > \.ant-alert,\s*\.setup-actions > \.setup-actions \{\s*justify-self: stretch;/
  );
});
