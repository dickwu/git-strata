'use client';

import { Empty, Modal, Spin, Table, Tag } from 'antd';
import { copy } from '@/lib/copy';
import type { DaemonStatus, UpstreamRepo } from '@/lib/types';
import { CopyCommand } from './CopyCommand';
import { useSession } from '@/lib/queries';
import { runsAreGone } from '@/lib/runs';
import { isDaemonStarting } from '@/lib/startupProgress';
import {
  conflictItems,
  mainEditWarning,
  sessionDetail,
  short,
  syncCommand,
  waitsForUse,
  type RepoView,
} from '@/lib/view';
import { CopyHash, CopyIdentifier, Facts, PathMiddle, PathText, Row } from './Facts';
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
  const ticket = d?.row.ticket?.trim() ? d.row.ticket : null;
  const now = useNow();
  return (
    <div className="session-modal-title">
      <CopyIdentifier
        value={ticket || id}
        label={ticket ? copy.detail.copyTicket : copy.detail.copyId}
      >
        <span className="screen-title">{ticket || id}</span>
      </CopyIdentifier>
      {d && <AgentBadge agent={d.row.agent} />}
      {ticket && (
        <CopyIdentifier value={id} label={copy.detail.copyId}>
          <span className="mono muted">{id}</span>
        </CopyIdentifier>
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
              <CopyIdentifier value={d.root} label={t.copyRoot}>
                <PathText path={d.root} />
              </CopyIdentifier>
            </Row>
          </Facts>
          {!runsAreGone(daemonError) && (
            <SessionRuns key={id} session={id} daemon={daemon} on={interval !== false} now={now} />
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
                {
                  title: t.repo,
                  dataIndex: 'repo',
                  render: (repo: string) => <RepoName repo={repo} />,
                },
                {
                  title: t.head,
                  dataIndex: 'head',
                  render: (v: string, r) => <CopyHash value={v} label={t.copyHead(r.repo)} />,
                },
                {
                  title: t.baseTree,
                  dataIndex: 'baseTree',
                  render: (v: string, r) => <CopyHash value={v} label={t.copyTree(r.repo)} />,
                },
                {
                  title: t.depsSet,
                  dataIndex: 'depsSet',
                  render: (v: string, r) => <CopyHash value={v} label={t.copyDeps(r.repo)} />,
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
                        <CopyIdentifier value={r.chain.branch} label={t.copyBranch(r.repo)} />{' '}
                        <span className="muted">({r.chain.state})</span>
                      </span>
                    ) : (
                      <span className="muted">—</span>
                    ),
                },
                {
                  title: t.path,
                  dataIndex: 'path',
                  render: (v: string, r) => (
                    <CopyIdentifier value={v} label={t.copyPath(r.repo)}>
                      <PathMiddle path={v} className="muted" />
                    </CopyIdentifier>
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
                  {
                    title: t.checkpointId,
                    dataIndex: 'id',
                    align: 'right',
                    className: 'num',
                    render: (id: number) => (
                      <CopyIdentifier value={String(id)} label={t.copyCheckpoint(id)} />
                    ),
                  },
                  {
                    title: t.repo,
                    dataIndex: 'repo',
                    render: (repo: string) => (
                      <CopyIdentifier value={repo} label={t.copyRepo(repo)} />
                    ),
                  },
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

function RepoName({ repo }: { repo: string }) {
  return (
    <CopyIdentifier value={repo} label={copy.detail.copyRepo(repo)}>
      <strong>{repo}</strong>
    </CopyIdentifier>
  );
}

function CommitId({ oid }: { oid: string }) {
  return (
    <CopyIdentifier value={oid} label={copy.detail.copyCommit(short(oid))}>
      <code className="mono" title={oid}>
        {short(oid)}
      </code>
    </CopyIdentifier>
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
  const staging = u.deps?.error?.detail?.staging;
  return (
    <article className="upstream-repo">
      <div className="waiting-head">
        <RepoName repo={repo} />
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
              <CommitId oid={c.oid} />{' '}
              <span className="selectable">
                {c.subject}{' '}
                <span className="muted">
                  {c.author}
                  {c.own ? ' · this session' : ''}
                </span>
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
                <CommitId oid={oid} />
              </li>
            ))}
          </ul>
        </details>
      )}
      {u.deps && (
        <p>
          Deps #
          <CopyIdentifier
            value={String(u.deps.proposal)}
            label={copy.detail.copyProposal(u.deps.proposal)}
          />
          {u.deps.summary ? ` · ${u.deps.summary}` : ''}{' '}
          <span className="muted">
            · {u.deps.state.replace(/_/g, ' ')} · {u.deps.mode}
          </span>
        </p>
      )}
      {u.deps?.state === 'install_failed' && (
        <p className="muted selectable">
          {u.deps.error?.message ?? 'The dependency install failed.'}{' '}
          {typeof staging === 'string' && staging ? (
            <>
              Inspect the kept staging{' '}
              <CopyIdentifier value={staging} label={copy.detail.copyStaging}>
                <code className="inline-code">{staging}</code>
              </CopyIdentifier>
              , remove it, then run{' '}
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
                <CopyIdentifier value={p} label={copy.detail.copyConflict(p)} />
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
