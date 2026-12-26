/**
 * deps_approve outcome → what the review modal shows (gui-approve design §4.4). Pure, so the
 * headline rules are tested against fixture replies (approve.test.ts):
 *
 * - headline priority Unknown > errors > skipped > moved;
 * - Untracked and AlreadyThere skips are "unchanged", not skips: the daemon still records
 *   Applied with them (rollout.rs record_rollout), so they never say "stays waiting";
 * - any Unknown (a row, the whole call, a lost reply, Stop waiting) hides every way back to
 *   Approve in this modal: a fresh modal re-reads state first;
 * - a failed move (a skipped row with `code` but no `detail.kind`) says why in one sentence, with
 *   the daemon's `fix`, the programs in its way and, where a human may, the way past them
 *   (gui.md "Sessions that could not move");
 * - Busy lock_wait names the holder.
 */
import { copy } from './copy';
import { inUse, type InUse } from './inUse';
import type { ApproveReply, ApproveRow, GuiError } from './types';

export type Tone = 'success' | 'neutral' | 'warning' | 'error' | 'unknown';

export interface RowView {
  session: string;
  /** `unchanged`: a skip that needs nothing (Untracked, AlreadyThere) and blocks nothing. */
  state: 'moved' | 'unchanged' | 'skipped' | 'failed' | 'unknown';
  /** Glyph plus word, never colour alone. */
  label: string;
  /** Plain text; agent-originated strings are never rendered as markup. */
  detail: string | null;
  conflicts: number;
  /** What would let the session move. */
  fix?: string | null;
  /** The programs that were in the way, or that are still in the folder it moved from. */
  inUse?: InUse | null;
  /** Nobody but programs that stand in the workspace was in the way: a human may move it anyway. */
  anyway?: boolean;
  /** The daemon's answer as it came, when the sentence leaves some of it out. */
  raw?: string | null;
}

export interface Verdict {
  tone: Tone;
  title: string;
  notes: string[];
  rows: RowView[];
  /** Offer "Review again" (re-read, then Approve can prompt again). False after any Unknown. */
  again: boolean;
  /** A replacement proposal to offer "Review proposal N" for. */
  replacement: number | null;
}

export type Outcome = (
  | { kind: 'reply'; reply: ApproveReply }
  | { kind: 'error'; error: GuiError }
  /** The human pressed Stop waiting; the call may still finish. */
  | { kind: 'detached' }
) & {
  /**
   * The one session the call was for ("Move anyway"); without it the call was for all. The rows
   * that were known when it was sent come along: the dialog that knew them may be closed by now.
   */
  only?: { session: string; known: readonly ApproveRow[] };
};

const r = copy.review.result;

const obj = (v: unknown): Record<string, unknown> | null =>
  v && typeof v === 'object' && !Array.isArray(v) ? (v as Record<string, unknown>) : null;

const str = (v: unknown): string | null => (typeof v === 'string' && v !== '' ? v : null);

const reasonOf = (detail: unknown): string | null => str(obj(detail)?.reason);

/** Nobody can say what a row's move, or the whole call, did: Unknown, or a lost reply. */
const lost = (x: { code?: string; detail: unknown }): boolean =>
  x.code === 'Unknown' || reasonOf(x.detail) === 'socket_closed';

/** `{repo: "web"}` → "repo web"; anything else as plain JSON. */
export function lockText(lock: unknown): string {
  const o = obj(lock);
  if (o) {
    const parts = Object.entries(o).map(
      ([k, v]) => `${k} ${typeof v === 'string' ? v : JSON.stringify(v)}`
    );
    if (parts.length > 0) return parts.join(', ');
  }
  return str(lock) ?? 'a lock';
}

/** Busy lock_wait's holder: method and session, either may be null. */
export function holderText(detail: unknown): string {
  const d = obj(detail) ?? {};
  const parts = [str(d.holder), str(d.holder_session)].filter((x): x is string => x !== null);
  return parts.length > 0 ? parts.join(', ') : r.unknownHolder;
}

/** The keys of a detail that its sentence and its `fix` already tell. */
const TOLD: ReadonlySet<string> = new Set(['message', 'reason', 'fix']);

type SkippedRow = Extract<ApproveRow, { kind: 'skipped' }>;

