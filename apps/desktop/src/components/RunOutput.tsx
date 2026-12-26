'use client';

import { useEffect, useId, useRef, useState, type KeyboardEvent, type ReactNode } from 'react';
import { Button, Select, Tag } from 'antd';
import { compactTime, copy } from '@/lib/copy';
import { useRuns, useSessions } from '@/lib/queries';
import {
  canShowRuns,
  runGap,
  runLabel,
  runLines,
  runOutcome,
  runParts,
  runsOf,
  runState,
  runToShow,
  stateText,
  took,
  type LineView,
  type Names,
  type Shown,
} from '@/lib/runs';
import { runsCopy as t } from '@/lib/runsCopy';
import { sessionName } from '@/lib/statusBar';
import type { DaemonStatus, Run, StatusReply } from '@/lib/types';
import { ErrorNote } from './ErrorNote';
import { Stamp } from './Stamp';
import css from './RunOutput.module.css';

const TAG: Record<string, string | undefined> = {
  running: 'processing',
  done: 'success',
  failed: 'error',
  unknown: 'warning',
};

/** What goes on is marked by its colour and a dot; its time counts on. */
function Took({ text, going }: { text: string | null; going: boolean }) {
  return (
    <span className={css.took} data-going={going}>
      {text}
    </span>
  );
}

function Line({ line }: { line: LineView }) {
  return (
    <div className={css.line}>
      <span className={css.at}>{line.at}</span>
      <span className={css.what}>
        {line.part && <span className={css.of}>{line.part}</span>}
        {line.text}
        {line.text && line.code && ' '}
        {line.code && <code>{line.code}</code>}
      </span>
      <Took text={line.took} going={line.going} />
    </div>
  );
}

interface LogProps {
  id: string;
  label: string;
  /** The reader scrolled away from the end. */
  onLeave: () => void;
  children: ReactNode;
}

/** Scrolls by itself while the reader is at its end, as a terminal does. */
function Log({ id, label, onLeave, children }: LogProps) {
  const box = useRef<HTMLDivElement>(null);
  const [atEnd, setAtEnd] = useState(true);
  useEffect(() => {
    if (atEnd && box.current) box.current.scrollTop = box.current.scrollHeight;
  });
  return (
    <div
      ref={box}
      id={id}
      role="tabpanel"
      aria-label={label}
      tabIndex={0}
      className={`${css.log} selectable`}
      data-at-end={atEnd}
      onScroll={(e) => {
        const { scrollHeight, scrollTop, clientHeight } = e.currentTarget;
        const isAtEnd = scrollHeight - scrollTop - clientHeight < 16;
        setAtEnd(isAtEnd);
        if (atEnd && !isAtEnd) onLeave();
      }}
    >
      {/* Not the times that count on, or a screen reader would read them every second. */}
      <div role="log" aria-relevant="additions">
        {children}
      </div>
    </div>
  );
}

/** ↑ and ↓ go to the next tab and choose it. (In WebKit a click does not focus a button.) */
function onArrow(e: KeyboardEvent<HTMLButtonElement>) {
  let to: Element | null = null;
  if (e.key === 'ArrowDown') to = e.currentTarget.nextElementSibling;
  else if (e.key === 'ArrowUp') to = e.currentTarget.previousElementSibling;
  if (!(to instanceof HTMLElement)) return;
  e.preventDefault();
  to.focus();
  to.click();
}

/** One run: all of it, or one of its parts. `onPick`: the reader is busy with this one. */
function RunView({ run, names, onPick }: { run: Run; names: Names; onPick: () => void }) {
  const panel = useId();
  const [picked, setPicked] = useState<number | null>(null);
  const whole = {
    id: null,
    label: t.whole,
    going: run.state === 'running',
    took: took(run.elapsed_ms),
  };
  const tabs = [whole, ...runParts(run, names)];
  const current = tabs.find((tab) => tab.id === picked) ?? whole;
  const gap = runGap(run, current.id);
  const outcome = current === whole ? runOutcome(run, names) : null;
  return (
    <div className={css.split}>
      <div role="tablist" aria-orientation="vertical" aria-label={t.parts} className={css.parts}>
        {tabs.map((tab) => {
          const selected = tab === current;
          return (
            <button
              key={tab.id ?? 'whole'}
              type="button"
              role="tab"
              aria-selected={selected}
              aria-controls={panel}
              tabIndex={selected ? 0 : -1}
              className={css.part}
              onClick={() => {
                setPicked(tab.id);
                onPick();
              }}
              onKeyDown={onArrow}
            >
              <span>{tab.label}</span>
              <Took text={tab.took} going={tab.going} />
            </button>
          );
        })}
      </div>
      <Log key={current.id ?? 'whole'} id={panel} label={t.log(current.label)} onLeave={onPick}>
        {gap && <p className="muted">{gap}</p>}
        {runLines(run, current.id, names).map((line) => (
          <Line key={line.key} line={line} />
        ))}
        {outcome && (
          <p className={css.outcome} data-state={runState(run)}>
            <strong>{outcome.title}</strong>
            {outcome.message && `: ${outcome.message}`}
          </p>
        )}
      </Log>
    </div>
  );
}

