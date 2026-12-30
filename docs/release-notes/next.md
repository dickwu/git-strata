# git-strata — next release

I can now look up verified strict flow results for each repo in a session.
The daemon records them locally in the background. The signed app also
refreshes existing global copies of the bundled agent skill by default.

## Project memory

When I enter or resume a session, I run `git-strata memory path` once.
I read each ready repo's `index.md` and only the notes I need. I cite
the repo, relative note path and date. I use `git-strata memory query`
to search locally, `memory status` to check retention and `memory lint`
to check the files without changing them.

After a strict flow completes, the daemon verifies the required tests,
review and delivery before recording a result for each participating repo.
`committed` means a local commit. `pushed` means the change reached
origin. I still verify deployment separately. Ordinary publishes and
standalone pushes add no notes. I get no extra prompt, and a missing
record never changes the result of a flow or authorizes a retry.

I share history across sessions using the same local repo. Notes omit
filenames, code, messages and other repos. Each repo keeps at most
256 entries and 256 MiB, evicting the oldest first. Removing a session
or pruning handoffs leaves notes in place. I have no manual archive or
delete command. Eviction cannot remove external copies or filesystem
snapshots. See [project memory](../../README.md#project-memory).

## Bundled agent skill

The signed daemon checks existing global copies after startup. The signed
CLI can also refresh them once per release before the daemon restarts.
The updater backs up modified or unrecognized copies, skips symlinks and
leaves project skills and agent settings alone. Only `git-strata skill install`
adds a missing copy. The bundle contains no notes or local memory paths.

I check `git-strata skill status` or `git-strata doctor` if a refresh fails.
I can run `git-strata skill update` explicitly or turn automatic updates
off with `git-strata skill auto-update off`. This preference affects only
[skill updates](../../README.md#agent-skill). The daemon can record a
strict flow without an installed skill.

## Upgrade and rollback

I upgrade the CLI and daemon together. An older CLI can report
`unknown_command`, and a daemon without `memory.read.v1` cannot serve
discovery. I can keep working without it. A strict flow needs a CLI that
sends the run hint and a daemon with `memory.strict.v1` to produce a
record. I get no backfill for missed runs.

The store stays at v10, the downgrade floor at 0.3.18 and the wire floors
at 0.3.3. I need no memory-specific config edit, migration or cleanup
when I roll back. A compatible older version ignores the local history.
See [wire compatibility](../upgrade-wire.md#project-memory-discovery).
