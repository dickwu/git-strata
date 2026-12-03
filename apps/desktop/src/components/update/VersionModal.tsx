'use client';

import { useEffect, useRef } from 'react';
import { Button, Descriptions, Modal } from 'antd';
import { duration, statusFacts } from '@/lib/daemonPanel';
import type { DaemonStatus } from '@/lib/types';
import { releaseNotesUrl } from '@/lib/update';
import {
  schemaRow,
  shouldRecheckOnOpen,
  upToDateLabel,
  type VersionUpdate,
} from '@/lib/versionView';
import { ReleaseLink } from './UpdateDialogs';
import css from './UpdateDialog.module.css';

interface CliLink {
  path: string;
  label: 'this app' | `Homebrew formula ${string}` | 'other';
}

/** Verified program and link data from the native update state. */
export interface VersionDetails {
  program?: string;
  cli?: readonly CliLink[];
}

export interface VersionContentProps extends VersionDetails {
  appVersion?: string;
  status?: DaemonStatus;
  now: number;
  restarting: boolean;
  /** Present only when the app and the daemon differ and a restart is allowed, or a restart waits for its Finish click. */
  onRestart?: () => void;
  /** The action's label: `Restart daemon` unless a permission-pending restart is finished. */
  restartLabel?: string;
  onSettings: () => void;
  /** Whether an upgrade is available; omitted by callers that only show the facts. */
  update?: VersionUpdate;
  /** Start the existing confirm flow for the offered version. */
  onUpdate?: () => void;
  onCheck?: () => void;
}

/** The manual check already used for "not checked" and "failed"; also shown when up to date or an offer is present. */
function CheckButton({ update, onCheck }: { update: VersionUpdate; onCheck?: () => void }) {
  if (!onCheck || update.kind === 'in_progress') return null;
  const checking = update.kind === 'checking';
  const label =
    update.kind === 'failed'
      ? 'Check again'
      : update.kind === 'unchecked'
        ? 'Check now'
        : 'Check for updates';
  return (
    <div className={css.actions}>
      <Button loading={checking} disabled={checking} onClick={onCheck} data-testid="version-check">
        {label}
      </Button>
    </div>
  );
}

/** One line (and, for an offer, a link and the Update button) for the upgrade state. */
function UpdateStatus({
  update,
  liveSchema,
  onUpdate,
  onCheck,
}: {
  update: VersionUpdate;
  liveSchema?: number;
  onUpdate?: () => void;
  onCheck?: () => void;
}) {
  const check = <CheckButton update={update} onCheck={onCheck} />;
  switch (update.kind) {
    case 'checking':
      return (
        <div className={css.stack}>
          <output>Checking for updates…</output>
          {check}
        </div>
      );
    case 'in_progress':
      return <output>An update is in progress. Its window shows the steps.</output>;
    case 'up_to_date':
      return (
        <div className={css.stack}>
          <span>{upToDateLabel(update)}</span>
          {check}
        </div>
      );
    case 'skipped':
      return (
        <div className={css.stack}>
          <span>Update {update.version} is available, and you skipped it.</span>
          {check}
        </div>
      );
    case 'unchecked':
    case 'failed':
      return (
        <div className={css.stack}>
          <p role={update.kind === 'failed' ? 'alert' : undefined}>
            {update.kind === 'failed'
              ? update.error
                ? `Couldn't check for updates. ${update.error}`
                : "Couldn't check for updates."
              : 'Not checked yet.'}
          </p>
          {check}
        </div>
      );
    case 'available': {
      const { target } = update;
      const notes = releaseNotesUrl(target);
      const { upgradeTo } = schemaRow(liveSchema, target);
      return (
        <div className={css.stack}>
          <p>
            <strong>Update {target.version} is available.</strong>
          </p>
          {target.notes && <pre className={css.notes}>{target.notes}</pre>}
          {notes && <ReleaseLink url={notes}>Release notes</ReleaseLink>}
          {upgradeTo !== undefined && (
            <p>
              {liveSchema === undefined
                ? `This update upgrades the data store to schema ${upgradeTo}.`
                : `This update upgrades the data store from schema ${liveSchema} to ${upgradeTo}.`}
            </p>
          )}
          <div className={css.actions}>
            {onUpdate && (
              <Button type="primary" onClick={onUpdate} data-testid="version-update">
                Update to {target.version}
              </Button>
            )}
          </div>
          {check}
        </div>
      );
    }
  }
}

