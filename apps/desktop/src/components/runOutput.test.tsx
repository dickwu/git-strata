import { describe, expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { renderToStaticMarkup } from 'react-dom/server';
import type { DaemonStatus, Run, RunsReply, StatusReply } from '../lib/types';
import { DaemonRuns, RunOutput } from './RunOutput';
import { DetailBody } from './SessionDetail';

const fixture = <T,>(name: string): T =>
  JSON.parse(
    readFileSync(join(import.meta.dir, '../../src-tauri/tests/fixtures/p1', `${name}.json`), 'utf8')
  );

const NOW = new Date('2026-12-24T18:30:00Z');
/** What a reader sees. */
const text = (html: string) =>
  html
    .replace(/<[^>]+>/g, ' ')
    .replace(/&lt;/g, '<')
    .replace(/&gt;/g, '>')
    .replace(/\s+/g, ' ')
    .trim();

/** The run of the fixture daemon: the one that created its last session. */
function created(more: Partial<Run> = {}): Run {
  return { ...fixture<RunsReply>('runs').runs![0], ...more };
}

const view = (runs: Run[]) =>
  renderToStaticMarkup(<RunOutput runs={runs} at={0} names={(id) => id} now={NOW} />);

test('the selectable run panel contains all log lines and accepts keyboard focus', () => {
  const html = view([created()]);
  expect(html).toMatch(
    /role="tabpanel"[^>]*tabindex="0"[^>]*class="[^"]*\bselectable\b[^"]*"[^>]*><div role="log"/i
  );
});

const SLOW = { code: 'Busy', message: 'slow', detail: { reason: 'daemon_timeout' } };
const OLD = 'The last read failed, so this may be out of date.';

/** A client whose `daemon_status.runs` answered `runs`, if any, and then nothing any more. */
async function unanswered(runs?: Run[]) {
  // A view that opens does not read again, so the failed read is what it shows.
  const queries = { retry: false, retryOnMount: false };
  const client = new QueryClient({ defaultOptions: { queries } });
  if (runs) client.setQueryData(['runs'], { runs });
  await client.prefetchQuery({ queryKey: ['runs'], queryFn: () => Promise.reject(SLOW) });
  return client;
}

/** The session detail around a daemon with `features` that answered `runs`. */
function detail(
  features: string[],
  runs: Run[],
  daemonError?: unknown,
  client = new QueryClient()
) {
  const session = fixture<StatusReply>('status_session');
  const id = session.sessions[0].status.manifest.id;
  client.setQueryData(['session', id], session);
  if (!client.getQueryState(['runs'])) client.setQueryData(['runs'], { runs });
  const daemon = { ...fixture<DaemonStatus>('daemon_status'), features };
  return renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <DetailBody id={id} interval={false} daemon={daemon} daemonError={daemonError} />
    </QueryClientProvider>
  );
}

describe('the output of a run', () => {
  test('the whole run is shown first, with a tab for each part', () => {
    const html = view([created()]);
    const tabs = [...html.matchAll(/<button[^>]*role="tab"[^>]*>.*?<\/button>/g)].map((m) => m[0]);
    expect(tabs.map((t) => text(t).replace(/ [\d.]+ m?s$/, ''))).toEqual([
      'Whole run',
      'Create session · S2 · tool, web',
    ]);
    expect(tabs.map((t) => /aria-selected="(\w+)"/.exec(t)![1])).toEqual(['true', 'false']);
    expect(text(html)).toContain('Create session · S2 · tool, web Started');
    expect(text(html)).toContain('Find the commit to start from');
    expect(text(html)).toMatch(/Done after [\d.]+ m?s/);
  });

  test('what the daemon says is plain text', () => {
    const message = '<b>bun test</b> failed';
    const error = { code: 'CheckFailed', reason: null, message, session: null, repo: null };
    const html = view([created({ state: 'failed', error })]);
    expect(html).not.toContain('<b>');
    expect(text(html)).toMatch(/Failed after [\d.]+ m?s : <b>bun test<\/b> failed/);
  });

  test('a long run says that its first lines are gone', () => {
    expect(text(view([created({ dropped: 12 })]))).toContain(
      'The 12 oldest lines are no longer kept.'
    );
    expect(text(view([created()]))).not.toContain('no longer kept');
  });

  test('several runs can be chosen from, and one that goes on is shown', () => {
    const going = created({ id: 2, method: 'sync', state: 'running' });
    const html = view([going, created({ id: 3 })]);
    expect(html).toContain('aria-label="Run"');
    expect(text(html)).toContain('Sync · S2 · tool');
    expect(text(html)).toContain('Running');
    expect(text(html)).not.toContain('Done after');
    expect(view([created()])).not.toContain('aria-label="Run"');
    // It is the first one, so there is nowhere to go.
    expect(text(html)).not.toMatch(/Show the/);
  });
});

