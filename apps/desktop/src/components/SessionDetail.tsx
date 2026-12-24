'use client';

import { Empty, Modal, Spin, Table, Tag } from 'antd';
import { copy } from '@/lib/copy';
import type { DaemonStatus, UpstreamRepo } from '@/lib/types';
import { CopyCommand } from './CopyCommand';
import { useSession } from '@/lib/queries';
import { isDaemonStarting } from '@/lib/startupProgress';
import { isDaemonDown } from '@/lib/tauri';
import {
  conflictItems,
  mainEditWarning,
  sessionDetail,
  short,
  syncCommand,
  waitsForUse,
  type RepoView,
} from '@/lib/view';
import { Copyable, Facts, PathMiddle, PathText, Row } from './Facts';
import { useNav } from '@/stores/nav';
import { ErrorNote } from './ErrorNote';
import { count, healthTag } from './SessionsScreen';
import { SessionTime } from './SessionTime';
import { AgentBadge } from './AgentBadge';
import { SessionRuns } from './RunOutput';
import { Stamp } from './Stamp';
import { WebhooksPanel } from './WebhooksPanel';
import { useNow } from '@/hooks/useNow';

/**
 * Session detail as a wide modal over the list (t87u: no sidebar). The list stays mounted
 * underneath, so closing (Esc, ×, mask) lands back on it with its filter and scroll intact.
 */
export function SessionDetailModal({
  id,
  interval,
  daemon,
  daemonError,
}: {
  id: string | null;
  interval: number | false;
  daemon?: DaemonStatus;
  /** Why daemon_status failed, if it did. */
  daemonError?: unknown;
}) {
  const openSession = useNav((s) => s.openSession);
  return (
    <Modal
      open={id !== null}
      onCancel={() => openSession(null)}
      footer={null}
      width="min(1240px, calc(100vw - 48px))"
      centered
      destroyOnHidden
      closable={{ 'aria-label': copy.detail.close }}
      classNames={{ body: 'session-modal-body' }}
      title={id && <DetailTitle id={id} interval={interval} />}
    >
      {id && <DetailBody id={id} interval={interval} daemon={daemon} daemonError={daemonError} />}
    </Modal>
  );
}

export function DetailTitle({ id, interval }: { id: string; interval: number | false }) {
  const q = useSession(id, interval);
  const d = sessionDetail(q.data, id);
  const now = useNow();
  return (
    <div className="session-modal-title">
      <span className="screen-title">{d?.row.ticket ?? id}</span>
      {d && <AgentBadge agent={d.row.agent} />}
      {d && (
        <Copyable copy={d.row.id} label={copy.detail.copyId}>
          <span className="mono muted">{d.row.id}</span>
        </Copyable>
      )}
      {d && (
        <span>
          {d.row.state} <span className="muted">{d.row.phase}</span>
        </span>
      )}
      {d && (
        <span className="session-modal-time">
          <SessionTime created={d.row.created} state={d.row.state} now={now} />
        </span>
      )}
    </div>
  );
}

