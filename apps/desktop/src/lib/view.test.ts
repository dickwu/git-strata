import { describe, expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import type {
  AutoCloseReplyFields,
  DaemonStatus,
  DepsList,
  Proposal,
  StatusReply,
  Workspace,
} from './types';
import {
  daemonView,
  filterRows,
  openTarget,
  knownAgents,
  mainEditWarning,
  usedRepos,
  waitingCount,
  waitingItems,
  waitingGroups,
  STUCK_AFTER,
  sessionDetail,
  sessionRows,
  sessionMarks,
  short,
} from './view';
import { bytes, ago } from './copy';

const fx = <T>(name: string): T =>
  JSON.parse(
    readFileSync(join(import.meta.dir, '../../src-tauri/tests/fixtures/p1', `${name}.json`), 'utf8')
  ) as T;

const all = fx<StatusReply>('status_all');
const one = fx<StatusReply>('status_session');
const deps = fx<DepsList>('deps_list');
const daemon = fx<DaemonStatus>('daemon_status');

describe('sessionRows', () => {
  test('one row per session, newest first', () => {
    const rows = sessionRows(all);
    expect(rows.map((r) => r.id)).toEqual(['S2', 'S1']);
    expect(rows[1]).toMatchObject({
      ticket: 'T-101',
      state: 'Active',
      repos: 2,
      pending: 0,
      conflicts: 0,
      health: 'Ok',
    });
  });
  test('no reply → no rows', () => {
    expect(sessionRows(undefined)).toEqual([]);
  });
  test('worst health and conflict counts surface', () => {
    const copy: StatusReply = structuredClone(all);
    const s1 = copy.sessions.find((s) => s.status.manifest.id === 'S1')!;
    s1.status.workspaces.web.health = 'Degraded';
    s1.status.workspaces.web.conflicts = [{ path: 'a' }, { path: 'b' }];
    const r = sessionRows(copy).find((x) => x.id === 'S1')!;
    expect(r.health).toBe('Degraded');
    expect(r.conflicts).toBe(2);
  });
});

describe('completion marks', () => {
  const marked = () => {
    const reply = structuredClone(all);
    reply.sessions.find((s) => s.status.manifest.id === 'S1')!.status.mark = {
      state: 'done',
      note: '<b>landed</b>\tneeds\nreview',
      by: { kind: 'agent' },
      at: '2026-11-04T12:00:00Z',
    };
    return reply;
  };

  test('absent legacy marks mean active; done does not change lifecycle or creation order', () => {
    const rows = sessionRows(marked());
    expect(rows.map((r) => [r.id, r.mark])).toEqual([
      ['S2', 'active'],
      ['S1', 'done'],
    ]);
    expect(rows[1].state).toBe('Active');
    expect(rows[1].note).toBe('<b>landed</b>\tneeds\nreview');
    expect(sessionRows(all).every((r) => r.mark === 'active' && r.note === null)).toBe(true);
    expect(sessionMarks(rows)).toEqual([
      { name: 'active', label: 'Active', sessions: 1 },
      { name: 'done', label: 'Done', sessions: 1 },
    ]);
  });

  test('a mark the daemon wrote reads like any done mark, with its reasons as the note', () => {
    const reply = marked();
    const note =
      'auto-close did not close this session: not_pushed:\nfront: base 3f9c… is not on origin/main';
    reply.sessions.find((s) => s.status.manifest.id === 'S1')!.status.mark = {
      state: 'done',
      note,
      by: { kind: 'daemon' },
      at: '2026-11-04T12:00:00Z',
    };
    const row = sessionRows(reply).find((r) => r.id === 'S1')!;
    expect(row.mark).toBe('done');
    expect(row.note).toBe(note);
  });

  test('publish/push reply fields type-check closed and auto_close', () => {
    const closed: AutoCloseReplyFields = {
      closed: true,
      auto_close: {
        closed: true,
        reasons: [],
        rejudged: [],
        sessions: {
          's-aaaaaaaa': {
            closed: true,
            in_group: true,
            reasons: [],
            detail: {},
            rm: { session: 's-aaaaaaaa', discarded: false },
            mark: { written: false },
          },
        },
      },
    };
    expect(closed.closed).toBe(true);
    expect(closed.auto_close!.sessions['s-aaaaaaaa'].closed).toBe(true);

    // Push with only opted-out candidates omits top-level closed (§6).
    const judgedNone: AutoCloseReplyFields = {
      auto_close: {
        closed: false,
        reasons: [],
        rejudged: [],
        sessions: {
          's-bbbbbbbb': {
            closed: false,
            in_group: false,
            reasons: ['disabled'],
            detail: { repo: 'front' },
            mark: { written: false },
          },
        },
      },
    };
    expect(judgedNone.closed).toBeUndefined();
    expect(judgedNone.auto_close!.closed).toBe(false);
  });

  test('state is OR within marks and AND with repo/text filters, including note words', () => {
    const rows = sessionRows(marked());
    const ids = (r: typeof rows) => r.map((r) => r.id);
    expect(ids(filterRows(rows, { repos: [], marks: ['done'] }))).toEqual(['S1']);
    expect(ids(filterRows(rows, { repos: [], marks: ['active'] }))).toEqual(['S2']);
    expect(ids(filterRows(rows, { repos: [], marks: ['active', 'done'] }))).toEqual(['S2', 'S1']);
    expect(
      ids(filterRows(rows, { repos: ['tool'], marks: ['done'], text: 'needs review' }))
    ).toEqual(['S1']);
    expect(ids(filterRows(rows, { repos: [], marks: ['active'], text: 'review' }))).toEqual([]);
    expect(sessionMarks([]).map((x) => x.sessions)).toEqual([0, 0]);
  });
});

describe('sessionDetail', () => {
  test('repos sorted, short hashes available, checkpoints newest first', () => {
    const d = sessionDetail(one, one.sessions[0].status.manifest.id)!;
    expect(d).not.toBeNull();
    expect(d.repos.map((r) => r.repo)).toEqual(['tool', 'web']);
    expect(d.repos[0].chain).toMatchObject({ branch: 'main', state: 'Absent' });
    expect(short(d.repos[0].head)).toHaveLength(7);
    const ids = d.checkpoints.map((c) => c.id);
    expect(ids).toEqual([...ids].sort((a, b) => b - a));
    for (const c of d.checkpoints) expect(c.at.getUTCFullYear()).toBe(2026);
  });
  test('S1 from status_all has two checkpoints', () => {
    const d = sessionDetail(all, 'S1')!;
    expect(d.checkpoints.map((c) => c.id)).toEqual([2, 1]);
    expect(d.repos.find((r) => r.repo === 'web')!.checkpoint).toBe(2);
    // status{all} has no `chains` key (a status-perf daemon computes them only on request)
    expect(all.chains).toBeUndefined();
    for (const r of d.repos) expect(r.chain).toBeNull();
  });
  test('unknown id → null', () => {
    expect(sessionDetail(all, 'S99')).toBeNull();
  });
});

describe('daemonView', () => {
  test('fixture daemon has no api key → legacy, nothing waiting', () => {
    const v = daemonView(daemon);
    expect(v.legacy).toBe(true);
    expect(v.waiting).toEqual([]);
    expect(v.reconcileRuns).toBe(0);
    expect(v.holds).toBe(0);
  });
  test('api key present → not legacy; waiting sorted by count', () => {
    const v = daemonView({
      ...daemon,
      api: 1,
      repo_waiting: { a: 1, b: 3, c: 0 },
      warnings: [{ kind: 'Drift', message: 'x' }, 'plain'],
    });
    expect(v.legacy).toBe(false);
    expect(v.waiting).toEqual([
      { repo: 'b', n: 3 },
      { repo: 'a', n: 1 },
    ]);
    // Classified for display (statusBar.ts); the raw entry stays for the Details disclosure.
    expect(v.warnings.map((w) => w.raw)).toEqual([{ kind: 'Drift', message: 'x' }, 'plain']);
  });
  test('LongHold of auto-rebase work: never red, no JSON in its text, raw entry kept', () => {
    // The 2026-11-13 09:27 shape: a catch_up repo take carries no session on 0.2.2.
    const since = { secs_since_epoch: 1_794_511_672, nanos_since_epoch: 116_980_000 };
    const hold = { LongHold: { repo: 'tool', method: 'catch_up', since } };
    const v = daemonView(
      {
        ...daemon,
        holds: [{ repo: 'tool', method: 'catch_up', session: null, since }],
        queues: [{ session: 's-eqyyt2k7', holder: 'catch_up', since, queued: ['sync'] }],
        warnings: [hold],
      },
      1_794_511_672_000 + 2 * 60_000
    );
    expect(v.warnings).toHaveLength(1);
    const [w] = v.warnings;
    expect(w.kind).toBe('LongHold');
    expect(w.cls).not.toBe('error');
    expect(w.sev).not.toBe('red');
    expect(w.text).not.toContain('{');
    expect(w.text).not.toContain('secs_since_epoch');
    expect(w.raw).toEqual(hold);
  });
});

describe('openTarget (tray strata://open)', () => {
  test('deps proposal → the session that made it', () => {
    expect(openTarget('waiting:deps:1', all, deps)).toEqual({ session: 'S2' });
  });
  test('unknown proposal → list', () => {
    expect(openTarget('waiting:deps:9', all, deps)).toEqual({ session: null });
  });
  test('conflict → first session with conflicts in that repo', () => {
    const c: StatusReply = structuredClone(all);
    c.sessions.find((s) => s.status.manifest.id === 'S2')!.status.workspaces.tool.conflicts = [{}];
    expect(openTarget('waiting:conflict:tool', c, deps)).toEqual({ session: 'S2' });
    expect(openTarget('waiting:conflict:web', c, deps)).toEqual({ session: null });
  });
});

describe('formatting', () => {
  test('bytes', () => {
    expect(bytes(0)).toBe('0 B');
    expect(bytes(512)).toBe('512 B');
    expect(bytes(937984)).toBe('916 KB');
    expect(bytes(1536)).toBe('1.5 KB');
  });
  test('ago', () => {
    expect(ago(3000)).toBe('just now');
    expect(ago(42000)).toBe('42 s ago');
    expect(ago(125000)).toBe('2 min ago');
  });
});

/** S1 with `n` repos: the fixture's tracked `tool` cloned; every third one is reference. */
function bigSession(n: number): StatusReply {
  const r: StatusReply = structuredClone(all);
  const s1 = r.sessions.find((s) => s.status.manifest.id === 'S1')!;
  const tmpl = s1.status.manifest.repos.tool;
  const ws = s1.status.workspaces.tool;
  s1.status.manifest.repos = {};
  s1.status.workspaces = {};
  for (let i = 0; i < n; i++) {
    const name = `repo-${String(i).padStart(2, '0')}`;
    s1.status.manifest.repos[name] = { ...structuredClone(tmpl), tracked: i % 3 !== 2 };
    s1.status.workspaces[name] = {
      ...structuredClone(ws),
      checkpoint: null,
      pending: [],
      conflicts: [],
    };
  }
  s1.checkpoints = [];
  return r;
}

describe('session repos (Sessions list tags)', () => {
  test('fixture repos map with tracked and used flags, used first', () => {
    const rows = sessionRows(all);
    expect(rows.find((r) => r.id === 'S1')!.repoList).toEqual([
      { name: 'tool', tracked: true, used: true },
      { name: 'web', tracked: true, used: true },
    ]);
    // S2: web is a reference workspace (tracked: false) with no changes → unused, last.
    expect(rows.find((r) => r.id === 'S2')!.repoList).toEqual([
      { name: 'tool', tracked: true, used: true },
      { name: 'web', tracked: false, used: false },
    ]);
  });
  test('an untracked repo becomes used once it has changes, conflicts or a checkpoint', () => {
    for (const touch of [
      (w: Workspace) => (w.pending = [{ path: 'a' }]),
      (w: Workspace) => (w.conflicts = [{ path: 'a' }]),
      (w: Workspace) => (w.checkpoint = 1),
    ]) {
      const r: StatusReply = structuredClone(all);
      const s2 = r.sessions.find((s) => s.status.manifest.id === 'S2')!;
      touch(s2.status.workspaces.web);
      const web = sessionRows(r)
        .find((x) => x.id === 'S2')!
        .repoList.find((x) => x.name === 'web')!;
      expect(web).toEqual({ name: 'web', tracked: false, used: true });
    }
  });
  test('23 repos: every one listed (rows wrap, nothing hidden), used before unused', () => {
    const r = sessionRows(bigSession(23)).find((x) => x.id === 'S1')!;
    expect(r.repos).toBe(23);
    expect(r.repoList).toHaveLength(23);
    const firstUnused = r.repoList.findIndex((x) => !x.used);
    expect(r.repoList.slice(0, firstUnused).every((x) => x.used)).toBe(true);
    expect(r.repoList.slice(firstUnused).every((x) => !x.used)).toBe(true);
    expect(r.repoList.filter((x) => x.used)).toHaveLength(16);
  });
  test('no agent recorded today → null', () => {
    expect(sessionRows(all).map((r) => r.agent)).toEqual([null, null]);
  });
});

describe('usedRepos / knownAgents (the tag bar)', () => {
  test('only used repos, with session counts, busiest first', () => {
    // web is used by S1 only (unused reference in S2).
    expect(usedRepos(sessionRows(all))).toEqual([
      { name: 'tool', sessions: 2 },
      { name: 'web', sessions: 1 },
    ]);
  });
  test('a repo drops out when no session uses it', () => {
    const r: StatusReply = structuredClone(all);
    r.sessions = r.sessions.filter((s) => s.status.manifest.id === 'S2');
    expect(usedRepos(sessionRows(r)).map((x) => x.name)).toEqual(['tool']);
  });
  test('agents are read from status or manifest once the daemon records them', () => {
    const r: StatusReply = structuredClone(all);
    (r.sessions[0].status as Record<string, unknown>).agent = 'claude-code';
    (r.sessions[1].status.manifest as Record<string, unknown>).agent = 'codex';
    const rows = sessionRows(r);
    expect(
      knownAgents(rows)
        .map((x) => x.name)
        .sort()
    ).toEqual(['claude-code', 'codex']);
    expect(knownAgents(sessionRows(all))).toEqual([]);
  });
});

describe('filterRows (repo AND, agent OR, text)', () => {
  const rows = sessionRows(all);
  const ids = (r: ReturnType<typeof sessionRows>) => r.map((x) => x.id);
  test('no filter keeps every row', () => {
    expect(ids(filterRows(rows, { repos: [] }))).toEqual(['S2', 'S1']);
  });
  test('repos combine as AND and match only used repos', () => {
    expect(ids(filterRows(rows, { repos: ['tool'] }))).toEqual(['S2', 'S1']);
    // S2 contains web but does not use it.
    expect(ids(filterRows(rows, { repos: ['web'] }))).toEqual(['S1']);
    expect(ids(filterRows(rows, { repos: ['web', 'tool'] }))).toEqual(['S1']);
    expect(ids(filterRows(rows, { repos: ['web', 'nope'] }))).toEqual([]);
  });
  test('repo selection matches exact names, not substrings', () => {
    expect(ids(filterRows(rows, { repos: ['we'] }))).toEqual([]);
  });
  test('text matches ticket, id or any repo name, every word', () => {
    expect(ids(filterRows(rows, { repos: [], text: 't-101' }))).toEqual(['S1']);
    expect(ids(filterRows(rows, { repos: [], text: 's2' }))).toEqual(['S2']);
    expect(ids(filterRows(rows, { repos: [], text: 'web' }))).toEqual(['S2', 'S1']);
    expect(ids(filterRows(rows, { repos: [], text: 'web t-102' }))).toEqual(['S2']);
  });
  test('agents: any of the selected; sessions without an agent drop out', () => {
    const r: StatusReply = structuredClone(all);
    (
      r.sessions.find((s) => s.status.manifest.id === 'S1')!.status as Record<string, unknown>
    ).agent = 'codex';
    const rr = sessionRows(r);
    expect(ids(filterRows(rr, { repos: [], agents: ['codex'] }))).toEqual(['S1']);
    expect(ids(filterRows(rr, { repos: [], agents: ['codex', 'claude-code'] }))).toEqual(['S1']);
    expect(ids(filterRows(rr, { repos: [], text: 'codex' }))).toEqual(['S1']);
  });
  test('23-repo session found by a repo deep in the list', () => {
    const big = sessionRows(bigSession(23));
    expect(ids(filterRows(big, { repos: ['repo-22'] }))).toEqual(['S1']);
  });
});

describe('waitingCount (Sessions header note, same rule as the tray)', () => {
  test('fixtures: nothing pending, no conflicts', () => {
    expect(waitingCount(all, deps)).toBe(0);
    expect(waitingCount(undefined, undefined)).toBe(0);
  });
  test('human waiting count excludes agent conflicts', () => {
    const d: DepsList = structuredClone(deps);
    d.proposals[0].state = { kind: 'Pending' };
    const s: StatusReply = structuredClone(all);
    s.sessions[0].status.workspaces.web.conflicts = [{ path: 'a' }, { path: 'b' }];
    expect(waitingCount(s, d)).toBe(1);
  });
  test('items: pending proposals by id, then conflicted workspaces, with where they belong', () => {
    const d: DepsList = structuredClone(deps);
    const p = d.proposals[0];
    d.proposals = [
      { ...p, id: 27, repo: 'app', state: { kind: 'Pending' }, origin: { kind: 'Main' } },
      {
        ...p,
        id: 25,
        repo: 'app',
        state: { kind: 'AwaitingPublish' },
        origin: { kind: 'Session', session: 's-a' },
      },
      {
        ...p,
        id: 22,
        repo: 'admin',
        state: { kind: 'Pending' },
        origin: { kind: 'Session', session: 's-b' },
      },
    ];
    const s: StatusReply = structuredClone(all);
    s.sessions[0].status.workspaces.web.conflicts = [{ path: 'a' }, { path: 'b' }];
    const items = waitingItems(s, d);
    expect(items.map((i) => i.key)).toEqual([
      'deps:22',
      'deps:27',
      `conflict:${s.sessions[0].status.manifest.id}:web`,
    ]);
    expect(items[0].session).toBe('s-b');
    expect(items[1].session).toBeNull();
    expect(items[1].since).toBe(p.created);
    expect(items[2]).toMatchObject({ kind: 'conflict', number: 2, repo: 'web', since: null });
  });
  test('the list follows each refresh: an approved proposal drops out', () => {
    const d: DepsList = structuredClone(deps);
    d.proposals[0].state = { kind: 'Pending' };
    expect(waitingItems(undefined, d)).toHaveLength(1);
    d.proposals[0].state = { kind: 'Applied' };
    expect(waitingItems(undefined, d)).toHaveLength(0);
  });
});

describe('main-sync waiting groups', () => {
  const now = Date.parse('2026-11-02T12:00:00Z');
  const capable = { ...daemon, features: ['status.upstream'] };
  function pending() {
    const s = structuredClone(all);
    const p: Proposal = {
      ...deps.proposals[0],
      id: 75,
      repo: 'web',
      state: { kind: 'Pending' },
      origin: { kind: 'Main' },
    };
    for (const entry of s.sessions) {
      entry.status.upstream = { clean: true, repos: {} };
      entry.status.manifest.repos.web.tracked = true;
      entry.status.workspaces.web.health = 'Ok';
      entry.status.workspaces.web.pending = [p];
      entry.status.workspaces.web.upstream = {
        behind: 3,
        deps: { proposal: 75, mode: 'apply', state: 'installing', from: p.from, to: p.to },
        auto: {
          source: 'main',
          state: 'deferred',
          reason: 'open_files',
          since: new Date(now - 3600000).toISOString(),
          attempts: 2,
        },
      };
    }
    return { s, d: { proposals: [p] } };
  }
  test('grouping and affected sessions follow pending, not proposal origin', () => {
    const { s, d } = pending();
    s.sessions[1].status.workspaces.web.pending = [];
    d.proposals.push({ ...d.proposals[0], id: 76, repo: 'tool' });
    const groups = waitingGroups(s, d);
    expect(groups.map((g) => g.repo)).toEqual(['tool', 'web']);
    expect(groups[1].items[0].affected?.map((x) => x.id)).toEqual([
      s.sessions[0].status.manifest.id,
    ]);
    expect(groups[1].items[0].affected?.[0].ticket).toBe(s.sessions[0].status.manifest.ticket);
  });
  test('apply-repo collapsing and feature gate', () => {
    const { s, d } = pending();
    expect(waitingGroups(s, d, capable, now)[0].items).toHaveLength(0);
    expect(waitingGroups(s, d, capable, now)[0].applying).toHaveLength(1);
    expect(waitingCount(s, d, capable, now)).toBe(0);
    expect(waitingGroups(s, d, daemon, now)[0].items).toHaveLength(1);
  });
  test('proposal mode works before the sessions and capability polls arrive', () => {
    const { d } = pending();
    d.proposals[0].mode = 'apply';
    for (const observedDaemon of [undefined, daemon, capable]) {
      expect(waitingCount(undefined, d, observedDaemon, now)).toBe(0);
      expect(waitingGroups(undefined, d, observedDaemon, now)[0].applying).toHaveLength(1);
    }
  });
  test('proposal mode works when affected workspaces omit upstream', () => {
    const { s, d } = pending();
    d.proposals[0].mode = 'apply';
    for (const e of s.sessions) delete e.status.workspaces.web.upstream;
    expect(waitingCount(s, d, capable, now)).toBe(0);
    expect(waitingGroups(s, d, capable, now)[0].applying[0].affected).toHaveLength(2);
  });
  test('proposal mode wins over an older workspace mode in either direction', () => {
    const { s, d } = pending();
    d.proposals[0].mode = 'confirm';
    expect(waitingGroups(s, d, capable, now)[0].items[0].mode).toBe('confirm');
    for (const e of s.sessions) e.status.workspaces.web.upstream!.deps!.mode = 'confirm';
    d.proposals[0].mode = 'apply';
    expect(waitingCount(s, d, capable, now)).toBe(0);
    expect(waitingGroups(s, d, capable, now)[0].applying[0].mode).toBe('apply');
  });
  test('apply proposals stay quiet after the last workspace moves and before settlement', () => {
    const { s, d } = pending();
    d.proposals[0].mode = 'apply';
    for (const e of s.sessions) {
      e.status.workspaces.web.pending = [];
      e.status.manifest.repos.web.base.deps = d.proposals[0].to;
      delete e.status.workspaces.web.upstream;
    }
    const g = waitingGroups(s, d, capable, now)[0];
    expect(g.items).toHaveLength(0);
    expect(g.applying[0].progress).toBe('2/2 moved');
    expect(waitingCount(s, d, capable, now)).toBe(0);
  });
  test('older rows still fall back to workspace mode, then conservative confirm', () => {
    const { s, d } = pending();
    expect(waitingCount(s, d, capable, now)).toBe(0);
    s.sessions[0].status.workspaces.web.upstream!.deps!.mode = 'confirm';
    expect(waitingGroups(s, d, capable, now)[0].items[0].mode).toBe('confirm');
    for (const e of s.sessions) delete e.status.workspaces.web.upstream;
    expect(waitingGroups(s, d, capable, now)[0].items[0].mode).toBe('confirm');
    expect(waitingCount(undefined, d, capable, now)).toBe(1);
  });
  test.each(['unhealthy', 'workspace scene', 'session scene'])(
    'all affected workspaces without upstream retain their %s reason',
    (condition) => {
      const { s, d } = pending();
      d.proposals[0].mode = 'apply';
      for (const e of s.sessions) {
        const w = e.status.workspaces.web;
        delete w.upstream;
        if (condition === 'unhealthy') w.health = 'Missing';
        if (condition === 'workspace scene') w.scene = {};
        if (condition === 'session scene') e.status.scene = {};
      }
      const g = waitingGroups(s, d, capable, now)[0];
      expect(g.applying).toHaveLength(0);
      expect(g.items).toHaveLength(1);
      expect(g.items[0].mode).toBe('apply');
      expect(g.items[0].reason).toBe(
        condition === 'unhealthy'
          ? 'needs the human: workspace unhealthy'
          : 'needs the human: scene'
      );
      expect(waitingCount(s, d, capable, now)).toBe(1);
    }
  );
  test('stuck threshold is strictly more than 24 hours', () => {
    const { s, d } = pending();
    for (const e of s.sessions)
      e.status.workspaces.web.upstream!.auto!.since = new Date(now - STUCK_AFTER).toISOString();
    expect(waitingCount(s, d, capable, now)).toBe(0);
    expect(waitingCount(s, d, capable, now + 1)).toBe(1);
  });
  test('confirm-mode drift is named and is not a silent approve prompt', () => {
    const { s, d } = pending();
    d.proposals[0].mode = 'confirm';
    for (const e of s.sessions) e.status.workspaces.web.upstream!.deps!.mode = 'confirm';
    s.sessions[0].status.workspaces.web.upstream!.deps!.state = 'drift';
    const item = waitingGroups(s, d, capable, now)[0].items[0];
    expect(item.mode).toBe('confirm');
    expect(item.reason).toBe('dependency drift');
  });
  test('confirm-mode stays approvable when any affected session is waiting_human', () => {
    const { s, d } = pending();
    d.proposals[0].mode = 'confirm';
    for (const e of s.sessions) {
      e.status.workspaces.web.upstream!.deps!.mode = 'confirm';
      e.status.workspaces.web.upstream!.deps!.state = 'waiting_human';
    }
    s.sessions[0].status.workspaces.web.upstream!.deps!.state = 'drift';
    const item = waitingGroups(s, d, capable, now)[0].items[0];
    expect(item.mode).toBe('confirm');
    expect(item.reason).toBeUndefined();
  });
  test.each(['install_failed', 'own_change', 'drift', 'waiting_human'])(
    '%s needs attention immediately',
    (state) => {
      const { s, d } = pending();
      s.sessions[0].status.workspaces.web.upstream!.deps!.state = state;
      expect(waitingGroups(s, d, capable, now)[0].items[0].number).toBe(75);
    }
  );
  test('unhealthy, scene, not following and diverged cannot hide in applying', () => {
    for (const condition of ['unhealthy', 'scene', 'following', 'diverged']) {
      const { s, d } = pending();
      const w = s.sessions[0].status.workspaces.web;
      if (condition === 'unhealthy') w.health = 'Missing';
      if (condition === 'scene') w.scene = {};
      if (condition === 'following') w.upstream!.following = false;
      if (condition === 'diverged') w.upstream!.diverged = true;
      expect(waitingCount(s, d, capable, now)).toBe(1);
    }
  });
  test('a session held by its forks is progress, not a reason to act', () => {
    const { s, d } = pending();
    const e = s.sessions[0];
    e.status.workspaces.web.upstream!.following = false;
    e.status.forks = ['s-kkkkkkkk'];
    // A repo that never follows main waits for the human, forks or not.
    expect(waitingCount(s, d, capable, now)).toBe(1);
    e.status.workspaces.web.upstream!.held_by_forks = true;
    expect(waitingCount(s, d, capable, now)).toBe(0);
    const g = waitingGroups(s, d, capable, now)[0];
    expect(g.items).toHaveLength(0);
    expect(g.applying[0].progress).toContain(', 1 held by forks');
    e.status.workspaces.web.upstream!.diverged = true;
    expect(waitingGroups(s, d, capable, now)[0].items[0].reason).toBe('needs the human: diverged');
  });
  test('a session that nobody uses is progress, however long it has waited', () => {
    const { s, d } = pending();
    Object.assign(s.sessions[0].status.workspaces.web.upstream!.auto!, {
      state: 'waiting',
      reason: 'session_idle',
      since: '2020-01-01T00:00:00Z',
      attempts: 0,
    });
    const g = waitingGroups(s, d, capable, now)[0];
    expect(g.items).toHaveLength(0);
    expect(g.applying[0].progress).toContain(', 1 not in use');
  });
  test('an unhealthy workspace without upstream still needs the human in an apply repo', () => {
    const { s, d } = pending();
    s.sessions[0].status.workspaces.web.health = 'Missing';
    delete s.sessions[0].status.workspaces.web.upstream;
    const item = waitingGroups(s, d, capable, now)[0].items[0];
    expect(item.mode).toBe('apply');
    expect(item.reason).toBe('needs the human: workspace unhealthy');
  });
  test('auto conflicts point to the session agent and do not create a deps approval', () => {
    const { s, d } = pending();
    const e = s.sessions[0];
    e.status.workspaces.web.upstream!.auto!.reason = 'conflicts';
    const items = waitingGroups(s, d, capable, now)[0].items;
    expect(items).toHaveLength(1);
    expect(items[0].kind).toBe('conflict');
    expect(items[0].command).toBe(
      `cd ~ && git-strata sync --session ${e.status.manifest.id} --repo web`
    );
  });
  test('a session held by its forks gets a command only for a move of its own', () => {
    const { s, d } = pending();
    const e = s.sessions[0];
    const u = e.status.workspaces.web.upstream!;
    Object.assign(u, { following: false, held_by_forks: true });
    u.auto!.reason = 'conflicts';
    const command = () => waitingGroups(s, d, capable, now)[0].items[0].command;
    expect(command()).toBeUndefined();
    u.fix = `cd ~ && git-strata sync --session ${e.status.manifest.id} --repo web`;
    expect(command()).toBe(u.fix);
  });
  test('a shared file is an advisory, even before an idle preview or with a capped list', () => {
    const { s, d } = pending();
    const entry = s.sessions[0];
    const u = entry.status.workspaces.web.upstream!;
    const cards = () => waitingGroups(s, d, capable, now)[0].items;
    expect(cards()).toHaveLength(0); // older daemon
    expect(mainEditWarning(u)).toBeUndefined();
    u.shared_paths = ['src/a'];
    expect(cards()[0]).toMatchObject({
      kind: 'edits',
      title: 'Main changed 1 file you also changed',
    });
    u.shared_count = 23;
    u.overlap_count = 0;
    const item = cards()[0];
    expect(item.title).toBe('Main changed 23 files you also changed');
    expect(item.summary).toBeUndefined();
    expect(item.command).toBeUndefined();
    expect(item.affected?.[0].id).toBe(entry.status.manifest.id);
    expect(waitingCount(s, d, capable, now)).toBe(0);
    expect(waitingItems(s, d, daemon, now).some((i) => i.kind === 'edits')).toBe(false);
    u.following = false;
    expect(mainEditWarning(u)).toBeUndefined();
  });
  test('the confirmed subset names the overlapping path and does not duplicate a blocked card', () => {
    const { s, d } = pending();
    const e = s.sessions[0];
    e.status.manifest.agent = 'grok-bot';
    const u = e.status.workspaces.web.upstream!;
    const path = 'src/utils/staffPermissions.test.ts';
    u.shared_paths = ['src/utils/staffPermissions.ts', path];
    u.overlap_paths = [path];
    const cards = () => waitingGroups(s, d, capable, now)[0].items;
    expect(cards()).toHaveLength(1);
    expect(cards()[0]).toMatchObject({
      kind: 'edits',
      title: 'Main changed 2 files you also changed',
      agent: 'grok-bot',
      summary: `Overlapping edits in ${path} — plan to merge both versions.`,
    });
    u.overlap_count = 3;
    expect(cards()[0].summary).toContain('(+2 more)');
    u.auto!.reason = 'conflicts';
    expect(cards()).toHaveLength(1);
    expect(cards()[0].kind).toBe('conflict');
    expect(cards()[0].summary).toContain(`Overlapping edits in ${path}`);
    expect(waitingCount(s, d, capable, now)).toBe(0);
  });
  test('one session can need regeneration in admin and separate sync reports in two repos', () => {
    const { s } = pending();
    const { status } = s.sessions[0];
    s.sessions.length = 1;
    const id = 's-b6u45zgg';
    const path = 'src/constants/permissionMap/generated.json';
    const target = 'da636a77'.padEnd(40, '0');
    const kept = { path, target, pattern: path, retained_at: '2026-12-14T16:15:23Z' };
    const repo = status.manifest.repos.web;
    status.upstream = { clean: false, repos: {} };
    status.manifest.id = id;
    status.manifest.agent = 'grok-bot';
    status.manifest.repos = { admin: { ...repo, head: target }, 'staff-api': repo, tool: repo };
    const ws = { ...status.workspaces.web, pending: [] };
    const blocked = (file: string, behind: number, attempts: number, since: string): Workspace => ({
      ...ws,
      upstream: {
        behind,
        auto: {
          source: 'main',
          state: 'deferred',
          reason: 'conflicts',
          since,
          attempts,
          detail: { paths: [file], count: 1 },
        },
      },
    });
    const controller = 'app/Controller/Admin/ConfigController.php';
    const tests = 'src/utils/staffPermissions.test.ts';
    status.workspaces = {
      admin: {
        ...ws,
        conflicts: [path],
        upstream: {
          behind: 0,
          base_head: target,
          main: { head: target, tree: 'a'.repeat(40) },
          retained_generated: [kept],
        },
      },
      'staff-api': blocked(controller, 3, 5, '2026-12-14T15:51:00Z'),
      tool: blocked(tests, 5, 6, '2026-12-14T14:59:00Z'),
    };
    const cards = waitingItems(s, undefined, capable);
    expect(cards).toHaveLength(3);
    const command = `cd ~ && git-strata sync --session ${id} --repo`;
    expect(cards.find((c) => c.repo === 'admin')).toMatchObject({
      title: 'Up to date · regenerate 1 file',
      paths: [path],
      command: `${command} admin --resolved ${path}`,
    });
    for (const [name, file, count] of [
      ['staff-api', controller, 3],
      ['tool', tests, 5],
    ] as const) {
      expect(cards.find((c) => c.repo === name)).toMatchObject({
        title: `Auto-sync blocked · ${count} commits behind`,
        paths: [file],
        command: `${command} ${name}`,
      });
    }
    expect(cards.every((c) => c.agent === 'grok-bot')).toBe(true);
    expect(waitingCount(s, undefined, capable)).toBe(0);
  });
  test('a kept generated file needs acknowledgement even at zero behind', () => {
    const { s, d } = pending();
    const e = s.sessions[0];
    e.status.manifest.agent = 'grok-bot';
    const path = 'src/constants/permissionMap/generated.json';
    const since = '2026-11-02T11:12:00Z';
    const plain = `cd ~ && git-strata sync --session ${e.status.manifest.id} --repo web`;
    const ws = e.status.workspaces.web;
    ws.conflicts = [path];
    ws.upstream = {
      behind: 0,
      conflicts: [path],
      conflicts_regenerable: true,
      conflicts_since: since,
      fix: plain,
      unpublished: false,
    };
    const card = () => waitingGroups(s, d, capable, now)[0].items[0];
    expect(card()).toMatchObject({
      kind: 'conflict',
      title: 'Up to date · generated file needs review',
      paths: [path],
      agent: 'grok-bot',
      since,
      command: `${plain} --resolved ${path}`,
    });
    expect(card().reason).toContain('Regenerate');
    expect(card().attempts).toBeUndefined();
    expect(waitingCount(s, d, capable, now)).toBe(0);
    ws.upstream = { behind: 0, fix: plain };
    expect(card().command).toBe(`${plain} --resolved ${path}`);
    expect(card().reason).toContain('Regenerate');
    const detail = sessionDetail(s, e.status.manifest.id, capable);
    expect(detail?.repos.find((r) => r.repo === 'web')?.upstream?.conflicts).toEqual([path]);
    const bound = `${plain} --resolved ${path} --target ${'a'.repeat(40)} --generation 4`;
    ws.upstream.fix = bound;
    expect(card().command).toBe(bound);
    ws.upstream.fix = plain;
    ws.upstream.unchecked = true;
    expect(card().title).not.toContain('Up to date');
    ws.conflicts = ["a file's name", '-option'];
    expect(card().command).toBe(`${plain} --resolved 'a file'\\''s name' --resolved=-option`);
    // Without status.upstream there is no command. The card still offers Review.
    const old = waitingGroups(s, d, daemon, now).find((g) => g.repo === 'web')!.items;
    expect(old.find((i) => i.kind === 'conflict')).toMatchObject({
      title: '2 kept files need review',
      command: undefined,
    });
  });
  test('retained files use the recorded rule and time even after another move', () => {
    const { s, d } = pending();
    const ws = s.sessions[0].status.workspaces.web;
    const path = 'gen/map.json';
    const at = '2026-11-02T10:12:00Z';
    const retained = { path, pattern: 'gen/**', target: 'a'.repeat(40), retained_at: at };
    ws.conflicts = [path];
    ws.upstream = {
      behind: 0,
      conflicts: [path],
      conflicts_regenerable: false,
      conflicts_since: '2026-11-02T11:12:00Z',
      retained_generated: [retained],
    };
    const card = () => waitingGroups(s, d, capable, now)[0].items[0];
    expect(card().title).toBe('Up to date · regenerate 1 file');
    expect(card().since).toBe(at);
    expect(card().pathNotes?.get(path)).toBe('Matched gen/** · kept at aaaaaaaa');
    expect(card().reason).toContain('against the new base');
    expect(card().command).toContain('--repo web --resolved gen/map.json');
    ws.conflicts.push('other.ts');
    expect(card().reason).toContain('Review the other kept files');
    expect(card().pathNotes?.has('other.ts')).toBe(false);
    ws.retained_generated = [retained];
    delete ws.upstream.retained_generated;
    expect(card().since).toBe(at);
    expect(waitingCount(s, d, capable, now)).toBe(0);
  });
  test('a blocked auto-sync shows the pending age, attempts, owner and blocking paths', () => {
    const { s, d } = pending();
    const e = s.sessions[0];
    e.status.manifest.agent = 'grok-bot';
    const ws = e.status.workspaces.web;
    const u = ws.upstream!;
    const path = 'app/Controller/Admin/ConfigController.php';
    const since = '2026-11-02T11:07:00Z';
    u.auto = {
      source: 'main',
      state: 'deferred',
      reason: 'conflicts',
      since,
      attempts: 5,
      detail: { paths: [path], count: 1 },
    };
    const cards = () => waitingGroups(s, d, capable, now)[0].items;
    expect(cards()[0]).toMatchObject({
      kind: 'conflict',
      title: 'Auto-sync blocked · 3 commits behind',
      paths: [path],
      since,
      attempts: 5,
      agent: 'grok-bot',
      command: `cd ~ && git-strata sync --session ${e.status.manifest.id} --repo web`,
    });
    u.behind = 1;
    expect(cards()[0].title).toBe('Auto-sync blocked · 1 commit behind');
    u.behind = 1000;
    u.capped = true;
    expect(cards()[0].title).toBe('Auto-sync blocked · 1000+ commits behind');
    u.unchecked = true;
    expect(cards()[0].title).toBe('Auto-sync blocked');
    ws.conflicts = ['other.json'];
    expect(cards()).toHaveLength(2);
    expect(cards()[0].paths).toEqual([path]);
    expect(cards()[1].command).toContain('--resolved other.json');
    expect(cards()[1].since).toBeNull();
    expect(waitingCount(s, d, capable, now)).toBe(0);
  });
  test('cached behind and detail upstream require the capability; cold entries are not zero', () => {
    const { s } = pending();
    expect(sessionRows(s)[0].behind).toBeUndefined();
    expect(sessionRows(s, capable)[0].behind).toBe(3);
    const id = s.sessions[0].status.manifest.id;
    expect(sessionDetail(s, id)?.repos.find((r) => r.repo === 'web')?.upstream).toBeUndefined();
    expect(
      sessionDetail(s, id, capable)?.repos.find((r) => r.repo === 'web')?.upstream?.behind
    ).toBe(3);
    for (const e of s.sessions)
      e.status.workspaces.web.upstream = { behind: null, unchecked: true };
    expect(sessionRows(s, capable)[0].behind).toBeUndefined();
  });
});

describe('tray policy parity', () => {
  const capable = { ...daemon, features: ['status.upstream'] };
  function deferred() {
    const s = structuredClone(all);
    for (const [i, entry] of s.sessions.entries()) {
      entry.status.upstream = { clean: true, repos: {} };
      entry.status.workspaces.web.pending = [];
      entry.status.manifest.repos.web.tracked = true;
      entry.status.workspaces.web.upstream = {
        behind: 1,
        auto: {
          state: 'deferred',
          source: 'replay',
          reason: 'open_files',
          since: new Date(Date.now() - (26 + i) * 3600000).toISOString(),
          attempts: 2,
        },
      };
    }
    return s;
  }
  test('tagged warnings name their variant and malformed lists are empty', () => {
    expect(
      daemonView({
        ...daemon,
        warnings: [
          'StorePoisoned',
          { VerifyFailed: { path: 'secret' } },
          { ConfigRelaxPending: { repo: 'web' } },
          { FutureVariant: {} },
        ],
      }).warnings.map((w) => w.kind)
    ).toEqual(['StorePoisoned', 'VerifyFailed', 'ConfigRelaxPending', 'FutureVariant']);
    expect(daemonView({ ...daemon, warnings: {} as unknown as unknown[] }).warnings).toEqual([]);
  });
  test('Deferred aggregates by repo and opens oldest eligible session; ConfigRelax opens Daemon', () => {
    const s = deferred();
    const d = { proposals: [] };
    const items = waitingItems(s, d, capable);
    expect(items).toHaveLength(1);
    expect(items[0]).toMatchObject({ kind: 'deferred', repo: 'web', number: 2 });
    expect(openTarget('waiting:deferred:web', s, d, capable)).toEqual({
      session: s.sessions[1].status.manifest.id,
    });
    expect(openTarget('waiting:relax:web', s, d, capable)).toEqual({
      session: null,
      screen: 'daemon',
    });
    const warnings = [
      { ConfigRelaxPending: { repo: 'web', reason: 'secret' } },
      { ConfigRelaxPending: { repo: 'web' } },
    ];
    expect(waitingItems(undefined, undefined, { ...daemon, warnings })).toEqual([
      {
        key: 'relax:web',
        kind: 'relax',
        repo: 'web',
        number: 0,
        session: null,
        since: null,
        reason: 'Config relax waiting',
      },
    ]);
  });
  test('covered apply sessions are excluded from Deferred count, conflict deferrals never wait', () => {
    const s = deferred();
    const p = {
      ...deps.proposals[0],
      id: 99,
      repo: 'web',
      mode: 'apply' as const,
      state: { kind: 'Pending' },
    };
    s.sessions[0].status.workspaces.web.pending = [p];
    const items = waitingItems(s, { proposals: [p] }, capable);
    expect(items.map((i) => [i.kind, i.number])).toEqual([
      ['deps', 99],
      ['deferred', 1],
    ]);
    for (const e of s.sessions) e.status.workspaces.web.upstream!.auto!.reason = 'conflicts';
    expect(waitingCount(s, { proposals: [p] }, capable)).toBe(0);
    expect(waitingItems(s, { proposals: [p] }, capable).every((i) => i.kind === 'conflict')).toBe(
      true
    );
  });
  test('unknown enrichment suppresses upstream items while direct proposals and workspace conflicts survive', async () => {
    const { unavailableUpstream } = await import('./view');
    const s = deferred();
    for (const e of s.sessions) delete e.status.upstream;
    expect(unavailableUpstream(s, capable)).toHaveLength(2);
    expect(waitingItems(s, { proposals: [] }, capable)).toHaveLength(0);
    const p = { ...deps.proposals[0], state: { kind: 'Pending' }, mode: 'confirm' as const };
    s.sessions[0].status.workspaces.web.conflicts = ['secret'];
    expect(waitingItems(s, { proposals: [p] }, capable).map((i) => i.kind)).toEqual([
      'deps',
      'conflict',
    ]);
    s.sessions[0].status.upstream = { clean: false, repos: {} };
    expect(unavailableUpstream(s, capable)).toEqual([s.sessions[1].status.manifest.id]);
  });
});

// The owner-facing copy for these ("config.toml not applied: <reason>", "Restart the daemon to
// apply: <fields>", design §2.1 #6) lives in the shared classifier (statusBar.ts) and its tests.
test('reload warnings: one plain line each, never red, the raw entry kept, malformed ones too', () => {
  const warnings = [
    { ConfigReloadFailed: { reason: 'invalid_config', detail: {}, hash: 'abc' } },
    { ConfigRestartRequired: { fields: ['paths.root'] } },
    { ConfigReloadFailed: null },
    { ConfigRestartRequired: { fields: 'unknown' } },
  ];
  const v = daemonView({ ...daemon, warnings }, 0);
  expect(v.warnings.map((w) => w.kind)).toEqual([
    'ConfigReloadFailed',
    'ConfigRestartRequired',
    'ConfigReloadFailed',
    'ConfigRestartRequired',
  ]);
  expect(v.warnings.map((w) => w.raw)).toEqual(warnings);
  for (const w of v.warnings) {
    expect(w.text.length).toBeGreaterThan(0);
    expect(w.text).not.toMatch(/[{}\n]/);
    expect(w.sev).not.toBe('red');
  }
});
