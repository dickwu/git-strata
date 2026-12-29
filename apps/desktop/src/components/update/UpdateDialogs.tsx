'use client';

import { useState, type ReactNode } from 'react';
import { App, Button, Checkbox, Modal, Progress } from 'antd';
import { useNow } from '@/hooks/useNow';
import { asGuiError, reason } from '@/lib/tauri';
import type {
  GuiError,
  InstallEligibility,
  StaleUpdate,
  UpdateState,
  UpdateTarget,
} from '@/lib/types';
import {
  canCancelUpdate,
  isActive,
  openReleaseUrl,
  pendingPhase,
  phaseKind,
  releaseNotesUrl,
  RELEASES_URL,
  SCHEMA_ACKNOWLEDGEMENT_REQUIRED,
  schemaWarning,
  type RestartStatus,
  type UpdateOperation,
} from '@/lib/update';
import { describeBlockers } from '@/lib/drainBlockers';
import { terminalText } from '@/lib/terminalText';
import {
  BREW_UPGRADE_COMMAND,
  DAEMON_LOG,
  DISCARD_STALE_UPDATE,
  manualUpdateIntro,
  operationErrorCopy,
  SKILL_COMMAND,
  pendingCopy,
  STALE_UPDATE_HINT,
  STALE_UPDATE_REASONS,
  staleUpdateCopy,
  updateCopy,
} from '@/lib/updateCopy';
import { CopyCommand } from '../CopyCommand';
import { Copyable, Facts, PathText, Row, Section } from '../Facts';
import facts from '../Facts.module.css';
import css from './UpdateDialog.module.css';

/** A release page link; `primary` draws it as the dialog's main button instead of a text link. */
export function ReleaseLink({
  url,
  children,
  primary,
  lead,
}: {
  url: string;
  children: ReactNode;
  primary?: boolean;
  /** The footer's left-hand link: it lines up with the text above it. */
  lead?: boolean;
}) {
  const { message } = App.useApp();
  return (
    <Button
      type={primary ? 'primary' : 'link'}
      className={primary ? undefined : lead ? `${css.link} ${css.lead}` : css.link}
      href={url}
      onClick={(e) => {
        e.preventDefault();
        void openReleaseUrl(url).catch(() => message.error("Couldn't open the release page"));
      }}
    >
      {children}
    </Button>
  );
}

interface ConfirmProps {
  appVersion?: string;
  daemonVersion?: string;
  liveSchema?: number;
  activeSessions?: number;
  target: UpdateTarget;
  eligibility?: InstallEligibility;
  missingDrain?: boolean;
  onOpenSetup?: () => void;
  onLater: () => void;
  onSkip: () => void;
  onUpdate: (schemaAcknowledgement?: number) => void;
}

/** Presentation of the native install preflight for a specific offer. */
export type { InstallEligibility } from '@/lib/types';

function manualDownloadUrl(target: UpdateTarget) {
  return target.manual_download_url
    ? diskImageUrl(target.version, target.manual_download_url)
    : undefined;
}

function diskImageUrl(target: string, reported: unknown) {
  const version = encodeURIComponent(target);
  const expected = `${RELEASES_URL}/download/v${version}/Git-Strata_${version}_arm64.dmg`;
  return reported === expected ? expected : RELEASES_URL;
}

export function DaemonRestartNotice() {
  return (
    <p>
      The daemon restarts once it is idle. This can take a few minutes. While it drains and
      restarts, writes get “busy, draining,” then agents that call git-strata get “daemon not
      running” and tell you. Hook checkpoints made then are not recorded.
    </p>
  );
}

function MigrationWarning({
  from,
  to,
  previousVersion,
  restart,
  acknowledged,
  onChange,
}: {
  from?: number;
  to: number;
  previousVersion?: string;
  restart?: boolean;
  acknowledged: boolean;
  onChange: (checked: boolean) => void;
}) {
  const action = restart ? 'Restarting the daemon' : 'This update';
  return (
    <div className={css.consent}>
      <p>
        {from === undefined
          ? `The current store schema is unknown. ${restart ? 'The daemon restart' : action} may upgrade it to schema ${to}.`
          : `${action} upgrades the store from schema ${from} to schema ${to}.`}{' '}
        Before upgrading the store, the daemon writes a verified backup to{' '}
        <code className="inline-code">store/backups/</code>. After a store upgrade,{' '}
        {previousVersion ?? 'the previous version'} cannot open the store. Going back means
        restoring the backup by hand.
      </p>
      <Checkbox checked={acknowledged} onChange={(e) => onChange(e.target.checked)}>
        I understand
      </Checkbox>
    </div>
  );
}

