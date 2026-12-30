# CLI and daemon wire compatibility

**Upgrade the CLI and daemon together** until the hosted C1 matrix passes
for the release. The candidate checks a 0.3.3 floor in both directions while
the store schema and config format match. A release that migrates the store or adds a
config key must identify the affected older CLIs in its notes. If a local
store open reports `cli_too_old`, use the updated CLI on PATH. Releases before
0.3.3 are not supported: the daemon refuses them with `client_too_old` and the
CLI refuses such a daemon with `daemon_too_old`.

The CLI retries an individual RPC that receives `Busy upgrading` with
`retry_safe: true`. A multi-repo checkpoint keeps its earlier results.
The capability probe and any legacy parameter or envelope resend share one
retry budget. `config reload`, `mark`, `config relax`, the `snapshot` commands, `fork`,
`compare` and `merge` check their feature on that probe and send through the same call. A certified
sync retry still gets its own I/O deadline. Public `daemon status` checks the peer version on its
original unannotated reply. A successful status reply without a release
`version` (v0.2.0 sends none) is below the floor, so the CLI sends nothing more.
The 0.3.2 CLI already retries certified refusals for `new` and `add`.
A shipped 0.3.x hook that meets upgrade overflow or hold expiry misses that
checkpoint. A later tool call has a different ID and cannot recreate it.

## Project memory discovery

I gate `memory path` and `memory status` on `memory.read.v1` from the same
`daemon_status` probe I use for the [read-only RPC](modules/daemon.md#project-memory-discovery).
I send `memory_resolve` with an exact active session ID and optional `cwd`
and `repo` guards. I send no write request ID. I check the applied config
hash and generation and use one deadline for the probe and resolution.

I return `Unsupported` / `daemon_too_old` with `detail.feature` set to
`memory.read.v1` when the feature is absent or a replacement daemon answers
`UnknownMethod`. I never fall back to scanning the data root. An older CLI
can keep using its existing methods with the new daemon. It reports
`unknown_command` for `memory`. I keep the wire floors, configuration and
store schema unchanged. The release corpus checks both the ordered empty
rows and the raw refusal from a daemon without the method.

## Strict flow observation

I require `publish.strict_plan` for strict flows, including on the
negotiated `publish_prepare` call after checkpointing. I use its existing
probe to check `memory.strict.v1`. Only a strict flow with that capability
adds `memory_run` (a typed run ID) to the write. I reserve space for the
envelope and omit the hint if it could exceed 16 MiB. I keep the legacy
request for older daemons. Older CLIs omit the field, which defaults to
absent. Neither pairing backfills history. The plan and execution replies,
wire floors, store schema and config remain unchanged.

If the peer changes after the probe, I remove the hint and resend once
only for the exact unknown-`memory_run` parser refusal. I check the raw
`ok:false`, `rpc:"Failed"` error before it becomes `InvalidInput`. A
handler error with the same text or detail does not qualify. I reuse the
checkpointed group and retry budget and give the changed request a fresh
ID when supported. I never downgrade a required feature. A timeout,
disconnect or in-flight write cannot justify changing the parameters,
even if a later peer refuses them. Existing same-ID transport retries
keep their original parameters.

I exercise both the legacy and hinted prepare in the release corpus.
On rollback I leave private memory files alone. A capable daemon can
resume validated pending observations after a subsequent upgrade.

## Combined publish validation

`publish_prepare` accepts an optional boolean `validate_group`, default
`false`. The client sends it only for `publish --prepare --validate-group`.
It requires both `publish.strict_plan` and `publish.validate_group` before
checkpointing. A missing feature returns `Unsupported` / `daemon_too_old`
with `detail.feature`. There is no retry without validation. I omit
`validate_group` for plain prepare and strict flows. The read-only `publish_plan`
and the execution request do not accept the field.

Only group plans add `group_validation` to prepare and status replies.
The v10 plan detail stores optional evidence. The pinned `validate_group`
rule makes an older strict executor refuse a grouped plan on rule comparison.
Older config parsers reject `group_checks` and `file_groups`. Upgrade the
CLI and daemon before adding those keys and remove them before a downgrade.
The CLI `publish_plan`, daemon `rpc` and `strict_plan` tests cover this boundary.

## Seal check

Workers with `daemon.seal_check` add `seal_check` to `daemon_status` and
`blockers` to the `not_idle` refusal of `drain`. Both are new reply fields only:
the `drain` request is unchanged, so an older daemon or client needs no
fallback to talk to a newer one. A client that finds no `seal_check` in the
status keeps its own view of what is busy, and the seal reply stays the
authority.

## Contract checks

The local `upgrade_wire` Cargo integration tests exercise the candidate CLI and
its RPC transport on fixture sockets. Every RPC crosses a simulated older
parser. The tests cover a worker change after
the feature probe, replay counts and post-send deadlines. The CLI library tests
check how a newer schema and its recorded writer version are reported. The
daemon's `rpc` suite checks every method against the same parameter corpus
used by the release matrix. To exercise the matrix harness locally with
current Cargo artifacts, build `git-stratad-test` with `test-seams`, then run
the ignored `c1_fixture_worker_contract` test. It mounts an APFS sparse image
and simulates a pre-`envelope.client` peer in front of that worker.

C1 tests both directions for the compatibility floor (`MIN_CLIENT`) and the
previous published release. Both currently correspond to 0.3.3, the last
release with a CLI tarball. CI verifies the tarball checksums before using the
binaries.

Each pairing runs the shared RPC corpus and real new, checkpoint, status
and publish preview commands. The candidate must successfully return the
`publish --dry-run` plan for the expected repo (every supported CLI has the
flag), with a valid plan and zero publish RPCs. The matrix also checks migration errors and lets the
older daemon's parser exercise the envelope downgrade.

To run the local cases with Cargo:

```sh
cargo test -p git-strata --lib --test upgrade_wire
cargo test -p strata-daemon --test rpc
cargo build -p strata-daemon --features test-seams --bin git-stratad-test
cargo test -p git-strata --test upgrade_wire c1_fixture_worker_contract -- --exact --ignored
```

The last two commands exercise the sparse-image fixture using Python 3.11 or
later and the macOS disk-image service. Released binaries
are downloaded only by the hosted workflow.
