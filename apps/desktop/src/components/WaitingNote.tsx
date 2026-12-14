'use client';

import { useState, type ReactNode } from 'react';
import { Button, Popover } from 'antd';
import { useNow } from '@/hooks/useNow';
import { compactTime, copy, duration, fullTime } from '@/lib/copy';
import { humanWaitingCount, type WaitingGroup, type WaitingItem } from '@/lib/view';
import { useNav } from '@/stores/nav';
import { targetOf, useReview } from '@/stores/review';
import { Inline } from './Inline';
import { CopyCommand } from './CopyCommand';

/** One card in the list: what waits, since when, who acts, and the way to act. */
function WaitingEntry({ it, close, now }: { it: WaitingItem; close: () => void; now: Date }) {
  const openSession = useNav((s) => s.openSession);
  const openReview = useReview((s) => s.open);
  const go = useNav((s) => s.go);
  const w = copy.waiting;
  const since = it.since ? new Date(it.since) : null;
  const sessionLink = (id: string, label: ReactNode, className?: string) => (
    <Button
      type="link"
      size="small"
      key={id}
      className={className}
      onClick={() => {
        close();
        openSession(id);
      }}
    >
      {label}
    </Button>
  );
  if (it.kind === 'deferred' || it.kind === 'relax')
    return (
      <li>
        <div className="waiting-head">
          <span className="waiting-label">
            {it.kind === 'deferred' ? copy.tray.deferred(it.number) : copy.tray.relax}
          </span>
        </div>
        <div className="waiting-origin">
          {it.kind === 'deferred' && it.session ? (
            sessionLink(it.session, copy.tray.openOldest, 'waiting-action')
          ) : (
            <Button
              size="small"
              className="waiting-action"
              onClick={() => {
                close();
                go('daemon');
              }}
            >
              {copy.tray.openDaemon}
            </Button>
          )}
        </div>
      </li>
    );
  return (
    <li>
      <div className="waiting-head">
        <span className="waiting-label">
          {it.kind === 'deps' ? (
            <>
              {`Deps #${it.number} · `}
              {it.session
                ? sessionLink(it.session, <span className="mono">{it.session}</span>)
                : 'from main'}
            </>
          ) : (
            // What is wrong; who acts is the line under it (`it.reason`).
            it.title
          )}
        </span>
        {since && Number.isFinite(since.getTime()) && (
          <time className="muted" dateTime={since.toISOString()} title={fullTime(since)}>
            {it.kind === 'conflict'
              ? w.waiting(duration(now.getTime() - since.getTime()))
              : compactTime(since, now)}
          </time>
        )}
      </div>
      {(it.kind === 'conflict' || it.kind === 'edits') && (
        <>
          <div className="waiting-how muted">
            {w.owner(it.agent)}
            {it.attempts != null && ` · ${w.attempts(it.attempts)}`}
          </div>
          {it.paths?.map((path) => (
            <div className="waiting-how mono selectable" key={path}>
              {path}
              {it.pathNotes?.has(path) && <div className="muted">{it.pathNotes.get(path)}</div>}
            </div>
          ))}
          {it.paths && it.number > it.paths.length && (
            <div className="waiting-how muted">{w.morePaths(it.number - it.paths.length)}</div>
          )}
        </>
      )}
      {it.summary && (
        <p className="waiting-summary" title={it.summary}>
          {it.summary}
          {it.summarySince === 'session_base' && (
            <span className="muted"> · since session base</span>
          )}
        </p>
      )}
      {!it.summary && it.summarySince === 'session_base' && (
        <span className="muted">since session base</span>
      )}
      {it.kind !== 'edits' && (
        <div className="waiting-how muted">
          {it.reason ??
            (it.kind === 'deps' && it.mode !== 'apply' ? (
              <Inline text={w.approve(it.number)} />
            ) : (
              it.progress
            ))}
        </div>
      )}
      <div className="waiting-origin">
        {it.affected?.map((s) =>
          sessionLink(
            s.id,
            <>
              {s.ticket ?? 'No ticket'} · <span className="mono">{s.id}</span>
            </>
          )
        )}
        {it.command ? (
          <CopyCommand command={it.command} />
        ) : (
          (it.kind === 'conflict' || it.mode !== 'apply' || it.reason === 'install failed') &&
          targetOf(it) && (
            <Button
              size="small"
              className="waiting-action waiting-review"
              aria-label={w.reviewLabel(
                it.kind === 'deps' ? w.deps(it.number, it.repo) : w.conflict(it.number, it.repo)
              )}
              onClick={() => {
                const t = targetOf(it);
                close();
                if (t) openReview(t);
              }}
            >
              {w.review}
            </Button>
          )
        )}
      </div>
    </li>
  );
}