type SchemaAcknowledgementProps = {
  from?: number;
  to: number;
  previousVersion?: string;
  action: 'Update' | 'Restart daemon';
  laterText?: string;
  onLater: () => void;
  onConfirm: (acknowledgement: number) => void;
};

export function SchemaAcknowledgementContent({
  from,
  to,
  previousVersion,
  action,
  laterText = 'Later',
  onLater,
  onConfirm,
}: SchemaAcknowledgementProps) {
  const [acknowledged, setAcknowledged] = useState(false);
  return (
    <div className={css.stack}>
      <MigrationWarning
        from={from}
        to={to}
        previousVersion={previousVersion}
        restart={action === 'Restart daemon'}
        acknowledged={acknowledged}
        onChange={setAcknowledged}
      />
      <div className={css.footer}>
        <div className={css.actions}>
          <Button onClick={onLater}>{laterText}</Button>
          <Button
            type="primary"
            disabled={!acknowledged}
            onClick={() => {
              if (!acknowledged) return;
              setAcknowledged(false);
              onConfirm(to);
            }}
          >
            {action}
          </Button>
        </div>
      </div>
    </div>
  );
}

export function SchemaAcknowledgementDialog(props: SchemaAcknowledgementProps) {
  return (
    <Modal
      title={<span className={css.title}>Confirm store upgrade</span>}
      open
      footer={null}
      onCancel={props.onLater}
    >
      <SchemaAcknowledgementContent {...props} />
    </Modal>
  );
}

/** The native continuation owns the stopped transaction and consumes one decision. */
export interface CancelAfterStopConsent {
  id: string;
  from?: number;
  to: number;
  previousVersion?: string;
  decide: (acknowledgement: number | null) => void;
}

export function CancelAfterStopDialog({ consent }: { consent: CancelAfterStopConsent }) {
  return (
    <SchemaAcknowledgementDialog
      key={consent.id}
      from={consent.from}
      to={consent.to}
      previousVersion={consent.previousVersion}
      action="Restart daemon"
      laterText="Keep daemon stopped"
      onLater={() => consent.decide(null)}
      onConfirm={consent.decide}
    />
  );
}

