import { describe, expect, test } from 'bun:test';
import type { DuReply } from './types';
import { projectsView, sortProjects, type ProjectRow } from './storagePanel';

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
      )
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
      )
    )!;
    const by = Object.fromEntries(v.rows.map((r) => [r.name, r.fig]));
    expect(by.a).toMatchObject({ bytes: 9, state: 'measuring' });
    expect(by.b).toMatchObject({ bytes: null, state: 'unavailable' });
    expect(by.c).toMatchObject({ bytes: 7, state: 'ok' });
    // Settled figures first; measuring and unavailable at the bottom by name.
    expect(v.rows.map((r) => r.name)).toEqual(['c', 'a', 'b']);
  });

  test('nothing to list: no reply, or no repos', () => {
    expect(projectsView(undefined)).toBeNull();
    expect(projectsView(du({}, {}))).toBeNull();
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
