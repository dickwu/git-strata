'use client';

import { useId, useState } from 'react';
import { Button, Modal } from 'antd';
import { bytes } from '@/lib/copy';
import { daemonCopy } from '@/lib/daemonCopy';
import { age, when, type StorageView } from '@/lib/daemonPanel';
import {
  gcBlocked,
  purgeView,
  reclaimView,
  type GcOutcome,
  type PurgeView,
  type ReclaimView,
} from '@/lib/gc';
import type { DaemonStatus, GcPreviewReply } from '@/lib/types';
import { CopyCommand } from '../CopyCommand';
import css from '../DaemonStatusModal.module.css';

const s = daemonCopy.storage;
const t = daemonCopy.gc;

/** gc's age floor (du.rs `TRASH_FLOOR`), for a dialog opened before any reply has named it. */
const FLOOR_SECS = 3600;

/** What the trash block needs to offer a gc (src/hooks/useGc.ts). */
export interface GcControl {
  /** The live daemon_status. */
  status: DaemonStatus | undefined;
  /** The daemon's dry run, once it has answered. */
  preview: GcPreviewReply | undefined;
  /** This app's own gc has not been answered yet. */
  running: boolean;
  /** How the last gc this app started ended. */
  outcome: GcOutcome | null;
  onRun: () => void;
}

function Unmeasured({ n }: { n: number }) {
  if (n === 0) return null;
  return (
    <p className={css.note}>
      {s.trashUnmeasured(n)} <code className="inline-code">git-strata du --refresh</code>.
    </p>
  );
}

/** `text` says how many; the paths are behind a disclosure, as plain text (G6). */
function Paths({ text, paths }: { text: (n: number) => string; paths: readonly string[] }) {
  if (paths.length === 0) return null;
  return (
    <div className={css.note}>
      {text(paths.length)}
      <details className={css.details}>
        <summary>{t.paths}</summary>
        <ul className={css.failed}>
          {paths.map((p) => (
            <li key={p} className="mono selectable">
              {p}
            </li>
          ))}
        </ul>
      </details>
    </div>
  );
}

/** What a gc would take and what it would leave; zero entries says only that none were reported. */
function Reclaim({ v }: { v: ReclaimView | null }) {
  if (!v) return <p className={css.note}>{s.trashUnavailable}</p>;
  if (v.eligible + v.young + v.refused.length === 0)
    return <p className={css.note}>{s.trashEmpty}</p>;
  const { size } = v;
  const min = size && size.min !== null ? bytes(size.min) : null;
  const estimate = size && t.size(min, bytes(size.max), when(size.asOf), v.refused.length > 0);
  return (
    <>
      {v.eligible > 0 && (
        <p className={css.lead}>
          {(v.exact ? t.eligible : t.old)(v.eligible, age(v.floorSecs))}
          {estimate && ` ${estimate}`}
        </p>
      )}
      {v.young > 0 && <p className={css.note}>{s.trashYoung(v.young, age(v.floorSecs))}</p>}
      <Paths text={t.refused} paths={v.refused} />
      <Unmeasured n={v.unmeasured} />
    </>
  );
}

/** How far the daemon is with deleting what gc took; nothing while it has had nothing to do. */
function Purge({ v, queued }: { v: PurgeView; queued: number | null }) {
  return (
    <>
      {v.pending > 0 && (
        <p className={css.lead} data-testid="gc-purge">
          {t.deleting(v.pending, queued === null ? null : bytes(queued))}
        </p>
      )}
      {v.entries + v.files > 0 && <p className={css.note}>{t.deleted(v.entries, v.files)}</p>}
      <Paths text={t.stuck} paths={v.stuck} />
      {v.error && <p className={`${css.note} selectable`}>{t.lastError(v.error)}</p>}
    </>
  );
}