export function ConfirmUpdateContent({
  appVersion,
  daemonVersion,
  liveSchema,
  activeSessions,
  target,
  eligibility,
  missingDrain,
  onOpenSetup,
  onLater,
  onSkip,
  onUpdate,
}: ConfirmProps) {
  const [acknowledged, setAcknowledged] = useState(false);
  const manual = manualDownloadUrl(target);
  const checked = eligibility?.version === target.version ? eligibility : undefined;
  if (manual) {
    return <ManualUpdate appVersion={appVersion} target={target} url={manual} onClose={onLater} />;
  }
  if (missingDrain || checked?.kind !== 'eligible') {
    const needsMove = !missingDrain && checked?.kind === 'move';
    const needsSetup = !missingDrain && checked?.kind === 'setup';
    let message: ReactNode =
      'GIT STRATA couldn’t verify that this update can be installed from the app.';
    if (missingDrain) {
      message = 'This daemon can’t be updated safely from the app.';
    } else if (needsMove) {
      message = 'Move the daemon into the app first.';
    } else if (needsSetup) {
      message = 'Set up the daemon first.';
    } else if (checked?.kind === 'refused') {
      const download =
        checked.manual_download_url && daemonVersion
          ? diskImageUrl(daemonVersion, checked.manual_download_url)
          : undefined;
      message = download ? (
        <>
          {checked.message} <ReleaseLink url={download}>Download the disk image</ReleaseLink>
        </>
      ) : (
        checked.message
      );
    }
    return (
      <div className={css.stack}>
        <p>{message}</p>
        <div className={css.footer}>
          <div className={css.actions}>
            <Button onClick={onLater}>Close</Button>
            {(needsMove || needsSetup) && onOpenSetup && (
              <Button type="primary" onClick={onOpenSetup}>
                Open Daemon panel
              </Button>
            )}
          </div>
        </div>
      </div>
    );
  }
  const schema = target.store_schema;
  const warn = schema !== undefined && schemaWarning(schema, liveSchema);
  const notesUrl = releaseNotesUrl(target);
  return (
    <div className={css.stack}>
      <Facts wide>
        <Row label="App">
          <span className="mono">
            {appVersion ?? '?'} → {target.version}
          </span>
        </Row>
        <Row label="Daemon">
          <span className="mono">
            {daemonVersion ?? '?'} → {target.version}
          </span>
        </Row>
        <Row label="Command-line tools">Follow the app</Row>
        <Row label="Active sessions">
          {activeSessions === undefined ? (
            <span className="muted">Unavailable</span>
          ) : (
            <span className={facts.figure}>{activeSessions}</span>
          )}
        </Row>
      </Facts>
      {target.notes && <pre className={css.notes}>{target.notes}</pre>}
      {notesUrl && <ReleaseLink url={notesUrl}>Release notes</ReleaseLink>}
      <DaemonRestartNotice />
      {warn && (
        <MigrationWarning
          from={liveSchema}
          to={schema}
          previousVersion={appVersion}
          acknowledged={acknowledged}
          onChange={setAcknowledged}
        />
      )}
      <div className={css.footer}>
        <Button type="text" className={css.lead} onClick={onSkip}>
          Skip this version
        </Button>
        <div className={css.actions}>
          <Button onClick={onLater}>Later</Button>
          <Button
            type="primary"
            disabled={warn && !acknowledged}
            onClick={() => onUpdate(warn && acknowledged ? schema : undefined)}
          >
            Update
          </Button>
        </div>
      </div>
    </div>
  );
}

/** The by-hand update: why, then the steps, with Homebrew and the disk image. */
function ManualUpdate({
  appVersion,
  target,
  url,
  onClose,
}: {
  appVersion?: string;
  target: UpdateTarget;
  url: string;
  onClose: () => void;
}) {
  const notesUrl = releaseNotesUrl(target);
  const reason = target.manual_reason?.trim() || undefined;
  return (
    <div className={css.stack} data-testid="manual-update">
      <p>
        {manualUpdateIntro({
          appVersion,
          minUpdatableFrom: target.min_updatable_from,
          reason,
        })}
      </p>
      <ol className={css.steps}>
        <li>Quit GIT STRATA from its menu-bar icon. Leave the daemon running.</li>
        <li>
          Install {target.version} one of two ways:
          <ul>
            <li>
              Homebrew:
              <div className={css.command}>
                <CopyCommand command={BREW_UPGRADE_COMMAND} />
              </div>
            </li>
            <li>
              Disk image: download it and drag GIT STRATA into Applications, replacing the old copy.
            </li>
          </ul>
        </li>
        <li>
          Open GIT STRATA and choose <strong>Restart daemon</strong> when it asks, so the new daemon
          takes over.
        </li>
      </ol>
      <div className={css.footer}>
        {notesUrl && (
          <ReleaseLink url={notesUrl} lead>
            Release notes
          </ReleaseLink>
        )}
        <div className={css.actions}>
          <Button onClick={onClose}>Close</Button>
          <ReleaseLink url={url} primary>
            {url === RELEASES_URL ? 'Find the disk image on GitHub' : 'Download the disk image'}
          </ReleaseLink>
        </div>
      </div>
    </div>
  );
}

export function ConfirmUpdateDialog(props: ConfirmProps) {
  return (
    <Modal
      title={<span className={css.title}>Update GIT STRATA to {props.target.version}</span>}
      open
      destroyOnHidden
      footer={null}
      onCancel={props.onLater}
    >
      <ConfirmUpdateContent
        key={`${props.target.version}:${props.target.store_schema}:${props.liveSchema}`}
        {...props}
      />
    </Modal>
  );
}

