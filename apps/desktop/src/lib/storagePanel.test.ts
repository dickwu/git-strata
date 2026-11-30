import { describe, expect, test } from 'bun:test';
import type { DuReply } from './types';
import { DU_CHECKOUTS, projectsView, sortProjects, type ProjectRow } from './storagePanel';

const agg = (o: object = {}) => ({
  allocated: 0,
  logical: 0,
  private: 0,
  shared: 0,
  as_of: '2026-11-27T20:00:00Z',
  complete: true,
  pending: 0,
  stale: 0,
  exact: true,
  units: 1,
  ...o,
});
const du = (bases: Record<string, object>, deps: Record<string, object>): DuReply =>
  ({
    now: '2026-11-27T20:00:00Z',
    root: '/r',
    total: agg(),
    bases: { all: agg(), repos: bases },
    deps: { all: agg(), repos: deps },
  }) as unknown as DuReply;

describe('projectsView fallback (daemon without du.checkouts)', () => {
  test("adds each repo's bases and dependencies and sorts the biggest first", () => {
    const v = projectsView(
      du(
        { tool: agg({ private: 100 }), web: agg({ private: 5000 }), solo: agg({ private: 1 }) },
        { tool: agg({ private: 900 }), web: agg({ private: 1 }) }
      ),
      ['du']
    )!;
    expect(v.kind).toBe('fallback');
    expect(v.rows.map((r) => [r.name, r.fig.bytes])).toEqual([
      ['web', 5001],
      ['tool', 1000],
      ['solo', 1],
    ]);
  });

  test('a repo with a pending unit is measuring; with exact false it has no number', () => {
    const v = projectsView(
      du(
        {
          a: agg({ private: 9, pending: 1, complete: false }),
          b: agg({ private: 8, exact: false }),
          c: agg({ private: 7 }),
        },
        {}
      ),
      undefined
    )!;
    const by = Object.fromEntries(v.rows.map((r) => [r.name, r.fig]));
    expect(by.a).toMatchObject({ bytes: 9, state: 'measuring' });
    expect(by.b).toMatchObject({ bytes: null, state: 'unavailable' });
    expect(by.c).toMatchObject({ bytes: 7, state: 'ok' });
    // Settled figures first; measuring and unavailable at the bottom by name.
    expect(v.rows.map((r) => r.name)).toEqual(['c', 'a', 'b']);
  });

  test('nothing to list: no reply, or no repos', () => {
    expect(projectsView(undefined, [DU_CHECKOUTS])).toBeNull();
    expect(projectsView(du({}, {}), undefined)).toBeNull();
  });
});

const withProjects = (repos: unknown, base: DuReply = du({}, {})): DuReply =>
  ({ ...base, projects: { all: agg(), repos } }) as unknown as DuReply;

describe('projectsView with du.checkouts', () => {
  const FEATURES = ['daemon.drain', DU_CHECKOUTS];

  test('one row per checkout, biggest first, with its path; bases + deps ride along as data', () => {
    const base = du({ big: agg({ private: 50 }), small: agg({ private: 2 }) }, {});
    const v = projectsView(
      withProjects(
        {
          small: { path: '/p/small', ...agg({ private: 10 }) },
          big: { path: '/p/big', ...agg({ private: 9000 }) },
        },
        base
      ),
      FEATURES
    )!;
    if (v.kind !== 'checkouts') throw new Error(v.kind);
    expect(v.rows.map((r) => [r.name, r.path, r.fig.bytes])).toEqual([
      ['big', '/p/big', 9000],
      ['small', '/p/small', 10],
    ]);
    expect(v.data.map((r) => [r.name, r.fig.bytes])).toEqual([
      ['big', 50],
      ['small', 2],
    ]);
  });

  test('never measured (pending, no as_of) shows no number; exact false is unavailable', () => {
    const v = projectsView(
      withProjects({
        fresh: {
          path: '/p/fresh',
          ...agg({ private: 0, pending: 1, complete: false, as_of: null }),
        },
        odd: { path: '/p/odd', ...agg({ private: 5, exact: false }) },
        done: { path: '/p/done', ...agg({ private: 3 }) },
      }),
      FEATURES
    )!;
    const by = Object.fromEntries(v.rows.map((r) => [r.name, r.fig]));
    expect(by.fresh).toEqual({ bytes: null, state: 'measuring', asOf: null });
    expect(by.odd).toMatchObject({ bytes: null, state: 'unavailable' });
    expect(by.done).toMatchObject({ bytes: 3, state: 'ok' });
    expect(v.rows.map((r) => r.name)).toEqual(['done', 'fresh', 'odd']);
  });

  test('the feature, not the field, decides: a daemon with the feature but no field has no rows yet', () => {
    const v = projectsView(du({ a: agg({ private: 1 }) }, {}), FEATURES)!;
    expect(v.kind).toBe('checkouts');
    expect(v.rows).toEqual([]);
    // The field without the feature (an unexpected build) is not trusted.
    const stray = projectsView(withProjects({ x: agg({ private: 9 }) }, du({}, {})), undefined);
    expect(stray).toBeNull();
  });

  test('a malformed entry is a row with no number, not a crash', () => {
    const v = projectsView(withProjects({ broken: null, odd: 'x' }), FEATURES)!;
    expect(v.rows.map((r) => [r.name, r.fig.bytes, r.path])).toEqual([
      ['broken', null, undefined],
      ['odd', null, undefined],
    ]);
  });
});

describe('sortProjects', () => {
  const row = (
    name: string,
    bytes: number | null,
    state: ProjectRow['fig']['state']
  ): ProjectRow => ({
    name,
    fig: { bytes, state, asOf: null },
  });
  test('equal sizes fall back to the name; input is not mutated', () => {
    const rows = [row('b', 5, 'ok'), row('a', 5, 'ok'), row('z', 9, 'ok')];
    expect(sortProjects(rows).map((r) => r.name)).toEqual(['z', 'a', 'b']);
    expect(rows.map((r) => r.name)).toEqual(['b', 'a', 'z']);
  });
});
