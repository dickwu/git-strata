import { describe, expect, test } from 'bun:test';
import {
  canShowRuns,
  clock,
  runGap,
  runLabel,
  runLines,
  runOutcome,
  runParts,
  runsAreGone,
  runsInterval,
  runsOf,
  runState,
  runToShow,
  stateText,
  took,
  type Shown,
} from './runs';
import type { DaemonStatus, Run, RunEntry, RunError, RunSection } from './types';

const section = (id: number, more: Partial<RunSection> & { kind: RunSection['kind'] }) =>
  ({
    id,
    origin: 'request',
    repo: 'tool',
    session: 's-aaaaaaaa',
    started: '2026-12-24T18:00:00Z',
    elapsed_ms: 1000,
    step_elapsed_ms: 1000,
    ended: true,
    ...more,
  }) as RunSection;

/** A publish with a check, whose session then follows main; that part goes on. */
const publish = (more: Partial<Run> = {}): Run => ({
  id: 10,
  method: 'publish',
  origin: 'request',
  session: 's-aaaaaaaa',
  repo: 'tool',
  started: '2026-12-24T18:00:00Z',
  elapsed_ms: 9500,
  state: 'running',
  error: null,
  sections: [
    section(1, { kind: 'publish', step: null, elapsed_ms: 7100 }),
    section(2, { kind: 'move', cause: 'publish', phase: 'swap', elapsed_ms: 1800, ended: false }),
  ],
  entries: [
    { ms: 20, section: null, kind: 'stage', name: 'lock_wait', about: null, took_ms: 80 },
    { ms: 100, section: 1, kind: 'begin' },
    { ms: 500, section: 1, kind: 'stage', name: 'check', about: 'bun test', took_ms: 5300 },
    { ms: 6000, section: 1, kind: 'stage', name: 'git_op', about: 'push', took_ms: 1050 },
    { ms: 7200, section: 1, kind: 'end' },
    { ms: 7700, section: 2, kind: 'begin' },
    { ms: 7705, section: 2, kind: 'step', name: 'checkpoint' },
    { ms: 7800, section: 2, kind: 'stage', name: 'scan', about: null, took_ms: null },
    { ms: 8300, section: 2, kind: 'step', name: 'swap' },
  ],
  dropped: 0,
  ...more,
});

const own = () => null;
const byId = (id: string) => id;
/** Each line in the order it is read. */
const read = (run: Run, part: number | null, names: (id: string) => string | null = own) =>
  runLines(run, part, names).map((l) =>
    [l.at, l.part && `[${l.part}]`, l.text, l.code, l.took, l.going && '…']
      .filter(Boolean)
      .join(' ')
  );