function Outcome({ o }: { o: GcOutcome }) {
  return (
    <div className={css.gcOutcome} data-ok={o.ok} aria-live="polite">
      <div className={css.sub}>{t.result.at(when(new Date(o.at).toISOString()))}</div>
      <div className="selectable">{o.title}</div>
      {o.lines.length > 0 && (
        <ul className={css.failed}>
          {o.lines.map((line) => (
            <li key={line} className="selectable">
              {line}
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

/**
 * The confirm dialog's body (gui.md §5.5): what a gc does, in full. `blocked` is why it may not
 * run after all, when that changed while the dialog was open. Only a click runs it (G3).
 */
export function GcConfirm({
  floorSecs,
  blocked = null,
  onCancel,
  onRun,
}: {
  floorSecs: number;
  blocked?: string | null;
  onCancel: () => void;
  onRun: () => void;
}) {
  const d = t.dialog;
  return (
    <div className={css.confirm}>
      <p>{d.leftovers}</p>
      <p>{d.repos}</p>
      <p>{d.trash(age(floorSecs))}</p>
      <p className="muted">{d.automatic}</p>
      <div className="muted">
        {d.command} <CopyCommand command="git-strata gc" />
      </div>
      {blocked && <p aria-live="polite">{blocked}</p>}
      <div className={css.confirmFooter}>
        <Button onClick={onCancel}>{d.cancel}</Button>
        <Button type="primary" disabled={blocked !== null} onClick={onRun}>
          {t.run}
        </Button>
      </div>
    </div>
  );
}

function GcRun({ gc, floorSecs }: { gc: GcControl; floorSecs: number }) {
  const [asking, setAsking] = useState(false);
  const reasonId = useId();
  const why = gcBlocked(gc.status, gc.running);
  const reason = why && (gc.running && why.kind === 'running' ? t.running : t.blocked(why));
  const close = () => setAsking(false);
  return (
    <div className={css.gc}>
      <Button
        size="small"
        loading={gc.running}
        disabled={why !== null}
        aria-describedby={reason ? reasonId : undefined}
        data-testid="gc-run"
        onClick={() => setAsking(true)}
      >
        {t.run}…
      </Button>
      {reason && (
        <p id={reasonId} className={css.note}>
          {reason}
        </p>
      )}
      {gc.outcome && <Outcome o={gc.outcome} />}
      <Modal open={asking} onCancel={close} footer={null} width={520} destroyOnHidden title={t.run}>
        <GcConfirm
          floorSecs={floorSecs}
          blocked={reason}
          onCancel={close}
          onRun={() => {
            close();
            gc.onRun();
          }}
        />
      </Modal>
    </div>
  );
}

/**
 * The trash (design §2.3, gui.md §5.5). With `gc`: what a gc would take, how far the background
 * deletion is, and the button that runs one. Without (a daemon that lacks `gc.purge`): du's
 * counts and the command for a terminal.
 */
export function TrashBlock({ trash, gc }: { trash: StorageView['trash']; gc?: GcControl }) {
  if (gc) {
    const v = reclaimView(trash, gc.preview);
    const purge = purgeView(gc.status);
    return (
      <>
        <Reclaim v={v} />
        {purge && <Purge v={purge} queued={trash?.queued ?? null} />}
        <GcRun gc={gc} floorSecs={v?.floorSecs ?? FLOOR_SECS} />
      </>
    );
  }
  if (!trash) return null;
  if (trash.entries === 0) return <p className={css.note}>{s.trashEmpty}</p>;
  return (
    <>
      {trash.eligible > 0 && (
        <p className={css.note}>
          {s.trashEligible(trash.eligible, age(trash.floorSecs))}{' '}
          <code className="inline-code">{trash.gc}</code> {s.trashHuman}
        </p>
      )}
      {trash.young > 0 && (
        <p className={css.note}>{s.trashYoung(trash.young, age(trash.floorSecs))}</p>
      )}
      <Unmeasured n={trash.unmeasured} />
    </>
  );
}
