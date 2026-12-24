import { describe, expect, test } from 'bun:test';
import type { DaemonStatus, WebhookDelivery } from './types';
import { canShowWebhooks, deliveryView, endpointText } from './webhooks';

const S = 's-abcdefgh';
const delivery = (over: Partial<WebhookDelivery> = {}): WebhookDelivery => ({
  at: '2026-12-24T18:02:11Z',
  event: 'flow.failed',
  session: S,
  outcome: 'delivered',
  http_status: 200,
  error: null,
  ...over,
});

describe('webhooks', () => {
  test('only a daemon that lists the feature is asked', () => {
    const status = (features?: string[]) => ({ features }) as DaemonStatus;
    expect(canShowWebhooks(undefined)).toBe(false);
    expect(canShowWebhooks(status())).toBe(false);
    expect(canShowWebhooks(status(['webhook.emit']))).toBe(false);
    expect(canShowWebhooks(status(['webhook.emit', 'daemon_status.webhooks']))).toBe(true);
  });

  test('an endpoint is scheme and host; the port only when it is an unusual one', () => {
    const url = { scheme: 'https', host: 'hooks.example.com', port: 443, path: '<redacted>' };
    expect(endpointText(url)).toBe('https://hooks.example.com/…');
    expect(endpointText({ ...url, port: 8443 })).toBe('https://hooks.example.com:8443/…');
    expect(endpointText({ ...url, scheme: 'http', port: 80 })).toBe('http://hooks.example.com/…');
    expect(endpointText({ ...url, scheme: 'http', host: '[::1]', port: 443 })).toBe(
      'http://[::1]:443/…'
    );
    expect(endpointText(null)).toBeNull();
  });

  test('a delivery says how it ended, for which event and for whom', () => {
    expect(deliveryView(delivery(), S)).toEqual({
      ok: true,
      title: 'Delivered: HTTP 200',
      event: 'flow.failed',
      about: 'this session',
      at: new Date('2026-12-24T18:02:11Z'),
    });
    expect(deliveryView(delivery({ session: 's-other' }), S).about).toBe('session s-other');
    expect(deliveryView(delivery({ session: null }), S).about).toBeNull();
  });

  test('a delivery that failed names the reason', () => {
    const title = (outcome: string, error: string | null, http_status: number | null = null) => {
      const v = deliveryView(delivery({ outcome, error, http_status }), S);
      expect(v.ok).toBe(false);
      return v.title;
    };
    expect(title('rejected', 'http_status', 404)).toBe('Rejected: HTTP 404');
    expect(title('rejected', 'credentials')).toBe('Not sent: the key or token could not be read');
    // `other`: at once when no request could be built, after retries when one got no answer.
    expect(title('rejected', 'other')).toBe('Not sent: the request could not be built');
    expect(title('gave_up', 'other')).toBe('Gave up: the connection failed');
    expect(title('gave_up', 'http_status', 503)).toBe('Gave up: HTTP 503');
    expect(title('gave_up', 'timeout')).toBe('Gave up: no answer in time');
    expect(title('expired', 'dns')).toBe('Expired: the host was not found');
    expect(title('expired', null)).toBe('Expired');
  });

  test('a record of an older daemon has the time and outcome only', () => {
    const old = delivery({ event: null, session: null, http_status: null });
    expect(deliveryView(old, S)).toMatchObject({ title: 'Delivered', event: null, about: null });
    expect(deliveryView(delivery({ at: null }), S).at).toBeNull();
  });

  test('words that a newer daemon may add are shown as they come', () => {
    const v = deliveryView(
      delivery({ outcome: 'put_off', error: 'too_many', http_status: null }),
      S
    );
    expect(v.title).toBe('put off: too many');
  });
});
