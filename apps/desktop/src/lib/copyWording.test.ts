import { describe, expect, test } from 'bun:test';
import { readdirSync, readFileSync, statSync } from 'node:fs';
import { join } from 'node:path';
import { copy } from './copy';
import { buildEntries } from './palette';
import { PERMISSION_WAIT, updateCopy } from './updateCopy';

const root = join(import.meta.dir, '..');
const sources = (dir = root): string[] =>
  readdirSync(dir).flatMap((name) => {
    const path = join(dir, name);
    if (statSync(path).isDirectory()) return name === 'harness' ? [] : sources(path);
    return /\.tsx?$/.test(name) && !/\.test\./.test(name) ? [path] : [];
  });
const files = sources().map((path) => ({ path, text: readFileSync(path, 'utf8') }));
const using = (needle: string) =>
  files.filter((f) => f.text.includes(needle)).map((f) => f.path.slice(root.length + 1));

describe('copy wording', () => {
  test('"Daemon restarting…" is written once, in lib/copy.ts', () => {
    expect(copy.daemon.restarting).toBe('Daemon restarting…');
    expect(using('Daemon restarting')).toEqual(['lib/copy.ts']);
  });

  test('the macOS permission wait is one string used by update, Move and Setup', () => {
    expect(PERMISSION_WAIT.endsWith('…')).toBe(true);
    expect(updateCopy({ phase: 'waiting_permission' })).toBe(PERMISSION_WAIT);
    expect(using('Files and Folders)')).toEqual(['lib/updateCopy.ts']);
    expect(using('PERMISSION_WAIT').sort()).toEqual([
      'components/update/MoveDaemon.tsx',
      'components/update/SetupDaemon.tsx',
      'lib/updateCopy.ts',
    ]);
  });

  test('store upgrades say "schema N", never "vN"', () => {
    for (const f of files) {
      expect(f.text, f.path).not.toMatch(
        /store (from )?v\$\{|store v\{|to v\$\{(to|target|warning)/
      );
    }
  });

  test('every in-progress start phase ends with an ellipsis; the finished one does not', () => {
    const { ready, tcc, ...running } = copy.start.phase;
    for (const [phase, text] of Object.entries(running))
      expect([phase, text.endsWith('…')]).toEqual([phase, true]);
    expect(ready.endsWith('…')).toBe(false);
    expect(tcc.endsWith('.')).toBe(true);
  });

  test('"Check for updates" opens nothing further: no ellipsis in the palette or the button', () => {
    const entries = buildEntries(undefined);
    expect(entries.find((e) => e.key === 'check-updates')?.label).toBe('Check for updates');
    expect(updateCopy({ phase: 'idle' })).toBe('Check for updates');
  });

  test('the stuck-daemon message is two sentences, and Settings paths use arrows', () => {
    const stuck = copy.daemon.stuck(5);
    expect(stuck).not.toContain('—');
    expect(stuck).toContain('5 seconds. It may');
    expect(JSON.stringify(copy.start.errors)).not.toContain('System Settings, ');
  });

  test('the free-space figure names the Storage panel, the saved chip the daemon modal section', () => {
    expect(copy.statusBar.show.volume).toBe('Show storage');
    expect(copy.statusBar.show.storage).toBe('Show storage in daemon status');
  });
});
