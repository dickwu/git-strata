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
  `run.lock`) and the step and review directories it creates; writes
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
3. Read `verdict.json`. It must be a valid v1 review verdict for this run,
   round and scope; anything else is `verdict_missing`.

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


## Detached runner, FIFO lock queue, and cancellation (feature `flow.queue`)

- **FIFO lock queue (`flow_lock` `enqueue` / `dequeue`)**: the daemon maintains
  an in-memory per-lock FIFO waiter queue alongside `flow-locks.json`. When a
  holder releases or its lease expires, the head waiter is promoted after its
  optional `settle_secs` post-release cooldown (0-600 s) with a short 15 s claim
  TTL so a dead queued runner never wedges the queue. Unqueued `acquire` calls
  cannot jump ahead of queued waiters (`Busy` / `flow_lock_queued`).
- **Detached execution (`flow run --detach [--queue] [--settle-secs N]`)**:
  allocates `run_id`, freezes `flow/resolved.json`, writes initial `flow/run.json`
  in `state: "queued"`, and spawns a `setsid`-detached `git-strata flow _run`
  child with stdin `/dev/null` and stdout/stderr redirected to
  `<run_dir>/runner.log`. The parent exits immediately with `run_id`, `state`,
  `pid`, and `log`.
- **Cutoff while queued**: while waiting in the FIFO queue, the runner evaluates
  the flow-level `cutoff`; if it passes or the day rolls, the runner auto-dequeues
  from the daemon, transitions to `parked` with reason `cutoff_while_queued`, and
  emits `flow.parked`.
- **Status & cancel**: `flow status` exposes `data.queues` and enriches queued
  entries in `data.runs` with `queue: {lock, position, queue_len, promoted,
  can_claim, ready_at, holder}`. `flow cancel <run_id>` writes
  `flow/cancel`, dequeues the run from the daemon if queued, sends `SIGTERM` to
  the live runner PID recorded in `flow/run.lock`, and transitions the run to
  terminal state `canceled`.

## Pre-wait before step 1: `--wait-pid` and `wait_until`

Both pre-waits run in the flow runner process (foreground, or the detached
`flow _run` child), never in the daemon. They start only after the run holds
the flow lock, which includes winning the FIFO queue slot when `--queue` is
used, and they finish before step 1. A queued run therefore stays strictly
serialized: it does not pre-wait while it is still queued.

- **`flow run NAME --wait-pid PID [--settle-secs N]`**: when `flow run` starts,
  it records the target PID and its process start time (macOS
  `proc_pidinfo`, Linux `/proc/<pid>/stat`). If the process has already
  exited, or is a zombie, it is recorded as `gone_at_start` and treated as
  finished, with no settle delay. After the lock is held, the runner polls
  every 250 ms. The target counts as exited when it is gone, is a zombie, or
  the PID now belongs to a process with a different start time, so PID reuse
  cannot keep the run waiting. Once it exits, the runner waits
  `--settle-secs` seconds (default 0) and then continues. With `--wait-pid`,
  `--settle-secs` is this post-exit delay and does not by itself imply
  `--queue`. The target is stored in `run.json`, so `--detach --wait-pid PID`
  works: the detached child reads it from there. PID 0 and out-of-range PIDs
  are refused (`InvalidInput` / `flow_wait_pid`).
- **Flow-level `wait_until`**:
  `"wait_until": {"command": "<sh script>", "interval_secs": 5, "settle_secs": 0, "timeout_secs": N}`.
  `command` is required and is a shell template like a step's `run`. It runs
  as `/bin/sh -c` in the run directory, with the flow's `env`, the runner's
  own `STRATA_*` variables, and the environment the runner inherited.
  `interval_secs` defaults to 5 and must be at least 1. `settle_secs`
  defaults to 0: after a probe exits 0, probes must keep exiting 0 until
  `settle_secs` have passed since the first success in that streak. A probe
  that does not exit 0 resets the streak. The optional `timeout_secs` parks
  the run with reason `wait_until_timeout` when it runs out. If both are set,
  `wait_until` runs after `--wait-pid`.
- **While pre-waiting**: the lock lease keeps being renewed by the runner's
  heartbeat. `flow cancel` moves the run to `canceled`, and SIGINT/SIGTERM
  park it as `interrupted`. If the flow `cutoff` passes or the day rolls, the
  run parks with `cutoff_passed` / `cutoff_day_rolled` and sends
  `flow.parked`. Every stop releases or suspends the flow lock as usual.
  `flow resume` of a run parked before step 1 runs the unfinished pre-wait
  again.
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
  `examples/flows/release.json`).
- `cargo test -p git-strata --test flow` (`a_deps_gate_waits_for_approval_…`
  against a fake daemon and the read-only store;
  `a_review_loop_publishes_verdicts_through_handoff_verdict` with a live
  in-process daemon and a fake reviewer that calls `handoff verdict`).
