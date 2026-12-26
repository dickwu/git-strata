/**
 * What the daemon's long work goes through, as the views of its output show it (gui.md "Run
 * output"). Pure. Everything comes from `daemon_status.runs` (daemon.md "Runs").
 */
import { duration } from './daemonPanel';
import { asSentence, runsCopy as t } from './runsCopy';
import { isDaemonStarting } from './startupProgress';
import { isDaemonDown } from './tauri';
import type { DaemonStatus, Run, RunEntry, RunSection, RunsReply } from './types';

/** An older daemon refuses the request (`deny_unknown_fields`), so it is asked for nothing. */
export function canShowRuns(status: DaemonStatus | undefined): boolean {
  return status?.features?.includes('daemon_status.runs') === true;
}

/** `error` is daemon_status's. A daemon that is gone, or only starts, has ended all its runs. */
export function runsAreGone(error: unknown): boolean {
  return isDaemonDown(error) || isDaemonStarting(error);
}

/** Between two reads while something goes on, and while nothing does. */
const LIVE_MS = 1_000;
const IDLE_MS = 5_000;

/** `status` is polled too, so whichever read comes first tells of new work. */
export function runsInterval(
  reply: RunsReply | undefined,
  status: DaemonStatus | undefined
): number {
  // The checks of old trees are in no run, and they go on for long after one.
  const works = status?.activity?.some((a) => a.kind !== 'old_tree_check');
  return works || reply?.runs?.some((r) => r.state === 'running') ? LIVE_MS : IDLE_MS;
}

/** Whom a part is for: a publish can be for several. */
function sessionsOf(s: RunSection): string[] {
  const several = s.kind === 'publish' ? (s.session_ids ?? []) : [];
  return s.session ? [s.session, ...several] : several;
}

/** The runs with something in them that was done for `session`. */
export function runsOf(session: string, runs: readonly Run[]): Run[] {
  const isFor = (s: RunSection) => sessionsOf(s).includes(session);
  return runs.filter((r) => r.session === session || r.sections.some(isFor));
}

/** The run that a view shows by itself. */
export interface Shown {
  id: number;
  /** When its end was first seen, null before that. Long ago for one that was over from the start. */
  ended: number | null;
}

/** How long a view stays with a run after it has seen its end. */
const END_MS = 10_000;

/**
 * A view shows the first of `runs`: one that goes on, else the newest. But it stays with the run
 * that it shows (`shown`) until that has ended and the reader had the time to see how. `now` is
 * when `runs` were read.
 */
export function runToShow(runs: readonly Run[], shown: Shown | null, now: number): Shown | null {
  if (runs.length === 0) return null;
  const [first] = runs;
  const show = (r: Run, ended: number): Shown => ({
    id: r.id,
    ended: r.state === 'running' ? null : ended,
  });
  if (!shown) return show(first, -Infinity);
  const current = runs.find((r) => r.id === shown.id);
  if (!current) return show(first, now);
  if (current.state === 'running') return shown;
  if (shown.ended === null) return show(current, now);
  return first.id !== shown.id && now - shown.ended >= END_MS ? show(first, now) : shown;
}

/** What to call a session: its ticket or id, or null where that goes without saying. */
export type Names = (session: string) => string | null;

/** Reasons of an `Unknown` that say for certain that an install failed (main_sync.rs `terminal`). */
const INSTALL_FAILED = ['install_failed', 'inputs_modified', 'staging_failed', 'previous_attempt'];

/** `running`, `done`, `failed` or `unknown`; a newer daemon may have others. */
export function runState(run: Run): string {
  if (run.state !== 'failed' || run.error?.code !== 'Unknown') return run.state;
  const why = run.error.reason ?? '';
  // Of a push that timed out nobody knows how it ended.
  const timeout = why === 'timeout' && run.method === 'deps_install';
  return timeout || INSTALL_FAILED.includes(why) ? 'failed' : 'unknown';
}

export const stateText = (state: string) => t.state[state] ?? asSentence(state);

function reposOf(s: RunSection): string[] {
  if (s.kind === 'session_create') return s.repos;
  return s.repo ? [s.repo] : [];
}

const itself = (id: string) => id;

