'use client';

import { useEffect, useId, useRef, type ReactNode } from 'react';
import { Modal, Table, Tag, Tooltip } from 'antd';
import type { UseQueryResult } from '@tanstack/react-query';
import { ago, bytes, copy } from '@/lib/copy';
import { daemonCopy as t } from '@/lib/daemonCopy';
import {
  activityView,
  busyView,
  age,
  count,
  duration,
  isLive,
  rawJson,
  savingsView,
  scanText,
  scanView,
  sectionLanding,
  statusFacts,
  storageView,
  times,
  volumeView,
  warningSev,
  when,
  type ActivityView,
  type SavingsRow,
  type SavingsView,
  type ScanView,
  type StorageView,
} from '@/lib/daemonPanel';
import { useSocket } from '@/lib/queries';
import {
  hasActivityStatus,
  type Chip,
  type ChipTarget,
  type StatusBarModel,
  type WarningView,
} from '@/lib/statusBar';
import { readError } from '@/lib/startupProgress';
import type { DaemonStatus, DuReply, StatusReply } from '@/lib/types';
import { isExpectedDaemonRestartError } from '@/lib/update';
import { daemonView } from '@/lib/view';
import { ErrorNote } from './ErrorNote';
import { Copyable, Facts, Figure, PathText, Row } from './Facts';
import css from './DaemonStatusModal.module.css';

/** Where a status-bar chip opens the modal (statusBar.ts `ChipTarget`). */
export type DaemonModalSection = Extract<ChipTarget, { kind: 'modal' }>['section'];
export type DaemonModalLanding = DaemonModalSection | 'setup';

/** Session id → ticket (agent text: plain text only). */
type Tickets = ReadonlyMap<string, string>;

/** The status bar's daemon trigger: the modal states what the bar states. */
type Trigger = StatusBarModel['daemon'];

/** Use the restart window and last poll when the bar has no trigger. */
const triggerOf = (daemon: Trigger | undefined, live: boolean, restarting: boolean): Trigger => {
  if (daemon) return daemon;
  if (restarting) return { state: 'pending', label: copy.daemon.restarting, detail: null };
  return {
    state: live ? 'up' : 'down',
    label: live ? t.modal.state.up : t.modal.state.down,
    detail: null,
  };
};

const TAG_COLOR = { up: 'success', pending: 'default', down: 'error' } as const;

/** The modal title. Its tag follows the bar's trigger: red only while the bar says down. */
export function DaemonModalTitle({ daemon, updated }: { daemon: Trigger; updated: string | null }) {
  return (
    <span className={css.title}>
      {t.modal.title}
      <Tag color={TAG_COLOR[daemon.state]}>{t.modal.state[daemon.state]}</Tag>
      {updated !== null && <span className={css.updated}>{t.modal.updated(updated)}</span>}
    </span>
  );
}

const ticketsOf = (sessions: StatusReply | undefined): Tickets =>
  new Map(
    (sessions?.sessions ?? []).flatMap((e) =>
      e.status.manifest.ticket ? [[e.status.manifest.id, e.status.manifest.ticket] as const] : []
    )
  );

/** A field this daemon did not send; while it is unreachable nothing was sent, so just a dash. */
function Missing({ live }: { live: boolean }) {
  return <span className="muted">{live ? t.status.notReported : '—'}</span>;
}

/** A value that does not exist: a quiet dash. */
function Dash() {
  return <span className="muted">—</span>;
}

/** A session by its ticket when it has one, else its id; the id stays in the tooltip. */
function SessionName({ id, tickets }: { id: string; tickets: Tickets }) {
  return <span title={id}>{tickets.get(id) ?? <span className="mono">{id}</span>}</span>;
}

/** A titled block, labelled by its heading. */
function Section({ title, children }: { title: string; children: ReactNode }) {
  const id = useId();
  return (
    <section aria-labelledby={id}>
      <h2 id={id} className={css.h}>
        {title}
      </h2>
      {children}
    </section>
  );
}

