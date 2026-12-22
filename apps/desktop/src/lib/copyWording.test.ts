import { describe, expect, test } from 'bun:test';
import { readdirSync, readFileSync, statSync } from 'node:fs';
import { join } from 'node:path';
import { copy } from './copy';
import { buildEntries } from './palette';
import { PERMISSION_WAIT, startupWait, updateCopy } from './updateCopy';

const root = join(import.meta.dir, '..');
const sources = (dir = root): string[] =>
  readdirSync(dir).flatMap((name) => {
    const path = join(dir, name);
    if (statSync(path).isDirectory()) return name === 'harness' ? [] : sources(path);
    return /\.tsx?$/.test(name) && !/\.test\./.test(name) ? [path] : [];
  });
const files = sources().map((path) => ({ path, text: readFileSync(path, 'utf8') }));
const read = (rel: string) => readFileSync(join(root, rel), 'utf8');
const tauri = (rel: string) => readFileSync(join(root, '../src-tauri/src', rel), 'utf8');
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
    for (const f of ['MoveDaemon', 'SetupDaemon'])
      expect(read(`components/update/${f}.tsx`)).toMatch(
        /case 'waiting_permission':\s*return PERMISSION_WAIT;/
      );
  });

  test('a starting daemon is one line used by update, Move and Setup', () => {
    for (const stage of [undefined, 'Opening store']) {
      expect(startupWait(stage).endsWith('…')).toBe(true);
      expect(updateCopy({ phase: 'waiting_startup', stage })).toBe(startupWait(stage));
    }
    for (const f of ['MoveDaemon', 'SetupDaemon'])
      expect(read(`components/update/${f}.tsx`)).toMatch(
        /case 'waiting_startup':\s*return startupWait\(state\.stage\);/
      );
  });

  test('store upgrades say "schema N", never "vN"', () => {
    for (const f of files) {
      expect(f.text, f.path).not.toMatch(/\b(store|schema)\b[^\n]*\bv\$?\{/);
    }
  });

  test('the Rust side words a store schema as "schema N" too (the Setup downgrade refusal)', () => {
    expect(tauri('update/setup.rs')).not.toMatch(/store version[^\n]*\bv\{/);
    expect(tauri('update/setup.rs')).toContain("newer than this app's schema {target}");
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
    for (const f of files) expect(f.text, f.path).not.toMatch(/System Settings(,| >)/);
  });

  test('the menu bar says what the app says: no ellipsis on Check for updates, the same restart label', () => {
    expect(tauri('tray.rs')).toContain('"Check for updates",');
    expect(tauri('tray_model.rs')).toContain('"Daemon restarting…"');
  });

  test('the free-space figure names the Storage panel, the saved chip the daemon modal section', () => {
    expect(copy.statusBar.show.volume).toBe('Show storage');
    expect(copy.statusBar.show.storage).toBe('Show storage in daemon status');
  });
});