export function DetailBody({
  id,
  interval,
  daemon,
  daemonError,
}: {
  id: string;
  interval: number | false;
  daemon?: DaemonStatus;
  daemonError?: unknown;
}) {
  const q = useSession(id, interval);
  // A `starting` answer to this read may be old; daemon_status has the current one.
  const error = isDaemonStarting(q.error) ? daemonError : q.error;
  const d = sessionDetail(q.data, id, daemon);
  const t = copy.detail;
  const now = new Date(useNow());
  return (
    // minmax(0, 1fr): the wide Repos table scrolls inside its panel instead of widening it.
    <div
      style={{
        display: 'grid',
        gridTemplateColumns: 'minmax(0, 1fr)',
        gap: 16,
        alignContent: 'start',
      }}
    >
      {!q.data && !error && <Spin style={{ justifySelf: 'center', padding: 24 }} />}
      {error ? <ErrorNote error={error} /> : null}
      {q.isSuccess && !d && <Empty description={t.notFound} />}
      {d && (
        <>
          <Facts>
            <Row label={t.root}>
              <Copyable copy={d.root} label={t.copyRoot}>
                <PathText path={d.root} />
              </Copyable>
            </Row>
          </Facts>
          {/* A daemon that is gone has no runs, whatever its last answer said. */}
          {!isDaemonDown(daemonError) && (
            <SessionRuns session={id} daemon={daemon} on={interval !== false} now={now} />
          )}
          <section className="panel">
            <h2 className="panel-title">{t.repos}</h2>
            <Table<RepoView>
              className="detail-table"
              size="small"
              scroll={{ x: 'max-content' }}
              rowKey="repo"
              pagination={false}
              dataSource={d.repos}
              columns={[
                { title: t.repo, dataIndex: 'repo', render: (v: string) => <strong>{v}</strong> },
                {
                  title: t.head,
                  dataIndex: 'head',
                  render: (v: string) => <Oid oid={v} />,
                },
                {
                  title: t.baseTree,
                  dataIndex: 'baseTree',
                  render: (v: string) => <Oid oid={v} />,
                },
                {
                  title: t.depsSet,
                  dataIndex: 'depsSet',
                  render: (v: string) => <Oid oid={v} />,
                },
                { title: t.health, dataIndex: 'health', render: healthTag },
                {
                  title: t.pending,
                  dataIndex: 'pending',
                  align: 'right',
                  className: 'num',
                  render: count,
                },
                {
                  title: t.conflicts,
                  dataIndex: 'conflicts',
                  align: 'right',
                  className: 'num',
                  render: (n: number) => (n > 0 ? <Tag color="error">{n}</Tag> : count(n)),
                },
                {
                  title: t.chain,
                  key: 'chain',
                  render: (_, r) =>
                    r.chain ? (
                      <span className="mono">
                        {r.chain.branch} <span className="muted">({r.chain.state})</span>
                      </span>
                    ) : (
                      <span className="muted">—</span>
                    ),
                },
                {
                  title: t.path,
                  dataIndex: 'path',
                  render: (v: string, r) => (
                    <Copyable copy={v} label={t.copyPath(r.repo)}>
                      <PathMiddle path={v} className="muted" />
                    </Copyable>
                  ),
                },
              ]}
            />
          </section>
          {d.repos.some((r) => r.upstream) && (
            <section className="panel upstream-section">
              <h2 className="panel-title">{t.fromMain}</h2>
              {d.repos
                .filter((r) => r.upstream)
                .map((r) => (
                  <UpstreamDetails
                    key={r.repo}
                    repo={r.repo}
                    session={id}
                    agent={d.row.agent}
                    upstream={r.upstream!}
                    now={now}
                  />
                ))}
            </section>
          )}
          <section className="panel">
            <h2 className="panel-title">{t.checkpoints}</h2>
            {d.checkpoints.length === 0 ? (
              <span className="muted">{t.noCheckpoints}</span>
            ) : (
              <Table
                className="detail-table"
                size="small"
                rowKey="id"
                pagination={false}
                dataSource={d.checkpoints}
                columns={[
                  { title: t.checkpointId, dataIndex: 'id', align: 'right', className: 'num' },
                  { title: t.repo, dataIndex: 'repo' },
                  {
                    title: t.when,
                    dataIndex: 'at',
                    render: (v: Date) => <Stamp at={v} now={now} />,
                  },
                  { title: t.reason, dataIndex: 'reason' },
                  {
                    title: t.entries,
                    dataIndex: 'entries',
                    align: 'right',
                    className: 'num',
                    render: count,
                  },
                ]}
              />
            )}
          </section>
          <WebhooksPanel session={id} daemon={daemon} on={interval !== false} now={now} />
        </>
      )}
    </div>
  );
}

/** A short object id; the full one is its tooltip. */
function Oid({ oid }: { oid: string }) {
  return (
    <span className="mono" title={oid}>
      {short(oid)}
    </span>
  );
}

