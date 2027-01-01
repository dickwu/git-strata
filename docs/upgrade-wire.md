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

I gate `memory path`, `memory status`, `memory query` and `memory lint`
on `memory.read.v1` from the `daemon_status` probe for the
[read-only RPC](modules/daemon.md#project-memory-discovery).
I send `memory_resolve` with an exact active session ID and optional `cwd`
and `repo` guards. I send no write request ID. I check the applied config
hash and generation. For `query` and `lint` I read locally and resolve
again before returning results. Both resolutions and the local read share
one deadline. I send no search text to the daemon.

I return `Unsupported` / `daemon_too_old` with `detail.feature` set to
`memory.read.v1` when the feature is absent or a replacement daemon answers
`UnknownMethod`. If the daemon is stopped, I return `Busy` / `daemon_down`
without activating the socket. The release corpus checks the ordered empty rows
and the raw refusal from a daemon without the method.

The [bundled skill](../README.md#agent-skill) can update before the daemon
restarts or remain installed after a rollback. The 0.3.20 CLI reports
`InvalidInput` / `unknown_command` for both `skill status` and `memory path`.
It can still use its existing methods with the new daemon. On any of
these discovery failures I continue the session without memory. I never
scan the data root, start a daemon or repeat delivery to find a record.

Memory reads never trigger a skill refresh. I can opt out of automatic
updates or remove the skill. In either case, and even if a refresh fails,
the daemon can still record verified strict flows. The signed app's
startup refresh and its CLI fallback ship no notes or local memory paths.

## Strict flow observation

I render strict flow commit messages in the CLI and reuse the existing
`publish_prepare` fields `message` and `message_for`. I omit the new flow
definition fields when unset. I keep the same RPCs and store schema.
I pin `seed_files` in the existing rule map for checked plans. When I
execute an older plan without that key I keep its checks unseeded.
An older executor refuses a new checked plan on rule comparison. I
upgrade the daemon before executing such a plan.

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
On rollback I leave private memory files in place. An otherwise compatible
older binary ignores them. I need no memory-specific config change, store
migration or purge. The store stays at v10 and the downgrade floor stays
at 0.3.18. After I upgrade again, a capable daemon can resume validated
pending observations. It cannot recreate runs that were never observed.

## Flow webhook diagnostics

I add `diagnostics` to `webhook_emit` only for a parked or failed flow
when that call's status probe lists `webhook.flow_diagnostics`. I omit
the parameter for older daemons. I accept older requests without it.
If a replacement daemon explicitly rejects the unknown `diagnostics`
parameter before dispatch, I resend once without that parameter. I keep
the event ID and retry budget and use a fresh request ID. I never make
this fallback after a handler error or an uncertain write.
I keep webhook `schema_version: 1` because I append optional fields as
I do for proposal lifecycle events. I preserve the base key order, types,
event IDs, 4,095-byte cap and signing of the final bytes. I leave other
events unchanged. I use no new method, store migration or config key.

When I receive an older daemon's `CheckFailed`, I mask its command
and output before displaying the error, including when it appears in
`detail.cause` under a cleanup failure. I preserve the outer error code.

I can read runs written before these additions. For a rollback I keep a
compatible CLI available to inspect or resume newer runs. An older CLI
can reject the new strict message fields in `flow/resolved.json` or the
new step and transition fields in `flow/run.json`. I leave those private
files intact. The store downgrade floor covers the database, pins and
config, independently of a runner's private files.

## Equal push

I keep the daemon's `NoCommit` with `detail.state: "Equal"` for older
clients. I add `detail.chain_top` to identify the compared commit.
I recognize the original error pair from either daemon in the explicit
`push` CLI and return `ok: true` with `data.status: "noop"`. I preserve
all other failures and the closed `PushOutcome` values. I derive checkout
warnings locally, using the post-replay commit when one was pushed.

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

I compare the seven embedded skill files with the checked-in Markdown
in the [daemon tests](../crates/strata-daemon/src/skill/tests.rs) and
[CLI tests](../crates/git-strata/tests/skill.rs). In temporary homes I
check discovery with an older daemon, opt-out, missing copies and a
failed update. I check the refreshed files against a ready edition to
catch a bundled note, identifier or path.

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

I keep [hosted C1](../.github/workflows/wire-contract.yml) as a release
gate. It selects the compatibility floor (`MIN_CLIENT`) and the latest
published stable release reachable from the candidate's parent. It
expects a standalone CLI tarball and checksum for each selected version.
The [last standalone release](release.md#frozen-formula) was 0.3.3.
If C1 selects an app-only release, the missing tarball blocks the check
before either pairing runs. A local fixture pass cannot certify that pair.

Each pairing runs the shared RPC corpus and real new, checkpoint, status
and publish preview commands. The candidate must successfully return the
`publish --dry-run` plan for the expected repo (every supported CLI has the
flag), with a valid plan and zero publish RPCs. The matrix also checks migration errors and lets the
older daemon's parser exercise the envelope downgrade.

To run the local cases with Cargo:

```sh
cargo test -p strata-daemon --lib skill::
cargo test -p git-strata --test skill
cargo test -p git-strata --lib --test upgrade_wire
cargo test -p strata-daemon --test rpc
cargo build -p strata-daemon --features test-seams --bin git-stratad-test
cargo test -p git-strata --test upgrade_wire c1_fixture_worker_contract -- --exact --ignored
```

The last two commands exercise the sparse-image fixture using Python 3.11 or
later and the macOS disk-image service. Released binaries
are downloaded only by the hosted workflow.