/**
 * The version modal's body: App, Daemon, PID, uptime, daemon program and the CLI on PATH. Nothing
 * else of the daemon status (no warnings, storage or setup actions); those stay in the daemon modal.
 */
export function VersionContent({
  appVersion,
  status,
  now,
  restarting,
  program,
  cli,
  onRestart,
  restartLabel = 'Restart daemon',
  onSettings,
  update,
  onUpdate,
  onCheck,
}: VersionContentProps) {
  const facts = status ? statusFacts(status, now) : null;
  const daemon = restarting ? 'Restarting…' : (facts?.version ?? '?');
  const uptime = facts?.uptimeMs;
  return (
    <div className={css.stack}>
      <Descriptions
        size="small"
        column={1}
        items={[
          { key: 'app', label: 'App', children: <span className="mono">{appVersion ?? '?'}</span> },
          {
            key: 'daemon',
            label: 'Daemon',
            children: (
              <span className="mono">
                {daemon}
                {!restarting && facts?.version && facts.api !== null && ` (api ${facts.api})`}
              </span>
            ),
          },
          { key: 'pid', label: 'PID', children: restarting ? '—' : (facts?.pid ?? '—') },
          {
            key: 'uptime',
            label: 'Uptime',
            children: !restarting && uptime != null ? duration(uptime) : '—',
          },
          {
            key: 'program',
            label: 'Daemon program',
            children: program ? (
              <span className="mono">{program}</span>
            ) : (
              <span className="muted">Not reported</span>
            ),
          },
          {
            key: 'cli',
            label: 'CLI on PATH',
            children: cli?.length ? (
              cli.map(({ path, label }) => (
                <div key={path}>
                  <code>{path}</code> · {label}
                </div>
              ))
            ) : (
              <span className="muted">Not reported</span>
            ),
          },
          {
            key: 'schema',
            label: 'Store schema',
            children:
              status?.store_schema !== undefined ? (
                <span className="mono">{status.store_schema}</span>
              ) : (
                <span className="muted">Not reported</span>
              ),
          },
          ...(update
            ? [
                {
                  key: 'update',
                  label: 'Update',
                  children: (
                    <UpdateStatus
                      update={update}
                      liveSchema={status?.store_schema}
                      onUpdate={onUpdate}
                      onCheck={onCheck}
                    />
                  ),
                },
              ]
            : []),
        ]}
      />
      {onRestart && !restarting && (
        <div className={css.actions}>
          <Button onClick={onRestart}>{restartLabel}</Button>
        </div>
      )}
      <div>
        <Button type="link" size="small" onClick={onSettings} data-testid="version-settings">
          Settings
        </Button>
      </div>
    </div>
  );
}

/** The window the status bar's version area opens. */
export function VersionModal({
  open,
  onClose,
  checkedAt,
  ...content
}: VersionContentProps & { open: boolean; onClose: () => void; checkedAt?: number }) {
  const { onCheck, update } = content;
  const checkedThisOpen = useRef(false);
  useEffect(() => {
    if (!open) {
      checkedThisOpen.current = false;
      return;
    }
    if (checkedThisOpen.current || !onCheck) return;
    if (update?.kind === 'checking' || update?.kind === 'in_progress') return;
    if (!shouldRecheckOnOpen(checkedAt, Date.now())) return;
    checkedThisOpen.current = true;
    onCheck();
  }, [open, onCheck, update?.kind, checkedAt]);
  return (
    <Modal title="Versions" open={open} onCancel={onClose} footer={null} destroyOnHidden>
      <VersionContent {...content} />
    </Modal>
  );
}
