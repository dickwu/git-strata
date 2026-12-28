import { describe, expect, test } from 'bun:test';
import { renderToStaticMarkup } from 'react-dom/server';
import { daemonCopy } from '@/lib/daemonCopy';
import type { StorageView } from '@/lib/daemonPanel';
import type { DaemonStatus, GcPreviewReply } from '@/lib/types';
import { GcConfirm } from './GcDialog';
import { TrashBlock, type GcControl } from './TrashBlock';

const trash: StorageView['trash'] = {
  entries: 1796,
  eligible: 1790,
  young: 6,
  unmeasured: 0,
  floorSecs: 3600,
  gc: 'git-strata gc',
  size: { min: 12 * 1024 ** 3, max: 33 * 1024 ** 3, asOf: '2026-12-24T10:00:00Z' },
  queued: null,
};

const status = (o: Partial<DaemonStatus> = {}): DaemonStatus => ({
  holds: [],
  reconcile: { runs: 1, last: null },
  repo_waiting: {},
  verify: null,
  warnings: [],
  features: ['gc.purge', 'gc.guarded'],
  inflight: [],
  purge: {
    pending_entries: 0,
    running: false,
    entries_removed: 0,
    files_removed: 0,
    stuck: [],
  },
  ...o,
});

const preview = (o: Partial<NonNullable<GcPreviewReply['preview']>> = {}): GcPreviewReply => ({
  dry_run: true,
  preview: { floor_secs: 3600, trash_eligible: 1788, trash_young: 6, trash_refused: [], ...o },
});

const control = (o: Partial<GcControl> = {}): GcControl => ({
  status: status(),
  preview: undefined,
  running: false,
  settling: false,
  outcome: null,
  onAsk: () => {},
  ...o,
});

const render = (gc?: GcControl, t: StorageView['trash'] = trash) =>
  renderToStaticMarkup(<TrashBlock trash={t} gc={gc} />).replace(/<!-- -->/g, '');
const button = (html: string) => html.match(/<button[^>]*data-testid="gc-run"[^>]*>/)?.[0] ?? '';

