import { describe, expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { QueryClient, QueryClientProvider, type UseQueryResult } from '@tanstack/react-query';
import { renderToStaticMarkup } from 'react-dom/server';
import type { DaemonStatus, DuReply, UpdateState, UpdateTarget } from '@/lib/types';
import { releaseNotesUrl, schemaWarning, type UpdateOperation } from '@/lib/update';
import { DAEMON_LOG, operationErrorCopy, pendingCopy, updateCopy } from '@/lib/updateCopy';
import { DaemonStatusContent } from '../DaemonStatusModal';
import {
  canDismissUpdateProgress,
  ConfirmUpdateContent,
  retryableDownload,
  SchemaAcknowledgementContent,
  SkillOutput,
  UpdateProgressContent,
  OpenAtLoginContent,
  UpdateSettingsContent,
  type InstallEligibility,
} from './UpdateDialogs';
import { formatCheckedAt, type VersionUpdate } from '@/lib/versionView';
import { VersionContent } from './VersionModal';
import facts from '../Facts.module.css';
import { joined } from '../testHelpers';
import css from './UpdateDialog.module.css';

const target: UpdateTarget = { version: '0.3.1', store_schema: 8 };
const since = '2026-11-17T20:00:00Z';
const idle = { phase: 'idle' } as const;
const noop = () => {};

const confirm = {
  appVersion: '0.3.0',
  daemonVersion: '0.3.0',
  activeSessions: 2,
  eligibility: { version: target.version, kind: 'eligible' } satisfies InstallEligibility,
  onLater: noop,
  onSkip: noop,
  onUpdate: noop,
};
const progress = { operation: null, onKeepWaiting: noop, appVersion: '0.3.0' };

test('a planned stop hides the Daemon panel down banner and keeps independent errors', () => {
  const down = { code: 'Busy', message: 'Unavailable', detail: { reason: 'daemon_down' } };
  const failed = { code: 'Corrupt', message: 'The data store needs attention', detail: null };
  const modal = (error: unknown, restarting: boolean) =>
    renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <DaemonStatusContent
          status={{ isError: true, error } as UseQueryResult<DaemonStatus>}
          du={{ isError: false } as UseQueryResult<DuReply>}
          now={Date.parse(since)}
          sessions={undefined}
          socket={undefined}
          restarting={restarting}
        />
      </QueryClientProvider>
    );
  expect(modal(down, false)).toContain('Start daemon');
  const expectedRestart = modal(down, true);
  expect(expectedRestart).not.toContain('Start daemon');
  expect(expectedRestart).toContain('Daemon restarting…');
  for (const reason of ['daemon_timeout', 'request_in_flight']) {
    const error = { code: 'Busy', message: 'Daemon unavailable', detail: { reason, seconds: 15 } };
    expect(modal(error, false)).toContain('role="alert"');
    expect(modal(error, true)).not.toContain('role="alert"');
  }
  const startingErr = {
    code: 'Busy',
    message: 'Daemon unavailable',
    detail: { reason: 'starting', seconds: 15 },
  };
  expect(modal(startingErr, false)).toContain('data-testid="daemon-starting"');
  expect(modal(startingErr, true)).not.toContain('data-testid="daemon-starting"');
  expect(modal(failed, true)).toContain('The data store needs attention');
});

const phases = {
  idle: [idle, 'Check for updates'],
  checking: [{ phase: 'checking' }, 'Checking for updates…'],
  up_to_date: [{ phase: 'up_to_date' }, 'GIT STRATA is up to date'],
  available: [{ phase: 'available', target }, 'Update to 0.3.1'],
  check_failed: [{ phase: 'check_failed' }, "Couldn't check for updates"],
  confirming: [{ phase: 'confirming' }, 'Checking update requirements…'],
  downloading: [{ phase: 'downloading', pct: 42 }, 'Downloading 0.3.1 · 42%'],
  verifying_bundle: [{ phase: 'verifying_bundle' }, 'Verifying the downloaded app…'],
  draining: [
    { phase: 'draining', inflight: [], background: [] },
    'Waiting for the daemon to finish its work…',
  ],
  stopping: [{ phase: 'stopping' }, 'Waiting for the daemon to stop…'],
  stop_detail: [{ phase: 'stop_detail', slow: false }, 'Waiting for the daemon to stop…'],
  installing: [{ phase: 'installing' }, 'Installing the update…'],
  starting_daemon: [{ phase: 'starting_daemon' }, 'Starting the daemon…'],
  relaunching: [{ phase: 'relaunching' }, 'Reopening GIT STRATA…'],
  reconciling: [{ phase: 'reconciling' }, 'Finishing the update…'],
  waiting_daemon: [{ phase: 'waiting_daemon', since }, 'Waiting for the daemon to respond…'],
  done: [{ phase: 'done' }, 'Updated to 0.3.1'],
  daemon_failed: [
    { phase: 'daemon_failed', reason: 'store_unavailable' },
    "Daemon didn't come back after the update",
  ],
  waiting_permission: [
    { phase: 'waiting_permission' },
    'Waiting for macOS permission (Files and Folders)…',
  ],
  permission_pending: [
    { phase: 'permission_pending' },
    'The daemon is waiting for macOS permission (Files and Folders)',
  ],
  waiting_startup: [
    { phase: 'waiting_startup', stage: 'Migrating store schema' },
    'The daemon is starting: Migrating store schema…',
  ],
  startup_pending: [
    { phase: 'startup_pending', stage: 'Migrating store schema' },
    'The daemon is still starting: Migrating store schema',
  ],
  cancelled: [{ phase: 'cancelled' }, 'Update cancelled'],
  not_starting: [{ phase: 'not_starting' }, 'Nothing installed; the daemon is not starting'],
  install_failed_unchanged: [
    { phase: 'install_failed_unchanged' },
    'Update failed; still on 0.3.0',
  ],
  restored: [{ phase: 'restored', from: '0.3.0' }, 'Update failed; restored 0.3.0'],
  restore_failed: [{ phase: 'restore_failed' }, 'GIT STRATA could not restore itself'],
  cancel_blocked: [{ phase: 'cancel_blocked' }, 'Install a matching or newer GIT STRATA'],
  bootout_failed: [{ phase: 'bootout_failed' }, 'Update failed; still on 0.3.0'],
  fence_uncertain: [{ phase: 'fence_uncertain' }, 'Could not confirm the daemon stopped'],
} satisfies { [P in UpdateState['phase']]: [Extract<UpdateState, { phase: P }>, string] };

