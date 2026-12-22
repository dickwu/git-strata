import { describe, expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { parseStartupProgress } from './startupProgress';

// Two answers of a starting daemon. crates/strata-daemon/tests/startup.rs compares the same file
// with what the daemon sends, so a field renamed on one side only fails a test.
const tauri = join(import.meta.dir, '../../src-tauri');
const answers = JSON.parse(
  readFileSync(join(tauri, 'tests/fixtures/startup_progress.json'), 'utf8')
);

describe('startup_progress contract', () => {
  test('a stage with a count', () => {
    expect(parseStartupProgress(answers.counted)).toEqual({
      stage: 'opening_repos',
      label: 'Opening repositories',
      current: 1,
      total: 2,
      percent: 50,
      detail: 'tool',
      elapsed_ms: 65_000,
      indeterminate: false,
    });
  });

  test('a stage without a count', () => {
    expect(parseStartupProgress(answers.uncounted)).toEqual({
      stage: 'scanning_sessions',
      label: 'Scanning sessions',
      current: null,
      total: null,
      percent: null,
      detail: null,
      elapsed_ms: 65_000,
      indeterminate: true,
    });
  });

  // The Start button reads the field in Rust and passes it on.
  test('the back end of Start declares the same fields', () => {
    const rs = readFileSync(join(tauri, 'src/service/mod.rs'), 'utf8');
    const body = /pub struct StartupProgress \{([^}]*)\}/.exec(rs)?.[1] ?? '';
    const fields = [...body.matchAll(/pub (\w+):/g)].map((m) => m[1]);
    expect(fields).toEqual(Object.keys(answers.counted.detail.startup_progress));
  });
});
