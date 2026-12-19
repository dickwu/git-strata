# git-strata — next release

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

The store schema remains 7. Older binaries can open existing stores, but may
reject a new store in a root that contains only `handoff/` as `NotEmpty`.
`git-strata du` does not include handoff files.