export function UpstreamDetails({
  repo,
  session,
  agent = null,
  upstream: u,
  now,
}: {
  repo: string;
  session: string;
  agent?: string | null;
  upstream: UpstreamRepo;
  now: Date;
}) {
  const conflicts = conflictItems(session, repo, agent, u);
  const warning = mainEditWarning(u);
  return (
    <article className="upstream-repo">
      <div className="waiting-head">
        <strong>{repo}</strong>
        <span className="muted">
          {u.unchecked || u.behind == null
            ? copy.detail.behindUnchecked
            : copy.sessions.behind(u.behind, u.capped)}
        </span>
      </div>
      {u.following === false && (
        <p className="muted">{u.held_by_forks ? copy.detail.heldByForks : 'Not following main'}</p>
      )}
      {u.diverged && <p>Needs the human: diverged from main</p>}
      {warning && (
        <p className="waiting-summary selectable" title={u.shared_paths?.join('\n')}>
          {warning.title}
          {warning.summary && <strong>{`. ${warning.summary}`}</strong>}
        </p>
      )}
      {(u.commits?.length ?? 0) > 0 && (
        <ul>
          {u.commits!.slice(0, 20).map((c) => (
            <li key={c.oid}>
              <code className="mono" title={c.oid}>
                {short(c.oid)}
              </code>{' '}
              {c.subject}{' '}
              <span className="muted">
                {c.author}
                {c.own ? ' · this session' : ''}
              </span>
            </li>
          ))}
        </ul>
      )}
      {u.diverged && (u.base_only?.length ?? 0) > 0 && (
        <details>
          <summary>Commits only in this session</summary>
          <ul>
            {u.base_only!.slice(0, 20).map((oid) => (
              <li key={oid}>
                <code className="mono" title={oid}>
                  {short(oid)}
                </code>
              </li>
            ))}
          </ul>
        </details>
      )}
      {u.deps && (
        <p>
          Deps #{u.deps.proposal}
          {u.deps.summary ? ` · ${u.deps.summary}` : ''}{' '}
          <span className="muted">
            · {u.deps.state.replace(/_/g, ' ')} · {u.deps.mode}
          </span>
        </p>
      )}
      {u.deps?.state === 'install_failed' && (
        <p className="muted selectable">
          {u.deps.error?.message ?? 'The dependency install failed.'}{' '}
          {typeof u.deps.error?.detail?.staging === 'string' ? (
            <>
              Inspect the kept staging{' '}
              <code className="inline-code">{u.deps.error.detail.staging}</code>, remove it, then
              run{' '}
            </>
          ) : (
            'Then run '
          )}
          <code className="inline-code">git-strata deps approve {u.deps.proposal}</code>.
        </p>
      )}
      {waitsForUse(u) && <p className="muted">{copy.detail.waitsForUse}</p>}
      {u.auto && !waitsForUse(u) && (
        <p className="muted">
          {u.auto.state}
          {u.auto.reason ? `: ${u.auto.reason.replace(/_/g, ' ')}` : ''} since{' '}
          <Stamp at={new Date(u.auto.since)} now={now} />, attempt {u.auto.attempts}
        </p>
      )}
      {conflicts.map((item) => (
        <div key={item.key}>
          <p>
            <strong>{item.title}</strong> · {copy.waiting.owner(item.agent)}
            {item.since && item.attempts == null && (
              <>
                {' '}
                · <Stamp at={new Date(item.since)} now={now} />
              </>
            )}
          </p>
          <ul>
            {item.paths?.map((p) => (
              <li className="mono" key={p}>
                {p}
                {item.pathNotes?.has(p) && <div className="muted">{item.pathNotes.get(p)}</div>}
              </li>
            ))}
          </ul>
          <p className="muted">{item.reason}</p>
          {item.command && <CopyCommand command={item.command} />}
        </div>
      ))}
      {conflicts.length === 0 && (u.following !== false || u.fix) && (
        <>
          <p className="muted">Give this to the session's agent</p>
          <CopyCommand command={u.fix ?? syncCommand(session, repo)} />
        </>
      )}
    </article>
  );
}