/** A failed move's detail: why, in one line of plain text, and what this leaves out. */
function detailOf({ message, detail }: SkippedRow): Pick<RowView, 'detail' | 'fix' | 'raw'> {
  const d = obj(detail);
  if (!d) return { detail: str(message) ?? (detail == null ? null : String(detail)) };
  if (d.reason === 'lock_wait') return { detail: r.lockWait(holderText(d), lockText(d.lock)) };
  const why = str(message) ?? str(d.message) ?? str(d.reason)?.replace(/_/g, ' ') ?? null;
  const told = Object.keys(d).every((k) => TOLD.has(k));
  return { detail: why, fix: str(d.fix), raw: told ? null : JSON.stringify(d, null, 2) };
}

/**
 * Programs were in the way. The ones that `cwd_holders` names only stand in the workspace, so a
 * human may move it anyway. The others have dependency files open, and nothing gets past those.
 */
function blockedBy(session: string, d: Record<string, unknown>) {
  const standing = d.reason === 'cwd_holders';
  return {
    detail: standing ? r.cwdHolders : r.filesOpen,
    fix: str(d.fix) ?? (standing ? null : r.filesFix),
    inUse: inUse(d.holders ?? d.files, session, d.count),
    anyway: standing,
  };
}

/** The programs that a move left in the folder it replaced (MoveReport `warnings`). */
function leftBehind(session: string, warnings: unknown): InUse | null {
  const all = Array.isArray(warnings) ? warnings : [];
  return inUse(
    all.flatMap((w) => obj(w)?.holders ?? []),
    session
  );
}

function skipText(detail: Record<string, unknown>): string {
  const kind = String(detail.kind);
  const base = r.skip[kind] ?? kind;
  switch (kind) {
    case 'OwnChange':
      return typeof detail.proposal === 'number'
        ? `${base} (${r.ownProposal(detail.proposal)})`
        : base;
    case 'Error': {
      const e = obj(detail.error);
      return e ? `${String(e.code ?? 'Error')}: ${String(e.message ?? '')}`.trim() : base;
    }
    default:
      return base;
  }
}

/** Skips record_rollout counts as done: the proposal still becomes Applied with them. */
export const BENIGN_SKIPS: ReadonlySet<string> = new Set([
  'Untracked',
  'AlreadyThere',
  'BaseAhead',
  'Fork',
]);

export function rowView(row: ApproveRow): RowView {
  const { session } = row;
  if (row.kind === 'moved') {
    const behind = leftBehind(session, row.report?.warnings);
    return {
      session,
      state: 'moved',
      label: r.rowMoved,
      detail: behind && r.leftBehind,
      conflicts: row.report?.conflicts?.length ?? 0,
      inUse: behind,
    };
  }
  const d = obj(row.detail);
  const base = { session, conflicts: 0 };
  if (lost(row)) {
    const more = detailOf(row);
    const detail = more.detail ? `${more.detail}. ${r.checkStatus}` : r.checkStatus;
    return { ...base, ...more, state: 'unknown', label: r.rowUnknown, detail };
  }
  const failed = { ...base, state: 'failed', label: r.rowFailed } as const;
  const skipped = { ...base, state: 'skipped', label: r.rowSkipped } as const;
  if (d && typeof d.kind === 'string') {
    // A SkipReason. `Error` carries a code and is a failure, not a planned skip.
    if (d.kind === 'Error') return { ...failed, detail: skipText(d) };
    if (d.kind === 'OpenFiles') return { ...skipped, ...blockedBy(session, d) };
    if (BENIGN_SKIPS.has(d.kind))
      return { ...base, state: 'unchanged', label: r.rowUnchanged, detail: skipText(d) };
    return { ...skipped, detail: skipText(d) };
  }
  // A failed move: `code` plus the error's own detail.
  if (row.code === 'OpenFiles' && d) return { ...failed, ...blockedBy(session, d) };
  const more = detailOf(row);
  return { ...failed, ...more, detail: [row.code, more.detail].filter(Boolean).join(': ') || null };
}

const ORDER: Record<RowView['state'], number> = {
  unknown: 0,
  failed: 1,
  skipped: 2,
  moved: 3,
  unchanged: 4,
};

/**
 * deps_approve can fail reading the proposal in record_rollout after it moved the workspace.
 * Only a refusal known to precede apply_step lets us keep the session's previous row.
 */
