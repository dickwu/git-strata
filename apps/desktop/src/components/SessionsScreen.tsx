'use client';

import { Button, Empty, Table, Tag } from 'antd';
import type { UseQueryResult } from '@tanstack/react-query';
import { copy } from '@/lib/copy';
import { Inline } from './Inline';
import { readError } from '@/lib/startupProgress';
import type { DaemonStatus, StatusReply } from '@/lib/types';
import {
  filterRows,
  humanWaitingCount,
  knownAgents,
  sessionRows,
  sessionMarks,
  usedRepos,
  unavailableUpstream,
  type SessionRow,
  type WaitingGroup,
} from '@/lib/view';
import { FilterBar } from './FilterBar';
import { AgentBadge } from './AgentBadge';
import { useNav } from '@/stores/nav';
import { ErrorNote } from './ErrorNote';
import { RepoTags } from './RepoTags';
import { SessionTime } from './SessionTime';
import { useNow } from '@/hooks/useNow';
import { WaitingNote } from './WaitingNote';
import { NoneSelected } from './NoneSelected';
import { CopyCommand } from './CopyCommand';

/** "Ok" is the normal case and stays quiet; anything else is a red tag. */
export function healthTag(h: string) {
  return h === 'Ok' ? <span className="muted">Ok</span> : <Tag color="error">{h}</Tag>;
}

/** A count in a numeric column: zero is the quiet case, so it is muted. */
export function count(n: number) {
  return n === 0 ? <span className="muted">0</span> : n;
}

export function SessionsScreen({
  sessions,
  daemon,
  legacy,
  waiting = [],
  waitingStale = false,
}: {
  sessions: UseQueryResult<StatusReply>;
  daemon: UseQueryResult<DaemonStatus>;
  legacy: boolean;
  /** Things waiting for a human (tray rule), shown in the header. */
  waiting?: WaitingGroup[];
  /** The last deps or sessions refresh failed, so `waiting` may be old. */
  waitingStale?: boolean;
}) {
  const {
    session,
    openSession,
    repoFilter,
    agentFilter,
    markFilter,
    textFilter,
    toggleRepoFilter,
    clearFilters,
  } = useNav();
  const now = useNow();
  const all = sessionRows(sessions.data, daemon.data);
  const unavailable = unavailableUpstream(sessions.data, daemon.data);
  const repos = usedRepos(all);
  const agents = knownAgents(all);
  const marks = sessionMarks(all);
  // A selected repo or agent no current session has drops out of the filter (t73u).
  const repoSel = repoFilter.filter((r) => repos.some((x) => x.name === r));
  const agentSel = agentFilter.filter((a) => agents.some((x) => x.name === a));
  const rows = filterRows(all, {
    repos: repoSel,
    agents: agentSel,
    marks: markFilter,
    text: textFilter,
  });
  const filtered = rows.length !== all.length;
  const c = copy.sessions.columns;
  const error = daemon.isError ? daemon.error : readError(sessions);
  return (
    <>
      <div className="toolbar">
        <h1 className="screen-title">{copy.sessions.title}</h1>
        <WaitingNote groups={waiting} stale={waitingStale} />
        {legacy && sessions.data && <span className="muted">{copy.sessions.slow}</span>}
      </div>
      <div className="content">
        {error ? <ErrorNote error={error} /> : null}
        {unavailable.length > 0 && (
          <div role="status" className="muted unavailable">
            <span>{copy.tray.upstreamUnavailable}</span>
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
        )}
        {all.length > 0 && (
          <FilterBar
            repos={repos}
            agents={agents}
            repoSel={repoSel}
            agentSel={agentSel}
            marks={marks}
            markSel={markFilter}
            shown={rows.length}
            total={all.length}
          />
        )}
        {!error || sessions.data ? (
          <Table<SessionRow>
            className="sessions-table"
            size="small"
            rowKey="id"
            dataSource={rows}
            loading={sessions.data === undefined}
            pagination={false}
            tableLayout="fixed"
            // No scroll.x: fixed columns take 662px and Repos (its tags wrap) gets the rest,
            // about 160-180px at the 880px minimum window. An interior cell that spills only
            // overhangs its neighbour's padding; the last column (Time) is the one whose
            // overflow widens the page, so it must wrap inside its width (t159u).
            locale={{
              emptyText: filtered ? (
                <Empty description={copy.sessions.filter.none}>
                  <Button onClick={clearFilters}>{copy.sessions.filter.clear}</Button>
                </Empty>
              ) : sessions.data && !error ? (
                <Empty description={copy.sessions.empty}>
                  <p className="muted">
                    <Inline text={copy.sessions.emptyHint} />
                  </p>
                  <CopyCommand command={copy.sessions.emptyCommand} />
                </Empty>
              ) : null,
            }}
            // A row opens its detail modal: click, or Enter / Space when the row has focus.
            onRow={(r) => ({
              onClick: () => openSession(r.id),
              onKeyDown: (e) => {
                if (e.target !== e.currentTarget) return;
                if (e.key === 'Enter' || e.key === ' ') {
                  e.preventDefault();
                  openSession(r.id);
                }
              },
              tabIndex: 0,
              'aria-label': copy.sessions.openRow(r.ticket ?? r.id),
              style: { cursor: 'default' },
            })}
            columns={[
              {
                title: c.ticket,
                key: 'ticket',
                width: 136,
                ellipsis: true,
                render: (_, r) => (
                  <div className="ticket-cell" title={r.note ?? undefined}>
                    {r.ticket ? (
                      <span className="ticket">{r.ticket}</span>
                    ) : (
                      <span className="muted">—</span>
                    )}
                    <AgentBadge agent={r.agent} />
                  </div>
                ),
              },
              {
                title: c.id,
                dataIndex: 'id',
                width: 100,
                render: (v: string) => <span className="mono">{v}</span>,
              },
              {
                title: c.state,
                key: 'state',
                width: 88,
                render: (_, r) => (
                  <div className="stacked-cell">
                    <span>{r.state}</span>
                    {r.mark === 'done' && <Tag>Done</Tag>}
                    {r.behind != null && r.behind > 0 && (
                      <Tag
                        title={copy.sessions.behind(r.behind, r.behindCapped)}
                        aria-label={copy.sessions.behind(r.behind, r.behindCapped)}
                      >
                        ↓{r.behind}
                        {r.behindCapped ? '+' : ''}
                      </Tag>
                    )}
                    <span className="muted">{r.phase}</span>
                  </div>
                ),
              },
              {
                title: c.repos,
                key: 'repos',
                render: (_, r) => (
                  <RepoTags repos={r.repoList} selected={repoSel} onToggle={toggleRepoFilter} />
                ),
              },
              {
                title: c.changes,
                dataIndex: 'pending',
                align: 'right',
                width: 68,
                className: 'num',
                render: count,
              },
              {
                title: c.conflicts,
                dataIndex: 'conflicts',
                align: 'right',
                width: 78,
                className: 'num',
                render: (n: number) => (n > 0 ? <Tag color="error">{n}</Tag> : count(n)),
              },
              // 80px: room for an "Unknown" or "Missing" tag, not just "Ok".
              { title: c.health, dataIndex: 'health', width: 80, render: healthTag },
              {
                title: c.time,
                key: 'time',
                width: 112,
                render: (_, r) => <SessionTime created={r.created} state={r.state} now={now} />,
              },
            ]}
          />
        ) : null}
        <NoneSelected
          shown={rows.length}
          total={all.length}
          waiting={waitingStale ? 0 : humanWaitingCount(waiting)}
          selected={session}
        />
      </div>
    </>
  );
}