function DrainWork({ state }: { state: Extract<UpdateState, { phase: 'draining' }> }) {
  // Passes and queue places appear only in `blockers`; requests and lock holds have their own lists.
  const tasks = (state.blockers ?? []).filter(
    (b) => b.kind === 'background_pass' || b.kind === 'session_queue'
  );
  const listed = state.inflight.length > 0 || state.background.length > 0 || tasks.length > 0;
  if (!listed && !state.hidden) return null;
  return (
    <div className={css.work}>
      {listed && (
        <dl>
          {state.inflight.length > 0 && (
            <>
              <dt>Requests in progress</dt>
              {state.inflight.map((job, i) => (
                <dd key={i}>
                  {[job.method, job.repo, job.session].filter(Boolean).join(' · ')}
                  {job.phase === 'confirming' &&
                    ' · Waiting for someone to answer a Touch ID prompt'}
                </dd>
              ))}
            </>
          )}
          {state.background.length > 0 && (
            <>
              <dt>Background work</dt>
              {state.background.map((job, i) => (
                <dd key={i}>{[job.method, job.repo, job.session].filter(Boolean).join(' · ')}</dd>
              ))}
            </>
          )}
          {tasks.length > 0 && (
            <>
              <dt>Daemon tasks</dt>
              <dd>{describeBlockers(tasks)}</dd>
            </>
          )}
        </dl>
      )}
      {state.hidden && <p>The daemon reports work this version can&apos;t list.</p>}
    </div>
  );
}

/** The bundled CLI result, rendered as plain text. */
export function SkillOutput({ output, error }: { output: string; error?: boolean }) {
  const fallback = error ? "Couldn't update the git-strata skill" : 'git-strata skill updated';
  return (
    <pre className={css.notes} role={error ? 'alert' : 'status'}>
      {terminalText(output) || fallback}
    </pre>
  );
}

export interface RecoveryActions {
  start?: () => void;
  rollback?: { version: string; run: () => void };
  /** Discard stale update: offered by native code only when nothing is in flight on the daemon side. */
  discard?: StaleUpdate & { run: () => void; pending?: boolean; error?: GuiError };
}

type ProgressProps = {
  state: UpdateState;
  appVersion?: string;
  operation: UpdateOperation | null;
  restartStatus?: RestartStatus;
  slowStop?: boolean;
  cancelPending?: boolean;
  cancelError?: GuiError;
  onKeepWaiting: () => void;
  onCancel?: () => void;
  onRetry?: () => void;
  /** The retry button's text; "Retry" by default. */
  retryLabel?: string;
  onClose?: () => void;
  /** Supplied only when native code verified the job and rollback eligibility. */
  recovery?: RecoveryActions;
  updateSkill?: () => Promise<string>;
};

