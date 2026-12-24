/**
 * The programs that use a workspace, as the review dialog lists them (gui.md "Sessions that could
 * not move"). Pure. The daemon names each hold with an absolute path (a `cwd_holders` refusal, an
 * `OpenFiles` skip, the warnings of a move), or with one from the top of the workspace and a short
 * word for how it is held (`holders_json`, strata-session activity.rs).
 */
import { copy } from './copy';

const t = copy.review.inUse;

export interface Hold {
  pid: number | null;
  /** How the program holds it, in words. */
  kind: string;
  /** From the top of the workspace, "." for that itself. */
  path: string;
}

export interface Program {
  command: string;
  holds: Hold[];
}

export interface InUse {
  /** The one with the most processes first. */
  programs: Program[];
  /** Holds that the daemon counted but did not list. */
  more: number;
}

/** Up to here a list is shown at once; a longer one starts closed. */
const SHORT = 5;

/**
 * `path` from the top of its workspace, `<data root>/sessions/<session>/<repo>`. The folder that a
 * move replaced lies beside that one.
 */
function inside(path: string, session: string): string {
  const at = path.indexOf(`/${session}/`);
  if (at < 0) return path || '.';
  const top = path.indexOf('/', at + session.length + 2);
  return (top >= 0 && path.slice(top + 1)) || '.';
}

const processes = (holds: readonly Hold[]) => new Set(holds.map((h) => h.pid)).size;

/**
 * `list` as the daemon sent it, or null when it names nobody. `count` is how many holds there are
 * when it does not list them all.
 */
export function inUse(list: unknown, session: string, count?: unknown): InUse | null {
  if (!Array.isArray(list) || list.length === 0) return null;
  const by = new Map<string, Map<string, Hold>>();
  for (const one of list) {
    const o = (one ?? {}) as Record<string, unknown>;
    const path = typeof o.path === 'string' ? o.path : '';
    const pid = typeof o.pid === 'number' ? o.pid : null;
    const kind = t.hold[String(o.hold).toLowerCase()] ?? String(o.hold ?? '?');
    const hold = { pid, kind, path: inside(path, session) };
    const command = typeof o.command === 'string' && o.command ? o.command : '?';
    const holds = by.get(command) ?? new Map<string, Hold>();
    // A program that has a folder as its current and its root directory is named twice.
    by.set(command, holds.set(`${pid} ${kind} ${hold.path}`, hold));
  }
  const programs = [...by].map(([command, holds]) => ({
    command,
    holds: [...holds.values()].sort(
      (a, b) => (a.pid ?? 0) - (b.pid ?? 0) || a.path.localeCompare(b.path)
    ),
  }));
  programs.sort(
    (a, b) => processes(b.holds) - processes(a.holds) || a.command.localeCompare(b.command)
  );
  const more = typeof count === 'number' ? Math.max(0, count - list.length) : 0;
  return { programs, more };
}

export const isLong = (v: InUse) => v.programs.reduce((n, p) => n + p.holds.length, 0) > SHORT;

/** "5 processes: node (3), zsh (2)". */
export function inUseSummary(v: InUse): string {
  const names = v.programs.map((p) => {
    const n = processes(p.holds);
    return n > 1 ? `${p.command} (${n})` : p.command;
  });
  const all = processes(v.programs.flatMap((p) => p.holds));
  return `${t.processes(all)}: ${names.join(', ')}`;
}
