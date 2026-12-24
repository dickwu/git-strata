import { describe, expect, test } from 'bun:test';
import { inUse, inUseSummary, isLong } from './inUse';

const root = '/v/sessions/s-aaaaaaaa/web';
const at = (pid: number, command: string, path: string, hold = 'Cwd') => ({
  pid,
  command,
  path,
  hold,
});
const read = (list: unknown[], count?: unknown) => inUse(list, 's-aaaaaaaa', count)!;

describe('the programs in a workspace', () => {
  test('grouped by command, the one with the most processes first, then by name', () => {
    const v = read([
      at(3, 'node', `${root}/b`),
      at(9, 'vim', root),
      at(2, 'zsh', root),
      at(1, 'zsh', `${root}/a`),
      at(4, 'bash', root),
    ]);
    expect(v.programs.map((p) => [p.command, p.holds.map((h) => h.pid)])).toEqual([
      ['zsh', [1, 2]],
      ['bash', [4]],
      ['node', [3]],
      ['vim', [9]],
    ]);
    expect(inUseSummary(v)).toBe('5 processes: zsh (2), bash, node, vim');
  });

  test('paths are from the top of the workspace, or of the folder that a move replaced', () => {
    const paths = [
      root,
      `${root}/`,
      `${root}/src/lib`,
      '/v/sessions/s-aaaaaaaa/.strata-tmp-move-web-3/dev.log',
      // Already from the top, as holders_json has them.
      '',
      'node_modules/x.node',
      // In no workspace of this session: whole.
      '/v/sessions/s-bbbbbbbb/web/src',
    ].map((path) => read([at(1, 'zsh', path)]).programs[0].holds[0].path);
    expect(paths).toEqual([
      '.',
      '.',
      'src/lib',
      'dev.log',
      '.',
      'node_modules/x.node',
      '/v/sessions/s-bbbbbbbb/web/src',
    ]);
  });

  test('how a path is held is said in words, in both of the forms the daemon uses', () => {
    const kinds = ['Cwd', 'cwd', 'Fd', 'fd', 'Mapped', 'map', 'Lock'].map(
      (hold, i) => read([at(i, 'node', `${root}/f`, hold)]).programs[0].holds[0].kind
    );
    expect(kinds).toEqual([
      'current folder',
      'current folder',
      'open file',
      'open file',
      'loaded file',
      'loaded file',
      'Lock',
    ]);
  });

  test('one hold that is named twice is one, and one process with several is one process', () => {
    const v = read([
      at(1, 'node', root),
      at(1, 'node', root),
      at(1, 'node', `${root}/dev.log`, 'Fd'),
    ]);
    expect(v.programs[0].holds.map((h) => [h.kind, h.path])).toEqual([
      ['current folder', '.'],
      ['open file', 'dev.log'],
    ]);
    expect(inUseSummary(v)).toBe('1 process: node');
  });

  test('a list that the daemon cut says how many are missing', () => {
    expect(read([at(1, 'node', root)], 21).more).toBe(20);
    expect(read([at(1, 'node', root)], 1).more).toBe(0);
    expect(read([at(1, 'node', root)]).more).toBe(0);
  });

  test('up to five holds are shown at once; more start closed', () => {
    const some = (n: number) =>
      read(Array.from({ length: n }, (_, i) => at(i, 'zsh', `${root}/${i}`)));
    expect(isLong(some(5))).toBe(false);
    expect(isLong(some(6))).toBe(true);
  });

  test('nobody named is no list, and a broken entry does not take the others with it', () => {
    expect(inUse([], 's-aaaaaaaa')).toBeNull();
    expect(inUse(undefined, 's-aaaaaaaa')).toBeNull();
    const v = read([null, { command: 'node' }, at(1, 'zsh', root)]);
    expect(v.programs.map((p) => p.command).sort()).toEqual(['?', 'node', 'zsh']);
    expect(v.programs.find((p) => p.command === 'node')!.holds[0]).toMatchObject({ pid: null });
  });
});