describe('where it is shown', () => {
  const feature = ['daemon_status.runs'];
  const mine = created({ session: 'S1' });

  test('a session has the runs that did something for it', () => {
    const html = detail(feature, [mine, created({ id: 1, method: 'sync' })]);
    expect(text(html)).toContain('Run output Create session · tool Done');
    expect(html).not.toContain('Sync');
    // Its own name goes without saying.
    expect(text(html)).not.toContain('Create session · S1');
  });

  test('without a run, without the feature or without a daemon there is no panel', () => {
    const down = { code: 'Io', message: 'gone', detail: { reason: 'daemon_down' } };
    const starting = { code: 'Busy', message: 'starting', detail: { reason: 'starting' } };
    expect(detail(feature, [created()])).not.toContain('Run output');
    expect(detail([], [mine])).not.toContain('Run output');
    expect(detail(feature, [mine], down)).not.toContain('Run output');
    expect(detail(feature, [mine], starting)).not.toContain('Run output');
  });

  test('a daemon that is slow to answer keeps its runs, and a failed read is said', async () => {
    const kept = text(detail(feature, [mine], SLOW));
    expect(kept).toContain('Run output Create session · tool Done');
    expect(kept).not.toContain(OLD);
    expect(text(detail(feature, [mine], SLOW, await unanswered([mine])))).toContain(OLD);
  });

  describe('in the daemon window', () => {
    const daemon = { ...fixture<DaemonStatus>('daemon_status'), features: feature };
    const window = (client: QueryClient, sessions = fixture<StatusReply>('status_all')) =>
      renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <DaemonRuns daemon={daemon} sessions={sessions} now={NOW} />
        </QueryClientProvider>
      );
    const answered = (runs?: Run[]) => {
      const client = new QueryClient();
      if (runs) client.setQueryData(['runs'], { runs });
      return window(client);
    };

    test('it has all of them, by ticket, or says what will be there', () => {
      expect(text(answered([created()]))).toContain('Create session · T-102 · tool');
      expect(text(answered([]))).toStartWith('No long work since the daemon started.');
    });

    test('it is as high before the first answer, with an error and without a run as with one', async () => {
      const steady = /^<div class="steady/;
      expect(answered()).toMatch(steady);
      expect(text(answered())).toBe('');
      expect(answered([])).toMatch(steady);
      expect(answered([created()])).toMatch(steady);
      const failed = window(await unanswered());
      expect(failed).toMatch(steady);
      expect(text(failed)).toContain('did not answer within');
    });

    test('two sessions with one ticket are told apart by their ids', () => {
      const sessions = structuredClone(fixture<StatusReply>('status_all'));
      const ids = sessions.sessions.map((s) => {
        s.status.manifest.ticket = 'T-7';
        return s.status.manifest.id;
      });
      expect(ids.length).toBeGreaterThan(1);
      const client = new QueryClient();
      client.setQueryData(['runs'], { runs: [created({ session: ids[0] })] });
      expect(text(window(client, sessions))).toContain(`Create session · T-7 (${ids[0]}) · tool`);
    });

    test('after a failed read it keeps what it had, and says so', async () => {
      const html = text(window(await unanswered([created()])));
      expect(html).toContain('Create session · T-102 · tool');
      expect(html).toContain(OLD);
      expect(text(answered([created()]))).not.toContain(OLD);
    });
  });
});