describe('the lines of a run', () => {
  test('the whole run says which part each line is of', () => {
    expect(read(publish(), null)).toEqual([
      '0:00.0 Wait for a lock 80 ms',
      '0:00.1 [Publish · tool] Started',
      '0:00.5 [Publish · tool] Check bun test 5.3 s',
      '0:06.0 [Publish · tool] git push 1.1 s',
      '0:07.2 [Publish · tool] Ended 7.1 s',
      '0:07.7 [Move · tool] Started',
      '0:07.7 [Move · tool] Take a checkpoint 0.6 s',
      '0:07.8 [Move · tool] Scan the workspace 1.7 s …',
      '0:08.3 [Move · tool] Swap the trees 1.2 s …',
    ]);
  });

  test('a part has its own lines only', () => {
    expect(read(publish(), 1)).toEqual([
      '0:00.1 Started',
      '0:00.5 Check bun test 5.3 s',
      '0:06.0 git push 1.1 s',
      '0:07.2 Ended 7.1 s',
    ]);
  });

  test('a step ends with the next one of its own part, not with one beside it', () => {
    const entries: RunEntry[] = [
      { ms: 0, section: 1, kind: 'step', name: 'head' },
      { ms: 1000, section: 2, kind: 'step', name: 'checkpoint' },
      { ms: 3000, section: 1, kind: 'step', name: 'base' },
      { ms: 4000, section: 1, kind: 'end' },
    ];
    const lines = runLines(publish({ entries }), null, own);
    expect(lines.map((l) => [l.took, l.going])).toEqual([
      ['3.0 s', false],
      ['8.5 s', true],
      ['1.0 s', false],
      ['7.1 s', false],
    ]);
  });

  test('nothing goes on in a run that is over', () => {
    const lines = runLines(publish({ state: 'failed' }), null, own);
    expect(lines.some((l) => l.going)).toBe(false);
    expect(lines[lines.length - 1]).toMatchObject({ text: 'Swap the trees', took: null });
  });

  test('a name or a kind of line that only a newer daemon has is shown as it is', () => {
    const entries = [
      { ms: 0, section: 9, kind: 'step', name: 'new_step' },
      { ms: 0, section: null, kind: 'stage', name: 'new_stage', about: 'this', took_ms: 300 },
      { ms: 200, section: 1, kind: 'new_kind', what: 'that' },
    ] as unknown as RunEntry[];
    expect(read(publish({ entries }), null)).toEqual([
      '0:00.0 New step 9.5 s …',
      '0:00.0 New stage this 0.3 s',
      '0:00.2 [Publish · tool] New kind',
    ]);
  });

  test('a line keeps its key when older ones are let go', () => {
    const run = publish();
    const keys = (r: Run, part: number | null = null) => runLines(r, part, own).map((l) => l.key);
    const later = publish({ entries: run.entries.slice(3), dropped: 3 });
    expect(keys(run)).toEqual([0, 1, 2, 3, 4, 5, 6, 7, 8]);
    expect(keys(later)).toEqual([3, 4, 5, 6, 7, 8]);
    expect(keys(run, 2)).toEqual([5, 6, 7, 8]);
    expect(keys(later, 2)).toEqual([5, 6, 7, 8]);
  });

  test('what is no longer kept is said where it is missing', () => {
    const run = publish();
    expect([null, 1, 2].map((part) => runGap(run, part))).toEqual([null, null, null]);
    const without = (n: number) => publish({ entries: run.entries.slice(n), dropped: n });
    expect([null, 1, 2].map((part) => runGap(without(1), part))).toEqual([
      'The oldest line is no longer kept.',
      null,
      null,
    ]);
    expect([null, 1, 2].map((part) => runGap(without(3), part))).toEqual([
      'The 3 oldest lines are no longer kept.',
      'The first lines of this part are no longer kept.',
      null,
    ]);
    expect(runGap(without(5), 1)).toBe('The lines of this part are no longer kept.');
  });
});

