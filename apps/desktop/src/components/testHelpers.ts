import { expect } from 'bun:test';
import facts from './Facts.module.css';

/**
 * The markup with each PathText piece unwrapped, so a path reads as written
 * ("/Applications/GIT STRATA.app/git-stratad") and can be matched whole.
 */
export const joined = (html: string) =>
  html
    .split(`<span class="${facts.seg}">`)
    .map((part, i) => (i === 0 ? part : part.replace('</span>', '')))
    .join('');

/**
 * The declarations of the one rule in `sheet` whose selector is exactly `selector` (comments
 * dropped, whitespace folded); the test fails when there is none or more than one.
 */
export const rule = (sheet: string, selector: string) => {
  const flat = sheet.replace(/\/\*[\s\S]*?\*\//g, '');
  const hit = [...flat.matchAll(/([^{}]+)\{([^{}]*)\}/g)].filter(
    (m) => m[1]!.replace(/\s+/g, ' ').trim() === selector
  );
  expect(hit.length, selector).toBe(1);
  return hit[0]![2]!;
};
