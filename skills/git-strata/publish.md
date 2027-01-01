# Publishing, dependencies and removing a session

## Publish

**I never commit in the main checkout.** I edit and checkpoint in the
session, then use `git-strata publish` to put the selected changes on the
publish chain. `git-strata push REPO` pushes only that chain. It cannot
send a commit made directly on the main checkout's branch.

If the chain already matches origin, I get `ok: true`, `data.status: "noop"`
and exit 0. I check `data.warnings` on both a push and a no-op. For
`CheckoutCommits` I report `branch`, `count` and `shas` to the human. I can
check again with `git-strata doctor --repo REPO`. I never move those commits
onto the chain automatically.

A publish makes one commit per participating repo on its configured
`publish.branch`, possibly combining multiple sessions. Workspaces stay in the
checkpoint → publish workflow. Run publishing commands from outside using
explicit `--from` session ids. B is the staging baseline (the leading publish
chain when applicable, not necessarily origin). A parked `new --base` session
cannot publish until its base-only commits are on B or main. If a workspace
moves between checkpoint and publish, `HeadMoved baseline_moved` asks you to
rerun the literal `publish --from …` command; equal baseline trees are allowed
even when their commit ids differ.


- `publish` publishes the selected paths' current content: before sending
  the publish it records a fresh `BeforePublish` checkpoint of each
  `--from` batch, so edits made to a selected file up to that moment are
  included. There is no option to publish an older checkpoint; to keep an
  edit out, revert it (or `restore` the path) before publishing.
  Without `--from` it is interactive on a TTY and `InvalidInput`
  (`no_batch`) otherwise, so agents always pass `--from SESSION:PATH`.
  PATH is relative to the repo root with no repo prefix (`billing-api/app/x.php`
  is `--from "${S}:app/x.php"`). Write `"${S}:path"`, never `"$S:path"`: zsh
  reads `$S:t`, `$S:h`, ... as modifiers. Path mistakes come back before any
  TTY check: `InvalidInput` `from_repo_prefix` (rerun with
  `error.detail.expected`), `InvalidInput` `from_path` (no workspace has it),
  `AmbiguousMatch` `from_repo` (several have it and not exactly one of their
  checkpoints changed it; rerun with one of `detail.expected`). To pick the
  repo yourself use `--from "${S}:REPO:PATH"` (e.g. `"${S}:admin:src/a.ts"`);
  the middle part is REPO only when it is one of the session's repos.
- `publish` replies only after checks, commit, push and the rebase of every
  session. `git push` waits for the remote's own hooks (bounded at 120 s,
  then `Unknown` `push_unknown`), the rebase is unbounded: a minute or two of
  silence after the remote branch moved is normal. Wait; do not interrupt or
  rerun.
- For a generated file such as `next-env.d.ts`, I check the repo's
  `seed_files` and the file's presence in the main checkout. Publish checks
  get private copies of ignored, untracked seeds after staging. I keep
  seeds out of commits and their contents out of logs. I use trusted
  checks because seeds can include local credentials.
- Checks run with `TMPDIR`, `TMP` and `TEMP` set to a fresh, private
  `<layout root>/+tmp` that is removed with the staging layout. A tool cache
  that defaults to `$TMPDIR` (phpstan without `tmpDir`) is therefore cold on
  every publish and never shared with other sessions; do not point a check at
  a shared temp dir to make it warm. `XDG_CACHE_HOME` and the rest of the
  environment are unchanged, apart from the `GIT_*` variables checks never
  get. The path is long (about 80 bytes under `~/.strata`), so a check that
  binds a Unix socket in `$TMPDIR` has little room (macOS limit 104 bytes).
- Multi-repo `publish` commits repo by repo. When one repo hits `Conflict`,
  repos before it have already committed (and pushed, if push is on); the
  call does not roll them back. See "Publish conflict: fix and re-run" below.

## Publish conflict: fix and re-run

This is the expected loop for agents; the human is not needed unless the
conflict is `assigned`.