describe('the names of runs and parts', () => {
  const plan = (repos: string[]): Run =>
    publish({
      method: 'publish_execute',
      session: null,
      repo: null,
      sections: repos.flatMap((repo, i) => [
        section(i * 2, { kind: 'publish', step: 'verify', repo }),
        section(i * 2 + 1, { kind: 'publish', step: null, repo }),
      ]),
    });

  test('a run takes what its request did not say from its parts', () => {
    expect(runLabel(publish(), own)).toBe('Publish · tool');
    expect(runLabel(publish(), byId)).toBe('Publish · s-aaaaaaaa · tool');
    expect(runLabel(plan(['tool', 'web']), own)).toBe('Run publish plan · tool, web');
    expect(runLabel(plan(['tool', 'web', 'docs']), own)).toBe('Run publish plan · 3 repos');
  });

  test('a pass over several sessions counts them', () => {
    const sections = ['s-a', 's-b', 's-c'].map((session, i) =>
      section(i, { kind: 'move', cause: 'catch_up', phase: null, session })
    );
    const pass = publish({ method: 'catch_up', session: null, repo: null, sections });
    expect(runLabel(pass, byId)).toBe('Auto-rebase · 3 sessions · tool');
    expect(runsOf('s-b', [pass, publish()])).toEqual([pass]);
    expect(runsOf('s-aaaaaaaa', [pass, publish()]).map((r) => r.id)).toEqual([10]);
  });

  test('in the detail of one of them, that one counts too', () => {
    const inDetailOf = (own: string) => (id: string) => (id === own ? null : id);
    const pass = (...sessions: string[]) =>
      publish({
        method: 'catch_up',
        session: null,
        sections: sessions.map((session, i) =>
          section(i, { kind: 'move', cause: 'catch_up', phase: null, session })
        ),
      });
    const label = (run: Run) => runLabel(run, inDetailOf('s-a'));
    expect(label(pass('s-a'))).toBe('Auto-rebase · tool');
    expect(label(pass('s-a', 's-a'))).toBe('Auto-rebase · tool');
    expect(label(pass('s-a', 's-b'))).toBe('Auto-rebase · 2 sessions · tool');
    expect(label(pass('s-a', 's-b', 's-c'))).toBe('Auto-rebase · 3 sessions · tool');
    expect(label(pass('s-b', 's-c'))).toBe('Auto-rebase · s-b, s-c · tool');
  });

  test('a publish of several sessions is for each of them', () => {
    const several = { kind: 'publish', step: null, session: null } as const;
    const run = publish({
      session: null,
      sections: [section(1, { ...several, session_ids: ['s-a', 's-b'] })],
    });
    expect(['s-a', 's-b', 's-c'].map((id) => runsOf(id, [run]).length)).toEqual([1, 1, 0]);
    expect(runLabel(run, byId)).toBe('Publish · s-a, s-b · tool');
    expect(runParts(run, byId).map((p) => p.label)).toEqual(['Publish · s-a, s-b · tool']);
    // A daemon before 0.3.19 does not say which.
    const old = publish({ session: null, sections: [section(1, several)] });
    expect(runLabel(old, byId)).toBe('Publish · tool');
  });

  test('the same work once more has a number, in the tabs and before the lines', () => {
    const build = (id: number, repo = 'tool') =>
      section(id, { kind: 'base_build', session: null, repo });
    const run = publish({
      sections: [build(1), build(2, 'web'), build(3), build(4)],
      entries: [1, 2, 3, 4].map((id) => ({ ms: id, section: id, kind: 'begin' })),
    });
    const labels = [
      'Build base · tool',
      'Build base · web',
      'Build base · tool (2)',
      'Build base · tool (3)',
    ];
    expect(runParts(run, own).map((p) => p.label)).toEqual(labels);
    expect(runLines(run, null, own).map((l) => l.part)).toEqual(labels);
  });

  test('checking a plan is not called a publish', () => {
    const labels = runParts(plan(['tool']), own).map((p) => p.label);
    expect(labels).toEqual(['Check plan · tool', 'Publish · tool']);
  });

  test('a new session names its repos, a rollout how far it got', () => {
    const sections = [
      section(1, { kind: 'session_create', repo: null, repos: ['tool', 'web'], step: 'git' }),
      section(2, { kind: 'deps_rollout', session: null, sessions: 12, done: 3 }),
      // The one it moves now has a move of its own.
      section(3, { kind: 'deps_rollout', session: 's-bbbbbbbb', sessions: 2, done: 1 }),
    ];
    const run = publish({ method: 'new', session: null, repo: null, sections });
    expect(runParts(run, byId).map((p) => p.label)).toEqual([
      'Create session · s-aaaaaaaa · tool, web',
      'Roll out dependencies · tool · 3/12 sessions',
      'Roll out dependencies · tool · 1/2 sessions',
    ]);
    expect(runLabel(run, own)).toBe('Create session · tool, web');
  });

  test('the repo that a new session was asked for comes first, its siblings are in the part', () => {
    const repos = ['tool', 'web', 'docs', 'infra'];
    const sections = [section(1, { kind: 'session_create', repo: null, repos, step: 'git' })];
    const run = publish({ method: 'new', session: null, repo: 'tool', sections });
    expect(runLabel(run, own)).toBe('Create session · tool');
    expect(runParts(run, own).map((p) => p.label)).toEqual(['Create session · 4 repos']);
  });
});

