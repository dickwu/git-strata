import { expect, test } from 'bun:test';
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
  expect(hasFormulaLink([{ path: '/usr/local/bin/git-strata', label: 'Homebrew formula' }])).toBe(true);
  expect(hasFormulaLink(app)).toBe(false);
  expect(hasFormulaLink([{ path: '/x/git-strata', label: 'other' }])).toBe(false);
});
