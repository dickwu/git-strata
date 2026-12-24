/**
 * What the daemon's long work goes through, as the views of its output show it (gui.md "Run
 * output"). Pure. Everything comes from `daemon_status.runs` (daemon.md "Runs").
 */
import { duration } from './daemonPanel';
import { asSentence, runsCopy as t } from './runsCopy';
import type { DaemonStatus, Run, RunEntry, RunSection, RunsReply } from './types';

/** An older daemon refuses the request (`deny_unknown_fields`), so it is asked for nothing. */
export function canShowRuns(status: DaemonStatus | undefined): boolean {
  return status?.features?.includes('daemon_status.runs') === true;
}

/** Between two reads while something goes on, and while nothing does. */
const LIVE_MS = 1_000;
const IDLE_MS = 5_000;

/** `status` is polled anyway and tells of new work before the next read would. */
export function runsInterval(
  reply: RunsReply | undefined,
  status: DaemonStatus | undefined
): number {
  const going = reply?.runs?.some((r) => r.state === 'running') || status?.activity?.length;
  return going ? LIVE_MS : IDLE_MS;
}

/** The runs with something in them that was done for `session`. */
export function runsOf(session: string, runs: readonly Run[]): Run[] {
  return runs.filter((r) => r.session === session || r.sections.some((s) => s.session === session));
}

/**
 * The run that a view shows by itself. It stays with `shown` for as long as that goes on, and
 * then until a newer one begins, so the end of a run is not missed.
 */
export function runToShow(runs: readonly Run[], shown: number | null): Run | undefined {
  const current = runs.find((r) => r.id === shown);
  if (!current) return runs[0];
  if (current.state === 'running') return current;
  return runs.find((r) => r.id > current.id) ?? current;
}

/** What to call a session: its ticket or id, or null where that goes without saying. */
export type Names = (session: string) => string | null;

export type RunState = keyof typeof t.state;

export function runState(run: Run): RunState {
  return run.state === 'failed' && run.error?.code === 'Unknown' ? 'unknown' : run.state;
}

function reposOf(s: RunSection): string[] {
  if (s.kind === 'session_create') return s.repos;
  return s.repo ? [s.repo] : [];
}

/** One or two by name, more by their number. */
function some(names: readonly string[], count: (n: number) => string): string {
  const all = [...new Set(names)];
  return all.length > 2 ? count(all.length) : all.join(', ');
}

const joined = (words: readonly (string | null | false)[]) => words.filter(Boolean).join(' · ');

/** "Publish · T-101 · tool". What the request did not say itself, its parts do. */
export function runLabel(run: Run, names: Names): string {
  const ids = run.session ? [run.session] : run.sections.flatMap((s) => s.session ?? []);
  const sessions = ids.flatMap((id) => names(id) ?? []);
  const repos = run.repo ? [run.repo] : run.sections.flatMap(reposOf);
  return joined([
    t.method[run.method] ?? t.part[run.method] ?? asSentence(run.method),
    some(sessions, t.sessions),
    some(repos, t.repos),
  ]);
}

function partLabel(s: RunSection, names: Names): string {
  const verifies = s.kind === 'publish' && s.step === 'verify';
  return joined([
    verifies ? t.verify : (t.part[s.kind] ?? asSentence(s.kind)),
    s.session && names(s.session),
    some(reposOf(s), t.repos),
    s.kind === 'deps_rollout' && t.rollout(s.done, s.sessions),
  ]);
}

/** "8 ms", "0.4 s", "12 s", "4.2 min". */
export const took = (ms: number) => (ms < 100 ? `${ms} ms` : duration(ms));

/** How long after the run began: "0:12.4", "12:05.0", "1:02:05". */
export function clock(ms: number): string {
  const seconds = Math.floor(ms / 1000);
  const h = Math.floor(seconds / 3600);
  const m = Math.floor(seconds / 60) % 60;
  const s = seconds % 60;
  const two = (n: number) => String(n).padStart(2, '0');
  return h > 0 ? `${h}:${two(m)}:${two(s)}` : `${m}:${two(s)}.${Math.floor(ms / 100) % 10}`;
}

export interface PartView {
  id: number;
  label: string;
  going: boolean;
  took: string;
}

export function runParts(run: Run, names: Names): PartView[] {
  return run.sections.map((s) => ({
    id: s.id,
    label: partLabel(s, names),
    going: !s.ended,
    took: took(s.elapsed_ms),
  }));
}

export interface LineView {
  at: string;
  /** The part it is of, when the view shows more than one. */
  part: string | null;
  text: string;
  /** A command. */
  code: string | null;
  /** Null for a line that takes no time. */
  took: string | null;
  going: boolean;
}

/** When the step at `i` was over: at the next one of its section, or at the end of that. */
function stepEnd(entries: readonly RunEntry[], i: number): number | undefined {
  const { section } = entries[i];
  const next = (e: RunEntry) => e.section === section && (e.kind === 'step' || e.kind === 'end');
  return entries.slice(i + 1).find(next)?.ms;
}

/** Work of a run that began `at` and took `ms`; null while it goes on. */
function time(run: Run, at: number, ms: number | null): Pick<LineView, 'took' | 'going'> {
  if (ms !== null) return { took: took(ms), going: false };
  const going = run.state === 'running';
  return { took: going ? took(Math.max(0, run.elapsed_ms - at)) : null, going };
}

function lineOf(run: Run, i: number, section: RunSection | undefined): Omit<LineView, 'part'> {
  const e = run.entries[i];
  const at = clock(e.ms);
  switch (e.kind) {
    case 'begin':
      return { at, text: t.started, code: null, took: null, going: false };
    case 'end': {
      const all = section ? took(section.elapsed_ms) : null;
      return { at, text: t.ended, code: null, took: all, going: false };
    }
    case 'step': {
      const end = stepEnd(run.entries, i);
      const ms = end === undefined ? null : end - e.ms;
      return { at, text: t.step[e.name] ?? asSentence(e.name), code: null, ...time(run, e.ms, ms) };
    }
    case 'stage': {
      const spent = time(run, e.ms, e.took_ms);
      if (e.name === 'git_op' && e.about) return { at, text: '', code: `git ${e.about}`, ...spent };
      return { at, text: t.stage[e.name] ?? asSentence(e.name), code: e.about, ...spent };
    }
  }
}

/** The lines of a whole run, or of its section `part` alone, in the order they began. */
export function runLines(run: Run, part: number | null, names: Names): LineView[] {
  return run.entries.flatMap((e, i) => {
    if (part !== null && e.section !== part) return [];
    const section = run.sections.find((s) => s.id === e.section);
    const label = part === null && section ? partLabel(section, names) : null;
    return { ...lineOf(run, i, section), part: label };
  });
}

/** How a run ended, or null while it goes on. */
export function runOutcome(run: Run): { title: string; message: string | null } | null {
  const state = runState(run);
  if (state === 'running') return null;
  const message = state === 'done' ? null : (run.error?.message ?? t.noError);
  return { title: t.outcome[state](took(run.elapsed_ms)), message };
}
