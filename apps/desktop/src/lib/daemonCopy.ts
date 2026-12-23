/**
 * Strings for the daemon status modal and the Daemon screen (gui.md §5.2: sentence case). The
 * status bar's own strings, its daemon trigger included, are in statusBarCopy.ts.
 */
const plural = (n: number, one: string, many: string) => (n === 1 ? one : many);

/** What the daemon is doing when it holds a lock or a session queue itself. */
const DAEMON_WORK_LABEL: ReadonlyMap<string, string> = new Map([
  ['catch_up', 'auto-rebase'],
  ['old_tree', 'cleaning an old tree'],
  ['periodic_fetch', 'fetching'],
  ['reconcile', 'reconcile'],
  ['snapshot_sweep', 'releasing snapshots'],
]);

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
