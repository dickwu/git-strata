'use client';

import { Alert, Button, Popconfirm } from 'antd';
import { useState } from 'react';
import { asGuiError, inTauri } from '@/lib/tauri';
import type { UpdateCommandResults } from '@/lib/types';
import { Copyable, Entries, PathText } from '../Facts';
import { Inline } from '../Inline';

interface CliLabel {
  path: string;
  label: string;
}

/** True when a command on PATH comes from the deprecated Homebrew formula. */
export function hasFormulaLink(labels?: readonly CliLabel[]): boolean {
  return !!labels?.some(({ label }) => label.startsWith('Homebrew formula'));
}

export function CliLink({
  labels,
  onInstalled,
}: {
  labels?: readonly CliLabel[];
  onInstalled?: () => void;
} = {}) {
  const [busy, setBusy] = useState(false);
  const [installed, setInstalled] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const formula = hasFormulaLink(labels);

  async function run(command: 'cli_link_install' | 'cli_link_replace_formula') {
    setBusy(true);
    setInstalled(false);
    setError(null);
    try {
      if (!inTauri()) throw new Error('Open GIT STRATA to install its command-line tools.');
      const { invoke } = await import('@tauri-apps/api/core');
      await invoke<UpdateCommandResults[typeof command]>(command);
    } catch (cause) {
      setError(asGuiError(cause).message || 'The command links could not be installed.');
      return;
    } finally {
      setBusy(false);
    }
    setInstalled(true);
    onInstalled?.();
  }

  return (
    <div className="setup-actions">
      {labels && labels.length > 0 && (
        <Entries>
          {labels.map(({ path, label }) => (
            <Copyable key={path} copy={path} label={`Copy ${path}`}>
              <PathText path={path} /> · {label}
            </Copyable>
          ))}
        </Entries>
      )}
      {formula ? (
        <>
          <Alert
            type="warning"
            showIcon
            title="Your command-line tools come from the Homebrew formula, which is frozen at 0.3.3."
            description="They stay at 0.3.3 while the app and daemon move on. Replacing them removes the formula (the daemon keeps running from this app and its LaunchAgent stays), then links this app's commands."
          />
          <Popconfirm
            title="Replace the Homebrew command links?"
            description={
              <Inline text="Keep agents idle. This runs `brew uninstall dickwu/tap/git-strata`, then links this app's git-strata and git-stratad." />
            }
            okText="Replace"
            onConfirm={() => void run('cli_link_replace_formula')}
          >
            <Button loading={busy}>Replace Homebrew command links</Button>
          </Popconfirm>
        </>
      ) : (
        <Button loading={busy} onClick={() => void run('cli_link_install')}>
          Install command-line tool
        </Button>
      )}
      {installed && <output>git-strata and git-stratad are linked to this app.</output>}
      {error && <Alert type="error" showIcon title={error} />}
    </div>
  );
}