1. `publish` returns `ok: false`, `error.code = "Conflict"`.
   - `error.detail.repo` is the repo that conflicted; nothing was committed
     there.
   - `error.detail.conflicts` lists its paths (with the hunks).
   - `data.commits` / `data.pushes` hold repos that already landed in this
     call (also in `error.detail.published_before`). They stay landed.
     The same holds for any publish error: a repo whose commit was written
     before its push timed out (`Unknown`) or was refused (`PushRefused`) is
     in `data.commits` and `data.pushes` too.
2. Fix the listed paths in that repo's workspace (merge in the upstream
   change; `git-strata diff` helps).
3. Optionally `git-strata checkpoint -m "resolve conflict" --path P ...`
   to keep a named point; the re-run snapshots the paths itself.
4. Re-run the exact same `publish --from ...` command. Repos that already
   landed are not committed again: they appear in
   `data.already_published` as `{repo, publish, commit, push}`, and only the
   rest is published (`data.commits`). The check is per `--from` path and by
   content: a path (or directory) whose content is exactly what landed is
   skipped; anything new or changed under it since (including new files in
   a directory you selected) is published as a new commit, and the unchanged
   paths of the same `--from` list do not cause `NoMatch`.
   A landed repo whose push was refused (`push.kind` `Refused`) makes the
   re-run `ok: false` `PushRefused` with `detail.fix` `git-strata push REPO`:
   hand that to the human; do not loop on `publish`. If the commit has been
   pushed since, the entry reads `Pushed` with `landed_later: true`. A re-run
   reply carries `data.closed` and `data.auto_close` like a first run's (see
   "Removing a session").
5. Repeat while another repo conflicts.

Between sessions, who resolves a conflicted path can be decided with
`git-strata assign --file PATH --session S` (or `publish --assign FILE
SESSION`); other sessions then get `Conflict` `assigned` for it and must not
retry.

## Reviewed publishes: plans

