import { asGuiError, reason } from './tauri';
import type { ProgressView } from './progressRows';
import type { StartupProgress } from './types';

function finiteNonNeg(v: unknown): number | null {
  return typeof v === 'number' && Number.isFinite(v) && v >= 0 ? v : null;
}

/** True when a daemon_status error is the early socket's `Busy` / `starting` reply. */
export function isDaemonStarting(error: unknown): boolean {
  if (error == null) return false;
  const g = asGuiError(error);
  return g.code === 'Busy' && reason(g) === 'starting';
}

/**
 * The error of a read other than daemon_status. Only daemon_status says whether the daemon is
 * starting now: a `starting` answer to another read stays until that read's next poll.
 */
export function readError(query: { isError: boolean; error: unknown }): unknown {
  return query.isError && !isDaemonStarting(query.error) ? query.error : null;
}

/** Parse optional `detail.startup_progress` from a `Busy` / `starting` error. */
export function parseStartupProgress(error: unknown): StartupProgress | null {
  if (!isDaemonStarting(error)) return null;
  const g = asGuiError(error);
  const detail = g.detail;
  if (typeof detail !== 'object' || detail === null) return null;
  const raw = (detail as Record<string, unknown>).startup_progress;
  return normalizeStartupProgress(raw);
}

/** Normalize a raw `StartupProgress` object (from error detail or daemon_start channel). */
export function normalizeStartupProgress(raw: unknown): StartupProgress | null {
  if (typeof raw !== 'object' || raw === null) return null;
  const r = raw as Record<string, unknown>;
  if (typeof r.stage !== 'string' || typeof r.label !== 'string') return null;
  const current = finiteNonNeg(r.current);
  const total = finiteNonNeg(r.total);
  const rawPercent = finiteNonNeg(r.percent);
  const indeterminate =
    typeof r.indeterminate === 'boolean'
      ? r.indeterminate
      : !(current !== null && total !== null && total > 0);
  const percent = indeterminate
    ? null
    : rawPercent !== null
      ? Math.min(100, Math.max(0, Math.floor(rawPercent)))
      : current !== null && total !== null && total > 0
        ? Math.min(100, Math.max(0, Math.floor((current / total) * 100)))
        : null;
  return {
    stage: r.stage,
    label: r.label,
    current,
    total,
    percent,
    detail: typeof r.detail === 'string' && r.detail.trim() !== '' ? r.detail.trim() : null,
    elapsed_ms: finiteNonNeg(r.elapsed_ms) ?? 0,
    indeterminate,
  };
}

/** Compact elapsed duration for startup scan display (`14s`, `2m 5s`). */
export function formatStartupElapsed(ms: number): string {
  const secs = Math.max(0, Math.floor(ms / 1000));
  if (secs < 60) return `${secs}s`;
  const mins = Math.floor(secs / 60);
  const rem = secs % 60;
  return rem === 0 ? `${mins}m` : `${mins}m ${rem}s`;
}

export interface StartupProgressSummary {
  label: string;
  countText: string | null;
  metaText: string | null;
  percent: number | null;
  indeterminate: boolean;
}

/** Display strings and bar value for `DaemonStarting` and inline progress. */
export function startupProgressSummary(p: StartupProgress): StartupProgressSummary {
  const hasCounts =
    !p.indeterminate && typeof p.current === 'number' && typeof p.total === 'number' && p.total > 0;
  const pct = !p.indeterminate && typeof p.percent === 'number' ? p.percent : null;
  const countText = hasCounts
    ? pct !== null
      ? `${p.current} / ${p.total} (${pct}%)`
      : `${p.current} / ${p.total}`
    : pct !== null
      ? `${pct}%`
      : null;
  const parts: string[] = [];
  if (p.detail) parts.push(p.detail);
  if (p.elapsed_ms >= 1000) parts.push(formatStartupElapsed(p.elapsed_ms));
  return {
    label: p.label,
    countText,
    metaText: parts.length > 0 ? parts.join(' · ') : null,
    percent: pct,
    indeterminate: p.indeterminate || pct === null,
  };
}

/** Adapt `StartupProgress` into the status bar's existing `ProgressView` slot. */
export function startupProgressToBarRow(p: StartupProgress): ProgressView {
  const summary = startupProgressSummary(p);
  const detailParts: string[] = [];
  if (summary.countText) detailParts.push(summary.countText);
  else if (summary.metaText) detailParts.push(summary.metaText);
  return {
    row: {
      id: `startup:${p.stage}`,
      source: 'daemon',
      kind: p.stage,
      done: p.current ?? null,
      total: p.total ?? null,
      unit: '',
      elapsed_ms: p.elapsed_ms,
      cancel: null,
    },
    label: summary.label,
    detail: detailParts.join(' · '),
    percent: summary.indeterminate ? null : summary.percent,
    more: 0,
    others: [],
    cancel: false,
  };
}
