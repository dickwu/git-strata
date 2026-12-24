'use client';

import { useState } from 'react';
import { keepPreviousData, useQuery, useQueryClient } from '@tanstack/react-query';
import type { GcControl } from '@/components/storage/TrashBlock';
import { storageView } from '@/lib/daemonPanel';
import { canRunGc, gcDone, gcFailed, type GcOutcome } from '@/lib/gc';
import { refreshAfter } from '@/lib/refresh';
import { asGuiError, call } from '@/lib/tauri';
import type { DaemonStatus, DuReply, GcPreviewReply, GcReply } from '@/lib/types';

/** What a gc changes: its own preview, the live deletion counts and the sizes. */
const AFTER_GC = [['gcPreview'], ['daemonStatus'], ['du']];

/**
 * The gc the two windows that show the trash offer (gui.md §5.5), or undefined for a daemon that
 * cannot delete in the background. It lives with the status bar, not in a window, so a run and
 * its result outlast the window that started it.
 *
 * The preview goes over the store's rows, so nothing polls it: it is read while a window is open
 * (`open`), and again after a run or when `du`, which is polled, counts the trash differently.
 */
export function useGc(
  status: DaemonStatus | undefined,
  du: DuReply | undefined,
  open: boolean
): GcControl | undefined {
  const qc = useQueryClient();
  const supported = canRunGc(status);
  const trash = storageView(du)?.trash;
  const preview = useQuery<GcPreviewReply>({
    queryKey: ['gcPreview', trash?.entries, trash?.eligible],
    queryFn: () => call<GcPreviewReply>('gc_preview'),
    enabled: open && supported,
    placeholderData: keepPreviousData,
    staleTime: 60_000,
    refetchOnWindowFocus: false,
    retry: false,
  });
  const [running, setRunning] = useState(false);
  const [outcome, setOutcome] = useState<GcOutcome | null>(null);
  const onRun = () => {
    setRunning(true);
    setOutcome(null);
    void call<GcReply>('gc')
      .then(
        (reply) => gcDone(reply, Date.now()),
        (e) => gcFailed(asGuiError(e), Date.now())
      )
      .then((ended) => {
        setOutcome(ended);
        setRunning(false);
        return refreshAfter(qc, AFTER_GC);
      });
  };
  return supported ? { status, preview: preview.data, running, outcome, onRun } : undefined;
}
