/**
 * Strings for the daemon status modal and the Daemon screen (gui.md §5.2: sentence case). The
 * status bar's own strings, its daemon trigger included, are in statusBarCopy.ts.
 */
const plural = (n: number, one: string, many: string) => (n === 1 ? one : many);
/** "1,790 trash entries". */
const counted = (n: number, one: string, many: string) =>
  `${n.toLocaleString('en-US')} ${plural(n, one, many)}`;
/** "a", "a and b", "a, b and c". */
const and = (items: readonly string[]) =>
  items.length < 2
    ? items.join('')
    : `${items.slice(0, -1).join(', ')} and ${items[items.length - 1]}`;
/** "12 GB to 33 GB", "33 GB" when both read the same, "up to 33 GB" without a lower bound. */
function range(min: string | null, max: string): string {
  if (min === null) return `up to ${max}`;
  return min === max ? max : `${min} to ${max}`;
}

/** What the daemon is doing when it holds a lock or a session queue itself. */
const DAEMON_WORK_LABEL: ReadonlyMap<string, string> = new Map([
  ['catch_up', 'auto-rebase'],
  ['old_tree', 'cleaning an old tree'],
  ['periodic_fetch', 'fetching'],
  ['reconcile', 'reconcile'],
  ['snapshot_sweep', 'releasing snapshots'],
]);

/** Ids of publishes and repos of pushes whose outcome nobody knows; '' for one without a name. */
export interface UnknownWork {
  publishes: string[];
  pushes: string[];
}

/** Why the app does not offer a garbage collection now (gc.ts `gcBlocked`). */
export type GcBlocked =
  | { kind: 'running' }
  /** The daemon does not say whether an outcome is unknown. */
  | { kind: 'unsure' }
  | ({ kind: 'unknown' } & UnknownWork)
  /** A publish or push runs, so its outcome is still to come. */
  | { kind: 'publishing' };

/** "publishes 12 and 15 and a push to web". */
function unknownWork({ publishes, pushes }: UnknownWork): string {
  const ids = publishes.filter(Boolean);
  const repos = pushes.filter(Boolean);
  const publish =
    ids.length > 0 ? `${plural(ids.length, 'publish', 'publishes')} ${and(ids)}` : 'a publish';
  const push =
    repos.length > 0 ? `${plural(repos.length, 'a push', 'pushes')} to ${and(repos)}` : 'a push';
  return and([publishes.length > 0 ? publish : '', pushes.length > 0 ? push : ''].filter(Boolean));
}

