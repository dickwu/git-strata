import type { ApproveReply, GuiError, StartProgress, Started } from './types';

/**
 * The commands the back end registers (src-tauri/src/lib.rs): the six P1 reads, gc_preview,
 * webhooks and runs, plus legacy_agent and daemon_start (S0), deps_approve (gui-approve) and
 * gc (D11), main window only.
 */
export type Command =
  | 'daemon_status'
  | 'daemon_socket'
  | 'webhooks'
  | 'runs'
  | 'sessions_list'
  | 'session_status'
  | 'du'
  | 'du_cancel'
  | 'gc_preview'
  | 'gc'
  | 'deps_list'
  | 'legacy_agent'
  | 'daemon_start'
  | 'deps_approve';

export const OPEN_EVENT = 'strata://open';

export function inTauri(): boolean {
  return typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window;
}

export function asGuiError(e: unknown): GuiError {
  if (e && typeof e === 'object' && 'code' in e && 'message' in e) {
    const o = e as { code: unknown; message: unknown; detail?: unknown };
    return { code: String(o.code), message: String(o.message), detail: o.detail ?? null };
  }
  return { code: 'Unknown', message: e instanceof Error ? e.message : String(e), detail: null };
}

export function reason(e: GuiError): string | null {
  const d = e.detail;
  if (d && typeof d === 'object' && 'reason' in d) {
    const r = (d as { reason: unknown }).reason;
    return typeof r === 'string' ? r : null;
  }
  return null;
}

export function isDaemonDown(e: unknown): boolean {
  return reason(asGuiError(e)) === 'daemon_down';
}

export async function call<T>(cmd: Command, args?: Record<string, unknown>): Promise<T> {
  if (!inTauri()) {
    throw {
      code: 'Unsupported',
      message: 'not running inside Tauri',
      detail: { reason: 'not_tauri' },
    };
  }
  const { invoke } = await import('@tauri-apps/api/core');
  try {
    return await invoke<T>(cmd, args);
  } catch (e) {
    throw asGuiError(e);
  }
}

/**
 * daemon_start: kickstart or bootstrap the launchd agent, then wait for its socket.
 * Progress arrives on a Channel while the call runs (src-tauri/src/commands/service.rs).
 */
export async function startDaemon(onProgress: (p: StartProgress) => void): Promise<Started> {
  if (!inTauri()) return call<Started>('daemon_start');
  const { Channel } = await import('@tauri-apps/api/core');
  const ch = new Channel<StartProgress>();
  ch.onmessage = onProgress;
  return call<Started>('daemon_start', { onProgress: ch });
}

/**
 * deps_approve (gui-approve D1/D2=b): the daemon shows the Touch ID / password prompt and
 * approves the whole proposal as it sees it then. `sessions` is always null in this slice
 * (D4: subsets come with S2); `[]` is refused here and in the back end.
 */
export function approveProposal(proposal: number): Promise<ApproveReply> {
  return call<ApproveReply>('deps_approve', { proposal, sessions: null });
}

/**
 * The same approval, with the same prompt, for one session that stayed where it was because
 * programs stand in its workspace: past those, as `git-strata deps approve N --sessions S
 * --allow-cwd-holders` does it. Open dependency files still stop the move.
 */
export function moveAnyway(proposal: number, session: string): Promise<ApproveReply> {
  return call<ApproveReply>('deps_approve', {
    proposal,
    sessions: [session],
    allowCwdHolders: true,
  });
}
