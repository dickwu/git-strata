import { expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { phaseKind } from './update';

// The back end names the phases it sends; `phaseKind` has a key for every member of the
// `UpdateState` union. A phase that only one side knows fails here.
const rs = readFileSync(join(import.meta.dir, '../../src-tauri/src/update/state.rs'), 'utf8');

test('the update phases of the back end are the ones this window knows', () => {
  const body =
    /#\[serde\(tag = "phase", rename_all = "snake_case"\)\]\npub enum UpdateState \{([\s\S]*?)\n\}/.exec(
      rs
    )?.[1] ?? '';
  const sent = [...body.matchAll(/^ {4}([A-Z]\w*)/gm)].map((m) =>
    m[1].replace(/\B[A-Z]/g, '_$&').toLowerCase()
  );
  expect(sent).toContain('waiting_startup');
  expect(sent.sort()).toEqual(Object.keys(phaseKind).sort());
});