/** The popover body: a title, the stale note, and every repo's cards. Static-renderable. */
export function WaitingList({
  groups,
  stale = false,
  close = () => {},
}: {
  groups: WaitingGroup[];
  stale?: boolean;
  close?: () => void;
}) {
  const w = copy.waiting;
  const now = new Date(useNow());
  const advisoryOnly =
    groups.some((g) => g.items.length > 0) &&
    groups.every((g) => g.items.every((i) => i.kind === 'edits'));
  return (
    <div className="waiting-list">
      <h2 className="waiting-list-title">{advisoryOnly ? w.sharedTitle : w.title}</h2>
      {stale && <p className="waiting-stale">{w.stale}</p>}
      {groups
        .filter((g) => g.items.length > 0)
        .map((g) => (
          <section className="waiting-group" key={g.repo}>
            <h3>{g.repo}</h3>
            <ul>
              {g.items.map((it) => (
                <WaitingEntry key={it.key} it={it} close={close} now={now} />
              ))}
            </ul>
          </section>
        ))}
    </div>
  );
}

/** Repository attribution and quiet auto-apply progress share the same cached replies. */
export function WaitingNote({
  groups,
  stale = false,
}: {
  groups: WaitingGroup[];
  stale?: boolean;
}) {
  const [open, setOpen] = useState(false);
  const now = new Date(useNow());
  const count = humanWaitingCount(groups);
  const conflicts = groups.filter((g) => g.items.some((i) => i.kind === 'conflict')).length;
  const edits = groups.filter((g) => g.items.some((i) => i.kind === 'edits')).length;
  const applying = groups.filter((g) => g.applying.length > 0);
  const w = copy.waiting;
  const label = [
    count > 0 && copy.nav.waiting(count),
    conflicts > 0 && copy.tray.conflicts(conflicts),
    edits > 0 && w.sharedRepos(edits),
  ]
    .filter(Boolean)
    .join(' · ');
  return (
    <>
      {label && (
        <Popover
          content={<WaitingList groups={groups} stale={stale} close={() => setOpen(false)} />}
          trigger="click"
          placement="bottomLeft"
          open={open}
          onOpenChange={setOpen}
          classNames={{ container: 'waiting-popover' }}
        >
          <button type="button" className="waiting-note" aria-label={w.show(label)}>
            <span className="dot" data-state="waiting" aria-hidden />
            {label}
          </button>
        </Popover>
      )}
      {applying.length > 0 && (
        <details className="applying-note">
          <summary>
            Applying from main · {applying.reduce((n, g) => n + g.applying.length, 0)}{' '}
            {stale && '(last known)'}
          </summary>
          <div className="applying-list panel">
            {applying.map((g) => (
              <section className="waiting-group" key={g.repo}>
                <h3>{g.repo}</h3>
                <ul>
                  {g.applying.map((it) => (
                    <WaitingEntry key={it.key} it={it} close={() => {}} now={now} />
                  ))}
                </ul>
              </section>
            ))}
          </div>
        </details>
      )}
    </>
  );
}