export function UpdateProgressContent({
  state,
  appVersion,
  operation,
  restartStatus,
  slowStop,
  cancelPending,
  cancelError,
  onKeepWaiting,
  onCancel,
  onRetry,
  retryLabel,
  onClose,
  recovery,
  updateSkill,
}: ProgressProps) {
  const { message } = App.useApp();
  const [skillRunning, setSkillRunning] = useState(false);
  const [skillResult, setSkillResult] = useState<{ output: string; error?: boolean }>();
  const failure = operation?.error ?? state.operation_error;
  const reasons = [
    state.phase === 'daemon_failed' ? state.reason : null,
    failure ? reason(failure) : null,
  ];
  const stale = reasons.some((r) => r !== null && STALE_UPDATE_REASONS.includes(r))
    ? recovery?.discard
    : undefined;
  const error = stale
    ? staleUpdateCopy(stale)
    : ((operation ? operationErrorCopy(operation) : undefined) ?? state.operation_error?.message);
  const manualUrl =
    operation?.target && operation.error && reason(operation.error) === 'below_min_updatable_from'
      ? diskImageUrl(
          operation.target.version,
          (operation.error.detail as { url?: unknown } | null)?.url
        )
      : undefined;
  const expired = restartStatus === 'expired';
  const failed =
    error ||
    expired ||
    state.phase === 'not_starting' ||
    state.phase === 'daemon_failed' ||
    state.phase === 'restore_failed' ||
    state.phase === 'cancel_blocked' ||
    state.phase === 'bootout_failed' ||
    state.phase === 'fence_uncertain' ||
    state.phase === 'install_failed_unchanged' ||
    state.phase === 'restored';
  const diagnostics =
    state.phase === 'daemon_failed' ||
    state.phase === 'not_starting' ||
    state.phase === 'bootout_failed' ||
    state.phase === 'install_failed_unchanged' ||
    state.phase === 'restore_failed' ||
    state.phase === 'fence_uncertain';
  const manualDmg =
    !stale &&
    (state.phase === 'daemon_failed' ||
      state.phase === 'restore_failed' ||
      state.phase === 'cancel_blocked');
  const canCancel =
    !error &&
    onCancel &&
    canCancelUpdate(state) &&
    (state.phase === 'draining' || state.phase === 'downloading' || slowStop);
  // A slow breathing dot while the update is moving and nothing has failed.
  const working = !failed && isActive(state);
  const pending = pendingPhase(state);
  const hasActions = Boolean(
    diagnostics || // covers daemon_failed, where the recovery buttons show
    stale ||
    (slowStop && !cancelPending) ||
    canCancel ||
    onClose ||
    onRetry
  );
  return (
    <div className={css.stack} data-phase={state.phase}>
      <p
        role={failed ? 'alert' : 'status'}
        className={failed ? css.error : working ? css.line : undefined}
      >
        {working && <span className={css.pulse} aria-hidden />}
        {error ??
          (expired
            ? 'The daemon didn’t respond within the restart window'
            : slowStop
              ? 'The daemon is taking long to stop'
              : updateCopy(state, appVersion, operation?.target?.version, operation?.kind))}
      </p>
      {stale && <p>{STALE_UPDATE_HINT}</p>}
      {stale?.error && (
        <p role="alert" className={css.error}>
          {stale.error.message}
        </p>
      )}
      {operation?.stopDetail?.close_error != null && (
        <pre className={css.notes}>{JSON.stringify(operation.stopDetail.close_error, null, 2)}</pre>
      )}
      {(expired || restartStatus === 'unknown') && state.phase !== 'waiting_startup' && (
        <p>You can close this dialog while GIT STRATA continues checking the restart.</p>
      )}
      {state.phase === 'downloading' && state.pct != null && !error && (
        <Progress percent={state.pct} showInfo={false} />
      )}
      {state.phase === 'draining' && <DrainWork state={state} />}
      {cancelPending && isActive(state) && <output>Cancelling…</output>}
      {cancelError && (
        <p role="alert" className={css.error}>
          {cancelError.message}
        </p>
      )}
      {state.phase === 'relaunching' && <p>Open GIT STRATA again if it does not reopen.</p>}
      {state.phase === 'waiting_permission' && (
        <p>Allow access in System Settings → Privacy &amp; Security → Files and Folders.</p>
      )}
      {state.phase === 'waiting_startup' && (
        <p>
          A large store can take several minutes. You can close this dialog while the daemon starts.
        </p>
      )}
      {pending && <p>{pendingCopy('restart', pending).hint}</p>}
      {state.phase === 'daemon_failed' && !stale && (
        <>
          <p>{state.reason}</p>
          <p>
            Store migration errors are shown in the Daemon panel. Verified backups are in{' '}
            <code className="inline-code">store/backups/</code>.
          </p>
        </>
      )}
      {state.phase === 'fence_uncertain' && (
        <p>
          The daemon’s launch agent may still be disabled. Copy diagnostics before seeking recovery
          help.
        </p>
      )}
      {diagnostics && (
        <Facts>
          <Row label="Daemon log">
            <Copyable copy={DAEMON_LOG} label="Copy daemon log path">
              <PathText path={DAEMON_LOG} />
            </Copyable>
          </Row>
        </Facts>
      )}
      {manualDmg && (
        <p>
          Download a matching or newer disk image from{' '}
          <ReleaseLink url={RELEASES_URL}>GitHub releases</ReleaseLink> and reinstall GIT STRATA.
        </p>
      )}
      {manualUrl && (
        <ReleaseLink url={manualUrl}>
          {manualUrl === RELEASES_URL ? 'Find the disk image on GitHub' : 'Download the disk image'}
        </ReleaseLink>
      )}
      {state.phase === 'done' && operation?.kind !== 'restart' && (
        <div className={css.group}>
          <p>Installed copies of the git-strata skill update automatically by default.</p>
          {updateSkill ? (
            <Button
              loading={skillRunning}
              onClick={async () => {
                setSkillRunning(true);
                setSkillResult(undefined);
                try {
                  setSkillResult({ output: await updateSkill() });
                } catch (error) {
                  setSkillResult({ output: asGuiError(error).message, error: true });
                } finally {
                  setSkillRunning(false);
                }
              }}
            >
              Update git-strata skill
            </Button>
          ) : (
            <p>Update the git-strata skill from Terminal.</p>
          )}
          <CopyCommand command={SKILL_COMMAND} />
          {skillResult && <SkillOutput {...skillResult} />}
        </div>
      )}
      {hasActions && (
        <div className={css.footer}>
          <div className={css.actions}>
            {diagnostics && (
              <Button
                onClick={async () => {
                  const failure = state.phase === 'daemon_failed' ? state.reason : state.phase;
                  try {
                    await navigator.clipboard.writeText(
                      [
                        updateCopy(state, appVersion, operation?.target?.version, operation?.kind),
                        `App ${appVersion ?? '?'}`,
                        failure,
                        DAEMON_LOG,
                      ].join('\n')
                    );
                    message.success('Diagnostics copied');
                  } catch {
                    message.error("Couldn't copy diagnostics");
                  }
                }}
              >
                Copy diagnostics
              </Button>
            )}
            {state.phase === 'daemon_failed' && recovery?.start && (
              <Button onClick={recovery.start}>Start daemon</Button>
            )}
            {state.phase === 'daemon_failed' && recovery?.rollback && (
              <Button onClick={recovery.rollback.run}>
                Roll back to {recovery.rollback.version}
              </Button>
            )}
            {stale && (
              <Button
                loading={stale.pending}
                onClick={stale.run}
                data-testid="discard-stale-update"
              >
                {DISCARD_STALE_UPDATE}
              </Button>
            )}
            {slowStop && !cancelPending && <Button onClick={onKeepWaiting}>Keep waiting</Button>}
            {canCancel && (
              <Button onClick={onCancel} disabled={cancelPending}>
                Cancel
              </Button>
            )}
            {onClose && <Button onClick={onClose}>Close</Button>}
            {onRetry && (
              <Button type="primary" onClick={onRetry}>
                {retryLabel ?? 'Retry'}
              </Button>
            )}
          </div>
        </div>
      )}
    </div>
  );
}

