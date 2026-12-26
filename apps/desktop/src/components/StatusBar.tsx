'use client';

import { useEffect, useState, type ReactNode } from 'react';
import { CloseOutlined, UnorderedListOutlined } from '@ant-design/icons';
import { Tooltip } from 'antd';
import { useQueryClient, type UseQueryResult } from '@tanstack/react-query';
import { useGc } from '@/hooks/useGc';
import { copy } from '@/lib/copy';
import { parseStartupProgress, startupProgressToBarRow } from '@/lib/startupProgress';
import { useDu } from '@/lib/queries';
import {
  capChips,
  observeDaemonStart,
  observeScanRun,
  retainsReply,
  statusBarModel,
  type Chip,
  type ChipTarget,
  type DaemonStart,
  type StatusBarInput,
  type StatusBarModel,
  type SpaceLevel,
} from '@/lib/statusBar';
import { progressView, type ProgressView } from '@/lib/progressRows';
import { asGuiError, call, reason } from '@/lib/tauri';
import { pendingCopy } from '@/lib/updateCopy';
import { restartOffer, versionUpdateView } from '@/lib/versionView';
import type { DaemonStatus, DepsList, StatusReply, UpdateTarget } from '@/lib/types';
import {
  isActive,
  isExpectedDaemonRestartError,
  restartingDaemon,
  useAppVersion,
  useUpdates,
} from '@/lib/update';
import { DaemonStatusModal, type DaemonModalLanding } from './DaemonStatusModal';
import { ThemeSwitch } from './ThemeSwitch';
import { UpdateControls, type UpdateDialog } from './update/UpdateControls';
import type {
  CancelAfterStopConsent,
  InstallEligibility,
  RecoveryActions,
} from './update/UpdateDialogs';
import { GcDialog } from './storage/GcDialog';
import { StoragePanel } from './storage/StoragePanel';
import { VersionModal, type VersionDetails } from './update/VersionModal';
import css from './StatusBar.module.css';

/** A section of the daemon status modal that a click can open at. */
export type ModalSection = DaemonModalLanding;

const s = copy.statusBar;

export interface StatusBarHandlers {
  /** Open the daemon status modal, at `section` when one is given. */
  onOpen: (section?: ModalSection) => void;
  /** Open the version modal (and nothing else). */
  onVersions: () => void;
  /** Open the storage panel (the disk-free item). */
  onStorage: () => void;
  /** Show what waits for a person: the Waiting list on the Sessions screen. */
  onWaiting: () => void;
  onSession: (id: string) => void;
}

/** Follow a chip's target (design §3.5). A chip without one opens the modal, which lists every chip. */
export function followTarget(target: ChipTarget | undefined, h: StatusBarHandlers): void {
  if (target?.kind === 'waiting') h.onWaiting();
  else if (target?.kind === 'session') h.onSession(target.session);
  else h.onOpen(target?.section);
}

type DaemonHealth = NonNullable<StatusBarInput['health']> & {
  dataUpdatedAt: number;
  errorUpdatedAt: number;
  acceptErrors?: number;
  lastTimeoutAt?: number;
};

/** Consume each query completion once; joined refusals extend only an observed timeout. */
export function observeDaemonHealth(
  previous: DaemonHealth,
  status: Pick<UseQueryResult<DaemonStatus>, 'data' | 'dataUpdatedAt' | 'error' | 'errorUpdatedAt'>
): DaemonHealth {
  if (
    previous.dataUpdatedAt === status.dataUpdatedAt &&
    previous.errorUpdatedAt === status.errorUpdatedAt
  )
    return previous;
  const next = {
    ...previous,
    dataUpdatedAt: status.dataUpdatedAt,
    errorUpdatedAt: status.errorUpdatedAt,
  };
  if (status.data !== undefined && status.dataUpdatedAt !== previous.dataUpdatedAt) {
    next.timeouts = 0;
    next.lastTimeoutAt = undefined;
    next.lastOkAt = status.dataUpdatedAt;
    next.prevAcceptErrors = previous.acceptErrors;
    const counter = status.data.fds?.accept_errors;
    next.acceptErrors =
      typeof counter === 'number' && Number.isFinite(counter) ? counter : undefined;
  }
  if (status.error != null && status.errorUpdatedAt !== previous.errorUpdatedAt) {
    const error = asGuiError(status.error);
    const why = reason(error);
    if (
      (why === 'daemon_timeout' ||
        (why === 'request_in_flight' && next.lastTimeoutAt !== undefined)) &&
      (next.lastTimeoutAt === undefined || status.errorUpdatedAt - next.lastTimeoutAt >= 4000)
    ) {
      next.timeouts++;
      next.lastTimeoutAt = status.errorUpdatedAt;
    } else if (error.code === 'Busy' && why === 'too_many_open_files') {
      next.timeouts = 0;
      next.lastTimeoutAt = undefined;
    }
  }
  return next;
}