export const daemonCopy = {
  modal: {
    title: 'Daemon',
    /** The title tag by the status bar trigger's state: neutral until the bar says down. */
    state: { up: 'Running', pending: 'Checking', down: 'Unreachable' },
    updated: (ago: string) => `Updated ${ago}`,
  },
  /** Every status-bar chip, the ones past the bar's "+N" included. */
  now: {
    heading: 'Now',
  },
  /** The window the status bar's disk-free item opens. */
  storagePanel: {
    title: 'Storage',
    volume: 'Volume',
    projects: 'Projects',
    /** A daemon without feature `du.checkouts`. */
    fallbackNote:
      'This daemon does not report project-folder sizes. Each row is what git-strata holds for that project (bases and dependencies), not the size of its folder.',
    /** A project the daemon has not measured yet. */
    measuringNow: 'Measuring…',
    noProjects: 'No project folder sizes reported yet.',
    projectsNote: 'Each row is what the project folder holds on its own, at least.',
    byProject: 'Bases and dependencies by project',
    data: 'git-strata data',
    overlap:
      'Project sizes and git-strata sizes can share disk blocks, so adding them overstates what is used.',
    waiting: 'Storage sizes are not available yet.',
    unreachable: 'The daemon is not reachable, so there are no storage sizes to show.',
  },
  /** Move / Set up / Install CLI, shown only when one applies to this installation. */
  setup: {
    heading: 'Setup',
  },
  warnings: {
    heading: 'Warnings',
    none: 'No warnings.',
    /** The disclosure holding a warning's raw entry. */
    details: 'Details',
  },
  activity: {
    heading: 'Activity',
    work: 'Work in progress',
    kinds: {
      move: 'Moving session',
      deps_rollout: 'Rolling out dependencies',
      base_build: 'Building base',
      session_create: 'Creating session',
      deps_install: 'Installing dependencies',
      old_tree_check: 'Checking an old tree',
      publish: 'Publishing',
      push: 'Pushing',
    },
    holds: 'Repo locks',
    queues: 'Session queues',
    columns: {
      repo: 'Repo',
      heldBy: 'Held by',
      session: 'Session',
      waiting: 'Waiting',
      elapsed: 'For',
    },
    /** A holder: the daemon's own work by name, a request by its method. */
    holder: (method: string, background: boolean) => {
      if (!background) return method;
      const what = DAEMON_WORK_LABEL.get(method);
      return what ? `Daemon work: ${what}` : 'Daemon work';
    },
    none: '—',
    background:
      'Daemon work (auto-rebase onto new main, old-tree cleanup, fetching) is normal, not an error. Write requests to the same repo or session wait for it; one that waits 30 s before it has written anything gets Busy and can be retried.',
    waiting: (list: string) => `Requests waiting: ${list}`,
    waitingRepo: (repo: string, n: number) => `${repo} ${n}`,
  },
  storage: {
    heading: 'Storage',
    headline: (b: string) => `git-strata alone holds at least ${b}`,
    headlineTip: 'Can be much more: blocks a base shares with its sessions are not counted.',
    headlineUnavailable: 'How much git-strata holds alone: unavailable',
    unavailableTip: "Some files didn't report a private size, so no lower bound can be given.",
    unavailable: 'unavailable',
    unmeasured: 'not measured',
    measuring: '(measuring)',
    asOf: (when: string) => `as of ${when}`,
    groupsHeading: 'Held alone, by group (at least)',
    groups: {
      sessions: 'Sessions',
      bases: 'Bases',
      deps: 'Dependencies',
      store: 'Store, without trash',
      trash: 'Trash',
    },
    /** Followed by the gc command and `trashHuman`. */
    trashEligible: (n: number, age: string) =>
      `${n.toLocaleString('en-US')} trash ${plural(n, 'entry', 'entries')} older than ${age} can be emptied by`,
    trashHuman: '(a human command).',
    trashYoung: (n: number, age: string) =>
      `${n.toLocaleString('en-US')} trash ${plural(n, 'entry is', 'entries are')} younger than ${age}, so gc leaves ${plural(n, 'it', 'them')} for now.`,
    /** Followed by the du command that measures them. */
    trashUnmeasured: (n: number) =>
      `${n.toLocaleString('en-US')} trash ${plural(n, 'entry has', 'entries have')} not been measured, so the sizes leave ${plural(n, 'it', 'them')} out. To measure all trash, run`,
    /** du reported no trash entry. Not "empty": an unreadable trash directory also reports 0. */
    trashEmpty: 'No trash entries reported.',
    /** No du reply with trash counts yet (still waiting, or it failed). */
    trashUnavailable: 'Trash measurements are not available yet.',
    details: 'Details',
    allocated: 'Allocated, counted once per file; overcounts clones',
    logical: 'Logical size of all files; counts every clone in full',
  },
  /** Garbage collection from the app (gui.md §5.5). Writes also require `gc.guarded`. */
  gc: {
    eligible: (n: number, age: string) =>
      `${counted(n, 'trash entry', 'trash entries')} older than ${age} can be deleted.`,
    /** By age alone, until the dry run has said how many of them gc would take. */
    old: (n: number, age: string) =>
      `${counted(n, 'trash entry is', 'trash entries are')} older than ${age}. Garbage collection deletes ${plural(n, 'it if nothing points to it', 'the ones that nothing points to')}.`,
    /** Estimated from du: `min` is null when it has no lower bound. `kept`: some old ones stay. */
    size: (min: string | null, max: string, asOf: string, kept: boolean) =>
      `Estimated size${kept ? ' with the older entries that stay' : ''}: ${range(min, max)}, as of ${asOf}.`,
    refused: (n: number) =>
      `${counted(n, 'older entry stays', 'older entries stay')}, because something still points to ${plural(n, 'it', 'them')}.`,
    paths: 'Paths',
    /** In place of the counts right after a run. */
    counting: 'Counting the trash again…',
    /** `size`: at most how much that is, when du has measured all of it. */
    deleting: (n: number, size: string | null) =>
      `Deleting in the background: ${counted(n, 'entry', 'entries')} to go${size === null ? '' : `, up to ${size}`}.`,
    /** `items`: files, directories and links. */
    deleted: (entries: number, items: number) =>
      `Deleted since the daemon started: ${counted(entries, 'entry', 'entries')} (${counted(items, 'file or directory', 'files and directories')}).`,
    stuck: (n: number) => `${counted(n, 'entry', 'entries')} could not be deleted.`,
    /** The daemon's own words follow. */
    lastError: (message: string) => `Last error: ${message}`,
    run: 'Run garbage collection',
    upgrade: 'Update the daemon to prevent garbage collection from overlapping a publish or push.',
    running: 'Garbage collection is running. You can close this window; the daemon carries on.',
    blocked: (why: GcBlocked) => {
      switch (why.kind) {
        case 'running':
          return 'Garbage collection is running.';
        case 'unsure':
          return 'Off, because the daemon does not say whether the result of a publish or push is unknown.';
        case 'unknown':
          return `Off while the result of ${unknownWork(why)} is unknown, so that nothing is removed that could show how it ended. The daemon status lists it under Warnings.`;
        case 'publishing':
          return 'Off while a publish or push is running, because its result has to be known first.';
      }
    },
    dialog: {
      leftovers: 'Moves leftover directories of removed sessions to the trash.',
      repos:
        'For each repo, removes base generations and dependency sets older than 14 days that no session uses (moved to trash first).',
      trash: (age: string) =>
        `Then empties trash entries older than ${age} that nothing points to. The daemon deletes them in the background.`,
      automatic:
        'The daemon already removes old base generations and dependency sets on its own at startup and every hour. Trash is only emptied when you run this.',
      command: 'The terminal command skips the publish and push check.',
      cancel: 'Cancel',
    },
    result: {
      at: (time: string) => `Last run, ${time}`,
      /** One that was refused before it began. */
      tried: (time: string) => `Last try, ${time}`,
      queued: (n: number) =>
        `${counted(n, 'trash entry is', 'trash entries are')} queued. The daemon deletes ${plural(n, 'it', 'them')} in the background.`,
      nothing: 'Nothing in the trash can be deleted yet.',
      /** One repo's line: what was moved and what could not be. */
      repo: (repo: string, bases: number, deps: number, stuck: number) => {
        const moved = and(
          [
            bases > 0 ? counted(bases, 'base generation', 'base generations') : '',
            deps > 0 ? counted(deps, 'dependency set', 'dependency sets') : '',
          ].filter(Boolean)
        );
        const news = [
          moved && `${moved} moved to the trash`,
          stuck > 0 && `${counted(stuck, 'directory', 'directories')} could not be moved`,
        ].filter(Boolean);
        return `${repo}: ${news.join('; ')}`;
      },
      skipped: (repo: string, why: string) => `${repo}: skipped (${why})`,
      orphans: (n: number) =>
        `${counted(n, 'leftover session directory', 'leftover session directories')} moved to the trash`,
      lost: 'The daemon went away before it answered, so the result is unknown. Check the numbers here before you run it again.',
      /** The past tense in these: the text stays when the reason is long gone. */
      busy: 'Garbage collection did not run, because another one was running.',
      unknown: (work: UnknownWork) =>
        `Garbage collection did not run, because the result of ${unknownWork(work)} was unknown.`,
      publishing: 'Garbage collection did not run, because a publish or push was running.',
      down: 'Garbage collection did not run, because the daemon could not be reached.',
      /** The words of whoever refused it follow. */
      refused: (why: string) => `Garbage collection did not run: ${why}`,
      /** Not "did not run": it can fail after some repos are done. The daemon's own words follow. */
      failed: (why: string) => `Garbage collection failed: ${why}`,
    },
  },
  volume: {
    text: (volume: string, free: string, size: string) => `${volume}: ${free} free of ${size}`,
    unavailable: (volume: string) => `${volume}: —`,
    /** Feature `daemon_status.volume_name`: which disk was measured and for what. */
    where: (mount: string, path: string | undefined) =>
      path
        ? `Mounted at ${mount}; holds the git-strata data root ${path} (store, sessions, dependency trees).`
        : `Mounted at ${mount}.`,
    /** A path but no mount (the name read failed). */
    root: (path: string) =>
      `The volume holding the git-strata data root ${path} (store, sessions, dependency trees).`,
    /** An unnamed volume (a 0.2.3 daemon): still the data root's volume. */
    unnamed: 'The volume holding the git-strata data root (store, sessions, dependency trees).',
    note: "APFS free space is shared across the volume's space pool and excludes purgeable space, so it can differ from Finder. Size minus free is not git-strata usage.",
  },
  scan: {
    heading: 'Size scan',
    running: (done: string | null, queued: string, active: string | null) => {
      const counts = [
        done === null ? null : `${done} done`,
        active === null ? null : `${active} in progress`,
        `${queued} queued`,
      ].filter((p) => p !== null);
      return `Measuring storage · ${counts.join(active === null ? ', ' : ' · ')}`;
    },
    paused: (done: string | null, queued: string) =>
      `Measuring storage · paused while the daemon finishes other work · ${[
        done === null ? null : `${done} done`,
        `${queued} queued`,
      ]
        .filter((p) => p !== null)
        .join(', ')}`,
    idle: (ended: string | null) => (ended ? `Idle, last full pass ${ended}` : 'Idle'),
    failed: 'Recent measuring errors',
    unresolvedCount: (n: number) => `Couldn't measure ${n} ${n === 1 ? 'item' : 'items'}`,
    failedNote:
      'Attempt history of the size scan: an error stays listed after a later attempt succeeds.',
    times: (n: number) => `(${n} times)`,
  },
  busy: {
    heading: 'Busy replies',
    total: (n: number) => `Total since daemon start: ${n.toLocaleString('en-US')}`,
    truncated: '50+ requests got Busy in the last 10 minutes; only the latest 50 are listed.',
    recent: 'Recent replies (last 10 minutes)',
    unknownScope: 'Scope not reported',
  },
  savings: {
    heading: 'Compared with git worktree',
    intro:
      'Each session clones its repos and dependencies copy-on-write. A plain git worktree writes a full copy of the same files, node_modules and target included.',
    upTo: 'Up to',
    live: (n: number) => `not written to disk by ${n} live ${plural(n, 'session', 'sessions')}`,
    asOf: (when: string) => `As of ${when}`,
    measuringMark: '(measuring)',
    heldAlone: (held: string, logical: string) =>
      `${held} held only by the sessions (at least), for ${logical} of files`,
    files: (n: string) => `${n} files a worktree would have written`,
    /** In place of a bound when the figures behind it are inexact (du `exact: false`). */
    liveUnavailable: (n: number) =>
      `Savings of ${n} live ${plural(n, 'session', 'sessions')}: unavailable`,
    heldAloneUnavailable: (logical: string) =>
      `Held only by the sessions: unavailable, for ${logical} of files`,
    cumulativeUnavailable: (n: number, since: string) =>
      `Saved across ${n} ${plural(n, 'session', 'sessions')} recorded since ${since}: unavailable`,
    cumulativeAccuracyUnavailable:
      "Cumulative savings are unavailable because this daemon doesn't report their measurement accuracy.",
    inexact:
      "Some files didn't report an APFS private size, so their allocated size was counted instead. Held alone is then no lower bound and saved no upper bound, so those figures show as unavailable.",
    inexactRow:
      "A file in this session didn't report an APFS private size, so no bound can be given.",
    cumulativeNote: (removed: number, unsized: number) =>
      [
        removed > 0 ? `${removed} since removed` : null,
        unsized > 0 ? `${unsized} removed before they were measured` : null,
      ]
        .filter(Boolean)
        .join(', '),
    measuring: 'Still measuring some sessions, so these figures can grow.',
    unavailable:
      "This daemon doesn't report space savings. Update git-strata and restart the daemon to see them.",
    accuracy:
      'Held alone counts only the blocks a session holds by itself (APFS private size), so it is a lower bound: blocks shared with the base are not counted. Saved is full size minus that, so it is an upper bound.',
    timeHeading: 'Time to a ready workspace',
    measured: 'Measured',
    estimated: 'git worktree (estimate)',
    measuredValue: (avg: string, n: number) =>
      `${avg} on average for git-strata new, over ${n} ${plural(n, 'session', 'sessions')}`,
    estimatedValue: (est: string) => `at least ${est} to write the same files`,
    speedup: (x: string) => `About ${x} faster`,
    speedupNote: '(estimate)',
    liveEstimate: (est: string) =>
      `Writing the live sessions' files as full checkouts would take at least ${est}.`,
    formula:
      'Estimate = logical size ÷ 2 GB/s (2 × 10⁹ bytes a second, a fast SSD). It leaves out per-file overhead and installing dependencies, so a real git worktree takes longer.',
    timingOld:
      "This daemon doesn't record how long creating a session takes. A newer git-strata daemon times every session it creates.",
    timingNone: 'No session has been created since the daemon started timing them.',
    columns: {
      session: 'Session',
      logical: 'Full size',
      heldAlone: 'Held alone (at least)',
      saved: 'Saved (up to)',
      created: 'Created in',
      estimate: 'Worktree (est.)',
    },
    /** "Created in" cell for a session with no recorded time. */
    notTimed: '—',
    notTimedTip:
      'Created before the daemon recorded creation time. Only sessions created by a newer daemon are timed.',
    notTimedTipOld: "This daemon doesn't record creation time.",
    notTimedNote: (n: number) =>
      `— marks ${n} ${plural(n, 'session', 'sessions')} created before the daemon recorded creation time. Only sessions created by a newer daemon are timed.`,
  },
  status: {
    heading: 'Status',
    groupProcess: 'Process',
    groupCounts: 'Counts',
    state: 'State',
    version: 'Version',
    pid: 'Process ID',
    uptime: 'Uptime',
    started: 'Started',
    sessions: 'Sessions',
    leftovers: 'Leftover directories',
    leftoversTip:
      'Directories that belong to no session: base staging a failed base build left behind, or the directory of a removed session.',
    fds: 'File descriptors',
    fdsValue: (open: string, limit: string | null) =>
      limit === null ? `${open} open, limit unknown` : `${open} open of ${limit}`,
    acceptErrors: (n: number) => (n === 0 ? 'no accept errors' : `${n} accept errors`),
    reconcile: 'Reconcile runs',
    holds: 'Holds',
    waiting: 'Requests waiting',
    warnings: 'Warnings',
    socket: 'Socket',
    configGeneration: 'Config generation',
    configHash: 'Config hash',
    configDetails: 'Configuration details',
    copyPid: 'Copy PID',
    copySocket: 'Copy socket path',
    copyHash: 'Copy config hash',
    notReported: 'Not reported by this daemon',
  },
} as const;