interface RunOutputProps {
  /** In the daemon's order: those that go on come first, then the newest. */
  runs: readonly Run[];
  /** When they were read, in epoch ms. */
  at: number;
  names: Names;
  now: Date;
  /** The last read failed, so `runs` are those of an earlier one. */
  old?: boolean;
}

/**
 * The output of one of `runs`, live (gui.md "Run output"). By itself it goes with what goes on. A
 * run stays while the reader is busy with it: picked it or a part of it, or scrolled up in it.
 */
export function RunOutput({ runs, at: readAt, names, now, old = false }: RunOutputProps) {
  const [picked, setPicked] = useState<number | null>(null);
  const [shown, setShown] = useState<Shown | null>(null);
  const next = runToShow(runs, shown, readAt);
  if (next !== shown) setShown(next);
  const run = runs.find((r) => r.id === picked) ?? runs.find((r) => r.id === next?.id);
  if (!run) return null;
  const [first] = runs;
  const state = runState(run);
  const option = (r: Run) => {
    const at = r.started !== null && compactTime(new Date(r.started), now);
    const words = [runLabel(r, names), at, stateText(runState(r))];
    return { value: r.id, label: words.filter(Boolean).join(' · ') };
  };
  return (
    <>
      <div className={css.head}>
        {runs.length > 1 ? (
          <Select
            size="small"
            aria-label={t.pick}
            value={run.id}
            options={runs.map(option)}
            labelRender={() => runLabel(run, names)}
            popupMatchSelectWidth={false}
            onChange={setPicked}
          />
        ) : (
          <strong>{runLabel(run, names)}</strong>
        )}
        <Tag color={TAG[state]}>{stateText(state)}</Tag>
        {run.started !== null && (
          <span className="muted">
            {t.started} <Stamp at={new Date(run.started)} now={now} />
          </span>
        )}
        {first.id !== run.id && (
          <Button
            type="link"
            size="small"
            onClick={() => {
              setPicked(null);
              setShown(null);
            }}
          >
            {first.id > run.id ? t.latest : t.going}
          </Button>
        )}
        {old && <span className="muted">{copy.errors.old}</span>}
      </div>
      <RunView key={run.id} run={run} names={names} onPick={() => setPicked(run.id)} />
    </>
  );
}

/** The runs that did something for `session`, in its detail. Without one there is no panel. */
export function SessionRuns({
  session,
  daemon,
  on,
  now,
}: {
  session: string;
  daemon: DaemonStatus | undefined;
  on: boolean;
  now: Date;
}) {
  const q = useRuns(on, daemon);
  const sessions = useSessions(false).data;
  const runs = canShowRuns(daemon) ? runsOf(session, q.data?.runs ?? []) : [];
  if (runs.length === 0) return null;
  const names = (id: string) => (id === session ? null : sessionName(id, sessions));
  return (
    <section className="panel">
      <h2 className="panel-title">{t.title}</h2>
      <div className={css.steady}>
        <RunOutput runs={runs} at={q.dataUpdatedAt} names={names} now={now} old={q.isError} />
      </div>
    </section>
  );
}

/** Every run, in the daemon window: also those of no session or of several. */
export function DaemonRuns({
  daemon,
  sessions,
  now,
}: {
  daemon: DaemonStatus | undefined;
  sessions: StatusReply | undefined;
  now: Date;
}) {
  const q = useRuns(true, daemon);
  const runs = q.data?.runs ?? [];
  const names = (id: string) => sessionName(id, sessions);
  const without = q.data ? <p className="muted">{t.empty}</p> : null;
  return (
    <div className={css.steady}>
      {runs.length > 0 ? (
        <RunOutput runs={runs} at={q.dataUpdatedAt} names={names} now={now} old={q.isError} />
      ) : (
        <div className={css.log}>
          {!q.data && q.error ? <ErrorNote error={q.error} /> : without}
        </div>
      )}
    </div>
  );
}
