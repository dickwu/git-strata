'use client';

import { useState } from 'react';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import type { GcControl } from '@/components/storage/TrashBlock';
import { storageView } from '@/lib/daemonPanel';
import { canRunGc, gcDone, gcFailed, type GcOutcome } from '@/lib/gc';
import { refreshAfter } from '@/lib/refresh';
import { asGuiError, call } from '@/lib/tauri';
import type { DaemonStatus, DuReply, GcPreviewReply, GcReply } from '@/lib/types';

/** What a gc changes besides its preview: the live deletion counts and the sizes. */
const AFTER_GC = [['daemonStatus'], ['du']];

/**
 * The gc the two windows that show the trash offer (gui.md §5.5), or undefined for a daemon that
 * cannot delete in the background. It lives with the status bar, not in a window, so a run and
 * its result outlast the window that started it.
 *
 * The preview goes over much of the store (daemon.rs `Read::GcPreview`), so nothing polls it. It
 * is read while a window is open (`open`), when `du`, which is polled, counts the trash
 * differently, and once after a run, when `du` has counted again.
 */
export function useGc(
  status: DaemonStatus | undefined,
  du: DuReply | undefined,
  open: boolean
): GcControl | undefined {
  const qc = useQueryClient();
  const supported = canRunGc(status);
  const trash = storageView(du)?.trash;
  const [running, setRunning] = useState(false);
  const [outcome, setOutcome] = useState<GcOutcome | null>(null);
  /** How many runs have ended, and whether what the last one changed is still being read. */
  const [runs, setRuns] = useState(0);
  const [settling, setSettling] = useState(false);
  const preview = useQuery<GcPreviewReply>({
    queryKey: ['gcPreview', runs, trash?.entries, trash?.eligible],
    queryFn: () => call<GcPreviewReply>('gc_preview'),
    enabled: open && supported && !running && !settling,
    // The counts from before a run say nothing about what is left after it.
    placeholderData: (last, query) => (query?.queryKey[1] === runs ? last : undefined),
    staleTime: 60_000,
    refetchOnWindowFocus: false,
    retry: false,
  });
  const onRun = async () => {
    setRunning(true);
    setOutcome(null);
    const ended = await call<GcReply>('gc').then(
      (reply) => gcDone(reply, Date.now()),
      (e) => gcFailed(asGuiError(e), Date.now())
    );
    setOutcome(ended);
    setRunning(false);
    setRuns((n) => n + 1);
    setSettling(true);
    await refreshAfter(qc, AFTER_GC);
    setSettling(false);
  };
  if (!supported) return undefined;
  return { status, preview: preview.data, running, outcome, onRun: () => void onRun() };
}