/**
 * One or two by name, more by their number. Also by that when one goes without saying: the other
 * one alone would read as if it were the only one.
 */
function some(ids: readonly string[], count: (n: number) => string, names: Names): string {
  const all = [...new Set(ids)];
  const named = all.flatMap((id) => names(id) ?? []);
  const partly = named.length > 0 && named.length < all.length;
  return all.length > 2 || partly ? count(all.length) : named.join(', ');
}

const joined = (words: readonly (string | false | null)[]) => words.filter(Boolean).join(' · ');

/**
 * "Publish · T-101 · tool". What the request did not say itself, its parts do. What it did say
 * comes first: a new session for one repo also makes workspaces of all its siblings.
 */
export function runLabel(run: Run, names: Names): string {
  const sessions = run.session ? [run.session] : run.sections.flatMap(sessionsOf);
  const repos = run.repo ? [run.repo] : run.sections.flatMap(reposOf);
  return joined([
    t.method[run.method] ?? t.part[run.method] ?? asSentence(run.method),
    some(sessions, t.sessions, names),
    some(repos, t.repos, itself),
  ]);
}

function partLabel(s: RunSection, names: Names): string {
  const verifies = s.kind === 'publish' && s.step === 'verify';
  const rollout = s.kind === 'deps_rollout';
  return joined([
    verifies ? t.verify : (t.part[s.kind] ?? asSentence(s.kind)),
    // A rollout names the one it moves now, which each of the moves does for itself.
    !rollout && some(sessionsOf(s), t.sessions, names),
    some(reposOf(s), t.repos, itself),
    rollout && t.rollout(s.done, s.sessions),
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

/** The parts of a run. The same work once more has a number: "Publish · tool (2)". */
export function runParts(run: Run, names: Names): PartView[] {
  const labels = run.sections.map((s) => partLabel(s, names));
  return run.sections.map((s, i) => {
    const before = labels.slice(0, i).filter((label) => label === labels[i]).length;
    return {
      id: s.id,
      label: before > 0 ? `${labels[i]} (${before + 1})` : labels[i],
      going: !s.ended,
      took: took(s.elapsed_ms),
    };
  });
}

export interface LineView {
  /** Its number in the run. It stays the same when the oldest lines are let go. */
  key: number;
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

function lineOf(
  run: Run,
  i: number,
  section: RunSection | undefined
): Omit<LineView, 'key' | 'part'> {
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
    default: {
      // Only a newer daemon has more kinds.
      const { kind } = e as { kind: string };
      return { at, text: asSentence(kind), code: null, took: null, going: false };
    }
  }
}

/** The lines of a whole run, or of its section `part` alone, in the order they began. */
export function runLines(run: Run, part: number | null, names: Names): LineView[] {
  const parts = part === null ? runParts(run, names) : [];
  return run.entries.flatMap((e, i) => {
    if (part !== null && e.section !== part) return [];
    const section = run.sections.find((s) => s.id === e.section);
    const label = parts.find((p) => p.id === e.section)?.label ?? null;
    return { key: run.dropped + i, part: label, ...lineOf(run, i, section) };
  });
}

/** What the lines of a run, or of its section `part`, leave out because it is no longer kept. */
export function runGap(run: Run, part: number | null): string | null {
  if (run.dropped === 0) return null;
  if (part === null) return t.dropped(run.dropped);
  const own = run.entries.filter((e) => e.section === part);
  if (own.length === 0) return t.noLines;
  return own.some((e) => e.kind === 'begin') ? null : t.partDropped;
}

/** How a run ended, or null while it goes on. */
export function runOutcome(
  run: Run,
  names: Names
): { title: string; message: string | null } | null {
  const state = runState(run);
  if (state === 'running') return null;
  const title = (t.outcome[state] ?? t.otherwise(state))(took(run.elapsed_ms));
  if (state === 'done') return { title, message: null };
  const { error } = run;
  if (!error) return { title, message: state === 'failed' ? t.noError : null };
  // A pass says which piece of its work that was.
  const of = joined([error.session && names(error.session), error.repo]);
  return { title, message: of ? `${of}: ${error.message}` : error.message };
}