describe('update progress', () => {
  for (const [state, copy] of Object.values(phases)) {
    test(state.phase, () => expect(updateCopy(state, '0.3.0', '0.3.1')).toBe(copy));
  }

  test('drain lists admitted and background work with cancel and no force action', () => {
    const html = renderToStaticMarkup(
      <UpdateProgressContent
        {...progress}
        onCancel={noop}
        state={{
          phase: 'draining',
          inflight: [{ method: 'publish', repo: '<repo>', phase: 'confirming', started_at: since }],
          background: [
            {
              repo: 'git-strata',
              method: 'catch_up',
              session: null,
              since: { secs_since_epoch: 0, nanos_since_epoch: 0 },
            },
          ],
        }}
      />
    );
    expect(html).toContain(
      'publish · &lt;repo&gt; · Waiting for someone to answer a Touch ID prompt'
    );
    expect(html).toContain('catch_up · git-strata');
    expect(html).toContain('>Cancel<');
    expect(html).not.toContain('Force');
  });

  test('drain with daemon blockers names background passes and the restart copy lists them', () => {
    const state: Extract<UpdateState, { phase: 'draining' }> = {
      phase: 'draining',
      inflight: [],
      background: [],
      blockers: [
        { kind: 'background_pass', name: 'du_scan', started_at: '2026-11-17T12:00:00Z' },
        {
          kind: 'session_queue',
          session: 's-abc',
          method: 'gc_trash',
          since: '2026-11-17T12:00:00Z',
        },
      ],
      waited_s: 10,
      hidden: false,
    };
    expect(updateCopy(state, '0.3.0', '0.3.1')).toMatch(/^Waiting for: size scan/);
    const html = renderToStaticMarkup(
      <UpdateProgressContent {...progress} state={state} onCancel={noop} />
    );
    expect(html).toContain('Daemon tasks');
    expect(html).toContain('size scan');
    expect(html).toContain('gc_trash for s-abc');
  });

  test('a legacy daemon that is busy with unlisted work says so', () => {
    const state: UpdateState = {
      phase: 'draining',
      inflight: [],
      background: [],
      blockers: [],
      hidden: true,
    };
    const html = renderToStaticMarkup(
      <UpdateProgressContent {...progress} state={state} onCancel={noop} />
    );
    expect(html).toContain('The daemon reports work this version can&#x27;t list.');
    expect(updateCopy(state, '0.3.0', '0.3.1')).toBe(
      "The daemon reports work this version can't list."
    );
  });

  test('slow stop exposes Keep waiting and Cancel', () => {
    const html = renderToStaticMarkup(
      <UpdateProgressContent {...progress} state={{ phase: 'stopping' }} slowStop onCancel={noop} />
    );
    expect(html).toContain('The daemon is taking long to stop');
    expect(html).toContain('>Keep waiting<');
    expect(html).toContain('>Cancel<');
  });

  test('a download shows bytes, percent and Cancel, and leaves the install untouched', () => {
    const state = {
      phase: 'downloading',
      pct: 41,
      received: 13_200_000,
      total: 32_000_000,
    } as const;
    const operation: UpdateOperation = {
      kind: 'install',
      target: { version: '0.3.5', store_schema: 8 },
      state,
      since: 0,
      running: true,
    };
    const html = renderToStaticMarkup(
      <UpdateProgressContent {...progress} state={state} operation={operation} onCancel={noop} />
    );
    expect(updateCopy(state, '0.3.0', '0.3.5')).toBe('Downloading 0.3.5 · 41% (13.2 of 32.0 MB)');
    expect(html).toContain('Downloading 0.3.5 · 41% (13.2 of 32.0 MB)');
    expect(html).toContain('>Cancel<');
  });

  test('a snapshot-only drain shows Cancel and disables it while cancellation is pending', () => {
    const html = renderToStaticMarkup(
      <UpdateProgressContent
        {...progress}
        state={phases.draining[0]}
        onCancel={noop}
        cancelPending
      />
    );
    expect(html).toContain('Cancelling…');
    expect(html).toMatch(/<button[^>]+disabled=""[^>]*><span>Cancel<\/span>/);
  });

  test('daemon failure exposes diagnostics, the reason and manual recovery', () => {
    const html = renderToStaticMarkup(
      <UpdateProgressContent {...progress} state={phases.daemon_failed[0]} />
    );
    expect(html).toContain('role="alert"');
    expect(joined(html)).toContain(DAEMON_LOG);
    expect(html).toMatch(/GitHub releases<\/span><\/a> and reinstall/);
    expect(html).toContain('Copy diagnostics');
    expect(html).toContain('store_unavailable');
    expect(html).toContain('store/backups/');
    expect(html).toContain('GitHub releases');
    expect(html).not.toContain('Install update again');
    expect(html).not.toContain('Start daemon');
    expect(html).not.toContain('Roll back to');

    const eligible = renderToStaticMarkup(
      <UpdateProgressContent
        {...progress}
        state={phases.daemon_failed[0]}
        recovery={{ start: noop, rollback: { version: '0.3.0', run: noop } }}
      />
    );
    expect(eligible).toContain('Start daemon');
    expect(eligible).toContain('Roll back to 0.3.0');
  });

  test('a refused restart says what still runs, how long it waited, and offers Try again', () => {
    const operation: UpdateOperation = {
      kind: 'restart',
      state: { phase: 'idle' },
      since: 0,
      running: false,
      error: {
        code: 'Busy',
        message: 'native text',
        detail: {
          reason: 'drain_timeout',
          waited_s: 185,
          blockers: [
            {
              kind: 'request',
              method: 'push',
              repo: 'staff-api',
              phase: 'locked',
              started_at: '2026-12-02T12:19:11Z',
            },
          ],
        },
      },
    };
    const html = renderToStaticMarkup(
      <UpdateProgressContent
        {...progress}
        state={operation.state}
        operation={operation}
        onRetry={noop}
        retryLabel="Try again"
      />
    );
    expect(html).toContain('stayed busy for 3 min 5 s');
    expect(html).toContain('Still running: push staff-api');
    expect(html).toContain('>Try again<');
  });

  test('a restart that ends waiting for permission is a closable terminal state', () => {
    const state: UpdateState = { phase: 'permission_pending' };
    const operation: UpdateOperation = { kind: 'restart', state, since: 0, running: false };
    expect(canDismissUpdateProgress(state, operation, null)).toBe(true);
    const html = renderToStaticMarkup(
      <UpdateProgressContent
        {...progress}
        state={state}
        operation={operation}
        onClose={noop}
        onRetry={noop}
        retryLabel="Finish restart"
      />
    );
    expect(html).toContain('Privacy &amp; Security → Files and Folders');
    expect(html).toContain('It does not restart the daemon again.');
    expect(html).toContain('>Close<');
    expect(html).toContain('>Finish restart<');
  });

  test('a daemon that is slow to start is no failure: the dialog can be closed and names the step', () => {
    const [state] = phases.waiting_startup;
    const operation: UpdateOperation = { kind: 'restart', state, since: 0, running: true };
    for (const restartStatus of ['expected', 'unknown'] as const) {
      expect(canDismissUpdateProgress(state, operation, restartStatus)).toBe(true);
      const html = renderToStaticMarkup(
        <UpdateProgressContent
          {...progress}
          state={state}
          operation={operation}
          restartStatus={restartStatus}
          onClose={noop}
        />
      );
      expect(html).toContain('role="status"');
      expect(html).not.toContain('role="alert"');
      expect(html).toContain(css.pulse);
      expect(html.match(/You can close this dialog[^<]*/g)).toEqual([
        'You can close this dialog while the daemon starts.',
      ]);
    }
    // A daemon older than 0.3.15 names no step.
    expect(updateCopy({ phase: 'waiting_startup' })).toBe('The daemon is starting…');
    expect(updateCopy({ phase: 'startup_pending' })).toBe('The daemon is still starting');
  });

  test('a restart that ends while the daemon is still starting offers Finish restart', () => {
    const [state] = phases.startup_pending;
    const operation: UpdateOperation = { kind: 'restart', state, since: 0, running: false };
    expect(canDismissUpdateProgress(state, operation, null)).toBe(true);
    const html = renderToStaticMarkup(
      <UpdateProgressContent
        {...progress}
        state={state}
        operation={operation}
        onClose={noop}
        onRetry={noop}
        retryLabel="Finish restart"
        recovery={{ start: noop, rollback: { version: '0.3.0', run: noop } }}
      />
    );
    expect(html).toContain('role="status"');
    expect(html).not.toContain('role="alert"');
    expect(html).not.toContain(css.error);
    expect(html).toContain('Nothing failed');
    expect(html).toContain('It does not restart the daemon again.');
    expect(html).not.toContain('Files and Folders');
    expect(html).toContain('>Finish restart<');
    for (const recovery of ['Roll back to', 'Start daemon', 'Copy diagnostics'])
      expect(html).not.toContain(recovery);
  });

  test('a phase this window does not know still says something and can be closed', () => {
    const state = { phase: 'a_later_phase' } as unknown as UpdateState;
    const operation: UpdateOperation = { kind: 'restart', state, since: 0, running: true };
    expect(canDismissUpdateProgress(state, operation, null)).toBe(true);
    expect(canDismissUpdateProgress(state, null, null)).toBe(true);
    const html = renderToStaticMarkup(
      <UpdateProgressContent {...progress} state={state} operation={operation} onClose={noop} />
    );
    expect(html).toContain('Unknown step (a_later_phase)');
    expect(html).toContain('>Close<');
  });

  test('restart, Move and Setup each finish a permission wait with their own click', () => {
    for (const [kind, action, again] of [
      ['restart', 'Finish restart', 'It does not restart the daemon again.'],
      ['move', 'Finish move', 'It only checks the daemon again.'],
      ['setup', 'Finish setup', 'It does not set up the daemon again.'],
    ] as const) {
      const copy = pendingCopy(kind, 'permission_pending');
      expect(copy.action).toBe(action);
      expect(copy.hint).toContain('Privacy & Security → Files and Folders');
      expect(copy.hint).toContain(`then click ${action}.`);
      expect(copy.hint).toContain(again);

      // Still starting: the same click, and nothing to allow.
      const starting = pendingCopy(kind, 'startup_pending');
      expect(starting.title).toBe('The daemon is still starting.');
      expect(starting.action).toBe(action);
      expect(starting.hint).toContain(`click ${action}`);
      expect(starting.hint).toContain(again);
      expect(starting.hint).not.toContain('Files and Folders');
    }
  });

  test('a failed download includes the target and can be retried', () => {
    const operation: UpdateOperation = {
      kind: 'install',
      target,
      state: { phase: 'verifying_bundle' },
      since: 0,
      running: false,
      error: { code: 'InvalidInput', message: 'signature mismatch', detail: null },
    };
    const html = renderToStaticMarkup(
      <UpdateProgressContent
        {...progress}
        state={operation.state}
        operation={operation}
        onRetry={noop}
      />
    );
    expect(html).toContain('Couldn&#x27;t download 0.3.1 (signature mismatch)');
    expect(html).toContain('>Retry<');
    expect(retryableDownload(operation)).toBe(true);
    const manual: UpdateOperation = {
      ...operation,
      error: {
        code: 'Unsupported',
        message: 'Update by hand',
        detail: {
          reason: 'below_min_updatable_from',
          url: 'https://github.com/dickwu/git-strata/releases/download/v0.3.1/Git-Strata_0.3.1_arm64.dmg',
        },
      },
    };
    expect(retryableDownload(manual)).toBe(false);
    const manualHtml = renderToStaticMarkup(
      <UpdateProgressContent {...progress} state={manual.state} operation={manual} />
    );
    expect(manualHtml).toContain('Install it by hand');
    expect(manualHtml).toContain('Download the disk image');
    expect(manualHtml).not.toContain('>Retry<');
  });

  test('the log path is a row with its own Copy; Copy diagnostics is the first footer button', () => {
    const html = renderToStaticMarkup(
      <UpdateProgressContent
        {...progress}
        state={phases.daemon_failed[0]}
        recovery={{ start: noop }}
        onClose={noop}
      />
    );
    expect(html).toContain('>Daemon log</dt>');
    expect(html).toContain('aria-label="Copy daemon log path"');
    expect(moduleCss).not.toMatch(/^\.code\b/m);
    expect(html).toContain(`<code class="mono ${facts.path}">`);
    const footerAt = html.indexOf(`class="${css.footer}"`);
    expect(footerAt).toBeGreaterThan(0);
    expect(html.slice(0, footerAt)).not.toContain('Copy diagnostics');
    const footer = html.slice(footerAt);
    expect(footer.indexOf('Copy diagnostics')).toBeGreaterThan(0);
    expect(footer.indexOf('Copy diagnostics')).toBeLessThan(footer.indexOf('Start daemon'));
    expect(footer.indexOf('Start daemon')).toBeLessThan(footer.indexOf('>Close<'));
    expect(html).toContain('<code class="inline-code">store/backups/</code>');
  });

  test('no footer when there is nothing to press', () => {
    const html = renderToStaticMarkup(
      <UpdateProgressContent {...progress} state={phases.stopping[0]} />
    );
    expect(html).not.toContain(`class="${css.footer}"`);
  });

  test('a busy update shows the breathing dot; a failed or finished one does not', () => {
    const dot = `<span class="${css.pulse}" aria-hidden="true"></span>`;
    const busy = renderToStaticMarkup(
      <UpdateProgressContent {...progress} state={phases.installing[0]} />
    );
    expect(busy).toContain(`<p role="status" class="${css.line}">${dot}Installing the update…</p>`);
    for (const state of [phases.done[0], phases.daemon_failed[0], phases.cancelled[0]]) {
      expect(
        renderToStaticMarkup(<UpdateProgressContent {...progress} state={state} />)
      ).not.toContain(css.pulse);
    }
    const errored = renderToStaticMarkup(
      <UpdateProgressContent
        {...progress}
        state={phases.installing[0]}
        operation={{
          kind: 'install',
          state: phases.installing[0],
          since: 0,
          running: false,
          error: { code: 'Io', message: 'Disk full', detail: null },
        }}
      />
    );
    expect(errored).not.toContain(css.pulse);
    expect(rule('.pulse')).toMatch(/animation:\s*breathe/);
    expect(rule('.pulse')).toMatch(/margin-top:\s*6px/);
    expect(rule('.line')).toMatch(/align-items:\s*flex-start/);
    expect(moduleCss).toMatch(/@keyframes breathe\b/);
  });

  test('drain work is a styled list and an unlisted-work note is a paragraph, not an orphan dd', () => {
    const hidden = renderToStaticMarkup(
      <UpdateProgressContent
        {...progress}
        state={{ phase: 'draining', inflight: [], background: [], hidden: true }}
      />
    );
    expect(hidden).toContain(
      `<div class="${css.work}"><p>The daemon reports work this version can&#x27;t list.</p></div>`
    );
    expect(hidden).not.toContain('<dd');
    const listed = renderToStaticMarkup(
      <UpdateProgressContent
        {...progress}
        state={{
          phase: 'draining',
          inflight: [{ method: 'publish', repo: 'r', phase: 'running', started_at: since }],
          background: [],
          hidden: true,
        }}
      />
    );
    expect(listed).toMatch(
      new RegExp(
        `<div class="${css.work}"><dl><dt>Requests in progress</dt><dd>publish · r</dd></dl><p>`
      )
    );
    expect(rule('.work dt')).toMatch(/font-weight:\s*600/);
    expect(rule('.work dd')).toMatch(/margin:\s*0/);
    expect(rule('.work dd')).toMatch(/color:\s*var\(--text-muted\)/);
  });

  test('the skill action and its command are one grouped block', () => {
    const html = renderToStaticMarkup(
      <UpdateProgressContent
        {...progress}
        state={phases.done[0]}
        updateSkill={() => Promise.resolve('')}
      />
    );
    expect(html).toContain(`<div class="${css.group}">`);
    expect(rule('.group')).toMatch(/gap:\s*8px/);
    expect(rule('.group')).toMatch(/justify-items:\s*start/);
    expect(rule('.group .notes')).toMatch(/justify-self:\s*stretch/);
  });

  test('the progress dialog title is a plain title span', () => {
    const src = readFileSync(join(import.meta.dir, 'UpdateDialogs.tsx'), 'utf8');
    expect(src).toMatch(/<span className=\{css\.title\}>\s*\{operation\?\.kind === 'restart'/);
  });

  test('an uncertain fence keeps diagnostics without suggesting a disk image reinstall', () => {
    const html = renderToStaticMarkup(
      <UpdateProgressContent {...progress} state={phases.fence_uncertain[0]} />
    );
    expect(html).toContain('launch agent may still be disabled');
    expect(html).toContain('Copy diagnostics');
    expect(html).not.toContain('GitHub releases');
  });

  test('a successful install offers the skill action when its fixed runner is connected', () => {
    const done = phases.done[0];
    const html = renderToStaticMarkup(
      <UpdateProgressContent {...progress} state={done} updateSkill={async () => '<output>'} />
    );
    expect(html).toContain('>Update git-strata skill<');
    expect(html).toContain('npx skills update git-strata -g');
    const fallback = renderToStaticMarkup(<UpdateProgressContent {...progress} state={done} />);
    expect(fallback).toContain('Update the git-strata skill from Terminal');
    expect(fallback).not.toContain('>Update git-strata skill<');
  });

  test('the skill output reads as Terminal shows it in the end, also after a failure', () => {
    const frame = (text: string) => `\u001b[1G\u001b[J${text}`;
    const spinner = `\u001b[?25l◒  Cloning${frame('◐  Cloning')}${frame('◇  Found 1 skill\n')}`;
    const shown = (output: string, error?: boolean) =>
      renderToStaticMarkup(<SkillOutput output={output} error={error} />);
    const box = (role: string, text: string) =>
      `<pre class="${css.notes}" role="${role}">${text}</pre>`;

    expect(shown(`${spinner}\u001b[?25h✓ Updated git-strata\n`)).toBe(
      box('status', '◇  Found 1 skill\n✓ Updated git-strata')
    );
    expect(shown(`${spinner}✗ Failed to update <b>\n\nError: offline\n`, true)).toBe(
      box('alert', '◇  Found 1 skill\n✗ Failed to update &lt;b&gt;\n\nError: offline')
    );
    // A command that printed nothing a terminal shows still has an answer.
    expect(shown('\u001b[?25l\u001b[?25h')).toBe(box('status', 'git-strata skill updated'));
    expect(shown('\n', true)).toBe(box('alert', 'Couldn&#x27;t update the git-strata skill'));
    const src = readFileSync(join(import.meta.dir, 'UpdateDialogs.tsx'), 'utf8');
    expect(src).toContain('<SkillOutput {...skillResult} />');
  });
});

describe('update confirmation and settings', () => {
  test('notes are plain text and only the matching HTTPS release link is offered', () => {
    const notes_url = 'https://github.com/dickwu/git-strata/releases/tag/v0.3.1';
    const html = renderToStaticMarkup(
      <ConfirmUpdateContent
        {...confirm}
        liveSchema={8}
        target={{ ...target, notes: '<b>hello</b>\n[bad](javascript:alert(1))', notes_url }}
      />
    );
    expect(html).toContain('&lt;b&gt;hello&lt;/b&gt;\n[bad](javascript:alert(1))');
    expect(html).not.toContain('<b>hello</b>');
    expect(html).not.toContain('href="javascript:');
    expect(html).toContain(`href="${notes_url}"`);
    expect(html.match(/<a [^>]*releases\/tag[^>]*>/)?.[0]).toContain(css.link);
    expect(html).toContain('>Active sessions</dt>');
    expect(html).toContain('>Follow the app<');
    expect(html).toContain('>Later<');
    expect(html).toContain('Skip this version');
    expect(
      releaseNotesUrl({ ...target, notes_url: 'https://example.test/releases/tag/v0.3.1' })
    ).toBeUndefined();
  });

  test('the confirmation is a facts grid with Skip this version first in the footer', () => {
    const html = renderToStaticMarkup(
      <ConfirmUpdateContent {...confirm} liveSchema={8} target={target} />
    );
    expect(html).not.toContain('ant-descriptions');
    const row = (label: string) =>
      html.match(new RegExp(`>${label}</dt><dd[^>]*>(.*?)</dd>`))?.[1] ?? '';
    expect(row('App')).toBe('<span class="mono">0.3.0 → 0.3.1</span>');
    expect(row('Daemon')).toBe('<span class="mono">0.3.0 → 0.3.1</span>');
    expect(row('Command-line tools')).toBe('Follow the app');
    expect(row('Active sessions')).toBe(`<span class="${facts.figure}">2</span>`);
    const unknown = renderToStaticMarkup(
      <ConfirmUpdateContent {...confirm} activeSessions={undefined} target={target} />
    );
    expect(unknown).toContain('<span class="muted">Unavailable</span>');
    const footer = html.slice(html.indexOf(`class="${css.footer}"`));
    expect(footer.indexOf('Skip this version')).toBeGreaterThan(0);
    expect(footer.indexOf('Skip this version')).toBeLessThan(footer.indexOf('>Later<'));
    expect(footer.indexOf('>Later<')).toBeLessThan(footer.indexOf('>Update<'));
  });

  test('the consent reads as a banner: body-colour text, inline code, no amber words', () => {
    const html = renderToStaticMarkup(
      <ConfirmUpdateContent {...confirm} liveSchema={7} target={target} />
    );
    expect(html).toContain(`<div class="${css.consent}"><p>`);
    expect(html).toContain('<code class="inline-code">store/backups/</code>');
    expect(rule('.consent')).toMatch(/border-left:\s*2px solid var\(--sev-amber\)/);
    expect(moduleCss).not.toMatch(/^\.warning\b/m);
    expect(rule('.consent')).not.toMatch(/(^|[;\s])color:/);
    expect(rule('.link')).toMatch(/justify-self:\s*start/);
    expect(rule('.consent :global(.ant-checkbox-wrapper)')).toMatch(/justify-self:\s*start/);
  });

  test('the manual steps are numbered and the Homebrew command sits below its words', () => {
    const url =
      'https://github.com/dickwu/git-strata/releases/download/v0.3.1/Git-Strata_0.3.1_arm64.dmg';
    const notes_url = 'https://github.com/dickwu/git-strata/releases/tag/v0.3.1';
    const html = renderToStaticMarkup(
      <ConfirmUpdateContent
        {...confirm}
        appVersion="0.2.3"
        target={{
          ...target,
          min_updatable_from: '0.3.0',
          manual_download_url: url,
          notes_url,
        }}
      />
    );
    expect(html).toContain(`<ol class="${css.steps}">`);
    expect(html).toContain(`Homebrew:<div class="${css.command}"><span class="copy-command">`);
    expect(rule('.steps')).toMatch(/list-style:\s*decimal/);
    expect(rule('.steps ul')).toMatch(/list-style:\s*disc/);
    // Release notes on the left; Close, then the primary download last.
    const footer = html.slice(html.indexOf(`class="${css.footer}"`));
    const at = (text: string) => footer.indexOf(text);
    expect(at('Release notes')).toBeGreaterThan(0);
    expect(at('Release notes')).toBeLessThan(at('>Close<'));
    expect(at('>Close<')).toBeLessThan(at('Download the disk image'));
    const download = footer.match(/<a [^>]*\.dmg"[^>]*>/)?.[0] ?? '';
    expect(download).toContain('ant-btn-primary');
    expect(footer.match(/<a [^>]*releases\/tag[^>]*>/)?.[0]).toContain(css.lead);
  });

  test('a rising or unknown live schema requires acknowledgement', () => {
    expect(schemaWarning(8, 7)).toBe(true);
    expect(schemaWarning(8, undefined)).toBe(true);
    expect(schemaWarning(8, 8)).toBe(false);
    expect(schemaWarning(7, 8)).toBe(false);
    const known = renderToStaticMarkup(
      <ConfirmUpdateContent {...confirm} liveSchema={7} target={target} />
    );
    expect(known).toContain('This update upgrades the store from schema 7 to schema 8');
    expect(known).toContain('store/backups/');
    expect(known).toContain('I understand');
    expect(known).toMatch(/<button[^>]+disabled=""[^>]*><span>Update<\/span>/);
    const unknown = renderToStaticMarkup(<ConfirmUpdateContent {...confirm} target={target} />);
    expect(unknown).toContain('The current store schema is unknown');
    expect(unknown).toContain('I understand');
    const unchanged = renderToStaticMarkup(
      <ConfirmUpdateContent {...confirm} liveSchema={8} target={target} />
    );
    expect(unchanged).not.toContain('I understand');
    expect(unchanged).not.toContain('disabled');
  });

  test('a native below-minimum offer shows only a verified disk-image link', () => {
    const url =
      'https://github.com/dickwu/git-strata/releases/download/v0.3.1/Git-Strata_0.3.1_arm64.dmg';
    const manual = {
      ...target,
      min_updatable_from: '0.3.0',
      manual_download_url: url,
      manual_reason: 'Its updater <b>stops</b> early.',
    };
    const html = renderToStaticMarkup(
      <ConfirmUpdateContent {...confirm} appVersion="0.2.3" target={manual} />
    );
    expect(html).toContain('GIT STRATA 0.2.3 can’t install this update from inside the app.');
    expect(html).toContain('Its updater &lt;b&gt;stops&lt;/b&gt; early.');
    expect(html).toContain('In-app updates start at 0.3.0');
    expect(html).toContain('brew upgrade --cask dickwu/tap/git-strata-desktop'.split(' ')[0]);
    expect(html).toContain('aria-label="Copy brew upgrade --cask dickwu/tap/git-strata-desktop"');
    expect(html).toContain('Restart daemon');
    expect(html).toContain(`href="${url}"`);
    expect(html).not.toContain('>Update<');
    expect(html).not.toContain('I understand');

    const untrusted = { ...manual, manual_download_url: 'https://example.test/installer.dmg' };
    const refused = renderToStaticMarkup(<ConfirmUpdateContent {...confirm} target={untrusted} />);
    expect(refused).toContain('install this update from inside the app');
    expect(refused).not.toContain(untrusted.manual_download_url);
    expect(refused).not.toContain('>Update<');
  });

  test('only a verified in-app offer reaches confirmation', () => {
    const render = (eligibility?: InstallEligibility, missingDrain = false) =>
      renderToStaticMarkup(
        <ConfirmUpdateContent
          {...confirm}
          target={target}
          eligibility={eligibility}
          missingDrain={missingDrain}
          onOpenSetup={noop}
        />
      );
    const formula = render({ version: target.version, kind: 'move' });
    expect(formula).toContain('Move the daemon into the app first');
    expect(formula).toContain('Open Daemon panel');
    expect(formula).not.toContain('>Update<');
    const fresh = render({ version: target.version, kind: 'setup' });
    expect(fresh).toContain('Set up the daemon first');
    expect(fresh).not.toContain('>Update<');
    expect(render()).not.toContain('>Update<');
    expect(render({ version: '0.3.2', kind: 'eligible' })).not.toContain('>Update<');
    expect(render(confirm.eligibility, true)).not.toContain('>Update<');
    expect(render(confirm.eligibility)).toContain('>Update<');
  });

  test('a verified schema refusal opens consent copy instead of suggesting a download retry', () => {
    const operation: UpdateOperation = {
      kind: 'install',
      target: { ...target, store_schema: 7 },
      state: { phase: 'verifying_bundle' },
      since: 0,
      running: false,
      error: {
        code: 'NotConfirmed',
        message: 'Confirm the store upgrade',
        detail: { reason: 'schema_acknowledgement_required', from_schema: 7, to_schema: 8 },
      },
    };
    expect(retryableDownload(operation)).toBe(false);
    expect(operationErrorCopy(operation)).toBe('Confirm the store upgrade');
    const html = renderToStaticMarkup(
      <SchemaAcknowledgementContent
        from={7}
        to={8}
        previousVersion="0.3.0"
        action="Update"
        onLater={noop}
        onConfirm={noop}
      />
    );
    expect(html).toContain('This update upgrades the store from schema 7 to schema 8');
    expect(html).toContain('I understand');
    expect(html).toContain('>Later<');
    expect(html).toMatch(/<button[^>]+disabled=""[^>]*><span>Update<\/span>/);
  });

  test('the settings control is default-on and the manual action remains available', () => {
    const html = renderToStaticMarkup(<UpdateSettingsContent state={idle} onCheck={noop} />);
    expect(html).toContain('Check for updates automatically');
    expect(html).toContain('checked=""');
    expect(html).toContain('GitHub receives your IP address');
    expect(html).toContain('Check for updates<');
    const controlled = renderToStaticMarkup(
      <UpdateSettingsContent
        state={{ phase: 'check_failed' }}
        automatic={false}
        onAutomaticChange={noop}
        onCheck={noop}
      />
    );
    expect(controlled).not.toContain('disabled=""');
    expect(controlled).not.toContain('checked=""');
    expect(controlled).toContain('Couldn&#x27;t check for updates');
    expect(controlled).toMatch(new RegExp(`<p role="alert" class="${css.error}">Couldn`));
  });

  test('Open at login is default-off and follows the OS state when a handler is given', () => {
    const html = renderToStaticMarkup(<OpenAtLoginContent />);
    expect(html).toContain('Open at login');
    expect(html).toContain('data-testid="open-at-login"');
    expect(html).toContain('disabled=""');
    expect(html).not.toContain('checked=""');
    const on = renderToStaticMarkup(<OpenAtLoginContent enabled onEnabledChange={noop} />);
    expect(on).toContain('checked=""');
    expect(on).not.toContain('disabled=""');
  });

  test('Settings has two titled sections; each help is a muted caption under its checkbox', () => {
    const general = renderToStaticMarkup(<OpenAtLoginContent enabled onEnabledChange={noop} />);
    expect(general).toMatch(/<section[^>]*aria-labelledby[^>]*><h2[^>]*>General<\/h2>/);
    const updates = renderToStaticMarkup(
      <UpdateSettingsContent state={idle} automatic onAutomaticChange={noop} onCheck={noop} />
    );
    expect(updates).toMatch(/<section[^>]*aria-labelledby[^>]*><h2[^>]*>Updates<\/h2>/);
    const caption = `<p class="${css.caption} ${css.help}">`;
    expect(general).toContain(`${caption}Start GIT STRATA in the menu bar`);
    expect(updates).toContain(`${caption}Update checks make one HTTPS request`);
    expect(rule('.setting :global(.ant-checkbox-wrapper)')).toMatch(/justify-self:\s*start/);
    expect(rule('.error')).toMatch(/color:\s*var\(--sev-red\)/);
    expect(rule('.caption')).toMatch(/padding-left:\s*24px/);
    expect(rule('.help')).toMatch(/color:\s*var\(--text-muted\)/);
  });

  test('the saving or error line follows the help, under the checkbox', () => {
    const at = (html: string, text: string) => html.indexOf(text);
    const saving = renderToStaticMarkup(
      <OpenAtLoginContent enabled onEnabledChange={noop} saving />
    );
    expect(saving).toContain(
      `<output class="${css.caption} ${css.help}">Saving preference…</output>`
    );
    expect(at(saving, 'Start GIT STRATA')).toBeLessThan(at(saving, 'Saving preference'));
    const failed = renderToStaticMarkup(
      <UpdateSettingsContent
        state={idle}
        onAutomaticChange={noop}
        error="Disk full"
        onCheck={noop}
      />
    );
    expect(failed).toContain(`<p role="alert" class="${css.caption} ${css.error}">Disk full</p>`);
    expect(at(failed, 'Update checks make')).toBeLessThan(at(failed, 'Disk full'));
    // An error replaces the saving line.
    const both = renderToStaticMarkup(
      <UpdateSettingsContent
        state={idle}
        onAutomaticChange={noop}
        saving
        error="Nope"
        onCheck={noop}
      />
    );
    expect(both).not.toContain('Saving preference');
  });

  test('Check for updates and the primary Update sit in the Settings footer', () => {
    const html = renderToStaticMarkup(
      <UpdateSettingsContent
        state={{ phase: 'available', target }}
        onCheck={noop}
        onUpdate={noop}
      />
    );
    const footer = html.slice(html.indexOf(`class="${css.footer}"`));
    expect(footer.indexOf('Check for updates<')).toBeGreaterThan(0);
    expect(footer.indexOf('Check for updates<')).toBeLessThan(footer.indexOf('Update to 0.3.1'));
    expect(html.slice(0, html.indexOf(`class="${css.footer}"`))).not.toContain('<button');
  });

  test('an offer reads as a sentence in the status line, so the footer button is the only "Update to X"', () => {
    const html = renderToStaticMarkup(
      <UpdateSettingsContent
        state={{ phase: 'available', target }}
        onCheck={noop}
        onUpdate={noop}
      />
    );
    expect(html).toContain('Update 0.3.1 is available.');
    expect(html.match(/Update to 0\.3\.1/g)?.length).toBe(1);
    const body = html.slice(0, html.indexOf(`class="${css.footer}"`));
    expect(body).not.toContain('Update to 0.3.1');
    // Without an update action the offer still reads the same.
    expect(
      renderToStaticMarkup(
        <UpdateSettingsContent state={{ phase: 'available', target }} onCheck={noop} />
      )
    ).toContain('Update 0.3.1 is available.');
  });

  test('the Settings dialog wraps its sections in one stack and has a plain title span', () => {
    const src = readFileSync(join(import.meta.dir, 'UpdateControls.tsx'), 'utf8');
    expect(src).toMatch(/title=\{<span className=\{css\.title\}>Settings<\/span>\}/);
    expect(src).toMatch(
      /<div className=\{css\.stack\}>\s*<OpenAtLoginContent[\s\S]*<UpdateSettingsContent/
    );
  });

  test('Versions shows the app, daemon, PID and uptime from its real fields', () => {
    const html = renderToStaticMarkup(
      <VersionContent
        appVersion="0.3.1"
        now={Date.parse(since) + 120_000}
        status={{
          version: '0.3.0',
          api: 2,
          pid: 357,
          started: since,
          holds: [],
          warnings: [],
          reconcile: { runs: 0, last: null },
          repo_waiting: {},
          verify: null,
        }}
        onRestart={noop}
        onSettings={noop}
        restarting={false}
      />
    );
    for (const text of [
      '0.3.1',
      '0.3.0 (api 2)',
      '357',
      '2.0 min',
      'Daemon program',
      'CLI on PATH',
      'Restart daemon',
    ]) {
      expect(html).toContain(text);
    }
  });

  test('Versions renders native program and CLI origin labels when supplied', () => {
    const program = '/Applications/GIT STRATA.app/Contents/MacOS/git-stratad';
    const html = renderToStaticMarkup(
      <VersionContent
        program={program}
        cli={[
          { path: '/opt/homebrew/bin/git-strata', label: 'this app' },
          { path: '/usr/local/bin/git-strata', label: 'Homebrew formula 0.3.0' },
        ]}
        now={0}
        restarting={false}
        onSettings={noop}
      />
    );
    const shown = joined(html);
    expect(shown).toContain(program);
    expect(shown).toContain('/opt/homebrew/bin/git-strata</code> · this app');
    expect(shown).toContain('/usr/local/bin/git-strata</code> · Homebrew formula 0.3.0');
  });

  test('the version modal states the update status once, with Update only for an offer', () => {
    const base = { now: 0, restarting: false, onSettings: noop, onUpdate: noop, onCheck: noop };
    const html = (update: VersionUpdate, extra: object = {}) =>
      renderToStaticMarkup(<VersionContent {...base} update={update} {...extra} />);
    const offer = { version: '0.3.2', store_schema: 8, notes: 'Fixes things' };
    const available = html({ kind: 'available', target: offer }, { status: { store_schema: 7 } });
    expect(available).toContain('Update 0.3.2 is available.');
    expect(available).toContain('Fixes things');
    expect(available).toContain('data-testid="version-update"');
    expect(available).toContain('from schema 7 to schema 8');
    expect(available).not.toContain('Up to date');
    expect(available).toContain('data-testid="version-check"');
    expect(available).toContain('Check for updates');
    const sameSchema = html({ kind: 'available', target: offer }, { status: { store_schema: 8 } });
    expect(sameSchema).not.toContain('upgrades the store');
    const checkedAt = Date.parse('2026-12-01T15:05:00-06:00');
    const current = html({ kind: 'up_to_date', version: '0.3.5', checkedAt });
    expect(current).toContain(`Up to date (0.3.5, checked ${formatCheckedAt(checkedAt)})`);
    expect(current).toContain('data-testid="version-check"');
    expect(current).toContain('Check for updates');
    const failed = html({ kind: 'failed', error: 'GitHub did not respond' });
    expect(failed).toContain('Couldn&#x27;t check for updates. GitHub did not respond');
    expect(failed).toContain('Check again');
    expect(failed).toContain('role="alert"');
    for (const [update, text] of [
      [{ kind: 'up_to_date' }, 'Up to date'],
      [{ kind: 'checking' }, 'Checking for updates…'],
      [{ kind: 'in_progress' }, 'An update is in progress'],
      [{ kind: 'skipped', version: '0.3.2' }, 'you skipped it'],
      [{ kind: 'failed' }, 'Check again'],
      [{ kind: 'unchecked' }, 'Check now'],
    ] as const) {
      const out = html(update);
      expect(out).toContain(text);
      expect(out).not.toContain('data-testid="version-update"');
    }
    expect(html({ kind: 'checking' })).toContain('data-testid="version-check"');
    expect(html({ kind: 'skipped', version: '0.3.2' })).toContain('Check for updates');
    expect(html({ kind: 'in_progress' })).not.toContain('data-testid="version-check"');
    // Without onCheck, the existing labels stay but there is no button.
    const noCheck = renderToStaticMarkup(
      <VersionContent
        now={0}
        restarting={false}
        onSettings={noop}
        update={{ kind: 'up_to_date' }}
      />
    );
    expect(noCheck).toContain('Up to date');
    expect(noCheck).not.toContain('data-testid="version-check"');
    // Facts only (no update prop): no Update row at all.
    expect(renderToStaticMarkup(<VersionContent {...base} />)).not.toContain('>Update<');
  });

  test('Store schema shows what the daemon reports', () => {
    const html = renderToStaticMarkup(
      <VersionContent
        now={0}
        restarting={false}
        onSettings={noop}
        status={{ store_schema: 7 } as DaemonStatus}
      />
    );
    expect(html).toContain('Store schema');
    expect(html).toContain('>7<');
  });

  test('the version modal has no setup actions, a bottom Settings link, and Restart only on request', () => {
    const base = { now: 0, restarting: false, onSettings: noop };
    const plain = renderToStaticMarkup(<VersionContent {...base} />);
    expect(plain).not.toContain('Restart daemon');
    expect(plain).not.toContain('Install CLI');
    expect(plain).not.toContain('Move');
    expect(plain.indexOf('Settings')).toBeGreaterThan(plain.indexOf('CLI on PATH'));
    expect(plain).toContain('data-testid="version-settings"');
    const drift = renderToStaticMarkup(<VersionContent {...base} onRestart={noop} />);
    expect(drift).toContain('Restart daemon');
    const restarting = renderToStaticMarkup(
      <VersionContent {...base} restarting onRestart={noop} />
    );
    expect(restarting).not.toContain('Restart daemon');
    expect(restarting).toContain('Restarting…');
  });
});

test('an unrecorded rollback handoff reads as a next step, not the raw error', () => {
  const operation: UpdateOperation = {
    kind: 'install',
    target,
    state: { phase: 'restore_failed' },
    since: 0,
    running: false,
    error: {
      code: 'Unknown',
      message:
        'GIT STRATA 0.3.6 is restored, but the rollback could not be finished for it: EACCES',
      detail: { reason: 'update_handoff_unrecorded', from: '0.3.6' },
    },
  };
  const copy = operationErrorCopy(operation);
  expect(copy).toContain('The rollback to GIT STRATA 0.3.6 is not finished');
  expect(copy).toContain('was not reopened');
  expect(copy).toContain('roll back again');
  expect(copy).not.toContain('EACCES');
  const unnamed = operationErrorCopy({
    ...operation,
    error: { ...operation.error!, detail: { reason: 'update_handoff_unrecorded' } },
  });
  expect(unnamed).toContain('The rollback to the earlier version is not finished');
});

const moduleCss = readFileSync(join(import.meta.dir, 'UpdateDialog.module.css'), 'utf8');
const factsCss = readFileSync(join(import.meta.dir, '..', 'Facts.module.css'), 'utf8');
/** Declarations of the rule whose selector is exactly `selector` (in the Facts sheet for the shared ones). */
const SHARED = ['.grid', '.seg', '.copy', '.value', '.figure'];
function rule(selector: string): string {
  const esc = selector.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
  const sheet = SHARED.includes(selector) ? factsCss : moduleCss;
  const m = sheet.match(new RegExp(`(?:^|\\n)${esc} \\{([^}]*)\\}`));
  if (!m) throw new Error(`rule ${selector} not found`);
  return m[1];
}

const versions = () =>
  renderToStaticMarkup(
    <VersionContent
      appVersion="0.3.1"
      now={Date.parse(since) + 120_000}
      status={
        { version: '0.3.0', api: 2, pid: 357, started: since, store_schema: 7 } as DaemonStatus
      }
      program="/Applications/GIT STRATA.app/Contents/MacOS/git-stratad"
      cli={[
        { path: '/opt/homebrew/bin/git-strata', label: 'this app' },
        { path: '/usr/local/bin/git-strata', label: 'Homebrew formula 0.3.0' },
      ]}
      restarting={false}
      onRestart={noop}
      onSettings={noop}
      update={{ kind: 'available', target: { version: '0.3.2', store_schema: 8 } }}
      onUpdate={noop}
      onCheck={noop}
    />
  );

test('Versions groups its facts under headings on one label/value grid', () => {
  const html = versions();
  const order = [
    '>Components</h2>',
    '>App</dt>',
    '>Daemon</dt>',
    '>Store schema</dt>',
    '>Running daemon</h2>',
    '>PID</dt>',
    '>Uptime</dt>',
    '>Install</h2>',
    '>Daemon program</dt>',
    '>CLI on PATH</dt>',
    '>Update</h2>',
    `class="${css.footer}"`,
  ].map((mark) => html.indexOf(mark));
  expect(order.every((i) => i >= 0)).toBe(true);
  expect([...order].sort((a, b) => a - b)).toEqual(order);
  // The grid is ours: no antd Descriptions, so no label colons.
  expect(html).not.toContain('ant-descriptions');
  expect(html).not.toMatch(/<dt[^>]*>[^<]*[:：]/);
  expect(html.match(/<dl /g)?.length).toBe(3);
  // The update status is a sentence under its heading, with no row and no button.
  const update = html.slice(html.indexOf('>Update</h2>'), html.indexOf(`class="${css.footer}"`));
  expect(update).toContain('Update 0.3.2 is available.');
  expect(update).not.toContain('<dt');
  expect(update).not.toContain('<button');
});

test('Versions sets identifiers in mono and words in the text face', () => {
  const html = versions();
  for (const id of ['0.3.1', '0.3.0 (api 2)', '7', '357']) {
    expect(html).toContain(`<span class="mono">${id}</span>`);
  }
  expect(html).toContain(`<span class="${facts.figure}">2.0 min</span>`);
  const restarting = renderToStaticMarkup(
    <VersionContent
      now={0}
      restarting
      onSettings={noop}
      status={{ version: '0.3.0', pid: 357, started: since } as DaemonStatus}
    />
  );
  expect(restarting).toContain('>Restarting…</dd>');
  expect(restarting.match(/<span class="muted">—<\/span>/g)?.length).toBe(2);
  expect(restarting).not.toContain('aria-label="Copy');
  const bare = renderToStaticMarkup(
    <VersionContent now={0} restarting={false} onSettings={noop} />
  );
  expect(bare.match(/<span class="muted">Not reported<\/span>/g)?.length).toBe(3);
  expect(bare).not.toContain('aria-label="Copy');
});

test('a path wraps only after a slash and still reads as one string', () => {
  const piece = (text: string) => `<span class="${facts.seg}">${text}</span>`;
  const html = versions();
  expect(html).toContain(
    `${['/Applications/', 'GIT STRATA.app/', 'Contents/', 'MacOS/', 'git-stratad'].map(piece).join('')}</code>`
  );
  expect(html).toContain(
    `${['/opt/', 'homebrew/', 'bin/', 'git-strata'].map(piece).join('')}</code> · this app`
  );
  for (const [program, pieces] of [
    ['/', ['/']],
    ['git-stratad', ['git-stratad']],
    ['~/bin/git-stratad', ['~/', 'bin/', 'git-stratad']],
    ['/usr//local/bin/', ['/usr//', 'local/', 'bin/']],
  ] as const) {
    const out = renderToStaticMarkup(
      <VersionContent now={0} restarting={false} onSettings={noop} program={program} />
    );
    expect(out).toContain(`>${pieces.map(piece).join('')}</code>`);
    expect(joined(out)).toContain(`>${program}</code>`);
  }
  // The pieces stop a break at the space and the hyphen; one longer than the line may break.
  expect(rule('.seg')).toMatch(/display:\s*inline-block/);
  expect(rule('.seg')).toMatch(/max-width:\s*100%/);
  expect(rule('.seg')).toMatch(/overflow-wrap:\s*anywhere/);
});

test('the PID and every path have a labelled Copy button beside selectable text', () => {
  const html = versions();
  for (const name of [
    'Copy PID',
    'Copy daemon program path',
    'Copy /opt/homebrew/bin/git-strata',
    'Copy /usr/local/bin/git-strata',
  ]) {
    expect(html).toContain(`aria-label="${name}"`);
  }
  expect(html.match(/<button type="button"[^>]*aria-label="Copy /g)?.length).toBe(4);
  // One live region per button, empty until a copy.
  expect(html.match(/<output class="sr-only"><\/output>/g)?.length).toBe(4);
  // The value is text next to its button, not inside it.
  expect(html).toContain('<span class="mono">357</span></span><button type="button"');
});

test('every action sits in the footer row with Settings, the primary one last', () => {
  const html = versions();
  const at = html.indexOf(`class="${css.footer}"`);
  const body = html.slice(0, at);
  const footer = html.slice(at);
  const order = [
    'data-testid="version-settings"',
    '>Restart daemon<',
    'data-testid="version-check"',
    'data-testid="version-update"',
  ].map((mark) => footer.indexOf(mark));
  expect(order.every((i) => i > 0)).toBe(true);
  expect([...order].sort((a, b) => a - b)).toEqual(order);
  for (const mark of ['version-settings', 'Restart daemon', 'version-check', 'version-update']) {
    expect(body).not.toContain(mark);
  }
  const button = (id: string) =>
    footer.match(new RegExp(`<button[^>]*data-testid="${id}"[^>]*>`))?.[0] ?? '';
  expect(button('version-update')).toContain('ant-btn-primary');
  expect(button('version-check')).not.toContain('ant-btn-primary');
  expect(button('version-settings')).toContain('ant-btn-link');
});

test('the footer check button is disabled while a check runs', () => {
  const html = renderToStaticMarkup(
    <VersionContent
      now={0}
      restarting={false}
      onSettings={noop}
      onCheck={noop}
      update={{ kind: 'checking' }}
    />
  );
  expect(html.match(/<button[^>]*data-testid="version-check"[^>]*>/)?.[0]).toContain('disabled=""');
  expect(html).toContain('<output>Checking for updates…</output>');
});

test('Versions layout: fixed label column, baseline rows, only values selectable', () => {
  expect(rule('.grid')).toMatch(/grid-template-columns:\s*120px minmax\(0, 1fr\)/);
  expect(rule('.grid')).toMatch(/align-items:\s*baseline/);
  for (const sel of ['.versions', '.title', '.copy']) {
    expect(rule(sel)).toMatch(/(?<!-)user-select:\s*none/);
    expect(rule(sel)).toMatch(/-webkit-user-select:\s*none/);
  }
  for (const sel of ['.value', '.status']) {
    expect(rule(sel)).toMatch(/(?<!-)user-select:\s*text/);
    expect(rule(sel)).toMatch(/-webkit-user-select:\s*text/);
  }
  // The rules the other update dialogs share are untouched.
  expect(rule('.stack')).toMatch(/padding-block:\s*6px/);
  expect(rule('.actions')).toMatch(/justify-content:\s*flex-end/);
});

test('the Versions modal unmounts its content when closed, its Copy tooltips with it', () => {
  const src = readFileSync(join(import.meta.dir, 'VersionModal.tsx'), 'utf8');
  expect(src.match(/<Modal\b[\s\S]*?\n\s*\/?>\n/)?.[0]).toMatch(/\bdestroyOnHidden\b/);
});

describe('Discard stale update', () => {
  const stale = { from: '0.3.8', to: '0.3.9', running: '0.3.9', run: noop };
  const appVersion: UpdateState = {
    phase: 'daemon_failed',
    reason: 'update_app_version',
    transaction_id: 'tx',
    operation_error: {
      code: 'InvalidInput',
      message: 'Open the installed GIT STRATA 0.3.8 to finish the update',
      detail: { reason: 'update_app_version', expected: '0.3.8', running: '0.3.9' },
    },
  };

  test('a reconcile that wants the old app offers the discard instead of a reinstall', () => {
    const html = renderToStaticMarkup(
      <UpdateProgressContent {...progress} state={appVersion} recovery={{ discard: stale }} />
    );
    expect(html).toContain('Discard stale update');
    expect(html).toContain(
      'The update from 0.3.8 to 0.3.9 was interrupted, and GIT STRATA is now 0.3.9.'
    );
    expect(html).toContain('The daemon keeps running and no files are deleted.');
    expect(html).not.toContain('Open the installed GIT STRATA 0.3.8');
    expect(html).not.toContain('reinstall GIT STRATA');
    expect(html).not.toContain('store/backups/');
    expect(html).toContain('Copy diagnostics');
  });

  test('a restart refused for the pending record offers the discard', () => {
    const operation: UpdateOperation = {
      kind: 'restart',
      state: { phase: 'idle' },
      since: 0,
      running: false,
      error: {
        code: 'Busy',
        message: 'Finish or roll back the previous update first',
        detail: { reason: 'update_txn_pending' },
      },
    };
    const html = renderToStaticMarkup(
      <UpdateProgressContent
        {...progress}
        state={{ phase: 'idle' }}
        operation={operation}
        recovery={{ discard: stale }}
      />
    );
    expect(html).toContain('Discard stale update');
  });

  test('no discard without the native offer or for other failures', () => {
    const without = renderToStaticMarkup(
      <UpdateProgressContent {...progress} state={appVersion} />
    );
    expect(without).not.toContain('Discard stale update');
    expect(without).toContain('Open the installed GIT STRATA 0.3.8');
    const other = renderToStaticMarkup(
      <UpdateProgressContent
        {...progress}
        state={phases.daemon_failed[0]}
        recovery={{ discard: stale }}
      />
    );
    expect(other).not.toContain('Discard stale update');
  });

  test('Versions keeps the discard after the dialog is dismissed', () => {
    const html = renderToStaticMarkup(
      <VersionContent
        appVersion="0.3.9"
        now={Date.parse(since)}
        onSettings={noop}
        restarting={false}
        staleUpdate={{ ...stale, error: { code: 'Busy', message: 'Still draining', detail: null } }}
      />
    );
    expect(html).toContain('Discard stale update');
    expect(html).toContain('was interrupted');
    expect(html).toContain('Still draining');
  });
});
