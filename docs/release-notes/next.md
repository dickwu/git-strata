# git-strata — next release

## Local handoffs

Use `git-strata handoff init`, `path` and `verdict` to pass reports between
agents by path and record small, validated step and review decisions. No daemon
is needed. `handoff path --plain` prints only the absolute path and a newline
on success. Check its exit status: errors still return a JSON envelope.
See [Handoff directories](../modules/handoff.md).

The store schema remains 7. Older binaries can open existing stores, but may
reject a new store in a root that contains only `handoff/` as `NotEmpty`.
`git-strata du` does not include handoff files.