/**
 * A place a chip can open the modal at: a direct child of the modal body (the positioned scroll
 * box), which scrolls to it (`DaemonStatusContent`).
 */
function Target({ name, children }: { name: DaemonModalLanding; children: ReactNode }) {
  return (
    <div data-section={name} className={css.target}>
      {children}
    </div>
  );
}

/** Every status-bar chip, the ones past the bar's "+N" included; text and tooltip as plain text. */
export function NowList({ chips }: { chips: readonly Chip[] }) {
  return (
    <ul className={css.list}>
      {chips.map((c) => (
        <li key={c.id} className={css.item}>
          <span className={css.dot} data-sev={c.sev} aria-hidden />
          <div className={css.itemBody}>
            <div className={css.sev} data-sev={c.sev}>
              {c.text}
            </div>
            {c.tooltip && <div className={css.sub}>{c.tooltip}</div>}
          </div>
        </li>
      ))}
    </ul>
  );
}

/**
 * Classified warnings: one line each in its severity colour (red only for errors, never for a
 * LongHold), the raw entry only behind Details, in a neutral colour.
 */
export function WarningList({ items }: { items: readonly WarningView[] }) {
  if (items.length === 0) return <p className={css.note}>{t.warnings.none}</p>;
  return (
    <ul className={css.list}>
      {items.map((w, i) => {
        const sev = warningSev(w);
        return (
          <li key={i} className={css.item} data-kind={w.kind}>
            <span className={css.dot} data-sev={sev} aria-hidden />
            <div className={css.itemBody}>
              <div className={`${css.sev} selectable`} data-sev={sev}>
                {w.text}
              </div>
              <details className={css.details}>
                <summary>{t.warnings.details}</summary>
                <pre className={css.raw}>{rawJson(w.raw)}</pre>
              </details>
            </div>
          </li>
        );
      })}
    </ul>
  );
}

/**
 * Repo locks and session queues as plain facts; the daemon's own work is named, not flagged.
 * `daemonWork`: a warning says the daemon is at work (an activity chip's source), which the
 * locks, sampled at another moment, may no longer show.
 */
