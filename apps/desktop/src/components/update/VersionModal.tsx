'use client';

import { Button, Descriptions, Modal } from 'antd';
import { duration, statusFacts } from '@/lib/daemonPanel';
import type { DaemonStatus } from '@/lib/types';
import css from './UpdateDialog.module.css';

interface CliLink {
  path: string;
  label: 'this app' | `Homebrew formula ${string}` | 'other';
}

/** Verified program and link data from the native update state. */
export interface VersionDetails {
  program?: string;
  cli?: readonly CliLink[];
}

export interface VersionContentProps extends VersionDetails {
  appVersion?: string;
  status?: DaemonStatus;
  now: number;
  restarting: boolean;
  /** Present only when the app and the daemon differ and a restart is allowed. */
  onRestart?: () => void;
  onSettings: () => void;
}

/**
 * The version modal's body: App, Daemon, PID, uptime, daemon program and the CLI on PATH. Nothing
 * else of the daemon status (no warnings, storage or setup actions); those stay in the daemon modal.
 */
export function VersionContent({
  appVersion,
  status,
  now,
  restarting,
  program,
  cli,
  onRestart,
  onSettings,
}: VersionContentProps) {
  const facts = status ? statusFacts(status, now) : null;
  const daemon = restarting ? 'Restarting…' : (facts?.version ?? '?');
  const uptime = facts?.uptimeMs;
  return (
    <div className={css.stack}>
      <Descriptions
        size="small"
        column={1}
        items={[
          { key: 'app', label: 'App', children: <span className="mono">{appVersion ?? '?'}</span> },
          {
            key: 'daemon',
            label: 'Daemon',
            children: (
              <span className="mono">
                {daemon}
                {!restarting && facts?.version && facts.api !== null && ` (api ${facts.api})`}
              </span>
            ),
          },
          { key: 'pid', label: 'PID', children: restarting ? '—' : (facts?.pid ?? '—') },
          {
            key: 'uptime',
            label: 'Uptime',
            children: !restarting && uptime != null ? duration(uptime) : '—',
          },
          {
            key: 'program',
            label: 'Daemon program',
            children: program ? (
              <span className="mono">{program}</span>
            ) : (
              <span className="muted">Not reported</span>
            ),
          },
          {
            key: 'cli',
            label: 'CLI on PATH',
            children: cli?.length ? (
              cli.map(({ path, label }) => (
                <div key={path}>
                  <code>{path}</code> · {label}
                </div>
              ))
            ) : (
              <span className="muted">Not reported</span>
            ),
          },
        ]}
      />
      {onRestart && !restarting && (
        <div className={css.actions}>
          <Button onClick={onRestart}>Restart daemon</Button>
        </div>
      )}
      <div>
        <Button type="link" size="small" onClick={onSettings} data-testid="version-settings">
          Update settings
        </Button>
      </div>
    </div>
  );
}

/** The window the status bar's version area opens. */
export function VersionModal({
  open,
  onClose,
  ...content
}: VersionContentProps & { open: boolean; onClose: () => void }) {
  return (
    <Modal title="Versions" open={open} onCancel={onClose} footer={null} destroyOnHidden>
      <VersionContent {...content} />
    </Modal>
  );
}