describe('how a run ended', () => {
  const failed = (code: string, message: string, more: Partial<RunError> = {}) =>
    publish({
      state: 'failed',
      error: { code, reason: null, message, session: null, repo: null, ...more },
    });

  test('an unknown outcome is not called a failure', () => {
    for (const reason of [null, 'timeout', 'handler_panicked']) {
      const run = failed('Unknown', 'the push timed out', { reason });
      expect(runState(run)).toBe('unknown');
      expect(runOutcome(run, own)).toEqual({
        title: 'Ended after 9.5 s with an unknown outcome',
        message: 'the push timed out',
      });
    }
  });

  test('an install that failed for certain is, although its code is the same', () => {
    for (const reason of ['install_failed', 'inputs_modified', 'staging_failed'])
      expect(runState(failed('Unknown', 'exit code 1', { reason }))).toBe('failed');
    // Which a time-out is only where nothing was pushed.
    const install = { ...failed('Unknown', 'x', { reason: 'timeout' }), method: 'deps_install' };
    expect(runState(install)).toBe('failed');
  });

  test('done, failed, failed without an answer, and still going', () => {
    expect(runOutcome(publish({ state: 'done' }), own)).toEqual({
      title: 'Done after 9.5 s',
      message: null,
    });
    expect(runOutcome(failed('CheckFailed', 'bun test failed'), own)).toEqual({
      title: 'Failed after 9.5 s',
      message: 'bun test failed',
    });
    expect(runOutcome(publish({ state: 'failed' }), own)?.message).toBe(
      'The daemon log has the reason.'
    );
    expect(runOutcome(publish(), own)).toBeNull();
  });

  test('a pass says which session or repo it failed for', () => {
    const at = (session: string | null) =>
      runOutcome(failed('Conflict', 'it stays', { session, repo: 'tool' }), (id) =>
        id === 's-aaaaaaaa' ? null : `T of ${id}`
      )?.message;
    expect(at('s-bbbbbbbb')).toBe('T of s-bbbbbbbb · tool: it stays');
    // In the detail of that session, and for a repo as a whole.
    expect([at('s-aaaaaaaa'), at(null)]).toEqual(['tool: it stays', 'tool: it stays']);
  });

  test('a state that only a newer daemon has is shown as it is', () => {
    const run = { ...failed('Busy', 'another one came first'), state: 'put_off' as Run['state'] };
    expect(stateText(runState(run))).toBe('Put off');
    expect(runOutcome(run, own)).toEqual({
      title: 'Put off after 9.5 s',
      message: 'another one came first',
    });
    expect(runLines(run, null, own).some((l) => l.going)).toBe(false);
  });
});

