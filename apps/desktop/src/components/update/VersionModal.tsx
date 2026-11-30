'use client';

import { Button, Descriptions, Modal } from 'antd';
import { duration, statusFacts } from '@/lib/daemonPanel';
import type { DaemonStatus } from '@/lib/types';
import { releaseNotesUrl } from '@/lib/update';
import { schemaRow, type VersionUpdate } from '@/lib/versionView';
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
  /** Present only when the app and the daemon differ and a restart is allowed. */
  onRestart?: () => void;
  onSettings: () => void;
  /** Whether an upgrade is available; omitted by callers that only show the facts. */
  update?: VersionUpdate;
  /** Start the existing confirm flow for the offered version. */
  onUpdate?: () => void;
  onCheck?: () => void;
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
  switch (update.kind) {
    case 'checking':
      return <output>Checking for updates…</output>;
    case 'in_progress':
      return <output>An update is in progress. Its window shows the steps.</output>;
    case 'up_to_date':
      return <span>Up to date</span>;
    case 'skipped':
      return <span>Update {update.version} is available, and you skipped it.</span>;
    case 'unchecked':
    case 'failed':
      return (
        <div className={css.stack}>
          <p role={update.kind === 'failed' ? 'alert' : undefined}>
            {update.kind === 'failed' ? "Couldn't check for updates." : 'Not checked yet.'}
          </p>
          {onCheck && (
            <div className={css.actions}>
              <Button onClick={onCheck}>
                {update.kind === 'failed' ? 'Check again' : 'Check now'}
              </Button>
            </div>
          )}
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
          {onUpdate && (
            <div className={css.actions}>
              <Button type="primary" onClick={onUpdate} data-testid="version-update">
                Update to {target.version}
              </Button>
            </div>
          )}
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
          <Button onClick={onRestart}>Restart daemon</Button>
        </div>
      )}
      <div>
        <Button type="link" size="small" onClick={onSettings} data-testid="version-settings">
          Update settings
        </Button>
      </div>
    </div>
  );
}

/** The window the status bar's version area opens. */
export function VersionModal({
  open,
  onClose,
  ...content
}: VersionContentProps & { open: boolean; onClose: () => void }) {
  return (
    <Modal title="Versions" open={open} onCancel={onClose} footer={null} destroyOnHidden>
      <VersionContent {...content} />
    </Modal>
  );
}