function action(target: ChipTarget | undefined): string {
  if (target?.kind === 'waiting') return s.show.waiting;
  if (target?.kind === 'session') return s.openSession(target.session);
  return s.show[target?.section ?? 'daemon'];
}

/** Visible label plus freshness or error detail, for hover and the accessible name. */
export function triggerCopy(daemon: StatusBarModel['daemon']): string {
  if (!daemon.detail) return daemon.label;
  // Details sometimes already end in a period; the accessible name appends ". Show …".
  return `${daemon.label} · ${daemon.detail.replace(/\.+$/, '')}`;
}

function triggerTip(daemon: StatusBarModel['daemon']) {
  return (
    <div className={css.tip}>
      <div className={css.tipHead}>{daemon.label}</div>
      {daemon.detail && <div>{daemon.detail}</div>}
    </div>
  );
}

/** The full text (the chip may be cut short) and the model's explanation; plain text (G6). */
function chipTip(chip: Chip) {
  return (
    <div className={css.tip}>
      <div className={css.tipHead}>{chip.text}</div>
      {chip.tooltip && <div>{chip.tooltip}</div>}
    </div>
  );
}

function chipButton(chip: Chip, h: StatusBarHandlers) {
  const dialog = chip.target === undefined || chip.target.kind === 'modal';
  const versions = chip.id === 'version';
  return (
    <Tooltip key={chip.id} title={chipTip(chip)} placement="top" mouseEnterDelay={0.35}>
      <button
        type="button"
        className={css.chip}
        data-sev={chip.sev}
        data-chip={chip.id}
        aria-haspopup={dialog ? 'dialog' : undefined}
        aria-label={s.label(chip.text, versions ? 'Show versions' : action(chip.target))}
        onClick={() => (versions ? h.onVersions() : followTarget(chip.target, h))}
      >
        <span className={css.mark} aria-hidden />
        <span className={css.text}>{chip.text}</span>
      </button>
    </Tooltip>
  );
}

/** Drop the size-scan chip while the progress bar shows the scan (it says the same, with a bar). */
export function withoutScanChip(
  model: StatusBarModel,
  progress: ProgressView | null
): StatusBarModel {
  if (progress?.row.kind !== 'du_scan') return model;
  return {
    ...model,
    ...capChips([...model.chips, ...model.overflow].filter((chip) => chip.id !== 'scan')),
  };
}

/**
 * The progress bar (gui.md "Progress bar"): one row by priority, its figure or elapsed time,
 * "+N" for the rest and, for the size scan on a daemon with `du.cancel`, a Cancel button.
 */
export function ProgressItem({
  progress,
  onOpen,
  onCancel,
  cancelling,
  cancelError,
}: {
  progress: ProgressView;
  onOpen: () => void;
  onCancel?: () => void;
  cancelling?: boolean;
  cancelError?: string | null;
}) {
  const { label, detail, percent, more, others, cancel } = progress;
  const text = detail ? `${label} · ${detail}` : label;
  return (
    <div className={css.progress} data-testid="status-progress" data-kind={progress.row.kind}>
      <Tooltip
        title={
          <div className={css.tip}>
            <div className={css.tipHead}>{text}</div>
            {more > 0 && <div>Also running: {others.join(', ')}</div>}
            {cancelError && <div>{cancelError}</div>}
          </div>
        }
        placement="top"
        mouseEnterDelay={0.35}
      >
        <button
          type="button"
          className={css.progressButton}
          aria-haspopup="dialog"
          aria-label={s.label(text, s.show.scan)}
          onClick={onOpen}
        >
          <span className={css.progressLabel}>{label}</span>
          <progress
            className={css.progressTrack}
            aria-label={label}
            max={100}
            value={percent ?? undefined}
          />
          {detail && <span className={css.progressDetail}>{detail}</span>}
          {more > 0 && <span className={css.progressMore}>+{more}</span>}
        </button>
      </Tooltip>
      {cancel && onCancel && (
        <Tooltip
          title="Stop this size scan. Figures already measured stay."
          placement="top"
          mouseEnterDelay={0.35}
        >
          <button
            type="button"
            className={css.progressCancel}
            onClick={onCancel}
            disabled={cancelling}
            aria-label={cancelling ? 'Cancelling the size scan' : 'Cancel the size scan'}
            data-testid="status-progress-cancel"
          >
            <CloseOutlined aria-hidden="true" />
            <span>{cancelling ? 'Cancelling…' : 'Cancel'}</span>
          </button>
        </Tooltip>
      )}
    </div>
  );
}

