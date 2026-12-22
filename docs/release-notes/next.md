# git-strata — next release

## Upgrade first: store migration v7 → v8 (irreversible)

The first start of the new daemon upgrades the store from schema v7 to v8, which
adds the index of archived sessions. Before that it writes a verified backup to
`store/backups/` and prints its path. **0.3.14 and older cannot open a v8
store**, and the app refuses to roll back to them: going back means restoring
that backup by hand. Upgrade the CLI, the daemon and hook callers together. No
config edits are required.

To go back, stop the daemon, preserve the current store and its sidecars,
restore the v7 backup, and install the matching 0.3.14 CLI and daemon before you
start again. If you added them, first remove the `[store.archive]` table and the
webhook events `deps.proposal_approved`, `deps.proposal_rejected` and
`deps.proposal_applied` from `config.toml`: 0.3.14 does not start with a config
that has either. Restoring loses the store metadata recorded since the upgrade.
Git commits and refs remain. See
[store recovery](../modules/store.md#44a-schema-迁移).

## Archived sessions

The daemon moves the store records of sessions removed more than 7 days ago into
one file per month and gives the freed space back to the disk. Look them up with
`git-strata archive list` and `archive show`; `archive run` starts a pass at
once. The `[store.archive]` table changes the times and limits or turns it off.
See [Archived sessions](../../README.md#archived-sessions).

## Local handoffs

Use `git-strata handoff init`, `path` and `verdict` to pass reports between
agents by path and record small, validated step and review decisions. No daemon
is needed. `handoff path --plain` prints only the absolute path and a newline
on success. Check its exit status: errors still return a JSON envelope.

`handoff init` now tries cleanup before creating its directory and lists removed
run IDs in `data.pruned`. Preview with `git-strata handoff prune --dry-run`.
Cleanup protects live sessions and active flows. The default limits are 14 days
and 50 closed runs; exceeding either can trigger direct deletion without trash.
See [Handoff directories](../modules/handoff.md#retention).

`git-strata du` does not include handoff files.

## Handoffs in webhooks

`git-strata webhook emit --run RUN_ID` now requires a valid local handoff
instead of accepting an ID alone. It sends the absolute `handoff_manifest`
path and fills missing `--flow`, `--session` and `--ticket` from that manifest.
Omit `--run` for events without a handoff. Add `--verdict-file PATH` for the
step or review projection; a conflicting `run_id` is rejected. Preview the
payload with `--dry-run`. See [Webhooks](../modules/cli.md#webhooks).

Before downgrading to a version without webhook support, remove the
`[webhooks]` tables from `config.toml`. Older binaries reject those tables.

## Webhooks for dependency proposal outcomes

A webhook can subscribe to three new events: `deps.proposal_approved`,
`deps.proposal_rejected` and `deps.proposal_applied`. None is on by default.
See [Outbound webhooks](../../README.md#outbound-webhooks).

Before downgrading to 0.3.14 or older, remove these three names from every
`events` list in `config.toml`. Those versions reject the whole file for an
event they do not know. The daemon then does not start, launchd keeps
restarting it, and most commands refuse too, including `checkpoint`,
`publish`, `rm` and `flow run`.

## Flows in the background, in a queue, and canceled

`git-strata flow run NAME --detach` runs a flow in the background. With
`--queue`, runs that share a `lock` wait their turn in launch order instead of
parking, and `--settle-secs N` adds a pause after the lock is released.
`--wait-pid PID`, or `wait_until` in the flow file, holds back step 1.
`git-strata flow cancel RUN_ID` ends a run for good. See
[Flows](../../README.md#flows).

`--queue` needs the new daemon. 0.3.14 reports runs that use any of these
features as corrupt (`flow_state`) and does not modify them. Finish or cancel
them before a downgrade, and remove `wait_until` from your flow files: 0.3.14
refuses a flow that has it.

Fixed: on a slow disk, the last output of a step could be missing from `run.log`
and from the value it captures.

## Publishes with an unknown outcome

A publish whose outcome is unknown blocks later publishes of its repo with
`Busy publish_unknown`. Some never became known again, although the answer was
there. The daemon now settles such a publish as soon as origin and the local
publish chains prove what happened: the commit landed, also as a copy that a
replay made of it, or it is in neither, because `chain --accept-origin drop`
dropped it or because the publish failed or was cut off before its commit
reached the chain. Publishes that an earlier version left blocked settle at the
next publish of their repo. Nothing is pushed again and nothing is guessed: a
commit that is still only on the local chain waits for the human as before.

- A publish that fails before it writes anything, for example offline, no longer
  blocks the repo.
- Running a publish again after its push timed out but landed now answers
  `already_published`. It used to answer `NoCommit`.
- `daemon status` lists a staging directory that a stopped publish left behind
  (`PublishStagingLeft` in `alerts`) until it is gone. Removing the session
  takes it along.

## `new --no-seed-caches`

`git-strata new --no-seed-caches` makes a session without a copy of the repos'
build caches (`seed_caches`). The first build in it is cold. A repo added later
with `git-strata add` still gets its caches.

## Startup progress

A daemon that is still starting now says what it is doing: `daemon_status` and
the errors of other commands carry `detail.startup_progress` with the stage, a
count where there is one, and the time spent. The desktop app shows it, and
Update, Restart and Move wait for a start that is making progress. A stop during
startup takes effect at the next stage and is recorded like any other stop.
