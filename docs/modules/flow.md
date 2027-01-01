# Flows (`strata-flow`)

`strata-flow` runs a flow: a JSON list of steps that the local runner executes
one at a time, with a state machine on disk, human gates, named locks and
webhook events. design.md §5.3 and the flow design (§4) are the authority;
this page describes what the crate does today. `crates/git-strata/src/flow.rs`
is the only caller: it loads the layers, allocates the handoff run, and
supplies the daemon's locks, `webhook_emit`, repo paths, dependency proposals
and the SIGINT/SIGTERM flag. The commands, outcomes and envelopes are in
[cli.md](cli.md#flows); the agent guidance is in
`skills/git-strata/reference.md` (Flows) and `skills/git-strata/errors.md`.

## Boundaries

- Depends on `strata-types` and `strata-handoff` only. It does not reach the
  daemon, the store or `strata-deps`: everything outside the run directory
  comes through the `Host`, `Locks` and `Notifier` traits.
- Owns `<root>/handoff/<run_id>/flow/` (`resolved.json`, `run.json`,
  `run.lock` and strict candidate exports) and the step and review directories it creates; writes
  `manifest.json` only through `strata-handoff`.
- Never opens a terminal and has no bypass for a human gate: a child gets
  stdin `/dev/null`, and a gated command's `NotTty` stops the run at
  `waiting_human`.

## Step kinds

Exactly one of `run`, `command` (+ `args`), `review_loop` and `gate` (F4).
`run` and `command` steps are described in cli.md. The other two:

### `review_loop` (§4.8)

```json
{ "name": "review",
  "review_loop": { "scope": "code", "max_rounds": 2, "on_exhausted": "park",
    "review": { "command": "…", "args": ["…"], "timeout_secs": 1800 },
    "fix":    { "command": "…", "args": ["…"], "timeout_secs": 3600 } } }
```

A review loop needs a session (`--session`): `request.json` names it. Without
one the flow is refused statically (`InvalidInput` / `flow_needs_session`,
field `review_loop`). `review` and `fix` take `run` or `command` + `args`,
`cwd`, `repo`, `env` and `timeout_secs`; the rest (`when`, `lock`, `cutoff`,
`error_policy`, `after_human`) is the outer step's. The outer step lock is
held across every round of one attempt.

Round `r` (from 1, stored as `cursor.review_round`):

1. Create `reviews/r<r>-<scope>/`, remove the round's old `verdict.json` and
   `findings.md`, and write `request.json`: `target.session`, `target.repos`
   (the workspace of every repo the flow names), `diff_hint`, `previous`
   (round `r-1`'s verdict and findings paths), `expects`. The manifest gets a
   `reviews[]` entry (`pending`); manifest updates are best effort.
2. Run `review`. The `review` variable is the JSON object `{round, scope, dir,
   request, findings, verdict_path, status, blocking}` (`status` is `pending`
   here). The reviewer finishes with `git-strata handoff verdict --run RUN_ID
   --review <r>:<scope> --status …`.
3. Read `verdict.json`. An ordinary loop needs a valid v1 review verdict for
   this run, round and scope. A strict loop also requires the v2 proof below.
   A missing or mismatched verdict is `verdict_missing`.

| Verdict | What happens | Events |
| --- | --- | --- |
| `approved` | The step is `ok`; the verdict becomes the `verdict` variable of later steps | none of its own |
| `changes_requested`, `r < max_rounds` | Cutoff check, then `fix` (with `review.status` and `review.blocking` of the verdict), then round `r+1` | none |
| `changes_requested`, `r == max_rounds` | `on_exhausted`: `park` (default) parks with `review_rounds_exhausted`; `abort` fails the run (`step_failed`, step reason `review_rounds_exhausted`) | `flow.parked` / `flow.failed`, and `review.blocked` |
| `blocked` | `waiting_human` with `review_blocked`; the verdict is projected into the event | `flow.waiting_human`, and `review.blocked` |
| missing or invalid | The attempt fails with `verdict_missing`; `error_policy` decides | per policy |

`review.blocked` goes only to the hooks that subscribe to it and get no
`flow.*` event of that transition (one POST per hook per transition, §1.4).
It carries the same event ID.

Both commands append to the outer step's `run.log`, each after a separator
line `<step> attempt <n> round <r> review|fix`. Only the three files of a
review directory are created. A `review` or `fix` that exits non-zero fails
the attempt (its reason is the usual one: `exit_nonzero`, `timeout`, …); one
whose envelope is a human gate (`NotTty`, `NotConfirmed`, …) stops the run at
`waiting_human` as any step does. A `plan_changed` refusal inside a loop is
not rerun automatically: it waits for a human (`not_confirmed`).

Resuming or retrying continues at `cursor.review_round`. A round whose
verdict on disk is `changes_requested` with rounds left (the run stopped
before or during `fix`) runs `fix` again without a new review; any other
round is reviewed afresh. So after `review_blocked` or
`review_rounds_exhausted`, `flow resume` (with the default `after_human:
"rerun"`) reviews the same round again; `assume_done` completes the step
without a review.

### Strict publish flows

[release-strict.json](../../examples/flows/release-strict.json) opts in with
`"strict_publish": {"paths": {"hub": ["src"]}, "tests": ["test"]}` in a
schema v1 flow definition. Select a session. The keys of `paths` name the
repos to publish, with distinct literal repo-relative selectors. Each repo
must contribute a candidate. A request with nothing left to publish cannot
earn test evidence.

I can give `strict_publish.message` as a string and
`strict_publish.message_for` as a map from selected repo names to strings.
I validate both as flow-level templates, so a later capture or review
variable cannot supply the text. I render them once per new plan with
the same raw interpolation as an argv element, using the pre-wait's
source context. In a per-repo override I resolve `repo`, `repo_dir` and
`repo_main` for that repo. I use the override first, then the shared text.
When both are absent I take the latest usable manual checkpoint subject
in that session and repo through the round's checkpoint, even if a prior
publish used it. I skip automatic snapshot and merge labels. With no
subject I keep `strata publish ID (REPO)`.

F17 requires the named test commands first, in order, followed by exactly one
`review_loop` and one `gate: "publish"`. Ordinary steps such as a deps gate
can follow. Each test, reviewer and fixer chooses a selected repo, falling
back to the enclosing step and then the flow repo. These required steps
disallow `--skip`, `when`, captures, `cwd` overrides and after-human shortcuts.
The publish gate uses the flow lock if configured. F15 also catches direct
publish or push commands in a strict flow. Use trusted commands. The runner
isolates their working directories and checks inputs, but a shell still has
the caller's permissions.

1. The lock and any pre-wait finish before the first plan is prepared.
   A `wait_until` probe can still refer to the source workspace.
   `Host::prepare_plan` takes before-publish checkpoints, then calls
   `publish_prepare`. I pass the run ID as an [optional locator](../upgrade-wire.md#strict-flow-observation)
   only when preparing a strict candidate. I use the same run ID in the
   foreground, in the detached child and on either form of resume. A fix
   can give that run another plan. I send no locator when fetching or
   executing a plan. `Host::fetch_plan` reads `publish_status`, checking
   session, selectors (including landed paths), validity and execution state.
   The CLI requires `publish.strict_plan` before run allocation. All checks
   and claims from [strict publish plans](publish.md#strict-publish-plans)
   still apply.
2. Under `flow/<plan_id>/`, `inputs/src/<repo>` holds the candidate and
   `inputs/base/<repo>` the baseline. Both are fresh Git exports with no
   attached repository. `inputs/diff.json` has `plan_id`, `repos` with both
   tree IDs and `changes` with each repo's complete pinned `PlanChange` list.
   The CLI reads the full list from the read-only store because the status
   reply lists at most 200 paths. `out/` is a separate writable directory.
   Handoff retention covers the whole run, including earlier exports.
   I keep a private `input-stamps.json` beside `inputs/` for diagnostics
   across restarts. I accept its path index only if its fingerprint matches
   the recorded evidence. I always verify the live inputs independently.
   If an older run has no index or the index is invalid, I still reject
   drift but may have no path list for a change that predates resume.
3. Tests and review run in `inputs/src/<repo>`. Their `repo_dir` and
   `session_dir` refer to the exported repo and its parent. `repo_main` points
   to its baseline. `STRATA_FLOW_PLAN_ID` and `STRATA_FLOW_DIFF` identify
   the plan and its fixed diff. The runner sets `STRATA_FLOW_OUTPUT_DIR`,
   `CARGO_TARGET_DIR`, `TMPDIR`, `TMP` and `TEMP` to `out/`. Direct other
   build tools there too. Each required test needs exit zero and a successful
   step result. A skipped test or a post-wait `NoCommit` earns no proof.
4. The runner [fingerprints the inputs](overlay.md#strict-flow-inputs)
   before and after commands. A change, including a write restored before
   exit, discards the result and invalidates previous passes. The run
   prepares a clean export and parks at test one with step reason
   `candidate_changed`. If rebuilding fails, resume tries preparation again.
   I record the actual test or review step, its exit code or signal and
   the original plan ID before the new candidate can replace them. I list
   the first 20 changed paths in path order, up to 4 KiB of names, with
   the total count. I send build outputs to `$STRATA_FLOW_OUTPUT_DIR`.
   A discarded review also withdraws its current request and verdict from
   handoff under the manifest lock. The run record remains authoritative if
   that best-effort update fails. Inspection of a partially delivered plan
   never starts a replacement.
5. The [v2 request](handoff.md#versioned-reviews) points to the export.
   The reviewer can use `review.diff`, `review.base`, `review.version` and
   `review.evidence`. Supply the token from that request to
   `handoff verdict --review ROUND:SCOPE --status STATUS --evidence TOKEN`
   or write a complete matching draft with `--from-file`.
   On `changes_requested` the runner rechecks the plan and verdict before
   launching the fix in the source session. The next round
   clears the previous passes and approval, makes a new plan, reruns every
   test and only then requests review. A partially applied fix still uses a
   round. A manual edit during a blocked or exhausted review requires new
   tests before another review in the same round.
6. `gate: "publish"` checks the test records, the recorded approval and the
   request and verdict on disk. It verifies the plan and export again on
   resume, including `--rerun`. I stop for confirmation at `waiting_human`
   only if the publish itself pushes to a repo with both `publish.push`
   and `publish.confirm` enabled. With push off I commit to the local
   chain immediately. I apply confirmation to a later push if required.
   For a guarded publish the human runs `git-strata flow resume RUN_ID` in a terminal. This rechecks
   evidence before the ordinary TTY and daemon confirmation for that plan.
   No child is handed a terminal. A moved target or changed source at this
   gate stops delivery. Inspect `git-strata publish status PLAN_ID`. Start a
   fresh flow if a different plan is needed. An uncertain result requires
   inspection before `--rerun`. A completed claim is reported without a
   second delivery.

Strict runs have a v2 `run.json`. Its `evidence` and each successful required
step's `evidence` agree on `run_id`, `round`, `scope` and `version`.
The version contains the plan ID, all baseline and candidate tree IDs, and
the fingerprint of this export. Legacy definitions, runs, requests and
verdicts remain v1. A v1 verdict cannot approve a strict review.

When a publish check fails, I keep its masked command, exit code and bounded
output tail in the failed step's `error.detail` and private `run.log`.
I mask known flow and environment values before I write either file.
I also mask diagnostics received from a daemon that returns raw output.
I return them for both `park` and `abort`. I keep the transition summary
free of commands and output. In the [failure webhook](../../skills/git-strata/reference.md#outbound-webhooks)
I include a short redacted command and output tail in `error.message`.

### Stopped flow diagnostics

I snapshot optional `diagnostics` on the transition in `flow/run.json`
before sending `flow.parked` or `flow.failed`. I reuse the same snapshot
and event ID on a resend, even after the cursor or step record changes.
I include `step_reason`, `exit_code` or `signal`, `plan_id` and a local
`log_path` when available. For a changed export I also record
`changed_paths` and `changed_path_count`. I keep the current plan and
resume step separate from the failed attempt. I never attach an earlier
attempt's exit or error to a later cutoff, lock wait or manual abort.
I replace the CLI's generic exit 1 with the check's exit or signal only
when the child exited normally. I keep a later signal or timeout even
if the child already printed an error envelope.

I copy only the error code, short reason and bounded redacted message
from a failed child. I mask rendered environment and flow variable
values before projection. On resume I reconstruct the step environment
from saved variables. If it depended on an inherited value or a binding
I cannot reconstruct, I hide the names and keep the count. I also keep
raw filesystem paths out of the verification message. I apply the shared
argument and credential rules before clipping. I keep the full local check detail out of the
event, including any spawn error. I read older records without these fields.

On an ordinary rerun after a human gate I accept a legacy `NoCommit`
for an unchanged publish or an explicitly `Equal` push. I keep missing
or non-equal push states, timeouts and signals on the failure path.
I also preserve a nested `flow_step_failed` even if its code is `NoCommit`.
For a multi-repo publish I check the other repos' outcomes too. I keep
the failure if a push was refused, interrupted, dropped or uncertain.

### Inspecting a completed strict flow

I leave [observation](daemon.md#background-observation-and-restart) to the
daemon. I never wait for an archive or request confirmation for one.
Only the final plan of the completed run can qualify. A waiting human,
a parked runner or a successful publish with work still to do earns no
entry yet. I keep runner results, notifications and human gates unchanged
even if the daemon cannot record anything.

For [project memory](../proposals/project-memory.md#verify-one-result-before-projecting-any-repo)
I use [`runner::completed_strict`](../../crates/strata-flow/src/runner.rs)
with the applied data root, run ID, source session and plan ID. I read a
[handoff snapshot](handoff.md#strict-flow-snapshots) without starting a
runner, expanding templates, inspecting current workspaces or contacting
the daemon. I get `Busy` for an unfinished run or a contended lock, and
`None` for a failed or canceled run or a superseded plan. I treat missing,
changed or invalid evidence as an error.

I match the manifest, frozen definition and v2 run. I require the last
step in phase `done`, a legal transition from `running` to `completed`
and no pending wait or process group. I take the time from that transition
even if a notification is still pending. A publish followed by a failed
step earns no record. A completed tail can clear the cursor's review round,
so I take the final round from the protected evidence.

I reuse the runner's F17 and progress checks. I require real exit-zero
test attempts, a successful review and a `plan_done` gate for one candidate.
I compare the request's session, export paths and diff, both v2 versions
and the saved approval with the same comparisons as the gate. I also
require zero blockers for memory. If a later step replaced the saved
verdict, I cannot verify the original approval. I leave the live gate
unchanged.

I return only the session, frozen path selectors, final evidence and
completion time. I still need a separate check of the stored plan, claims
and publish rows to establish delivery.

### `gate: "deps"` (§4.11)

```json
{ "name": "deps-gate", "gate": "deps", "scope": "session", "repos": ["hub"] }
```

- `scope` is `session` (default) or `repo`. `scope` and `repos` are allowed
  on a gate only (F4). `repos` must be configured repos without repeats; it
  defaults to every repo the flow names (the flow's `repo`, each step's
  `repo`, each review command's `repo`). A gate with no repo at all, or with
  `repos: []`, is refused (F12, field `repos`). A session-scoped gate needs
  `--session` (`flow_needs_session`, field `gate`).
- The caller reads the open proposals of each repo: the read-only RPC
  `deps_list`, or `strata_deps::open_proposals` on the read-only store when
  the daemon is down, plus the run session's replaced (`Superseded`)
  proposals from the read-only store, since `deps_list` lists only open ones.
  A proposal it must follow (a replacement, or one the gate stopped for
  earlier) is read from the read-only store by ID.
- In scope: with `session`, proposals whose origin is the run's session; with
  `repo`, every proposal on those repos. Proposals the gate stopped for
  before are checked again on resume even if they left the scope.
- Each proposal: `Pending` blocks; `AwaitingPublish` and `Applied` do not;
  `Superseded { by }` is judged by its replacement (a chain of more than 64
  replacements is treated as pending).
- A `Pending` proposal that nobody has to approve counts as `Applied`: its repo
  has `sync.deps = "apply"` (the row's `mode`), and its set is installed. The
  daemon keeps such a proposal pending until the last session of the repo has
  the set, and a session that nobody uses does not get it (daemon.md,
  "Sessions that nobody uses"). It blocks while the set is not installed yet or
  could not be, and when the mode is not known: the daemon is down, or too old
  to name it. A CLI before 0.3.19 does not make this exception. Its gate stops for as
  long as a session of the repo is idle; `git-strata deps approve ID` lets it go on.
- Pending proposals stop the run at `waiting_human` with reason
  `deps_pending`, gate `deps_approve`, one command `git-strata deps approve
  <id>` per proposal (`wait.commands`, `wait.proposals`), the first as
  `action_required.command`, the rest in `summary`
  (`hub: dependency proposal 612 is pending approval (2 pending in all); then:
  git-strata deps approve 613`).
- `flow resume` checks the proposals again whatever `after_human` says
  (rerunning `deps approve` without a TTY cannot tell an approval). The same
  proposals still pending: `waiting_human` again without a second event. New
  ones: a new event. None: the step is `ok` (reason `deps_approved`).
- Proposals that cannot be read fail the attempt with `deps_unavailable`,
  and `error_policy` decides. A gate takes no step lock and runs no command.

## State

`STORE_SCHEMA` is unchanged; review loops and gates use the existing
`run.json` fields: `cursor.review_round`, `cursor.phase = "gate"` while
waiting, `wait.reason`, `wait.gate`, `wait.commands`, `wait.proposals`, and a
transition's `verdict` (the `verdict.json` path the event projects). A
transition that also sends `review.blocked` records it as `also` (omitted
otherwise). Only a review loop writes it, and runners before P3-8 refused
review loops, so no earlier run has it.

`queue` and `prewait` are in `run.json` only for runs that use them, and a run
passes through `queued` only with `--queue` or `--detach`. v0.3.14 knows
neither these fields nor the states `queued` and `canceled`: it reports
`flow_state` for such a run and leaves it as it is.

## Waiting for the flow lock: `--queue` (feature `flow.queue`)

Without `--queue` a run asks for the flow's `lock` once, and parks with
`lock_unavailable` while another run holds it. With `--queue` it stays
`queued` until its turn comes (`runner/queue.rs`). The daemon's side is
`flow_lock` `enqueue` and `dequeue` in [daemon.md](daemon.md).

- **Options.** `--settle-secs N` (0-600) is how long the lock must have been
  free before this run takes it. Without `--wait-pid` it implies `--queue`. A
  flow without a flow-level `lock` is refused before anything is created
  (`InvalidInput` / `flow_queue_needs_lock`).
- **Order.** `run.json` has `queue: {settle_secs, since_ms}`. `since_ms` is
  when this wait began. `flow run` sets it before a detached child starts,
  and every poll sends it as `queued_at_ms`. The daemon orders the waiters by
  it, so they run in launch order, also after a daemon restart. `flow resume`
  of such a run queues again with a new `since_ms`: a run that was parked for
  days does not jump the queue.
- **Polls.** The head of the queue polls every 250 ms, the runs behind it
  every 2 s, and so does the head while the lock settles. `flow cancel`,
  SIGINT/SIGTERM and the `cutoff` are checked before each poll. A poll is one
  plain request without a request ID and gives up after 5 s, so a daemon that
  hangs cannot keep the run from stopping.
- **Daemon away.** While the daemon is down, starting, draining or being
  replaced, or when a reply is lost, the run goes on waiting. The pause
  between polls doubles from 250 ms to 5 s. A restarted daemon gives nobody a
  turn until 10 s after the first poll, so every waiter is back by then. Any
  other error takes the run out of the queue and parks it with
  `lock_unavailable` and the daemon's message.
- **After an expired lease.** When a runner dies, its lease expires within
  120 s. The step has a process group of its own and may still be running. The
  daemon names that run (`lapsed_run`), and the waiter reads its `run.json`.
  While the process group in `cursor.pgid` is alive the waiter keeps its place
  and does not start; it says so once on stderr. Only queued runs check this:
  a run without `--queue` takes a free lock, as before.
- **Cutoff.** If the `cutoff` passes or the day rolls while the run is
  queued, it leaves the queue and parks with `cutoff_while_queued`
  (`flow.parked`).

## Detached runner: `flow run --detach`

- The parent creates the run, freezes `flow/resolved.json`, writes
  `flow/run.json` with `state: "queued"` and starts the hidden
  `git-strata flow _run`. That child has a session of its own (`setsid`), the
  run directory as its working directory, stdin `/dev/null`, and stdout and
  stderr appended to `<run_dir>/runner.log`. Every other descriptor is closed
  on exec. So the run neither keeps the workspace it was launched from in use
  (`OpenFiles`) nor holds a pipe of the caller open.
- The parent returns once the child has written its PID into `flow/run.lock`,
  which it does when it holds that lock. The parent only reads the text:
  trying the lock itself could make the child fail to get it.
- If the child exits first, the parent returns the child's own error, or
  `Unknown` / `flow_detach_failed` (`exit`, `signal`) if it left none. After
  20 s with neither, it returns `Unknown` / `flow_detach_pending`
  (`retry_safe: false`) and leaves the child alone. In both cases `data`
  names the run. It is still `queued`, `flow status` shows it as `stale`,
  retention keeps it, and it can be resumed or canceled.
- `flow resume` of a `queued` run without a runner first records that it
  stopped: `parked` / `interrupted`, without an event. `--rerun`, `--skip` and
  `--abort` then apply as to any stopped run, and `--abort` runs no step.

`flow/run.lock` holds the runner's PID and, on a second line, its identity:
`<boot session UUID>:<unique process ID>`. macOS never reuses that ID before
the next boot. `flow cancel` signals the PID only if its process still has
that identity. A v0.3.14 runner leaves the file empty. `flow cancel` cannot
stop such a runner and answers `flow_step_still_running` or `flow_running`.

## Cancel: `flow cancel`

`canceled` is final and sends no event. The run gives up its locks with it, so
none of its steps may be running any more (`runner/cancel.rs`).

- **With a runner**, the command writes the marker `flow/cancel`, takes the
  run out of the queue and sends the runner SIGTERM. The runner sends the
  step's process group SIGTERM, after 10 s SIGKILL, and waits until the group
  is empty. Then it records `canceled` and releases the locks. The step it
  stopped in becomes `failed`, with reason `interrupted`, or `canceled` if it
  had none. The command waits up to 20 s for this. After that it answers
  `Busy` / `flow_step_still_running` or `flow_cancel_pending`, and the runner
  goes on with the cancel.
- **Without a runner**, the command makes the transition itself. Two things
  refuse it before anything is written:
  - The step of the last runner is still running: `Busy` /
    `flow_step_still_running` with its `pgid`. It is never signalled: the
    number comes from a file and may belong to another process by now.
  - The run holds a suspended lock and the daemon cannot be reached. Only the
    lease ID in `run.json` can free that lock before its hold ends.
- Canceling a `canceled` run again succeeds. A `completed` or `failed` run is
  `InvalidInput` / `flow_finished`.
- Ctrl-C or SIGTERM to a foreground runner is not a cancel. The step gets
  SIGTERM and 10 s, but no SIGKILL, and the run parks as `interrupted`. If the
  step survives that, `flow resume` and `flow cancel` are refused until it is
  gone.

`flow status` lists the daemon's queues as `data.queues`, and gives each
waiting run in `data.runs` a `queue: {lock, position, queue_len, promoted,
can_claim, ready_at, holder}`.

## Pre-wait before step 1: `--wait-pid` and `wait_until`

Both pre-waits run in the flow runner process (foreground, or the detached
`flow _run` child), never in the daemon. They start only after the run holds
the flow lock, which includes winning the FIFO queue slot when `--queue` is
used, and they finish before step 1. A queued run therefore stays strictly
serialized: it does not pre-wait while it is still queued.

- **`flow run NAME --wait-pid PID [--settle-secs N]`**: when `flow run` starts,
  it records the target PID, its start time (`proc_pidinfo`) and its identity
  (as in `run.lock`; readable for other users' processes too). If the process
  has already exited, or is a zombie, it is recorded as `gone_at_start` and
  treated as finished, with no settle delay. After the lock is held, the
  runner polls every 250 ms. The target counts as exited when it is gone, is a
  zombie, or the PID's identity is another one or can no longer be read, so
  PID reuse cannot keep the run waiting. A run recorded without an identity
  compares the start time. Once the target has exited, the runner waits
  `--settle-secs` seconds (default 0) and then continues. With `--wait-pid`,
  `--settle-secs` is this post-exit delay and does not by itself imply
  `--queue`. With `--queue` as well, the delay passes once: after the exit,
  or in the queue if the process was already gone at `flow run`. The target
  is stored in `run.json`, so `--detach --wait-pid PID` works: the detached
  child reads it from there. PID 0 and out-of-range PIDs are refused
  (`InvalidInput` / `flow_wait_pid`).
- **Flow-level `wait_until`**:
  `"wait_until": {"command": "<sh script>", "interval_secs": 5, "settle_secs": 0, "timeout_secs": N}`.
  `command` is required and is a shell template like a step's `run`,
  `{{ origin_head }}` included. It runs as `/bin/sh -c` in the run directory,
  with the flow's `env`, the runner's own `STRATA_*` variables, and the
  environment the runner inherited. `interval_secs` defaults to 5 and must be
  at least 1. `settle_secs` defaults to 0: after a probe exits 0, probes must
  keep exiting 0 until `settle_secs` have passed since the first success in
  that streak. A probe that does not exit 0 resets the streak, and so does one
  that could not be started, for example because the store was busy. The
  optional `timeout_secs` parks the run with reason `wait_until_timeout` when
  it runs out; it also ends a probe that is still running then. If both are
  set, `wait_until` runs after `--wait-pid`.
- **While pre-waiting**: the lock lease keeps being renewed by the runner's
  heartbeat. `flow cancel` moves the run to `canceled`, and SIGINT/SIGTERM
  park it as `interrupted`. If the flow `cutoff` passes or the day rolls, the
  run parks with `cutoff_passed` / `cutoff_day_rolled` and sends
  `flow.parked`. Every stop releases or suspends the flow lock as usual.
  `flow resume` of a run parked before step 1 runs the unfinished pre-wait
  again, also with `--rerun` or `--skip` of step 1.
- **Observability**: `run.json` has a `prewait` object with `phase`
  (`pending`, `wait_pid`, `wait_pid_settle`, `wait_until`,
  `wait_until_settle`, `done`), `detail`, `since`, `wait_pid`, `wait_until`,
  `probes` and `last_exit`. `flow status RUN_ID` shows it as
  `run.prewait`. Probe output and progress lines go to
  `<run_dir>/flow/prewait.log`.

## Tests

- `cargo test -p strata-flow` (`src/tests/review_gate.rs`: review rounds,
  exhaustion, blocked, missing verdicts, a failed fix, deps gates with fake
  proposals; `src/tests/validate.rs`: the new static checks and
  `examples/flows/release.json`; `src/tests/queue.rs`, `detached.rs`,
  `cancel.rs` and `prewait.rs`: the sections above, with real process groups).
- `cargo test -p git-strata --test flow` (`a_deps_gate_waits_for_approval_…`
  against a fake daemon and the read-only store;
  `a_review_loop_publishes_verdicts_through_handoff_verdict` with a live
  in-process daemon and a fake reviewer that calls `handoff verdict`;
  `queued_runs_start_in_launch_order_across_a_daemon_restart`).
