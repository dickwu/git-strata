'use client';

import { Fragment } from 'react';
import { Button, Spin, Tag } from 'antd';
import { ArrowLeftOutlined } from '@ant-design/icons';
import type { UseQueryResult } from '@tanstack/react-query';
import { useNow } from '@/hooks/useNow';
import { ago, copy } from '@/lib/copy';
import { daemonCopy } from '@/lib/daemonCopy';
import { count, isLive, storageView } from '@/lib/daemonPanel';
import { useDu, useSocket } from '@/lib/queries';
import type { PollPlan } from '@/lib/poll';
import { retainsReply } from '@/lib/statusBar';
import type { DaemonStatus, StatusReply } from '@/lib/types';
import { isExpectedDaemonRestartError, restartingDaemon, useUpdates } from '@/lib/update';
import { daemonView } from '@/lib/view';
import { useNav } from '@/stores/nav';
import { StorageHeadline, WarningList } from './DaemonStatusModal';
import { ErrorNote } from './ErrorNote';
import { Copyable, Facts, PathText, Row } from './Facts';
import facts from './Facts.module.css';

/** A count in tabular figures, or a muted word for none. */
function Figure({ n, none }: { n: number; none: string }) {
  return n === 0 ? (
    <span className="muted">{none}</span>
  ) : (
    <span className={facts.figure}>{count(n)}</span>
  );
}

export function DaemonScreen({
  status,
  plan,
  onBack,
  unavailable = [],
  sessions,
}: {
  status: UseQueryResult<DaemonStatus>;
  plan: PollPlan;
  unavailable?: string[];
  /** Names a session in a warning by its ticket when this reply knows it. */
  sessions?: StatusReply;
  /** Back to the session list (the Daemon screen is full-page, reached via ⌘K). */
  onBack: () => void;
}) {
  const socket = useSocket();
  const restarting = useUpdates(restartingDaemon);
  const openSession = useNav((s) => s.openSession);
  const du = useDu(plan.du);
  // Warning severity and text depend on how long a hold has run (status bar ticker cadence).
  const clock = useNow(5_000);
  // A reply that arrived after the last tick is no older than its arrival (as in the bar).
  const now = Math.max(clock, status.dataUpdatedAt);
  const live = isLive(status);
  const expectedRestart =
    restarting && (!status.isError || isExpectedDaemonRestartError(status.error));
  // One failed poll keeps the last good reply on show, by the status bar's own rule: at most
  // 60 s old, from a daemon that is not stopped, starting or shedding. Past that nothing is
  // classified from the cached reply, where a hold would keep aging (a LongHold turning amber
  // at 30 min) while the daemon is not answering.
  const retained =
    !live &&
    retainsReply(
      {
        pending: status.isPending,
        data: status.data,
        error: status.isError ? status.error : null,
        updatedAt: status.dataUpdatedAt,
      },
      now
    );
  const v = (live || retained) && status.data ? daemonView(status.data, now, sessions) : null;
  const storage = live || retained ? storageView(du.data) : null;
  return (
    <>
      <div className="toolbar">
        <Button
          type="text"
          icon={<ArrowLeftOutlined aria-hidden />}
          onClick={onBack}
          aria-label={copy.detail.back}
        />
        <h1 className="screen-title">{copy.daemon.title}</h1>
        {v && !status.isError && !restarting && <Tag color="success">{copy.daemon.running}</Tag>}
        {expectedRestart && <Tag color="processing">Daemon restarting…</Tag>}
        {v?.version && <span className="mono muted">{v.version}</span>}
      </div>
      <div className="content narrow">
        {status.isError && !expectedRestart && <ErrorNote error={status.error} />}
        {retained && v && (
          <div className="muted">{copy.daemon.lastAnswer(ago(now - status.dataUpdatedAt))}</div>
        )}
        {v?.legacy && !status.isError && <div className="muted">{copy.daemon.legacy}</div>}
        {v && (
          <section className="panel">
            <Facts wide>
              <Row label={copy.daemon.socket}>
                {socket.data ? (
                  <Copyable copy={socket.data} label={daemonCopy.status.copySocket}>
                    <PathText path={socket.data} />
                  </Copyable>
                ) : (
                  <span className="muted">—</span>
                )}
              </Row>
              <Row label={copy.daemon.reconcile}>
                <Figure n={v.reconcileRuns} none={copy.daemon.reconcileNone} />
              </Row>
              <Row label={copy.daemon.holds}>
                <Figure n={v.holds} none={copy.daemon.holdsNone} />
              </Row>
              {storage && (
                <Row label={copy.daemon.storage}>
                  <StorageHeadline v={storage} />
                </Row>
              )}
            </Facts>
          </section>
        )}
        {v && (
          <section className="panel">
            <h2 className="panel-title">{copy.daemon.waiting}</h2>
            {v.waiting.length === 0 ? (
              <span className="muted">{copy.daemon.noneWaiting}</span>
            ) : (
              <dl className="repo-queue">
                {v.waiting.map((w) => (
                  <Fragment key={w.repo}>
                    <dt>
                      <span className="mono">{w.repo}</span>
                    </dt>
                    <dd>{w.n}</dd>
                  </Fragment>
                ))}
              </dl>
            )}
          </section>
        )}
        {v && (
          <section className="panel">
            <h2 className="panel-title">{copy.daemon.warnings}</h2>
            {v.warnings.length === 0 ? (
              <span className="muted">{copy.daemon.noWarnings}</span>
            ) : (
              <WarningList items={v.warnings} />
            )}
          </section>
        )}
        {unavailable.length > 0 && (
          <section className="panel">
            <h2 className="panel-title">{copy.tray.upstreamUnavailable}</h2>
            <p className="muted">{copy.tray.upstreamCause}</p>
            <div className="unavailable">
              {unavailable.map((id) => (
                <Button
                  key={id}
                  type="link"
                  size="small"
                  className="unavailable-id"
                  onClick={() => openSession(id)}
                >
                  <span className="mono">{id}</span>
                </Button>
              ))}
            </div>
          </section>
        )}
        {!v && !status.isError && !expectedRestart && (
          <output className="muted screen-loading">
            <Spin size="small" />
            {copy.status.loading}
          </output>
        )}
      </div>
    </>
  );
}
