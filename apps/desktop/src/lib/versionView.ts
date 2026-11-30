import type { UpdateState, UpdateTarget } from './types';
import { isActive, schemaWarning } from './update';

/** What the version modal says about upgrades: exactly one of these. */
export type VersionUpdate =
  | { kind: 'unchecked' }
  | { kind: 'checking' }
  | { kind: 'up_to_date' }
  | { kind: 'available'; target: UpdateTarget }
  /** An offer the person chose to skip. It is not offered again until a newer one appears. */
  | { kind: 'skipped'; version: string }
  | { kind: 'failed' }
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
}

/** The modal's update status. Install activity wins, then a check in flight, then its failure. */
export function versionUpdateView({
  snapshot,
  lastCheck,
  hasOperation,
  offer,
}: VersionUpdateInput): VersionUpdate {
  if (hasOperation || isActive(snapshot)) return { kind: 'in_progress' };
  if (lastCheck?.phase === 'checking' || snapshot.phase === 'checking') return { kind: 'checking' };
  if (lastCheck?.phase === 'check_failed' || snapshot.phase === 'check_failed')
    return { kind: 'failed' };
  if (offer) return { kind: 'available', target: offer };
  if (snapshot.phase === 'available') return { kind: 'skipped', version: snapshot.target.version };
  if (snapshot.phase === 'up_to_date' || lastCheck?.phase === 'up_to_date')
    return { kind: 'up_to_date' };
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