interface Versions {
  app?: string;
  daemon?: string;
  restarting: boolean;
  independentError?: boolean;
}

/** Replace the drift chip with a restart action and refill the visible slots when it is suppressed. */
export function versionedStatusBar(model: StatusBarModel, versions: Versions): StatusBarModel {
  const chips = [...model.chips, ...model.overflow];
  const index = chips.findIndex((chip) => chip.id === 'version');
  const remaining = chips.filter((chip) => chip.id !== 'version');
  if (
    !versions.restarting &&
    versions.app &&
    versions.daemon &&
    versions.app !== versions.daemon &&
    (model.daemon.state === 'up' || index >= 0)
  ) {
    const chip: Chip = {
      id: 'version',
      sev: 'amber',
      rank: 4,
      text: 'Restart daemon',
      tooltip: `App ${versions.app} · daemon ${versions.daemon}`,
      target: { kind: 'modal', section: 'daemon' },
    };
    if (index < 0) remaining.push(chip);
    else remaining.splice(index, 0, chip);
  }
  return {
    ...model,
    ...capChips(remaining),
    daemon:
      versions.restarting && !versions.independentError
        ? { state: 'pending', label: copy.daemon.restarting, detail: null }
        : model.daemon,
  };
}

/**
 * The bar itself, from a finished model (design §3.5): daemon trigger, at most three chips and
 * "+N", then the right-hand facts and the theme switch. No hooks and no state, so tests render
 * it from hand-built models. The chips area takes the free width, so the right side stays put
 * when chips come and go. A healthy trigger (`state === 'up'`) is only the status dot; its
 * label and freshness sit in the tooltip and accessible name. Other states keep the
 * short label in the bar so they are not missed.
 */
