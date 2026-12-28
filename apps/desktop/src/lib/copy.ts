/** Every user-visible string (gui.md §5.2: English only, sentence case, say what to do). */
/**
 * The text the daemon's prompt names for an approval (strata-confirm reason.rs:
 * "approve dependency proposal {}"); copy.test.ts checks the core still says this.
 */
export const promptText = (id: number) => `approve dependency proposal ${id}`;

const reposNeedingAgent = (n: number) => `${n} ${n === 1 ? 'repo needs' : 'repos need'} an agent`;

export const copy = {
  app: 'GIT STRATA',
  tray: {
    deferred: (n: number) =>
      `Newer changes not applied for over a day (${n} ${n === 1 ? 'session' : 'sessions'})`,
    deferredReason: 'Newer changes have not been applied for over a day',
    relax: 'Config relax waiting',
    openOldest: 'Open oldest session',
    openDaemon: 'Open Daemon',
    upstreamUnavailable: 'Upstream detail is unavailable for these sessions:',
    upstreamCause:
      'The daemon did not return upstream detail. Its reply does not include the cause.',
    conflicts: reposNeedingAgent,
  },
  nav: {
    sessions: 'Sessions',
    daemon: 'Daemon',
    waiting: (n: number) => (n === 1 ? '1 waiting for you' : `${n} waiting for you`),
  },
  waiting: {
    title: 'Waiting for you',
    show: (label: string) => `Show details for ${label}`,
    sharedTitle: 'Shared edits',
    sharedRepos: (n: number) => `${n} ${n === 1 ? 'repo' : 'repos'} with shared edits`,
    shared: (n: number) => `Main changed ${n} ${n === 1 ? 'file' : 'files'} you also changed`,
    overlap: (path: string, more: number) =>
      `Overlapping edits in ${path}${more > 0 ? ` (+${more} more)` : ''} — plan to merge both versions.`,
    deps: (id: number, repo: string) => `Deps proposal ${id} in ${repo}`,
    conflict: (n: number, repo: string) =>
      n === 1 ? `1 conflict in ${repo}` : `${n} conflicts in ${repo}`,
    blocked: (behind?: number, capped?: boolean) =>
      behind
        ? `Auto-sync blocked · ${behind}${capped ? '+' : ''} ${behind === 1 && !capped ? 'commit' : 'commits'} behind`
        : 'Auto-sync blocked',
    kept: (n: number, current: boolean, generated: boolean) => {
      const file = generated ? 'generated file' : 'kept file';
      const title = n === 1 ? `${file} needs review` : `${n} ${file}s need review`;
      return current ? `Up to date · ${title}` : title[0].toUpperCase() + title.slice(1);
    },
    merge: 'Run sync for the conflict report, then merge the changes in the session workspace.',
    retained: (n: number, current: boolean) =>
      `${current ? 'Up to date · regenerate' : 'Regenerate'} ${n} ${n === 1 ? 'file' : 'files'}`,
    keptBy: (pattern: string, target: string) => `Matched ${pattern} · kept at ${target}`,
    regenerate:
      'Regenerate against the new base with all inputs present. Verify the output before acknowledging.',
    mixed:
      'Regenerate the files with a matching pattern against the new base and verify the output. Review the other kept files before acknowledging.',
    checkKept: 'Review the kept files. Regenerate any generated files before acknowledging them.',
    reviewKept: 'Review the kept files in the session workspace.',
    owner: (agent?: string | null) => (agent ? `Agent · ${agent}` : 'Session agent'),
    attempts: (n: number) => `${n} ${n === 1 ? 'attempt' : 'attempts'}`,
    waiting: (elapsed: string) => `Waiting ${elapsed}`,
    morePaths: (n: number) => `+${n} more`,
    fromMain: 'From the main branch',
    approve: (id: number) => `Review in a terminal: \`git-strata deps approve ${id}\``,
    resolve: 'Resolve it in the session workspace.',
    open: (session: string) => `Open ${session}`,
    stale: 'Could not refresh. These may be out of date.',
    review: 'Review',
    reviewLabel: (what: string) => `Review ${what}`,
  },
  /** The review modal (gui-approve design §4, decisions D1–D6). Sentence case, no "we". */
  review: {
    depsTitle: (id: number, repo: string) => `Deps proposal ${id} in ${repo}`,
    conflictTitle: (repo: string) => `Conflicts in ${repo}`,
    fromMain: 'From the main branch',
    fromSession: (s: string) => `From session ${s}`,
    pending: 'Pending',
    proposed: 'proposed',
    mainAt: 'Main at',
    deps: 'Dependencies',
    copyMain: 'Copy main commit ID',
    copyFrom: 'Copy previous deps set',
    copyTo: 'Copy proposed deps set',
    inputsChanged: 'install inputs changed',
    inputsSame: 'install inputs unchanged (toolchain or deps config changed)',
    loading: 'Reading the latest state from the daemon…',
    readFailed: 'Could not read the latest state, so Approve is off.',
    scopeHeading: 'What Approve covers',
    scope: (id: number, repo: string) =>
      `Approve applies proposal ${id} to every session on ${repo} that can move at the moment you confirm, as the daemon sees it then. This view does not list those sessions yet; the result lists each one that moved or was skipped.`,
    promptHeading: 'What happens when you approve',
    prompt: (id: number) =>
      `macOS asks for Touch ID or your password. The prompt names “${promptText(id)}”.`,
    promptCheck: "If the number is different, or you didn't click Approve, cancel it.",
    terminal: 'Or approve it in a terminal:',
    command: (id: number) => `git-strata deps approve ${id}`,
    close: 'Close',
    approve: 'Approve',
    reviewAgain: 'Review again',
    reviewOther: (id: number) => `Review proposal ${id}`,
    openSession: (s: string) => `Open ${s}`,
    confirming: (id: number) => `Look for the macOS prompt for proposal ${id}.`,
    confirmingNote: 'Nothing moves until you pass it. Cancel the prompt to stop.',
    stillWorking: 'Still working: installing dependencies can take minutes.',
    stopWaiting: 'Stop waiting',
    gone: (id: number) => `Proposal ${id} is no longer pending.`,
    goneNote:
      'It was approved or replaced. The daemon only lists open proposals, so this view cannot tell which.',
    otherPending: (id: number, repo: string) => `Proposal ${id} is now waiting in ${repo}.`,
    conflictSession: 'Session',
    conflictRepo: 'Repo',
    conflictNote:
      "These files kept the session's version when it moved to the new base. Fix them in the session's workspace.",
    noConflicts: (repo: string) => `No conflicts left in ${repo}.`,
    conflictPaths: (n: number) => (n === 1 ? '1 conflicted path' : `${n} conflicted paths`),
    result: {
      heading: 'Result',
      unknown: 'Result unknown.',
      unknownRows: (s: string[]) =>
        `Result unknown for ${s.join(', ')}: the move may have happened.`,
      unknownNote:
        'Check the sessions before doing anything else. Close this and open the item again to read the current state.',
      detachedNote:
        'The modal stopped waiting; the daemon may still finish. When it answers, its result replaces this, even if you close and reopen the review.',
      applied: (n: number) =>
        n === 0
          ? 'Approved. No session needed to move.'
          : n === 1
            ? 'Approved. Moved 1 session.'
            : `Approved. Moved ${n} sessions.`,
      oneMoved: (s: string) => `Moved ${s}.`,
      oneStays: (s: string) => `${s} did not move.`,
      left: (k: number, id: number) =>
        k === 1
          ? `1 session has not moved yet, so proposal ${id} stays waiting.`
          : `${k} sessions have not moved yet, so proposal ${id} stays waiting.`,
      closes: (id: number) =>
        `The daemon closes proposal ${id} by itself once no session is left to move.`,
      skipped: (k: number, id: number) =>
        k === 1
          ? `Approved, but 1 session was skipped, so proposal ${id} stays waiting.`
          : `Approved, but ${k} sessions were skipped, so proposal ${id} stays waiting.`,
      failed: (k: number, id: number) =>
        k === 1
          ? `1 session failed to move, so proposal ${id} stays waiting.`
          : `${k} sessions failed to move, so proposal ${id} stays waiting.`,
      state: (id: number, state: string) => `Proposal ${id} is now ${state}.`,
      notApproved: 'Not approved.',
      notConfirmed: {
        cancelled: 'The prompt was cancelled. Nothing moved.',
        failed: 'Authentication failed. Nothing moved.',
        timeout: 'The prompt timed out. Nothing moved.',
        interrupted: 'The prompt was interrupted. Nothing moved.',
      } as Record<string, string>,
      promptOpen:
        "Another git-strata confirmation prompt is already open. If you didn't start it, cancel it.",
      planChanged: 'The sessions to move changed since you looked. Nothing moved.',
      replaced: (id: number, by: number) =>
        `Proposal ${id} was replaced by proposal ${by}. Nothing moved.`,
      alreadyApproved: 'Already approved.',
      notPending: (id: number, state: string) =>
        `Proposal ${id} is no longer pending (${state}). Nothing moved.`,
      headMoved:
        'Main moved after this proposal was made. Nothing moved. An updated proposal will be registered; review that one.',
      lockWait: (holder: string, lock: string) =>
        `Another change (${holder}) was holding ${lock}. Nothing moved. Try again; it asks for confirmation again.`,
      unknownHolder: 'holder unknown',
      shuttingDown: 'The daemon is shutting down. Nothing moved.',
      buildLock:
        'Dependencies are being installed by another task. Nothing moved. Try again later.',
      daemonDown: "The daemon isn't running, so nothing was sent.",
      inFlight: 'An approval is already being sent. Wait for its result.',
      unsupported: (r: string) => `This Mac can't show the confirmation prompt (${r}).`,
      other: (message: string, code: string) => `${message} (${code})`,
      rowMoved: '✓ Moved',
      rowSkipped: '– Skipped',
      rowUnchanged: '· No move needed',
      unchanged: (k: number) =>
        k === 1 ? '1 session needed no move.' : `${k} sessions needed no move.`,
      rowFailed: '✕ Failed',
      rowUnknown: '? Unknown',
      conflicts: (n: number) => (n === 1 ? '1 conflict' : `${n} conflicts`),
      checkStatus: 'Check its status before trying again.',
      cwdHolders: 'Programs have their current folder in this workspace, so it was not moved.',
      filesOpen: 'Programs have dependency files of this workspace open, so it was not moved.',
      filesFix: 'quit those programs, then review the proposal again',
      leftBehind:
        'These programs are still in the folder that the move replaced. Go back into the workspace with cd in each shell, and restart the others.',
      fix: 'Fix:',
      raw: 'What the daemon sent',
      skip: {
        Untracked: 'Does not track this repo',
        AlreadyThere: 'Already on these dependencies',
        BaseAhead: 'Kept in place to preserve base commits outside the dependency target',
        Fork: 'A fork keeps the base it was made on',
        NotReady: 'Not ready yet',
        OwnChange: 'Has its own dependency edits',
        Drift: 'Has its own dependency edits',
      } as Record<string, string>,
      ownProposal: (id: number) => `proposal ${id}`,
    },
    /** The programs that use a workspace (lib/inUse.ts). */
    inUse: {
      /** By the daemon's name for how a program holds a path, in lower case. */
      hold: {
        cwd: 'current folder',
        fd: 'open file',
        map: 'loaded file',
        mapped: 'loaded file',
      } as Record<string, string | undefined>,
      processes: (n: number) => (n === 1 ? '1 process' : `${n} processes`),
      pid: (pid: number | null) => (pid === null ? 'pid unknown' : `pid ${pid}`),
      more: (n: number) => (n === 1 ? 'And 1 more.' : `And ${n} more.`),
    },
    /** The step between "Move anyway…" and the macOS prompt. */
    anyway: {
      open: 'Move anyway…',
      title: (s: string) => `Move ${s} anyway?`,
      what: 'The move puts a new folder in place of this workspace. These programs stay in the old one, so what they do there no longer reaches the session.',
      after:
        'Afterwards, use `cd` to go back into the workspace in each shell, and restart the other programs.',
      files: 'A program that has dependency files open still stops the move.',
      promptHeading: 'What happens when you click Move anyway',
      promptCheck: "If the number is different, or you didn't click Move anyway, cancel it.",
      terminal: 'Or do it in a terminal:',
      command: (id: number, s: string) =>
        `git-strata deps approve ${id} --sessions ${s} --allow-cwd-holders`,
      back: 'Back',
      run: 'Move anyway',
      readFailed: 'Could not read the latest state, so Move anyway is off.',
    },
  },
  palette: {
    placeholder: 'Search sessions and screens',
    open: 'Open command palette',
    empty: 'No match.',
    goTo: (name: string) => `Go to ${name}`,
    theme: (name: string) => `Theme: ${name}`,
    refresh: 'Refresh now',
    withRepo: (repo: string) => `Sessions with ${repo}`,
    byAgent: (agent: string) => `Sessions by ${agent}`,
  },
  daemon: {
    title: 'Daemon',
    running: 'Running',
    down: "Daemon isn't running. Start it to see live sessions.",
    stuck: (secs: number) =>
      `The daemon did not answer within ${secs} seconds. It may have run out of file descriptors or be stuck.`,
    busy: 'The daemon is busy. Retrying.',
    legacy:
      'This daemon predates the API version field, so the app reads it gently: session status is fetched less often.',
    /** A failed poll keeps the last good reply on show for up to 60 s (as the status bar). */
    lastAnswer: (ago: string) => `Showing the daemon's last answer (${ago}).`,
    /** The planned outage while an update or restart replaces the daemon (status bar, modal, screen). */
    restarting: 'Daemon restarting…',
    reconcile: 'Reconcile runs',
    reconcileNone: 'None yet',
    holds: 'Holds',
    holdsNone: 'None',
    waiting: 'Requests waiting per repo',
    noneWaiting: 'Nothing is queued.',
    warnings: 'Warnings',
    noWarnings: 'No warnings.',
    storage: 'Storage',
    socket: 'Socket',
  },
  /** The Start daemon control in the down notice (S0, design §6.1: start only, never stop). */
  start: {
    button: 'Start daemon',
    retry: 'Try again',
    done: 'Daemon started',
    fallback: 'Or run `git-strata daemon start` in a terminal.',
    phase: {
      kickstart: 'Asking launchd to start the daemon…',
      bootstrap: 'Loading the launch agent into launchd…',
      waiting: 'Waiting for the daemon to answer…',
      store: 'Waiting for the daemon to open its store…',
      tcc: 'Waiting for macOS. Approve the removable-volume prompt if one is showing.',
      recovering: 'The daemon is recovering its sessions…',
      ready: 'Daemon started',
    },
    setup: {
      title: 'No launch agent is installed, so the daemon cannot be started from here yet.',
      hint: (plist: string) =>
        `Install \`${plist}\` as the README section "Install and daemon" describes, then start it. Setting it up from here comes later.`,
    },
    foreign: {
      title: 'This app cannot start the daemon here.',
      home: (home: string, login: string) =>
        `The app runs with home directory \`${home}\`, which is not your login home \`${login}\`. It starts only the login user's launch agent, so it did nothing. Start the daemon from your own login session.`,
      homeUnknown: (home: string) =>
        `The app runs with home directory \`${home}\` and could not confirm it is your login home, so it did nothing.`,
      agent: (loaded: string, expected: string) =>
        `The loaded launch agent comes from \`${loaded}\`, not \`${expected}\`, so starting it would start another install's daemon. Nothing was done.`,
      agentHint:
        'If that install is retired, unload it in a terminal with `launchctl bootout gui/$(id -u)/com.gwd.git-stratad`, then try again.',
    },
    errors: {
      plistMissing: (plist: string) => `No launch agent at \`${plist}\`.`,
      launchctl: (step: string, status: number | null) =>
        status === null
          ? `launchctl ${step} did not finish.`
          : `launchctl ${step} failed with exit code ${status}.`,
      launchctlHint:
        'Its output is below. Running `git-strata daemon start` in a terminal shows the same.',
      tcc: 'macOS is still asking whether the daemon may use its removable volume.',
      tccHint:
        'Approve the removable-volume prompt, or allow it in System Settings → Privacy & Security, then try again.',
      store: 'The daemon started but cannot open its store.',
      storeHint: 'Check that the volume is mounted, then try again.',
      timeout: (secs: number) =>
        `launchd took the start, but the daemon did not answer within ${secs} seconds.`,
      timeoutHint:
        'Its log is `~/Library/Application Support/git-strata/daemon.err.log`. Try again once it settles.',
      stillStarting: 'The daemon was still starting when the app stopped waiting for it.',
      inFlight: 'A start is already in progress.',
      notMain: 'Start the daemon from the main window.',
    },
  },
  sessions: {
    title: 'Sessions',
    empty: 'No sessions yet.',
    emptyHint: 'To create a session, replace `REPO` with a configured repo name.',
    emptyCommand: 'git-strata new --repo REPO',
    columns: {
      ticket: 'Ticket',
      id: 'Session',
      state: 'State',
      repos: 'Repos',
      changes: 'Pending',
      conflicts: 'Conflicts',
      health: 'Health',
      time: 'Time',
    },
    behind: (n: number, capped?: boolean) =>
      `${n}${capped ? '+' : ''} ${n === 1 && !capped ? 'commit' : 'commits'} behind main`,
    time: {
      created: (t: string) => `Created ${t}`,
      running: (d: string) => `Running for ${d}`,
      ended: 'Removed. The daemon does not report when, so no final duration.',
    },
    slow: 'Session status is checked every 30 seconds while the window is open.',
    filter: {
      placeholder: 'Filter by ticket, session, repo, agent or note',
      label: 'Filter sessions',
      repos: 'Repos',
      reposHint: 'Show sessions that use all selected repos',
      agents: 'Agents',
      agentsHint: 'Show sessions from any selected agent',
      state: 'State',
      stateHint: 'Show sessions with any selected completion mark',
      toggle: (name: string, n: number, on: boolean) =>
        `${name}, used by ${n} ${n === 1 ? 'session' : 'sessions'}${on ? ', selected' : ''}`,
      rowTag: (repo: string, on: boolean) =>
        on ? `${repo}: remove from filter` : `${repo}: show only sessions that use it`,
      unused: (repo: string) => `${repo} is in this session but unused (not tracked, no changes)`,
      clear: 'Clear',
      none: 'No session matches this filter.',
      count: (shown: number, total: number) => `${shown} of ${total}`,
    },
    openRow: (name: string) => `Open ${name}`,
    tracked: 'Tracked',
    reference: 'Reference',
  },
  detail: {
    back: 'All sessions',
    close: 'Close session details',
    repos: 'Repos',
    checkpoints: 'Checkpoints',
    noCheckpoints: 'No checkpoints yet.',
    head: 'Head',
    baseTree: 'Base tree',
    depsSet: 'Deps set',
    path: 'Path',
    health: 'Health',
    pending: 'Pending',
    conflicts: 'Conflicts',
    chain: 'Published chain',
    notFound: 'This session no longer exists.',
    root: 'Root',
    repo: 'Repo',
    fromMain: 'From main',
    checkpointId: '#',
    when: 'When',
    reason: 'Reason',
    entries: 'Entries',
    copyTicket: 'Copy ticket name',
    copyId: 'Copy session ID',
    copyRoot: 'Copy session root',
    copyRepo: (repo: string) => `Copy repo name ${repo}`,
    copyHead: (repo: string) => `Copy ${repo} head`,
    copyTree: (repo: string) => `Copy ${repo} base tree`,
    copyDeps: (repo: string) => `Copy ${repo} deps set`,
    copyBranch: (repo: string) => `Copy ${repo} branch`,
    copyPath: (repo: string) => `Copy ${repo} path`,
    copyCommit: (short: string) => `Copy commit ${short}`,
    copyCheckpoint: (id: number) => `Copy checkpoint ID ${id}`,
    copyProposal: (id: number) => `Copy proposal ID ${id}`,
    copyStaging: 'Copy staging path',
    copyConflict: (path: string) => `Copy conflict path ${path}`,
    behindUnchecked: 'Behind not checked yet',
    heldByForks: 'Does not follow main while it has forks',
    waitsForUse: 'Stays behind main until somebody uses this session again',
    /** gui.md "Webhooks in the session detail". Backticks are inline code. */
    webhooks: {
      title: 'Webhooks',
      note: 'Set as `[webhooks.<name>]` in config.toml, for every session. Keys, tokens, header values and the rest of the address are not shown.',
      none: 'None configured, so no event is sent anywhere. A `[webhooks.<name>]` table in config.toml adds one.',
      unavailable:
        'The daemon could not read `webhook-outbox.jsonl` when it started, so it sends nothing until it is restarted with a readable file.',
      name: 'Webhook',
      endpoint: 'Endpoint',
      noEndpoint: 'not shown',
      events: 'Events',
      noEvents: 'None, so it gets nothing',
      state: 'State',
      on: 'On',
      off: 'Off',
      last: 'Last delivery',
      /** The daemon keeps its record of a delivery for a day. */
      noLast: 'None in the last 24 hours',
      /** It could not read that record. */
      lastNotKnown: 'Not known',
      queued: (n: number) => (n === 1 ? '1 delivery waiting' : `${n} deliveries waiting`),
      outcome: {
        delivered: 'Delivered',
        rejected: 'Rejected',
        gave_up: 'Gave up',
        expired: 'Expired',
      } as Record<string, string>,
      /** Nothing went out. */
      notSent: 'Not sent',
      http: (status: number) => `HTTP ${status}`,
      why: {
        credentials: 'the key or token could not be read',
        timeout: 'no answer in time',
        dns: 'the host was not found',
        connect: 'could not connect',
        tls: 'the secure connection failed',
        spawn: 'curl did not start',
        other: 'the connection failed',
        invalid: 'the request could not be built',
      } as Record<string, string>,
      thisSession: 'this session',
      session: (id: string) => `session ${id}`,
    },
  },
  status: {
    live: (ago: string) => `Updated ${ago}`,
    offline: 'Daemon unreachable',
    loading: 'Connecting…',
    sessions: (n: number) => (n === 1 ? '1 session' : `${n} sessions`),
  },
  /**
   * The bottom status bar's own words: accessible names and the overflow control. The daemon
   * label, chip text and storage figures come from the model (src/lib/statusBar.ts).
   */
  statusBar: {
    /** A click on a chip or fact lands here, by its target (design §3.5). */
    show: {
      daemon: 'Show daemon status',
      warnings: 'Show warnings in daemon status',
      activity: 'Show activity in daemon status',
      storage: 'Show storage in daemon status',
      /** The free-space figure opens the Storage panel, a window of its own. */
      volume: 'Show storage',
      scan: 'Show the size scan in daemon status',
      trash: 'Show trash in daemon status',
      waiting: 'Show what is waiting for you',
    },
    openSession: (id: string) => `Open session ${id}`,
    /** Accessible name of a chip or fact: its text, then what a click does. */
    label: (text: string, action: string) => `${text}. ${action}`,
    more: (n: number) => `+${n}`,
    /** Starts with the visible "+N", so speech control finds the button by what it shows. */
    moreLabel: (n: number) => `+${n} more. Show all in daemon status`,
  },
  theme: {
    label: 'Theme',
    names: { system: 'System', light: 'Light', dark: 'Dark' },
    /** Tooltip on each status bar segment. */
    tip: {
      system: 'Match macOS appearance',
      light: 'Light theme',
      dark: 'Dark theme',
    },
    /** Appended to the System tooltip: what System resolves to right now. */
    now: (name: string) => `now ${name.toLowerCase()}`,
  },
  errors: {
    notInTauri: 'Open this inside the GIT STRATA app.',
    unknown: 'Something went wrong talking to the daemon.',
    /** Beside an earlier answer that is still shown. */
    old: 'The last read failed, so this may be out of date.',
  },
} as const;

