'use client';

import { Spin, Table, Tag } from 'antd';
import { copy } from '@/lib/copy';
import { useWebhooks } from '@/lib/queries';
import type { DaemonStatus, Webhook, WebhooksReply } from '@/lib/types';
import { canShowWebhooks, deliveryView, endpointText } from '@/lib/webhooks';
import { ErrorNote } from './ErrorNote';
import { Inline } from './Inline';
import { Stamp } from './Stamp';
import css from './WebhooksPanel.module.css';

const t = copy.detail.webhooks;

function Events({ events }: { events: readonly string[] }) {
  if (events.length === 0) return <span className="muted">{t.noEvents}</span>;
  return (
    <>
      {events.map((e) => (
        <div key={e} className="mono">
          {e}
        </div>
      ))}
    </>
  );
}

interface LastDeliveryProps {
  hook: Webhook;
  session: string;
  now: Date;
  /** What it says of a hook without one. */
  none: string;
}

function LastDelivery({ hook, session, now, none }: LastDeliveryProps) {
  const v = hook.last && deliveryView(hook.last, session);
  return (
    <>
      {v ? (
        <>
          <div>
            {v.ok ? v.title : <strong>{v.title}</strong>}
            {v.at && (
              <>
                {' · '}
                <Stamp at={v.at} now={now} />
              </>
            )}
          </div>
          <div className="muted">{[v.event, v.about].filter(Boolean).join(' · ')}</div>
        </>
      ) : (
        <span className="muted">{none}</span>
      )}
      {hook.queued > 0 && <div className="muted">{t.queued(hook.queued)}</div>}
    </>
  );
}

/** The daemon's webhooks, with each one's last delivery as seen from the detail of `session`. */
export function WebhookTable({
  webhooks,
  session,
  now,
}: {
  webhooks: NonNullable<WebhooksReply['webhooks']>;
  session: string;
  now: Date;
}) {
  const { hooks, unavailable } = webhooks;
  if (hooks.length === 0)
    return (
      <p className="muted">
        <Inline text={t.none} />
      </p>
    );
  return (
    <>
      <p className={`${css.note} muted`}>
        <Inline text={t.note} />
      </p>
      {unavailable && (
        <p className={`${css.note} selectable`}>
          <Inline text={t.unavailable} />
        </p>
      )}
      <Table<Webhook>
        className="detail-table"
        size="small"
        scroll={{ x: 'max-content' }}
        rowKey="name"
        onRow={() => ({ className: 'selectable' })}
        pagination={false}
        dataSource={hooks}
        columns={[
          { title: t.name, dataIndex: 'name', render: (v: string) => <strong>{v}</strong> },
          {
            title: t.endpoint,
            dataIndex: 'url',
            render: (url: Webhook['url']) => (
              <span className="mono">{endpointText(url) ?? t.noEndpoint}</span>
            ),
          },
          {
            title: t.events,
            dataIndex: 'events',
            render: (events: string[]) => <Events events={events} />,
          },
          {
            title: t.state,
            dataIndex: 'enabled',
            render: (on: boolean) => (on ? <Tag color="success">{t.on}</Tag> : <Tag>{t.off}</Tag>),
          },
          {
            title: t.last,
            key: 'last',
            render: (_, hook) => (
              <LastDelivery
                hook={hook}
                session={session}
                now={now}
                none={unavailable ? t.lastNotKnown : t.noLast}
              />
            ),
          },
        ]}
      />
    </>
  );
}

/**
 * gui.md "Webhooks in the session detail". They belong to the daemon, not to a session: the hooks
 * that subscribe to an event get it whosever it is. An older daemon cannot list them: no panel.
 */
export function WebhooksPanel({
  session,
  daemon,
  on,
  now,
}: {
  session: string;
  daemon: DaemonStatus | undefined;
  on: boolean;
  now: Date;
}) {
  const supported = canShowWebhooks(daemon);
  const q = useWebhooks(on && supported);
  if (!supported) return null;
  const webhooks = q.data?.webhooks;
  return (
    <section className="panel">
      <h2 className="panel-title">{t.title}</h2>
      {webhooks && <WebhookTable webhooks={webhooks} session={session} now={now} />}
      {webhooks && q.isError && <p className="muted">{copy.errors.old}</p>}
      {!webhooks && q.error && <ErrorNote error={q.error} />}
      {!webhooks && !q.error && <Spin size="small" />}
    </section>
  );
}