export function StatusBarView({
  model,
  versions,
  offer,
  onUpdate,
  updateDisabled,
  progress,
  onCancelProgress,
  cancelling,
  cancelError,
  children,
  ...h
}: StatusBarHandlers & {
  model: StatusBarModel;
  /** The progress bar's row (src/lib/progressRows.ts), or null when nothing long runs. */
  progress?: ProgressView | null;
  onCancelProgress?: () => void;
  cancelling?: boolean;
  cancelError?: string | null;
  versions?: Versions;
  offer?: UpdateTarget;
  onUpdate?: () => void;
  updateDisabled?: boolean;
  /** Rendered last inside the footer (the modal). */
  children?: ReactNode;
}) {
  const { daemon, chips, overflow, right } = model;
  const app = versions?.app ?? '?';
  const daemonVersion = versions?.daemon ?? '?';
  const restarting = versions?.restarting === true;
  const plannedOutage = restarting && daemon.label === copy.daemon.restarting;
  const drift = Boolean(versions?.app && versions.daemon && versions.app !== versions.daemon);
  const pair = `App ${app} · daemon ${restarting ? 'restarting…' : daemonVersion}`;
  const update = offer && `Update to ${offer.version}`;
  const sessionCount = right.sessions === null ? null : copy.status.sessions(right.sessions);
  return (
    <footer className={`statusbar ${css.bar}`} role="status">
      <Tooltip title={triggerTip(daemon)} placement="top" mouseEnterDelay={0.35}>
        <button
          type="button"
          className={css.trigger}
          onClick={() => h.onOpen()}
          aria-haspopup="dialog"
          aria-label={s.label(triggerCopy(daemon), s.show.daemon)}
          data-testid="daemon-trigger"
          data-restarting={plannedOutage || undefined}
        >
          <span className="dot" data-state={daemon.state} aria-hidden />
          {daemon.state !== 'up' && !plannedOutage && (
            <span className={css.name}>{daemon.label}</span>
          )}
        </button>
      </Tooltip>
      {progress && (
        <ProgressItem
          progress={progress}
          onOpen={() => h.onOpen(progress.row.kind === 'du_scan' ? 'scan' : undefined)}
          onCancel={onCancelProgress}
          cancelling={cancelling}
          cancelError={cancelError}
        />
      )}
      <div className={css.chips} data-testid="status-chips">
        {chips.map((c) => chipButton(c, h))}
        {overflow.length > 0 && (
          <Tooltip
            title={
              <ul className={css.tipList}>
                {overflow.map((c) => (
                  <li key={c.id}>{c.text}</li>
                ))}
              </ul>
            }
            placement="top"
            mouseEnterDelay={0.35}
          >
            <button
              type="button"
              className={css.more}
              aria-haspopup="dialog"
              aria-label={s.moreLabel(overflow.length)}
              onClick={() => h.onOpen()}
              data-testid="status-more"
            >
              {s.more(overflow.length)}
            </button>
          </Tooltip>
        )}
      </div>
      <div className={css.right}>
        {versions && (
          <Tooltip
            title={
              <div className={css.tip}>
                <div className={css.tipHead}>{pair}</div>
                {daemon.state === 'up' && !restarting && !versions.daemon && (
                  <div>This daemon does not report its version</div>
                )}
              </div>
            }
            placement="top"
            mouseEnterDelay={0.35}
            trigger={['hover', 'focus']}
          >
            <button
              type="button"
              className={`${css.trigger} ${css.version}`}
              data-sev={restarting ? 'blue' : drift ? 'amber' : 'muted'}
              data-testid="status-version"
              aria-haspopup="dialog"
              aria-label={s.label(pair, 'Show versions')}
              onClick={h.onVersions}
            >
              <span className={css.versionFull}>{pair}</span>
              {!restarting && (
                <>
                  <span className={css.versionShort}>
                    {versions.app && versions.app === versions.daemon
                      ? app
                      : `${app} · ${daemonVersion}`}
                  </span>
                  <span className={css.versionApp}>
                    {drift && <span className={css.driftDot} aria-hidden="true" />}
                    {app}
                  </span>
                </>
              )}
            </button>
          </Tooltip>
        )}
        {update && (
          <Tooltip
            title={update}
            placement="top"
            mouseEnterDelay={0.35}
            trigger={['hover', 'focus']}
          >
            <button
              type="button"
              className={css.update}
              aria-haspopup="dialog"
              aria-label={update}
              data-testid="status-update"
              disabled={updateDisabled}
              onClick={onUpdate}
            >
              <span className={css.updateText}>{update}</span>
              <span className={css.updateArrow} aria-hidden="true">
                ↑
              </span>
            </button>
          </Tooltip>
        )}
        {right.free && (
          <Tooltip
            title={right.free.text}
            placement="top"
            mouseEnterDelay={0.35}
            trigger={['hover', 'focus']}
          >
            <button
              type="button"
              className={`${css.trigger} ${css.free}`}
              data-sev={right.free.sev}
              aria-haspopup="dialog"
              aria-label={s.label(right.free.text, s.show.volume)}
              onClick={h.onStorage}
              data-testid="status-free"
            >
              <span className={css.freeText}>{right.free.text}</span>
            </button>
          </Tooltip>
        )}
        {right.saved && (
          <Tooltip title={right.saved.tooltip} placement="top" mouseEnterDelay={0.35}>
            <button
              type="button"
              className={`${css.trigger} ${css.saved}`}
              aria-haspopup="dialog"
              aria-label={s.label(right.saved.text, s.show.storage)}
              onClick={() => h.onOpen('storage')}
              data-testid="status-saved"
            >
              {right.saved.text}
            </button>
          </Tooltip>
        )}
        {sessionCount !== null && (
          <>
            <span className={css.sessionsFull}>{sessionCount}</span>
            <Tooltip title={sessionCount} placement="top" mouseEnterDelay={0.35}>
              <span className={css.sessionsShort}>
                <UnorderedListOutlined aria-hidden="true" />
                <span aria-hidden="true">{right.sessions}</span>
                <span className="sr-only">{sessionCount}</span>
              </span>
            </Tooltip>
          </>
        )}
        <ThemeSwitch />
      </div>
      {children}
    </footer>
  );
}

const SKIP_KEY = 'git-strata.skip-update-version';

function skippedUpdate(): string | null {
  try {
    return typeof window === 'undefined' ? null : window.localStorage.getItem(SKIP_KEY);
  } catch {
    return null;
  }
}

/** Matches the tray's lifecycle count. A done mark does not close a session. */
export function activeSessionCount({ sessions }: StatusReply): number {
  return sessions.filter(({ status }) => status.state === 'Active' || status.state === 'Creating')
    .length;
}