function refusedBeforeMove(e: GuiError): boolean {
  if (lost(e)) return false;
  const why = reasonOf(e.detail);
  switch (e.code) {
    case 'NotConfirmed':
    case 'HeadMoved':
    case 'Unsupported':
    case 'NoSuchSession':
      return true;
    case 'NoSuchProposal':
      // A non-pending proposal has a state. A failed lookup after a move does not.
      return obj(e.detail)?.state != null;
    case 'ReadOnly':
      return why === 'shutting_down';
    case 'Busy':
      return ['lock_wait', 'build_lock_busy', 'du_cancel_timeout', 'daemon_down'].includes(
        why ?? ''
      );
    default:
      return false;
  }
}

/**
 * The rows after `outcome`. A call for all sessions answers for all of them; one for a single
 * session replaces that one among the known rows and leaves the others as they were.
 */
export function rowsAfter(outcome: Outcome): readonly ApproveRow[] {
  const { only } = outcome;
  let answer = outcome.kind === 'reply' ? (outcome.reply.results ?? []) : [];
  if (only === undefined) return answer;
  if (
    outcome.kind === 'detached' ||
    (outcome.kind === 'error' && !refusedBeforeMove(outcome.error))
  )
    answer = [{ session: only.session, kind: 'skipped', code: 'Unknown', detail: null }];
  const answered = new Set(answer.map((x) => x.session));
  return [...only.known.filter((x) => !answered.has(x.session)), ...answer];
}

/** A call for the session `only`: the title is about that one, the note about the proposal. */
function fromOne(id: number, only: string, rows: RowView[], state: string): Verdict {
  const own = rows.find((x) => x.session === only)?.state;
  const left = rows.filter((x) => x.state === 'failed' || x.state === 'skipped').length;
  const pending = state === 'Pending';
  const waiting = left > 0 ? r.left(left, id) : r.closes(id);
  const notes = [pending ? waiting : r.state(id, state)];
  const base = { rows, notes, again: pending, replacement: null };
  if (own === 'moved') return { ...base, tone: 'success', title: r.oneMoved(only) };
  if (own === 'unchanged') return { ...base, tone: 'neutral', title: r.unchanged(1) };
  return { ...base, tone: 'error', title: r.oneStays(only) };
}

function fromReply(id: number, reply: ApproveReply, rows: RowView[], only?: string): Verdict {
  const n = (s: RowView['state']) => rows.filter((x) => x.state === s).length;
  const state = reply.proposal?.state?.kind ?? 'Unknown';
  const unknown = rows.filter((x) => x.state === 'unknown').map((x) => x.session);
  const base = { rows, replacement: null };
  if (unknown.length > 0) {
    return {
      ...base,
      tone: 'unknown',
      title: r.unknownRows(unknown),
      notes: [r.unknownNote],
      again: false,
    };
  }
  if (only !== undefined) return fromOne(id, only, rows, state);
  const failed = n('failed');
  const skipped = n('skipped');
  if (failed > 0) {
    const notes = skipped > 0 ? [r.skipped(skipped, id)] : [];
    return { ...base, tone: 'error', title: r.failed(failed, id), notes, again: true };
  }
  if (skipped > 0) {
    return { ...base, tone: 'warning', title: r.skipped(skipped, id), notes: [], again: true };
  }
  const unchanged = n('unchanged');
  const quiet = unchanged > 0 ? [r.unchanged(unchanged)] : [];
  if (state === 'Applied' || state === 'AwaitingPublish') {
    return { ...base, tone: 'success', title: r.applied(n('moved')), notes: quiet, again: false };
  }
  // Pending with nothing skipped, or a state the GUI does not know: say it.
  return {
    ...base,
    tone: 'neutral',
    title: r.applied(n('moved')),
    notes: [r.state(id, state), ...quiet],
    again: state === 'Pending',
  };
}

function stateName(v: unknown): string {
  const o = obj(v);
  return str(o?.kind) ?? str(v) ?? 'unknown';
}

/** The daemon has closed the proposal as done: nothing is left to move. */
function closed(e: GuiError): boolean {
  const state = stateName(obj(e.detail)?.state);
  return e.code === 'NoSuchProposal' && (state === 'Applied' || state === 'AwaitingPublish');
}