describe('TrashBlock', () => {
  test('an older daemon keeps the count and the CLI command, and gets no button', () => {
    const html = render();
    expect(html).toContain('1,790 trash entries older than 1 h can be emptied by');
    expect(html).toContain('git-strata gc');
    expect(html).toContain(daemonCopy.storage.trashHuman);
    expect(button(html)).toBe('');
  });

  test('a purge-only daemon keeps the preview but cannot start collection', () => {
    const html = render(
      control({ status: status({ features: ['gc.purge'] }), preview: preview() })
    );
    expect(html).toContain('1,788 trash entries older than 1 h can be deleted.');
    expect(button(html)).toContain('disabled');
    expect(html).toContain('Update the daemon');
  });

  test('what gc would take, its estimated size, what is too young, and the button', () => {
    const html = render(control({ preview: preview() }));
    expect(html).toContain('1,788 trash entries older than 1 h can be deleted.');
    expect(html).toContain('Estimated size: 12 GB to 33 GB, as of ');
    expect(html).toContain('6 trash entries are younger than 1 h');
    expect(html).not.toContain(daemonCopy.storage.trashHuman);
    expect(button(html)).not.toBe('');
    expect(button(html)).not.toContain('disabled');
    expect(html).toContain('Run garbage collection…');
  });

  test('until the dry run has answered, the count says that it is by age only', () => {
    const html = render(control());
    expect(html).toContain(
      '1,790 trash entries are older than 1 h. Garbage collection deletes the ones that nothing points to. Estimated size: '
    );
    expect(html).not.toContain('can be deleted');
    expect(render(control(), { ...trash!, eligible: 1 })).toContain(
      '1 trash entry is older than 1 h. Garbage collection deletes it if nothing points to it.'
    );
  });

  test('entries that something still points to: how many, the paths behind a disclosure', () => {
    const refused = preview({ trash_eligible: 3, trash_refused: ['/d/store/trash/1-<b>a</b>'] });
    const html = render(control({ preview: refused }));
    expect(html).toContain('3 trash entries older than 1 h can be deleted.');
    expect(html).toContain('1 older entry stays, because something still points to it.');
    // du has measured them all together.
    expect(html).toContain('Estimated size with the older entries that stay: 12 GB to 33 GB');
    // Plain text (G6).
    expect(html).toContain('/d/store/trash/1-&lt;b&gt;a&lt;/b&gt;');
  });

  test('the background deletion while it runs, and what it could not delete', () => {
    const busy = control({
      status: status({
        purge: {
          pending_entries: 1204,
          running: true,
          entries_removed: 3100,
          files_removed: 1_204_500,
          stuck: ['/d/store/trash-purge/1-a'],
          last_error: 'Operation not permitted',
        },
      }),
    });
    const html = render(busy);
    expect(html).toContain('Deleting in the background: 1,204 entries to go.');
    expect(render(busy, { ...trash!, queued: 20 * 1024 ** 3 })).toContain(
      'Deleting in the background: 1,204 entries to go, up to 20 GB.'
    );
    expect(html).toContain(
      'Deleted since the daemon started: 3,100 entries (1,204,500 files and directories).'
    );
    expect(html).toContain('1 entry could not be deleted.');
    expect(html).toContain('/d/store/trash-purge/1-a');
    expect(html).toContain('Last error: Operation not permitted');
  });

  test('a daemon that has deleted nothing says nothing about it', () => {
    const html = render(control());
    expect(html).not.toContain('Deleting in the background');
    expect(html).not.toContain('Deleted since');
  });

  test('off, with the reason in words beside the button, after an unknown outcome', () => {
    const html = render(
      control({ status: status({ warnings: [{ UnknownPublish: { id: 12 } }] }) })
    );
    expect(button(html)).toContain('disabled');
    expect(html).toContain('Off while the result of publish 12 is unknown');
    // The reason belongs to the button for a screen reader too.
    const id = button(html).match(/aria-describedby="([^"]+)"/)?.[1];
    expect(html).toContain(`id="${id}"`);
  });

  test('off while a gc runs, whoever started it', () => {
    const own = render(control({ running: true }));
    expect(button(own)).toContain('disabled');
    expect(own).toContain('You can close this window; the daemon carries on.');
    const started_at = '2026-12-24T10:00:00Z';
    const inflight = [{ method: 'gc', phase: 'running' as const, started_at }];
    const other = render(control({ status: status({ inflight }) }));
    expect(button(other)).toContain('disabled');
    expect(other).toContain('Garbage collection is running.');
  });

  test('how the last run ended, or why the last try was none', () => {
    const at = Date.parse('2026-12-24T10:00:00Z');
    const done = {
      ok: true,
      ran: true,
      at,
      title: '3 trash entries are queued. The daemon deletes them in the background.',
      lines: ['web: 1 base generation moved to the trash'],
    };
    const html = render(control({ outcome: done }));
    expect(html).toContain('Last run, ');
    expect(html).toContain('3 trash entries are queued.');
    expect(html).toContain('web: 1 base generation moved to the trash');

    const title = daemonCopy.gc.result.publishing;
    const refused = render(control({ outcome: { ok: false, ran: false, at, title, lines: [] } }));
    expect(refused).toContain('Last try, ');
    expect(refused).toContain(title);
    expect(refused).not.toContain('Last run');
  });

  test('right after a run the counts from before it are not shown', () => {
    const purge = {
      pending_entries: 1788,
      running: true,
      entries_removed: 0,
      files_removed: 0,
      stuck: [],
    };
    const gc = control({ settling: true, preview: preview(), status: status({ purge }) });
    const html = render(gc, { ...trash!, queued: 5 * 1024 ** 3 });
    expect(html).toContain('Counting the trash again…');
    expect(html).not.toMatch(/1,788 trash entries|1,790|younger|Estimated/);
    // What the daemon has queued is in its status, the size of it only in du.
    expect(html).toContain('Deleting in the background: 1,788 entries to go.');
  });

  test('nothing eligible still offers the run: it also takes old base generations', () => {
    const html = render(control(), { ...trash!, entries: 0, eligible: 0, young: 0, size: null });
    expect(html).toContain(daemonCopy.storage.trashEmpty);
    expect(button(html)).not.toContain('disabled');
  });

  test('without any count yet it says so, and the run is still there', () => {
    const html = render(control(), null);
    expect(html).toContain(daemonCopy.storage.trashUnavailable);
    expect(button(html)).not.toBe('');
  });
});

describe('GcConfirm', () => {
  test('says what a gc does, what it never does by itself, and the same command', () => {
    const html = renderToStaticMarkup(
      <GcConfirm blocked={null} onCancel={() => {}} onRun={() => {}} />
    );
    expect(html).toContain('Moves leftover directories of removed sessions to the trash.');
    expect(html).toContain('base generations and dependency sets older than 14 days');
    expect(html).toContain('trash entries older than 1 h that nothing points to');
    expect(html).toContain('Trash is only emptied when you run this.');
    expect(html).toContain('git-strata gc');
    const labels = [...html.matchAll(/<button[^>]*>(.*?)<\/button>/g)].map((m) =>
      m[1].replace(/<[^>]*>/g, '')
    );
    expect(labels).toContain('Cancel');
    expect(labels).toContain('Run garbage collection');
  });

  test('off with the reason when that changed while the dialog was open', () => {
    const blocked = daemonCopy.gc.blocked({ kind: 'publishing' });
    const html = renderToStaticMarkup(
      <GcConfirm blocked={blocked} onCancel={() => {}} onRun={() => {}} />
    );
    expect(html).toContain(blocked);
    const run = html.match(/<button[^>]*ant-btn-primary[^>]*>/)?.[0];
    expect(run).toContain('disabled');
  });

  test('nothing binds Enter: no form, no submit button, no autofocus (G3)', () => {
    const html = renderToStaticMarkup(
      <GcConfirm blocked={null} onCancel={() => {}} onRun={() => {}} />
    );
    expect(html).not.toMatch(/<form|type="submit"|autofocus/i);
  });
});