/**
 * The bottom bar (S1): builds the model from the replies the app already polls, re-reads the
 * clock every 5 s for elapsed times, and owns the daemon status modal.
 */
export function StatusBar({
  status,
  sessions,
  deps,
  onWaiting,
  onSession,
  installEligibility,
  versionDetails,
  setupActions,
  recovery,
  updateSkill,
  cancelConsent,
}: {
  status: UseQueryResult<DaemonStatus>;
  sessions: UseQueryResult<StatusReply>;
  deps: DepsList | undefined;
  onWaiting: () => void;
  onSession: (id: string) => void;
  installEligibility?: InstallEligibility;
  versionDetails?: VersionDetails;
  /** Move / Set up / Install CLI buttons that apply now; undefined when none does. */
  setupActions?: ReactNode;
  recovery?: RecoveryActions;
  updateSkill?: () => Promise<string>;
  cancelConsent?: CancelAfterStopConsent;
}) {
  const [now, setNow] = useState(() => Date.now());
  const [spaceLevel, setSpaceLevel] = useState<SpaceLevel>('muted');
  const [health, setHealth] = useState<DaemonHealth>({
    timeouts: 0,
    lastOkAt: 0,
    dataUpdatedAt: 0,
    errorUpdatedAt: 0,
  });
  // Adjust only when the query completes, before rendering its model. No extra effect or poll.
  const observedHealth = observeDaemonHealth(health, status);
  if (observedHealth !== health) setHealth(observedHealth);
  const [scanSince, setScanSince] = useState<number | undefined>(undefined);
  const observedScan = observeScanRun(scanSince, status.data, status.dataUpdatedAt);
  if (observedScan !== scanSince) setScanSince(observedScan);
  const [daemonStart, setDaemonStart] = useState<DaemonStart | undefined>(undefined);
  const observedStart = observeDaemonStart(daemonStart, status.data);
  if (observedStart !== daemonStart) setDaemonStart(observedStart);
  // null while closed; otherwise the section the click asked for (none: the top).
  const [modal, setModal] = useState<{ section?: ModalSection } | null>(null);
  const [versionOpen, setVersionOpen] = useState(false);
  const [storageOpen, setStorageOpen] = useState(false);
  const [updateDialog, setUpdateDialog] = useState<UpdateDialog | null>(null);
  const [skipped, setSkipped] = useState(skippedUpdate);
  const [cancelling, setCancelling] = useState(false);
  const [cancelError, setCancelError] = useState<string | null>(null);
  const queryClient = useQueryClient();
  const appVersion = useAppVersion();
  const snapshot = useUpdates((state) => state.snapshot);
  const lastCheck = useUpdates((state) => state.lastCheck);
  const checkedAt = useUpdates((state) => state.checkedAt);
  const checkError = useUpdates((state) => state.checkError);
  const check = useUpdates((state) => state.check);
  const restart = useUpdates((state) => state.restart);
  const checking = lastCheck?.phase === 'checking';
  const hasOperation = useUpdates((state) => state.operation !== null);
  const busy = hasOperation || checking || isActive(snapshot);
  const restarting = useUpdates(restartingDaemon);
  const latestOffer = snapshot.phase === 'available' ? snapshot.target : snapshot.latest_offer;
  const offer = latestOffer?.version !== skipped ? latestOffer : undefined;
  useEffect(() => {
    const t = setInterval(() => setNow(Date.now()), 5000);
    return () => clearInterval(t);
  }, []);
  // Live only while the last daemon_status answered.
  const live = status.isSuccess || (status.data !== undefined && !status.isError);
  // du answers from the daemon's cache (daemon.md §5.12); the same key the daemon screen polls.
  const du = useDu(live ? 60_000 : false);
  const open = modal !== null || storageOpen;
  const gc = useGc({ status: status.data, live, du: du.data, open });
  // The ticker lags a reply that arrived since its last tick; that reply's time has passed.
  const at = Math.max(now, status.dataUpdatedAt);
  const daemon = {
    pending: status.isPending,
    data: status.data,
    error: status.isError ? status.error : null,
    updatedAt: status.dataUpdatedAt,
  };
  const baseModel = statusBarModel(
    {
      daemon,
      sessions: sessions.data,
      sessionsUpdatedAt: sessions.dataUpdatedAt,
      deps,
      health: observedHealth,
      // A du reply cached from before the daemon went away is not shown (as before).
      du: live ? du.data : undefined,
      scanSince: observedScan,
      daemonRestarted: observedStart?.restarted === true,
    },
    at,
    spaceLevel
  );
  const current = live || retainsReply(daemon, at, observedHealth) ? status.data : undefined;
  const restartAction = restartOffer({
    busy,
    live,
    appVersion,
    daemonVersion: current?.version,
    restartPending: snapshot.restart_pending,
  });
  const independentError = status.isError && !isExpectedDaemonRestartError(status.error);
  const versions = { app: appVersion, daemon: current?.version, restarting, independentError };
  const startupProg = status.isError ? parseStartupProgress(status.error) : null;
  const progress =
    progressView(live ? status.data : undefined, snapshot, at) ??
    (startupProg ? startupProgressToBarRow(startupProg) : null);
  const model = versionedStatusBar(withoutScanChip(baseModel, progress), versions);
  const cancelScan = async () => {
    setCancelling(true);
    setCancelError(null);
    try {
      await call('du_cancel');
    } catch (e) {
      setCancelError(`Couldn't cancel the size scan: ${asGuiError(e).message}`);
    } finally {
      setCancelling(false);
      void queryClient.invalidateQueries({ queryKey: ['daemonStatus'] });
      void queryClient.invalidateQueries({ queryKey: ['du'] });
    }
  };
  if (model.spaceLevel !== undefined && model.spaceLevel !== spaceLevel)
    setSpaceLevel(model.spaceLevel);
  return (
    <>
      <StatusBarView
        model={model}
        versions={versions}
        offer={offer}
        updateDisabled={busy}
        onUpdate={busy ? undefined : () => setVersionOpen(true)}
        progress={progress}
        onCancelProgress={() => void cancelScan()}
        cancelling={cancelling}
        cancelError={cancelError}
        onOpen={(section) => setModal({ section })}
        onVersions={() => setVersionOpen(true)}
        onStorage={() => setStorageOpen(true)}
        onWaiting={onWaiting}
        onSession={onSession}
      >
        <DaemonStatusModal
          open={modal !== null}
          onClose={() => setModal(null)}
          section={modal?.section}
          chips={[...model.chips, ...model.overflow]}
          daemon={model.daemon}
          status={status}
          du={du}
          sessions={sessions.data}
          now={at}
          restarting={restarting}
          setup={restarting ? undefined : setupActions}
          gc={live ? gc?.control : undefined}
        />
        <StoragePanel
          open={storageOpen}
          onClose={() => setStorageOpen(false)}
          status={status}
          du={du}
          now={at}
          restarting={restarting}
          gc={live ? gc?.control : undefined}
        />
        {gc && <GcDialog {...gc.dialog} />}
        <VersionModal
          {...versionDetails}
          staleUpdate={recovery?.discard}
          open={versionOpen}
          onClose={() => setVersionOpen(false)}
          appVersion={appVersion}
          status={current}
          now={at}
          restarting={restarting}
          onRestart={
            restartAction === 'finish'
              ? () => {
                  // Finishing only re-checks the pending restart; no second restart.
                  setVersionOpen(false);
                  void restart();
                }
              : restartAction === 'restart'
                ? () => {
                    setVersionOpen(false);
                    setUpdateDialog('restart');
                  }
                : undefined
          }
          restartLabel={restartAction === 'finish' ? pendingCopy('restart').action : undefined}
          onSettings={() => {
            setVersionOpen(false);
            setUpdateDialog('settings');
          }}
          update={versionUpdateView({
            snapshot,
            lastCheck,
            hasOperation,
            offer,
            appVersion,
            checkedAt,
            checkError,
          })}
          onUpdate={() => {
            setVersionOpen(false);
            setUpdateDialog('confirm');
          }}
          onCheck={() => void check()}
          checkedAt={checkedAt}
        />
      </StatusBarView>
      <UpdateControls
        dialog={updateDialog}
        onDialog={setUpdateDialog}
        appVersion={appVersion}
        daemon={live ? status.data : undefined}
        activeSessions={sessions.isSuccess ? activeSessionCount(sessions.data) : undefined}
        offer={offer}
        eligibility={installEligibility}
        onOpenSetup={() => {
          setUpdateDialog(null);
          setModal({ section: 'setup' });
        }}
        recovery={recovery}
        updateSkill={updateSkill}
        cancelConsent={cancelConsent}
        onSkip={(version) => {
          setSkipped(version);
          try {
            window.localStorage.setItem(SKIP_KEY, version);
          } catch {
            // The version remains skipped for this app window.
          }
        }}
      />
    </>
  );
}
