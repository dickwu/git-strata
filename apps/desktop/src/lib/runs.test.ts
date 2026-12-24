import { describe, expect, test } from 'bun:test';
import {
  canShowRuns,
  clock,
  runLabel,
  runLines,
  runOutcome,
  runParts,
  runsInterval,
  runsOf,
  runState,
  runToShow,
  took,
} from './runs';
import type { DaemonStatus, Run, RunEntry, RunSection } from './types';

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

  test('a name that only a newer daemon has is shown as it is', () => {
    const entries: RunEntry[] = [
      { ms: 0, section: 9, kind: 'step', name: 'new_step' },
      { ms: 0, section: null, kind: 'stage', name: 'new_stage', about: 'this', took_ms: 300 },
    ];
    expect(read(publish({ entries }), null)).toEqual([
      '0:00.0 New step 9.5 s …',
      '0:00.0 New stage this 0.3 s',
    ]);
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

  test('checking a plan is not called a publish', () => {
    const labels = runParts(plan(['tool']), own).map((p) => p.label);
    expect(labels).toEqual(['Check plan · tool', 'Publish · tool']);
  });

  test('a new session names its repos, a rollout how far it got', () => {
    const sections = [
      section(1, { kind: 'session_create', repo: null, repos: ['tool', 'web'], step: 'git' }),
      section(2, { kind: 'deps_rollout', session: null, sessions: 12, done: 3 }),
    ];
    const run = publish({ method: 'new', session: null, repo: null, sections });
    expect(runParts(run, byId).map((p) => p.label)).toEqual([
      'Create session · s-aaaaaaaa · tool, web',
      'Roll out dependencies · tool · 3/12 sessions',
    ]);
    expect(runLabel(run, own)).toBe('Create session · tool, web');
  });
});

describe('how a run ended', () => {
  test('an unknown outcome is not called a failure', () => {
    const error = { code: 'Unknown', message: 'the push timed out' };
    const run = publish({ state: 'failed', error });
    expect(runState(run)).toBe('unknown');
    expect(runOutcome(run)).toEqual({
      title: 'Ended after 9.5 s with an unknown outcome',
      message: 'the push timed out',
    });
  });

  test('done, failed, failed without an answer, and still going', () => {
    const error = { code: 'CheckFailed', message: 'bun test failed' };
    expect(runOutcome(publish({ state: 'done' }))).toEqual({
      title: 'Done after 9.5 s',
      message: null,
    });
    expect(runOutcome(publish({ state: 'failed', error }))?.message).toBe('bun test failed');
    expect(runOutcome(publish({ state: 'failed' }))?.message).toBe(
      'The daemon log has the reason.'
    );
    expect(runOutcome(publish())).toBeNull();
  });
});

describe('which run a view shows by itself', () => {
  const run = (id: number, state: Run['state']) => publish({ id, state });

  test('one that goes on, else the newest', () => {
    expect(runToShow([run(3, 'running'), run(5, 'done')], null)?.id).toBe(3);
    expect(runToShow([run(5, 'done'), run(4, 'failed')], null)?.id).toBe(5);
    expect(runToShow([], 5)).toBeUndefined();
  });

  test('it stays until that run is over and a newer one begins', () => {
    expect(runToShow([run(6, 'running'), run(5, 'running')], 5)?.id).toBe(5);
    expect(runToShow([run(4, 'running'), run(5, 'done')], 5)?.id).toBe(5);
    expect(runToShow([run(6, 'running'), run(5, 'done')], 5)?.id).toBe(6);
    // The daemon let go of it.
    expect(runToShow([run(9, 'done')], 5)?.id).toBe(9);
  });
});

describe('reading the runs', () => {
  test('only a daemon that has them is asked', () => {
    expect(canShowRuns({ features: ['daemon_status.runs'] } as DaemonStatus)).toBe(true);
    expect(canShowRuns({ features: ['daemon_status.stages'] } as DaemonStatus)).toBe(false);
    expect(canShowRuns(undefined)).toBe(false);
  });

  test('every second while something goes on, by either answer', () => {
    const busy = { activity: [{}] } as unknown as DaemonStatus;
    expect(runsInterval({ runs: [publish()] }, undefined)).toBe(1000);
    expect(runsInterval({ runs: [publish({ state: 'done' })] }, busy)).toBe(1000);
    expect(runsInterval({ runs: [publish({ state: 'done' })] }, undefined)).toBe(5000);
    expect(runsInterval(undefined, { activity: [] } as unknown as DaemonStatus)).toBe(5000);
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
