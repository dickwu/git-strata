'use client';

import { useEffect, useState } from 'react';
import { useQuery, type QueryObserverResult, type UseQueryResult } from '@tanstack/react-query';
import { call, isDaemonDown } from './tauri';
import { pollPlan, type PollPlan } from './poll';
import { daemonView } from './view';
import { wantsFastPoll } from './progressRows';
import { canShowRuns, runsInterval } from './runs';
import { isDaemonStarting } from './startupProgress';
import type {
  DaemonStatus,
  DepsList,
  DuReply,
  RunsReply,
  StatusReply,
  WebhooksReply,
} from './types';

function useVisible(): boolean {
  const [v, setV] = useState(
    () => typeof document === 'undefined' || document.visibilityState === 'visible'
  );
  useEffect(() => {
    const on = () => setV(document.visibilityState === 'visible');
    document.addEventListener('visibilitychange', on);
    return () => document.removeEventListener('visibilitychange', on);
  }, []);
  return v;
}

// Native window reads wait out poller flights, then start their own; overlapping window
// reads are refused. The back end owns the deadlines (src-tauri/src/daemon.rs), so the
// front end never retries on top of it.
const base = { retry: false, refetchOnWindowFocus: true, staleTime: 0 } as const;

export function useDaemonStatus(interval: number | false) {
  return useQuery<DaemonStatus>({
    ...base,
    queryKey: ['daemonStatus'],
    queryFn: () => call<DaemonStatus>('daemon_status'),
    refetchInterval: interval,
  });
}

/**
 * A query that has no data yet drops its error each time it reads again. The last answer counts
 * until the next one, or a starting daemon would be unknown for a moment every second.
 */
export function settled<T, E>(
  last: QueryObserverResult<T, E>,
  now: QueryObserverResult<T, E>
): QueryObserverResult<T, E> {
  return now.isPending && last.isError ? last : now;
}

/** `read`, with the error of its last answer kept until the next one. */
function useSettled<T>(read: UseQueryResult<T>): QueryObserverResult<T> {
  const [failed, setFailed] = useState<QueryObserverResult<T>>(read);
  if (read.isError && read.error !== failed.error) setFailed(read);
  return settled(failed, read);
}

/** The poll plan for this render, from the latest daemon_status outcome. */
export function usePlan(): { plan: PollPlan; status: ReturnType<typeof useDaemonStatus> } {
  const visible = useVisible();
  const [plan, setPlan] = useState<PollPlan>(() => pollPlan({ visible, up: true, legacy: true }));
  const status = useSettled(useDaemonStatus(plan.daemonStatus));
  // Only "daemon_down" counts as down; busy or timed-out replies keep the normal plan.
  const up = !(status.isError && isDaemonDown(status.error));
  const legacy = status.data ? daemonView(status.data).legacy : true;
  const starting = status.isError && isDaemonStarting(status.error);
  const progress = up && (starting || wantsFastPoll(status.data, status.dataUpdatedAt));
  useEffect(() => {
    setPlan(pollPlan({ visible, up, legacy, progress }));
  }, [visible, up, legacy, progress]);
  return { plan, status };
}

export function useSessions(interval: number | false) {
  return useQuery<StatusReply>({
    ...base,
    queryKey: ['sessions'],
    queryFn: () => call<StatusReply>('sessions_list'),
    refetchInterval: interval,
    enabled: interval !== false,
  });
}

export function useSession(id: string | null, interval: number | false) {
  return useQuery<StatusReply>({
    ...base,
    queryKey: ['session', id],
    queryFn: () => call<StatusReply>('session_status', { session: id }),
    refetchInterval: interval,
    enabled: id !== null && interval !== false,
  });
}

export function useDeps(interval: number | false) {
  return useQuery<DepsList>({
    ...base,
    queryKey: ['deps'],
    queryFn: () => call<DepsList>('deps_list'),
    refetchInterval: interval,
    enabled: interval !== false,
  });
}

export function useDu(interval: number | false) {
  return useQuery<DuReply>({
    ...base,
    queryKey: ['du'],
    queryFn: () => call<DuReply>('du'),
    refetchInterval: interval,
    enabled: interval !== false,
  });
}

/** Of its own: a session is read far less often from a daemon without `api` (poll.ts). */
const WEBHOOKS_MS = 10_000;

/** `on`: a detail shows them, and the daemon has them (webhooks.ts `canShowWebhooks`). */
export function useWebhooks(on: boolean) {
  const read = useQuery<WebhooksReply>({
    ...base,
    queryKey: ['webhooks'],
    queryFn: () => call<WebhooksReply>('webhooks'),
    refetchInterval: WEBHOOKS_MS,
    enabled: on,
  });
  return useSettled(read);
}

/** While a view of them is open (`on`), and only from a daemon that has them. */
export function useRuns(on: boolean, daemon: DaemonStatus | undefined) {
  const read = useQuery<RunsReply>({
    ...base,
    queryKey: ['runs'],
    queryFn: () => call<RunsReply>('runs'),
    refetchInterval: (q) => runsInterval(q.state.data, daemon),
    enabled: on && canShowRuns(daemon),
  });
  return useSettled(read);
}

export function useSocket() {
  return useQuery<string>({
    ...base,
    queryKey: ['socket'],
    queryFn: () => call<string>('daemon_socket'),
    staleTime: Infinity,
  });
}
