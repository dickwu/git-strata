'use client';

import { Modal } from 'antd';
import type { UseQueryResult } from '@tanstack/react-query';
import { bytes } from '@/lib/copy';
import { daemonCopy as t } from '@/lib/daemonCopy';
import { isLive, scanText, scanView, storageView, volumeView, when } from '@/lib/daemonPanel';
import { readError } from '@/lib/startupProgress';
import { projectsView, type ProjectsView } from '@/lib/storagePanel';
import type { DaemonStatus, DuReply } from '@/lib/types';
import { isExpectedDaemonRestartError } from '@/lib/update';
import { ErrorNote } from '../ErrorNote';
import { StorageBlock, VolumeBlock } from '../DaemonStatusModal';
import { Copyable, PathText } from '../Facts';
import type { GcControl } from './TrashBlock';
import facts from '../Facts.module.css';
import css from '../DaemonStatusModal.module.css';

const s = t.storagePanel;

/** One row per configured project, biggest first. Its folder sits under the name, with Copy. */
export function ProjectsTable({ v }: { v: ProjectsView }) {
  return (
    <table className={`${css.groupTable} ${css.projects}`} data-testid="storage-projects">
      <tbody>
        {v.rows.map(({ name, path, fig }) => (
          <tr key={name}>
            <th scope="row">
              {name}
              {path && (
                <Copyable copy={path} label={`Copy ${name} path`}>
                  <PathText path={path} className={facts.quiet} />
                </Copyable>
              )}
            </th>
            <td className={css.num}>
              {fig.bytes !== null
                ? bytes(fig.bytes)
                : fig.state === 'measuring'
                  ? s.measuringNow
                  : t.storage.unavailable}
            </td>
            <td className="muted">
              {fig.bytes !== null && fig.state === 'measuring' ? t.storage.measuring : ''}
            </td>
          </tr>
        ))}
      </tbody>
    </table>
  );
}

export interface StoragePanelContentProps {
  status: UseQueryResult<DaemonStatus>;
  du: UseQueryResult<DuReply>;
  now: number;
  restarting?: boolean;
  /** Garbage collection, from a daemon that supports it (src/hooks/useGc.ts). */
  gc?: GcControl;
}

/**
 * What the disk-free item opens: the volume, then each project, then what git-strata holds
 * itself. No data hooks, so tests render it directly. The CoW savings essay stays in the daemon
 * modal.
 */
export function StoragePanelContent({
  status,
  du,
  now,
  restarting = false,
  gc,
}: StoragePanelContentProps) {
  const live = isLive(status);
  const data = live ? status.data : undefined;
  const volume = volumeView(data, now);
  const storage = live ? storageView(du.data) : null;
  const projects = live ? projectsView(du.data, data?.features) : null;
  const scan = live ? scanView(du.data?.scan, data) : null;
  const failed = live ? readError(du) : null;
  const duError = restarting && isExpectedDaemonRestartError(failed) ? null : failed;
  return (
    <div className={css.body} data-testid="storage-panel">
      {status.isError && !(restarting && isExpectedDaemonRestartError(status.error)) && (
        <ErrorNote error={status.error} />
      )}
      {duError !== null && <ErrorNote error={duError} />}
      {volume && (
        <section aria-labelledby="storage-volume-h">
          <h2 id="storage-volume-h" className={css.h}>
            {s.volume}
          </h2>
          <VolumeBlock v={volume} />
        </section>
      )}
      {projects && (
        <section aria-labelledby="storage-projects-h">
          <h2 id="storage-projects-h" className={css.h}>
            {s.projects}
          </h2>
          <ProjectsTable v={projects} />
          {projects.kind === 'fallback' && <p className={css.note}>{s.fallbackNote}</p>}
          {projects.kind === 'checkouts' && projects.rows.length === 0 && (
            <p className={css.note}>{s.noProjects}</p>
          )}
          {projects.kind === 'checkouts' && projects.rows.length > 0 && (
            <p className={css.formula}>{s.projectsNote}</p>
          )}
        </section>
      )}
      {storage && (
        <section aria-labelledby="storage-data-h">
          <h2 id="storage-data-h" className={css.h}>
            {s.data}
          </h2>
          <StorageBlock v={storage} gc={gc} />
          {projects?.kind === 'checkouts' && projects.data.length > 0 && (
            <details className={css.details}>
              <summary>{s.byProject}</summary>
              <ProjectsTable v={{ kind: 'fallback', rows: projects.data }} />
            </details>
          )}
          <p className={css.formula}>{s.overlap}</p>
        </section>
      )}
      {scan && <p className={css.note}>{scanText(scan, when)}</p>}
      {!volume && !storage && !projects && (
        <p className={css.note}>{live ? s.waiting : s.unreachable}</p>
      )}
    </div>
  );
}

/** The window the disk-free item opens. */
export function StoragePanel({
  open,
  onClose,
  ...content
}: StoragePanelContentProps & { open: boolean; onClose: () => void }) {
  return (
    <Modal
      title={<span className={css.title}>{s.title}</span>}
      open={open}
      onCancel={onClose}
      footer={null}
      width={640}
      destroyOnHidden
    >
      <StoragePanelContent {...content} />
    </Modal>
  );
}