export function ActivityBlock({
  v,
  tickets,
  daemonWork = false,
}: {
  v: ActivityView;
  tickets: Tickets;
  daemonWork?: boolean;
}) {
  const a = t.activity;
  const c = a.columns;
  const elapsed = (ms: number | null) => (ms === null ? a.none : duration(ms));
  const session = (id: string | null) =>
    id === null ? a.none : <SessionName id={id} tickets={tickets} />;
  return (
    <div>
      {v.work.length > 0 && (
        <>
          <h3 className={css.h3}>{a.work}</h3>
          <ul className={css.list}>
            {v.work.map((work) => (
              <li key={work.id}>
                {a.kinds[work.kind]}
                {work.repo ? ` · ${work.repo}` : ''}
                {work.session && <> · {session(work.session)}</>}
                {' · '}
                {duration(work.elapsed_ms)}
                {work.kind === 'move' && work.phase && <> · {work.phase.replace(/_/g, ' ')}</>}
                {work.kind === 'session_create' && (
                  <>
                    {' '}
                    · {(Array.isArray(work.repos) ? work.repos : []).join(', ')}
                    {work.step ? ` · ${work.step}` : ''}
                  </>
                )}
                {work.kind === 'deps_rollout' && (
                  <>
                    {' '}
                    · {work.done}/{work.sessions}
                  </>
                )}
              </li>
            ))}
          </ul>
        </>
      )}
      {v.holds.length > 0 && (
        <>
          <h3 className={css.h3}>{a.holds}</h3>
          <table className={css.lockTable}>
            <thead>
              <tr>
                <th scope="col">{c.repo}</th>
                <th scope="col">{c.heldBy}</th>
                <th scope="col">{c.session}</th>
                <th scope="col" className={css.num}>
                  {c.elapsed}
                </th>
              </tr>
            </thead>
            <tbody>
              {v.holds.map((h, i) => (
                <tr key={i} data-background={h.background}>
                  <td className="mono">{h.repo}</td>
                  <td title={h.method}>{a.holder(h.method, h.background)}</td>
                  <td>{session(h.session)}</td>
                  <td className={css.num}>{elapsed(h.elapsedMs)}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </>
      )}
      {v.queues.length > 0 && (
        <>
          <h3 className={css.h3}>{a.queues}</h3>
          <table className={css.lockTable}>
            <thead>
              <tr>
                <th scope="col">{c.session}</th>
                <th scope="col">{c.heldBy}</th>
                <th scope="col">{c.waiting}</th>
                <th scope="col" className={css.num}>
                  {c.elapsed}
                </th>
              </tr>
            </thead>
            <tbody>
              {v.queues.map((q, i) => (
                <tr key={i} data-background={q.background}>
                  <td>{session(q.session)}</td>
                  <td title={q.holder ?? undefined}>
                    {q.holder === null ? a.none : a.holder(q.holder, q.background)}
                  </td>
                  <td>{q.queued.length > 0 ? q.queued.join(', ') : a.none}</td>
                  <td className={css.num}>{elapsed(q.elapsedMs)}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </>
      )}
      {v.waiting.length > 0 && (
        <p className={css.note}>
          {a.waiting(v.waiting.map((w) => a.waitingRepo(w.repo, w.n)).join(', '))}
        </p>
      )}
      {(daemonWork || [...v.holds, ...v.queues].some((r) => r.background)) && (
        <p className={css.formula}>{a.background}</p>
      )}
    </div>
  );
}

/** "git-strata alone holds at least 43 GB" with its caveat; never the allocated sum. */
export function StorageHeadline({ v }: { v: StorageView }) {
  const s = t.storage;
  const h = v.headline;
  if (h.bytes === null)
    return (
      <Tooltip title={s.unavailableTip}>
        <span className={css.headline}>{s.headlineUnavailable}</span>
      </Tooltip>
    );
  return (
    <span>
      <Tooltip title={s.headlineTip}>
        <span className={css.headline}>{s.headline(bytes(h.bytes))}</span>
      </Tooltip>
      {h.state === 'measuring' && <span className="muted"> {s.measuring}</span>}
      {h.asOf && <span className="muted">, {s.asOf(when(h.asOf))}</span>}
    </span>
  );
}

function groupSize(fig: StorageView['headline']): string {
  if (fig.bytes !== null) return bytes(fig.bytes);
  return fig.state === 'unmeasured' ? t.storage.unmeasured : t.storage.unavailable;
}

/** Storage (design §2.3): private lower bounds by group, trash gc may empty, allocated hidden. */
export function StorageBlock({ v, showTrash = true }: { v: StorageView; showTrash?: boolean }) {
  const s = t.storage;
  return (
    <>
      <p className={css.lead}>
        <StorageHeadline v={v} />
      </p>
      {v.groups.length > 0 && (
        <>
          <h3 className={css.h3}>{s.groupsHeading}</h3>
          <table className={css.groupTable}>
            <tbody>
              {v.groups.map(({ key, fig }) => (
                <tr key={key}>
                  <th scope="row">{s.groups[key]}</th>
                  <td className={css.num}>{groupSize(fig)}</td>
                  <td className="muted">{fig.state === 'measuring' ? s.measuring : ''}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </>
      )}
      {showTrash && <TrashBlock trash={v.trash} />}
      {(v.allocated !== null || v.logical !== null) && (
        <details className={css.details}>
          <summary>{s.details}</summary>
          <dl className={css.dl}>
            {v.allocated !== null && (
              <>
                <dt>{s.allocated}</dt>
                <dd>{bytes(v.allocated)}</dd>
              </>
            )}
            {v.logical !== null && (
              <>
                <dt>{s.logical}</dt>
                <dd>{bytes(v.logical)}</dd>
              </>
            )}
          </dl>
        </details>
      )}
    </>
  );
}

/** What gc may empty, from du's trash counts; zero entries says only that none were reported. */
function TrashBlock({ trash }: { trash: StorageView['trash'] }) {
  const s = t.storage;
  if (!trash) return null;
  if (trash.entries === 0) return <p className={css.note}>{s.trashEmpty}</p>;
  return (
    <>
      {trash.eligible > 0 && (
        <p className={css.note}>
          {s.trashEligible(trash.eligible, age(trash.floorSecs))}{' '}
          <code className="inline-code">{trash.gc}</code> {s.trashHuman}
        </p>
      )}
      {trash.young > 0 && (
        <p className={css.note}>{s.trashYoung(trash.young, age(trash.floorSecs))}</p>
      )}
      {trash.unmeasured > 0 && (
        <p className={css.note}>
          {s.trashUnmeasured(trash.unmeasured)}{' '}
          <code className="inline-code">git-strata du --refresh</code>.
        </p>
      )}
    </>
  );
}

export function VolumeBlock({ v }: { v: NonNullable<ReturnType<typeof volumeView>> }) {
  const s = t.volume;
  return (
    <>
      <p className={css.lead}>
        {v.stale ? s.unavailable(v.label) : s.text(v.label, bytes(v.free), bytes(v.size))}
      </p>
      <p className={css.note}>
        {v.mount ? s.where(v.mount, v.path) : v.path ? s.root(v.path) : s.unnamed}
      </p>
      <p className={css.note}>
        {t.storage.asOf(when(v.as_of))}. {s.note}
      </p>
    </>
  );
}

function BusyBlock({
  v,
  tickets,
}: {
  v: NonNullable<ReturnType<typeof busyView>>;
  tickets: Tickets;
}) {
  return (
    <>
      <h3 className={css.h3}>{t.busy.heading}</h3>
      <p className={css.note}>{t.busy.total(v.total)}</p>
      {v.truncated && <p className={css.note}>{t.busy.truncated}</p>}
      {v.recent.length > 0 && (
        <>
          <h4 className={css.h4}>{t.busy.recent}</h4>
          <ul className={css.list}>
            {[...v.recent].reverse().map((event, i) => (
              <li key={i}>
                {when(event.at)} · {event.method} ·{' '}
                {event.scope.repo ??
                  (event.scope.session ? (
                    <SessionName id={event.scope.session} tickets={tickets} />
                  ) : (
                    t.busy.unknownScope
                  ))}
                {event.scope.repo && event.scope.session && (
                  <>
                    {' '}
                    · <SessionName id={event.scope.session} tickets={tickets} />
                  </>
                )}
                {' · '}
                {event.reason.replace(/_/g, ' ')}
                {event.holder && (
                  <>
                    {' '}
                    · {event.holder}
                    {event.holder_session && (
                      <>
                        {' '}
                        (<SessionName id={event.holder_session} tickets={tickets} />)
                      </>
                    )}
                  </>
                )}
              </li>
            ))}
          </ul>
        </>
      )}
    </>
  );
}

/** The size scan: counts only; failures as plain history, never a chip on 0.2.2 (design §11.4). */
export function ScanBlock({ v }: { v: ScanView }) {
  const s = t.scan;
  return (
    <>
      <p className={css.lead}>{scanText(v)}</p>
      {v.unresolvedN > 0 && (
        <>
          <h3 className={css.h3}>{s.unresolvedCount(v.unresolvedN)}</h3>
          <ul className={css.failed}>
            {v.unresolved?.map((f) => (
              <li key={f.unit} className="selectable">
                <span className="mono">{f.unit}</span>: {f.error}{' '}
                <span className="muted">{when(f.at)}</span>
              </li>
            ))}
          </ul>
        </>
      )}
      {v.failed.length > 0 && (
        <>
          <h3 className={css.h3}>{s.failed}</h3>
          <ul className={css.failed}>
            {v.failed.map((f) => (
              <li key={`${f.unit}\n${f.error}`} className="selectable">
                <span className="mono">{f.unit}</span>: {f.error}
                {f.times > 1 && <span className="muted"> {s.times(f.times)}</span>}
              </li>
            ))}
          </ul>
          <p className={css.formula}>{s.failedNote}</p>
        </>
      )}
    </>
  );
}

function Savings({ v, tickets }: { v: SavingsView; tickets: Tickets }) {
  const s = t.savings;
  const note = s.cumulativeNote(v.cumulative.removed, v.cumulative.unsized);
  const untimedTip = v.timingMissing === 'old-daemon' ? s.notTimedTipOld : s.notTimedTip;
  const asOf = [
    v.live.asOf ? s.asOf(when(v.live.asOf)) : null,
    v.live.complete ? null : s.measuringMark,
  ].filter((p) => p !== null);
  const since = when(v.cumulative.since);
  // A row whose figures are inexact has neither bound (daemonPanel.ts, Accuracy).
  const unavailable = (
    <Tooltip title={s.inexactRow} placement="topRight">
      <span className="muted">{t.storage.unavailable}</span>
    </Tooltip>
  );
  return (
    <section className={css.savings} aria-labelledby="savings-h">
      <h2 id="savings-h" className={css.h}>
        {s.heading}
      </h2>
      <p className={css.intro}>{s.intro}</p>
      <div className={css.hero}>
        {v.live.saved === null ? (
          <span className={css.heroNone}>{s.liveUnavailable(v.live.sessions)}</span>
        ) : (
          <>
            <span className={css.heroPre}>{s.upTo}</span>
            <span className={css.heroNum}>{bytes(v.live.saved)}</span>
            <span className={css.heroCap}>{s.live(v.live.sessions)}</span>
          </>
        )}
      </div>
      {asOf.length > 0 && <p className={css.asOf}>{asOf.join(' ')}</p>}
      <ul className={css.facts}>
        <li>
          {v.live.onDisk === null
            ? s.heldAloneUnavailable(bytes(v.live.logical))
            : s.heldAlone(bytes(v.live.onDisk), bytes(v.live.logical))}
        </li>
        {v.live.files !== null && <li>{s.files(count(v.live.files))}</li>}
        <li>
          {s.cumulativeUnavailable(v.cumulative.sessions, since)}
          {note && <span className="muted"> ({note})</span>}
        </li>
      </ul>
      <p className={css.note}>{s.cumulativeAccuracyUnavailable}</p>
      {v.inexact && <p className={css.note}>{s.inexact}</p>}
      {!v.live.complete && <p className={css.note}>{s.measuring}</p>}

      <h3 className={css.h3}>{s.timeHeading}</h3>
      {v.timing ? (
        <div className={css.race}>
          <div>
            <div className={css.raceLabel}>{s.measured}</div>
            <div className={css.raceValue}>
              {s.measuredValue(duration(v.timing.avgCreateMs), v.timing.timed)}
            </div>
          </div>
          <div>
            <div className={css.raceLabel}>{s.estimated}</div>
            <div className={css.raceValue}>
              {s.estimatedValue(duration(v.timing.copyEstimateMs))}
            </div>
          </div>
          {v.timing.speedup !== null && (
            <div className={css.speedup}>
              {s.speedup(times(v.timing.speedup))} <span className="muted">{s.speedupNote}</span>
            </div>
          )}
        </div>
      ) : (
        <p className={css.note}>{v.timingMissing === 'old-daemon' ? s.timingOld : s.timingNone}</p>
      )}
      <p className={css.note}>{s.liveEstimate(duration(v.live.copyEstimateMs))}</p>
      <p className={css.formula}>{s.formula}</p>

      {v.rows.length > 0 && (
        <Table<SavingsRow>
          className={css.table}
          size="small"
          pagination={false}
          rowKey="session"
          dataSource={v.rows}
          columns={[
            {
              title: s.columns.session,
              dataIndex: 'session',
              render: (id: string) => <SessionName id={id} tickets={tickets} />,
            },
            { title: s.columns.logical, dataIndex: 'logical', align: 'right', render: bytes },
            {
              title: s.columns.heldAlone,
              dataIndex: 'onDisk',
              align: 'right',
              render: (b: number | null) => (b === null ? unavailable : bytes(b)),
            },
            {
              title: s.columns.saved,
              dataIndex: 'saved',
              align: 'right',
              render: (b: number | null) =>
                b === null ? unavailable : <strong>{bytes(b)}</strong>,
            },
            {
              title: s.columns.created,
              dataIndex: 'createMs',
              align: 'right',
              render: (ms: number | null) =>
                ms === null ? (
                  <Tooltip title={untimedTip} placement="topRight">
                    <span className={`muted ${css.untimed}`} aria-label={untimedTip}>
                      {s.notTimed}
                    </span>
                  </Tooltip>
                ) : (
                  duration(ms)
                ),
            },
            {
              title: s.columns.estimate,
              dataIndex: 'copyEstimateMs',
              align: 'right',
              render: (ms: number) => <span className="muted">≥ {duration(ms)}</span>,
            },
          ]}
        />
      )}
      {v.untimed > 0 && v.timingMissing !== 'old-daemon' && (
        <p className={css.formula}>{s.notTimedNote(v.untimed)}</p>
      )}
      <p className={css.formula}>{s.accuracy}</p>
    </section>
  );
}

export interface DaemonStatusContentProps {
  status: UseQueryResult<DaemonStatus>;
  du: UseQueryResult<DuReply>;
  sessions: StatusReply | undefined;
  now: number;
  /** The daemon socket path, once known. */
  socket: string | undefined;
  /** Scroll this section into view when the modal opens. */
  section?: DaemonModalLanding;
  /** The status bar's chips, overflow included; listed under "Now" when non-empty. */
  chips?: readonly Chip[];
  /** The status bar's daemon trigger, repeated in the State row. */
  daemon?: Trigger;
  restarting?: boolean;
  /** Move / Set up / Install CLI actions that apply to this installation, when there are any. */
  setup?: ReactNode;
}

/** The modal's body. No data hooks, so it renders on its own (tests render it directly). */
export function DaemonStatusContent({
  status,
  du,
  sessions,
  now,
  socket,
  section,
  chips = [],
  daemon,
  restarting = false,
  setup,
}: DaemonStatusContentProps) {
  const live = isLive(status);
  const expectedRestart =
    restarting && (!status.isError || isExpectedDaemonRestartError(status.error));
  const trigger = triggerOf(daemon, live, expectedRestart);
  // Warnings and activity only from a live answer: a stale hold would keep "running".
  const data = live ? status.data : undefined;
  const f = status.data ? statusFacts(status.data, now) : null;
  const config = status.data?.config;
  const warnings = data ? daemonView(data, now, sessions).warnings : [];
  const activity = data ? activityView(data, now) : null;
  const pb = hasActivityStatus(data);
  const volume = volumeView(data, now);
  const busy = busyView(data, now);
  // An activity chip opens the Activity section, so it is there whenever a warning says the
  // daemon is at work, even if the locks (sampled at another moment) show nothing.
  const daemonWork = warnings.some((w) => w.cls === 'activity');
  const hasActivity = activity
    ? daemonWork ||
      activity.work.length +
        activity.holds.length +
        activity.queues.length +
        activity.waiting.length >
        0 ||
      (busy?.total ?? 0) > 0
    : false;
  const duError = readError(du);
  const hasStorage = live && (du.data !== undefined || duError !== null || volume !== null);
  const v = savingsView(du.data);
  const storage = live ? storageView(du.data) : null;
  const scan = live ? scanView(du.data?.scan, data) : null;
  const tickets = ticketsOf(sessions);
  const leftovers = Array.isArray(sessions?.leftovers) ? sessions.leftovers.length : null;
  const st = t.status;
  // Open at the chip's section once per opening (the modal unmounts its body on close).
  const body = useRef<HTMLDivElement>(null);
  const landed = useRef(false);
  useEffect(() => {
    const box = body.current;
    if (landed.current || !box) return;
    const children = Array.from(box.children, (el) => ({
      name: (el as HTMLElement).dataset.section,
      offsetTop: (el as HTMLElement).offsetTop,
    }));
    const { top, done } = sectionLanding(children, section, box.scrollTop);
    if (top !== null) box.scrollTop = top;
    landed.current = done;
  });
  return (
    <div ref={body} className={css.body}>
      {status.isError && !expectedRestart && <ErrorNote error={status.error} />}
      {setup && (
        <Target name="setup">
          <Section title={t.setup.heading}>{setup}</Section>
        </Target>
      )}
      {chips.length > 0 && (
        <Section title={t.now.heading}>
          <NowList chips={chips} />
        </Section>
      )}
      {warnings.length > 0 && (
        <Target name="warnings">
          <Section title={t.warnings.heading}>
            <WarningList items={warnings} />
          </Section>
        </Target>
      )}
      {activity && hasActivity && (
        <Target name="activity">
          <Section title={t.activity.heading}>
            <ActivityBlock v={activity} tickets={tickets} daemonWork={daemonWork} />
            {busy && <BusyBlock v={busy} tickets={tickets} />}
          </Section>
        </Target>
      )}
      {hasStorage && (
        <Target name="storage">
          {v && <Savings v={v} tickets={tickets} />}
          {!v && du.isSuccess && <p className={css.note}>{t.savings.unavailable}</p>}
          {duError !== null && !(restarting && isExpectedDaemonRestartError(duError)) && (
            <ErrorNote error={duError} />
          )}
          {(volume || storage) && (
            <Section title={t.storage.heading}>
              {volume && <VolumeBlock v={volume} />}
              {storage && <StorageBlock v={storage} showTrash={!pb} />}
            </Section>
          )}
        </Target>
      )}
      {pb && (
        <Target name="trash">
          <Section title={t.storage.groups.trash}>
            {storage?.trash ? (
              <TrashBlock trash={storage.trash} />
            ) : (
              <p className={css.note}>{t.storage.trashUnavailable}</p>
            )}
          </Section>
        </Target>
      )}
      {scan && (
        <Target name="scan">
          <Section title={t.scan.heading}>
            <ScanBlock v={scan} />
          </Section>
        </Target>
      )}
      <Target name="daemon">
        <Section title={st.heading}>
          <div className={css.statusGrid}>
            <div>
              <h3 className={`${css.h3} ${css.first}`}>{st.groupProcess}</h3>
              <Facts>
                <Row label={st.state}>
                  <span className={css.state}>
                    <span className="dot" data-state={trigger.state} />
                    {trigger.label}
                    {trigger.state !== 'up' && trigger.detail && (
                      <span className="muted">· {trigger.detail}</span>
                    )}
                  </span>
                </Row>
                <Row label={st.version}>
                  {f?.version ? (
                    <span className="mono">
                      {pb ? `daemon ${f.version}` : f.version}
                      {f.api !== null && ` (api ${f.api})`}
                    </span>
                  ) : (
                    <Missing live={live} />
                  )}
                </Row>
                <Row label={st.pid}>
                  {f?.pid != null ? (
                    <Copyable copy={String(f.pid)} label={st.copyPid}>
                      <span className="mono">{f.pid}</span>
                    </Copyable>
                  ) : (
                    <Missing live={live} />
                  )}
                </Row>
                <Row label={st.uptime}>
                  {f?.uptimeMs != null ? (
                    <span className={css.num}>{duration(f.uptimeMs)}</span>
                  ) : (
                    <Missing live={live} />
                  )}
                </Row>
                {pb && (
                  <Row label={st.started}>
                    {data?.started ? when(data.started) : <Missing live={live} />}
                  </Row>
                )}
              </Facts>
            </div>
            <div>
              <h3 className={`${css.h3} ${css.first}`}>{st.groupCounts}</h3>
              <Facts wide>
                <Row label={st.sessions}>
                  {sessions ? <Figure n={sessions.sessions.length} /> : <Dash />}
                </Row>
                <Row
                  label={
                    <Tooltip title={st.leftoversTip} trigger={['hover', 'focus']}>
                      <button type="button" className={css.hint}>
                        {st.leftovers}
                      </button>
                    </Tooltip>
                  }
                >
                  {leftovers != null ? <Figure n={leftovers} /> : <Dash />}
                </Row>
                <Row label={st.reconcile}>{f ? <Figure n={f.reconcileRuns} /> : <Dash />}</Row>
                <Row label={st.holds}>{f ? <Figure n={f.holds} /> : <Dash />}</Row>
                <Row label={st.waiting}>{f ? <Figure n={f.waiting} /> : <Dash />}</Row>
                <Row label={st.warnings}>{f ? <Figure n={f.warnings} /> : <Dash />}</Row>
              </Facts>
            </div>
          </div>
          <Facts>
            <Row label={st.fds}>
              {f?.fds ? (
                <span>
                  {st.fdsValue(count(f.fds.open), f.fds.limit === null ? null : count(f.fds.limit))}
                  <span className="muted">, {st.acceptErrors(f.fds.acceptErrors)}</span>
                </span>
              ) : (
                <Missing live={live} />
              )}
            </Row>
            <Row label={st.socket}>
              {socket ? (
                <Copyable copy={socket} label={st.copySocket}>
                  <PathText path={socket} />
                </Copyable>
              ) : (
                <Dash />
              )}
            </Row>
            {config && (
              <>
                <Row label={st.configGeneration}>
                  <span className={css.num}>{config.generation}</span>
                </Row>
                <Row label={st.configHash}>
                  <Copyable copy={config.hash} label={st.copyHash}>
                    <span className={`mono ${css.hash}`}>{config.hash}</span>
                  </Copyable>
                </Row>
              </>
            )}
          </Facts>
          {config && (
            <details className={css.details}>
              <summary>{st.configDetails}</summary>
              <pre className={css.raw}>
                {rawJson({
                  loaded_at: config.loaded_at,
                  last_attempt: config.last_attempt,
                  restart_required: config.restart_required,
                })}
              </pre>
            </details>
          )}
        </Section>
      </Target>
    </div>
  );
}

export function DaemonStatusModal({
  open,
  onClose,
  status,
  du,
  sessions,
  now,
  section,
  chips,
  daemon,
  restarting,
  setup,
}: {
  open: boolean;
  onClose: () => void;
  status: UseQueryResult<DaemonStatus>;
  du: UseQueryResult<DuReply>;
  sessions: StatusReply | undefined;
  now: number;
  /** Open scrolled to this section (a chip's target). */
  section?: DaemonModalLanding;
  /** Every current status-bar chip, overflow included. */
  chips?: readonly Chip[];
  /** The status bar's daemon trigger, so the title and State row say what the bar says. */
  daemon?: Trigger;
  restarting?: boolean;
  setup?: ReactNode;
}) {
  const socket = useSocket();
  const live = isLive(status);
  const expectedRestart =
    Boolean(restarting) && (!status.isError || isExpectedDaemonRestartError(status.error));
  return (
    <Modal
      open={open}
      onCancel={onClose}
      footer={null}
      width={760}
      destroyOnHidden
      title={
        <DaemonModalTitle
          daemon={triggerOf(daemon, live, expectedRestart)}
          updated={live ? ago(now - status.dataUpdatedAt) : null}
        />
      }
    >
      <DaemonStatusContent
        status={status}
        du={du}
        sessions={sessions}
        now={now}
        socket={socket.data}
        section={section}
        chips={chips}
        daemon={daemon}
        restarting={restarting}
        setup={setup}
      />
    </Modal>
  );
}
