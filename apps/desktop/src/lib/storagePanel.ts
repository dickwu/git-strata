import type { DuReply } from './types';
import { figure, merge, type Figure, type FigJson } from './daemonPanel';

/** Daemon feature: the `du` reply carries `projects` (the checkout directories). */
export const DU_CHECKOUTS = 'du.checkouts';

/** One project row: a configured repo and what it holds, at least. */
export interface ProjectRow {
  name: string;
  /** The checkout directory, when the daemon reports it (feature `du.checkouts`). */
  path?: string;
  fig: Figure;
}

/**
 * What the Projects list measures. `checkouts`: the checkout directories themselves, with
 * `data` as the bases + dependencies each repo costs git-strata. `fallback`: a daemon without
 * `du.checkouts`, so each row is only that bases + dependencies figure.
 */
export type ProjectsView =
  | { kind: 'checkouts'; rows: ProjectRow[]; data: ProjectRow[] }
  | { kind: 'fallback'; rows: ProjectRow[] };

type Repos = Record<string, FigJson & { path?: unknown }> | undefined;

/** Measured rows first, by size; rows with no figure or not final at the bottom, by name. */
export function sortProjects(rows: ProjectRow[]): ProjectRow[] {
  const settled = (r: ProjectRow) => r.fig.state === 'ok' && r.fig.bytes !== null;
  return [...rows].sort((a, b) => {
    const sa = settled(a);
    const sb = settled(b);
    if (sa !== sb) return sa ? -1 : 1;
    if (sa && sb && a.fig.bytes !== b.fig.bytes) return b.fig.bytes! - a.fig.bytes!;
    return a.name.localeCompare(b.name);
  });
}

/** A unit never measured has no number to show, not a zero. */
function shown(fig: Figure): Figure {
  return fig.state === 'measuring' && fig.asOf === null ? { ...fig, bytes: null } : fig;
}

/** Bases and dependencies per repo from the data every `du` reply already has. */
function dataRows(du: DuReply): ProjectRow[] {
  const bases = du.bases?.repos as Repos;
  const deps = du.deps?.repos as Repos;
  const names = new Set([...Object.keys(bases ?? {}), ...Object.keys(deps ?? {})]);
  return [...names].flatMap((name) => {
    const parts = [bases?.[name], deps?.[name]].filter((p): p is FigJson => p != null);
    const fig = figure(merge(parts));
    return fig ? [{ name, fig: shown(fig) }] : [];
  });
}

/** One row per configured repo; a malformed entry is still a row, with no number yet. */
function checkoutRows(du: DuReply): ProjectRow[] {
  const repos = du.projects?.repos as Repos;
  if (repos === null || typeof repos !== 'object') return [];
  return Object.entries(repos).map(([name, repo]) => {
    const fig = figure(repo ?? undefined) ?? {
      bytes: null,
      state: 'measuring' as const,
      asOf: null,
    };
    const path = typeof repo?.path === 'string' && repo.path !== '' ? repo.path : undefined;
    return { name, path, fig: shown(fig) };
  });
}

/**
 * null: no `du` reply yet, or nothing to list. With `du.checkouts` the list is the checkout
 * directories (also when `projects` is missing: no repos reported yet, not "no feature");
 * without it, the bases + dependencies fallback.
 */
export function projectsView(
  du: DuReply | undefined,
  features: readonly string[] | undefined
): ProjectsView | null {
  if (!du) return null;
  const data = dataRows(du);
  if (features?.includes(DU_CHECKOUTS)) {
    return { kind: 'checkouts', rows: sortProjects(checkoutRows(du)), data: sortProjects(data) };
  }
  return data.length === 0 ? null : { kind: 'fallback', rows: sortProjects(data) };
}
