/**
 * The configured webhooks as a session's detail shows them (gui.md "Webhooks in the session
 * detail"). Pure. Everything comes from `daemon_status.webhooks`, where the daemon has left out
 * the keys, tokens, headers and whatever follows the host in a URL.
 */
import { copy } from './copy';
import type { DaemonStatus, Webhook, WebhookDelivery } from './types';

const t = copy.detail.webhooks;

/** An older daemon refuses the request (`deny_unknown_fields`), so it is asked for nothing. */
export function canShowWebhooks(status: DaemonStatus | undefined): boolean {
  return status?.features?.includes('daemon_status.webhooks') === true;
}

const OWN_PORT: Record<string, number> = { https: 443, http: 80 };

/** "https://hooks.example.com/…"; the port only when it is not the scheme's own. */
export function endpointText(url: Webhook['url']): string | null {
  if (!url) return null;
  const port = OWN_PORT[url.scheme] === url.port ? '' : `:${url.port}`;
  return `${url.scheme}://${url.host}${port}/…`;
}

export interface DeliveryView {
  ok: boolean;
  /** "Delivered: HTTP 200", "Gave up: no answer in time". */
  title: string;
  event: string | null;
  /** Whose event it was: "this session" or "session s-…"; null for an event without one. */
  about: string | null;
  at: Date | null;
}

const words = (id: string) => id.replace(/_/g, ' ');

/** Why it ended like that, in a few words; null when the daemon gave no reason. */
function why(d: WebhookDelivery): string | null {
  if (d.http_status !== null) return t.http(d.http_status);
  return d.error && (t.why[d.error] ?? words(d.error));
}

/** How a hook's last delivery went, seen from the detail of `session`. */
export function deliveryView(d: WebhookDelivery, session: string): DeliveryView {
  const outcome =
    d.error === 'credentials' ? t.notSent : (t.outcome[d.outcome] ?? words(d.outcome));
  const cause = why(d);
  return {
    ok: d.outcome === 'delivered',
    title: cause ? `${outcome}: ${cause}` : outcome,
    event: d.event,
    about: d.session && (d.session === session ? t.thisSession : t.session(d.session)),
    at: d.at === null ? null : new Date(d.at),
  };
}
