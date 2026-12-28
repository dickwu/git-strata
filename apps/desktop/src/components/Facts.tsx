'use client';

import { useEffect, useId, useRef, useState, type CSSProperties, type ReactNode } from 'react';
import { CheckOutlined, CloseOutlined, CopyOutlined } from '@ant-design/icons';
import { Tooltip } from 'antd';
import { count } from '@/lib/daemonPanel';
import { short } from '@/lib/view';
import css from './Facts.module.css';

/** How long "Copied" shows before the button offers Copy again. */
const COPIED_MS = 1600;

type CopyState = 'idle' | 'copied' | 'failed';

/** Both a refused write and an unavailable clipboard leave manual selection available. */
export async function copyText(text: string): Promise<'copied' | 'failed'> {
  try {
    await navigator.clipboard.writeText(text);
    return 'copied';
  } catch {
    return 'failed';
  }
}

/** A titled group, labelled by its heading (as DaemonStatusModal's Section). */
export function Section({ title, children }: { title: string; children: ReactNode }) {
  const id = useId();
  return (
    <section className={css.section} aria-labelledby={id}>
      <h2 id={id} className={css.heading}>
        {title}
      </h2>
      {children}
    </section>
  );
}

/** One label and its value on the group's two-column grid. */
export function Row({ label, children }: { label: ReactNode; children: ReactNode }) {
  return (
    <>
      <dt className={css.label}>{label}</dt>
      <dd className={css.value}>{children}</dd>
    </>
  );
}

/**
 * A path that wraps only after a slash: each component is one unbreakable piece (`.seg`), so
 * the space in "GIT STRATA.app" and the hyphen in "git-stratad" are not wrap points. The
 * pieces add no characters, so a selection copies the path exactly.
 */
export function PathText({ path, className }: { path: string; className?: string }) {
  const segments = path.match(/\/*[^/]+\/*/g) ?? [path];
  return (
    <code className={`mono ${css.path}${className ? ` ${className}` : ''}`}>
      {segments.map((segment, i) => (
        <span key={i} className={css.seg}>
          {segment}
        </span>
      ))}
    </code>
  );
}

/**
 * A path on one line for a table cell: the head shortens with an ellipsis and the last
 * component stays whole, so ".../apps/desktop" still ends in "desktop". `title` carries the
 * full path. Everything is inline (the head is an inline-block, as PathText's pieces are), so
 * a selection copies the path exactly: flex items would be block boxes and add a line break.
 * The tail's width in `ch` (the face is monospaced) is what the head leaves free.
 */
export function PathMiddle({ path, className }: { path: string; className?: string }) {
  const cut = path.replace(/\/+$/, '').lastIndexOf('/') + 1;
  const head = path.slice(0, cut);
  const tail = path.slice(cut);
  return (
    <code
      className={`mono ${css.middle}${className ? ` ${className}` : ''}`}
      style={{ '--tail': `${tail.length}ch` } as CSSProperties}
      title={path}
    >
      {head && <span className={css.head}>{head}</span>}
      {tail}
    </code>
  );
}

/**
 * Copies `text` exactly. The icon, tooltip and live region report the result.
 */
export function CopyButton({ text, label, id }: { text: string; label: string; id?: string }) {
  const [state, setState] = useState<CopyState>('idle');
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const gone = useRef(false);
  useEffect(() => {
    gone.current = false;
    return () => {
      gone.current = true;
      if (timer.current) clearTimeout(timer.current);
    };
  }, []);
  // The answer shows for COPIED_MS from when the clipboard settles, not from the click.
  const settle = (next: CopyState) => {
    if (gone.current) return;
    setState(next);
    if (timer.current) clearTimeout(timer.current);
    timer.current = setTimeout(() => setState('idle'), COPIED_MS);
  };
  const said = state === 'copied' ? 'Copied' : state === 'failed' ? "Couldn't copy" : '';
  return (
    <>
      <Tooltip
        title={said || 'Copy'}
        placement="top"
        mouseEnterDelay={0.35}
        trigger={['hover', 'focus']}
      >
        <button
          type="button"
          id={id}
          className={css.copy}
          data-state={state}
          aria-label={label}
          onClick={() => void copyText(text).then(settle)}
        >
          {state === 'copied' ? (
            <CheckOutlined />
          ) : state === 'failed' ? (
            <CloseOutlined />
          ) : (
            <CopyOutlined />
          )}
        </button>
      </Tooltip>
      <output className="sr-only">{said}</output>
    </>
  );
}

/**
 * The label activates the same button as Enter or Space. Dragging over its text still
 * selects it. A path or short hash can display differently from the value copied.
 */
export function CopyIdentifier({
  value,
  label,
  children,
}: {
  value: string | null | undefined;
  label: string;
  children?: ReactNode;
}) {
  const id = useId();
  if (!value?.trim()) return <span className="muted">—</span>;
  return (
    <span className={css.identifier}>
      <label htmlFor={id} className="selectable">
        {children ?? value}
      </label>
      <CopyButton key={value} id={id} text={value} label={label} />
    </span>
  );
}

/** The visible hash is short. The tooltip and the clipboard both get the full value. */
export function CopyHash({
  value,
  label,
  length,
}: {
  value: string;
  label: string;
  length?: number;
}) {
  return (
    <CopyIdentifier value={value} label={label}>
      <span className="mono" title={value}>
        {short(value, length)}
      </span>
    </CopyIdentifier>
  );
}

/** A value with its Copy button: the text stays selectable, the button copies `copy`. */
export function Copyable({
  copy,
  label,
  children,
}: {
  copy: string;
  label: string;
  children: ReactNode;
}) {
  return (
    <div className={css.copyable}>
      <span className={css.text}>{children}</span>
      <CopyButton text={copy} label={label} />
    </div>
  );
}

/** The `<dl>` of a group's rows; `wide` widens the label column for longer labels. */
export function Facts({ wide, children }: { wide?: boolean; children: ReactNode }) {
  return <dl className={wide ? `${css.grid} ${css.wide}` : css.grid}>{children}</dl>;
}

/** A short list of values (each usually a Copyable), one per line, in a value cell or on its own. */
export function Entries({ children }: { children: ReactNode }) {
  return <div className={css.entries}>{children}</div>;
}

/** A count in tabular figures; zero is the quiet case: a muted `none` word ("0" unless given). */
export function Figure({ n, none = '0' }: { n: number; none?: string }) {
  return n === 0 ? (
    <span className={css.figure}>
      <span className="muted">{none}</span>
    </span>
  ) : (
    <span className={css.figure}>{count(n)}</span>
  );
}
