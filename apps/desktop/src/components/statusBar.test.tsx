import { describe, expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { QueryClient, QueryObserver } from '@tanstack/react-query';
import { isValidElement, type ReactElement, type ReactNode } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { contrast, mix } from '../lib/contrast';
import { statusBarModel, type Chip, type StatusBarModel } from '../lib/statusBar';
import type { DaemonStatus, DuReply, SessionEntry, StatusReply } from '../lib/types';
import { TOKENS, type ThemeName } from '../lib/tokens';
import type { ProgressView } from '../lib/progressRows';
import {
  ProgressItem,
  StatusBarView,
  withoutScanChip,
  activeSessionCount,
  followTarget,
  observeDaemonHealth,
  triggerCopy,
  versionedStatusBar,
  type ModalSection,
  type StatusBarHandlers,
} from './StatusBar';
import { refreshAll, showWaiting } from './Shell';
import css from './StatusBar.module.css';

type Call =
  | ['open', ModalSection | undefined]
  | ['versions']
  | ['storage']
  | ['waiting']
  | ['session', string];

function recorder() {
  const calls: Call[] = [];
  const h: StatusBarHandlers = {
    onOpen: (section) => calls.push(['open', section]),
    onVersions: () => calls.push(['versions']),
    onStorage: () => calls.push(['storage']),
    onWaiting: () => calls.push(['waiting']),
    onSession: (id) => calls.push(['session', id]),
  };
  return { calls, h };
}

type El = ReactElement<Record<string, unknown> & { children?: ReactNode; title?: ReactNode }>;

/** Every element of a tree as written (components are not rendered), depth first. */
function elements(node: ReactNode, out: El[] = []): El[] {
  if (Array.isArray(node)) for (const n of node) elements(n, out);
  else if (isValidElement(node)) {
    const el = node as El;
    out.push(el);
    elements(el.props.children, out);
  }
  return out;
}

const buttons = (tree: ReactNode) => elements(tree).filter((e) => e.type === 'button');

/** The tooltip wrapped around the chip with this id. */
function tipOf(tree: ReactNode, id: string): ReactNode {
  const child = (e: El) => e.props.children;
  const tip = elements(tree).find((e) => {
    const c = child(e);
    return isValidElement(c) && (c as El).props['data-chip'] === id;
  });
  return tip?.props.title;
}

const running: StatusBarModel['daemon'] = {
  state: 'up',
  label: 'Daemon running',
  detail: 'Updated just now',
};
const right: StatusBarModel['right'] = {
  free: null,
  saved: { text: 'up to 1.2 TB saved', tooltip: 'At most this much: shared blocks count once.' },
  sessions: 7,
};
const shown: Chip[] = [
  {
    id: 'attention',
    sev: 'red',
    rank: 1,
    text: 'Daemon needs attention: 2',
    target: { kind: 'modal', section: 'warnings' },
  },
  { id: 'waiting', sev: 'amber', rank: 2, text: '2 waiting for you', target: { kind: 'waiting' } },
  {
    id: 'conflicts',
    sev: 'purple',
    rank: 3,
    text: '1 repo needs an agent',
    target: { kind: 'waiting' },
  },
];
const hidden: Chip[] = [
  {
    id: 'warning:LongHold:staff-api',
    sev: 'amber',
    rank: 4,
    text: 'staff-api locked by publish for 2 min',
    target: { kind: 'modal', section: 'warnings' },
  },
  {
    id: 'activity:catch_up:tool',
    sev: 'blue',
    rank: 5,
    text: 'Auto-rebase work · tool · s-eqyyt2k7 · 2 min · 2 waiting',
    target: { kind: 'modal', section: 'activity' },
  },
];
const crowded: StatusBarModel = { daemon: running, chips: shown, overflow: hidden, right };
const calm: StatusBarModel = { daemon: running, chips: [], overflow: [], right };

const render = (model: StatusBarModel) =>
  renderToStaticMarkup(<StatusBarView model={model} {...recorder().h} />);
const all = (html: string, attr: string) =>
  [...html.matchAll(new RegExp(`${attr}="([^"]*)"`, 'g'))].map((m) => m[1]);

describe('StatusBarView', () => {
  test('inexact savings from the model are absent in the rendered bar', () => {
    const du = JSON.parse(
      readFileSync(join(import.meta.dir, '../lib/fixtures/statusBar/incident-0927.json'), 'utf8')
    ).du as DuReply;
    du.savings = {
      live: { logical: 4096, private: 1024, savings: 3072, complete: true, as_of: null },
      cumulative: {
        since: null,
        sessions: 0,
        sized: 0,
        unsized: 0,
        removed: 0,
        logical: 0,
        private: 0,
        savings: 0,
      },
    };
    // Allocated bytes stood in for a live session's private bytes (liveSavingsExact).
    const usage = { ...du.total, logical: 4096, private: 1024, exact: false };
    du.sessions = { all: usage, list: [] };
    const model = statusBarModel(
      {
        daemon: {
          pending: false,
          data: {
            holds: [],
            warnings: [],
            reconcile: { runs: 0, last: null },
            repo_waiting: {},
            verify: null,
          },
          error: null,
          updatedAt: 1000,
        },
        sessions: undefined,
        deps: undefined,
        du,
      },
      1000
    );
    const html = render(model);
    expect(html).not.toContain('status-saved');
    expect(html).not.toContain('up to');
  });
  test('three chips in model order, then +N for the rest', () => {
    const html = render(crowded);
    expect(all(html, 'data-chip')).toEqual(['attention', 'waiting', 'conflicts']);
    expect(all(html, 'data-sev')).toEqual(['red', 'amber', 'purple']);
    expect(html).toContain('>+2</button>');
    // The accessible name starts with the visible "+2" (label in name).
    expect(html).toContain('aria-label="+2 more. Show all in daemon status"');
    // Chips past the third are only in the "+2" tooltip and the modal, never drawn in the bar.
    expect(html).not.toContain('locked by publish');
    expect(html).not.toContain('Auto-rebase work');
  });

  test('no chips: no +N, and the right side renders exactly as with chips', () => {
    const quiet = render(calm);
    const busy = render(crowded);
    expect(quiet).toContain('data-testid="status-chips"');
    expect(quiet).not.toContain('data-chip=');
    expect(quiet).not.toContain('status-more');
    const tail = (html: string) => html.slice(html.indexOf(css.right));
    expect(css.right).toBeTruthy();
    expect(tail(quiet)).toBe(tail(busy));
  });

  test('layout: the right group never shrinks; the trigger stays a fixed hit target; chips take the free width', () => {
    const src = readFileSync(join(import.meta.dir, 'StatusBar.module.css'), 'utf8');
    const rule = (sel: string) => {
      const i = src.indexOf(`\n${sel} {`);
      expect(i, sel).toBeGreaterThanOrEqual(0);
      return src.slice(i, src.indexOf('}', i));
    };
    expect(rule('.right')).toContain('flex: none;');
    expect(rule('.chips')).toContain('flex: 1 1 auto;');
    expect(rule('.chips')).toContain('overflow: hidden;');
    // No detail in the bar: the trigger is a compact healthy dot, or the dot plus a short label.
    expect(rule('.trigger')).toContain('flex: none;');
    expect(src).not.toContain('.trigger > .detail');
    // Chip words are cut with an ellipsis; the tooltip carries the whole text.
    expect(rule('.text')).toContain('text-overflow: ellipsis;');
  });

  test('chip text, aria-label and tooltip stay plain text (G6)', () => {
    const chip: Chip = {
      id: 'activity:catch_up:<b>tool</b>',
      sev: 'blue',
      rank: 5,
      text: 'Auto-rebase work · <b>tool</b> · 2 min',
      tooltip: '<img src=x onerror="alert(1)"> moving',
      target: { kind: 'modal', section: 'activity' },
    };
    const model: StatusBarModel = { ...calm, chips: [chip] };
    const html = render(model);
    expect(html).toContain('>Auto-rebase work · &lt;b&gt;tool&lt;/b&gt; · 2 min</span>');
    expect(html).toContain(
      'aria-label="Auto-rebase work · &lt;b&gt;tool&lt;/b&gt; · 2 min. Show activity in daemon status"'
    );
    expect(html).not.toContain('<b>');
    const tip = renderToStaticMarkup(
      <>{tipOf(StatusBarView({ model, ...recorder().h }), chip.id)}</>
    );
    expect(tip).toContain('Auto-rebase work · &lt;b&gt;tool&lt;/b&gt; · 2 min');
    expect(tip).toContain('&lt;img src=x onerror=&quot;alert(1)&quot;&gt; moving');
    expect(tip).not.toContain('<img');
    const src = readFileSync(join(import.meta.dir, 'StatusBar.tsx'), 'utf8');
    expect(src).not.toContain('dangerouslySetInnerHTML');
  });

  test('right side on a 0.2.2 daemon: no free space; saved, sessions and theme in order', () => {
    const html = render(crowded);
    expect(html).not.toContain('status-free');
    expect(html).toContain('>up to 1.2 TB saved</button>');
    expect(html).toContain('aria-label="up to 1.2 TB saved. Show storage in daemon status"');
    const order = ['status-saved', '>7 sessions<', 'data-testid="theme-switch"'].map((k) =>
      html.indexOf(k)
    );
    expect(order.every((i) => i > 0)).toBe(true);
    expect([...order].sort((a, b) => a - b)).toEqual(order);
  });

  test('right side: free space first when reported, coloured by severity; null facts hidden', () => {
    const html = render({
      ...calm,
      right: { free: { text: '48 GB free', sev: 'amber' }, saved: null, sessions: null },
    });
    expect(html).toMatch(/data-sev="amber"[^>]*><span[^>]*>48 GB free<\/span><\/button>/);
    expect(html).not.toContain('status-saved');
    expect(html).not.toContain('session');
    expect(html).toContain('data-testid="theme-switch"');
    expect(render({ ...calm, right: { ...right, sessions: 1 } })).toContain('>1 session<');
  });

  test('version pair and update action precede the right-side facts', () => {
    const { calls, h } = recorder();
    let openedUpdate = false;
    const model = {
      ...calm,
      right: { ...right, free: { text: '48 GB free', sev: 'muted' as const } },
    };
    const tree = StatusBarView({
      model,
      versions: { app: '0.3.0', daemon: '0.3.0', restarting: false },
      offer: { version: '0.3.1' },
      onUpdate: () => {
        openedUpdate = true;
      },
      ...h,
    });
    const html = renderToStaticMarkup(tree);
    const order = [
      'status-version',
      'status-update',
      'status-free',
      'status-saved',
      '>7 sessions<',
      'data-testid="theme-switch"',
    ].map((marker) => html.indexOf(marker));
    expect(order.every((i) => i > 0)).toBe(true);
    expect([...order].sort((a, b) => a - b)).toEqual(order);
    expect(html).toContain('App 0.3.0 · daemon 0.3.0');
    expect(html).toContain('aria-label="Update to 0.3.1"');
    expect(html).toContain(`class="${css.versionShort}">0.3.0</span>`);
    expect(html).toContain(`class="${css.versionApp}">0.3.0</span>`);
    expect(html).toContain(`class="${css.updateArrow}" aria-hidden="true">↑</span>`);
    expect(all(html, 'data-chip')).toEqual([]);
    for (const id of ['status-version', 'status-update']) {
      const click = buttons(tree).find((b) => b.props['data-testid'] === id)?.props.onClick;
      expect(typeof click).toBe('function');
      if (typeof click === 'function') click();
    }
    expect(calls).toEqual([['versions']]);
    expect(openedUpdate).toBe(true);
  });

  test('width steps drop savings, compact the session count and then compact the versions', () => {
    const src = readFileSync(join(import.meta.dir, 'StatusBar.module.css'), 'utf8');
    const widths = [
      ...src.matchAll(/@container strata-statusbar \(max-width: (\d+)px\) \{([\s\S]*?)(?=\n\})/g),
    ];
    expect(widths.map((match) => Number(match[1]))).toEqual([1100, 1030, 955, 885]);
    expect(widths[0][2]).toMatch(/\.saved\s*\{\s*display: none/);
    expect(widths[1][2]).toMatch(/\.sessionsFull\s*\{\s*display: none/);
    expect(widths[1][2]).toMatch(/\.sessionsShort\s*\{\s*display: inline-flex/);
    expect(widths[2][2]).toMatch(/\.versionShort\s*\{\s*display: inline/);
    expect(widths[3][2]).toMatch(/\.versionApp\s*\{\s*display: inline-flex/);
    expect(widths[3][2]).toMatch(/\.updateArrow\s*\{\s*display: inline/);
    expect(src).not.toMatch(/\.(update|version)\s*\{[^}]*display: none/);
  });

  describe('tooltips and cursors', () => {
    const sheet = readFileSync(join(import.meta.dir, 'StatusBar.module.css'), 'utf8').replace(
      /\/\*[\s\S]*?\*\//g,
      ''
    );
    const decls = (selector: string) => {
      const hit = [...sheet.matchAll(/([^{}]+)\{([^{}]*)\}/g)].filter(
        (m) => m[1]!.replace(/\s+/g, ' ').trim() === selector
      );
      expect(hit.length, selector).toBeGreaterThan(0);
      return hit.map((m) => m[2]!).join('');
    };
    /** The Tooltip element whose only child has this test id, as written (not rendered). */
    const tipAround = (tree: ReactNode, testid: string) =>
      elements(tree).find((e) => {
        const c = e.props.children;
        return isValidElement(c) && (c as El).props['data-testid'] === testid;
      });

    test('the free-space button has a tooltip with its full text, on hover and focus', () => {
      const text = 'A very long externa… · 30 GB free';
      const tree = StatusBarView({
        model: { ...calm, right: { free: { text, sev: 'amber' }, saved: null, sessions: 7 } },
        ...recorder().h,
      });
      const tip = tipAround(tree, 'status-free');
      expect(tip).toBeDefined();
      expect(tip!.props.title).toBe(text);
      expect(tip!.props.trigger).toEqual(['hover', 'focus']);
      // The button keeps its name and popup hint under the Tooltip.
      const button = tip!.props.children as El;
      expect(button.props['aria-label']).toBe(`${text}. Show storage in daemon status`);
      expect(button.props['aria-haspopup']).toBe('dialog');
    });

    test('the compact session count is a Tooltip, not a native title', () => {
      const tree = StatusBarView({
        model: { ...calm, right: { ...right, sessions: 7 } },
        ...recorder().h,
      });
      const tip = elements(tree).find(
        (e) =>
          isValidElement(e.props.children) &&
          (e.props.children as El).props.className === css.sessionsShort
      );
      expect(tip).toBeDefined();
      expect(tip!.props.title).toBe('7 sessions');
      expect(render({ ...calm, right: { ...right, sessions: 7 } })).not.toMatch(/ title=/);
    });

    test('the "+N" list has bullets; no control in the bar uses a pointer cursor', () => {
      expect(decls('.tipList')).toMatch(/list-style:\s*disc/);
      expect(decls('.update')).toMatch(/cursor:\s*default/);
      expect(sheet).not.toMatch(/cursor:\s*pointer/);
    });
  });

  test('the offered update stays visible and disabled during another operation', () => {
    const html = renderToStaticMarkup(
      <StatusBarView model={calm} offer={{ version: '0.3.1' }} updateDisabled {...recorder().h} />
    );
    expect(html).toContain('data-testid="status-update" disabled=""');
    expect(html).toContain('Update to 0.3.1');
  });

  test('reported drift is amber and a missing daemon version is shown as a question mark', () => {
    const { calls, h } = recorder();
    const versions = { app: '0.3.1', daemon: '0.3.0', restarting: false };
    const model = versionedStatusBar(calm, versions);
    const tree = StatusBarView({ model, versions, ...h });
    const html = renderToStaticMarkup(tree);
    expect(html).toContain('data-sev="amber" data-testid="status-version"');
    expect(html).toContain(`class="${css.versionShort}">0.3.1 · 0.3.0</span>`);
    expect(html).toContain(`class="${css.driftDot}"`);
    expect(html).toContain('Restart daemon. Show versions');
    const click = buttons(tree).find((b) => b.props['data-chip'] === 'version')?.props.onClick;
    expect(typeof click).toBe('function');
    if (typeof click === 'function') click();
    expect(calls).toEqual([['versions']]);

    const absent = StatusBarView({
      model: calm,
      versions: { app: '0.3.1', restarting: false },
      ...h,
    });
    const text = renderToStaticMarkup(absent);
    expect(text).toContain('data-sev="muted" data-testid="status-version"');
    expect(text).toContain('App 0.3.1 · daemon ?');
    const tip = elements(absent).find((e) => {
      const child = e.props.children;
      return isValidElement(child) && (child as El).props['data-testid'] === 'status-version';
    });
    expect(renderToStaticMarkup(<>{tip?.props.title}</>)).toContain(
      'This daemon does not report its version'
    );

    const down = StatusBarView({
      model: { ...calm, daemon: { state: 'down', label: "Daemon isn't running", detail: null } },
      versions: { app: '0.3.1', restarting: false },
      ...h,
    });
    const downTip = elements(down).find((e) => {
      const child = e.props.children;
      return isValidElement(child) && (child as El).props['data-testid'] === 'status-version';
    });
    expect(renderToStaticMarkup(<>{downTip?.props.title}</>)).toContain('App 0.3.1 · daemon ?');
    expect(renderToStaticMarkup(<>{downTip?.props.title}</>)).not.toContain('does not report');
  });

  test('restart replaces the down trigger and removes drift from the bar and modal chips', () => {
    const down: StatusBarModel = {
      ...crowded,
      daemon: { state: 'down', label: "Daemon isn't running", detail: null },
      chips: [
        shown[0],
        { id: 'version', rank: 4, sev: 'amber', text: 'Restart daemon' },
        hidden[0],
      ],
      overflow: [hidden[1]],
    };
    const versions = { app: '0.3.0', daemon: '0.2.3', restarting: true };
    const model = versionedStatusBar(down, versions);
    const html = renderToStaticMarkup(
      <StatusBarView model={model} versions={versions} {...recorder().h} />
    );
    expect(html).toContain('data-sev="blue" data-testid="status-version"');
    expect(html).toContain('App 0.3.0 · daemon restarting…');
    expect(html).not.toContain('data-state="down"');
    expect(html).not.toContain('Restart daemon');
    expect(model.chips.map((chip) => chip.id)).toEqual([shown[0].id, hidden[0].id, hidden[1].id]);
    expect(model.overflow).toEqual([]);
  });

  test('an independent daemon error remains visible during the planned outage', () => {
    const daemon = { state: 'down', label: 'Daemon is out of file handles', detail: null } as const;
    const versions = { app: '0.3.0', restarting: true, independentError: true };
    const model = versionedStatusBar({ ...calm, daemon }, versions);
    const html = renderToStaticMarkup(
      <StatusBarView model={model} versions={versions} {...recorder().h} />
    );
    expect(html).toContain('App 0.3.0 · daemon restarting…');
    expect(html).toContain('>Daemon is out of file handles<');
    expect(html).not.toContain('data-restarting');
  });

  test('daemon trigger: a healthy state is only the dot; other states keep a short label', () => {
    const html = render({
      ...calm,
      daemon: { state: 'down', label: 'Daemon unreachable', detail: null },
    });
    expect(html).toContain('class="dot" data-state="down"');
    expect(html).toContain('aria-label="Daemon unreachable. Show daemon status"');
    expect(html).toContain(`class="${css.name}">Daemon unreachable</span>`);
    expect(html).not.toMatch(/data-testid="daemon-trigger"[^>]*title=/);
    expect(html).not.toMatch(/title=[^>]*data-testid="daemon-trigger"/);

    const up = render(calm);
    const full = triggerCopy(running);
    expect(full).toBe('Daemon running · Updated just now');
    expect(
      triggerCopy({
        state: 'down',
        label: "Daemon isn't responding",
        detail: 'An earlier request is still waiting for the daemon.',
      })
    ).toBe("Daemon isn't responding · An earlier request is still waiting for the daemon");
    expect(up).toContain('data-state="up"');
    expect(up).toContain(`aria-label="${full}. Show daemon status"`);
    // The running label and freshness are hover-only when healthy.
    expect(up).not.toContain(`class="${css.name}"`);
    expect(up).not.toContain('>Daemon running<');
    expect(up).not.toContain('>Updated just now<');
    const tree = StatusBarView({ model: calm, ...recorder().h });
    const triggerTip = elements(tree).find((e) => {
      const c = e.props.children;
      return isValidElement(c) && (c as El).props['data-testid'] === 'daemon-trigger';
    })?.props.title;
    expect(renderToStaticMarkup(<>{triggerTip}</>)).toContain('>Daemon running</div>');
    expect(renderToStaticMarkup(<>{triggerTip}</>)).toContain('>Updated just now</div>');

    const checking = render({
      ...calm,
      daemon: { state: 'pending', label: 'Checking the daemon…', detail: 'Not updated for 2 min' },
    });
    expect(checking).toContain('data-state="pending"');
    expect(checking).toContain(`class="${css.name}">Checking the daemon…</span>`);
    expect(checking).toContain(
      'aria-label="Checking the daemon… · Not updated for 2 min. Show daemon status"'
    );
    expect(checking).not.toContain('>Not updated for 2 min<');
    expect(checking).not.toMatch(/data-testid="daemon-trigger"[^>]*title=/);

    const dirty = {
      ...calm,
      daemon: {
        state: 'pending' as const,
        label: 'Checking the daemon…',
        detail: 'The daemon said <b>no</b>',
      },
    };
    const dirtyHtml = render(dirty);
    expect(dirtyHtml).toContain(
      'aria-label="Checking the daemon… · The daemon said &lt;b&gt;no&lt;/b&gt;. Show daemon status"'
    );
    expect(dirtyHtml).not.toContain('<b>');
    const dirtyTree = StatusBarView({ model: dirty, ...recorder().h });
    const dirtyTip = elements(dirtyTree).find((e) => {
      const c = e.props.children;
      return isValidElement(c) && (c as El).props['data-testid'] === 'daemon-trigger';
    })?.props.title;
    const dirtyTipHtml = renderToStaticMarkup(<>{dirtyTip}</>);
    expect(dirtyTipHtml).toContain('The daemon said &lt;b&gt;no&lt;/b&gt;');
    expect(dirtyTipHtml).not.toContain('<b>');
  });

  test('clicks: chips follow their target; +N and the trigger open the modal; storage facts open storage', () => {
    const { calls, h } = recorder();
    const model: StatusBarModel = {
      daemon: running,
      chips: [
        {
          id: 'activity',
          sev: 'blue',
          rank: 5,
          text: 'Auto-rebase work · tool · 2 min',
          target: { kind: 'modal', section: 'activity' },
        },
        {
          id: 'waiting',
          sev: 'amber',
          rank: 2,
          text: '2 waiting for you',
          target: { kind: 'waiting' },
        },
        {
          id: 'stuck',
          sev: 'amber',
          rank: 4,
          text: 'Auto-rebase stuck: tool · s-abc (open files)',
          target: { kind: 'session', session: 's-abc' },
        },
      ],
      overflow: [{ id: 'scan', sev: 'muted', rank: 6, text: 'Measuring storage · 412 done' }],
      right: { ...right, free: { text: '1.2 TB free', sev: 'muted' } },
    };
    const tree = StatusBarView({ model, ...h });
    const press = (pick: (b: El) => boolean) => {
      const b = buttons(tree).find(pick);
      expect(b).toBeDefined();
      (b!.props.onClick as () => void)();
    };
    for (const id of ['activity', 'waiting', 'stuck']) press((b) => b.props['data-chip'] === id);
    for (const id of ['status-more', 'daemon-trigger', 'status-free', 'status-saved'])
      press((b) => b.props['data-testid'] === id);
    expect(calls).toEqual([
      ['open', 'activity'],
      ['waiting'],
      ['session', 's-abc'],
      ['open', undefined],
      ['open', undefined],
      ['storage'],
      ['open', 'storage'],
    ]);
    // Session and waiting targets are not dialogs; modal ones say so.
    const pop = (id: string) =>
      buttons(tree).find((b) => b.props['data-chip'] === id)!.props['aria-haspopup'];
    expect([pop('activity'), pop('waiting'), pop('stuck')]).toEqual([
      'dialog',
      undefined,
      undefined,
    ]);
  });

  test('followTarget: a chip without a target opens the modal at the top', () => {
    const { calls, h } = recorder();
    followTarget(undefined, h);
    followTarget({ kind: 'modal', section: 'scan' }, h);
    expect(calls).toEqual([
      ['open', undefined],
      ['open', 'scan'],
    ]);
  });
});

test('the confirmation counts active and creating lifecycles regardless of mark', () => {
  const entry = (state: string, mark?: 'active' | 'done') =>
    ({ status: { state, mark: mark && { state: mark } } }) as SessionEntry;
  const sessions: StatusReply = {
    holds: [],
    leftovers: [],
    warnings: [],
    sessions: [
      entry('Active', 'done'),
      entry('Creating'),
      entry('Removing'),
      entry('Closed', 'active'),
    ],
  };
  expect(activeSessionCount(sessions)).toBe(2);
  expect(activeSessionCount({ ...sessions, sessions: [] })).toBe(0);
});

describe('daemonStatus query observations', () => {
  const data = (accept_errors: number): DaemonStatus => ({
    holds: [],
    warnings: [],
    reconcile: { runs: 0, last: null },
    repo_waiting: {},
    verify: null,
    fds: { open: 10, limit: 100, accept_errors },
  });
  const initial = () => ({ timeouts: 0, lastOkAt: 0, dataUpdatedAt: 0, errorUpdatedAt: 0 });
  const error = (why: string) =>
    Object.assign(new Error('probe failed'), { code: 'Busy', detail: { reason: why } });

  test('counts query timeouts once, coalesces within 4 s, and clears on a successful completion', () => {
    const query = {
      data: data(15),
      dataUpdatedAt: 1000,
      errorUpdatedAt: 0,
      error: null as Error | null,
    };
    let health = observeDaemonHealth(initial(), query);
    const model = (now: number) =>
      statusBarModel(
        {
          daemon: {
            pending: false,
            data: query.data,
            updatedAt: query.dataUpdatedAt,
            error: query.error,
          },
          health,
          sessions: undefined,
          deps: undefined,
          du: undefined,
        },
        now
      );
    expect(health).toMatchObject({ timeouts: 0, lastOkAt: 1000, prevAcceptErrors: undefined });
    query.error = error('daemon_timeout');
    query.errorUpdatedAt = 9000;
    health = observeDaemonHealth(health, query);
    expect(health.timeouts).toBe(1);
    expect(observeDaemonHealth(health, query)).toBe(health);
    expect(model(30_000).daemon.state).toBe('pending');
    query.errorUpdatedAt = 10_000;
    health = observeDaemonHealth(health, query);
    expect(health.timeouts).toBe(1);
    query.errorUpdatedAt = 17_000;
    health = observeDaemonHealth(health, query);
    expect(health.timeouts).toBe(2);
    expect(model(20_999).daemon.state).toBe('pending');
    expect(model(21_000).daemon.label).toBe("Daemon isn't responding");
    query.dataUpdatedAt = 22_000;
    query.error = null;
    health = observeDaemonHealth(health, query);
    expect(health).toMatchObject({ timeouts: 0, lastOkAt: 22_000 });
    expect(health.lastTimeoutAt).toBeUndefined();
    expect(model(22_000).daemon.state).toBe('up');
    query.error = error('request_in_flight');
    query.errorUpdatedAt = 27_000;
    health = observeDaemonHealth(health, query);
    expect(health.timeouts).toBe(0);
    expect(model(45_000).daemon.state).toBe('pending');
    query.error = error('daemon_timeout');
    query.errorUpdatedAt = 50_000;
    health = observeDaemonHealth(health, query);
    expect(health.timeouts).toBe(1);
    expect(model(50_000).daemon.state).toBe('pending');
  });

  test.each(['request_in_flight', 'not_tauri', 'shed', 'too_many_open_files'])(
    '%s without a prior timeout adds no timeout evidence',
    (why) => {
      const query = {
        data: data(15),
        dataUpdatedAt: 1000,
        errorUpdatedAt: 5000,
        error: error(why),
      };
      expect(observeDaemonHealth(initial(), query).timeouts).toBe(0);
    }
  );

  test.each(['daemon_timeout', 'request_in_flight'])(
    '%s followed by joined reads escalates only with prior timeout evidence and 20 s',
    (firstError) => {
      // Use epoch milliseconds so the good reply at t=0 is distinct from no prior Ok.
      const start = Date.parse('2026-11-13T15:00:00Z');
      const query = {
        data: data(15),
        dataUpdatedAt: start,
        errorUpdatedAt: 0,
        error: null as Error | null,
      };
      let health = observeDaemonHealth(initial(), query);
      for (const seconds of [5, 10, 15, 20]) {
        const now = start + seconds * 1000;
        query.error = error(seconds === 5 ? firstError : 'request_in_flight');
        query.errorUpdatedAt = now;
        health = observeDaemonHealth(health, query);
        expect(health.timeouts).toBe(firstError === 'daemon_timeout' ? seconds / 5 : 0);
        expect(observeDaemonHealth(health, query)).toBe(health);
        const model = statusBarModel(
          {
            daemon: {
              pending: false,
              data: query.data,
              updatedAt: query.dataUpdatedAt,
              error: query.error,
            },
            health,
            sessions: undefined,
            deps: undefined,
            du: undefined,
          },
          now
        );
        const down = firstError === 'daemon_timeout' && seconds === 20;
        expect(model.daemon).toMatchObject({
          state: down ? 'down' : 'pending',
          label: down ? "Daemon isn't responding" : 'Checking the daemon…',
        });
        if (down)
          expect(model.daemon.detail).toBe('An earlier request is still waiting for the daemon.');
      }
    }
  );

  test('manual Refresh preserves an in-flight daemon_status read and its timeout evidence', async () => {
    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    let reads = 0;
    let aborts = 0;
    let rejectRead!: (error: Error) => void;
    const observer = new QueryObserver(qc, {
      queryKey: ['daemonStatus'],
      initialData: data(15),
      initialDataUpdatedAt: 1000,
      queryFn: ({ signal }) => {
        reads++;
        signal.addEventListener('abort', () => aborts++);
        return new Promise<DaemonStatus>((_resolve, reject) => {
          rejectRead = reject;
        });
      },
    });
    const unsubscribe = observer.subscribe(() => {});
    try {
      const query = qc.getQueryCache().find({ queryKey: ['daemonStatus'] })!;
      const original = query.promise!;
      const result = original.catch((error: unknown) => error);
      expect(reads).toBe(1);
      const refreshed = refreshAll(qc);
      expect(query.state.isInvalidated).toBe(true);
      expect(query.promise).toBe(original);
      expect(reads).toBe(1);
      expect(aborts).toBe(0);

      const timeout = error('daemon_timeout');
      rejectRead(timeout);
      await refreshed;
      expect(await result).toBe(timeout);
      expect(query.state.error).toBe(timeout);
      expect(query.state.fetchStatus).toBe('idle');
      expect(observeDaemonHealth(initial(), observer.getCurrentResult()).timeouts).toBe(1);
      expect(reads).toBe(1);
      expect(aborts).toBe(0);
    } finally {
      unsubscribe();
      qc.clear();
    }
  });

  test('joined reads use the same 4 s merge boundary as timeouts', () => {
    const query = {
      data: data(15),
      dataUpdatedAt: 1000,
      errorUpdatedAt: 5000,
      error: error('daemon_timeout'),
    };
    let health = observeDaemonHealth(initial(), query);
    query.error = error('request_in_flight');
    query.errorUpdatedAt = 8999;
    health = observeDaemonHealth(health, query);
    expect(health).toMatchObject({ timeouts: 1, lastTimeoutAt: 5000 });
    query.errorUpdatedAt = 9000;
    health = observeDaemonHealth(health, query);
    expect(health).toMatchObject({ timeouts: 2, lastTimeoutAt: 9000 });
    query.errorUpdatedAt = 9001;
    health = observeDaemonHealth(health, query);
    expect(health).toMatchObject({ timeouts: 2, lastTimeoutAt: 9000 });
  });

  test('file-handle shedding clears evidence before a later joined read', () => {
    const query = {
      data: data(15),
      dataUpdatedAt: 1000,
      errorUpdatedAt: 5000,
      error: error('daemon_timeout'),
    };
    let health = observeDaemonHealth(initial(), query);
    query.error = error('too_many_open_files');
    query.errorUpdatedAt = 10_000;
    health = observeDaemonHealth(health, query);
    expect(health.timeouts).toBe(0);
    expect(health.lastTimeoutAt).toBeUndefined();
    query.error = error('request_in_flight');
    query.errorUpdatedAt = 15_000;
    health = observeDaemonHealth(health, query);
    expect(health.timeouts).toBe(0);
    expect(health.lastTimeoutAt).toBeUndefined();
  });

  test('accept_errors compares successful replies across errors and counter resets', () => {
    const query = {
      data: data(15),
      dataUpdatedAt: 1000,
      errorUpdatedAt: 0,
      error: null as Error | null,
    };
    let health = observeDaemonHealth(initial(), query);
    const chips = () => {
      const m = statusBarModel(
        {
          daemon: {
            pending: false,
            data: query.data,
            updatedAt: query.dataUpdatedAt,
            error: query.error,
          },
          health,
          sessions: undefined,
          deps: undefined,
          du: undefined,
        },
        Math.max(query.dataUpdatedAt, query.errorUpdatedAt)
      );
      return [...m.chips, ...m.overflow];
    };
    expect(chips()).toEqual([]);
    query.error = error('request_in_flight');
    query.errorUpdatedAt = 5000;
    health = observeDaemonHealth(health, query);
    expect(health.prevAcceptErrors).toBeUndefined();
    query.data = data(16);
    query.dataUpdatedAt = 10_000;
    query.error = null;
    health = observeDaemonHealth(health, query);
    expect(health.prevAcceptErrors).toBe(15);
    expect(chips().map((c) => c.id)).toEqual(['fds']);
    expect(observeDaemonHealth(health, query)).toBe(health);
    query.error = error('request_in_flight');
    query.errorUpdatedAt = 12_000;
    health = observeDaemonHealth(health, query);
    expect(chips().map((c) => c.id)).toEqual(['fds']);
    query.error = null;
    query.data = data(0);
    query.dataUpdatedAt = 15_000;
    health = observeDaemonHealth(health, query);
    expect(health.prevAcceptErrors).toBe(16);
    expect(chips()).toEqual([]);
    query.data = data(1);
    query.dataUpdatedAt = 20_000;
    health = observeDaemonHealth(health, query);
    expect(health.prevAcceptErrors).toBe(0);
    expect(chips().map((c) => c.id)).toEqual(['fds']);
  });
});

describe('Waiting chip navigation', () => {
  test.each(['missing', 'hidden', 'open', 'no-button'])(
    'navigates first, focuses the Waiting button and opens only a closed popover (%s)',
    (state) => {
      const calls: string[] = [];
      let frame: FrameRequestCallback | undefined;
      const oldFrame = Object.getOwnPropertyDescriptor(globalThis, 'requestAnimationFrame');
      const oldDocument = Object.getOwnPropertyDescriptor(globalThis, 'document');
      Object.defineProperty(globalThis, 'requestAnimationFrame', {
        configurable: true,
        value: (cb: FrameRequestCallback) => {
          frame = cb;
          return 1;
        },
      });
      Object.defineProperty(globalThis, 'document', {
        configurable: true,
        value: {
          querySelector: (selector: string) =>
            selector === 'button.waiting-note'
              ? state === 'no-button'
                ? null
                : { focus: () => calls.push('focus'), click: () => calls.push('click') }
              : state === 'missing'
                ? null
                : { getClientRects: () => ({ length: state === 'open' ? 1 : 0 }) },
        },
      });
      try {
        showWaiting((screen) => calls.push(screen));
        expect(calls).toEqual(['sessions']);
        frame!(0);
        expect(calls).toEqual(
          state === 'no-button'
            ? ['sessions']
            : state === 'open'
              ? ['sessions', 'focus']
              : ['sessions', 'focus', 'click']
        );
      } finally {
        if (oldFrame) Object.defineProperty(globalThis, 'requestAnimationFrame', oldFrame);
        else Reflect.deleteProperty(globalThis, 'requestAnimationFrame');
        if (oldDocument) Object.defineProperty(globalThis, 'document', oldDocument);
        else Reflect.deleteProperty(globalThis, 'document');
      }
    }
  );
});

// Chip colours: the tray badge palette (gui.md §5.8), readable as 12px text on the chip tint.
describe('status bar chip colours', () => {
  const globals = readFileSync(join(import.meta.dir, '../app/globals.css'), 'utf8');
  const block = (sel: string) => {
    const i = globals.indexOf(sel);
    return globals.slice(i, globals.indexOf('}', i));
  };
  const blocks: Record<ThemeName, string> = {
    light: block(':root {'),
    dark: block(":root[data-theme='dark'] {"),
  };
  const read = (b: string, name: string) =>
    new RegExp(`${name}:\\s*(#[0-9a-fA-F]{6})`).exec(b)?.[1]?.toLowerCase();
  // --danger has one value for both themes; red chips paint mark, edge and tint with it.
  const danger = read(blocks.light, '--danger');
  const moduleCss = readFileSync(join(import.meta.dir, 'StatusBar.module.css'), 'utf8');

  test('the chip CSS tints with the percentages checked below', () => {
    expect(danger).toBe('#d4493a');
    expect(moduleCss).toContain('color-mix(in srgb, var(--ink) 10%, transparent)');
    expect(moduleCss).toContain('color-mix(in srgb, var(--ink) 16%, transparent)');
  });

  for (const theme of ['light', 'dark'] as ThemeName[]) {
    for (const sev of ['red', 'amber', 'purple', 'blue']) {
      test(`${theme}: ${sev} text >= 4.5:1 on its tint, mark >= 3:1 on the bar`, () => {
        const text = read(blocks[theme], `--sev-${sev}`);
        expect(text, `--sev-${sev} in ${theme}`).toBeDefined();
        const ink = sev === 'red' ? danger! : text!;
        const bg = TOKENS[theme].bgApp;
        for (const pct of [0, 10, 16])
          expect(contrast(text!, mix(ink, pct, bg))).toBeGreaterThanOrEqual(4.5);
        expect(contrast(ink, bg)).toBeGreaterThanOrEqual(3);
      });
    }
  }

  test('the tokens are the tray badge colours (Down/Alert, Waiting, Conflict, Syncing)', () => {
    const rs = readFileSync(join(import.meta.dir, '../../src-tauri/src/tray_palette.rs'), 'utf8');
    const tray = new Map<string, string>();
    const re = /\(Icon::(\w+)[^,]*, (true|false)\) => \[0x(\w\w), 0x(\w\w), 0x(\w\w)\]/g;
    for (const m of rs.matchAll(re))
      tray.set(
        `${m[1]}:${m[2] === 'true' ? 'dark' : 'light'}`,
        `#${m[3]}${m[4]}${m[5]}`.toLowerCase()
      );
    const icon = { red: 'Down', amber: 'Waiting', purple: 'Conflict', blue: 'Syncing' };
    for (const theme of ['light', 'dark'] as ThemeName[])
      for (const [sev, name] of Object.entries(icon))
        expect(read(blocks[theme], `--sev-${sev}`), `${sev} ${theme}`).toBe(
          tray.get(`${name}:${theme}`)
        );
  });
});

describe('progress bar', () => {
  const scan: ProgressView = {
    row: {
      id: 'du_scan',
      source: 'daemon',
      kind: 'du_scan',
      done: 120,
      total: 300,
      unit: 'units',
      elapsed_ms: 130_000,
      cancel: 'cancel',
    },
    label: 'Measuring storage',
    detail: '120 of 300 · 2 min 10 s',
    percent: 40,
    more: 1,
    others: ['Reconciling workspaces'],
    cancel: true,
  };

  test('shows the figure, the bar, +N and Cancel; the click opens the scan section', () => {
    const { calls, h } = recorder();
    let cancelled = 0;
    const tree = StatusBarView({
      model: calm,
      progress: scan,
      onCancelProgress: () => cancelled++,
      ...h,
    });
    const html = renderToStaticMarkup(tree);
    expect(html).toContain('data-testid="status-progress"');
    expect(html).toMatch(/<progress[^>]*max="100"[^>]*value="40"/);
    expect(html).toContain('120 of 300 · 2 min 10 s');
    expect(html).toContain('+1');
    expect(html).toContain('aria-label="Cancel the size scan"');
    const item = elements(tree).find((e) => e.type === ProgressItem)!;
    const inner = ProgressItem(item.props as Parameters<typeof ProgressItem>[0]);
    for (const b of buttons(inner)) (b.props.onClick as () => void)();
    expect(calls).toEqual([['open', 'scan']]);
    expect(cancelled).toBe(1);
  });

  test('no Cancel without the feature, a moving stripe without a figure, nothing when idle', () => {
    const plain = renderToStaticMarkup(
      <StatusBarView
        model={calm}
        progress={{ ...scan, cancel: false, percent: null, detail: '75 min', more: 0 }}
        {...recorder().h}
      />
    );
    expect(plain).not.toContain('status-progress-cancel');
    expect(plain).toMatch(/<progress[^>]*max="100"[^>]*\/?>/);
    expect(plain).not.toMatch(/<progress[^>]*value=/);
    expect(render(calm)).not.toContain('status-progress');
  });

  test('a cancel in flight disables the button; the scan chip gives way to the bar', () => {
    const html = renderToStaticMarkup(
      <StatusBarView
        model={calm}
        progress={scan}
        cancelling
        onCancelProgress={() => {}}
        {...recorder().h}
      />
    );
    expect(html).toContain('Cancelling…');
    expect(html).toMatch(
      /data-testid="status-progress-cancel"[^>]*disabled=""|disabled=""[^>]*data-testid="status-progress-cancel"/
    );
    const chip: Chip = {
      id: 'scan',
      sev: 'muted',
      rank: 6,
      text: 'Measuring storage · 1 done, 2 queued',
    };
    const withChip: StatusBarModel = { ...calm, chips: [chip] };
    expect(withoutScanChip(withChip, scan).chips).toEqual([]);
    expect(withoutScanChip(withChip, null).chips).toEqual([chip]);
  });
});