export function ago(ms: number): string {
  const s = Math.max(0, Math.round(ms / 1000));
  if (s < 10) return 'just now';
  if (s < 60) return `${s} s ago`;
  const m = Math.floor(s / 60);
  if (m < 60) return m === 1 ? '1 min ago' : `${m} min ago`;
  return `${Math.floor(m / 60)} h ago`;
}

export function bytes(n: number): string {
  if (!Number.isFinite(n) || n <= 0) return '0 B';
  const units = ['B', 'KB', 'MB', 'GB', 'TB'];
  let i = 0;
  let v = n;
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024;
    i++;
  }
  return `${v >= 10 || i === 0 ? Math.round(v) : v.toFixed(1)} ${units[i]}`;
}

/**
 * How long something has existed: "<1m", "14m", "2h 14m", "3d 4h". Two units at most, so
 * the list column stays narrow; the tooltip carries the exact times.
 */
export function duration(ms: number): string {
  const m = Math.floor(Math.max(0, ms) / 60_000);
  if (m < 1) return '<1m';
  if (m < 60) return `${m}m`;
  const h = Math.floor(m / 60);
  if (h < 24) return m % 60 ? `${h}h ${m % 60}m` : `${h}h`;
  const d = Math.floor(h / 24);
  return h % 24 ? `${d}d ${h % 24}h` : `${d}d`;
}

