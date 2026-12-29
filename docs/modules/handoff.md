# Handoff directories

`git-strata handoff` shares long reports by path and short decisions as JSON.
It runs locally, without a daemon or RPC. `crates/git-strata/src/handoff.rs`
selects sessions and runs, creates directories and allocates step numbers.
`strata-handoff` depends only on `strata-types` in the workspace. It owns the
layout, document types, validation, atomic writes, manifest lock and retention.

## Location and selection

`handoff init` opens the configured store read-only before creating anything.
A missing `<root>/store/store.db` gives `NoSuchPath` / `store_missing`.
`<root>` is `Config.paths.root`, normally `$HOME/.strata`. A run is outside
all session workspaces and is not counted by `git-strata du`.

```text
<root>/handoff/<run_id>/
  manifest.json   .lock
  steps/<NN>-<name>/     input.json   output.md    verdict.json   run.log
  reviews/r<round>-<scope>/  request.json   findings.md   verdict.json
  flow/                   reserved
```

The CLI draws ten lowercase base32 characters (`a-z2-7`) from `arc4random_buf`
and prefixes `r-`. It creates the run exclusively, retrying with a fresh ID on
collision. Directories are `0700`, files `0600`. Initially the three subdirectories
are empty. `data.handoff_dir` and `data.manifest` are absolute paths.

`--session` selects by ID or unambiguous ticket; otherwise `init` uses the
current workspace if any. The manifest records the session ID, ticket and all
repo workspace paths. `--ticket` overrides the ticket, not session selection.
A standalone run has `session: null` and `repos: {}`. `--flow` is a name, not
a command. `--keep-days` sets this run's retention (default 14).

For `path` and `verdict`, pass `--run` to select an exact run. If also given,
`path --session` must match. Otherwise, without `--run`, use the single open
run of the selected session (`path --session` or the current workspace).
No matches gives `NoSuchPath` / `handoff_run`; multiple matches give
`AmbiguousMatch` with `detail.candidates` listing IDs newest first. Outside a
workspace, use `--run` for standalone runs.

## Paths and ownership

`handoff path` returns `{run_id,path}`. Without `--file` the path names the
selected directory. A file path can be requested before the file exists.

| Selector | `--file` values | Direct agent writes |
| --- | --- | --- |
| neither | `manifest` | none |
| `--step NAME` | `input`, `output`, `verdict`, `log` | `output.md`, append-only `run.log` |
| `--review ROUND:SCOPE` | `request`, `findings`, `verdict` | `findings.md` |

Step and flow names match `[a-z0-9][a-z0-9_-]{0,47}`; scopes match
`[a-z0-9][a-z0-9_-]{0,31}`. Rounds are 1–99. Use `--create` to allocate a
missing directory and a pending manifest entry. Steps get the next index
(`01`–`99`), not a new number for a repeated name. Other path lookups are
read-only. A missing step or review gives `NoSuchPath` / `handoff_step` or
`handoff_review`. `--plain` prints the path and one newline on success only;
check exit status before using it. Errors are envelopes with exit 1. `--json`
explicitly selects the default envelope; combining it with `--plain` is
`InvalidInput` / `output_mode`.

## Files and publication

Standalone documents and ordinary flows start with `schema_version: 1`.
Strict reviews use v2 for the request and verdict. Unknown fields are rejected.
Unsupported versions return `Unsupported` / `handoff_schema`. See the
[v1 examples](../../crates/strata-handoff/src/fixtures/).

- `manifest.json` (256 KiB) records the run root, creation and update times,
  creator PID and detected agent if any, session snapshot, flow, retention,
  state and step/review entries. Verdict paths are relative to the run root.
- Step inputs and review requests (64 KiB each) reference larger inputs by path.
- Each `verdict.json` is at most 2048 bytes. Steps accept `ok`, `failed` or
  `blocked`, a summary up to 512 bytes and at most eight `--artifact NAME=PATH`
  entries. Reviews accept `approved`, `changes_requested` or `blocked` and
  nonnegative `--blocking` and `--non-blocking` counts (default zero).

`handoff verdict` with neither `--status` nor `--from-file` reads the current
verdict. With `--status`, the CLI fills in the target, timestamp and standard
output or findings name; summary defaults to empty. Alternatively supply a
complete draft via `--from-file`, matching the run and step index/name or review
round/scope. Do not write `verdict.json` directly. Reads and writes return
`{run_id,path,verdict}`. Invalid status flags give `InvalidInput` / `verdict_status`;
invalid fields or mismatched drafts give `InvalidInput` / `verdict_schema`;
size violations give `TooLarge` / `verdict_size`.

Writers take an exclusive close-on-exec `flock` on `.lock` before reading the
manifest (five seconds maximum, then `Busy` / `handoff_locked`). Allocation,
validation and publication use this same lock. A verdict write creates its
directory as needed, publishes the verdict first and then the updated manifest.
Each file is individually atomic, not a two-file transaction: create an exclusive
same-directory temporary file, write, sync, rename and sync the directory.
When I read one document, I see a complete old or new copy without taking a lock.

### Versioned reviews

