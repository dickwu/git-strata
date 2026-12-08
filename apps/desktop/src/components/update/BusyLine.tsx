import type { ReactNode } from 'react';
import css from './UpdateDialog.module.css';

/** What a dialog is doing right now: the slow breathing dot, then the words (a polite live region). */
export function BusyLine({ children }: { children: ReactNode }) {
  return (
    <output className={css.line}>
      <span className={css.pulse} aria-hidden />
      {children}
    </output>
  );
}
