'use client';

import { Button } from 'antd';
import type { RowView } from '@/lib/approve';
import { copy } from '@/lib/copy';
import { inUseSummary, isLong, type InUse } from '@/lib/inUse';
import { CopyCommand } from './CopyCommand';
import { PathText } from './Facts';
import { Inline } from './Inline';
import css from './ReviewModal.module.css';

const t = copy.review;

/** The programs in a workspace, by name. All of it is plain text (G6). */
export function InUseList({ v }: { v: InUse }) {
  return (
    <details className={css.fold} open={!isLong(v)}>
      <summary>{inUseSummary(v)}</summary>
      <dl>
        {v.programs.map((p) => (
          <div key={p.command}>
            <dt>{p.command}</dt>
            {p.holds.map((h) => (
              <dd key={`${h.pid} ${h.kind} ${h.path}`} className="selectable">
                <span>{t.inUse.pid(h.pid)}</span>
                <span>{h.kind}</span>
                <PathText path={h.path} />
              </dd>
            ))}
          </div>
        ))}
      </dl>
      {v.more > 0 && <p>{t.inUse.more(v.more)}</p>}
    </details>
  );
}

/** Under a session that did not move: what would help, who is in its way, and the way past them. */
export function RowHelp({ row, onAnyway }: { row: RowView; onAnyway?: () => void }) {
  const offer = row.anyway && onAnyway;
  if (!row.fix && !row.inUse && !row.raw && !offer) return null;
  return (
    <div className={css.rowHelp}>
      {row.fix && (
        <p>
          {t.result.fix} <span className="selectable">{row.fix}</span>
        </p>
      )}
      {row.inUse && <InUseList v={row.inUse} />}
      {row.raw && (
        <details className={css.fold}>
          <summary>{t.result.raw}</summary>
          <pre className="selectable">{row.raw}</pre>
        </details>
      )}
      {offer && (
        <Button size="small" className={css.anyway} onClick={onAnyway}>
          {t.anyway.open}
        </Button>
      )}
    </div>
  );
}

/** What "Move anyway" does to `row`'s session, read before anybody can click it. */
export function MoveAnyway({ id, row, note }: { id: number; row: RowView; note: string | null }) {
  const a = t.anyway;
  return (
    <>
      <section className={css.section} aria-labelledby="anyway-what">
        <h3 id="anyway-what" className={css.h}>
          {a.title(row.session)}
        </h3>
        <p>{a.what}</p>
        {row.inUse && <InUseList v={row.inUse} />}
        <p>
          <Inline text={a.after} />
        </p>
        <p className={css.note}>{a.files}</p>
      </section>
      <section className={css.section} aria-labelledby="anyway-prompt">
        <h3 id="anyway-prompt" className={css.h}>
          {a.promptHeading}
        </h3>
        <p>{t.prompt(id)}</p>
        <p className={css.strong}>{a.promptCheck}</p>
      </section>
      <p className={css.terminal}>{a.terminal}</p>
      <CopyCommand command={a.command(id, row.session)} />
      {note && (
        <p className={css.note} aria-live="polite">
          {note}
        </p>
      )}
    </>
  );
}
