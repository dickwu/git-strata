import type { GuiError, UpdateState, UpdateTarget } from './types';
import { isActive, schemaWarning } from './update';

export interface RestartOfferInput {
  busy: boolean;
  /** The last daemon_status answered. */
  live: boolean;
  appVersion?: string;
  daemonVersion?: string;
  /** Native: a permission-pending restart waits for its Finish click. */
  restartPending?: boolean;
}

/**
 * The version modal's daemon action. A permission-pending restart stays finishable after its
 * dialog is closed (Codex l2r1 #9), even while the daemon cannot answer; otherwise Restart is
 * offered only for a live version mismatch.
 */
export function restartOffer({
  busy,
  live,
  appVersion,
  daemonVersion,
  restartPending,
}: RestartOfferInput): 'finish' | 'restart' | undefined {
  if (busy) return undefined;
  if (restartPending) return 'finish';
  return live && appVersion && daemonVersion && daemonVersion !== appVersion
    ? 'restart'
    : undefined;
}

/** What the version modal says about upgrades: exactly one of these. */
export type VersionUpdate =
  | { kind: 'unchecked' }
  | { kind: 'checking' }
  | { kind: 'up_to_date'; version?: string; checkedAt?: number }
  | { kind: 'available'; target: UpdateTarget }
  /** An offer the person chose to skip. It is not offered again until a newer one appears. */
  | { kind: 'skipped'; version: string }
  | { kind: 'failed'; error?: string }
  /** An install, restart or recovery is running (or its progress has not been dismissed). */
  | { kind: 'in_progress' };

export interface VersionUpdateInput {
  /** The native update state (`useUpdates().snapshot`). */
  snapshot: UpdateState;
  /** The last manual check, which can be newer than the snapshot. */
  lastCheck?: UpdateState;
  /** An install / restart / recovery command is in flight in this window. */
  hasOperation: boolean;
  /** The offer after the skipped version is removed (StatusBar's `offer`). */
  offer?: UpdateTarget;
  /** The running app version, shown on the Up to date line. */
  appVersion?: string;
  /** When the last check (manual, tray, or a new automatic result) finished. */
  checkedAt?: number;
  /** The error from the last failed check, if any. */
  checkError?: GuiError;
}

/** Local clock time for "checked HH:MM" (the person's zone). */
export function formatCheckedAt(ms: number): string {
  const t = new Date(ms);
  return `${String(t.getHours()).padStart(2, '0')}:${String(t.getMinutes()).padStart(2, '0')}`;
}

/** Re-check when Versions opens if there is no check in this session, or the last one is older than this. */
export const STALE_CHECK_MS = 60 * 60 * 1000;

/** A cached result from a previous launch, or one older than an hour, should be checked again. */
export function shouldRecheckOnOpen(checkedAt: number | undefined, now: number): boolean {
  return checkedAt === undefined || now - checkedAt >= STALE_CHECK_MS;
}

/** The Up to date line, with the app version and last check time when known. */
export function upToDateLabel(update: Extract<VersionUpdate, { kind: 'up_to_date' }>): string {
  const time = update.checkedAt !== undefined ? formatCheckedAt(update.checkedAt) : undefined;
  if (update.version && time) return `Up to date (${update.version}, checked ${time})`;
  if (update.version) return `Up to date (${update.version})`;
  if (time) return `Up to date (checked ${time})`;
  return 'Up to date';
}

/** The modal's update status. Install activity wins, then a check in flight, then its failure. */
export function versionUpdateView({
  snapshot,
  lastCheck,
  hasOperation,
  offer,
  appVersion,
  checkedAt,
  checkError,
}: VersionUpdateInput): VersionUpdate {
  if (hasOperation || isActive(snapshot)) return { kind: 'in_progress' };
  if (lastCheck?.phase === 'checking' || snapshot.phase === 'checking') return { kind: 'checking' };
  if (lastCheck?.phase === 'check_failed' || snapshot.phase === 'check_failed') {
    return checkError?.message ? { kind: 'failed', error: checkError.message } : { kind: 'failed' };
  }
  if (offer) return { kind: 'available', target: offer };
  if (snapshot.phase === 'available') return { kind: 'skipped', version: snapshot.target.version };
  if (snapshot.phase === 'up_to_date' || lastCheck?.phase === 'up_to_date') {
    return {
      kind: 'up_to_date',
      ...(appVersion ? { version: appVersion } : {}),
      ...(checkedAt !== undefined ? { checkedAt } : {}),
    };
  }
  return { kind: 'unchecked' };
}

/** The store schema the daemon reports and the one an offer would move it to, when it differs. */
export function schemaRow(
  live: number | undefined,
  offer: UpdateTarget | undefined
): { live?: number; upgradeTo?: number } {
  const to = offer?.store_schema;
  return { live, upgradeTo: schemaWarning(to, live) && to !== undefined ? to : undefined };
}
