import { drainErrorCopy, drainingText } from './drainBlockers';
import { reason } from './tauri';
import type { UpdateState } from './types';
import { SCHEMA_ACKNOWLEDGEMENT_REQUIRED, type PendingPhase, type UpdateOperation } from './update';

export const DAEMON_LOG = '~/Library/Application Support/git-strata/daemon.err.log';
export const SKILL_COMMAND = 'npx skills update git-strata -g';

export function updateCopy(
  state: UpdateState,
  appVersion?: string,
  targetVersion?: string,
  kind: UpdateOperation['kind'] = 'install'
): string {
  switch (state.phase) {
    case 'idle':
      return 'Check for updates';
    case 'checking':
      return 'Checking for updates…';
    case 'up_to_date':
      return 'GIT STRATA is up to date';
    case 'available':
      return `Update to ${state.target.version}`;
    case 'check_failed':
      return "Couldn't check for updates";
    case 'confirming':
      return 'Checking update requirements…';
    case 'downloading': {
      const name = targetVersion ?? 'the update';
      const sizes = downloadSizes(state.received, state.total);
      if (state.pct == null && !sizes) return `Downloading ${name}…`;
      if (state.pct != null && sizes) return `Downloading ${name} · ${state.pct}% (${sizes})`;
      if (state.pct != null) return `Downloading ${name} · ${state.pct}%`;
      return `Downloading ${name}…`;
    }
    case 'verifying_bundle':
      return 'Verifying the downloaded app…';
    case 'draining':
      return drainingText(state) ?? 'Waiting for the daemon to finish its work…';
    case 'stopping':
    case 'stop_detail':
      return 'Waiting for the daemon to stop…';
    case 'installing':
      return 'Installing the update…';
    case 'starting_daemon':
      return 'Starting the daemon…';
    case 'relaunching':
      return 'Reopening GIT STRATA…';
    case 'reconciling':
      return 'Finishing the update…';
    case 'waiting_daemon':
      return 'Waiting for the daemon to respond…';
    case 'done':
      return kind === 'restart'
        ? 'Daemon restarted'
        : `Updated to ${targetVersion ?? appVersion ?? 'the new version'}`;
    case 'daemon_failed':
      return kind === 'restart'
        ? "Daemon didn't come back after the restart"
        : "Daemon didn't come back after the update";
    case 'waiting_permission':
      return PERMISSION_WAIT;
    case 'permission_pending':
      return 'The daemon is waiting for macOS permission (Files and Folders)';
    case 'waiting_startup':
      return startupWait(state.stage);
    case 'startup_pending':
      return `The daemon is still starting${state.stage ? `: ${state.stage}` : ''}`;
    case 'cancelled':
      return kind === 'restart' ? 'Restart cancelled' : 'Update cancelled';
    case 'not_starting':
      return 'Nothing installed; the daemon is not starting';
    case 'install_failed_unchanged':
    case 'bootout_failed':
      return `Update failed; still on ${appVersion ?? 'the previous version'}`;
    case 'restored':
      return `Update failed; restored ${state.from}`;
    case 'restore_failed':
      return 'GIT STRATA could not restore itself';
    case 'cancel_blocked':
      return 'Install a matching or newer GIT STRATA';
    case 'fence_uncertain':
      return 'Could not confirm the daemon stopped';
    // Not in a release: updatePhaseContract.test.ts compares the phases of both sides.
    default:
      return `Unknown step (${(state as { phase: string }).phase})`;
  }
}

/** The Homebrew command for a by-hand update of the app. */
export const BREW_UPGRADE_COMMAND = 'brew upgrade --cask dickwu/tap/git-strata-desktop';

/** The short form, for an error line: why there is no in-app update. */
export const MANUAL_UPDATE_SHORT =
  'This version can’t install the update itself. Install it by hand';

/**
 * The opening of the by-hand dialog: what cannot happen and why. `reason` is
 * the feed's plain-text `manual_reason`, rendered as text, never as markup.
 */
export function manualUpdateIntro({
  appVersion,
  minUpdatableFrom,
  reason,
}: {
  appVersion?: string;
  minUpdatableFrom?: string;
  reason?: string;
}): string {
  const who = appVersion ? `GIT STRATA ${appVersion}` : 'This version of GIT STRATA';
  const parts = [`${who} can’t install this update from inside the app.`];
  if (reason) parts.push(reason);
  if (minUpdatableFrom) {
    parts.push(
      `In-app updates start at ${minUpdatableFrom}, so this one update has to be installed by hand.`
    );
  } else {
    parts.push('This one update has to be installed by hand.');
  }
  parts.push('Your sessions, store and settings are not touched.');
  return parts.join(' ');
}