/** Local time, as short as it can be: "2:05 PM" today, "Oct 27, 2:05 PM" this year, else "Oct 27, 2025". */
export function compactTime(t: Date, now: Date): string {
  return compactTimeParts(t, now).join(', ');
}

/**
 * compactTime split where a narrow column may wrap: ["2:05 PM"], ["Oct 27", "2:05 PM"] or
 * ["Oct 27, 2025"]. Each part stays on one line.
 */
export function compactTimeParts(t: Date, now: Date): string[] {
  const sameDay = t.toDateString() === now.toDateString();
  if (sameDay) return [hm(t)];
  // Date and time joined by hand: ICU versions differ on ", " vs " at ".
  if (t.getFullYear() === now.getFullYear())
    return [t.toLocaleDateString('en', { month: 'short', day: 'numeric' }), hm(t)];
  return [t.toLocaleDateString('en', { month: 'short', day: 'numeric', year: 'numeric' })];
}

const hm = (t: Date) => t.toLocaleTimeString('en', { hour: 'numeric', minute: '2-digit' });

/** Full local timestamp with its zone, for tooltips: "Oct 27, 2026, 2:05:09 PM CDT". */
export function fullTime(t: Date): string {
  const date = t.toLocaleDateString('en', { month: 'short', day: 'numeric', year: 'numeric' });
  return `${date}, ${t.toLocaleTimeString('en', { timeStyle: 'long' })}`;
}
