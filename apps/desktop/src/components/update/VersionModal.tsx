'use client';

import { useEffect, useRef } from 'react';
import { Button, Modal } from 'antd';
import { duration, statusFacts } from '@/lib/daemonPanel';
import type { DaemonStatus } from '@/lib/types';
import { releaseNotesUrl } from '@/lib/update';
import { DISCARD_STALE_UPDATE, STALE_UPDATE_HINT, staleUpdateCopy } from '@/lib/updateCopy';
import type { RecoveryActions } from './UpdateDialogs';
import {
  schemaRow,
  shouldRecheckOnOpen,
  upToDateLabel,
  type VersionUpdate,
} from '@/lib/versionView';
import { Copyable, Entries, Facts, PathText, Row, Section } from '../Facts';
import { ReleaseLink } from './UpdateDialogs';
import shared from '../Facts.module.css';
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
  /** An unfinished update this app can no longer finish, with Discard stale update. */
  staleUpdate?: RecoveryActions['discard'];
}

/** The manual check, in the footer: every state but an update in progress has it. */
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
    <Button loading={checking} disabled={checking} onClick={onCheck} data-testid="version-check">
      {label}
    </Button>
  );
}

/** The upgrade state in words; for an offer, also its notes, link and schema change. */
function UpdateStatus({ update, liveSchema }: { update: VersionUpdate; liveSchema?: number }) {
  switch (update.kind) {
    case 'checking':
      return <output>Checking for updates…</output>;
    case 'in_progress':
      return <output>An update is in progress. Its window shows the steps.</output>;
    case 'up_to_date':
      return <span>{upToDateLabel(update)}</span>;
    case 'skipped':
      return <span>Update {update.version} is available, and you skipped it.</span>;
    case 'unchecked':
    case 'failed':
      return (
        <p role={update.kind === 'failed' ? 'alert' : undefined}>
          {update.kind === 'failed'
            ? update.error
              ? `Couldn't check for updates. ${update.error}`
              : "Couldn't check for updates."
            : 'Not checked yet.'}
        </p>
      );
    case 'available': {
      const { target } = update;
      const notes = releaseNotesUrl(target);
      const { upgradeTo } = schemaRow(liveSchema, target);
      return (
        <>
          <p>
            <strong>Update {target.version} is available.</strong>
          </p>
          {target.notes && <pre className={css.notes}>{target.notes}</pre>}
          {notes && <ReleaseLink url={notes}>Release notes</ReleaseLink>}
          {upgradeTo !== undefined && (
            <p>
              {liveSchema === undefined
                ? `This update upgrades the store to schema ${upgradeTo}.`
                : `This update upgrades the store from schema ${liveSchema} to schema ${upgradeTo}.`}
            </p>
          )}
        </>
      );
    }
  }
}

/**
 * The version modal's body: the facts in groups (Components, Running daemon, Install), the
 * update status, and one footer row with every action. Nothing else of the daemon status (no
 * warnings, storage or setup actions); those stay in the daemon modal.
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
  staleUpdate,
}: VersionContentProps) {
  const facts = status ? statusFacts(status, now) : null;
  const pid = restarting ? null : (facts?.pid ?? null);
  const uptime = restarting ? null : (facts?.uptimeMs ?? null);
  const dash = <span className="muted">—</span>;
  const missing = <span className="muted">Not reported</span>;
  return (
    <div className={css.versions}>
      <Section title="Components">
        <Facts>
          <Row label="App">
            <span className="mono">{appVersion ?? '?'}</span>
          </Row>
          <Row label="Daemon">
            {restarting ? (
              'Restarting…'
            ) : (
              <span className="mono">
                {facts?.version ?? '?'}
                {facts?.version && facts.api !== null && ` (api ${facts.api})`}
              </span>
            )}
          </Row>
          <Row label="Store schema">
            {status?.store_schema !== undefined ? (
              <span className="mono">{status.store_schema}</span>
            ) : (
              missing
            )}
          </Row>
        </Facts>
      </Section>
      <Section title="Running daemon">
        <Facts>
          <Row label="PID">
            {pid !== null ? (
              <Copyable copy={String(pid)} label="Copy PID">
                <span className="mono">{pid}</span>
              </Copyable>
            ) : (
              dash
            )}
          </Row>
          <Row label="Uptime">
            {uptime !== null ? <span className={shared.figure}>{duration(uptime)}</span> : dash}
          </Row>
        </Facts>
      </Section>
      <Section title="Install">
        <Facts>
          <Row label="Daemon program">
            {program ? (
              <Copyable copy={program} label="Copy daemon program path">
                <PathText path={program} />
              </Copyable>
            ) : (
              missing
            )}
          </Row>
          <Row label="CLI on PATH">
            {cli?.length ? (
              <Entries>
                {cli.map(({ path, label }) => (
                  <Copyable key={path} copy={path} label={`Copy ${path}`}>
                    <PathText path={path} /> · {label}
                  </Copyable>
                ))}
              </Entries>
            ) : (
              missing
            )}
          </Row>
        </Facts>
      </Section>
      {(update || staleUpdate) && (
        <Section title="Update">
          <div className={css.status}>
            {staleUpdate ? (
              <>
                <p role="alert">{staleUpdateCopy(staleUpdate)}</p>
                <p>{STALE_UPDATE_HINT}</p>
                {staleUpdate.error && <p role="alert">{staleUpdate.error.message}</p>}
              </>
            ) : (
              update && <UpdateStatus update={update} liveSchema={status?.store_schema} />
            )}
          </div>
        </Section>
      )}
      <div className={css.footer}>
        <Button
          type="link"
          size="small"
          className={css.settings}
          onClick={onSettings}
          data-testid="version-settings"
        >
          Settings
        </Button>
        <div className={css.actions}>
          {staleUpdate && (
            <Button
              loading={staleUpdate.pending}
              onClick={staleUpdate.run}
              data-testid="version-discard-stale"
            >
              {DISCARD_STALE_UPDATE}
            </Button>
          )}
          {onRestart && !restarting && <Button onClick={onRestart}>{restartLabel}</Button>}
          {update && <CheckButton update={update} onCheck={onCheck} />}
          {update?.kind === 'available' && onUpdate && (
            <Button type="primary" onClick={onUpdate} data-testid="version-update">
              Update to {update.target.version}
            </Button>
          )}
        </div>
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
    <Modal
      title={<span className={css.title}>Versions</span>}
      open={open}
      onCancel={onClose}
      footer={null}
      width={620}
      destroyOnHidden
    >
      <VersionContent {...content} />
    </Modal>
  );
}
