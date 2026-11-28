import type { DuReply } from './types';
import { figure, merge, type Figure, type FigJson } from './daemonPanel';

/** One project row: a configured repo and what it holds, at least. */
export interface ProjectRow {
  name: string;
  /** The checkout directory, when the daemon reports it (feature `du.checkouts`). */
  path?: string;
  fig: Figure;
}

/**
 * What the Projects list measures. `fallback` is a daemon without `du.checkouts`: each repo's
 * bases + dependencies (git-strata's own copies, not the checkout directory).
 */
export interface ProjectsView {
  kind: 'fallback';
  rows: ProjectRow[];
}

type Repos = Record<string, FigJson> | undefined;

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

/** Bases and dependencies per repo from the data every `du` reply already has. */
function fallbackRows(du: DuReply): ProjectRow[] {
  const bases = du.bases?.repos as Repos;
  const deps = du.deps?.repos as Repos;
  const names = new Set([...Object.keys(bases ?? {}), ...Object.keys(deps ?? {})]);
  return [...names].flatMap((name) => {
    const parts = [bases?.[name], deps?.[name]].filter((p): p is FigJson => p != null);
    const fig = figure(merge(parts));
    return fig ? [{ name, fig }] : [];
  });
}

/** null: no `du` reply yet, or nothing to list. */
export function projectsView(du: DuReply | undefined): ProjectsView | null {
  if (!du) return null;
  const rows = fallbackRows(du);
  return rows.length === 0 ? null : { kind: 'fallback', rows: sortProjects(rows) };
}
