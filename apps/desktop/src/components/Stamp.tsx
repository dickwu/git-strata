import { compactTime, fullTime } from '@/lib/copy';

/** A moment as compactTime, with the full local time (and zone) as its tooltip. */
export function Stamp({ at, now }: { at: Date; now: Date }) {
  if (Number.isNaN(at.getTime())) return <span className="muted">—</span>;
  return (
    <time dateTime={at.toISOString()} title={fullTime(at)}>
      {compactTime(at, now)}
    </time>
  );
}
