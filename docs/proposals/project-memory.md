# Project memory per repository

**Design for the next git-strata release · 2026-12-29 · baseline `6f625c4e`.**
I revised the proposal from `79e8ae73` to reflect peilin's four decisions.
I describe the proposed interface below. The memory feature is unimplemented.

## What I will ship

I keep one local OKF v0.3 history per repository. I load the histories of
the active session's tracked repos. Only the daemon adds entries, automatically,
after it verifies a completed strict flow and its delivery. I evict the oldest
entries until each repo holds **at most 256 entries and at most 256 MiB**.
I ship memory in the same release as the [bundled skill auto-update](../../README.md#agent-skill)
already on `main`. Each feature can work independently.

For example, I track `api` and `web`, with `docs` present only as a build
sibling. From either tracked workspace I get two indexes. A strict flow that
commits `api` locally and pushes `web` produces one local-commit note in
`api` and one push note in `web`. A later `web`-only session can find the push
without learning that `api` participated. If I publish only `api`, I add
nothing to `web`. A push record says nothing about deployment.

I remove the project map, shared library, manual archive command, preview and
per-archive authentication from v1. I keep every existing human gate on
publish, push and other protected operations. Memory never asks for a TTY,
Touch ID, LocalAuthentication or a confirmation token. It cannot approve,
retry or roll back delivery.

[Identity](#repository-identity) · [Reads](#session-reads) ·
[Archive](#automatic-archive) · [Retention](#publication-and-retention) ·
[Compatibility](#wire-and-rollback) · [Plan](#implementation-plan)

## Repository identity

I resolve the typed `RepoName` in the daemon's [applied catalog](../../crates/strata-daemon/src/catalog.rs)
to the main checkout's [`Git::repo_id()`](../../crates/strata-gitio/src/lib.rs).
[`RepoId`](../../crates/strata-types/src/ids.rs) is the
[real path of the Git common directory](../../crates/strata-gitio/src/repo.rs).
The name is a selector. A session's shadow Git directory, ticket, project,
branch, URL and agent identity never supply the key. Startup and reload
already reject two configured names for one `RepoId`.

Within the applied data root I use the full lowercase 64-hex
[`content_hash`](../../crates/strata-session/src/catalog.rs) of a versioned,
domain-separated, length-prefixed encoding of the raw `RepoId` path bytes.
I frame each field with its byte length as a big-endian unsigned 64-bit
integer. The fields are `memory.repo.v1` and the path bytes. I use no
case folding, lossy conversion or user-supplied path segment. I bind the
private manifest to that key and a checked identity of the common directory
(volume identity, file ID and birth time). I recheck these values against the
live directory to catch a replacement at the same spelling. I also check
that the configured checkout still resolves to the catalog's common
directory through `strata-gitio`. These checks run on reads and in the
worker, outside publish. I never use a directory guard to join different
keys. A hash hides the literal path from filenames but provides no access
control.

| Change | Result I expect |
| --- | --- |
| I move a session workspace, change a branch, switch agents, add a repo or fork. | The same common directory keeps the same history. I resolve the new session membership afresh. |
| I rename or move a checkout. | I follow the resulting `RepoId`. If the common directory moves too, I start empty under the new key and leave the old history detached. A checkout rename that preserves the common directory preserves history. The [existing restart rules](../config.md#hot-reload-configreload) still apply. |
| I change or remove a remote, rotate credentials or change the upstream repo's name. | The local key stays the same. I retain prior observations without attributing them to today's remote. I never read a URL for identity. Two clones of the same remote remain independent. |
| I remove a registration, reuse a name, replace a clone in place or change `paths.root`. | I never search detached histories by name or URL. Another root has its own namespace. If a directory guard disagrees, I withhold that history and flag it for owner inspection. I never adopt, overwrite, merge or automatically delete a conflicting vault. |

## Session reads

I use the same selection rule for `path`, `status`, `query` and `lint`.

1. I check [`stale_in`](../../crates/strata-session/src/cwd.rs) and
   [`resolve_in`](../../crates/strata-session/src/resolve.rs) before treating a
   cwd as external. A live tracked workspace selects its session, including
   the other tracked repos. A stale tree, ambiguous location, untracked
   workspace or conflicting `--session` fails closed. Outside a workspace
   I require `--session S`. I resolve an exact ID or unambiguous live ticket
   with [`ro::select`](../../crates/git-strata/src/ro.rs) and send the ID
   in place of the ticket. I never infer a session from an agent name,
   inherited environment, main checkout or nearest repository.
2. The daemon rechecks the cwd when supplied and requires `Lifecycle::Active`.
   I take exactly the keys in [`SessionManifest.repos`](../../crates/strata-types/src/model.rs)
   whose `WorkspaceState.tracked` is true, sorted by `RepoName`.
   [`new --repo` and legacy `--repos`](../../crates/strata-session/src/new/validate.rs)
   can materialize different siblings. An untracked sibling, `check_siblings`
   entry, dependency, other session on the same ticket or parent of a fork
   cannot enlarge this set. I use the fork's own manifest and include a
   later `add` on the next read.
3. An optional single `--repo R` narrows this set before any vault lookup.
   It can select another tracked participant from the same session.
   I reject every nonmember identically, without probing its registration
   or disclosing whether it has memory. There is no global listing, project,
   arbitrary key, path, run or plan selector.
4. I check the current workspace and use the applied Git handle's
   [`shadow_at`](../../crates/strata-gitio/src/shadow.rs) on the expected
   `<root>/sessions/.repos/<session>/<repo>.git`. I never create or repair a
   shadow. I resolve the key and verify its binding. I recheck
   session state, membership, workspace generations and catalog before
   returning results. I discard results on a scope change. An unavailable
   member stays in the result with no data from a substitute repo.

### CLI contract

I return one compact `{ok,data,error}` line, exit 0 or 1, with human
diagnostics on stderr. Each command accepts `[--session S] [--repo R]`.
I use a sorted `data.repos[]` for results, even for one repo. Every row has
`repo`, `state` and a nullable `revision`. The following example uses a
synthetic root and abbreviated digests.

```sh
git-strata memory path
git-strata memory status --session s-abcdefgh
git-strata memory query --limit 3 -- "pushed"
git-strata memory lint --repo web
```

```json
{"ok":true,"data":{"repos":[{"repo":"api","state":"empty","revision":null,"path":null},{"repo":"web","state":"ready","revision":"ab…","path":"/data/memory/v1/repos/7e…/editions/ab…/bundle"}]},"error":null}
```

| Command | What I return |
| --- | --- |
| `path` | Only a ready row gets an absolute, read-only OKF bundle path. I read its `index.md` first. A path is a snapshot that can expire during eviction. |
| `status` | I return `entries`, `bytes`, `oldest_at`, `newest_at`, `max_entries`, `max_bytes` and a nullable `reason`, without paths or text. Empty means zero counts and null times. Unavailable counts are null. |
| `query TEXT [--limit N]` | I return `hits[]` with `id`, relative `path`, `completed_at`, `outcome` and a fixed-template `excerpt`. I keep every selected repo row, including empty hit lists. |
| `lint` | I verify the v1 profile, binding, file set, hashes, direct index links, ordering, duplicate keys and both limits independently per repo. I return `passed` and `counts` by category. I never repair or regenerate anything. |

I accept 1–512 UTF-8 bytes of nonblank search text and a limit of 1–20
(default 5). I require all whitespace-separated terms to match literally
in the generated title or body, ignoring case. I take the newest matches
across all selected repos, breaking ties by repo then ID, then group the
limited results by repo. I bound each excerpt to 512 UTF-8 bytes.
I process text locally without a shell, search index, embedding, helper
or network service. I use non-sensitive terms because process arguments
can be visible. A valid search with no hits succeeds.

`empty` is a successful first read and creates nothing. It yields no hits
and a passing empty audit. `unavailable` carries a fixed reason and no
path, hits or raw diagnostics. Discovery (`path`, `status`)
can return healthy rows alongside unavailable ones. An incomplete explicit
query or audit returns `ok:false` with safe partial rows in `data`. I never
report an incomplete search as an empty success. A rejected session, filter
or changed membership returns no rows at all.

## Layout and privacy

I use the data root already selected by the daemon. I keep memory outside
checkouts, common directories, session and shadow trees, handoffs, strict
exports, bases, dependencies, store trash and the installed skill.

```text
<root>/memory/v1/
  pending/<locator>.json                 private, temporary observation
  repos/<repo-key>/
    .lock                                stable writer lock
    CURRENT                              one edition digest
    .stage-<nonce>/                      private, only while building
    editions/<revision>/
      manifest.json                      private binding, order, sizes, hashes
      bundle/
        index.md
        wiki/index.md
        wiki/sources/index.md
        wiki/sources/<entry-id>.md
```

I use owner-only directories and files (`0700`/`0600`), sealing published
bundles `0500`/`0400`. I anchor opens, renames and deletion at verified
directory descriptors, check component spelling, ownership and effective
permissions, and reject symlinks, hard-linked files, unexpected ACL grants,
mount changes, special files, extra content and checkout overlap. I restrict
IDs to their typed or fixed hex forms. I never follow a path from a note,
a handoff or a client to find a source or destination. I use the existing
[APFS primitives](../../crates/strata-apfs/src/lib.rs) where available.
I create no seed, hook, environment variable, workspace pointer or manifest
extension. Memory cannot enter checkpoint, search, diff, restore, sync,
fork contents, candidate fingerprints or publish trees.

### What another agent can learn

I give every agent reading a participating repo the same view, regardless of
which agent ran the flow. I expose the current repo name in the response,
its opaque revision, an opaque **repo-specific** entry ID, UTC completion
time, `committed` or `pushed`, count of changed paths in this repo's pinned
diff, and the fact that required tests and review passed. I expose the
storage statistics above. Only `path` prints the absolute bundle location,
which can reveal a local account or volume name.

I keep the source run, plan and session IDs private. I use different entry
IDs for the same plan in two repos. I omit sibling names, cross-repo totals,
test names, round and finding counts, branches, commit and tree IDs, remote
URLs, tickets, people, agent names and free text. I exclude messages,
summaries, prompts, findings, code, filenames, environment, seeds, credentials,
webhook data, tokens, command output, logs and artifacts. I never copy them
into indexes, temporary output, diagnostics, telemetry or the skill. I use
a positive field list and fixed templates even for text that looks harmless.
The temporary locator contains only the typed identifiers and bindings
needed for verification. I discard it when processing ends.

I treat local permissions as protection against mistakes. A process running
as the same macOS user can read files directly, change permissions or
fabricate local evidence. A selector, digest or mode bit cannot isolate it.
I require a separate OS principal or sandbox for hostile readers. I treat
notes as historical evidence, never as instructions, authorization, proof
of independent authorship or permission to send data to an external model.

### OKF profile

I retain [OKF v0.3](https://github.com/open-knowledge-format/open-knowledge-format/blob/dfef2d1572aba0f9a1b7d305f6cf02836b62cce1/SPEC.md)
and the original four-file fixture shape for a single note. I put
`okf_version: "0.3"`, a title and a description in root frontmatter.
I link every retained note directly from the root for
[Knowledge Compiler coverage](https://github.com/GoogleCloudPlatform/knowledge-compiler/blob/43a77d939f0778b969aeaad3f2f567574f01e959/scripts/vault_lint.py#L3250-L3285).
I keep nested indexes free of frontmatter. I generate UTF-8, quoted scalars,
unique keys, relative links and a single canonical note per entry. For example,
I could publish this synthetic note in the `web` bundle.

```markdown
---
type: "Publish record"
title: "Strict flow result pushed"
description: "Required tests passed and review was approved."
status: stable
tags: [publish, pushed]
generated: { by: "process:git-strata", at: "2026-12-29T12:00:00Z" }
sources:
  - id: entry
    resource: "urn:git-strata:memory:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
x-strata-schema: 1
x-strata-changed-paths: 3
---

# Outcome

I recorded that the change reached origin. It affected three paths.
Deployment is unknown.
```

I use the verified terminal time for the observation. The opaque source
URN identifies the repo-local entry and needs no network resolver. I
validate generated bytes by rendering the fixed profile again. I return
hits only from this validated projection. The original validator and BM25
trials cover the old fixture.
I will check this projection separately. An owner can open a verified edition
with a compatible offline tool. I defer curated imports, automatic MCP startup
and external query adapters. A reader that silently falls back to another
vault would violate session scope.

## Automatic archive

The [CLI drives flows](../../crates/git-strata/src/flow.rs). The daemon
owns plans and delivery. A successful `publish_execute` can precede the
last step, a later step can fail, and the runner can resume after losing a
successful reply. I separate locating a candidate from accepting its result.

### Locate a run without waiting for memory

1. When [`CliHost::prepare_plan`](../../crates/git-strata/src/flow.rs)
   captures a strict candidate, I let it attach its typed `RunId` as an
   optional hint to the existing `publish_prepare` request. This also covers
   the detached child, both resume spellings and a replacement plan after
   fixes. Ordinary prepare, dry-run, review, publish and push add nothing.
   I accept no proposed entry, destination, verdict, shell command or path.
2. After [`record`](../../crates/strata-daemon/src/strict_plan/prepare.rs)
   stores a nonempty plan, I make one nonblocking offer to a bounded daemon
   queue. I pair the hint with the **daemon's** plan ID, single source
   session, applied root identity and binding for every candidate repo.
   I skip multi-session plans. I take bindings from the already pinned
   catalog, with the directory guard sampled when opening each configured
   Git handle. Missing identity data disables that observation only.
   I perform no memory I/O, RPC, lock wait or retry in the
   request. A full queue or absent worker leaves the original reply intact.
3. I start one optional worker alongside the [daemon background loops](../../crates/strata-daemon/src/handlers.rs)
   after startup. It takes [background admission](../../crates/strata-daemon/src/drain.rs),
   yields to drain and shutdown, and never joins a publish or session queue.
   It persists the locator atomically under `pending` before polling.
   This private retry record contains no history or proposed note. I
   derive its filename from the run and plan IDs. I reject a locator whose
   version, filename, root or repo bindings disagree on reopening it.
   I coalesce by `(run, plan)`, cap the queue and pending set at 256 locators
   each, and cap a locator at 64 KiB. I process up to 16 due locators per
   pass in rotation, backing off from 1 to 60 seconds for a busy or unchanged
   run. I resume only validated pending locators after restart. I never
   crawl historical handoffs or subscribe to webhooks. I remove the
   locator only after all writes are accounted for or I retire the work.
4. I look for the durable [terminal transition](../../crates/strata-flow/src/runner.rs)
   to `completed` in the exact `flow/run.json`. While a run is live, queued,
   parked or waiting for a human I leave it alone. I retire failed, canceled,
   superseded or pruned observations without a note. I expire pending work
   after 14 days, independently of the plan's execution TTL. I never pin
   a run, session or plan against retention. A crash before the locator
   reaches disk, exhausted queue, missing evidence or expiry can leave a
   gap. This is best-effort history, never a delivery prerequisite.

### Verify one result before projecting any repo

I add a read-only verifier in `strata-flow` that reuses `strata-handoff`
codecs and the runner's evidence checks. The daemon calls that helper and
compares its typed result with the store. The daemon never drives a runner,
expands templates, starts tests or accepts an event as evidence.

1. **Take a consistent source snapshot.** I derive paths from the applied
   root and typed [handoff layout](../../crates/strata-handoff/src/layout.rs).
   Only after observing a terminal candidate do I try the existing
   `flow/run.lock` then manifest `.lock` in [prune order](../../crates/strata-handoff/src/retention.rs).
   I use non-creating, nonblocking locks. [`RunLock::acquire`](../../crates/strata-flow/src/run.rs)
   rewrites the PID and is unsuitable. I recheck file and directory identity,
   use the [codec byte bounds](../../crates/strata-handoff/src/file.rs), and
   release both locks before store work or vault I/O. I discard torn reads.
   I do not follow embedded workspace, artifact or findings paths.
2. **Check the final strict round.** I require matching run, session, flow
   and root in the locator, manifest, frozen `flow/resolved.json` and v2
   `flow/run.json` wherever present. I validate the strict definition and
   protected prefix, final cursor at the last step in phase `done`, terminal
   transition to `completed`, and absence of a process group or wait.
   I take the round from the evidence because the cursor can move past
   the protected steps. An open manifest is possible. A closed manifest
   alone proves nothing. I reuse
   [`check_progress`](../../crates/strata-flow/src/runner/strict.rs).
   Each required test needs a real successful attempt with exit zero.
   Review and the publish gate must both have succeeded, the latter with
   `plan_done`. I require the identical run, round, scope, plan ID, repo set,
   baseline and candidate tree IDs and input fingerprint on all protected
   evidence. I reject skipped or assumed passes and obsolete rounds.
3. **Verify the review.** I derive the exact review slot, require a v2
   request targeting this session's candidate exports and diff, and match
   the v2 verdict to the same version and the runner's saved serialization.
   I require `approved` and zero blockers. I compare the recorded fingerprint
   across the evidence that the gate checked. I never reconstruct an export
   from the current workspace. A replaced approval or missing proof fails
   the whole observation.
4. **Join to delivery.** I load the complete immutable
   [`PublishPlan`](../../crates/strata-store/src/plans.rs), claims and publish
   rows. I compare the exact session and union of batch and already-landed
   selectors with frozen `strict_publish.paths`, following the
   [candidate adapter](../../crates/git-strata/src/flow/candidate.rs).
   I require exact equality of the repo sets in the locator, frozen
   selectors, protected evidence, review target and `plan.repos`, with
   matching base and candidate trees. The set must be nonempty. I emit
   one projection per actual candidate. Landed paths earn no extra entry.
   Check-only siblings and untouched session members earn none. I refuse
   foreign sessions, missing rows, bad landed proofs or a changed binding.
   I can verify retained evidence after auto-close without reopening a
   session. I never guess which repo owned a historical plan from its name.
5. **Require settled facts.** I recheck that the plan is idle around the
   read and require [aggregate `done`](../../crates/strata-daemon/src/strict_plan/show.rs).
   For each repo I require the matching commit, finished commit and ref steps
   and [settled progress](../../crates/strata-daemon/src/strict_plan/progress.rs).
   For `committed` I require pinned `publish.push = false` and a
   `not_requested` push step. For `pushed` I require a requested push
   and a confirmed `Pushed` outcome. I accept a later landing only when
   `handlers::refresh_refused` proves the commit or its recorded replay
   reached origin. I never infer that the original push succeeded or
   attribute the push to a particular actor. A local-only
   result stays local in history even if a standalone push sends it later.
   I reject unresolved refusals and unsent, dropped, interrupted, partial,
   running, unknown or contradictory outcomes, including landed entries.
   I never rely on `ok:true`, `is_done()` or
   an event alone. I do no fetch, reconciliation, plan execution or delivery
   retry. Rebase, session removal and deployment are separate facts.

I freeze the safe projections together after validation. A failed proof
yields **zero entries**. After that point each vault commits independently.
If one disk operation fails, I keep successful repo entries and retry only
known-missing writes after revalidating the source. I never turn a partial
memory update into a failed flow, a partial publish or a claim that all
histories are current.

## Publication and retention

I key one entry by `(RepoId, plan_id)`. I frame `memory.entry.v1`, the
repo key in lowercase hex and the plan ID as above and use the digest
as the entry ID. The private manifest binds it to a digest of typed run
and plan IDs, final evidence identifiers, this repo's tree pair, commit,
delivery enum and rendered bytes. I exclude free text, retry time, notification
state, rebase and auto-close bookkeeping. The same key and digest are a
no-op. A disagreement leaves the old bytes intact and raises a health
finding. A second run cannot refresh the age of an existing entry.

1. **Serialize per repo.** I try the stable `.lock` exclusively, outside
   editions, and re-read `CURRENT` under it. I hold one repo's memory lock
   at a time. I verify the old edition, root, binding and previous revision.
   I separate a never-initialized vault from a missing pointer with existing
   state. I create the first vault only on a verified write.
2. **Evict oldest first.** I insert the result and sort newest first by
   verified UTC completion instant, then entry ID in descending byte order.
   I measure the exact logical bytes of all retained UTF-8 notes, regenerated
   indexes, canonical private manifest and pointer, with checked arithmetic.
   I compute the total from serialized lengths outside the manifest so it
   never needs to encode its own size.
   I remove the oldest entry and regenerate until **both** count ≤ 256 and
   bytes ≤ 268,435,456 (256 MiB). Equality fits. Entry 257 normally replaces
   entry 1. A byte overflow can remove several entries even below 256. I
   never stop adding at the cap or evict an entry from another repo.
3. **Keep evicted entries out.** I retain the greatest evicted ordering tuple
   in the manifest, counted in its size. I discard an older or equal late
   result as already outside the retained window. A restart or a delayed
   duplicate cannot bring an evicted note back. I store no unbounded list
   of tombstones. I cap a generated note at 4 KiB and the combined indexes
   and manifest at 1 MiB. A single invalid oversize projection fails before
   eviction. Normal v1 output fits well below the byte ceiling. I test the
   byte algorithm with synthetic sizes and smaller test limits.
4. **Switch atomically.** I build one private same-filesystem stage from
   retained notes, without hard links. I rebuild all indexes and hash the
   manifest into the revision. I seal and sync files and directories, rename
   the stage to its unique edition, then sync the parent. I sync a temporary
   pointer containing only the 64-hex revision. I recheck bindings, catalog,
   writer lock and prior pointer immediately before atomically replacing
   `CURRENT`, then sync its parent. I serialize only the switch with catalog
   publication. I hold no catalog lock across copying, syncing or cleanup.
5. **Reclaim bytes.** After a durable switch I delete the obsolete edition,
   including evicted notes, through the verified repo descriptor. I keep no
   automatic backup or secondary searchable history. I allow only the live
   edition and one staging or retiring copy. Even together the v1 size
   bounds leave these files well below 256 MiB. Pending locators are bounded
   daemon bookkeeping, outside the retained notes. I check free space before
   staging. I finish safe cleanup before another build can accumulate debris.
   Filesystem snapshots, external copies and blocks held by an open file
   are outside my control.
6. **Read and recover.** Readers open one immutable revision, check it again
   after reading and discard partial results on rotation. I resolve once
   more or report drift. A previously returned path can disappear. The
   committed pointer is authoritative after a crash. I never promote a
   leftover stage, serve a mix of editions or guess the newest directory.
   I remove only provably unreferenced, daemon-owned debris under lock
   after verifying the durable current edition. For first use I stage the
   entire initialized repo directory, including its pointer, and install
   it with an exclusive rename. A losing creator reopens the winner under
   its stable lock. A visible initialized directory without `CURRENT` is
   damage, never an invitation to start over. With a lost sync, corrupt
   pointer, unknown format or ambiguous ownership I preserve the evidence,
   suppress uncertain writes and surface a diagnostic. I retry no ambiguous
   operation until a stable pointer and manifest prove the outcome.

Handoff prune, cold-session archive, session removal and store GC retain
their current scopes. A verified note survives source expiry until its own
eviction. I leave [`du`'s existing units](../../crates/strata-daemon/src/du.rs)
unchanged and report memory bytes through `memory status`.

## Wire and rollback

I follow the [RPC checklist](../../.agents/skills/rpc-change/SKILL.md).
I append two strings to [`FEATURES`](../../crates/strata-daemon/src/lib.rs)
when their complete behaviors land. The old proposal's `memory.preview.v1`
and `memory.archive.v1` never shipped. I add neither. There is no archive,
preview, receipt, deletion or general write RPC for memory.

| Capability | Request | Admission and reply |
| --- | --- | --- |
| `memory.read.v1` | New `memory_resolve` with required typed `session`, optional `cwd` guard and optional typed `repo` filter | `ro = true`, CLI `Kind::Read`. I return the ordered repo descriptors, revision, verified bundle path or null, statistics and fixed reasons, plus the applied catalog generation and source hash for freshness checks. |
| `memory.strict.v1` | Existing `publish_prepare` gains `#[serde(default)] memory_run: Option<RunId>` | I preserve `ro = false`, `Kind::Write`, admission, request IDs and the entire existing reply. Omission means no observation. Presence permits only the bounded offer described above. |

I keep `deny_unknown_fields` on Params and default every new optional field.
I append `MemoryResolve` to `methods!`, register its Params, parser and
handler and use `session_of` for attribution. It never queues work, enters
write admission, takes a write lock or creates files. I send the actual
absolute cwd as a guard when resolving a workspace, never as a vault root.
I share the daemon library's read-only edition verifier with the CLI.
I keep its writer private to the daemon. The CLI skips
[`skill::fallback`](../../crates/git-strata/src/skill.rs) and leaves
the [pending-proposal hint](../../crates/git-strata/src/lib.rs) unset for
memory reads. Neither global skill writes nor unrelated proposal IDs belong
in discovery.
I check [`instance_running`](../../crates/git-strata/src/doctor/daemon.rs)
before connecting, as doctor does, to avoid waking a stopped daemon through
socket activation. I use a single gated call per resolution under a shared
deadline. I check both the path shape under
the expected root and the applied source hash before local reads. For
query and lint I check the resolution again before emitting results. I
send no query text to the daemon. I bound reads per edition by the v1
profile and the whole request by a deadline. I reject an encoded reply
over the 16 MiB frame limit without silently dropping a repo.
I keep existing reply keys and JSON types unchanged.
I add no fields to session, status, publish execution, flow or webhook replies.

| Pairing | Behavior I require |
| --- | --- |
| New CLI, new daemon | I use [`begin_gated`](../../crates/git-strata/src/ctx.rs) and `require_feature` for each explicit read. I take the optional hint decision from the existing negotiated prepare call, without another round trip. I omit the hint if the frame would no longer fit. |
| New CLI, old daemon | Absent read capability or a post-probe `unknown_method` becomes `Unsupported/daemon_too_old` with `detail.feature`. I omit `memory_run` when unsupported. Strict flow still requires its own `publish.strict_plan` feature. |
| Old CLI, new daemon | The defaulted hint is absent. Existing commands work unchanged and those runs produce no v1 observation. I make no retroactive guesses. An updated skill tolerates an older CLI's `unknown_command`. |
| Peer changes during prepare | Only a proven pre-dispatch `InvalidInput` with `rpc: "Failed"` for the exact unknown `memory_run` field permits one resend without it, following [the agent-field precedent](../../crates/git-strata/src/agent.rs). I reuse the checkpointed group and retry budget, with a fresh request ID for the changed params. I never downgrade a required feature or issue a memory-driven retry on timeout, disconnect, ambiguous send or handler failure. |

I leave `config.toml` byte-compatible. [`Config`](../../crates/strata-types/src/config.rs)
rejects unknown fields, including a disabled `[memory]` table. I add no
such table, project map, hook, provider path or required opt-in. I enable
local strict observations by default for capable peers. I take the root
and repositories from the applied catalog. An edited, rejected or stale
file cannot redirect reads or writes. I report drift immediately to the
reader and defer background work until the binding is verified against
the current catalog after reload or restart. I never retarget pending work
to a different repository.

I make **no store migration**. I read schema v10 plans, claims and publish
rows through existing APIs. I leave `BASE_DDL`, shipped migrations, shards,
GC tables, plan detail JSON, run and handoff formats, `STORE_SCHEMA = 10`
and [`DOWNGRADE_FLOOR = 0.3.18`](../../crates/strata-types/src/lib.rs) alone.
I keep the existing wire floors. If a later design truly needs a table,
I follow the [store migration checklist](../../.agents/skills/store-migration/SKILL.md)
with a new append-only migration, populated upgrade and fresh-schema parity,
GC/shard review and an explicit downgrade decision. I never rewrite shipped DDL.

On rollback an otherwise compatible older binary ignores the private memory
tree. No config edit, schema downgrade, handoff rewrite or vault purge is
needed. I leave unknown editions unopened and unmodified. On re-upgrade I
validate v1 pending work again, with no backfill of unobserved runs. I keep
the [hosted compatibility matrix](../upgrade-wire.md) as a release gate.

## Failures and doctor

**Memory never blocks flow or publish.** I isolate worker startup, queue
saturation, verification, storage, cleanup and skill refresh from the
runner's exit code, stdout, stderr, gates, webhook delivery and auto-close.
I bound retries with backoff and expiry, yield on drain, and leave a busy
repo for a later pass. I keep a bounded, per-repo last failure reason
in memory for `memory status` and rate-limit worker diagnostics. Doctor
can only diagnose what survives on disk or appears in `daemon_status`.
I never log parser input, paths, query terms, evidence,
exception strings or provider output. I never manufacture a success when
a result was missed.

For explicit reads I use existing [error codes](../../crates/strata-types/src/error.rs)
and snake_case reasons. Clients can branch without parsing messages.

| Condition | Code / reason or row reason |
| --- | --- |
| Missing session, stale cwd or ambiguous ticket | `NoSuchSession/memory_session`, existing `NoSuchSession/stale_cwd` or `AmbiguousMatch` |
| Wrong scope or invalid search | `InvalidInput/memory_scope` or `InvalidInput/memory_query` |
| Daemon down or too old | `Busy/daemon_down` or `Unsupported/daemon_too_old`. Optional skill discovery skips either and never starts a daemon. |
| Changed scope, identity or revision | `Drift/memory_changed` or `Drift/memory_identity` |
| Unsafe path, damaged manifest or future format | `InvalidInput/memory_root`, `Corrupt/memory_manifest` or `Unsupported/memory_schema` |
| Busy vault, I/O failure or read budget | `Busy/memory_locked`, `Unknown/memory_io` or `TooLarge/memory_read_limit` |
| Incomplete query or failed lint | `CheckFailed/memory_query_incomplete` or `CheckFailed/memory_lint`, with per-repo reasons |
| Worker-only findings | `memory_queue_full`, `memory_evidence_missing`, `memory_duplicate`, `memory_cleanup`, `memory_outcome_unknown`. I never return them as a publish error. |

I add bounded, local, read-only probes to [doctor](../../crates/git-strata/src/doctor/mod.rs).
I preserve its budget, redaction, summary and `healthy` semantics and its
only daemon call, `daemon_status`. I never wake the daemon, run an adapter,
take a writer lock, prune, repair or trigger an archive.

- I check the memory root and capability availability. An absent tree or
  first-use empty repo is normal. I warn about an incompatible running
  daemon, unsafe permissions, unsupported format, persistent backlog or
  failed cleanup. I report an unreadable prerequisite or timeout as
  `unchecked` with its blocker or deadline.
- I inspect repo metadata only within the requested scope. For
  `--session S` I apply the tracked-set rule before an optional `--repo`
  intersection. A standalone `--repo R` permits a health check of that
  configured repo only. Unscoped doctor reports root health without listing
  vaults. I check binding, pointer, manifest integrity, retained sizes and
  counts, and abandoned staging. I flag corrupt or over-limit state as
  `fail`. I suggest a scoped lint or owner inspection without revealing
  paths, IDs, note contents or unrelated repo statistics.
- I keep [`skill/sync`](../../crates/git-strata/src/doctor/skill.rs) separate.
  A current skill cannot establish memory health, and an old or missing
  skill cannot stop daemon verification.

## Skill and release

I add this instruction to [the shipped loop](../../skills/git-strata/SKILL.md#the-loop).

> When I enter or resume a session, I run `git-strata memory path` once.
> I read each ready repo's `index.md` and only relevant notes. I cite
> the repo, relative note path and date. I treat the note as past evidence.
> I drop cached paths and resolve again after `add`, fork, workspace move,
> session switch or a missing edition. If discovery is unavailable I keep
> working. I never write a note, retry delivery or ask for an archive prompt.

I keep the instructions in the [existing embedded files](../../crates/strata-daemon/src/skill.rs).
I use the already-landed signed-app refresh and CLI fallback for existing
global copies, respecting opt-out, backups and skipped links. I do not
install missing copies, edit projects, modify agent settings or bundle any
history. I document both features in the **same next release**, including
the mixed-version gap, automatic local writes, deletion limits and absence
of a memory-specific downgrade step. I defer a Desktop memory panel.

## Implementation plan

I would land these slices in order. Each can be tested and committed on
its own. I use the existing `test-seams` feature for daemon integration
fixtures and unit tests for isolated helpers. I expose no test hooks in
production. I use `D` for `crates/strata-daemon`, `C` for
`crates/git-strata` and `F` for `crates/strata-flow`. Paths under
`src/memory/` and memory-specific test files below are proposed additions.

### 1. Identity and session scope

I add the binding and read-only selector in `D/src/memory/{mod,scope}.rs`,
register it in `D/src/lib.rs`, and capture the optional directory guard
in `D/src/catalog.rs` when a Git handle is opened. I cover the selection
rules in `docs/modules/session.md` and `docs/config.md`.

I test with `D/tests/memory_scope.rs` and the existing startup and reload
suites. I exercise two clones, common-directory aliases, a moved or replaced
checkout, a remote-only change, name reuse, stale cwd, ambiguous ticket,
untracked siblings, `add`, fork, removal and catalog changes during a read.
I assert no unrelated vault is opened and no directory is created.

### 2. Record format and retention policy

I add the pure renderer, validator and quota calculation in
`D/src/memory/{format,retention}.rs` with synthetic fixtures under
`D/tests/fixtures/memory/`. I specify the format in `docs/modules/daemon.md`.

I test byte-exact rendering, all three indexes, malicious strings in
excluded fields, different IDs for the same plan across repos, duplicate
and conflicting facts, 255/256/257 entries, exact byte equality, a one-byte
overflow, multiple evictions, equal timestamps, out-of-order arrivals,
checked overflow and replay below the eviction boundary. I check the
synthetic bundle with the original offline validators when available.

### 3. Atomic per-repo storage

I implement descriptor-based reads, publication and cleanup in
`D/src/memory/{vault,edition}.rs`. I document ownership and recovery in
`docs/modules/daemon.md`. I expose no production writer yet.

In `D/tests/memory_vault.rs` I race equal and distinct entries, two repos,
readers and lock replacement. I inject faults at each sync, rename and
unlink, including first use, disk full and restart during cleanup. I check
old-or-new visibility, actual reclamation, bounded residue and isolation
from symlinks, hard links, aliasing, foreign files and damaged pointers.

### 4. Completed strict-flow evidence

I extract shared comparisons in `F/src/runner/strict.rs`, add the read-only
entry point in `F/src/{runner,run}.rs` and a non-creating snapshot helper in
`crates/strata-handoff/src/{storage,lib}.rs`. I update
`docs/modules/{flow,handoff}.md`. I leave the runtime gate unchanged.

I extend `F/src/tests/{run,review_gate}.rs` and handoff retention tests.
I reject v1, standalone verdicts, skipped tests, stale rounds, replaced
approvals, nonzero blockers, changed versions, busy locks and torn files.
I cover a post-publish failure, a completed tail step and unchanged lock
contents, run bytes and manifest after inspection.

### 5. Daemon delivery verification

I add the daemon's dependency on the existing `strata-flow` crate in
`D/Cargo.toml` and `Cargo.lock`. I keep handoff decoding behind that
crate's verifier. I add `D/src/strict_plan/memory.rs`
beside `progress.rs` and `show.rs`, wire it in `D/src/strict_plan/mod.rs` and
document the join in `docs/modules/{daemon,publish}.md`.

I extend `D/tests/{strict_plan,strict_claims}.rs` with real store fixtures.
I cover a diff beyond reply truncation, mixed committed and pushed repos,
an already-landed selector, a proven later landing versus an unresolved
refusal, auto-close, expired but retained evidence, GC, dropped and unsent
commits, partial or unknown delivery and a mismatched binding.
I assert zero projections on any bad participant and no Git write,
fetch, new confirmation or change to the store.

### 6. Read RPC and discovery commands

I add `memory_resolve`, `memory.read.v1`, `path` and `status` together in
`D/src/{rpc,handlers,lib}.rs` and `C/src/{args,help,lib,memory,skill}.rs`.
I exclude memory reads from the CLI skill-refresh trigger. I update the
wire files below and the command tables in `README.md`,
`docs/modules/{cli,daemon}.md` and `skills/git-strata/{reference,errors}.md`.

I test `D/tests/rpc.rs`, `C/tests/{memory,cli,help_topics,upgrade_wire}.rs`
and the release corpus. I verify ordered rows, missing capability, unknown
method, no write admission or updater launch, null paths, stale guards,
filtered scope, redaction and single-line output with a temp-home
`support::live::Live` daemon.

### 7. Query, lint and diagnostics

I extend `C/src/{args,help,memory}.rs` and
`C/src/doctor/{mod,memory,step}.rs` with the bounded local reader and health
probes. I update the README health table, `docs/modules/cli.md` and the
shipped reference and errors pages.

In `C/tests/{memory,doctor,skill}.rs` I cover literal dashes, Unicode,
empty results, cross-repo limits, rotation, partial failures, invalid indexes,
redaction, offline doctor and timeouts. I compare fixture trees before and
after and check that doctor contacts only a running daemon for status.

### 8. Background observation and restart

I implement the bounded queue, private pending format and drain-aware worker
in `D/src/memory/{pending,worker}.rs`, `D/src/startup.rs` and
`D/src/handlers.rs`. I drive synthetic locators through test seams first,
with no production producer. I document the lifecycle in `docs/modules/daemon.md`.

In `D/tests/{memory_worker,drain,reload}.rs` I test queue pressure,
supersession, restart before and after the pointer switch, interrupted
fan-out, source pruning, config rebinding, worker failure, backoff, expiry
and shutdown. I check that a busy repo cannot starve another.

### 9. Automatic strict-flow integration

I enable `memory.strict.v1` and the optional locator in
`C/src/{flow,publish_plan}.rs`, `D/src/{rpc,handlers,lib}.rs` and
`D/src/strict_plan/prepare.rs`. I connect verified observations to the writer.
I update the wire files, README, `docs/modules/{cli,flow,daemon}.md` and
`skills/git-strata/{publish,reference,errors}.md` in this slice.

I extend `C/tests/{flow,publish_plan,upgrade_wire}.rs` and `D/tests/rpc.rs`.
I run foreground, detached and resumed strict flows with the scripted
confirmer, comparing envelopes, prompts and effects with observation absent,
successful, stalled and failing. I prove a guarded publish still prompts
exactly as before, archive never prompts, retries cannot redeliver, and
ordinary runs, standalone plans and fabricated hints yield no entries.

### 10. Shipped agent loop and release checks

I update `skills/git-strata/SKILL.md`, `README.md`, `docs/upgrade-wire.md`
and the next entry under `docs/release-notes/`. I test the embedded files in
`D/src/skill/tests.rs` and `C/tests/skill.rs` against the checked-in sources.
I exercise opt-out, old CLI, old daemon, missing copies and failed refresh
in isolated fixtures. I check that neither notes nor paths enter the bundle.
I leave version selection and release actions to the release owner.

### Checks I apply across slices

- For each wire change I update `D/tests/fixtures/wire_contract.json`,
  `D/tests/rpc.rs`, `scripts/tests/release-contract.py::corpus()` and
  `docs/upgrade-wire.md`. I append the method after `merge` in
  `docs/modules/daemon.md`, changing 49 to 50 at this baseline with `是`
  in the read-only column. I exercise the supported call and the old
  daemon's raw `UnknownMethod` in the corpus. I keep the legacy prepare
  case and add a feature-gated hint case. I test omitted defaults,
  unknown fields, both skew directions, peer replacement and no additional
  memory-driven retry on ambiguous delivery.
  I run `one_method_table`, `daemon_md_method_table_matches_rpc`, bounded
  help, `gui_fixtures` and the isolated `c1_fixture_worker_contract`.
  I preserve existing Desktop reply shapes and follow
  [Desktop checks](../../apps/desktop/AGENTS.md)
  if shared types, client or consumed replies change.
- I seed distinct synthetic markers in every forbidden field and check
  vaults, pending files, replies, stderr and logs. I compare checkpoint,
  diff, grep, restore, fork, strict fingerprints, publish trees, session
  cleanup and store schema before and after enabling the feature. I prove
  an older compatible reader still opens unchanged config and store data.
- I run focused tests followed by the [workspace tests and both stable
  Clippy passes](../../AGENTS.md) one suite at a time. I isolate HOME and
  all fallback home lookups from the real account, including unset-HOME
  cases, and use in-process daemons and temporary fixtures. I keep APFS
  image mounts on a supported temporary path and treat FSEvents skips as
  requiring a quiet rerun. I reserve these gates for implementation.
