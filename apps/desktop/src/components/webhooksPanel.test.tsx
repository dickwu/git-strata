import { describe, expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { renderToStaticMarkup } from 'react-dom/server';
import type { DaemonStatus, StatusReply, Webhook, WebhooksReply } from '../lib/types';
import { DetailBody } from './SessionDetail';
import { WebhookTable } from './WebhooksPanel';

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

/** The reply of the fixture daemon, which has one webhook. */
function reply(edit?: (hook: Webhook, all: NonNullable<WebhooksReply['webhooks']>) => void) {
  const { webhooks } = fixture<WebhooksReply>('webhooks');
  edit?.(webhooks!.hooks[0], webhooks!);
  return webhooks!;
}

const table = (webhooks = reply(), session = 'S1') =>
  text(renderToStaticMarkup(<WebhookTable webhooks={webhooks} session={session} now={NOW} />));

/** The session detail around a daemon with `features`, with `data` already answered. */
function detail(features: string[], data?: WebhooksReply, client = new QueryClient()) {
  const session = fixture<StatusReply>('status_session');
  const id = session.sessions[0].status.manifest.id;
  client.setQueryData(['session', id], session);
  if (data) client.setQueryData(['webhooks'], data);
  const daemon = { ...fixture<DaemonStatus>('daemon_status'), features };
  return renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <DetailBody id={id} interval={false} daemon={daemon} />
    </QueryClientProvider>
  );
}

describe('webhooks in the session detail', () => {
  test('a webhook shows its endpoint, events, state and last delivery', () => {
    const html = table();
    expect(html).toContain('grok https://hooks.example.com/… flow.waiting_human flow.failed On');
    expect(html).toMatch(/Delivered: HTTP 200 · [^·]+ flow\.failed · this session/);
    expect(html).toContain('Set as [webhooks.<name>] in config.toml, for every session.');
    expect(html).not.toContain('redacted');
    expect(html).not.toMatch(/deliver(y|ies) waiting/);
  });

  test('the whole delivery row is selectable and only the public endpoint is rendered', () => {
    const html = renderToStaticMarkup(<WebhookTable webhooks={reply()} session="S1" now={NOW} />);
    expect(html).toMatch(/<tr [^>]*class="[^"]*\bselectable\b[^"]*"[^>]*>[\s\S]*?flow\.failed/);
    expect(html).toContain('https://hooks.example.com/…');
    expect(html).not.toContain('redacted');
  });

  test('the same delivery is another session’s in another detail', () => {
    expect(table(reply(), 'S2')).toContain('flow.failed · session S1');
  });

  test('off, without events, without a delivery and with waiting ones', () => {
    const html = table(
      reply((hook) => {
        hook.enabled = false;
        hook.events = [];
        hook.last = null;
        hook.queued = 2;
      })
    );
    expect(html).toContain('None, so it gets nothing Off None in the last 24 hours');
    expect(html).toContain('2 deliveries waiting');
  });

  test('none configured, and a queue that the daemon cannot read, are said', () => {
    expect(table({ hooks: [], unavailable: false })).toStartWith('None configured');
    const html = table(reply((_, all) => (all.unavailable = true)));
    expect(html).toContain('could not read webhook-outbox.jsonl when it started');
  });

  test('without its record the daemon does not know of a last delivery', () => {
    const unread = (unavailable: boolean) =>
      table(
        reply((hook, all) => {
          hook.last = null;
          all.unavailable = unavailable;
        })
      );
    expect(unread(true)).toContain('On Not known');
    expect(unread(true)).not.toContain('None in the last 24 hours');
    expect(unread(false)).toContain('On None in the last 24 hours');
  });

  test('the panel is the last one, and an older daemon gets none', () => {
    const headings = (html: string) =>
      [...html.matchAll(/<h2 class="panel-title">([^<]+)<\/h2>/g)].map((m) => m[1]);
    const data = fixture<WebhooksReply>('webhooks');
    expect(headings(detail(['daemon_status.webhooks'], data))).toEqual([
      'Repos',
      'Checkpoints',
      'Webhooks',
    ]);
    expect(headings(detail([], data))).toEqual(['Repos', 'Checkpoints']);
  });

  test('after a failed read the panel keeps what it had, and says so', async () => {
    const OLD = 'The last read failed, so this may be out of date.';
    const feature = ['daemon_status.webhooks'];
    const data = fixture<WebhooksReply>('webhooks');
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    client.setQueryData(['webhooks'], data);
    const slow = { code: 'Busy', message: 'slow', detail: { reason: 'daemon_timeout' } };
    await client.prefetchQuery({ queryKey: ['webhooks'], queryFn: () => Promise.reject(slow) });
    const html = text(detail(feature, undefined, client));
    expect(html).toContain('https://hooks.example.com/…');
    expect(html).toContain(OLD);
    expect(text(detail(feature, data))).not.toContain(OLD);
  });
});