export function canDismissUpdateProgress(
  state: UpdateState,
  operation: UpdateOperation | null,
  restartStatus: RestartStatus
) {
  if (
    restartStatus === 'expired' ||
    restartStatus === 'unknown' ||
    state.phase === 'waiting_permission' ||
    state.phase === 'waiting_startup' ||
    pendingPhase(state) ||
    // Unknown: nothing on the card can move it on.
    !phaseKind[state.phase]
  ) {
    return true;
  }
  return !operation?.running && (operation !== null || !isActive(state));
}

export function UpdateProgressDialog({
  state,
  since,
  operation,
  restartStatus,
  appVersion,
  cancelPending,
  cancelError,
  onDismiss,
  onCancel,
  onRetry,
  retryLabel,
  recovery,
  updateSkill,
}: {
  state: UpdateState;
  since: number;
  operation: UpdateOperation | null;
  restartStatus: RestartStatus;
  appVersion?: string;
  cancelPending: boolean;
  cancelError?: GuiError;
  onDismiss: () => void;
  onCancel: () => void;
  onRetry?: () => void;
  retryLabel?: string;
  recovery?: RecoveryActions;
  updateSkill?: () => Promise<string>;
}) {
  const now = useNow(1000);
  const [waitedUntil, setWaitedUntil] = useState(0);
  const slowStop =
    state.phase === 'stopping' &&
    !operation?.error &&
    (operation?.stopDetail?.slow === true || now >= since + 120_000) &&
    now >= waitedUntil;
  const canClose = canDismissUpdateProgress(state, operation, restartStatus);
  return (
    <Modal
      open
      title={
        <span className={css.title}>
          {operation?.kind === 'restart' ? 'Restart daemon' : 'GIT STRATA update'}
        </span>
      }
      closable={canClose}
      keyboard={canClose}
      mask={{ closable: false }}
      onCancel={canClose ? onDismiss : undefined}
      footer={null}
    >
      <UpdateProgressContent
        state={state}
        appVersion={appVersion}
        operation={operation}
        restartStatus={restartStatus}
        slowStop={slowStop}
        cancelPending={cancelPending}
        cancelError={cancelError}
        onKeepWaiting={() => setWaitedUntil(Date.now() + 120_000)}
        onCancel={onCancel}
        onRetry={canClose ? onRetry : undefined}
        retryLabel={retryLabel}
        onClose={canClose ? onDismiss : undefined}
        recovery={canClose ? recovery : undefined}
        updateSkill={canClose ? updateSkill : undefined}
      />
    </Modal>
  );
}