function fromError(id: number, e: GuiError, rows: RowView[]): Verdict {
  const why = reasonOf(e.detail);
  const d = obj(e.detail) ?? {};
  const base = { rows, notes: [] as string[], replacement: null as number | null };
  if (lost(e)) {
    return { ...base, tone: 'unknown', title: r.unknown, notes: [r.unknownNote], again: false };
  }
  switch (e.code) {
    case 'NotConfirmed':
      if (why === 'prompt_in_progress')
        return {
          ...base,
          tone: 'warning',
          title: r.notApproved,
          notes: [r.promptOpen],
          again: true,
        };
      if (why === 'plan_changed')
        return { ...base, tone: 'neutral', title: r.planChanged, again: true };
      return {
        ...base,
        tone: 'neutral',
        title: r.notApproved,
        notes: [r.notConfirmed[why ?? ''] ?? r.other(e.message, why ?? e.code)],
        again: true,
      };
    case 'NoSuchProposal': {
      const st = obj(d.state);
      const kind = stateName(d.state);
      const by =
        (typeof obj(d.replacement)?.id === 'number' ? (obj(d.replacement)!.id as number) : null) ??
        (typeof st?.by === 'number' ? (st.by as number) : null);
      if (kind === 'Superseded' && by !== null)
        return {
          ...base,
          tone: 'neutral',
          title: r.replaced(id, by),
          again: false,
          replacement: by,
        };
      if (closed(e)) return { ...base, tone: 'neutral', title: r.alreadyApproved, again: false };
      return { ...base, tone: 'neutral', title: r.notPending(id, kind), again: false };
    }
    case 'HeadMoved':
      return { ...base, tone: 'warning', title: r.headMoved, again: false };
    case 'ReadOnly':
      return {
        ...base,
        tone: 'error',
        title: why === 'shutting_down' ? r.shuttingDown : r.other(e.message, why ?? e.code),
        again: true,
      };
    case 'Busy':
      if (why === 'lock_wait')
        return {
          ...base,
          tone: 'warning',
          title: r.lockWait(holderText(d), lockText(d.lock)),
          again: true,
        };
      if (why === 'build_lock_busy')
        return { ...base, tone: 'warning', title: r.buildLock, again: true };
      if (why === 'daemon_down')
        return { ...base, tone: 'error', title: r.daemonDown, again: true };
      if (why === 'request_in_flight')
        return { ...base, tone: 'warning', title: r.inFlight, again: false };
      break;
    case 'Unsupported':
      return { ...base, tone: 'error', title: r.unsupported(why ?? e.message), again: false };
  }
  // Anything else: the daemon's own words, code and reason verbatim (gui.md:342, no guessing).
  return {
    ...base,
    tone: 'error',
    title: r.other(e.message, why ? `${e.code}, ${why}` : e.code),
    again: true,
  };
}

export function verdict(id: number, outcome: Outcome): Verdict {
  const rows = rowsAfter(outcome)
    .map(rowView)
    .sort((a, b) => ORDER[a.state] - ORDER[b.state]);
  switch (outcome.kind) {
    case 'detached':
      return {
        tone: 'unknown',
        title: r.unknown,
        notes: [r.detachedNote, r.unknownNote],
        rows,
        again: false,
        replacement: null,
      };
    case 'error': {
      const { error, only } = outcome;
      if (only && !lost(error) && !refusedBeforeMove(error)) {
        return {
          rows,
          tone: 'unknown',
          title: r.unknownRows([only.session]),
          notes: [r.other(error.message, error.code), r.unknownNote],
          again: false,
          replacement: null,
        };
      }
      const v = fromError(id, error, rows);
      // Neither a lost answer nor a proposal that is done says that the session stays.
      if (only === undefined || lost(error) || closed(error)) return v;
      // The rows of the others stand, so the title is about this one.
      return { ...v, title: r.oneStays(only.session), notes: [v.title, ...v.notes] };
    }
    case 'reply':
      return fromReply(id, outcome.reply, rows, outcome.only?.session);
  }
}

/** True when the install inputs differ (deps.md:787); null when the daemon did not send them. */
export function inputsChanged(p: { from_inputs?: string; to_inputs?: string }): boolean | null {
  if (!p.from_inputs || !p.to_inputs) return null;
  return p.from_inputs !== p.to_inputs;
}

/** The query keys refreshed after every outcome, lost replies and Stop waiting included. */
export const REFRESH_AFTER_APPROVE: ReadonlyArray<readonly string[]> = [
  ['deps'],
  ['sessions'],
  ['session'],
];

/** When the modal adds "Still working" and Stop waiting: prompt 60 s + cancel grace 5 s + margin. */
export const STILL_WORKING_MS = 70_000;
