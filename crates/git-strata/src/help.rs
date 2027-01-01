//! Long `--help` text (`-h` stays the one-line `about`). Written for agents
//! that must act without asking a human. Every statement here describes the
//! current code; keep it in step with README.md.
//!
//! The confirmation gate lives in ONE place, `gate_text!`, used by the
//! `help gate` topic. Command help carries a summary and topic link. Change
//! the rule there (and in README.md "Confirmation gate") when it changes.

/// The confirmation gate as the code implements it today.
macro_rules! gate_text {
    () => {
        "CONFIRMATION GATE (Touch ID / TTY)
  A repo needs confirmation when publish.confirm = true; that is the only gate.
  deploy_on_push is information (a push deploys) and gates nothing by itself.
  The flag used is the pinned confirm (pins.json) ORed with config.toml; a
  missing or unreadable pins.json, or a repo missing from it (new or renamed),
  counts as needs confirmation. The daemon pins such a repo with confirm on;
  a looser config.toml applies only after `git-strata config relax REPO`.
  rm.regenerable is pinned the same way: a longer or edited list is looser
  (relax); deleting positive patterns or appending `!` negations is narrower.

  Gated commands need a terminal on stdin; most then show a LocalAuthentication
  prompt (Touch ID, or the login password) from the daemon:
    push REPO              when REPO needs confirmation
    publish --from ...     only for batch repos with publish.push = true that need
                           confirmation and still have something to commit
    rm --discard           always (TTY + prompt)
    deps approve           always (TTY + prompt)
    config relax           always (TTY + prompt)
    resolve, chain         always need a TTY (chain --restore may also prompt)
  mark done / mark active ask nothing; a done session can be auto-closed later (git-strata mark --help).
  push REPO of a repo that needs no confirmation runs headless and, when origin
  moved under the unpushed chain (diverged), replays it itself (see push --help).
  publish into a repo with publish.push = false never asks, even when the repo
  needs confirmation; only the later `push REPO` does.

  Without a terminal: NotTty, detail {reason:\"not_tty\", command}; nothing was
  sent to the daemon. A cancelled, failed or expired prompt is NotConfirmed.
  No flag, env var or config skips the gate; faking a TTY (script, expect, a
  pty) is a bypass. Agent action on NotTty / NotConfirmed: stop and give the
  exact command to the human.

  Loosening config.toml (e.g. confirm true -> false) does not take effect by
  itself: run `git-strata config reload`; the daemon keeps the old pin and
  reports ConfigRelaxPending in `daemon status` alerts; the human then runs
  `git-strata config relax REPO`. Tightening is pinned during reload and
  fences older operations before their next lock take.
"
    };
}

/// Push guards (workspace hook and git-strata's own pinned push).
macro_rules! push_guard_text {
    () => {
        "PUSH GUARDS
  A plain `git push` in a session workspace is refused by its pre-push hook:
    git-strata: push refused in a strata workspace; publish with git-strata publish
  Do not use git push. Pushes come only from `git-strata push` or a pushing publish.

  git-strata's own push reads origin's push URL from the main checkout and pins
  it (url.<url>.insteadOf and pushInsteadOf via --config-env; GIT_CONFIG_COUNT=1
  core.hooksPath=<guard hooks>). Its guard pre-push checks the real destination,
  then runs the repo's own pre-push hook. Refusals, nothing sent:
    InvalidInput detail {remote, url, reason}, reason one of:
      url-rewritten       a url.<x>.insteadOf / pushInsteadOf rule rewrites the URL
                          (also at push time: \"would go to a URL other than the one checked\")
      url-is-remote-name  the URL is also a remote name (remote.<url>.url, or a
                          legacy <git dir>/remotes/<url> or branches/<url> file)
      empty-url, no-such-remote
  Agent action: report to the human (the fix is in the main checkout's git
  config); do not edit git config yourself.
"
    };
}

macro_rules! gate_brief {
    ($when:literal) => {
        concat!(
            "CONFIRMATION: ",
            $when,
            "\n",
            "  Without a TTY: NotTty; stop and give the human the exact command.\n",
            "  No flag, env or config skips the gate; faking a TTY is a bypass.\n",
            "  Full rules: git-strata help gate\n"
        )
    };
}
const OUTPUT: &str = "OUTPUT
  stdout normally carries exactly one compact JSON line per call:
    {\"ok\":true,\"data\":{...},\"error\":null}
    {\"ok\":false,\"data\":{...},\"error\":{\"code\":\"Busy\",\"message\":\"...\",\"detail\":{\"reason\":\"daemon_down\"}}}
  All three keys are always present; data is never null (on errors it may hold
  partial results, e.g. repos that already published).
  Exit status: 0 on success, 1 for ordinary/argument/transport/output errors.
  config reload: 2 rejected, 3 pending, 4 daemon too old. Branch on error.code, then
  error.detail.reason; never parse message. stderr has human notices only.
  Known help topics/commands, --help and --version print text, exit 0, no JSON.
  Unknown help topics return InvalidInput with detail.reason help_topic.
  On success ls --table prints a table and handoff path --plain prints just
  the path plus a newline. skill show prints Markdown. Errors stay JSON (exit 1).
  session exec, once its command starts, prints no envelope: stdout, stderr
  and the exit status are the command's (failures before that: an envelope).
  Bad arguments: InvalidInput, detail.reason \"unknown_command\" (with
  detail.commands, and detail.group inside
  deps/daemon/config/session/handoff/webhook/flow/archive/history/memory/snapshot/publish/skill) or \"args\".
";
const ERRORS: &str = "ERRORS (code -> what an agent does)
  Busy daemon_down   tell the human, retry later   Busy other       wait, retry later
  Busy upgrading + retry_safe  retry budget spent; rerun the same command
  Unknown socket_closed + request_id  resends spent; check status first
  Unsupported cli_too_old / InvalidInput client_too_old  use the updated CLI on PATH
  Busy pins_tightened rerun with the newly applied config
  Busy reload_pending rerun config reload; its current attempt continues
  Unsupported daemon_too_old  ask the owner to upgrade/restart
  Unsupported agent_disabled  ask the human to open GIT STRATA to finish the update.
                     daemon start is human-only. Never run launchctl.
  InvalidInput config_rejected  fallback if the rejected report has no reason;
                     otherwise the daemon reason is forwarded.
                     Inspect data.reasons and data.restart_required
  InvalidInput recovery_failed  new-repo pending-rebase recovery failed; inspect
                     data.reasons, resolve the failure, rerun config reload
  InvalidInput shown_required  use a CLI that sends the displayed flags
  InvalidInput config_not_applied  run config reload before config relax
  NotTty             hand the command to a human
  NotConfirmed       report; human reruns (plan_changed: rerun it yourself once)
  Conflict (publish) fix detail.conflicts in detail.repo, rerun the same publish
  Conflict sync_conflict  cd ~ && git-strata sync --session S --repo R --resolved PATH
                          (or --keep PATH) for every reported path,
                          using detail.target.head and detail.generation
                     partial: detail.conflicts has only remaining paths;
                     repeat detail.resolved/kept with the same flags and bytes,
                     plus new resolutions and the same target/generation
  Conflict assigned  another session owns the path; do not retry
  NoMatch / no_batch checkpoint the paths, then publish
  NoSuchSession      cd into a workspace or pass --session
  NoSuchRepo not_in_session  run detail.fix (git-strata add --session S --repo R)
  InvalidInput siblings_missing  publish checks need sibling repos: run detail.fix
  AmbiguousMatch     use a candidate ID
  Dirty              mark done and report unpublished work; never run rm --discard
  Dirty snapshot_incomplete  report it; never edit a sibling
  CheckFailed        fix the code, checkpoint, publish again
  OpenFiles caller_cwd  run detail.fix outside the workspace; it preserves request flags
  OpenFiles cwd_holders  cd holders out, or explicitly use --allow-cwd-holders
  OpenFiles (other)   I check the holders and retry once the paths are free
  NoSuchSession stale_cwd  cd back to the live workspace path in detail.fix
  Busy client_timeout  request not dispatched or read-only; back off before retrying
  Unknown client_timeout  request sent; inspect status, never replay, gc or rm
  NoCommit           I check the chain. Only an Equal push returns noop.
  HeadMoved (sync)    read the fresh report; re-resolve with its target/generation
                     (or --keep after review); at most five retries
  HeadMoved (other)   re-read status; do not loop
  sync waiting       retry only installing/publishing waits (30 s, at most five)
                     dependency waits/source_only include deps.state and a matching
                     pending proposal when present; only waiting_human with
                     that proposal gets deps.fix. Relay the state/proposal/fix
                     and stop for waiting_human, own_change or drift
  sync not_following following:false, no upstream fix; ignore behind and only
                     acknowledge named workspace conflicts
  PushRefused        report the remote's words to the human
  Unknown            outcome uncertain: do not retry, gc or rm; tell the human
  Corrupt            stop; tell the human
  PortInUse foreign  run detail.fix (session ports --reassign), then rerun
  PortInUse already_running  this workspace's server is up: reuse it
";
const HEADLESS: &str = "HEADLESS FLOW (no human needed)
  git-strata daemon status                       # data.running
  git-strata new PROJ-1 --repo web --repo api    # data.manifest.id, .repos.<repo>.path
  cd <data.manifest.repos.web.path>              # edit files there
  git-strata add --repo front                    # only if another repo is needed later
  git-strata checkpoint -m \"what changed\"
  git-strata diff
  cd ~
  git-strata publish --from <id>:src/a.ts --from <id>:src/b.ts
  # a full publish closes the session; otherwise read data.auto_close
";
const SYNC_ACK: &str = "SYNC ACKNOWLEDGEMENT
  retained_generated lists the path, matching pattern, target and time kept.
  Regenerate against the new base with all required inputs, verify the output,
  then run the repo's fix. For review_required, check older kept files first.
  Legacy-only: every named path is in ws.conflicts, none in the saved report.
  cd ~ && git-strata sync --session S --repo R --resolved PATH (or --keep PATH)
  clears only those markers,
  even behind/diverged or with a separate report. No binding or move; the
  separate report remains. Non-following repos also allow named acknowledgement.
  Reply: {result:conflicts_cleared, following:true|false, resolved:[...], kept:[...]}
  Mixing legacy-only and report paths in a bound call is resolved_unrelated;
  use two calls. Partial conflict choices are not saved for automatic reuse.
";

pub const TOP: &str = "OUTPUT
  stdout JSON, stderr notices. Exit 0/1.

PATHS
  Config/pins/socket: ~/Library/Application Support/git-strata/ ($HOME only).
  Data root: [paths].root (default ~/.strata).
  Workspaces: <root>/sessions/<session-id>/<repo>/

DAEMON
  Busy daemon_down: only humans start/stop the daemon.
  Offline: status, ls, doctor, skill, grep, files, diff, history,
  deps list, daemon status, handoff; repeated checkpoint --tool-call ID; leased session ports/exec.

GATES
  push/pushing publish, rm --discard, deps approve, config relax, resolve/chain:
  TTY/confirmation rules: git-strata help gate. No flag, env or config skips
  the gate; faking a TTY is a bypass.
  Without a TTY: NotTty; stop and give the human the exact command.

HEADLESS FLOW
  new --repo R; edit; checkpoint -m TEXT; diff; publish --from S:PATH.
  A full publish closes the session; otherwise read data.auto_close, which says what is left.
  Sync outside: cd ~ && git-strata sync --session S; then cd back.
  Do not use git push.

ERRORS
  Busy: back off. NotTty/NotConfirmed: give the command to the human.
  Conflict: resolve reported paths. Dirty: mark done and report unpublished work.
  OpenFiles caller_cwd/cwd_holders: cd out or follow detail.fix.
  NoSuchSession stale_cwd: cd back to the live workspace path.
  client_timeout: Busy means read/unsent; Unknown means sent, inspect status.
  Unknown: do not retry/gc/rm; inspect status and tell the human.
  Corrupt: stop and tell the human.

TOPICS
  git-strata help gate | push-guards | errors | errors-publish | output | headless
    | sync-ack | <command...>
";

// Base safety lives in the publish error topic to keep command help bounded.
macro_rules! publish_base_text {
    () => {
        "BASE SAFETY
  A batch's workspace base must be in the publish target B or on main_tip.
  base_not_on_main: follow detail.fix. It says to wait if a push replaced the
  base commit; else ask the human to push/recover the base commits first.
  Dependency approval never drops parked base commits.
  HeadMoved baseline_moved: run the literal publish command in detail.fix
  to take fresh checkpoints after a baseline move.

"
    };
}

pub const NEW: &str = "Create a session of workspaces (APFS clones of base snapshots).

--repo R (repeatable, or R1,R2): the session gets workspaces for these repos
only, all tracked. This is the fast form; agents should use it. Repos that link
to a sibling by relative path (../other) need that sibling too: pass it, or add
it later with `git-strata add --repo other`.

--repos A,B (no --repo): every repo in config.toml gets a workspace, because
sibling repos link to each other by relative path; A,B are the tracked ones.
Only tracked repos are watched, checkpointed and published. Untracked siblings
are pinned at their base; do not edit them (an edit there is never checkpointed,
and makes `rm` return Dirty with detail.untracked_repos).

The session records which AI agent created it (data.manifest.agent; status and
the GUI show it): --agent NAME, else STRATA_AGENT, else detected from the shell
(Claude Code -> claude-code, Codex -> codex, Cursor -> cursor-agent). An agent
that is none of these should `export STRATA_AGENT=<name>` (1-64 of
[A-Za-z0-9._-], starting with a letter or digit) before running `new`.";

pub const NEW_AFTER: &str = "EXAMPLES
  git-strata new PROJ-123 --repo api                  # one workspace
  git-strata new PROJ-123 --repo web --repo api
  git-strata new PROJ-123 --repo web --no-seed-caches # skip the build caches
  git-strata new --ticket PROJ-123 --repos tool       # every repo, tool tracked
  STRATA_AGENT=aider git-strata new PROJ-123 --repo web

DATA
  {manifest:{id, ticket?, agent?, root, repos:{<repo>:{base, head, path, tracked}}}, warnings:[]}
  warnings may hold {kind:AgentNotRecorded, agent, reason:daemon_too_old}: the
  running daemon predates agent recording; the session was created without it.
  Use data.manifest.id as SESSION and data.manifest.repos.<repo>.path as the cwd.

WAITING
  A busy repo's due fetch is skipped (warnings: {kind:FetchSkipped, repo,
  holder, holder_session, last_fetch_at}). A Busy lock_wait with
  detail.retry_safe (nothing created) is sent again, 1 s backing off to 10 s,
  until --timeout SECS (default 600, 0: unlimited) runs out; then new fails
  with it plus detail.retries. Holder lines go to stderr only on a TTY or with
  --progress. Once the session exists, follow-up steps can still wait behind
  the current repo-lock holder. If new is cut off, check `git-strata ls` for
  the ticket before running it again.

ERRORS
  InvalidInput repos       neither --repo nor --repos given, or an empty name
  InvalidInput repo_flags  --repo and --repos both given
  InvalidInput ticket      ticket given both positionally and with --ticket
  InvalidInput agent       --agent or STRATA_AGENT is not a valid agent name (nothing created)
  NoSuchRepo               a repo name is not in config.toml
  NoSuchBranch             a repo has no origin/<default_branch> tip (the session's repos are fetched)
  Busy lock_wait           with retry_safe: retries spent (detail.retries, waited_ms); rerun
  Busy daemon_down         tell the human (they run `git-strata daemon start`)
";

pub const ADD_AFTER: &str =
    "Gives an existing (active) session workspaces for more repos, tracked, built
as `new` builds them (base snapshot, worktree, pin, caches, seed files). The
seed_caches come along even if the session was made with --no-seed-caches.

EXAMPLES
  git-strata add --repo front                     # the session of the cwd
  git-strata add --session PROJ-123 --repo front --repo admin

A command that names a repo the session lacks fails NoSuchRepo with
detail.reason not_in_session and detail.fix: this command.

DATA {session, added:{<repo>:{base, head, path, tracked}}, already:{...}, warnings:[]}
  A repo already in the session is listed in already and left as it is.

WAITING
  As for new: a busy repo's due fetch is skipped (warnings: FetchSkipped), and
  a Busy lock_wait with detail.retry_safe (nothing changed) is sent again for
  --timeout SECS (default 600, 0: unlimited).

ERRORS
  InvalidInput repos       no --repo given
  InvalidInput lifecycle   the session is not active
  NoSuchRepo               a repo is not in config.toml
  NoSuchSession            no such session (or the cwd is not in one: pass --session)
  Exists add_leftover      a leftover from an earlier failed add is in the way;
                           detail.path names it (`git-strata rm` of the session clears it)
  Any other error while building: nothing was recorded and the session is as it
  was; detail.op is \"add\" and detail.kept lists the partial directories left
  under the session root (`git-strata rm` of the session retires them).
";

pub const SYNC_AFTER: &str =
    "Run moving sync outside the workspace: cd ~ && git-strata sync --session S.
Then cd back to the workspace path. --check and --hook may run inside.
Caller cwd is refused even when up to date, non-following or acknowledging
conflicts. --allow-cwd accepts your own stale cwd; --allow-cwd-holders accepts
others. Neither bypasses dependency-file or mapped-file protections.

If retained_generated is present, regenerate against the new base and verify
the output, then run the repo's fix with --resolved PATH for each file.
Plain sync leaves those files pending. See git-strata help sync-ack.

Default total deadline: 600 s (client policy; a cold install can take longer).
--timeout SECS overrides GIT_STRATA_TIMEOUT; 0 means unlimited. --hook keeps
its five-second budget and ignores both. --progress writes stderr notes.
Unknown client_timeout: the write may still run; inspect status and do not
retry, gc, or rm. Busy client_timeout: nothing changed; back off before retry.
";

pub const STATUS_AFTER: &str =
    "Default total deadline: 30 s, or 120 s with --all. --timeout SECS overrides
GIT_STRATA_TIMEOUT; 0 means unlimited. Busy client_timeout: back off before
retrying; it never triggers a local fallback. --progress writes stderr notes.

EXAMPLES
  git-strata status                  # the session of the cwd
  git-strata status --session PROJ-123
  git-strata status --all            # {sessions:[...]}
  git-strata status --brief          # store only: no drift/seeds/mirrors/old trees

A workspace with health Unknown carries choices [\"abandon\",\"accept\"]: a move
stopped midway; that is the human's `git-strata resolve`. Works without the daemon.
--session or --repo with --all is InvalidInput both_selectors.
";

pub const SKILL_AFTER: &str = "EXAMPLES
  git-strata skill status --json
  git-strata skill install
  git-strata skill install --agent claude-code --agent cc-switch
  git-strata skill update
  git-strata skill auto-update off
  git-strata skill show reference.md

LOCAL ONLY
  No daemon or network required. The installed app refreshes existing global
  copies by default. Only install creates missing copies. Links stay links.
  State: ~/.agents/.git-strata-skill.json. Use auto-update on to opt back in.
  Update and install back up unknown or modified copies before replacing them.
  Show prints the embedded file. Other successes and all errors use JSON.
";

pub const SKILL_INSTALL_AFTER: &str =
    "The default is ~/.agents/skills/git-strata (agents). Use the location ids
from skill status for independent copies, e.g. claude-code, gemini or cc-switch.
Only the selected locations are touched. Git-strata never replaces a symlink.
";

pub const DOCTOR_AFTER: &str =
    "Looks and reports; changes nothing. It never starts the daemon, fetches,
runs gc, repairs or publishes. Works without the daemon.

EXAMPLES
  git-strata doctor --session PROJ-123   # what did not pass there, the worst first
  git-strata doctor                      # the same for every session and repo
  git-strata doctor --repo tool --json   # every check and the whole timing record

DATA {healthy, summary, scope, checks, omitted, timing, elapsed_ms}
  checks[]: {object, check, status, reason, evidence, next}
    status  pass | warn (waits for someone) | fail (broken) | unchecked
    unchecked was not looked at: blocked_by names the check in the way, or
            timeout_ms is the time it had. It is never a pass.
    next    {by, run, note}; run is null when no command does it. by is
            agent: run it; session_agent: it changes the session it names,
            so run it only if that session is yours; human: hand it over.
  healthy: every check passed. A session_idle (behind because nobody uses it)
  makes it false too, though nothing is wrong. ok: doctor itself ran.
  Without --json at most 20 checks are listed; omitted counts the rest.
  Evidence hides the home directory, and of a URL everything but the host.

OBJECTS config, daemon, store, memory, skill, publish:N, proposal:N, repo:R, session:S,
  workspace:S/R. With --session or --repo the two reads of the whole store
  (store/integrity, store/leftovers) are left out.
  I check the memory root locally. I check individual editions only for
  a named repo or the tracked repos of a named active session.

TIMING  where the daemon's recent work (10 min) spent its time: lock_wait,
  scan, clone, hash, store_tx, check, git_op. Stages nest: they do not add up.

--timeout SECS is the time for all checks (default 30, 0 unlimited); one object
gets at most a third of it.
ERRORS NoSuchSession, AmbiguousMatch, NoSuchRepo (also not_in_session).
";

pub const LS_AFTER: &str = "EXAMPLES
  git-strata ls                      # {sessions:[{id,ticket,state,created,repos,phase?}]}
  git-strata ls --table              # ID TICKET STATE MARK REPOS CREATED

From the store alone, sorted by id; never stats a workspace or runs git.
Without the daemon (or with one that predates it) the store is read
directly and data.source is \"local\". With --table a success prints only
the table; an error is still the JSON envelope.
";

pub const CHECKPOINT_AFTER: &str = "EXAMPLES
  git-strata checkpoint -m \"parse config first\"
  git-strata checkpoint -m \"only these\" --path src/a.ts --path ../api/x.php
  git-strata checkpoint --tool-call       # hook mode: hook JSON on stdin

Each path goes to the session repo whose workspace holds it; paths outside the
session are skipped (stderr). No paths: every tracked repo is scanned.
-m with nothing changed returns the latest checkpoint, unless its message is
strata's own (snapshot <id>, merge of <session>). --tool-call ID is idempotent per
(session, repo, ID).
DATA {checkpoints:[...]}, one per repo recorded.
ERRORS InvalidInput checkpoint_reason (give exactly one of --tool-call / -m),
NoSuchSession (cwd is not in a workspace: cd there or pass --session).
";

pub const RESTORE_AFTER: &str = "EXAMPLES
  git-strata restore 42                # whole workspace back to checkpoint 42
  git-strata restore 42 src/a.ts       # only these paths

DATA {checkpoint, session}. ERRORS NoSuchCheckpoint, NoSuchSession.
";

pub const GREP_AFTER: &str = "EXAMPLES
  git-strata grep 'TODO'                       # this session
  git-strata grep 'fn main' --all              # every live session

No hits is ok with \"hits\": []. Binary or oversized files are listed in
data.skipped. Works without the daemon. There is no separate search command:
grep searches content, files lists paths.
";

pub const FILES_AFTER: &str = "EXAMPLES
  git-strata files                     # every file of this session
  git-strata files 'src/**/*.ts' --session PROJ-123

DATA {paths:[{session, repo, path}]}. Works without the daemon.
";

pub const DIFF_AFTER: &str = "EXAMPLES
  git-strata diff                                   # this session vs its base (= --base)
  git-strata diff --session PROJ-123
  git-strata diff --between s-aaaa1111 s-bbbb2222 --repo web

Shows current workspace content, checkpointed or not. Binary / >64 MiB entries
carry code Binary / TooLarge instead of a preview; the call stays ok.
With --session S and no --repo outside a workspace, the one repo of S with
changes or checkpoints is picked (data.repo; null when none). Several such
repos is InvalidInput reason repo with detail.candidates; pass --repo.
Works without the daemon. Two modes together is InvalidInput diff_mode.
";

pub const DEPS_AFTER: &str = concat!(
    "EXAMPLES
  cd ~ && git-strata deps propose --session S --repo R --switch
  git-strata deps list
  git-strata deps approve <ID>         # HUMAN ONLY (TTY + prompt)

propose --switch moves only this session after changing install inputs. Run
outside its workspace, then cd back to the workspace path after moving. From
inside, --allow-cwd accepts your own PID chain's stale cwd; cd back afterward.
Check data.switched.kind. For skipped with code OpenFiles, inspect detail.reason:
  cwd_holders: your own shell/parent needs --allow-cwd; other holders must cd
    out, or --allow-cwd-holders accepts their stale cwd too.
  Other OpenFiles: a process holds deps files; stop it only if you started it,
    then rerun. Neither cwd flag bypasses file or mapping protections.\n",
    gate_brief!("deps approve always needs a TTY + Touch ID; propose does not.")
);

pub const PUBLISH: &str =
    "Checkpoint and publish the selected paths. A later failure keeps earlier commits.";

pub const PUBLISH_AFTER: &str = concat!(
    "EXAMPLES
  git-strata publish --from s-k3q7xm2a:src/a.ts --from s-k3q7xm2a:src

Agents always pass --from SESSION:PATH (repo path, or a directory). Without
--from it is interactive on a TTY and InvalidInput no_batch otherwise.
In zsh write \"${S}:path\", not \"$S:path\" ($S:t, $S:h, ... are modifiers).

--FROM PATHS
  PATH is relative to the repo root, with no repo prefix:
  api/app/x.php in session S is --from S:app/x.php. The repo is the
  workspace that has PATH (on disk or in its base). When several do, the one
  whose checkpoints in S changed PATH is taken. To name the repo outright:
  --from S:REPO:PATH, e.g. S:admin:src/a.ts.
  The text between the first and second ':' is REPO only when it is one of
  S's repos; otherwise all after the first ':' is PATH (so a PATH that
  starts with <repo>: is written S:<repo>:<repo>:...).
  Path errors come before any TTY check and send nothing:
  InvalidInput from_syntax: no ':', empty session, not a repo path
  InvalidInput from_repo_prefix: PATH starts with a repo name; rerun with
    error.detail.expected
  InvalidInput from_path: no workspace has PATH (detail.repos), or
    S:REPO:PATH and REPO's workspace lacks it
  AmbiguousMatch from_repo: several have it and not exactly one changed it
    (detail.candidates, changed_in); rerun with one of detail.expected
    (S:REPO:PATH)

DURATION
  Wait for the JSON reply through checks, commit, push and rebase. Remote
  hooks get 120 s (then Unknown push_unknown). Do not interrupt or rerun.

RELEASE BUILDS
  After the push, git pull --ff-only in the main checkout, verify that HEAD
  equals data.commits.<repo>, and build there. See README.md.

DATA
  {commits:{<repo>:oid}, message_source:{<repo>:flag|checkpoints|legacy}, checks_ran, waiting:[], pushes:[{repo, outcome}],
   already_published:[{repo, publish, commit, push}], closed, auto_close:{closed, reasons[], sessions}}

CONFLICT LOOP (no human needed unless reason is assigned)
  1. ok false, error.code Conflict: error.detail.repo conflicted (nothing
     committed there), error.detail.conflicts lists paths and hunks;
     data.commits / data.pushes hold repos that already landed.
  2. Fix those paths in that repo's workspace.
  3. Rerun the SAME publish command, until no repo conflicts. Landed paths
     show up in data.already_published and are not committed again.

Other errors: git-strata help errors-publish
Review before publishing (--prepare, --plan): git-strata help publish-plans

",
    gate_brief!(
        "batch repos with publish.push = true that need confirmation and have work to commit (TTY + Touch ID)."
    ),
    "\nDo not use git push. Full rules: git-strata help push-guards\n"
);

pub const PUBLISH_STATUS_AFTER: &str = "EXAMPLE
  git-strata publish status plan-k3q7xm2a

data is the plan with data.state (not_started, running, partial, done,
unknown), data.validity ({ok, problems}, or null when nothing is left to run)
and, per repo, execution: {state, publish, commit, push, attempts, steps,
stopped, claimed, updated}.

execution.state is one of
  not_started           a run may start the repo
  running               a run has it now
  committed             done: the repo does not push
  committed_not_pushed  the run ended before its push: git-strata push REPO
  pushed                done
  rejected              committed, and the remote refused the push
  unknown               a run ended and nothing proves what it did
execution.stopped is Dropped when a human took the commit off the chain: there is
nothing to push then.
execution.steps has commit, ref, push, rebase and auto_close, each not_requested,
not_started, running, done, rejected, waiting or unknown. The daemon catches up
on a rebase or auto_close that is waiting.

Fetches nothing and starts nothing. No TTY or confirmation.
Making and running a plan: git-strata help publish-plans
";

pub const PUSH: &str = "Push a repo's publish chain to origin.

Pushes refs/strata/publish/<branch> to origin's <branch> (publish.branch).
Only run it when the human asked for a push.";

pub const PUSH_AFTER: &str = concat!(
    "EXAMPLE
  git-strata push tool

RESULT
  Pushed  -> ok, data {kind:\"Pushed\", commit, replayed, rebases, warnings}
  Refused -> PushRefused (message has the remote's words); report to the human
  unknown -> Unknown (push_unknown; a kept staging dir is in detail.scene when
             given); do not retry, gc or rm; `daemon status` lists it as UnknownPush
  Equal   -> ok, data.status = \"noop\" (exit 0, nothing sent)
  no chain or chain behind origin -> NoCommit (exit 1)
  CheckoutCommits in data.warnings lists the count and up to five SHAs
  on the checkout branch outside the chain. Only the publish chain is pushed.
  unknown repo -> NoSuchRepo

ORIGIN MOVED (repos that need no confirmation)
  push fetches origin first. When origin gained commits the chain does not
  have (chain_diverged), it replays the unpushed commits onto origin's tip
  (like `chain --accept-origin replay`), reruns the repo's checks on the new
  tip, moves chain and anchor, rebases sessions that sat on a replayed commit,
  and pushes once as a fast-forward. data.replayed = {from, to, onto, commits,
  checks_ran} (null when nothing was replayed). Never forced, never retried.
  Conflict replay_conflict -> nothing written, nothing pushed; detail.commit
             is the commit that did not apply onto detail.origin. Fix it in a
             session (or hand `git-strata chain` to the human)
  CheckFailed -> checks failed on the replayed tip; nothing written or pushed
  InvalidInput replay_deps_unsealed -> the deps set for the replayed tree is
             not built; open a session (`new`) on the repo, then push again
  InvalidInput chain_rewound -> origin dropped pushed commits: human only
             (`git-strata chain`); push never replays a rewound chain
  InvalidInput siblings_missing -> the replay's checks need sibling repos
             (check_siblings) that could not be supplied; nothing written or
             pushed. Follow detail.missing[].next, then push again
  A repo that needs confirmation is never replayed by push: its push sends
  only a chain that leads origin; diverged is NoCommit, the human runs chain.

",
    gate_brief!("when this repo needs confirmation (TTY + Touch ID)."),
    "\nDo not use git push. Full rules: git-strata help push-guards\n"
);

pub const ASSIGN_AFTER: &str = "EXAMPLE
  git-strata assign --file src/a.ts --session s-k3q7xm2a

Decides which session resolves a conflicted path. Other sessions then get
Conflict with reason assigned for that path and must not retry.
";

pub const MARK_AFTER: &str = "EXAMPLES
  git-strata mark --session s-k3q7xm2a done --note \"what landed and what is left\"
  git-strata mark --session s-k3q7xm2a active

A full publish closes its session by itself. When it stays open, the reply says
why. A done session, marked by anyone, is closed by the daemon on a later publish
or push of its repos once everything has landed, unless one of its repos has
publish.auto_close = false or a fork can still be merged into it: its workspace
goes to the trash (recoverable until trash gc) and its checkpoints stay. To keep a
session, mark it active: that clears the mark, note and attribution. The mark
command itself changes no files, checkpoints or lifecycle. Only Active/Unknown
sessions may be marked. No TTY or confirmation.
Requires the daemon feature session.mark; an older daemon returns Unsupported
with reason daemon_too_old. Notes are 1–2000 UTF-8 bytes; tab and newline are
allowed, other characters below 0x20 are refused. Active takes no note.
--agent uses the same detection as new; P1 stores setter kind only.
";

pub const RM_AFTER: &str = concat!(
    "EXAMPLES
  git-strata mark --session s-k3q7xm2a done      # the daemon's fallback after a publish
  git-strata rm --session s-k3q7xm2a              # human removal / existing automation
  git-strata rm --session s-k3q7xm2a --discard    # HUMAN ONLY (TTY + prompt)

Agents finish with publish: a fully landed session closes itself. Publish from `cd ~`.
Read `data.auto_close.sessions[<your session id>]`
(`data.closed` is the whole group's and never counts other sessions the push
re-judged). If its `closed` is `true` the session is gone: there is nothing
to mark or remove; stay out of its path. Otherwise `reasons[0]` says why it
stayed open:
- `disabled`: the daemon neither closes nor marks for this repo set; mark
  done and remove by hand as before (`mark done`, then
  `git-strata rm --session S` when finished).
- `unpublished`: publish the listed paths (or `mark active` and keep
  working). If `detail.regenerable` lists some of them, those are build
  output by the repo's rule and your own `git-strata rm --session S` lets
  them go. If `detail.landing.<repo>.historical` lists some, they hold an
  older publish's content, not main's: publish them if the revert is meant.
  If `detail.landing.<repo>.why_none` is `no_built_base`, the paths are
  published but the judge cannot prove it: run `git-strata rm --session S`
  yourself (it refuses `Dirty`, so it is safe). If it is `no_landed_publish`
  with `published: true`, they landed as a replayed copy: run
  `git-strata sync --session S`, then `git-strata rm --session S`.
- For `open_files` I check the PIDs, commands and paths in `detail.open`.
  I leave any decision to stop a process to a human and run
  `git-strata rm --session S` once the paths are free.
- `changed_during_remove`: wait until your tools are idle, then
  `git-strata rm --session S`.
- `not_pushed`, `push_refused`: `detail.repo` may be another repo than the
  one you just published, and an earlier publish of yours may be what is
  waiting (`detail.outstanding` lists them all). If `detail.on_chain` is
  `true`, hand the push to the human; the next push of that repo closes the
  session, and `git-strata rm --session S` is the fallback if it stays
  listed. If it is `false`, no push lands that commit: tell the human if it
  was meant to land and run `git-strata rm --session S` when done.
- `not_merged`: the repo publishes to another branch than its default, in
  this call or an earlier one: the daemon never closes such a session; run
  `git-strata rm --session S` yourself when done and tell the human the
  merge is theirs.
- `kept_trees` with every `changed` false: run `git-strata rm --session S`
  when you are done.
- `embedded_repo`: `detail.embedded_repos` names a nested git repository no
  publish covers: move out what you need, then `git-strata rm --session S`,
  which takes it to the trash.
- `assigned`: `detail.assigned` lists every path, by repo: publish them, or
  tell the human to assign them to another session (for a repo that is not
  one of this session's, only the human can).
- `deps_pending` with `detail.own` true and `detail.state`
  `awaiting_publish`: your own deps draft never landed: publish its install
  inputs if you meant the change (a repo with `detail.tracked` false cannot
  be published); no command cancels a draft, so if you dropped the change,
  run `git-strata rm --session S` when you are done.
- `conflicts` with `detail.report` true: your `sync` left a conflict:
  `cd ~ && git-strata sync --session S --repo <detail.repo>` reports it
  again; resolve it as that says, or run `git-strata rm --session S` if you
  no longer want the sync.
- `plan_pending`: publish plan `detail.plan` names this session and has not
  published `detail.repos`. With `detail.state` `not_started`, run
  `git-strata publish --plan <detail.plan>` (a `NotTty` goes to the human); if
  nobody wants that plan any more, run `git-strata rm --session S`. With
  `running`, another call is at it. With `unknown`, tell the human.
- `busy`: another operation had the session, nothing was judged or marked;
  run `git-strata rm --session S` when it is done, or publish again.
- `extended`: a repo was added to this session while this call ran: nothing
  was judged or marked and the session is yours, so publish the new work
  when it is ready.
- anything else: tell the human.

If `mark.written` is `false` and `mark.skipped` is not `unchanged`, these
reasons are in this reply only: act on them now. Never `rm --discard`.
Resume work with mark active. A Dirty refusal means mark done and report what
remains; never run rm --discard or seek a bypass.

For an OpenFiles refusal I check `error.detail.open` by PID. If an
interactive shell holds only its cwd, I leave that directory in the shell.
`--discard` cannot bypass this guard.

Dirty: rm refused and nothing was removed; the session is still Active and
listed by `git-strata ls` (detail.removed = false, detail.lifecycle). The
message names up to 5 unpublished paths per repo. A file whose exact bytes and
mode are in a publish of this session that origin already has does not count,
even while the session waits on a deps proposal. detail.repos lists the rest
per repo, detail.landed counts what was skipped, detail.untracked_repos names
edited untracked siblings, detail.unresolved lists interrupted scenes.
detail.reason = changed_during_remove: files changed while rm ran; retry.
Paths matching the repo's pinned rm.regenerable (Modified/Added/Untracked, not
install inputs, tracked healthy repos only) do not block: they are
checkpointed and listed in data.regenerable (detail.regenerable on Dirty).
Publish the work, or hand `rm --discard` to the human. Never rm after an
Unknown outcome. `git-strata status --session <sid>` shows the last rm outcome.

Ctrl-C before the request is sent: nothing happened. After it is sent: the
daemon finishes the rm on its own (it may still be refused); check
`git-strata status --session <sid>`.

",
    gate_brief!("rm --discard always needs a TTY + Touch ID."),
    "\nrm --discard --no-trash (human only, TTY) also queues the session's directories\nfor deletion at once instead of keeping them in the trash for 1 h; not recoverable.\n"
);

pub const GC_AFTER: &str = "Removes old bases and leftovers of removed sessions, and empties
<root>/store/trash of entries older than 1 h that no session, workspace,
deps staging, move intent, alternates file or worktree link names (refused
entries stay). The daemon only renames eligible entries into
store/trash-purge (so the command returns at once) and deletes them in the
background without holding any lock; `daemon status` shows `purge`
{pending_entries, files_removed, stuck[]}, and a restart carries on. A gc
that finds another one running answers Busy. Skipped / refused / stuck items
are printed on stderr; data is {}. Do not run it after an Unknown outcome.

--purge-now (plain gc only) skips the 1 h floor; entries still named by a
session, workspace, move intent or git link stay.

--store also runs the store-wide gc (opt-in; never automatic): rows of
sessions removed more than 30 days ago (their checkpoints can no longer be
restored), records of snapshots released and publish plans expired more than 30
days ago, decided deps proposals, closed deps attempts, old gc records, blobs
nothing kept references, store/tmp leftovers older than 1 h, the same trash rule
as above, and a budgeted (2 GiB) blob integrity scan. Sessions that a running or
Unknown publish names, or that a snapshot still pins, are kept. Of a session
already archived (`git-strata archive`) only the blobs go; the archive files
stay. data is {store: report}; corrupt blobs are listed, never deleted.
--store --dry-run changes nothing: data is {dry_run: true, preview:
{keep_secs, floor_secs, sessions[], snapshots, plans, proposals, attempts,
gc_runs, blobs, blob_bytes, trash_eligible, trash_young, trash_refused[]}}, an
upper bound of what --store would reclaim now. Run it first.
";

pub const DU_AFTER: &str =
    "Read-only. Answers from the daemon's size cache in about a second; every
figure has as_of (when its measurement finished) and stale/pending counts.
Units not fresh (missing, inode/mtime changed, or older than 10 min for tmp,
sessions and dot-dirs, 7 days for bases/deps snapshots and blob shards) are
re-sized in the background. store.db* is sized every call. Trash is sized only
by --refresh; what rm and gc put there keeps a size that was still fresh.
Entries without one count as unmeasured, not pending, and no figure includes
them. --refresh re-sizes everything in the background; poll `du` until
scan.running is false, then scan.last_full.started at or after your request
confirms the sweep. scan.running stays true while a refresh is owed, also
while an update, restart or move holds the scan back (scan.paused is true
then). A cancel or a daemon restart ends the scan without that sweep. Needs
the daemon (Busy daemon_down otherwise).
With daemon 0.3.7 or later (`git-strata daemon status` shows its version):
a plain poll reports scan as it was before that poll queued stale units, so
a finished sweep reads complete; for 2 min after a sweep ends plain polls
queue no stale unit (never-measured ones still go), so scan.running reads
false then; and scan.last_full.started at or after your request alone also
confirms the sweep, whatever scan.running says: that reply's figures
include it. Daemons before 0.3.7
read the figures before scan, so a sweep can finish in between: once a reply
shows the sweep complete, run `du` once more for figures that include it.

FIGURES (bytes)
  logical    sum of file lengths (what `ls -l` adds up)
  allocated  blocks each file has, shared clone extents counted once per file
  private    blocks only that file owns (APFS private size, clone-aware);
             the physical cost of a unit is between private and allocated
  shared     allocated - private
  exact      false when the volume gives no private size (private = allocated)

DATA
  {root, now, total, store{all, db, blobs, tmp, other, trash{..., entries,
   eligible{entries, reclaim_min, reclaim_max}, young, floor_secs, gc}},
   bases{all, repos}, deps{all, repos}, sessions{all, list[{session, savings}]},
   savings{live, cumulative}, scan{running, paused, started, active, done,
   queued, full, failed, unresolved, last_full}, took_ms}
  scan.active: units being measured now. scan.failed: every failed
  measurement; scan.unresolved: one {unit, error, at} per unit whose last
  measurement failed, until it is measured or confirmed gone. A --refresh
  sweep counts such a unit as done with that error; plain reads retry it
  10 min after the failure, so they never keep scan.running true.
  savings.live: logical - private of live sessions. savings.cumulative: from
  sessions created/removed since `since`; earlier sessions are unknown.
  trash.eligible is what `git-strata gc` would try to delete (it may still
  refuse referenced entries); reclaim_min/max cover its measured entries.

EXAMPLES
  git-strata du             # cached figures, queue what is stale
  git-strata du --refresh   # full background recompute
";

pub const DAEMON_AFTER: &str =
    "start/stop: HUMAN ONLY. Agents never run them (or launchctl); on daemon_down
they tell the human. Both act only when HOME is the login user's home (D38).

INSTALL
  The per-user LaunchAgent is ~/Library/LaunchAgents/com.gwd.git-stratad.plist
  (Label com.gwd.git-stratad, ProgramArguments the git-stratad binary, RunAtLoad,
  KeepAlive.SuccessfulExit false, LimitLoadToSessionType Aqua, PATH ~/.bun/bin:/opt/homebrew/bin:
  /usr/local/bin:/usr/bin:/bin, StandardErrorPath ~/Library/Application
  Support/git-strata/daemon.err.log). The CLI does not write it; the human
  can print it with `git-stratad --print-plist [ABSOLUTE_BIN]`.

EXAMPLES
  git-strata daemon status   # {running, socket, session?, holders, unknown_publishes,
                            #  alerts, alerts_at, pins_meta, config?:{generation,hash,loaded_at,last_attempt,
                            #                   restart_required}}
  git-strata daemon start    # bootstrap if unloaded, kickstart without -k if loaded
                            # and stopped, {already:true} if enabled and running
  git-strata daemon stop     # bootout, then wait up to 10 s for explicit absence

config is copied when the daemon returns it; absent when down or omitted by an
older daemon. generation/hash/loaded_at describe the active catalog. last_attempt
is null before any reload attempt, then the report plus at and a rejection reason
when present; restart_required lists restart-only fields from that attempt.
activity, busy, volume, scan, version, pid and started are copied the same way
(feature daemon_status.activity): work in flight, Busy replies of the last 10
min, free/size bytes of the volume holding paths.root (store, sessions; with
path, mount and name under feature daemon_status.volume_name), size-scan counts,
the daemon's identity. draining, inflight and store_schema are copied when
reported (feature daemon.drain). handover reports the target worker, parked
requests and outstanding work when the daemon advertises daemon.handover.
store_writer {op, since, elapsed_ms, waiting} names the store write that commands
may be waiting for (feature daemon_status.store_writer).
catch_up {idle_after_secs, idle: [{session, repos}]} names the checkouts left
behind main until their session is used again (feature daemon_status.catch_up);
null if the store cannot be read.

After editing config.toml, run `git-strata config reload` and check data.repos.
Restart-only changes and old daemons require an owner restart. start/stop use
launchd, not the socket.
ERRORS InvalidInput no_plist (LaunchAgent not installed: tell the human; do
not write the plist yourself), InvalidInput foreign_home (HOME is not the login
home; nothing done), InvalidInput foreign_agent (the loaded agent comes from
another plist, e.g. one bootstrapped from a temp HOME; nothing done, the
message names the `launchctl bootout` the human can run), Unsupported agent_disabled
(disabled launch agent. Ask the human to open GIT STRATA to finish the update),
Unknown launchctl (launchctl failed or timed out).
";

pub const RESOLVE_AFTER: &str = concat!(
    "HUMAN ONLY. Exactly one of --abandon / --accept (none: InvalidInput
no_choice; both: both_choices). Needs a TTY; on a non-TTY it is NotTty.
Agents: when status shows health Unknown, hand
  git-strata resolve --session S --repo R --abandon|--accept
to the human.\n",
    gate_brief!("resolve always needs a TTY.")
);

pub const CHAIN_AFTER: &str = concat!(
    "HUMAN ONLY. Exactly one of --accept-origin replay|drop / --restore.
Needs a TTY; --restore pushes and may also prompt. publish errors
InvalidInput chain_rewound / chain_diverged mean the human must run this,
except chain_diverged on a repo that needs no confirmation: `git-strata push
REPO` replays it headless (push --help, ORIGIN MOVED).\n",
    gate_brief!("chain always needs a TTY; restore may also prompt.")
);

pub const CONFIG_AFTER: &str = concat!(
    "EXAMPLE (human only)
  git-strata config relax api

Accepts a loosened config.toml into pins.json after the daemon reported
ConfigRelaxPending. InvalidInput not_relaxed: config is not looser than the
pin (nothing to do). NoSuchRepo: unknown repo.

",
    gate_brief!("config relax always needs a TTY + Touch ID.")
);

pub const SESSION_AFTER: &str =
    "Every session workspace (not the main checkout) leases a block of 4 TCP ports
(web, connector, connector_mcp, aux) when it is created, so concurrent dev
servers and tauri-connector instances of different sessions never collide.
Committed config stays untouched: the ports reach the processes as env vars.

EXAMPLES
  git-strata session ports                      # this workspace's ports and env
  git-strata session exec -- bun run dev        # dev server on $PORT
  git-strata session exec --tauri -- bun run tauri:dev
  git-strata session ports --reassign --session S --repo R   # after PortInUse foreign
";

pub const SESSION_PORTS: &str = "A workspace's leased dev ports and the env that hands them out.

Read-only for a workspace that already has a lease (no daemon needed). A
workspace without one (created before leases) gets one from the daemon
(ports_ensure). --all lists every live workspace and never writes; unleased
ones show \"ports\":null,\"reason\":\"unleased\".";

pub const SESSION_PORTS_AFTER: &str = "OUTPUT
  data.leases[]: {session, repo, path, ports{web,connector,connector_mcp,aux},
  env{PORT, STRATA_DEV_PORT, STRATA_CONNECTOR_PORT, STRATA_CONNECTOR_MCP_PORT,
  STRATA_AUX_PORT, STRATA_SESSION, STRATA_REPO, TAURI_CONNECTOR_PROJECT,
  STRATA_TAURI_DEV_CONFIG}, tauri_app_root, check?}
  check (with --check): per role {state: free|ours|foreign|unidentified|
  probe_error, listeners[{pid, command, in_workspace}]}. Advisory only.

--reassign
  Needs exactly one session and repo. Refused with PortInUse already_running
  while a process of this workspace listens on its ports; otherwise the lease
  moves to the next free block (the old ports are not reused right away).
  The daemon moves it only if it is still the lease checked here.

ERRORS
  Busy ports_exhausted   no free block in [dev_ports] range: tell the human
                         (without --reassign: an entry \"ports\":null,
                         \"reason\":\"ports_exhausted\", not an error)
  Busy lease_changed     --reassign: another caller moved the lease since the
                         check; check again and decide afresh
  Unsupported daemon_too_old  the daemon predates leases: tell the human
  Unsupported no_policy  the daemon has no port-allocation policy installed
                         (not about [dev_ports], which is optional): tell
                         the human

EXAMPLES
  git-strata session ports --check
  git-strata session ports --all
";

pub const SESSION_EXEC: &str =
    "Run a command in a workspace with its dev-port env (exec: the command
replaces git-strata; its exit status is the command's).

The env (see `session ports --help`) overrides inherited values. Run from
inside the workspace the command keeps the cwd; from outside every workspace
it runs at the workspace root; from another workspace: InvalidInput
cwd_mismatch. Before running, the 4 ports are checked (--no-check skips).";

pub const SESSION_EXEC_AFTER: &str = "--tauri
  Adds --config '{\"build\":{\"devUrl\":\"http://localhost:<web>\"}}' to tauri dev,
  so the webview loads this workspace's dev server. Accepted launchers:
    tauri dev | cargo tauri dev | npx/bunx/pnpx tauri dev | pnpm exec tauri dev
      (inserted before the first bare --)
    bun run S | pnpm run S | yarn run S | npm run S
      where package.json script S is one plain `[NAME=v ...] [bunx|npx] tauri dev
      [opts]` (no quotes, $, &&, or bare --), or the bare `[bunx|npx] tauri`
      with `dev` right after S (bun run tauri dev, npm run tauri -- dev); no
      bare -- in the caller args (npm: at most one). `run` is required (without
      it the manager may run its own command S); S must not start with -.
      Refused: options
      that select another package (--prefix, --filter, -w, --workspace, --cwd,
      ...) and, for npm, any option before its --.
  Anything else: InvalidInput tauri_launcher; run without --tauri and pass
  --config \"$STRATA_TAURI_DEV_CONFIG\" to tauri dev yourself.

ERRORS (from the port check)
  PortInUse already_running  this workspace already serves on its ports
  PortInUse foreign          run detail.fix (session ports --reassign ...)
  Busy port_unidentified     retry shortly
  Busy port_probe_error      retry
  NoSuchPath                 the command was not found

EXAMPLES
  git-strata session exec -- bun run dev
  git-strata session exec --tauri -- bun run tauri:dev
  git-strata session exec --session PROJ-1 --repo front -- npm run dev
";

pub const HANDOFF_AFTER: &str =
    "Keep large outputs outside workspaces in <root>/handoff/<run_id>/. No daemon
required. Pass paths between agents; publish verdict.json only via handoff verdict.
All commands use the JSON envelope by default (--json is explicit).";

pub const HANDOFF_INIT_AFTER: &str =
    "Requires an existing store. Records the session's workspace paths if available.
First tries handoff prune; pruned lists deleted run IDs. Cleanup failures only
produce a note on stderr. DATA {run_id, handoff_dir, manifest, session, pruned}.
Save run_id for --run, especially outside a workspace or when the session has
several open runs.";

pub const HANDOFF_PATH_AFTER: &str =
    "DATA {run_id, path}. Without --file returns the directory. Files by target:
  run: manifest    step: input, output, verdict, log    review: request, findings, verdict
Without --run use --session or the cwd. For AmbiguousMatch choose a run ID
from detail.candidates. --plain and --json conflict; errors stay JSON (exit 1).
  git-strata handoff path --step implement --create --file output --plain";

pub const HANDOFF_VERDICT_AFTER: &str =
    "Choose --step or --review. Omit --status and --from-file to read data.verdict.
Writes create the directory as needed and update the manifest. Maximum 2048 bytes.
  step: ok, failed, blocked (summary up to 512 bytes, up to 8 artifacts)
  review: approved, changes_requested, blocked (nonnegative finding counts)
  strict review: add --evidence {{ review.evidence }} to --status, or supply
  a complete v2 draft matching the request. An old verdict cannot approve it.
  git-strata handoff verdict --step implement --status ok --summary 'Tests passed'
  git-strata handoff verdict --review 1:code --from-file draft.json";

pub const HANDOFF_PRUNE_AFTER: &str =
    "Requires an existing store. Keeps live sessions, active or uncertain flows and
open runs unless idle over 30 days with no runner. Deletes eligible runs older
than their retention (default 14 days from closure or last activity for stale
opens, or observed session removal if later) OR outside the newest 50 closed
runs. --run ignores --older-than and --keep, not the other checks.
DATA {pruned, would_prune, skipped}. The first two list run IDs; skipped lists
{path, reason}. Preview first: git-strata handoff prune --dry-run";

pub const WEBHOOK_AFTER: &str =
    "Configure destinations under [webhooks.<name>] in config.toml. The daemon
reads credentials and signs each POST. Prefer an absolute secret_file (0600);
secret_env names a variable in the daemon, not your shell. Both commands need
a daemon advertising webhook.emit. Never put secrets in event fields.
";

pub const WEBHOOK_EMIT_AFTER: &str = "EVENTS
  Subscribed by default: flow.waiting_human, flow.failed, flow.parked, flow.completed
  Opt-in: review.blocked, deps.proposal_created, step.completed
  Opt-in: deps.proposal_approved, deps.proposal_rejected, deps.proposal_applied
  webhook.test is reserved for git-strata webhook test NAME.

OUTPUT
  data: {event_id, bytes, clipped, deliveries:[{hook, state, why?}], body?}
  Success means the daemon processed the event, not necessarily delivered it.
  States: queued, deduped, skipped, rate_limited; --sync may also report
  delivered, retrying or rejected. No matches: empty deliveries; no configured
  hooks: also a note on stderr. Only --dry-run includes body.
  The outbox stores the payload. Keep secrets out of all fields and files.

EXAMPLE
  git-strata webhook emit --event flow.waiting_human --gate deps_approve \\
    --action 'git-strata deps approve 612' --event-id rc2-20261218-deps-612
";

pub const FLOW_AFTER: &str =
    "A flow is JSON: <config dir>/flows/NAME.json, then the main checkout's
.git-strata/flows/NAME.json, then repos/branches overrides, then --var/--skip.
Steps run as children with stdin /dev/null and no TTY. I see waiting_human
for a gated command (publish, push, deps approve), a pending proposal at
a deps gate or a blocked review. I give the human error.detail.command
when present and follow error.detail.resume. I can read flow status offline.
";

pub const FLOW_RUN_AFTER: &str = "ORDER
  load, merge, --var/--skip, static checks (F1-F17); --dry-run stops here.
  Then feature checks (flow.lock for locks, flow.queue for --queue,
  webhook.emit for hooks, publish.strict_plan for strict_publish), then
  <root>/handoff/RUN_ID/ with
  flow/resolved.json, the flow lock, the pre-wait, the steps.
  Progress goes to stderr; stdout is one envelope when the runner stops.

OUTCOMES (data always has run_id, state, handoff_dir, step, events)
  completed      ok, exit 0
  waiting_human  NotTty flow_waiting_human: detail {run_id, gate, command, resume}
  parked         Busy flow_parked: detail {cause, fix}; resume explicitly
  failed         flow_step_failed: the step's code (detail.step_error) or
                 CheckFailed; detail {step, exit, log}. Other causes
                 (aborted, corrupt_state: Corrupt, engine_error: Unknown):
                 flow_failed with detail.cause
  canceled       Busy flow_canceled (by git-strata flow cancel)
  SIGINT/SIGTERM park the run (interrupted) and exit 130/143.
  Causes: deps_pending (give the human every detail.commands entry),
  review_blocked (read the round's findings.md), review_rounds_exhausted.

EXAMPLES
  git-strata flow run release --session PROJ-1 --dry-run
  git-strata flow run release --session PROJ-1 --var publish_path=src
  git-strata flow run release --session PROJ-1 --detach --queue --settle-secs 5
  git-strata flow run release --detach --wait-pid 4242 --settle-secs 5

BACKGROUND AND QUEUE
  --detach  returns once the background runner has taken over the run; data
            {run_id, state: queued, pid, log}. After an error with data.run_id
            the run exists: resume or cancel it, do not start another one.
  --queue   waits its turn for the flow's lock, in launch order, instead of
            parking (lock_unavailable). A passed cutoff parks the run
            (cutoff_while_queued). flow status shows data.queues.

PRE-WAIT (after the lock/queue slot, before step 1; runs in the runner)
  --wait-pid PID   wait until PID exits (another process that reuses the PID
                   does not count), then --settle-secs.
  flow `wait_until`: {command, interval_secs=5, settle_secs=0, timeout_secs}
                   poll command until exit 0 stays stable for settle_secs.
  cutoff parks (flow.parked); flow cancel cancels. flow status shows prewait.
";

pub const FLOW_STATUS_AFTER: &str =
    "Reads <root>/handoff/*/flow/run.json directly; works without the daemon.
data.runs: {run_id, flow, state, stale, step, wait, prewait, last_event} per
run, newest first. stale: a queued or running run whose runner is gone; resume
or cancel it. Variable values are never shown. data.locks and data.queues (the
runs waiting for each lock, in order) come from the daemon, and so does queue
{lock, position, holder, ...} of a waiting run. When the daemon cannot be read
they are null and data.locks_error is the reason (daemon_down).
";

pub const FLOW_RESUME_AFTER: &str =
    "Resumes from flow/resolved.json, never from current config. A live runner:
Busy flow_running. A stale step whose process group is alive: Busy
flow_step_still_running (pgid). A finished run: InvalidInput flow_finished.
--rerun/--skip name the step the run stopped at; --abort ends it as failed.
I cannot skip strict tests, review or the publish gate. I resume in a terminal
to confirm the same plan only when publication pushes to a repo with
publish.push = true and publish.confirm = true.
A run started with --queue waits its turn again, unless it still holds the
lock. Outcomes are the same envelopes as flow run.
  git-strata flow resume r-k3q7xm2abc
  git-strata flow resume r-k3q7xm2abc --rerun test
";

pub const FLOW_CANCEL_AFTER: &str =
    "Ends an unfinished run for good, with or without a live runner: it leaves the
lock queue, its step gets SIGTERM and after 10 s SIGKILL, its locks are
released, and its state is canceled. Waits up to 20 s for a live runner.
Canceling a canceled run again succeeds.
  InvalidInput flow_finished    the run completed or failed
  Busy flow_step_still_running  its step (detail.pgid) is still alive, so the
                                run keeps its lock; repeat once it is gone
  Busy flow_cancel_pending      the runner is still stopping; repeat later
  Busy daemon_down              only the daemon can free the lock the stopped
                                run holds; nothing was changed
  git-strata flow cancel r-k3q7xm2abc
";

pub const WEBHOOK_TEST_AFTER: &str =
    "Sends a real probe regardless of the event list. No queue or retry; the hook's
hourly limit still applies. Inspect data even on failure: credential metadata,
header names, redacted URL and signature, and response status/timing. The
response body is never included. Prefer secret_file (0600) to secret_env.

EXAMPLE
  git-strata webhook test grok
";

const ERRORS_PUBLISH: &str = concat!(
    publish_base_text!(),
    "OTHER ERRORS
  NoMatch            a --from path is not checkpointed: checkpoint, rerun
  CheckFailed        the repo's check failed in staging: fix, rerun
  PushRefused        the commit landed (data.commits) but the remote refused
  Unknown push_unknown  push outcome unknown: do not retry; tell the human
  Busy publish_unknown  an earlier publish of the repo is Unknown, and origin,
                     read again just now, does not settle it: the commit is
                     still only on the chain, or origin cannot be read. Tell
                     the human (`git-strata push REPO` or `git-strata chain`)
  InvalidInput chain_rewound / chain_diverged  origin moved under an unpushed
                     chain. diverged on a repo without confirmation: run
                     `git-strata push REPO` (it replays), then rerun publish.
                     Otherwise the human runs `git-strata chain`
  NotConfirmed plan_changed  nothing written: rerun once yourself
  InvalidInput siblings_missing  the repo's checks need sibling repos
                     (check_siblings) that could not be supplied; nothing
                     written. Run detail.fix (git-strata add --session S
                     --repo R ...) or follow detail.missing[].next, then rerun
  Busy / Unknown with detail.sibling  preparing that sibling (fetch, anchor)
                     was busy or unknown; Busy: retry later; Unknown: tell
                     the human
"
);
const PUBLISH_PLANS: &str = "PUBLISH PLANS (review first, then publish exactly that)
  1. git-strata publish --prepare [--validate-group] --from S:PATH [-m TEXT]
     Pins what this publish would commit: data.plan_id, and per repo the files,
     the target (target.base), the candidate tree (tree), its diff, the message,
     the settings and the checks. No commit or push. Checks run only with
     --validate-group (requires publish.validate_group). Inspect group_validation
     for candidate and sibling versions, sealed deps and check counts. Sequential
     rollout compatibility is unverified. Select file_groups together with --from.
     To read the whole change in the main checkout:
       git diff <target.base> <tree>
     data.plan_id is null when all of it has a commit already. If the push of
     one was refused or never sent, the answer is PushRefused (see RUNS).
  2. Review it, and leave the selected paths alone until it is published. An edit
     ends the plan. A sync of the workspace does not, except in a repo of
     check_siblings: the checks read the version it had.
  3. git-strata publish --plan PLAN_ID
     Commits that very tree, or nothing. The output is that of publish, with
     data.plan_id and data.state (partial, done, ...).

  git-strata publish status PLAN_ID
     The plan again, with data.state, repos[].execution (state, steps, commit,
     push) and data.validity: {ok, problems}, whether the rest can still run by
     what is known here. It fetches nothing and needs no TTY.

A PLAN ID APPROVES NOTHING
  A push that needs a human asks for one in every run: git-strata help gate.
  NotTty: stop and give the human the exact command.

WHAT ENDS A PLAN (nothing was committed in detail.repo)
  HeadMoved plan_target_moved  the target branch has other commits now
  Drift plan_expired  detail.why says what is another one now:
    source_changed       a selected path, or a new file in a selected directory
    config_changed       branch, push, confirm, checks, install (detail.fields)
    check_sibling_moved  another repo that the checks read
    session_removed, landed_commit_gone, candidate_mismatch
    ttl                  24 hours are over
  A plan is never adapted. Run detail.fix for a new one and review that.

RUNS
  A run checks everything that is left before it asks or commits anything, and
  stops at the first failure. Run the same plan again to go on: a repo that has
  its commit is in data.already_published and is left alone. After a crash
  that holds too: every step is recorded before git or the remote can see it.
  Until a plan is finished or can no longer run, the sessions it names do not
  close by themselves (auto_close reason plan_pending).
  PushRefused          the commit stays, and a plan never pushes it again: the
                       remote refused it, or (push_not_sent) an earlier run died
                       before its push. Hand git-strata push REPO to the human
  PushRefused commit_dropped  a human took the commit off the chain: nothing is
                       left to push. Run detail.fix if the change is still wanted
                       and is in no open pull request
  Busy plan_running    another call is running it: read publish status
  Unknown plan_unknown  what an earlier run did in detail.repo is not known, and
                       origin did not tell. Do not prepare the same change
                       again; tell the human
  InvalidInput no_such_plan  a wrong id, or gc deleted the plan

Needs the daemon feature publish.strict_plan (else Unsupported daemon_too_old).
";
const TOPICS: &[(&str, &str)] = &[
    ("gate", gate_text!()),
    ("push-guards", push_guard_text!()),
    ("errors", ERRORS),
    ("errors-publish", ERRORS_PUBLISH),
    ("publish-plans", PUBLISH_PLANS),
    ("output", OUTPUT),
    ("headless", HEADLESS),
    ("sync-ack", SYNC_ACK),
];

pub fn render(words: &[String]) -> crate::Result<String> {
    use clap::CommandFactory;
    let mut command = crate::args::Cli::command();
    command.build();
    if words.is_empty() {
        return Ok(format!(
            "Usage: git-strata help [TOPIC | COMMAND ...]\n\nTopics: {}\nCommands: {}\n\n<command> --help describes the installed version.\n",
            TOPICS
                .iter()
                .map(|(name, _)| *name)
                .collect::<Vec<_>>()
                .join(", "),
            crate::args::top_commands().join(", ")
        ));
    }
    if words.len() == 1
        && let Some((_, text)) = TOPICS.iter().find(|(name, _)| *name == words[0])
    {
        return Ok((*text).to_string());
    }
    for word in words {
        let Some(next) = command.find_subcommand(word).cloned() else {
            return Err(strata_types::StrataError::new(
                strata_types::Code::InvalidInput,
                format!("unknown help topic or command: {}", words.join(" ")),
            )
            .with_detail(
                serde_json::json!({"reason":"help_topic", "topics":TOPICS.iter().map(|(n,_)|n).collect::<Vec<_>>(),
                    "commands":command.get_subcommands().map(|c|c.get_name()).collect::<Vec<_>>() }),
            ));
        };
        command = next;
    }
    // Clap chooses short layout for commands with no long-only text. Use
    // its --help selection as well as its built command path for byte parity.
    let mut argv = vec!["git-strata".to_string()];
    argv.extend_from_slice(words);
    argv.push("--help".to_string());
    match crate::args::Cli::command().try_get_matches_from(argv) {
        Err(e) => Ok(e.to_string()),
        Ok(_) => Ok(command.render_long_help().to_string()),
    }
}
pub const CONFIG_RELOAD_AFTER: &str = "After editing config.toml, run git-strata config reload. The ordinary JSON envelope's data contains outcome, generation, repos, added, changed, restart_required, pending_relax and reasons. Check membership in repos before using a new repo. No TTY or confirmation is needed. Exit 0: applied/unchanged; 1: argument/transport/output or invalid-report failure; 2: rejected (the daemon reason, or config_rejected); 3: reload_pending (rerun); 4: daemon_too_old. Parse and validation failures preserve data.reasons; unknown outcomes preserve data with invalid_reload_report. Tightenings fence older work; relaxations still require config relax. Repo removal, paths.root, status.parallel, and existing repo identity/exclusion changes require an owner restart.";

pub const ARCHIVE_AFTER: &str = "EXAMPLES
  git-strata archive list --limit 20
  git-strata archive show s-k3q7xm2a
  git-strata archive run --retention-secs 86400

The daemon moves the store rows of sessions removed more than
store.archive.retention_secs ago (default 7 days) into one file per month of
removal, <root>/store/archives/YYYY-MM.db, and then gives the store's free pages
back to the disk. It looks for work every store.archive.interval_secs (default
1 h). store.archive.enabled = false turns that off; run still works. A session
that a snapshot protects waits until the snapshot is released. Archived
records are never deleted: gc --store removes the file contents of sessions
removed over 30 days ago, archived or not, and leaves the archive as it is.
A removed session cannot be restored, archived or not; its id is not used again.

stats and list read an index and open no archive file. list shows the latest
removal first: {sessions[], open_shards}. show opens the file of one month and
answers {session, checkpoints, publishes, open_shards}; NoSuchSession: no
archived session has this id.

run answers {archived_sessions, archived_rows, shards_touched,
reclaimed_candidates (sessions that were due), vacuumed (the store file was
compacted), failed[], open_shards}. failed lists what could not be moved, as
{shard_id, session_id, error}: those sessions stay in the store, whole, and the
next pass tries them again. Busy gc_running: a gc is running; try again later.

No TTY or confirmation. Requires the daemon feature store.archive; an older
daemon returns Unsupported with reason daemon_too_old.
";

pub const MEMORY_AFTER: &str = "EXAMPLES
  git-strata memory path
  git-strata memory status --session s-abcdefgh --repo api
  git-strata memory query --limit 3 -- pushed
  git-strata memory lint --repo web

I select only tracked repos in the active session. I need a running daemon
with memory.read.v1. These reads create no history and start no daemon.
";

pub const MEMORY_PATH_AFTER: &str = "DATA {repos:[{repo,state,revision,path,reason?}]}
  I read index.md first in each ready bundle. The absolute path can expire
  after eviction. I resolve it again if it disappears. Empty and unavailable
  rows have null paths and revisions. Only unavailable rows carry a reason.
  I need a running daemon with memory.read.v1.
";

pub const MEMORY_STATUS_AFTER: &str = "DATA {repos:[{repo,state,revision,entries,bytes,oldest_at,newest_at,max_entries,max_bytes,reason}]}
  I get one row per selected repo in name order. Empty counts are zero.
  An unavailable row has null counts and a reason. Times are UTC or null.
  I need a running daemon with memory.read.v1.
";

pub const MEMORY_QUERY_AFTER: &str =
    "DATA {repos:[{repo,state,revision,hits:[{id,path,completed_at,outcome,excerpt}],reason?}]}
  I match every whitespace-separated term literally, ignoring case, in the
  generated title or body. I use non-sensitive terms because arguments can
  be visible. I send no search text to the daemon.
  I take the newest hits across repos, breaking ties by repo then ID, and
  group them by repo. Paths are relative to the verified bundle.
  No matches succeeds. An unavailable repo gives CheckFailed with reason
  memory_query_incomplete and safe partial rows. I need memory.read.v1.
";

pub const MEMORY_LINT_AFTER: &str = "DATA {repos:[{repo,state,revision,passed,counts,reason?}]}
  I verify each binding, manifest, index, note, file set and retention limit.
  I count findings by reason. An empty repo passes with no findings.
  An unavailable repo gives CheckFailed with reason memory_lint and safe
  partial rows. I need a running daemon with memory.read.v1.
";

pub const HISTORY_AFTER: &str = "EXAMPLES
  git-strata history list                        # this session's checkpoints
  git-strata history show 42                     # what checkpoint 42 recorded
  git-strata history diff 42 57 --path src       # from 42 to 57, under src
  git-strata history diff 57 --base              # 57 against its own base
  git-strata history export 42 --path src/a.ts --to /tmp/from-42
  git-strata history list --session s-k3q7xm2a   # also after it closed

Read only: no session, workspace or checkpoint changes, and a closed session
stays closed. `git-strata restore` is what puts a checkpoint back into a live
workspace. Works without the daemon.

CLOSED SESSIONS are found by their exact id, never by ticket or directory.
  data.session.state is open, closed or archived; data.session.retention:
  closed    from reclaimable_from (30 days after it closed) `gc --store` may
            delete its history, unless it is archived by then or a snapshot
            protects it
  archived  the checkpoints and the paths they changed are kept. The rest is not
            (content_pinned false): the daemon drops a base 14 days old that
            nothing else uses, and `gc --store` drops the recorded files

ERRORS
  NoSuchSession no_history       never existed, or gc --store deleted it
  NoSuchSession history_deleted  gc --store has begun to delete it
  NoSuchCheckpoint               the session has no such checkpoint
  NoSuchPath base_missing        the base is gone: no diff; export still gives the
                                 files `history show` lists with stored true
  NoSuchPath not_in_version      detail.path is not in the checkpoint
  InvalidInput cursor_mismatch   pass a cursor with the options it came with
  InvalidInput limit             outside detail.min..detail.max
  Unsupported daemon_too_old     the daemon has no session.history (list, show,
                                 diff)
Content that is gone is reported, never replaced by another version.
";

pub const HISTORY_LIST_AFTER: &str = "EXAMPLES
  git-strata history list --limit 20
  git-strata history list --repo web --path src/app.ts --reason manual,before_publish

DATA {session, checkpoints:[{id, repo, base, at, reason, entries}], next_cursor}
Newest first. next_cursor is null on the last page. Otherwise pass it as
--cursor with the same session, --repo, --reason and --path; --limit may
differ. Checkpoints recorded meanwhile do not shift the pages.
--limit is 1 to 500 (default 50).
A checkpoint records every change since its base, not since the checkpoint
before it: --path finds each one in which P differs from the base.
";

pub const HISTORY_SHOW_AFTER: &str = "DATA {session, checkpoint, base_stored, changes, next_cursor}
changes, by path: {path, kind, from, mode, blob, size, stored}. kind is Added,
Modified, Deleted, Renamed (from) or Untracked, against the checkpoint's base.
stored false (size null): the content is gone. base_stored false: the base is.
--limit is 1 to 2000 (default 200); go on with --cursor data.next_cursor.
";

pub const HISTORY_DIFF_AFTER: &str = "EXAMPLES
  git-strata history diff 42 57
  git-strata history diff 57 --base --path src --path README.md
  git-strata history diff 42 57 --max-text-bytes 0     # what changed, no text

DATA {session, repo, from, to, same_base, totals, files, truncated, truncation,
limits, next_cursor}
Each side is rebuilt from its own base. When same_base is false, what main
changed between the two bases is therefore part of the diff.

files, by path: {path, kind, from, old, new, content}. kind is Added, Modified,
Deleted or Renamed (from); old and new are {blob, mode, size} or null.
content.type:
  text         hunks [{old_start, old_lines, new_start, new_lines, text}],
               added, removed, omitted_hunks, lossy (bytes that are not UTF-8)
  same         only the path or the mode changed
  binary       no text to compare
  symlink      old, new: the targets (null: not a symlink on that side)
  omitted      reason: the limit that left it out
  unavailable  old, new: blob_missing or base_missing, the content is gone

LIMITS
  --max-files is 1 to 2000 (default 200)
  --max-file-bytes is 0 to 16777216 (default 1048576)
  --max-text-bytes is 0 to 4194304 (default 262144)
truncated true: something was left out, listed in truncation [{reason, count,
limit}]. totals always count every changed file.
  file_limit      more files follow: go on with --cursor data.next_cursor
  file_too_large  or text_limit: raise the limit, or narrow with --path
  work_limit      fixed, the lines take too long to compare: narrow with --path,
                  or export both files and compare those

ERRORS InvalidInput repo_mismatch (detail.from, detail.to: the repos).
";

pub const HISTORY_EXPORT_AFTER: &str = "EXAMPLES
  git-strata history export 42 --path src/a.ts --path docs --to /tmp/from-42

Creates DIR and puts each file at its path from the repo's root. DIR must not
exist; nothing that exists is written to, and a failed export leaves no DIR.
Every file is checked against the content the checkpoint recorded. Runs in
this process, with your permissions, and needs no daemon. If it is interrupted
(Ctrl-C), a .strata-export-* directory stays beside where DIR would be: delete it.

DATA {session, checkpoint, target, files, symlinks, bytes}

ERRORS (nothing was exported)
  Exists target_exists           choose a DIR that does not exist
  NoSuchPath target_parent_missing
                                 create the directory DIR goes in first
  Unsupported target_volume      DIR's volume (exFAT, some network shares) cannot
                                 give DIR its name safely: export to an APFS
                                 volume and copy it from there
  Exists name_clash              two files have one name on DIR's volume
                                 (letter case): export them separately
  InvalidInput target_protected  DIR is in git-strata's data or configuration,
                                 or in a main checkout: choose another place
  NoSuchPath export_moved        another process moved the unfinished copy or the
                                 directory it was in, or the volume is gone: run
                                 it again
  NoSuchPath not_in_version      detail.path is not in the checkpoint
  NoSuchPath content_missing     detail.missing: files whose content is gone
  NoSuchPath base_missing        detail.path needs the base, which is gone. Files
                                 `history show` lists do not: name each one
  Corrupt content_mismatch       a stored copy is damaged: tell the human
";

pub const SNAPSHOT_AFTER: &str = "EXAMPLES
  git-strata snapshot create --session s-k3q7xm2a --strict --note \"before review\"
  git-strata snapshot list --session s-k3q7xm2a
  git-strata snapshot show snap-k3q7xm2a
  git-strata snapshot drop snap-k3q7xm2a

A snapshot names one version of every repo of a session: workspace generation,
commit, base and dependency set, and a checkpoint of each tracked repo as it is
now (an unchanged workspace keeps the one it has, with its message).
strata reads every repo, reads all of them again, and records the snapshot only
if no write began in between (Busy workspace_changing after 3 tries). That is two
reads that agree, not one atomic image of the disk.

An untracked sibling is recorded at its base. If it holds local changes, or a repo
holds sockets, embedded repositories, special mode bits or a seed file git does
not ignore, complete is false and warnings says what is missing. --strict refuses
instead (Dirty snapshot_incomplete). Ignored files and the content of deps dirs and
seed caches are never part of a snapshot;
deps.drift says how the dependencies differ from the sealed set.

A snapshot keeps its checkpoints, bases, dependency sets and commits from every
gc, also after rm or a daemon restart, until you drop it or --keep-days is over
(released within the hour). While a fork is being made from it, a publish or move
that may need it is running or Unknown, or its session is Unknown, drop is refused
(Busy snapshot_held) and an expired one waits. Use one only while its state is
ready.

A snapshot can be all that keeps an unpushed commit its session was based on. rm
then lists it in data.base_rev_snapshot_only with state and expiry; drop lists what
nothing keeps any more in data.base_rev_unreferenced. To keep it, run
git branch NAME OID in the main checkout.

Requires the daemon feature snapshot. No TTY or confirmation.
";

pub const FORK_AFTER: &str = "EXAMPLES
  git-strata snapshot create --session s-k3q7xm2a --note \"two ways to fix it\"
  git-strata fork --snapshot snap-k3q7xm2a --ticket fix-a
  git-strata fork --snapshot snap-k3q7xm2a --ticket fix-b

A fork is a new session with the repos of the snapshot, each on the same commit
and base and with the same uncommitted changes. Forks of one snapshot start equal
and are independent: own workspaces, shadow git, pins, dev ports and checkpoints.
The parent's directories are not read, so what it changed since the snapshot is
not in a fork, and a fork stays whole when the parent and the snapshot are gone.

Files git ignores (.env, caches, runtime state) never come from the parent.
seed_files and seed_caches come from the main checkout, as for new; one the
snapshot has something in place of is not copied (warning seeds_skipped). What the
snapshot left out (complete false) is missing in the fork too: see warnings.

A FORK KEEPS ITS BASE. It never follows main; sync, add and publish refuse it with
InvalidInput fork_candidate, because its workspaces hold what the parent has not
published. deps propose --switch works, on the same base. While a fork can be merged,
the parent does not follow main by itself either. Its own sync and publish, deps
approve and a push that replays its commits still move it, and then none of the forks
it has can be merged any more (sync names them in forks_left). To work on a newer
main: merge what you want, sync the parent, take a new snapshot, fork. Warnings
parent_closed and parent_moved: this fork can only be compared. parent_leaving: it can
be merged only until the parent has moved to what it published.

ERRORS
  InvalidInput no_such_snapshot   find the id: git-strata snapshot list --all
  InvalidInput snapshot_expired, snapshot_state, snapshot_config
                       take a new snapshot; for the last one the config excludes
                       files by now that the snapshot has changed
  Busy fork_queue   4 forks are being created; the CLI asks again until --timeout
                    (default 600 s) is spent
  Corrupt fork_state   the new workspaces did not match the snapshot and were
                       removed again; tell the human

data: {manifest, fork:{session,parent,snapshot,state,created,repos}, warnings}.
Close one with git-strata rm --session ID; unpublished changes need --discard and
the human. Next: git-strata compare --parent S, git-strata merge. Requires the
daemon feature session.fork. No TTY or confirmation.
";

pub const COMPARE_AFTER: &str = "EXAMPLES
  git-strata compare --parent s-k3q7xm2a
  git-strata compare --parent s-k3q7xm2a --no-checks

For every fork of the session that is not removed: the files it changed since it
was made, with lines added and removed, the packages it changed, and how the
configured checks of its repos come out. Nothing is ranked, and no workspace is
written. Each fork is read once at the start, so work in it can go on.

CHECKS
  The state the forks started from is checked first, then each fork, one after the
  other in the same private directory. So a check that failed before is told from
  one that a fork broke (\"still fail\" on stderr). The checks of each repo get a
  fresh copy of all repos of the state, with their sealed dependencies. All checks
  of a repo run, also after a failure; one that takes 15 minutes is ended. Nothing
  is fetched or installed. The comparison ends when this command is killed.
  checks.state: ran {passed, seconds, cpu_seconds, runs}; not_needed (neither the
  repo nor its check_siblings differ from the start); none (none configured);
  not_asked (--no-checks); skipped {reason, message}: deps_not_sealed, or
  siblings_not_built for a check_siblings repo that is not in the session and has no
  built base.
  seconds is one run on a machine that does other work too; cpu_seconds is
  steadier. If speed decides, measure it yourself.

COMPARABLE
  Forks of one snapshot form a group; results of two groups say nothing about each
  other. comparable false: differs says why, by repo: other_deps, deps_not_sealed,
  left_out (content no checkpoint can hold), checks_skipped. not_compared lists
  the forks that could not be read, such as a busy one.

ERRORS
  InvalidInput no_forks   the session has no fork that is still there
  Busy compare_running    another comparison runs its checks; the CLI asks again
                          until --timeout (default 600 s) is spent

data: {parent, groups:[{snapshot, start, forks:[{session, ticket, comparable,
differs, repos:{R:{totals, files, install_inputs, packages, left_out, deps,
checks}}}]}], not_compared, next}. Exit 0 also when a check fails. Pick one, then
git-strata merge. Requires the daemon feature session.compare. No TTY.
";

pub const MERGE_AFTER: &str = "EXAMPLES
  git-strata merge --from fix-a --into s-k3q7xm2a --dry-run
  cd ~ && git-strata merge --from fix-a --into s-k3q7xm2a

A three-way merge of every repo. The ancestor is the state the fork started from,
or the state of it that was merged last. What only the fork changed is taken, what
only the parent changed stays, and what both changed is merged line by line. In
.strata/lww files that both changed the fork's version wins (listed in lww). What you
undid of an earlier merge stays undone, unless a restore of the whole repo took it back.

A dry run writes nothing and exits 0, also with conflicts: read data.clean. Without
it a conflict is Conflict merge_conflicts, and nothing was written either.
conflicts has path, kind and hunks (base, ours = parent, theirs = fork). Make the
file the same in both sessions, or undo it in one, and merge again.

Both sessions are checkpointed. Every new workspace is built and verified beside
the old one, both sessions are looked at again, and then the workspaces are
replaced, one repo after the other. No step replaces several at once. An error with
detail.merge stopped in between: run the same merge again, it does the rest. If that
names a repo as uncertain, the human runs git-strata resolve first. After any other
error the parent is as it was. data.snapshot is the parent before the merge, kept 7
days. Nothing is committed, closed or removed.

Stop what writes to the parent's workspaces, such as a dev server, and run it
outside them; --allow-cwd and --allow-cwd-holders as for sync. node_modules and
ignored files stay as they are: warnings says when to install again.

ERRORS
  HeadMoved parent_moved       the parent has another base than its fork; take a
                               new snapshot and fork again
  Busy workspace_changing      a session was written to; stop that, merge again
  InvalidInput not_a_fork, not_the_parent
  OpenFiles                    as for sync

data: {from, into, clean, merge, snapshot, repos:{R:{files, merged, lww, conflicts,
install_inputs}}, warnings, next}. Afterwards run the checks in the parent and
checkpoint -m with what the work is: a publish does not quote \"merge of S\".
Requires the daemon feature session.merge. No TTY or confirmation.
";
