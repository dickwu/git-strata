import { describe, expect, test } from 'bun:test';
import { existsSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import { inputsChanged, rowsAfter, verdict, type Outcome } from './approve';
import { copy, promptText } from './copy';
import type { ApproveReply, ApproveRow, GuiError } from './types';
import applied from './fixtures/approve/applied.json';
import skipped from './fixtures/approve/skipped.json';
import failed from './fixtures/approve/failed.json';
import held from './fixtures/approve/cwd_holders.json';
import movedAnyway from './fixtures/approve/moved_anyway.json';
import unknownRow from './fixtures/approve/unknown_row.json';
import errors from './fixtures/approve/errors.json';
import appliedWithSkips from './fixtures/approve/applied_with_skips.json';

const reply = (r: unknown): Outcome => ({ kind: 'reply', reply: r as ApproveReply });
const err = (k: keyof typeof errors): Outcome => ({ kind: 'error', error: errors[k] as GuiError });
const r = copy.review.result;

describe('approve verdict: headline priority Unknown > errors > skipped > moved', () => {
  test('applied: success, moved count, conflicts per row, no way back to Approve', () => {
    const v = verdict(22, reply(applied));
    expect(v.tone).toBe('success');
    expect(v.title).toBe('Approved. Moved 2 sessions.');
    expect(v.again).toBe(false);
    expect(v.rows.map((x) => [x.session, x.state, x.conflicts])).toEqual([
      ['s-aaaaaaaa', 'moved', 2],
      ['s-bbbbbbbb', 'moved', 0],
    ]);
  });

  test('skipped: warning, proposal stays waiting, a reason per row', () => {
    const v = verdict(22, reply(skipped));
    expect(v.tone).toBe('warning');
    // s-kkkkkkkk is AlreadyThere: unchanged, not counted as a blocking skip.
    expect(v.title).toBe('Approved, but 4 sessions were skipped, so proposal 22 stays waiting.');
    expect(v.again).toBe(true);
    const by = Object.fromEntries(v.rows.map((x) => [x.session, x]));
    expect(by['s-cccccccc']).toMatchObject({
      state: 'skipped',
      detail: r.filesOpen,
      fix: r.filesFix,
      anyway: false,
    });
    expect(by['s-dddddddd'].detail).toBe('Has its own dependency edits (proposal 21)');
    expect(by['s-eeeeeeee'].detail).toBe('Has its own dependency edits');
    expect(by['s-ffffffff'].detail).toBe('Not ready yet');
    expect(by['s-kkkkkkkk']).toMatchObject({ state: 'unchanged', label: '· No move needed' });
    // Skips sort before moves; unchanged rows last.
    expect(v.rows.map((x) => x.state).slice(-2)).toEqual(['moved', 'unchanged']);
  });

  test('failed moves outrank skips and show code + detail; lock_wait names its holder', () => {
    const v = verdict(22, reply(failed));
    expect(v.tone).toBe('error');
    expect(v.title).toBe('4 sessions failed to move, so proposal 22 stays waiting.');
    const by = Object.fromEntries(v.rows.map((x) => [x.session, x]));
    expect(by['s-gggggggg'].state).toBe('failed');
    expect(by['s-gggggggg'].label).toBe('✕ Failed');
    expect(by['s-gggggggg']).toMatchObject({ detail: r.filesOpen, anyway: false });
    expect(by['s-hhhhhhhh'].detail).toBe(
      'Busy: Another change (publish, s-hhhhhhhh) was holding session s-hhhhhhhh. Nothing moved. Try again; it asks for confirmation again.'
    );
    expect(by['s-iiiiiiii'].detail).toBe('Corrupt: workspace manifest unreadable');
    // A SkipReason::Error is a failure with its own code.
    expect(by['s-llllllll']).toMatchObject({
      state: 'failed',
      detail: 'Corrupt: deps set 12 is missing its manifest',
    });
  });

  test('Applied with benign skips, a parked BaseAhead and a fork too, needs no reapproval', () => {
    const v = verdict(22, reply(appliedWithSkips));
    expect(v.tone).toBe('success');
    expect(v.title).toBe('Approved. Moved 2 sessions.');
    expect(v.notes).toEqual(['4 sessions needed no move.']);
    expect(v.again).toBe(false);
    expect(v.rows.filter((x) => x.state === 'unchanged').map((x) => x.session)).toEqual([
      's-mmmmmmmm',
      's-nnnnnnnn',
      's-oooooooo',
      's-pppppppp',
    ]);
    expect(v.rows.find((x) => x.session === 's-oooooooo')).toMatchObject({
      state: 'unchanged',
      detail: 'Kept in place to preserve base commits outside the dependency target',
    });
    expect(v.rows.find((x) => x.session === 's-pppppppp')).toMatchObject({
      state: 'unchanged',
      detail: 'A fork keeps the base it was made on',
    });
  });

  test('an Unknown row outranks everything and hides Approve again', () => {
    const v = verdict(22, reply(unknownRow));
    expect(v.tone).toBe('unknown');
    expect(v.title).toBe('Result unknown for s-jjjjjjjj: the move may have happened.');
    expect(v.again).toBe(false);
    expect(v.rows[0]).toMatchObject({
      session: 's-jjjjjjjj',
      state: 'unknown',
      label: '? Unknown',
    });
    expect(v.rows[0].detail).toContain('move interrupted');
  });

  test('a lost reply, socket_closed and Stop waiting are all "Result unknown", no retry', () => {
    for (const o of [err('socket_closed'), { kind: 'detached' } as Outcome]) {
      const v = verdict(22, o);
      expect(v.tone).toBe('unknown');
      expect(v.title).toBe('Result unknown.');
      expect(v.again).toBe(false);
    }
    expect(verdict(22, { kind: 'detached' }).notes[0]).toBe(r.detachedNote);
    // Any Unknown code, whatever its reason.
    const bare = verdict(22, {
      kind: 'error',
      error: { code: 'Unknown', message: 'x', detail: null },
    });
    expect(bare.tone).toBe('unknown');
  });
});

/** One session's row of `outcome`. */
const rowOf = (session: string, outcome: Outcome) =>
  verdict(22, outcome).rows.find((x) => x.session === session)!;

/** A reply with one failed move, whose error had `detail`. */
const failure = (code: string, detail: unknown) =>
  rowOf(
    's-aaaaaaaa',
    reply({ ...failed, results: [{ session: 's-aaaaaaaa', kind: 'skipped', code, detail }] })
  );

describe('a session that could not move (gui.md "Sessions that could not move")', () => {
  test('programs that stand in the workspace: why, the fix of the daemon, and who they are', () => {
    const row = rowOf('s-qqqqqqqq', reply(held));
    expect(row).toMatchObject({
      state: 'failed',
      label: '✕ Failed',
      detail: 'Programs have their current folder in this workspace, so it was not moved.',
      fix: 'exit those shells or cd out, or pass --allow-cwd-holders',
      anyway: true,
    });
    const node = {
      command: 'node',
      holds: [{ pid: 4310, kind: 'current folder', path: 'apps/web' }],
    };
    expect(row.inUse).toEqual({
      programs: [
        {
          command: 'zsh',
          holds: [
            { pid: 655, kind: 'current folder', path: 'apps/web' },
            { pid: 812, kind: 'current folder', path: '.' },
          ],
        },
        node,
      ],
      more: 0,
    });
    expect(row.raw).toBeUndefined();
  });

  test('open dependency files: the same, but nothing gets past them', () => {
    const planned = rowOf('s-cccccccc', reply(skipped));
    expect(planned.inUse!.programs[0]).toEqual({
      command: 'node',
      holds: [{ pid: 4242, kind: 'open file', path: 'node_modules/.bin/vite' }],
    });
    const late = rowOf('s-gggggggg', reply(failed));
    expect(late).toMatchObject({ state: 'failed', fix: r.filesFix, anyway: false });
    expect(late.inUse!.programs[0].holds).toEqual([
      { pid: 9, kind: 'loaded file', path: 'node_modules/esbuild/bin/esbuild' },
    ]);
  });

  test('a failure without words of its own: code and reason, its fix, and the rest apart', () => {
    const detail = { reason: 'shadow_missing', path: '/v/shadow', fix: 'run doctor' };
    expect(failure('Corrupt', detail)).toMatchObject({
      detail: 'Corrupt: shadow missing',
      fix: 'run doctor',
      raw: JSON.stringify(detail, null, 2),
    });
    // The sentence and the fix tell all of these.
    expect(failure('HeadMoved', { reason: 'main_moved', fix: 'fetch' }).raw).toBeNull();
    expect(failure('Corrupt', { message: 'it is broken' }).raw).toBeNull();
    expect(failure('Corrupt', null)).toMatchObject({ detail: 'Corrupt' });
    expect(failure('Corrupt', {})).toMatchObject({ detail: 'Corrupt', raw: null });
  });

  test("a failed move's error in words comes before its reason", () => {
    const detail = { reason: 'shadow_missing', message: 'older', path: '/v/shadow' };
    const row = { session: 's-aaaaaaaa', kind: 'skipped', code: 'Corrupt', detail } as const;
    const said = (message?: string) =>
      rowOf(row.session, reply({ results: [{ ...row, message }] })).detail;
    expect(said('the shadow repository is gone')).toBe('Corrupt: the shadow repository is gone');
    expect(said()).toBe('Corrupt: older');
    const bare = { ...row, message: 'no answer from git', detail: null };
    expect(rowOf(row.session, reply({ results: [bare] })).detail).toBe(
      'Corrupt: no answer from git'
    );
    // A lost row keeps its words too, before what to do about it.
    const lost = { ...row, code: 'Unknown', message: 'the move broke off', detail: null };
    expect(rowOf(row.session, reply({ results: [lost] })).detail).toBe(
      `the move broke off. ${r.checkStatus}`
    );
  });

  test('no sentence of any row is JSON', () => {
    for (const o of [applied, skipped, failed, unknownRow, appliedWithSkips, held, movedAnyway])
      for (const row of verdict(22, reply(o)).rows)
        expect([row.session, /[{}[\]]/.test(`${row.detail} ${row.fix}`)]).toEqual([
          row.session,
          false,
        ]);
  });

  test('a session that left programs behind says which', () => {
    const row = rowOf('s-qqqqqqqq', reply(movedAnyway));
    expect(row).toMatchObject({ state: 'moved', label: '✓ Moved', detail: r.leftBehind });
    expect(row.inUse!.programs).toEqual([
      { command: 'node', holds: [{ pid: 4310, kind: 'open file', path: 'apps/web/dev.log' }] },
      { command: 'zsh', holds: [{ pid: 812, kind: 'current folder', path: '.' }] },
    ]);
    expect(row.anyway).toBeUndefined();
    expect(rowOf('s-aaaaaaaa', reply(applied))).toMatchObject({ detail: null, inUse: null });
  });
});

describe('Move anyway answers for one session', () => {
  const session = 's-qqqqqqqq';
  const known = rowsAfter(reply(held));
  const only = { session, known };
  const states = (o: Outcome) => verdict(22, o).rows.map((x) => [x.session, x.state]);

  test('it moved: its row alone changes, and the daemon closes the proposal by itself', () => {
    const v = verdict(22, { ...reply(movedAnyway), only });
    expect(v).toMatchObject({ tone: 'success', title: 'Moved s-qqqqqqqq.', again: true });
    expect(v.notes).toEqual([
      'The daemon closes proposal 22 by itself once no session is left to move.',
    ]);
    expect(v.rows.map((x) => [x.session, x.state])).toEqual([
      ['s-aaaaaaaa', 'moved'],
      ['s-qqqqqqqq', 'moved'],
    ]);
  });

  test('others that did not move are counted, and keep their rows and their way past', () => {
    const more = [...known, { ...known[1], session: 's-rrrrrrrr' }];
    const v = verdict(22, { ...reply(movedAnyway), only: { session, known: more } });
    expect(v.notes).toEqual(['1 session has not moved yet, so proposal 22 stays waiting.']);
    expect(v.rows.find((x) => x.session === 's-rrrrrrrr')).toMatchObject({ anyway: true });
  });

  test('it did not: the new reason takes the place of the old one', () => {
    const files = { ...failed.results[1], session } as ApproveRow;
    const v = verdict(22, { ...reply({ ...failed, results: [files] }), only });
    expect(v).toMatchObject({ tone: 'error', title: 's-qqqqqqqq did not move.', again: true });
    expect(v.notes).toEqual(['1 session has not moved yet, so proposal 22 stays waiting.']);
    expect(v.rows[0]).toMatchObject({ session, detail: r.filesOpen, anyway: false });
  });

  test('a proposal that was closed meanwhile says so and offers nothing more', () => {
    const done = {
      ...movedAnyway,
      proposal: { ...movedAnyway.proposal, state: { kind: 'Applied' } },
    };
    expect(verdict(22, { ...reply(done), only })).toMatchObject({
      notes: ['Proposal 22 is now Applied.'],
      again: false,
    });
  });

  test('a prompt that was cancelled leaves every row as it was', () => {
    const v = verdict(22, { ...err('cancelled'), only });
    expect(v).toMatchObject({ title: 's-qqqqqqqq did not move.', again: true });
    expect(v.notes).toEqual(['Not approved.', 'The prompt was cancelled. Nothing moved.']);
    expect(v.rows).toEqual(verdict(22, reply(held)).rows);
  });

  test('a refusal before the move names that session and keeps the reason', () => {
    const waiting = verdict(22, { ...err('lock_wait'), only });
    expect(waiting).toMatchObject({
      title: 's-qqqqqqqq did not move.',
      again: true,
      rows: verdict(22, reply(held)).rows,
    });
    const v = verdict(22, { ...err('superseded'), only });
    expect(v).toMatchObject({
      title: 's-qqqqqqqq did not move.',
      notes: ['Proposal 22 was replaced by proposal 28. Nothing moved.'],
      replacement: 28,
      again: false,
    });
    // Once the daemon has closed the proposal, the session may have moved without this.
    expect(verdict(22, { ...err('already_applied'), only })).toMatchObject({
      title: 'Already approved.',
      notes: [],
    });
  });

  test('a proposal read can fail after the move, even if the read itself wrote nothing', () => {
    for (const error of [
      {
        code: 'Busy',
        message: 'store busy',
        detail: { lock: 'sqlite', op: 'read', outcome: 'not_written' },
      },
      { code: 'Corrupt', message: 'unreadable proposal', detail: { reason: 'bad_row' } },
      { code: 'NoSuchProposal', message: 'no proposal 22', detail: { proposal: 22 } },
    ]) {
      const outcome: Outcome = { kind: 'error', error, only };
      const v = verdict(22, outcome);
      expect(v).toMatchObject({ tone: 'unknown', title: r.unknownRows([session]), again: false });
      expect(v.notes.join(' ')).toContain(error.message);
      expect(v.notes).toContain(r.unknownNote);
      expect(v.notes.join(' ')).not.toMatch(/did not move|nothing moved/i);
      expect(states(outcome)).toEqual([
        [session, 'unknown'],
        ['s-aaaaaaaa', 'moved'],
      ]);
      expect(v.rows[0].anyway).toBeUndefined();
      expect(rowsAfter(outcome).find((row) => row.session === session)).toMatchObject({
        kind: 'skipped',
        code: 'Unknown',
      });
    }
  });

  test('a lost answer and Stop waiting make that one session unknown, with no way back', () => {
    for (const o of [err('socket_closed'), { kind: 'detached' } as Outcome]) {
      const v = verdict(22, { ...o, only });
      expect(v).toMatchObject({ tone: 'unknown', title: 'Result unknown.', again: false });
      expect(v.rows[0]).toMatchObject({ session, state: 'unknown', detail: r.checkStatus });
      expect(states({ ...o, only })).toEqual([
        [session, 'unknown'],
        ['s-aaaaaaaa', 'moved'],
      ]);
    }
  });

  test('without rows from before, its answer stands alone', () => {
    const alone = { session, known: [] };
    expect(states({ ...reply(movedAnyway), only: alone })).toEqual([[session, 'moved']]);
  });

  test('an answer for all sessions replaces every row', () => {
    expect(states(reply(applied))).toEqual([
      ['s-aaaaaaaa', 'moved'],
      ['s-bbbbbbbb', 'moved'],
    ]);
    expect(states(err('cancelled'))).toEqual([]);
    expect(states({ kind: 'detached' })).toEqual([]);
  });
});

describe('approve verdict: whole-call errors (nothing moved)', () => {
  const cases: Array<[keyof typeof errors, Partial<ReturnType<typeof verdict>>]> = [
    [
      'cancelled',
      { tone: 'neutral', title: 'Not approved.', notes: [r.notConfirmed.cancelled], again: true },
    ],
    [
      'timeout',
      { tone: 'neutral', title: 'Not approved.', notes: [r.notConfirmed.timeout], again: true },
    ],
    ['prompt_in_progress', { tone: 'warning', notes: [r.promptOpen], again: true }],
    [
      'superseded',
      {
        title: 'Proposal 22 was replaced by proposal 28. Nothing moved.',
        replacement: 28,
        again: false,
      },
    ],
    ['superseded_no_replacement', { replacement: 27, again: false }],
    ['already_applied', { title: 'Already approved.', again: false }],
    ['head_moved', { title: r.headMoved, again: false }],
    [
      'lock_wait',
      {
        title:
          'Another change (deps_approve) was holding repo admin. Nothing moved. Try again; it asks for confirmation again.',
        again: true,
      },
    ],
    ['lock_wait_no_holder', { title: r.lockWait('holder unknown', 'repo admin') }],
    ['shutting_down', { title: r.shuttingDown, again: true }],
    ['build_lock_busy', { title: r.buildLock, again: true }],
    ['daemon_down', { title: r.daemonDown }],
    ['in_flight', { title: r.inFlight, again: false }],
    [
      'unsupported',
      { title: "This Mac can't show the confirmation prompt (no_gui_session).", again: false },
    ],
    ['other', { tone: 'error', title: 'something odd (Corrupt, weird)' }],
  ];
  for (const [k, want] of cases)
    test(k, () => {
      expect(verdict(22, err(k))).toMatchObject(want);
    });
});

describe('review copy', () => {
  test('the prompt text matches the core reason (strata-confirm reason.rs)', () => {
    expect(promptText(22)).toBe('approve dependency proposal 22');
    expect(copy.review.prompt(22)).toContain('“approve dependency proposal 22”');
    const core = join(import.meta.dir, '../../../../crates/strata-confirm/src/reason.rs');
    expect(existsSync(core)).toBe(true);
    expect(readFileSync(core, 'utf8')).toContain('"approve dependency proposal {}"');
  });
  test('the scope note states the G2 waiver (D2=b): whole proposal, as the daemon sees it', () => {
    const s = copy.review.scope(22, 'admin');
    expect(s).toContain('every session on admin');
    expect(s).toContain('as the daemon sees it then');
  });
  test('terminal commands', () => {
    expect(copy.review.command(22)).toBe('git-strata deps approve 22');
    expect(copy.review.anyway.command(22, 's-aaaaaaaa')).toBe(
      'git-strata deps approve 22 --sessions s-aaaaaaaa --allow-cwd-holders'
    );
    const args = join(import.meta.dir, '../../../../crates/git-strata/src/args.rs');
    const source = readFileSync(args, 'utf8');
    expect(source).toContain('pub allow_cwd_holders: bool');
    expect(source).toMatch(/Only these sessions, comma separated[^}]*sessions: Vec<String>/);
  });
  test('inputs changed', () => {
    expect(inputsChanged({ from_inputs: 'a', to_inputs: 'b' })).toBe(true);
    expect(inputsChanged({ from_inputs: 'a', to_inputs: 'a' })).toBe(false);
    expect(inputsChanged({})).toBeNull();
  });
  test('no "we" in review copy', () => {
    const all =
      JSON.stringify(copy.review) +
      [copy.review.result, copy.review.inUse, copy.review.anyway]
        .flatMap((group) => Object.values(group))
        .filter((f) => typeof f === 'function')
        .map((f) => String(f))
        .join(' ');
    expect(/\bwe\b/i.test(all)).toBe(false);
  });
});
