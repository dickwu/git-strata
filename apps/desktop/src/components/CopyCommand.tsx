'use client';

import { CopyButton } from './Facts';

/** Copies a suggested command; never executes it. */
export function CopyCommand({ command }: { command: string }) {
  return (
    <span className="copy-command">
      <code className="mono">
        {command.split(/(\s+)/).map((part, i) =>
          part === '' ? null : /\s/.test(part) ? (
            part
          ) : (
            <span key={i} className="copy-command-token">
              {part}
            </span>
          )
        )}
      </code>
      <CopyButton text={command} label={`Copy ${command}`} />
    </span>
  );
}
