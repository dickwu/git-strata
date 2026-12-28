'use client';

import { useRef, useState } from 'react';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import type { GcDialogProps } from '@/components/storage/GcDialog';
import type { GcControl } from '@/components/storage/TrashBlock';
import { storageView } from '@/lib/daemonPanel';
import { canPreviewGc, gcDone, gcFailed, gcOff, type GcOutcome } from '@/lib/gc';
import { refreshAfter } from '@/lib/refresh';
import { asGuiError, call, reason } from '@/lib/tauri';
import type { DaemonStatus, DuReply, GcPreviewReply, GcReply } from '@/lib/types';

/** What a gc changes besides its preview: the live deletion counts and the sizes. */
const AFTER_GC = [['daemonStatus'], ['du']];

export interface Gc {
  /** For the trash block of a window. */
  control: GcControl;
  dialog: GcDialogProps;
}

/**
 * The gc the two windows that show the trash offer (gui.md §5.5), or undefined for a daemon that
 * cannot delete in the background. It lives with the status bar, not in a window, so a run and
 * its result outlast the window that started it, and the dialog outlasts a status that fails.
 *
 * The preview goes over much of the store (daemon.rs `Read::GcPreview`), so nothing polls it. It
 * is read while a window is open (`open`), when `du`, which is polled, counts the trash
 * differently, and once after a run, when `du` has counted again.
 */
export function useGc({
  status: last,
  live,
  du,
  open,
}: {
  /** The last daemon_status, and whether the daemon still answers. */
  status: DaemonStatus | undefined;
  live: boolean;
  du: DuReply | undefined;
  open: boolean;
}): Gc | undefined {
  const qc = useQueryClient();
  // Keep counts and purge progress on a daemon that can preview but cannot guard a write.
  const supported = canPreviewGc(last);
  const trash = storageView(du)?.trash;
  const [asking, setAsking] = useState(false);
  /** One opening of the dialog starts one gc: while it closes, its button still takes keys. */
  const asked = useRef(false);
  const [running, setRunning] = useState(false);
  const [outcome, setOutcome] = useState<GcOutcome | null>(null);
  /** How many runs have ended, and whether what the last one changed is still being read. */
  const [runs, setRuns] = useState(0);
  const [settling, setSettling] = useState(false);
  const preview = useQuery<GcPreviewReply>({
    queryKey: ['gcPreview', runs, trash?.entries, trash?.eligible],
    queryFn: () => call<GcPreviewReply>('gc_preview'),
    enabled: open && live && supported && !running && !settling,
    // The counts from before a run say nothing about what is left after it.
    placeholderData: (before, query) => (query?.queryKey[1] === runs ? before : undefined),
    staleTime: 60_000,
    refetchOnWindowFocus: false,
    // The one from before the run may still be out, and the back end sends one at a time.
    retry: (_, e) => reason(asGuiError(e)) === 'request_in_flight',
    retryDelay: 2_000,
  });
  const ask = (on: boolean) => {
    asked.current = on;
    setAsking(on);
  };
  const status = live ? last : undefined;
  const blocked = gcOff(status, running);
  const run = async () => {
    if (!asked.current || blocked !== null) return;
    ask(false);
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
  return {
    control: {
      status,
      preview: preview.data,
      running,
      settling,
      outcome,
      onAsk: () => ask(true),
    },
    dialog: {
      open: asking,
      floorSecs: preview.data?.preview?.floor_secs ?? trash?.floorSecs,
      blocked,
      onCancel: () => ask(false),
      onRun: () => void run(),
    },
  };
}