I keep the normal terminal confirmation for a guarded push. A standalone
plan or push adds nothing to [project memory](reference.md#project-memory).
When I use a strict flow, a compatible daemon can record the final reviewed
plan automatically after the entire run completes. I never prompt for an
archive, wait for it to finish or use a record as approval.

When the human wants to see a change before it is published, or has to run the
publish of a guarded repo, give them a plan instead of a `publish --from`
command: what they approve is then exactly what gets published.

1. `git-strata publish --prepare --from "${S}:PATH" ... -m "subject"` returns
   `data.plan_id` and, per entry of `data.repos`, `target.base`, `tree`, `diff`,
   `batches[].files`, `message`, `rules` and `checks`. Preparation makes no
   commit or push. By default it runs no checks.
2. Tell the human the plan ID, what is in it and how to read the whole change:
   `git -C <main checkout> diff <target.base> <tree>`. Leave the selected paths
   alone from now on: an edit ends the plan, and so does a new commit on the target
   branch. A sync of the workspace does not, except in a repo of `check_siblings`:
   the checks read the version it had.
3. `git-strata publish --plan PLAN_ID` commits that tree, or refuses. If it says
   `NotTty`, hand that command to the human. A plan ID approves nothing, and the
   human is asked in every run.
4. The reply is that of `publish` (`data.commits`, `data.pushes`,
   `data.already_published`, `data.auto_close`) with `data.plan_id` and
   `data.state`, also when a run stops after some repos got their commit.

For a cross-repo change, add `--validate-group` to step 1. For example,
I select just the changed interface and its consumer with
`git-strata publish --prepare --validate-group --from "${S}:shared:api.ts" --from "${S}:web:src/client.ts"`.
The daemon checks the merged candidates side by side with matching sealed
dependencies. Check-only siblings come from session pins or a pinned main
tip. Inspect `data.group_validation.repos` for the exact inputs, statuses
and counts. A row marked `not_configured` ran no commands. Read-only inputs
do not run checks. Group preflight repeats before execution and mandatory
checks still run for each commit. Report `rollout_order: "unverified"`
because intermediate deployments can pair old and new versions.

Keep `--validate-group` on every new preparation. If a file group is
incomplete, show the missing paths and obtain explicit selection. Do not
edit source, run a generator, change the selection or bypass checks to
make validation pass. See [errors.md](errors.md) for dependency refusals.

- `HeadMoved` `plan_target_moved` and `Drift` `plan_expired` (`detail.why`): the
  plan no longer holds and that repo got no commit. Run `detail.fix` for a new
  plan and have it reviewed again. Never treat a new plan as approved because the
  old one was.
- A plan of several repos stops at the first failure. `error.detail.repo` names
  the repo. Run the same plan again once the reason is gone: repos that have their
  commit are left alone, and a refused push is not repeated (`git-strata push
  REPO` is the human's step for a guarded repo).
- `PushRefused` `push_not_sent`: an earlier run died between the commit and the
  push of `detail.repo`. The commit is only on the local chain. Do not publish the
  change again. I hand `detail.fix` (`git-strata push REPO`) to the human.
  I verify that the intended commit landed before treating a no-op as delivery.
  If I get `NoCommit`, I inspect the chain before preparing another plan.
  `--prepare` gives this answer too, when all of the change is in such a commit
  already (`data.plan_id` is null).
- `PushRefused` `commit_dropped`: a human took the commit of `detail.repo` off the
  chain, so there is nothing to push. If the change is still wanted, run
  `detail.fix` for a new plan and have it reviewed. If the commit waits on another
  branch of origin, such as an open pull request, do not: strata does not fetch
  that branch, and a new plan would publish the change twice. If you do not know,
  ask the human.
- `Busy` `plan_running`: another call runs it. `Unknown` `plan_unknown`: nobody
  knows yet what an earlier run did in `detail.repo`. Do not publish the same
  change another way; tell the human.
- `git-strata publish status PLAN_ID` shows the plan, `data.validity`
  (`{ok, problems}`, or null when nothing is left to run) and
  `repos[].execution`. It needs no TTY and starts nothing. After a crash, a
  timeout or a lost reply, read it before anything else: `execution.state`
  `committed_not_pushed` and `rejected` mean that the commit exists and only its
  push is missing (`git-strata push REPO`), and `not_started` that running the plan
  again is safe. So it is for `unknown`: the run asks origin and starts nothing
  while the answer is open. A `committed_not_pushed` or `rejected` commit with
  `execution.stopped` `Dropped` is the one of `commit_dropped`: do not push it.
- Until a plan is finished or can no longer run, the sessions it names do not
  close by themselves (`plan_pending`).
- A plan can be run for 24 hours.

## Confirmation gate

A repo needs confirmation when `publish.confirm` is true (the pinned flag in
`pins.json` ORed with `config.toml`); `deploy_on_push` is information only (a
repo with `confirm = false` publishes and pushes headless even when a push
deploys). A gated `push`, or a `publish` that pushes to a gated repo, needs
the human at a TTY: print the exact command and stop. A publish into a repo
with `publish.push = false` is never gated; only its later `push` is.
After loosening the config, run `git-strata config reload`, then give the human
`git-strata config relax REPO` (`daemon status` alerts `ConfigRelaxPending`
until confirmation). Supported changes need no restart. Full
rule: the README's [Confirmation gate](https://github.com/dickwu/git-strata/blob/main/README.md#confirmation-gate-touch-id--tty).

## Dependencies

- `deps propose [--session S] [--repo R]` proposes a new dependency set after
  you change install inputs; `deps list` shows open proposals. Add `--switch`
  to move your own session onto the proposed set right away (no prompt; other
  sessions stay pinned). Run `cd ~ && git-strata deps propose --session S --repo R --switch`,
  then cd back to the workspace path after moving. From inside, add `--allow-cwd`
  to accept your own PID chain's stale cwd, then cd back afterward.
  Check `data.switched.kind`: for `skipped` with `code: OpenFiles`, inspect
  `data.switched.detail.reason`. `cwd_holders` means your own shell or parent
  needs `--allow-cwd`; other holders must cd out, or `--allow-cwd-holders`
  explicitly accepts their stale cwd too. Other `OpenFiles` means a process
  holds deps files: stop it only if you started it, then rerun. Neither cwd
  flag bypasses file or mapping protections. Approving for other sessions is
  human-only (SKILL.md, hard rule 1). `data.pending_proposals: [{id, repo}]` in any
  envelope identifies an open proposal. Inspect its effective mode/state:
  `apply` can proceed automatically; human-action waits follow the stop rule in
  [sync.md](sync.md#waiting-states).
- If you change install inputs (package.json deps, bun.lock, patches,
  pubspec.yaml / pubspec.lock, ...) and publish without switching, publish
  still runs the checks with deps that match the staged inputs: it uses a
  sealed set (warning `DepsSubstituted`) or installs one first (slower;
  warning `DepsReinstalled`, and the history shows an extra row stopped with
  `Drift`). Plain drift does not refuse the publish; it can still stop with
  `Drift` when the inputs move again during that install (`deps_drift`) or
  when the deps dirs overlap files you publish (`deps_select_failed`,
  `tracked_overlap`: follow its `fix`/`hint`). Still run the warning's `fix`
  (the outside-workspace command above) so your workspace matches. `status`
  shows the same `drift.fix`. If that install fails (`detail.stage: "deps_install"`), hand it
  to the human with `detail.log_tail`; do not retry in a loop (a retry
  returns `previous_attempt`).

## Release builds

- Release builds never run in a workspace (no remotes, detached `HEAD`, push
  guard). Publish (and push), then in the main checkout `git pull --ff-only`,
  check `HEAD` equals `data.commits.<repo>`, and run the build there; the
  build script is the human's step unless they asked you to run it. See the
  README's [Release builds from a session](https://github.com/dickwu/git-strata/blob/main/README.md#release-builds-from-a-session).

## Removing a session

- A full publish closes the session; you need no `rm`. The workspace goes to
  the trash (recoverable until trash `gc`) and the checkpoints stay. Publish
  from `cd ~`, then read `data.auto_close.sessions[<your session id>]`
  (`data.closed` is the whole group's and never counts other sessions the push
  re-judged). If its `closed` is `true` the session is gone: there is nothing
  to mark or remove; stay out of its path. Otherwise `reasons[0]` says why it
  stayed open:
  - `disabled`: the daemon neither closes nor marks for this repo set; mark
    done and remove by hand as before (`mark done`, then
    `git-strata rm --session S` when finished).
  - `unpublished`: publish the listed paths (or `mark active` and keep
    working). If `detail.regenerable` lists some of them, those are build
    output by the repo's rule and your own `git-strata rm --session S` lets
    them go. If `detail.landing.<repo>.historical` lists some, they hold an
    older publish's content, not main's: publish them if the revert is meant.
    If `detail.landing.<repo>.why_none` is `no_built_base`, the paths are
    published but the judge cannot prove it: run `git-strata rm --session S`
    yourself (it refuses `Dirty`, so it is safe). If it is `no_landed_publish`
    with `published: true`, they landed as a replayed copy: run
    `git-strata sync --session S`, then `git-strata rm --session S`.
  - For `open_files`, I [check the holders](errors.md#open-files-at-removal) and
    run `git-strata rm --session S` after they release the session.
  - `changed_during_remove`: wait until your tools are idle, then
    `git-strata rm --session S`.
  - `not_pushed`, `push_refused`: `detail.repo` may be another repo than the
    one you just published, and an earlier publish of yours may be what is
    waiting (`detail.outstanding` lists them all). If `detail.on_chain` is
    `true`, hand the push to the human; the next push of that repo closes the
    session, and `git-strata rm --session S` is the fallback if it stays
    listed. If it is `false`, no push lands that commit: tell the human if it
    was meant to land and run `git-strata rm --session S` when done.
  - `not_merged`: the repo publishes to another branch than its default, in
    this call or an earlier one: the daemon never closes such a session; run
    `git-strata rm --session S` yourself when done and tell the human the
    merge is theirs.
  - `kept_trees` with every `changed` false: run `git-strata rm --session S`
    when you are done.
  - `embedded_repo`: `detail.embedded_repos` names a nested git repository no
    publish covers: move out what you need, then `git-strata rm --session S`,
    which takes it to the trash.
  - `assigned`: `detail.assigned` lists every path, by repo: publish them, or
    tell the human to assign them to another session (for a repo that is not
    one of this session's, only the human can).
  - `deps_pending` with `detail.own` true and `detail.state`
    `awaiting_publish`: your own deps draft never landed: publish its install
    inputs if you meant the change (a repo with `detail.tracked` false cannot
    be published); no command cancels a draft, so if you dropped the change,
    run `git-strata rm --session S` when you are done.
  - `conflicts` with `detail.report` true: your `sync` left a conflict:
    `cd ~ && git-strata sync --session S --repo <detail.repo>` reports it
    again; resolve it as that says, or run `git-strata rm --session S` if you
    no longer want the sync.
  - `plan_pending`: publish plan `detail.plan` names this session and has not
    published `detail.repos`. With `detail.state` `not_started`, run
    `git-strata publish --plan <detail.plan>` (a `NotTty` goes to the human); if
    nobody wants that plan any more, run `git-strata rm --session S`. With
    `running`, another call is at it. With `unknown`, tell the human.
  - `busy`: another operation had the session, nothing was judged or marked;
    run `git-strata rm --session S` when it is done, or publish again.
  - `extended`: a repo was added to this session while this call ran: nothing
    was judged or marked and the session is yours, so publish the new work
    when it is ready.
  - anything else: tell the human.

  If `mark.written` is `false` and `mark.skipped` is not `unchanged`, these
  reasons are in this reply only: act on them now. Never `rm --discard`.
- A done session, marked by anyone, is closed by the daemon on a later publish
  or push of its repos once everything has landed, unless one of its repos has
  `publish.auto_close = false` or a fork can still be merged into it. To keep a
  session, or its workspace, run
  `git-strata mark --session S active`: it clears the mark, note and
  attribution. A successful publish reply without `data.auto_close` comes from
  a daemon that lacks the `publish.auto_close` feature: mark the session done
  and leave removal to the human, as before.
- `Dirty` from an `rm` you ran: nothing was removed. Mark done and
  tell the human what is unpublished. Never run `rm --discard` or seek a bypass.
  `detail.repos` lists unpublished paths, `detail.untracked_repos` edited siblings,
  and `detail.unresolved` interrupted scenes.
  `detail.reason: changed_during_remove` means files changed while rm ran:
  retry.
- Paths matching the repo's pinned `rm.regenerable` do not block; they are
  checkpointed and listed in `data.regenerable`.
- Never `rm` after an `Unknown` outcome.

For a [strict flow](reference.md#flows), I can set `strict_publish.message`
and override it by repo with `strict_publish.message_for`. Without either,
I get the newest usable manual checkpoint subject for that session and repo,
or the generated subject if there is none.

Ordinary publish messages default to distinct latest manual checkpoint subjects in the
unpublished window (not those of a `snapshot`), with a bounded body listing messages. `-m` and
`--message-for REPO=TEXT` override them. Empty/control/reserved-trailer messages
are refused; reserved-key errors name the line and its one-based number in
`detail.line` / `detail.line_number`. Messages already consumed by a committed
publish stay consumed after crash recovery, including in the confirmation preview.
Generated sessions/paths/Strata-Publish trailers identify the
commit; paths counts changed files, not selectors.

A parked or rewound base not in B or main_tip refuses base_not_on_main before
confirmation; give its fix to the human. If the fix starts with "wait:", a push
replaced the base commit and the daemon moves the workspace to the copy by itself:
leave the workspace, wait a few minutes and rerun the same publish, at most three
times. After that, the fix has a sync for the human to approve. If a workspace
baseline moved after
the checkpoint, HeadMoved baseline_moved gives the literal publish command to
rerun. This takes fresh checkpoints and does not require accepting divergence.
If plan-time ref refresh returns `Busy lock_wait`, retry the same publish after
the other writer finishes; this error remains Busy even without a TTY.
A successful non-discard rm reports unpublished=false even if automatic rebase
has not moved the stale base yet; discard retains its pre-rm tracker value.
