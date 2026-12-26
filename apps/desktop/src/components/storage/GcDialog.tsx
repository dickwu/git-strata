'use client';

import { Button, Modal } from 'antd';
import { daemonCopy } from '@/lib/daemonCopy';
import { age } from '@/lib/daemonPanel';
import { CopyCommand } from '../CopyCommand';
import css from '../DaemonStatusModal.module.css';

const t = daemonCopy.gc;

/** gc's age floor (du.rs `TRASH_FLOOR`), for a dialog opened before any reply has named it. */
const FLOOR_SECS = 3600;

interface Confirm {
  floorSecs?: number;
  /** Why no gc may start now, which can change while the dialog is open. */
  blocked: string | null;
  onCancel: () => void;
  onRun: () => void;
}

/** The dialog's body (gui.md §5.5): what a gc does, in full. Only a click runs it (G3). */
export function GcConfirm({ floorSecs = FLOOR_SECS, blocked, onCancel, onRun }: Confirm) {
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

export interface GcDialogProps extends Confirm {
  open: boolean;
}

/**
 * Asks before a gc. It belongs to the status bar and not to the trash block that opens it: a
 * window drops the block while the daemon does not answer, and would close the dialog with it.
 */
export function GcDialog({ open, ...confirm }: GcDialogProps) {
  return (
    <Modal
      open={open}
      onCancel={confirm.onCancel}
      footer={null}
      width={520}
      destroyOnHidden
      title={t.run}
    >
      <GcConfirm {...confirm} />
    </Modal>
  );
}