describe('which run a view shows by itself', () => {
  const run = (id: number, state: Run['state'] = 'done') => publish({ id, state });
  const goes = (id: number) => run(id, 'running');
  /** What a view that is open all the time shows after each reply, given with its second. */
  const follow = (...replies: [second: number, runs: Run[]][]) => {
    let shown: Shown | null = null;
    return replies.map(([second, runs]) => {
      shown = runToShow(runs, shown, second * 1000);
      // The same answer once more changes nothing, or the view would render for ever.
      expect(runToShow(runs, shown, second * 1000)).toBe(shown);
      return shown?.id;
    });
  };

  test('the first of the list: one that goes on, else the newest', () => {
    expect(follow([0, [goes(3), run(5)]])).toEqual([3]);
    expect(follow([0, [run(5), run(4, 'failed')]])).toEqual([5]);
    expect(follow([0, []])).toEqual([undefined]);
  });

  test('one that it shows stays while it goes on, and for 10 s after its end', () => {
    const beside = [goes(6), goes(4)];
    expect(
      follow(
        [0, [goes(5)]],
        [1, [...beside, goes(5)]],
        [2, [...beside, run(5)]],
        [11, [...beside, run(5)]],
        [12, [...beside, run(5)]]
      )
    ).toEqual([5, 5, 5, 5, 6]);
  });

  test('without another one it stays, and gives way at once when that begins later', () => {
    expect(follow([0, [goes(5)]], [1, [run(5)]], [60, [run(5)]], [61, [goes(6), run(5)]])).toEqual([
      5, 5, 5, 6,
    ]);
  });

  test('one that was over when the view opened gives way at once', () => {
    expect(follow([0, [run(5)]], [1, [goes(6), run(5)]])).toEqual([5, 6]);
  });

  test('what began and ended beside it is shown after it', () => {
    // A publish during an auto-rebase that had begun before.
    expect(
      follow(
        [0, [goes(5)]],
        [1, [goes(6), goes(5)]],
        [2, [goes(5), run(6)]],
        [3, [run(6), run(5)]],
        [13, [run(6), run(5)]]
      )
    ).toEqual([5, 5, 5, 5, 6]);
  });

  test('an older one that goes on comes after the newest', () => {
    // Auto-rebase began first, and reaches this session after its publish.
    expect(follow([0, [goes(8)]], [1, [goes(7), run(8)]], [11, [goes(7), run(8)]])).toEqual([
      8, 8, 7,
    ]);
  });

  test('short ones do not chase each other away', () => {
    expect(
      follow(
        [0, [run(5)]],
        [5, [run(6), run(5)]],
        [10, [run(7), run(6), run(5)]],
        [15, [run(7), run(6), run(5)]]
      )
    ).toEqual([5, 6, 6, 7]);
  });

  test('it moves on when the daemon has let go of its run', () => {
    expect(follow([0, [goes(5)]], [1, [run(9)]], [2, []])).toEqual([5, 9, undefined]);
  });
});

describe('reading the runs', () => {
  test('only a daemon that has them is asked', () => {
    expect(canShowRuns({ features: ['daemon_status.runs'] } as DaemonStatus)).toBe(true);
    expect(canShowRuns({ features: ['daemon_status.stages'] } as DaemonStatus)).toBe(false);
    expect(canShowRuns(undefined)).toBe(false);
  });

  test('every second while something goes on, by either answer', () => {
    const does = (...kinds: string[]) =>
      ({ activity: kinds.map((kind) => ({ kind })) }) as unknown as DaemonStatus;
    const over = { runs: [publish({ state: 'done' })] };
    expect(runsInterval({ runs: [publish()] }, undefined)).toBe(1000);
    expect(runsInterval(over, does('move'))).toBe(1000);
    expect(runsInterval(over, undefined)).toBe(5000);
    expect(runsInterval(undefined, does())).toBe(5000);
    // Checks of old trees go on for minutes, and are in no run.
    expect(runsInterval(over, does('old_tree_check'))).toBe(5000);
    expect(runsInterval(over, does('old_tree_check', 'push'))).toBe(1000);
  });

  test('they are gone with their daemon, not when it is slow', () => {
    const error = (code: string, reason: string) => ({ code, message: '', detail: { reason } });
    expect(runsAreGone(error('Io', 'daemon_down'))).toBe(true);
    expect(runsAreGone(error('Busy', 'starting'))).toBe(true);
    expect(runsAreGone(error('Busy', 'daemon_timeout'))).toBe(false);
    expect(runsAreGone(null)).toBe(false);
  });
});

test('times are short and line up', () => {
  expect([0, 12_440, 725_000, 3_725_900].map(clock)).toEqual([
    '0:00.0',
    '0:12.4',
    '12:05.0',
    '1:02:05',
  ]);
  expect([8, 99, 100, 12_400, 250_000].map(took)).toEqual([
    '8 ms',
    '99 ms',
    '0.1 s',
    '12 s',
    '4.2 min',
  ]);
});
