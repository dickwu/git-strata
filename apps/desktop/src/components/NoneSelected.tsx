import { copy } from '@/lib/copy';

/** Keep the hint's space behind the modal so opening the last row preserves scroll. */
export function NoneSelected({
  shown,
  total,
  waiting,
  selected,
}: {
  shown: number;
  total: number;
  waiting: number;
  selected: string | null;
}) {
  if (shown === 0) return null;
  const count = shown === total ? total : copy.sessions.filter.count(shown, total);
  return (
    <div className="none-selected" aria-hidden={selected !== null}>
      <output>
        {count} {total === 1 ? 'session' : 'sessions'}
        {waiting > 0 && <span className="muted"> · {copy.nav.waiting(waiting)}</span>}
      </output>
      <p className="muted">
        Click a row for details, or focus it and press <kbd>Enter</kbd> or <kbd>Space</kbd>. Press{' '}
        <kbd>⌘K</kbd> to search sessions and screens.
      </p>
    </div>
  );
}
