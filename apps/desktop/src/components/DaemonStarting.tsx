'use client';

import {
  normalizeStartupProgress,
  parseStartupProgress,
  startupProgressSummary,
} from '@/lib/startupProgress';
import type { StartupProgress } from '@/lib/types';
import css from './DaemonStarting.module.css';

const FALLBACK_PROGRESS: StartupProgress = {
  stage: 'starting',
  label: 'Opening store and recovering sessions',
  elapsed_ms: 0,
  indeterminate: true,
};

/** Native-feeling startup / store scan progress banner shown while the daemon is starting. */
export function DaemonStarting({
  error,
  progress,
}: {
  error?: unknown;
  progress?: StartupProgress | null;
}) {
  const p = progress ?? parseStartupProgress(error) ?? FALLBACK_PROGRESS;
  const summary = startupProgressSummary(p);
  return (
    <section className={css.card} data-testid="daemon-starting" data-stage={p.stage}>
      <div className={css.header}>
        <div className={css.titleGroup}>
          <span className={css.pulse} aria-hidden="true" />
          <span className={css.title}>Daemon starting</span>
          {/* Only the stage is live: the figures change on every poll. */}
          <span className={css.stage} role="status" aria-live="polite">
            {summary.label}
          </span>
        </div>
        {summary.countText && <span className={css.figure}>{summary.countText}</span>}
      </div>
      <progress
        className={css.track}
        aria-label={summary.label}
        max={100}
        value={summary.indeterminate ? undefined : (summary.percent ?? undefined)}
        data-testid="daemon-starting-progress"
      />
      <div className={css.footer}>
        <span>
          The daemon is scanning its store; sessions will appear automatically when ready.
        </span>
        {summary.metaText && <span className={css.meta}>{summary.metaText}</span>}
      </div>
    </section>
  );
}

/** Compact startup bar and figures for the Start daemon button row, which names the stage. */
export function DaemonStartingInline({ progress }: { progress: StartupProgress }) {
  const p = normalizeStartupProgress(progress) ?? FALLBACK_PROGRESS;
  const summary = startupProgressSummary(p);
  const detail = [summary.countText, summary.metaText].filter(Boolean).join(' · ');
  return (
    <span className={css.inline} data-testid="daemon-starting-inline" data-stage={p.stage}>
      <progress
        className={`${css.track} ${css.inlineTrack}`}
        aria-label={summary.label}
        max={100}
        value={summary.indeterminate ? undefined : (summary.percent ?? undefined)}
      />
      {detail && <span className={css.figure}>{detail}</span>}
    </span>
  );
}