export function operationErrorCopy(operation: UpdateOperation): string | undefined {
  const error = operation.error;
  if (!error) return undefined;
  const why = reason(error);
  if (why === 'below_min_updatable_from') return MANUAL_UPDATE_SHORT;
  if (why === 'update_handoff_unrecorded') return handoffUnrecordedCopy(error.detail);
  const drained = drainErrorCopy(error);
  if (drained !== null) return drained;
  if (
    why !== SCHEMA_ACKNOWLEDGEMENT_REQUIRED &&
    (operation.state.phase === 'downloading' || operation.state.phase === 'verifying_bundle')
  ) {
    return `Couldn't download ${operation.target?.version ?? 'the update'} (${error.message})`;
  }
  return (
    error.message ||
    (operation.kind === 'restart' ? "Couldn't restart the daemon" : "Couldn't install the update")
  );
}

/**
 * A rollback whose daemon handoff could not be saved: the earlier app is not
 * reopened, since without that record it would start a stopped daemon again.
 */
function handoffUnrecordedCopy(detail: unknown): string {
  const from =
    detail && typeof detail === 'object' && typeof (detail as { from?: unknown }).from === 'string'
      ? (detail as { from: string }).from
      : undefined;
  const app = from ? `GIT STRATA ${from}` : 'the earlier version';
  return (
    `The rollback to ${app} is not finished: GIT STRATA couldn’t save the daemon handoff, ` +
    `so ${app} was not reopened. Check that ~/Library/Application Support has free space ` +
    `and can be written to, then roll back again.`
  );
}

function downloadSizes(received?: number | null, total?: number | null): string | undefined {
  if (received == null || total == null || total <= 0) return undefined;
  return `${formatMb(received)} of ${formatMb(total)} MB`;
}

function formatMb(bytes: number): string {
  return (bytes / 1_000_000).toFixed(1);
}

/** The wait for the macOS Files and Folders prompt: one line for the update, Move and Setup. */
export const PERMISSION_WAIT = 'Waiting for macOS permission (Files and Folders)…';

/** The wait for a daemon that opens its store: one line for the update, Move and Setup. */
export const startupWait = (stage?: string) =>
  `The daemon is starting${stage ? `: ${stage}` : ''}…`;

export type PendingKind = 'restart' | 'move' | 'setup';

/**
 * A restart, Move or Setup that ended before the daemon was ready: why, and
 * the one click that finishes without starting the operation over. Without a
 * phase the reason is not known (the Daemon panel was opened again since).
 */
export function pendingCopy(
  kind: PendingKind,
  phase?: PendingPhase
): { action: string; title: string; hint: string } {
  const action = { restart: 'Finish restart', move: 'Finish move', setup: 'Finish setup' }[kind];
  const again = {
    restart: 'It does not restart the daemon again.',
    move: 'It only checks the daemon again.',
    setup: 'It does not set up the daemon again.',
  }[kind];
  const where = 'System Settings → Privacy & Security → Files and Folders';
  switch (phase) {
    case 'permission_pending':
      return {
        action,
        title: 'The daemon is waiting for macOS permission.',
        hint: `Allow access in ${where}, then click ${action}. ${again}`,
      };
    case 'startup_pending':
      return {
        action,
        title: 'The daemon is still starting.',
        hint: `Nothing failed: a large store takes longer to open. Later, click ${action}. ${again}`,
      };
    default:
      return {
        action,
        title: 'The daemon was not ready yet.',
        hint: `If macOS asks for access, allow it in ${where}. Then click ${action}. ${again}`,
      };
  }
}

export const DISCARD_STALE_UPDATE = 'Discard stale update';

/** The update record left by an app that was replaced from outside (for example by Homebrew). */
export function staleUpdateCopy(stale: { from: string; to: string; running: string }): string {
  return `The update from ${stale.from} to ${stale.to} was interrupted, and GIT STRATA is now ${stale.running}. That update can no longer be finished.`;
}

export const STALE_UPDATE_HINT =
  'Discarding it only removes the unfinished update record. The daemon keeps running and no files are deleted. If the daemon is older than the app afterwards, use Restart daemon.';

/** Errors a stale update record causes: the native recovery wants the old app, or the record blocks the next step. */
export const STALE_UPDATE_REASONS: readonly string[] = ['update_app_version', 'update_txn_pending'];
