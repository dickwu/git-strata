# Handoff directories

`git-strata handoff` shares long reports by path and short decisions as JSON.
It runs locally, without a daemon or RPC. `crates/git-strata/src/handoff.rs`
selects sessions and runs, creates directories and allocates step numbers.
`strata-handoff` depends only on `strata-types` in the workspace. It owns the
layout, v1 document types, validation, atomic writes and manifest lock.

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
a command. `--keep-days` records a value (default 14); no cleanup runs and
`data.pruned` is `[]`.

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

JSON documents start with `schema_version: 1`. Unknown fields are rejected;
newer versions return `Unsupported` / `handoff_schema`. See the [v1 examples](../../crates/strata-handoff/src/fixtures/).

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
Readers take no lock and see a complete old or new document.
