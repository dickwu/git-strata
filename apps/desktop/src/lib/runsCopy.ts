/**
 * The strings of the run output (gui.md "Run output"). Repo names, tickets, commands and the
 * daemon's messages are shown beside them as plain text (G6).
 */

/** "head_phase" → "Head phase": for a name that a newer daemon has and this app does not. */
export function asSentence(id: string): string {
  const words = id.replace(/_/g, ' ');
  return words.charAt(0).toUpperCase() + words.slice(1);
}

type Words = Record<string, string | undefined>;

export const runsCopy = {
  title: 'Run output',
  empty:
    'No long work since the daemon started. A new session, a publish, a push, a sync or an auto-rebase shows here step by step while it goes on.',
  pick: 'Run',
  latest: 'Show the latest run',
  parts: 'Parts of the run',
  whole: 'Whole run',
  log: (what: string) => `Output of ${what}`,
  repos: (n: number) => `${n} repos`,
  sessions: (n: number) => `${n} sessions`,
  /** A run by its method: a request's, or the name of a background pass. */
  method: {
    new: 'Create session',
    add: 'Add repos',
    fork: 'Fork session',
    merge: 'Merge fork',
    sync: 'Sync',
    restore: 'Restore',
    rm: 'Remove session',
    publish: 'Publish',
    publish_prepare: 'Prepare publish plan',
    publish_execute: 'Run publish plan',
    push: 'Push',
    deps_propose: 'Propose dependencies',
    deps_approve: 'Approve dependencies',
    resolve_move: 'Settle a move',
    chain_resolve: 'Resolve a chain',
    catch_up: 'Auto-rebase',
  } as Words,
  /** A part by its kind; also a run that is nothing but this part. */
  part: {
    publish: 'Publish',
    push: 'Push',
    move: 'Move',
    base_build: 'Build base',
    session_create: 'Create session',
    deps_install: 'Install dependencies',
    deps_rollout: 'Roll out dependencies',
  } as Words,
  /** The part of a strict plan that publishes nothing. */
  verify: 'Check plan',
  rollout: (done: number, total: number) => `${done}/${total} sessions`,
  step: {
    // A session that is created, or gets another repo.
    head: 'Find the commit to start from',
    base: 'Prepare the base',
    enroll: 'Register the session',
    root: 'Make its folders',
    workspace: 'Clone the workspaces',
    seed_caches: 'Finish the build caches',
    git: 'Set up git',
    seed_files: 'Copy the seed files',
    finalize: 'Save the session',
    build: 'Build the workspaces',
    observe: 'Compare dependencies with main',
    // A move.
    checkpoint: 'Take a checkpoint',
    prepare: 'Prepare the new tree',
    recheck: 'Look for edits made meanwhile',
    swap: 'Swap the trees',
    old_tree: 'Clear away the old tree',
    // Both.
    pin: 'Pin the commit',
    record: 'Record the result',
  } as Words,
  stage: {
    lock_wait: 'Wait for a lock',
    scan: 'Scan the workspace',
    clone: 'Clone files',
    hash: 'Hash files',
    store_tx: 'Write to the store',
    check: 'Check',
    git_op: 'git',
  } as Words,
  started: 'Started',
  ended: 'Ended',
  dropped: (n: number) =>
    n === 1 ? 'The oldest line is no longer kept.' : `The ${n} oldest lines are no longer kept.`,
  partDropped: 'The first lines of this part are no longer kept.',
  noLines: 'The lines of this part are no longer kept.',
  /** What is shown is from an earlier answer. */
  old: 'The last read failed, so this may be out of date.',
  state: {
    running: 'Running',
    done: 'Done',
    failed: 'Failed',
    unknown: 'Outcome unknown',
  } as Words,
  outcome: {
    done: (took: string) => `Done after ${took}`,
    failed: (took: string) => `Failed after ${took}`,
    unknown: (took: string) => `Ended after ${took} with an unknown outcome`,
  } as Record<string, ((took: string) => string) | undefined>,
  /** A state that only a newer daemon has. */
  otherwise: (state: string) => (took: string) => `${asSentence(state)} after ${took}`,
  /** A run that failed without an answer. */
  noError: 'The daemon log has the reason.',
};