Both v2 documents require `version` with a `plan_id`, a nonempty `repos` map
of `{base_tree, tree}` Git object IDs, and `inputs`, the fingerprint of the
exported files. The request must name the same repos in `target.repos`.
The run ID, round and scope still identify the slot. The verdict size limit
remains 2048 bytes, including the version.

For a strict review, copy the original `{{ review.evidence }}` into
`handoff verdict --review ROUND:SCOPE --status STATUS --evidence TOKEN`.
It contains `run_id:round:scope:plan_id:inputs`. The CLI checks the token
against the current request under the manifest lock before copying its version.
A `--from-file` draft must already carry the complete matching version.
A late writer, an unbound verdict or a draft for a different version gets
`InvalidInput` / `verdict_schema`. Reading a verdict still returns the document
as published. The webhook projection omits the evidence.

### Strict flow snapshots

For [completed-flow inspection](flow.md#inspecting-a-completed-strict-flow)
I use [`Layout::with_flow_snapshot`](../../crates/strata-handoff/src/storage.rs).
I first read only `flow/run.json`. Once the flow reader selects a terminal
candidate and its final review slot, I try shared locks on the existing
`flow/run.lock` and then `.lock` in [prune order](#retention). I never
wait, create a missing lock, change its permissions or rewrite the PID.

I compare the run bytes again under both locks. I read `manifest.json`,
`flow/resolved.json` and the selected slot's `request.json` and
`verdict.json`. I limit the run, definition and manifest to 256 KiB each,
the request to 64 KiB and the verdict to 2048 bytes. I open each component
relative to its parent and recheck the pinned directories, locks and files
before accepting the result. I reject links, replacements and torn reads.
I never follow paths in the documents or open findings, logs or exports.
I release both locks before the caller checks delivery or accesses memory.

I accept an open manifest. Closing the manifest alone cannot establish
completion. Inspection leaves retention and the on-disk formats unchanged.

## Webhook emit

`git-strata webhook emit --run RUN_ID` reads `<root>/handoff/<run_id>/manifest.json`
with the same lock-free `Layout::read_manifest` as `handoff path`. Neither
session selection nor a store lookup is involved. The directories must exist
and must not be links (`NoSuchPath` or `InvalidInput` / `handoff_run`). A missing
or symlinked manifest fails with `handoff_io`. The reader checks the size,
schema, run ID and root before the CLI calls `webhook_emit`.

The CLI sends the absolute manifest path, not the document, and uses its
`flow`, `session` and `ticket` as defaults. To include a verdict, pass the
`data.path` from `handoff verdict` as `--verdict-file`. Only the
[projection](cli.md#webhooks) is sent. The daemon never opens handoff files.

## Retention

```sh
git-strata handoff prune [--run RUN_ID] [--older-than DAYS] [--keep N] [--dry-run] [--json]
```

`prune` scans all runs, not just the current workspace. Like `init` it requires
an existing store, opened read-only. `init` tries the default pass after
validation and before creating its directory. It returns deleted run IDs in
`data.pruned`; incomplete cleanup produces just one `note:` on stderr and does
not prevent creation. `strata_handoff::prune` takes a clock reading and session
lookup from the CLI, with no store or daemon dependency.

A run must pass **all four** checks:

1. It is `closed`, or it is `open` with `updated` strictly more than 30 days
   ago and the cleaner can immediately take an exclusive `flow/run.lock`.
   The cleaner holds that lock through deletion.
2. `flow/run.json` is absent or its v1 or v2 header identifies this run and a
   terminal state (`completed`, `failed`, `canceled`). Keep `queued`,
   `running`, `parked` and `waiting_human`. Unreadable, malformed, unknown or
   oversized (over 256 KiB) flow state also protects the run. Cleanup never
   writes `run.json`.
3. No live session. A standalone run (`session: null`) needs no lookup or
   removal timestamp. For a linked run, only `Removed` or a missing store row
   counts as gone. Record the first such observation in `session_gone_at`
   under the manifest lock, even for an open run. Do not refresh `updated`.
   A failed lookup is not a missing row.
4. Age **or** count: strictly more than `retention.keep_days` since the later
   of `closed_at` and `session_gone_at` (where present), **or** outside the
   newest 50 closed runs. A stale open without `closed_at` uses `updated` and
   does not participate in the count. Rank all valid dated closed runs by
   descending `closed_at`, breaking ties by ascending run ID. A closed run
   missing its timestamp is kept unless explicitly targeted.

`--older-than` and `--keep` replace the days and count respectively for this
pass only; zero is allowed. Neither limit guarantees a minimum lifetime if the
other is exceeded. `--run` selects exactly one ID and ignores both limits,
including overrides. `--dry-run` simulates first observations without writing
manifests, creating lock files or deleting anything.

Only direct children named by a valid `RunId` are considered. The handoff and
run directories must be real directories, not symlinks. The typed manifest
must match both the directory ID and root. Recheck under `.lock` before
removing an unchanged run **directly**, not via the store's trash.

`data` is `{pruned, would_prune, skipped}`. The first two are arrays of run
IDs: deletions and previews respectively (the other is empty). `skipped`
lists `{path, reason}` for protected or failed entries, including invalid names,
links and mismatched manifests. A missing `--run` target is `invalid_path`.
Per-entry problems do not abort the scan; inspect `skipped` even on success.
