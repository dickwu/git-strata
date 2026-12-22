'use client';

import { Alert, Button, Checkbox, Modal } from 'antd';
import { useState } from 'react';
import { asGuiError, inTauri, reason } from '@/lib/tauri';
import type { GuiError, UpdateCommandArgs, UpdateCommandResults, UpdateState } from '@/lib/types';
import { pendingPhase, type PendingPhase } from '@/lib/update';
import { PERMISSION_WAIT, pendingCopy, startupWait } from '@/lib/updateCopy';
import { BusyLine } from './BusyLine';
import { CliLink } from './CliLink';
import css from './UpdateDialog.module.css';

interface SchemaWarning {
  reviewId: string;
  target: number;
  from: number | null;
}

function readWarning(error: GuiError): SchemaWarning | null {
  if (
    reason(error) !== 'setup_schema_acknowledgement' ||
    !error.detail ||
    typeof error.detail !== 'object'
  ) {
    return null;
  }
  const detail = error.detail as {
    review_id?: unknown;
    target_schema?: unknown;
    from_schema?: unknown;
  };
  if (typeof detail.review_id !== 'string' || typeof detail.target_schema !== 'number') return null;
  return {
    reviewId: detail.review_id,
    target: detail.target_schema,
    from: typeof detail.from_schema === 'number' ? detail.from_schema : null,
  };
}

function progressText(state: UpdateState): string {
  switch (state.phase) {
    case 'starting_daemon':
      return 'Starting the daemon…';
    case 'waiting_daemon':
      return 'Waiting for the bundled daemon to answer…';
    case 'waiting_permission':
      return PERMISSION_WAIT;
    case 'waiting_startup':
      return startupWait(state.stage);
    default:
      return 'Preparing daemon setup…';
  }
}

export function SetupDaemon({
  onReady,
  pending: nativePending = false,
}: {
  onReady?: () => void;
  /** Native: a Setup waits for its Finish click (survives this panel remounting). */
  pending?: boolean;
} = {}) {
  const [busy, setBusy] = useState(false);
  const [state, setState] = useState<UpdateState>({ phase: 'idle' });
  const [error, setError] = useState<string | null>(null);
  const [warning, setWarning] = useState<SchemaWarning | null>(null);
  const [acknowledged, setAcknowledged] = useState(false);
  const [done, setDone] = useState(false);
  // The wait ended before the daemon was ready; the next click only re-verifies.
  const [pendingOn, setPendingOn] = useState<PendingPhase>();
  const pending = pendingOn !== undefined || nativePending;
  const pendingText = pendingCopy('setup', pendingOn);

  async function setup(review?: SchemaWarning) {
    setBusy(true);
    setError(null);
    setState({ phase: 'idle' });
    setWarning(null);
    try {
      if (!inTauri()) throw new Error('Open GIT STRATA to set up the daemon.');
      const { Channel, invoke } = await import('@tauri-apps/api/core');
      const onProgress = new Channel<UpdateState>();
      let ended: PendingPhase | undefined;
      onProgress.onmessage = (update) => {
        ended = pendingPhase(update);
        setState(update);
      };
      const args: UpdateCommandArgs['daemon_setup'] = {
        onProgress,
        schemaAcknowledgement: review?.target,
      };
      await invoke<UpdateCommandResults['daemon_setup']>('daemon_setup', {
        ...args,
        setupReviewId: review?.reviewId,
      });
      if (ended) {
        setPendingOn(ended);
        return;
      }
    } catch (cause) {
      const problem = asGuiError(cause);
      const migration = readWarning(problem);
      setWarning(migration);
      setAcknowledged(false);
      if (!migration && reason(problem) !== 'setup_cancelled') {
        setError(problem.message || 'Daemon setup failed.');
      }
      return;
    } finally {
      setBusy(false);
    }
    setWarning(null);
    setPendingOn(undefined);
    setDone(true);
    onReady?.();
  }

  return (
    <div className="setup-actions">
      {done ? (
        <>
          <output>The bundled daemon is running.</output>
          <CliLink />
        </>
      ) : (
        <Button loading={busy} onClick={() => void setup()}>
          {pending ? pendingText.action : 'Set up daemon'}
        </Button>
      )}
      {busy && <BusyLine>{progressText(state)}</BusyLine>}
      {pending && !busy && !done && (
        <Alert type="info" showIcon title={pendingText.title} description={pendingText.hint} />
      )}
      {error && <Alert type="error" showIcon title={error} />}
      <Modal
        title={<span className={css.title}>Confirm store upgrade</span>}
        open={warning !== null}
        destroyOnHidden
        okText="Set up daemon"
        cancelText="Cancel"
        okButtonProps={{ disabled: !acknowledged }}
        onCancel={() => {
          setWarning(null);
          setAcknowledged(false);
        }}
        onOk={() => {
          if (warning && acknowledged) void setup(warning);
        }}
      >
        {warning && (
          <div className={css.stack}>
            <p>
              {warning.from === null
                ? `The current store schema could not be verified. The daemon may upgrade the store to schema ${warning.target}.`
                : `The daemon will upgrade the store from schema ${warning.from} to schema ${warning.target}.`}
              {' The daemon writes a verified backup in '}
              <code className="inline-code">store/backups/</code>
              {
                ' before migrating. To use a version that cannot open the upgraded store, restore that backup by hand.'
              }
            </p>
            <Checkbox
              checked={acknowledged}
              disabled={busy}
              onChange={(event) => setAcknowledged(event.target.checked)}
            >
              I understand
            </Checkbox>
          </div>
        )}
      </Modal>
    </div>
  );
}