export function OpenAtLoginContent({
  enabled,
  saving,
  error,
  onEnabledChange,
}: {
  enabled?: boolean;
  saving?: boolean;
  error?: string;
  onEnabledChange?: (enabled: boolean) => void;
}) {
  return (
    <Section title="General">
      <div className={css.setting}>
        <Checkbox
          checked={enabled ?? false}
          disabled={!onEnabledChange || saving}
          onChange={(e) => onEnabledChange?.(e.target.checked)}
          data-testid="open-at-login"
        >
          Open at login
        </Checkbox>
        <p className={`${css.caption} ${css.help}`}>
          Start GIT STRATA in the menu bar when you log in, without opening the window. The daemon
          stays available after a restart.
        </p>
        <SavingLine saving={saving} error={error} />
      </div>
    </Section>
  );
}

/** The line under a setting's help: why a save failed, or that it is under way. */
function SavingLine({ saving, error }: { saving?: boolean; error?: string }) {
  if (error) {
    return (
      <p role="alert" className={`${css.caption} ${css.error}`}>
        {error}
      </p>
    );
  }
  return saving ? (
    <output className={`${css.caption} ${css.help}`}>Saving preference…</output>
  ) : null;
}

/** The Updates section and the footer, side by side: the parent `.stack` spaces them. */
export function UpdateSettingsContent({
  state,
  automatic,
  saving,
  error,
  onAutomaticChange,
  onCheck,
  onUpdate,
}: {
  state: UpdateState;
  automatic?: boolean;
  saving?: boolean;
  error?: string;
  onAutomaticChange?: (enabled: boolean) => void;
  onCheck: () => void;
  onUpdate?: () => void;
}) {
  return (
    <>
      <Section title="Updates">
        <div className={css.setting}>
          <Checkbox
            checked={automatic ?? true}
            disabled={!onAutomaticChange || saving}
            onChange={(e) => onAutomaticChange?.(e.target.checked)}
          >
            Check for updates automatically
          </Checkbox>
          <p className={`${css.caption} ${css.help}`}>
            Update checks make one HTTPS request to GitHub. GitHub receives your IP address and the
            updater’s User-Agent. GIT STRATA collects no telemetry.
          </p>
          <SavingLine saving={saving} error={error} />
        </div>
        {state.phase !== 'idle' && (
          <p
            role={state.phase === 'check_failed' ? 'alert' : 'status'}
            className={state.phase === 'check_failed' ? css.error : undefined}
          >
            {state.phase === 'available'
              ? `Update ${state.target.version} is available.`
              : updateCopy(state)}
          </p>
        )}
      </Section>
      <div className={css.footer}>
        <div className={css.actions}>
          <Button loading={state.phase === 'checking'} onClick={onCheck}>
            Check for updates
          </Button>
          {state.phase === 'available' && onUpdate && (
            <Button type="primary" onClick={onUpdate}>
              {updateCopy(state)}
            </Button>
          )}
        </div>
      </div>
    </>
  );
}

export function retryableDownload(operation: UpdateOperation | null): boolean {
  return Boolean(
    operation?.error &&
    reason(operation.error) !== 'update_disabled' &&
    reason(operation.error) !== 'below_min_updatable_from' &&
    reason(operation.error) !== SCHEMA_ACKNOWLEDGEMENT_REQUIRED &&
    (operation.state.phase === 'downloading' || operation.state.phase === 'verifying_bundle')
  );
}
