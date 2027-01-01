# git-strata command reference

Describes the R2 CLI and `docs/modules/cli.md` §3. When they
disagree with your installed version, `git-strata <command> --help` wins.
"Human" = needs a TTY (and, where marked, a LocalAuthentication prompt);
an agent must hand these to the human. "No daemon" = works when the daemon
is not running.

`git-strata help [TOPIC|COMMAND…]`, when available in the installed binary,
prints text without environment setup. Topics: gate, push-guards, errors,
errors-publish, publish-plans, output, headless,
sync-ack. Each command/topic is at most 4 KiB, except `rm --help`
(at most 8 KiB, for the per-reason auto-close recovery map); the index is at most 1.5 KiB.
Unknown topics return an `InvalidInput` / `help_topic` envelope.

Run moving sync outside the workspace: `cd ~ && git-strata sync --session S`,
then cd back. `--allow-cwd` accepts your own stale cwd; `--allow-cwd-holders`
accepts others' (also on deps approve/propose --switch). They do not bypass
file or mapping protections. `status`/`sync` accept `--timeout SECS` (0 unlimited)
and `--progress`; the flag beats GIT_STRATA_TIMEOUT. Defaults: status 30 s,
status --all 120 s, sync 600 s. Hooks retain their own five-second budget.
`new`/`add` take the same two flags, but there `--timeout` (default 600, 0
unlimited) bounds only the retries of a `Busy lock_wait` the daemon marked
`detail.retry_safe` (nothing was created); it never cuts one call short. A
busy repo's due fetch is skipped instead of waited for (warning `FetchSkipped`).
If your own tool timeout kills `new`, check `git-strata ls` for the ticket
before running it again. Daemons before 0.3.2 return their original blocking
`new`/`add` behavior and omit the replay-safe lock refusal.

`new --repo R --base REV` parks a session at a local commit. It is still a
checkpoint/publish session, not a git branch. Publishing is refused until every
base-only commit is reachable from the publish baseline B or main; B may be
the leading publish-chain tip. No per-session publish lines are introduced.

Any RPC can receive `Busy upgrading` with `detail.retry_safe: true`. The CLI
retries that one call for `--timeout SECS` or `GIT_STRATA_TIMEOUT` (default
600 seconds, 0 unlimited). `--wait` also waits for startup and an unavailable
store. `status` and `sync` retain their own I/O deadlines. An unanswered write
with `outcome: in_progress` may still run.

## Paths

The config is `~/Library/Application Support/git-strata/config.toml`, the
daemon socket `~/Library/Application Support/git-strata/daemon.sock`, the
pinned safety flags `~/Library/Application Support/git-strata/pins.json` (no
env var or flag changes them; only `$HOME` does). Workspaces live under the
data root (`[paths] root`, default `~/.strata`) as
`<root>/sessions/<session-id>/<repo>/`.

Optional `[webhooks.<name>]` tables are validated even when disabled
(`InvalidInput`, rules W1–W8 in `docs/config.md`). Prefer an absolute
`secret_file` (owned by the daemon user, mode `0600`); optional `bearer_file`
has the same rules. `secret_env` / `bearer_env` name variables in the daemon,
not your shell. Never embed credentials in config, arguments or event text.

## Commands

| Command | Arguments and flags | Human | No daemon | `data` on success |
| --- | --- | --- | --- | --- |
| `new [TICKET]` | `--ticket <T>` (same as positional), `--repo <R>` (repeatable or comma separated; only these repos get a workspace, all tracked; preferred) or `--repos <A,B>` (the tracked repos; every configured repo still gets a workspace); one of the two, not both (`repo_flags`); `--agent <NAME>` (default: `STRATA_AGENT`, else detected: `claude-code`, `codex`, `cursor-agent`; invalid: `InvalidInput` `agent`); `--base REV` with one `--repo`, or repeat `--base R=REV` for selected repos (requires `new.base`; incompatible with `--repos`); `--no-seed-caches` (skip cloning rebuildable `seed_caches`, so the first build is cold; this `new` only; requires `new.no_seed_caches`); `--timeout SECS`, `--progress` (retry budget, above) | no | no | `{manifest:{id,ticket?,agent?,root,repos:{<repo>:{base,head,path,tracked}}},warnings:[]}`; warning `AgentNotRecorded` (`daemon_too_old`): the daemon predates agent recording, the session is fine; warning `FetchSkipped` `{repo,holder,holder_session,last_fetch_at}`: the repo was busy, its base is main as last fetched |
| `add` | `--repo <R>` (at least one; repeatable or comma separated; its `seed_caches` are cloned, also into a session made with `new --no-seed-caches`), `--session <S>` (default: cwd's session); `--timeout SECS`, `--progress` (as `new`) | no | no | `{session,added:{<repo>:WorkspaceState},already:{<repo>:WorkspaceState},warnings:[]}` (`warnings` as `new`'s `FetchSkipped`); `Exists` `add_leftover`: an earlier failed add left `detail.path` (an `rm` of the session clears it) |
| `ls` | `--table` (a table for people; errors stay envelopes) | no | yes (`data.source: "local"`) | `{sessions:[{id,ticket,state,created,repos,phase?}]}`; cache-only, never runs git |
| `status` | `--session <S>` or `--all` (default: cwd's session); `--brief` (store only: no drift, seeds, mirrors, old trees), `--timeout SECS`, `--progress` | no | yes | `SessionStatus` (per repo `upstream`: behind/ahead, following, state, fix); `--all`: `{sessions:[...]}`; health `Unknown` with `choices` = the human's `resolve` |
| `sync` | `--session S`, repeatable `--repo R`, `--check`, `--hook` (requires `--check`; see [hooks.md](hooks.md)), `--no-fetch`, repeatable `--resolved PATH` / `--keep PATH`, `--target HEAD --generation N`, `--accept-diverged`, `--allow-cwd`, `--allow-cwd-holders`, `--timeout SECS`, `--progress` | no; `--accept-diverged` needs the human's approval: after their chain recovery, or because a `detail.fix` names it | no | `--check`: `{session,upstream,base_warnings}` (exit 0 even when unclean); move: `{session,fetched,repos,next,upstream?,forks_left?}` (`forks_left`: forks that could be merged into this session until it moved) with per-repo `moved`, `source_only`, `up_to_date`, `retained_generated`, `review_required`, `waiting`, `not_following`, or `conflicts_cleared`; `--check --hook`: optional `{decision:"block",reason}` without an envelope, otherwise silent, always exit 0 |
| `checkpoint` | exactly one of `--tool-call [ID]` (no ID: hook JSON `tool_use_id`) / `-m, --message <MSG>`; `--session <S>`; `--path <P>` (repeatable) | no | repeat of an existing `--tool-call` only | `{checkpoints:[Checkpoint,...]}` |
| `restore <CHECKPOINT> [PATHS]...` | `--session <S>` | no | no | `{checkpoint,session}` |
| `history list` | `--session <S>` (an exact id also finds a closed or archived session; a ticket only live ones), `--repo <R>`, `--reason <REASON>` (repeatable or comma separated: `tool_call`, `manual`, `before_publish`, `before_restore`, `before_rollout`, `before_remove`), `--path <P>` (a change at P or under it), `--limit <N>` (1–500, default 50), `--cursor <C>` | no | yes | `{session,checkpoints:[{id,repo,base,at,reason,entries}],next_cursor}`, newest first |
| `history show <CHECKPOINT>` | `--session <S>`, `--limit <N>` (1–2000, default 200), `--cursor <C>` | no | yes | `{session,checkpoint,base_stored,changes:[{path,kind,from?,mode,blob?,size?,stored?}],next_cursor}` |
| `history diff <FROM> <TO>` or `history diff <CHECKPOINT> --base` | `--session <S>`, `--path <P>` (repeatable), `--max-files <N>` (1–2000, default 200), `--max-file-bytes <B>` (0–16777216, default 1048576), `--max-text-bytes <B>` (0–4194304, default 262144; 0: no text), `--cursor <C>` | no | yes | `{session,repo,from,to,same_base,totals,files:[{path,kind,from?,old,new,content}],truncated,truncation:[{reason,count,limit}],limits,next_cursor}` |
| `history export <CHECKPOINT>` | `--to <DIR>` (a new directory; its parent exists), `--path <P>` (at least one, repeatable), `--session <S>` | no | yes | `{session,checkpoint,target,files,symlinks,bytes}` |
| `memory path` | `--session <S>` (default is the tracked workspace's session), `--repo <R>` (one tracked repo) | no | no | `{repos:[{repo,state,revision,path,reason?}]}` |
| `memory status` | Same selectors as `memory path` | no | no | `{repos:[{repo,state,revision,entries,bytes,oldest_at,newest_at,max_entries,max_bytes,reason}]}` |
| `memory query` | `TEXT [--limit N]` (1–20, default 5) and the selectors of `memory path` | no | no | `{repos:[{repo,state,revision,hits:[{id,path,completed_at,outcome,excerpt}],reason?}]}` |
| `memory lint` | Same selectors as `memory path` | no | no | `{repos:[{repo,state,revision,passed,counts,reason?}]}` |
| `grep <PATTERN>` | regex; `--session <S>` or `--all` | no | yes | `{hits:[...],skipped?:[{session,repo,path,code}]}` |
| `files [GLOB]` | `--session <S>` or `--all` | no | yes | `{paths:[{session,repo,path}]}` |
| `diff` | mode `--base` (default, this or `--session <S>`'s session vs its base) or `--between <A> <B>` (exclusive with `--base`/`--session`); `--repo <REPO>` (required with `--between`) | no | yes | `{repo,only_a:[{path,kind}],only_b:[],both:[]}` (`repo` null when nothing matched); `--between`: `both:[{path,kind,preview?,code?}]` |
| `deps propose` | `--session <S>`, `--repo <R>` (default: cwd's), `--switch` (move this session only), `--allow-cwd`, `--allow-cwd-holders` | no | no | `Proposal`; with `--switch`: `{ proposal, switched: { session, kind: moved\|skipped, code?, message?, detail? } }` |
| `deps approve <ID>` | `--sessions <S,S>` (default: all sessions of the repo), `--allow-cwd`, `--allow-cwd-holders` | yes + confirm | no | `{results:[{session,kind:"moved"\|"skipped",code?,message?,detail?}]}` (`message`: why a move failed) |
| `deps list` | `--repo <R>` | no | yes | `{proposals:[...]}`; daemon rows carry effective pinned `mode: "apply" \| "confirm"` |
| `publish --dry-run` | `--from <S:[REPO:]PATH>` (repeatable) | no | no | Checkpoints the selected content and returns the plan with `repos`, `subjects` and `already_published` before confirmation, commit or push. |
| `publish` | `--from <S:PATH>` or `--from <S:REPO:PATH>` (repeatable; none = interactive on a TTY, else `InvalidInput` `no_batch`); `--assign <FILE> <SESSION>`; `-m TEXT` and `--message-for REPO=TEXT` repeat as paragraphs | when a repo it will still commit pushes and needs confirmation. A guarded repo is exempt only when the content check proves its selected paths already landed; a session still on its old base (its rebase is `Waiting` on a deps proposal) still counts, so it can need a TTY and confirmation even though nothing new would be committed. If the daemon's own replan needs a guarded repo outside the set the CLI's TTY check covered (history changed between the plan and the publish), publish returns `NotConfirmed` with `detail.reason` `plan_changed` before prompting or writing anything (`data.already_published` still lists repos that landed earlier): rerun the same command | no | `{commits:{<repo>:oid},message_source:{<repo>:source},checks_ran,waiting:[],pushes:[{repo,outcome}],already_published:[{repo,publish,commit,push}],closed,auto_close:{closed,reasons[],sessions}}`; `closed` and `auto_close` say whether the publish closed the session (SKILL.md step 8); a re-run whose `already_published` entry has a `Refused` push is `ok:false` `PushRefused` with `detail.fix` `git-strata push REPO`, and so is one whose entry has `stopped:"Interrupted"` (`detail.reason` `push_not_sent`: the run of a plan died before that push). With `--plan`, an entry with `stopped:"Dropped"` is `PushRefused` `commit_dropped`, and its `fix` makes a new plan of that repo; on `Conflict`, `error.detail.repo` is the stopped repo and `data` keeps the repos that landed |
| `publish --prepare` | `--from`, `-m`, `--message-for`, optional `--validate-group` | no | no | With the flag, also returns [group validation](#group-validation). The plan includes `{plan_id,state,created,expires,validity:{ok,problems}\|null,repos:[{repo,batches:[{session,checkpoint,paths,head,base,files,files_total}],target:{branch,base,base_tree,origin},tree,diff:[{path,old,new}],diff_total,message:{text,source},rules,checks:{commands,siblings},confirm,execution:{state,publish,commit,push,attempts,steps:{commit,ref,push,rebase,auto_close}\|null,stopped,claimed,updated}}],landed:[{repo,session,checkpoint,path,publish,commit,push}]}`. Lists stop at 200 entries; the totals are exact. An entry of `landed` also has `stopped:"Interrupted"` when its commit was never sent, `stopped:"Dropped"` when a human took it off the chain since, and `landed_later:true` when a push after the plan was made brought it to origin. `plan_id` is null when everything had landed; if the push of such a commit was refused or never sent, the answer is `PushRefused` (`push_not_sent` when never sent) with this `data`. See [publish.md](publish.md#reviewed-publishes-plans) |
| `publish --plan <ID>` | none | when a repo that was not started yet pushes and needs confirmation, in every run | no | As `publish`, with `plan_id` and `state`, also when the run stopped half way |
| `publish status <ID>` | — | no | no | As `publish --prepare`. `state`: `not_started`, `running`, `partial`, `done` or `unknown`. `execution.state`: `not_started`, `running`, `committed` (the repo does not push), `committed_not_pushed`, `pushed`, `rejected` (committed, the remote refused) or `unknown`. `execution.stopped` `Dropped`: a human took that commit off the chain, so there is nothing to push. Each of `execution.steps`: `not_requested`, `not_started`, `running`, `done`, `rejected`, `waiting` or `unknown` |
| `push <REPO>` | — | when the repo needs confirmation | no | I get `{kind:"Pushed",commit}` after delivery or `{status:"noop",repo,branch,commit?}` on `Equal`. I check `warnings` on either result. I describe replay and auto-close under [Behaviour notes](#behaviour-notes). |
| `assign` | `--file <PATH> --session <S>` (both required) | no | no | `{}` |
| `mark` | `--session <S>` (required), `done [--note TEXT]` or `active`, `[--agent NAME]` | no | no | `{session, mark}`; asks nothing, and a done session can be auto-closed later (`git-strata mark --help`); requires `session.mark`; note 1–2000 UTF-8 bytes, tab/newline allowed; active clears metadata |
| `rm` | `--session <S>` (required), `--discard` | `--discard`: yes + confirm | no | `RemoveReport` (`data.regenerable`: paths kept under the pinned `rm.regenerable`); A full publish closes the session; run this when `data.auto_close` says it is yours. `Dirty`: mark done and report unpublished work; nothing removed, `detail.repos` / `untracked_repos` / `unresolved`; `Dirty` `changed_during_remove`: retry. `data.base_rev_unreferenced:[{kind,repo,oid}]`: no ref contains the local commit the session was based on any more; `data.base_rev_snapshot_only:[{kind,repo,oid,snapshots:[{snapshot,state,expires?}]}]`: only [snapshots](#snapshots) still keep it. Tell the human about either |
| `gc` | `--store` (also the store-wide gc: sessions removed over 30 days ago, their checkpoints and blobs, decided proposals, records of snapshots released and publish plans expired over 30 days ago, store/tmp, blob scrub; of archived sessions only the blobs; what an unreleased snapshot pins stays, its session included), `--dry-run` (with `--store`: report only). Plain `gc` also empties `store/trash` entries older than 1 h that nothing names; refused/stuck on stderr. Agents run it only when the human asks, never after `Unknown` | no | no | `{}`; `--store`: `{store: report}`; `--store --dry-run`: `{dry_run:true,preview:{...}}` |
| `du` | `--refresh` (re-size everything in the background; returns at once) | no | no | `{root,now,total,store{all,db,blobs,tmp,other,trash{...,entries,eligible{entries,reclaim_min,reclaim_max},young,floor_secs,gc}},bases{all,repos},deps{all,repos},sessions{all,list[{session,savings,...}]},savings{live,cumulative},scan{running,paused,started,active,done,queued,full,failed,unresolved,last_full},took_ms}`; `scan.unresolved`: one `{unit,error,at}` per unit whose last measurement failed (`failed` is the history); every figure `{logical,allocated,private,shared,files,exact,errors,units,stale,pending,unmeasured,complete,as_of}` |
| `skill status` | `--json` (default) | no | yes | `{embedded_version,installed_version,auto_update,last_error,blocked_reason,locations:[{agent,path,status}]}` |
| `skill update` | `--force` also rewrites current copies | no | yes | `{embedded_version,installed,updated:[agent],backups:[path],auto_update}` |
| `skill install` | `--agent AGENT` (repeatable or comma-separated, default `agents`) | no | yes | Same fields as `skill update`, limited to the selected locations |
| `skill show` | `[FILE]` (default `SKILL.md`) | no | yes | Raw embedded Markdown on success, JSON envelope on error |
| `skill auto-update` | `on` or `off` | no | yes | `{auto_update}` |
| `doctor` | `--session <S>`, `--repo <R>`, `--json` (every check, also the passed ones, and the whole timing record), `--timeout SECS` (default 30, 0 unlimited) | no | yes | `{healthy,summary:{pass,warn,fail,unchecked},scope:{session,repo},checks:[{object,check,status,reason,evidence,next,blocked_by?,timeout_ms?}],omitted,timing,elapsed_ms}`; read-only; see [`doctor` checks](#doctor-checks) |
| `daemon start` (human only, login HOME only, D38) | — | no | yes (uses launchd) | `{}` after bootstrapping an unloaded agent or kickstarting a loaded, stopped agent. `{already:true}` if running. `Unsupported` with `detail.reason = "agent_disabled"` means the human should open GIT STRATA to finish the update if one is in progress. |
| `daemon stop` (human only, login HOME only, D38) | — | no | yes (uses launchd) | `{}` after launchd confirms the service is unloaded. `{already:true}` if already unloaded. A stop that went ahead of an app launch still in flight (bounded at 75 s) adds `ahead_of_launch`, `rebootouts` and maybe `launch_child_running`. |
| `daemon status` | — | no | yes | `{running,socket,session?,holders:[],unknown_publishes:[],alerts:[],alerts_at?:[],pins_meta?:{},config?:{generation,hash,loaded_at,last_attempt,restart_required},version?,pid?,started?,activity?:[],busy?:{total,recent,truncated},volume?:{free,size,as_of,path?,mount?,name?}\|null,scan?:{running,active,queued,done,full,unresolved_n}}` |
| `resolve` | `--session <S> --repo <R>` + exactly one of `--abandon` / `--accept` | yes | no | `ResolutionReport` |
| `chain` | `--repo <R>` + exactly one of `--accept-origin <replay\|drop>` / `--restore` | yes (`--restore` may also confirm) | no | `{repo,choice,outcome?\|refs_moved?}` |
| `config reload` | — | no | no | ReloadReport in data; exits 0/1/2/3/4 |
| `config relax <REPO>` | — | yes + confirm | no | — |
| `handoff init` | `--session <S>`, `--flow <NAME>`, `--ticket <TEXT>`, `--keep-days <N>` (default 14), `--json` | no | yes | `{run_id,handoff_dir,manifest,session,pruned}`; absolute paths, nullable session ID, `pruned` lists deleted run IDs |
| `handoff path` | `--run <RUN_ID>`, `--session <S>`, `--step <NAME>` or `--review <ROUND:SCOPE>`, `--file <FILE>`, `--create`, `--plain` or `--json` | no | yes | `{run_id,path}` or the path plus newline with `--plain` |
| `handoff verdict` | `--run <RUN_ID>`, exactly one of `--step <NAME>` / `--review <ROUND:SCOPE>`, `--status <STATUS>` with optional `--summary <TEXT>`, `--blocking <N>`, `--non-blocking <N>`, `--artifact <NAME=PATH>` (repeatable), or `--from-file <PATH>`; `--json` | no | yes | `{run_id,path,verdict}`; omit both write modes to read |
| `handoff prune` | `--run <RUN_ID>`, `--older-than <DAYS>`, `--keep <N>`, `--dry-run`, `--json` | no | yes | `{pruned,would_prune,skipped:[{path,reason}]}`; deleted or previewed run IDs |
| `webhook emit` | `--event <EVENT>`; optional `--hook <NAME>` (repeatable), `--event-id <ID>`, `--run <RUN_ID>`, `--flow <NAME>`, `--session <ID>`, `--ticket <TEXT>`, `--step <NAME>`, `--status <TEXT>`, `--reason <TEXT>`, `--gate <NAME>`, `--action <COMMAND>`, `--resume <COMMAND>`, `--verdict-file <PATH>`, `--summary <TEXT>` or `--summary-file <PATH>`, `--sync`, `--dry-run` | no | no | `{event_id,bytes,clipped,deliveries:[{hook,state,why?}],body?}` ([states](#outbound-webhooks)) |
| `webhook test <NAME>` | Enabled hook name | no | no | Redacted `{hook,url,secret,bearer,signature_header,headers,events,request,response,audit_error}`; also in `data` on a failed probe |
| `archive stats` | — | no | no | `{enabled,shard_count,session_count,row_count,total_size_bytes,open_shards,shards:[{shard_id,rel_path,created_at,updated_at,session_count,row_count,size_bytes}]}`; one shard per month of removal |
| `archive list` | `--limit <N>` (default: all), `--offset <N>`, `--repo <R>` | no | no | `{sessions:[{session_id,shard_id,name,repo_key,state,created_at,removed_at,archived_at,checkpoint_count,publish_count}],open_shards}`, latest removal first; `name` is the ticket |
| `archive show <SESSION_ID>` | — | no | no | `{session,checkpoints:[...],publishes:[...],open_shards}` of one archived session. To look at only: it cannot be restored |
| `archive run` | `--retention-secs <S>`, `--max-sessions <N>` (0 only compacts), `--no-compact`. The daemon does this once an hour by itself; run it only when the human asks | no | no | `{archived_sessions,archived_rows,shards_touched,reclaimed_candidates,vacuumed,failed:[{shard_id,session_id,error}],open_shards}`; the sessions in `failed` stay in the store, whole |
| `session ports` | `--session <S>`, `--repo <R>` (defaults: cwd's session; cwd's repo, else every repo), or `--all` (read-only, every live workspace; unleased ones show `ports: null`, `reason: "unleased"`); `--check` (who listens on each port); `--reassign` (move exactly one workspace's lease to another block) | no | yes when the lease exists | `{leases:[{session,repo,path,tauri_app_root,ports:{web,connector,connector_mcp,aux},env:{...},check?}]}` |
| `session exec -- <CMD>...` | `--session <S>`, `--repo <R>` (exactly one workspace), `--tauri` (add `--config $STRATA_TAURI_DEV_CONFIG` to `tauri dev`), `--no-check` | no | yes when the lease exists | none: the process becomes `<CMD>` (its output and exit code) with the lease env set |
| `snapshot create` | `--session <S>` (default: cwd's session), `--strict` (refuse if anything would be left out), `--keep-days <N>` (1 to 90, default 7), `--note <TEXT>` (1–2000 UTF-8 bytes) | no | no | `{snapshot:{id,session,state,strict,complete,note,created,expires,reason,released,capture,repos,pins,held_by},warnings:[{kind,repo,message,...}]}` ([snapshots](#snapshots)) |
| `snapshot show <ID>` | — | no | no | As `snapshot create` |
| `snapshot list` | `--session <S>` (also the id of a removed session; default: all), `--all` (also released ones) | no | no | `{snapshots:[{id,session,state,strict,complete,note,created,expires,reason,released,repos:[...]}]}`, newest first |
| `snapshot drop <ID>` | — | no | no | `{snapshot,session,state,reason,already,pending:[{repo,error}],moved:[{repo,oid}],base_rev_unreferenced:[{kind,repo,oid}]}` |
| `fork` | `--snapshot <ID>` and `--ticket <T>` (both required), `--no-seed-caches` (as `new`); `--timeout SECS`, `--progress` (as `new`) | no | no | `{manifest,fork:{session,parent,snapshot,state,created,repos:{<repo>:{tracked,head,base,parent_generation,parent_checkpoint?,ref,checkpoint?}}},warnings:[{kind,repo,message,...}]}` (the `parent_*` warnings have `repos` instead of `repo`) ([forks](#forks)) |
| `compare` | `--parent <S>` (required; also the id of a removed session), `--no-checks` (files and packages only); `--timeout SECS`, `--progress` (as `new`) | no | no | `{parent,groups:[{snapshot,start:{repos:{<repo>:{head,deps,checks}}},forks:[{session,ticket,comparable,differs:[{reason,repo,message}],repos:{<repo>:{totals:{files,added,removed,uncounted},files:[{path,change,from?,added?,removed?}],install_inputs,packages,left_out,deps:{set,drift},checks,omitted?}}}]}],not_compared:[{session,error}],next}` ([compare](#compare-forks)) |
| `merge` | `--from <S>` (the fork) and `--into <S>` (its parent), both required; `--dry-run`, `--allow-cwd`, `--allow-cwd-holders` (as `sync`) | no | no | `{from,into,dry_run,clean,merge?,snapshot?,repos:{<repo>:{since,fork_from,fork_to?,before?,after?,files:[{path,change,from?}],merged,lww,conflicts:[{path,kind,ours_path,theirs_path,base,ours,theirs,hunks}],install_inputs,now_ignored?,now_visible?,old_tree?,omitted?}},left_out,warnings:[{kind,repo,message,...}],next}` ([merge](#merge-a-fork)) |

Workers with `daemon.seal_check` also return `data.seal_check` (`{idle, blockers, more}`, what would make
a seal refuse).

Workers with `daemon.request_stop` mark a `grep` or `files` row (in `inflight` and in a `request`
blocker) `orphaned: true` once its client has closed the connection, and `stopping: true` once a
drain, handover or daemon shutdown told that orphaned request to stop. Such a row stays until its handler returns. A request
whose client is still connected is never stopped.

Workers with `daemon_status.store_writer` also return `data.store_writer`
(`{op, since, elapsed_ms, waiting}`): the store operation every other write waits
for, and how many do. Read it when commands hang: a large `elapsed_ms` with
`waiting` above 0 is a slow daemon operation such as `gc_repo`, not a fault of
your command. Wait, or tell the human; do not repeat the command. `op`, `since`
and `elapsed_ms` are null while nothing is written.

Workers with `daemon_status.catch_up` also return `data.catch_up`
(`{idle_after_secs, idle: [{session, repos}]}`): the checkouts that the daemon leaves
behind main because nobody uses their session ([sync.md](sync.md)). That is no fault.
Do not sync the sessions of others for it. It is null when the daemon cannot read its
store.

Workers with `daemon.handover` also return `data.handover`. It is null when
idle. During parking, `to` is the target worker PID, `parked` counts held
requests, and `waiting_on` lists inflight work and counts background passes.
A cross-session diff, grep or files request can also be parked. Abort resumes
parked requests in order. Terminal stop returns retry-safe `Busy upgrading`
for each untouched frame.
Leave a pending command running while it waits for its reply.

`daemon status` also copies `draining`, `inflight` and `store_schema` when
the daemon reports them. For a sealed Move, it prints a reminder to finish
or cancel in GIT STRATA. Only the App manages the drain lease. An announced version below the floor
returns `Unsupported daemon_too_old` on that same status call.

`daemon status` copies `config` when the daemon returns it; the field is absent
when down or omitted by an older daemon. `generation`, `hash` and `loaded_at`
describe the active catalog. `last_attempt` is null before any reload attempt,
then the report plus `at` and a rejection `reason` when present;
`restart_required` lists restart-only fields from that attempt.

When `features` contains `daemon_status.activity`, `daemon status` also copies
the daemon's `version`, `pid`, `started`, `activity` (long work in flight:
`{id,kind,origin,repo,session,started,elapsed_ms,step_elapsed_ms,...}`), `busy`
(`Busy` replies of the last 10 min, `recent[]` items
`{at,method,session,reason,scope,holder,holder_session}`), `volume` (the data
root's volume in bytes, null if unsampled; with feature
`daemon_status.volume_name` also its `path`, `mount` and `name`) and `scan` (size-scan counts), and
`holders[]` items gain `origin` (`request`/`background`) and `elapsed_ms`, with
`session` naming the session the holder works on. They
are informational; nothing an agent does depends on them. A `LongHold` alert
means a lock held past its threshold (30 s for a request, 30 min for background
work or a long move, rollout, base build or session creation).

For a publish involving several sessions, `activity[].session_ids` lists them
all. The desktop app also asks for `daemon_status.runs` when available. A run
error carries `code`, `reason` and `message`. For a failed background pass,
`session` and `repo` identify the first failure. A busy move can wait for the
next pass.

`checkpoint -m` with nothing changed returns the latest checkpoint instead of
a new one, unless the message of that one is strata's own (`snapshot <id>`,
`merge of <session>`); every new `--tool-call` ID records a row. `publish` records a fresh
`BeforePublish` checkpoint of each `--from` batch first, so it publishes the
selected paths' current content (no flag selects an older checkpoint).

Selectors: `--session` accepts a session id (`s-` + 8 base32 chars) or a
ticket. Without it, the session comes from the cwd. `webhook emit` is the
exception: `--session` is payload metadata only and takes an ID.
In the desktop app, I can find a session with **⌘K**, open it and click the
ticket or session ID to copy it. Clicking a shortened hash copies the full hash.

Fixed `detail.reason` values produced by the CLI: `daemon_down`,
`client_timeout` (`Busy` for reads/incomplete requests, `Unknown` for complete writes),
`timeout` (invalid timeout), `help_topic` (unknown help topic), `stale_cwd`,
`caller_cwd`, `cwd_holders`, `socket_closed`, `both_selectors`, `checkpoint_reason`, `diff_mode`,
`no_batch`, `no_choice`, `both_choices`, `not_ancestor`, `no_plist`, `snapshot_id`, `plan_id`,
`foreign_home`, `foreign_agent`,
`unknown_command` (with `detail.commands`), `args`, `repos`, `ticket`,
`assign_with_from`, `pick`, `stdin`, `not_tty` (code `NotTty`, with
`detail.command`), `push_unknown`, `launchctl`, `rpc_id`, `unknown_method`,
`rpc_failed`, `readonly_client`. From `new`: `repo_flags`, `agent`. From `add`: `add_leftover` (code `Exists`). From `rm`: `changed_during_remove` (code `Dirty`). From `session ports` / `session exec`: `reassign_one`, `ambiguous_repo` (with `detail.repos`), `cwd_mismatch`, `tauri_launcher` (with `detail.fix`), `exec`, `unleased` (a `--all` entry, not an error), `already_running` / `foreign` (code `PortInUse`), `port_unidentified` / `port_probe_error` (code `Busy`), `ports_exhausted` (`Busy`; in `session ports` an entry with `"ports": null`, not an error), `lease_changed` (`Busy`, `--reassign`: check again), `not_active` (`NoSuchSession`), `daemon_too_old` / `no_policy` (`Unsupported`: tell the human); a command `exec` cannot find is `NoSuchPath`. From `history export`: `target`, `target_protected`, `paths` (`InvalidInput`), `target_exists`, `name_clash` (`Exists`), `target_parent_missing`, `not_in_version`, `base_missing`, `content_missing` (`NoSuchPath`), `target_volume` (`Unsupported`), `content_mismatch` (`Corrupt`: tell the human). From publish: `assigned`, `chain_rewound`,
`chain_diverged`, `workspace_changed`, `plan_changed`; from a publish plan: `no_such_plan`,
`plan_running`, `plan_target_moved`, `plan_expired` (with `detail.why`), `plan_unknown`,
`workspace_changing`; from push: `replay_conflict`,
`replay_deps_unsealed`, `replay_too_long`, `chain_rewound`; from deps:
`main_moved`; from `config reload`: the daemon rejection reason (e.g. `parse`,
`invalid_config`, `restart_required`, `stale_rows`, `spawn_failed`, `recovery_failed`
for a new repo's pending-rebase reconstruction failure before publication),
`config_rejected` when unspecified, `reload_pending`, `daemon_too_old`, or
`invalid_reload_report`; from `config relax`: `not_relaxed`, `shown_required`,
`config_not_applied`, `action_changed`; from the push guard:
`url-rewritten`, `url-is-remote-name`, `empty-url`, `no-such-remote`.

For [project memory](errors.md#project-memory) I check `memory_session`,
`stale_cwd`, `memory_scope`, `memory_changed`, `memory_identity`, `memory_root`,
`memory_io`, `memory_read_limit`, `memory_query`, `memory_query_incomplete`
and `memory_lint`. I check the row reason separately.

For an `OpenFiles` refusal from `rm` I read `error.detail.open`. For auto-close
I read `data.auto_close.sessions[S].detail.open` and the sorted, distinct
`detail.pids`. Each row keeps `pid`, `command` (process name), `path` (absolute)
and `hold` (`Cwd`, `Fd` or `Mapped`). Rows for one PID are adjacent. Each
adds `ppid` (null if unavailable) and `kind` (`cwd`, `root`, `fd` or `mmap`).
A root directory keeps `hold: "Cwd"` and adds `root: true`.
I use the first row's `argv` array when available and fall back to `command`.
Arguments containing URLs and common credential values are masked. I treat
command lines as sensitive when sharing a report. I can get just the name
if the argument list is unreadable, incomplete, over 256 arguments or over
16 KiB, or if it would exceed 128 KiB of serialized argument arrays across
the report. Every hold stays in `open`. For a cwd-only holder with parent
PID 1 I may also see `tcp_ports` with up to three observed local listening
ports. Older daemons can omit all these additions.
See [recovery](errors.md#open-files-at-removal).

The client also preserves the daemon's `Busy too_many_open_files` reason when it sheds a
connection because it is out of file handles, including the null-id shed reply. Tell the
human; do not treat it as `rpc_id` or retry in a loop (see [errors.md](errors.md)).

The closed set of `error.code` values (types.md): Conflict, HeadMoved, Dirty,
Busy, NoSuchPath, NoSuchBranch, NoSuchCommit, NoCommit, NoMergeBase,
IsDirectory, NotDirectory, NotFile, Binary, NotText, NoMatch, AmbiguousMatch,
Exists, NotEmpty, NameTaken, ReservedName, ReadOnly, TooLarge, InvalidInput,
NoSuchSession, NoSuchRepo, NoSuchCheckpoint, NoSuchProposal, NoSuchView,
NotConfirmed, NotTty, OpenFiles, CrossVolume, Drift, CheckFailed,
CheckMutates, PushRefused, Unknown, Unsupported, Corrupt, PortInUse.


## Project memory

I get automatic local records from completed strict publish flows when
the CLI sends a run hint to a daemon with `memory.strict.v1`. The daemon
checks the final tests, review and delivery before recording one result
per candidate repo. I get no extra command, flag or confirmation. Older
peers can leave a gap. I check [publish status](publish.md#reviewed-publishes-plans)
for delivery and treat a `pushed` record as evidence of reaching origin
only. I verify deployment separately.

I need a running daemon with `memory.read.v1`. Outside a workspace I pass
`--session` with an active ID or an unambiguous live ticket. Inside one I
can name only that session. I get all tracked repos in name order unless
I select one. An untracked build sibling never participates.

I read `index.md` first at a `ready` bundle's absolute path. I treat that
path as local and temporary. I resolve it again after an eviction or scope
change. I use `status` when I need only the revision, counts, logical bytes,
UTC completion times and limits (256 entries and 268435456 bytes per repo).
I receive no note text from either command.

In `status` an `empty` repo has zero counts. An `unavailable` repo has null counts and
a [fixed reason](errors.md#project-memory). Both have null times, revision
and path. I check every row even on exit 0. These reads never create an
edition, start a daemon or schedule a skill refresh.

I use `git-strata memory query --limit 3 -- "pushed origin"` to find
verified records. I put options before `--` to search for literal leading
dashes. I use non-sensitive terms because process arguments can be visible.
The 1–512 UTF-8 bytes must contain a nonblank term. I split on whitespace
and match every term as a case-insensitive substring of the title or body.
I send no terms to the daemon. I take the newest hits across all selected
repos, breaking ties by ascending repo name then entry ID. I get them grouped
by repo, including empty hit lists. Each `path` is relative to that revision's
bundle. I get a UTC completion time, `committed` or `pushed`, and an excerpt
of at most 512 UTF-8 bytes. A complete search with no hits succeeds.

I use `git-strata memory lint --repo api` to verify a repo's binding,
manifest, files, hashes, direct index links, order, uniqueness and limits.
I get `passed:true` and `counts:{}` for a valid or empty repo. I count
findings by reason and stop at the first failure in each repo, for example
`counts:{"memory_manifest":1}`. I never repair the files.

I use one ten-second budget for both resolutions and the local read. A
shorter positive `--timeout` or `GIT_STRATA_TIMEOUT` wins. I get no rows
on scope or revision drift. An unavailable repo makes an explicit query
or audit incomplete. I check the [partial rows](errors.md#project-memory)
on exit 1.

## Bundled agent skill

I check `git-strata skill status` before relying on an installed copy. The CLI
and daemon embed the release's Markdown files. `installed_version` is the last
version recorded for one or more copies, or null. Each location reports
`current`, `outdated` (matches the previous manifest), `modified`, `unmanaged`
(unrecognized copy), `missing`,
`deleted`, `symlink` or `blocked`. On drift I run `git-strata skill update`
and reread the file. A blocked location needs inspection. A link is never a
write target, even if its destination is missing.

I check `last_error` for a recorded automatic failure and `blocked_reason` for
a current obstacle (`skill_xdg`, `skill_writer` or `skill_bundle_probe`).
`skill_writer` includes an unwritable state directory. Both fields are null
when clear. I report a blocked location or a failed check to the human.

The shared location is `agents` (`~/.agents/skills/git-strata`). Other IDs
select physical directories, including `claude-code`, `cc-switch` and `gemini`
(`~/.gemini/config/skills/git-strata`). Only `install` can create missing
copies. An install touches only selected locations. An update checks all of
them. Both return the number of real copies handled in `installed`, changed
IDs in `updated` and saved originals in `backups`.
The first refresh also retires just this skill from the global skills CLI
lock, backing up the file first if the entry exists.

The signed release in `/Applications/GIT STRATA.app` updates existing global
copies by default on daemon startup, with a once-per-release CLI fallback
after an app upgrade. Both signatures, the running image and the installed
version must match. Local builds support explicit updates. I use
`git-strata skill auto-update off` to opt out and `on` to resume. The setting
lives in `~/.agents/.git-strata-skill.json`. These commands work without a
daemon, network connection or project configuration. `skill show` takes an
exact embedded filename and also works without `HOME`.

## Snapshots

`git-strata snapshot create` records one verified version of every repo of a
session, so that a review or a test result can name exactly what it was about.
Requires the daemon feature `snapshot`.

- `repos.<repo>`: `{tracked,generation,head,base,checkpoint?,uncaptured,deps}`.
  A tracked repo has a new `checkpoint` (or its latest, if nothing changed). An
  untracked sibling has none: it stands at its base.
- `complete` is false when a workspace held something the snapshot leaves out.
  `uncaptured` lists it as `{kind,paths,count}`, with kind `untracked_changes`,
  `embedded_repos`, `special_files`, `mode_bits` or `seed_files` (a seed file
  that git does not ignore); `warnings` says it in words.
  Never report a result for an incomplete snapshot as covering that content.
- `deps.drift` names what no longer matches the sealed dependency set: `inputs`,
  `platform`, `toolchain`, `toolchain_unknown` or `config`. Empty means a match.
- Use a snapshot only while `state` is `ready`. The others are `capturing`,
  `expired`, `releasing` and `released`. `pins.<repo>.state` is `held` when git
  still keeps the commit.
- It keeps its checkpoints, bases, dependency sets and commits from every gc,
  also after `rm`, until it is dropped or expires. Drop what you no longer need.
- `create` reads every workspace twice, and with `--strict` three times, so it can
  take a while. If your tool timeout kills it, the daemon still finishes. If the
  daemon goes away before it answers (`daemon_down`, `socket_closed`), the snapshot
  may exist all the same. Look at `snapshot list` before you run it again.
- `snapshot drop` with something in `pending` succeeded only in part: `state` is
  `releasing`, everything stays protected, and the daemon tries again within the
  hour. A repo that is missing from the config stays `pending` until it is back.
- `base_rev_unreferenced` in the reply of a drop names a commit that nothing keeps
  any more. Tell the human, who can keep it with `git branch NAME OID`.
- An unchanged workspace keeps its latest checkpoint and that one's message. A new
  checkpoint is called `snapshot <id>`, which a publish never quotes; a
  `checkpoint -m` after it records your message, also when nothing changed.

## Forks

`git-strata fork --snapshot ID --ticket T` makes a new session that starts where
the snapshot has its session, uncommitted changes included. Use it to try several
ways forward from one unfinished state, each in a fork of its own. Requires the
daemon feature `session.fork`.

- Take one snapshot and make every fork from it. Then all candidates start equal,
  whatever the parent does meanwhile. Check `complete` first: what the snapshot
  left out is not in the forks (`warnings`, kind `uncaptured`).
- Read the other `warnings` too. `conflicts` names files the parent has not merged
  with main yet: the fork has the parent's version, and main's changes to them are
  missing. Files it merged after the snapshot are not named; a new snapshot has the
  merged versions. `deps_drift` says that the installed dependencies do not match the
  fork's inputs or this machine, so a failing test may be about them.
- Work in `data.manifest.repos.<repo>.path`, as after `new`. Nothing in a fork
  reaches the parent or another fork.
- Ignored files of the parent are not there. `.env` and other seed files and the
  build caches come from the main checkout. A `seeds_skipped` warning names one
  that was not copied because the snapshot has something in its place. Dependency
  directories are fresh clones of the sealed set, and dev ports are the fork's own.
- A fork stays on its base. `sync`, `add`, `publish` and `assign` are refused
  (`InvalidInput` `fork_candidate`). `deps propose --switch` works. `status` shows
  `forked_from`, and `forks` in the parent.
- While a fork can still be merged, its parent does not follow main by itself: its
  repos have `following: false` and `held_by_forks: true`, and a pending move to main
  waits (`auto.reason` `held_by_forks`). Leave it so. A `sync` of the parent would move
  it, and no fork it has by then can be merged any more (`forks_left` in the reply). If
  it has to go to a newer main, merge what is wanted first, then sync it, take a new
  snapshot and fork again.
- `parent_closed`, `parent_moved` and `parent_leaving` in `warnings` say that the new
  fork can be compared but not merged, at once or as soon as the parent has moved to
  what it published. For one that can be merged, fork a new snapshot of the parent.
- Report what each fork is for and what became of it. Removing one that holds
  unpublished work takes `rm --discard` and the human. That is also so for a fork that
  was merged.

### Compare forks

`git-strata compare --parent S` lists for every fork what it changed since it was made and
how its repo's `checks` come out. Requires `session.compare`. It can take as long as all
the checks of all forks; `--no-checks` is quick. When the command is killed the comparison
ends too, so run it in the background if it can outlast your tool timeout.

- Look at `start.repos.<repo>.checks` first. A check that fails there failed before any
  fork changed anything.
- Hold results against each other only within one group, and only where `comparable` is
  true. Otherwise `differs` says what else is different; repeat that when you report.
- `checks.state: "skipped"` with `reason: "deps_not_sealed"`: the fork changed what its
  dependencies are installed from. `git-strata deps propose --session <FORK> --repo R
  --switch` installs and seals them for that fork; then compare again. With `reason:
  "siblings_not_built"`: the checks need a repo that the session does not have. Run
  `error.detail.fix`, then compare again.
- The checks of a repo find all repos of the session beside it, as the fork has them.
- `seconds` is one run beside other work. Do not call a fork faster because of a small
  difference; `cpu_seconds` is steadier.
- It ranks nothing. Pick as you were told to, or report the facts and let the human pick.

### Merge a fork

`git-strata merge --from <FORK> --into <PARENT>` brings the fork's work into its parent, in
all repos. Requires `session.merge`.

1. Checkpoint in both sessions, and stop what you started that writes to the parent's
   workspaces, such as a dev server.
2. `git-strata merge --from F --into P --dry-run`. It writes nothing and succeeds also with
   conflicts: read `data.clean`.
3. For each entry of `repos.<repo>.conflicts`: write the version that is wanted into the
   file in both sessions, or undo the change in one of them. In `hunks`, `ours` is the
   parent and `theirs` the fork. `occupied` means that the parent has another file there
   that git does not list, such as an ignored one: move it away. `case_fold` with an
   `ours_path` that git ignores means that this file keeps a directory whose name differs
   in case: move it away too. Then do step 2 again.
4. `cd ~ && git-strata merge --from F --into P`, then `cd` back into the workspace: it is a
   new directory.
5. Install again if `warnings` has `install_inputs`. Run the checks in the parent. Then
   `git-strata checkpoint -m "<what the work is>"`: the checkpoint that the merge made is
   called `merge of <FORK>`, and a publish never quotes that.
6. Publish from the parent. Merge every fork you want before that: a publish can move the
   parent to a new base, and then the others cannot be merged (`HeadMoved`
   `parent_moved`).

An error with `detail.merge` stopped between two repos: `merged` have the merge,
`not_merged` do not. Once its cause is gone run the same merge again; it does not merge
anything twice. `status` shows this as `half_merged`. With `uncertain` in either of them
nobody knows whether that repo has the merge: stop, and hand `detail.merge.next`, or
`half_merged.fix`, to the human.
After any other error the parent is as it was. `data.snapshot` is the parent before the
merge, for 7 days.

Merging again later brings only what the fork did since. What you undid in the parent by
hand, or with a `restore` of single paths, stays undone. A `restore` of the whole repo to a
checkpoint from before the merge takes the merge back, and the next one brings it again.

## Handoffs

`handoff init` needs an existing store. It records the selected or cwd session's
workspaces and ticket (`--ticket` overrides it). Outside a workspace you can
start an unbound run. Save `data.run_id` for `--run`: without it, `path` and
`verdict` require the session's only open run. `--json` is the default. Check
exit status before using a `--plain` result as a path.

- `path` returns a directory unless you request a file. At run level use
  `--file manifest`; for a step use `input`, `output`, `verdict` or `log`;
  for a review use `request`, `findings` or `verdict`. `--create` allocates a
  missing step or review, not the file. Step and flow names match
  `[a-z0-9][a-z0-9_-]{0,47}`. Reviews use `1:code` through `99:code` with
  any scope matching `[a-z0-9][a-z0-9_-]{0,31}`.
- `verdict` writes create missing directories. Step: `ok`, `failed`, `blocked`;
  up to 8 artifacts, summary up to 512 bytes. Review: `approved`,
  `changes_requested`, `blocked`; nonnegative counts default to zero.
  A missing summary defaults to empty. `--from-file` takes a complete
  document matching this run and target. For a strict v2 review, add
  `--evidence {{ review.evidence }}` to `--status` or supply a v2 draft
  with the exact `version` in the request. The whole verdict must fit in 2048
  bytes. For errors see [errors.md](errors.md#handoffs).
- Keep large text in the paths for `output.md` or `findings.md`. Only those
  files and append-only `run.log` may be written directly (mode `0600`).
  Never edit `verdict.json` or `manifest.json`. `du` excludes handoffs.
- `prune --dry-run` previews across **all sessions** without writing. Real
  cleanup deletes directly, without trash. `init` tries default cleanup first.
  Live sessions, active or uncertain flows and open runs are protected, except
  that an open run idle over 30 days with a free runner lock can qualify.
  The first observation of a removed or missing linked session starts its
  retention clock. Standalone runs have no session clock.
- Delete eligible runs older than the recorded days (default 14) from closure
  or last activity for stale opens, or observed removal if later, **or** beyond
  the newest 50 closed runs. `--older-than` and `--keep` override these two
  limits for one pass (zero allowed). `--run` targets just that ID and ignores
  both thresholds, not the safety checks. Inspect `skipped` even on success.

## Outbound webhooks

Both commands require `webhook.emit`. `emit` defaults to all enabled subscribers.
`--hook` narrows the list, never widens it. The only events are the four default
subscriptions (`flow.waiting_human`, `flow.failed`, `flow.parked`, `flow.completed`)
and six opt-ins (`review.blocked`, `deps.proposal_created`, `step.completed`,
`deps.proposal_approved`, `deps.proposal_rejected`, `deps.proposal_applied`).
The daemon emits `deps.proposal_created` for new Pending proposals after the
first scan; don't emit it again from a script. It also emits the lifecycle
events: `deps.proposal_applied` when a proposal becomes Applied,
`deps.proposal_approved` just before it when that Applied was not an automatic
apply (`deps approve`, or confirm mode with no session left to move), and
`deps.proposal_rejected` when a Pending proposal becomes Superseded, also one
that every session in use got and only idle ones still lacked. A draft
superseded before it was Pending sends nothing. No approval is recorded: when
the daemon finishes what a partial `deps approve` left Pending, only
`deps.proposal_applied` is sent. Each repo's first
lifecycle scan records existing Applied and Superseded proposals without
sending, so upgrading or subscribing later never replays history. Their bodies
add `proposal_id`, `repo`, `state`, `mode` and `origin_session`.

For runner events `flow.parked` and `flow.failed` I keep the v1 body and
read these optional top-level fields when the daemon advertises
`webhook.flow_diagnostics`. I use `reason` for the run and `step_reason`
for the attempt (for example `candidate_changed`, `exit_status` or
`publish_failed`).

- I check `exit_code` or `signal` and `plan_id` for the failed attempt.
  I can open `log_path` locally when the step has a regular
  `<handoff_dir>/steps/NN-name/run.log`. I never send that file.
- I use `changed_paths` for up to 20 names relative to the candidate's
  `inputs/` and `changed_path_count` for the total. On resume I may see
  `[redacted]` when the original environment cannot be reconstructed.
- I read `error.code`, `error.reason` and `error.message` when a structured
  error exists. I limit the redacted message to 1,024 bytes. For
  `CheckFailed` I include up to 384 bytes of the check command and the
  last 512 bytes of redacted output in that message.
- I check `truncated` for fields shortened or dropped to fit 4,095 bytes.
  I mask the run reason, summary and verdict summary even when I send the
  original event shape to an older daemon. I keep secrets out of commands
  and output because redaction can miss unlabelled values.

Use the same `--event-id` (8–64 `[A-Za-z0-9._-]` characters) for the same event;
the daemon deduplicates per hook for up to 24 h. Otherwise it generates `evt-`
plus 26 random base32 characters.

`--run` takes an existing handoff ID (`r-` + 10 lowercase base32 characters).
The CLI reads its manifest, includes the absolute path as `handoff_manifest`
and fills `flow`, `session` and `ticket` from it. Explicit flags win per field.
Without `--run`, `run_id` and `handoff_manifest` are null, even with a verdict.
The daemon drops a manifest path over 1100 JSON-escaped bytes (null; see `clipped`).

`--flow` is a lowercase name, `--step` a directory name like `06-deps-gate`.
`--gate`, `--action`, `--resume` describe
`action_required:{gate,command,resume,see:null}`; they do not run
commands or authorize a gated action. Use only non-sensitive text: the outbox
stores the payload. File inputs must be regular files, not symlinks.

- `--summary-file` reads UTF-8, rejecting more than 64 KiB; mutually exclusive
  with `--summary`. The daemon cleans and clips text to fit. `bytes` is the
  body length (≤4095), `clipped` the names of shortened or dropped fields.
- `--verdict-file` reads one explicit JSON file (≤2048 bytes, `schema_version:1`).
  `kind:step` takes `status:ok|failed|blocked`, optional `summary` ≤512 bytes.
  `kind:review` takes `status:approved|changes_requested|blocked`, `round` 1–99,
  `scope` matching `[a-z0-9][a-z0-9_-]{0,31}`, a nonnegative integer `blocking`
  and optional `summary`. Only `{kind,status,round,scope,blocking,summary,path}`
  is sent. The supplied path stays as given, even if relative. A verdict's
  `run_id`, if present, must match `--run` when supplied. No artifact or
  findings file is read; without `--verdict-file`, `verdict` is null.
- By default inspect `deliveries` for `queued`, `deduped`, `rate_limited` or
  `skipped` (`why:disabled|not_subscribed`). No matches: success, `[]`; no hooks
  configured: also `note: no webhooks configured` on stderr. `--sync` waits up
  to about 11 s for first attempts: `delivered`, `retrying`, `rejected` or
  still `queued`. A successful envelope is **not** proof of delivery.
  `--dry-run` overrides `--sync`, adds the clipped `body` object and returns
  `deliveries:[]` without queueing or sending.

`test` makes one real `webhook.test` POST regardless of subscriptions (no
outbox or retries). Both commands share a limit of 60 events per hook per hour.
Inspect `data.secret` and `data.bearer` (file path/presence/mode/owner or env
name/presence; absent bearer is null), `request` (event, ID, bytes, signed time,
redacted signature), `response` (HTTP status, ok, duration in ms) and `audit_error`.
A credential failure leaves timing, signature and HTTP status null. See
[errors.md](errors.md#outbound-webhooks) for recovery.

## Group validation

Only `publish --prepare` takes `--validate-group`. It requires
`publish.validate_group` in addition to `publish.strict_plan`. Stop on
`Unsupported` / `daemon_too_old` before checkpointing. Never drop the flag.
Ordinary preparation leaves `validate_group` off the wire and runs no checks.

- Prepare and status include `data.group_validation` when requested.
  `repos[]` names the `repo`, `source` (`candidate`, `session_pin` or
  `main_tip`), `tree`, `deps`, `status`, `checks_ran` and `group_checks_ran`.
  Candidates report `inputs_hash`. Read-only siblings report `session`
  (null for main). `passed` means commands succeeded, `not_configured`
  means none, and `read_only` means an input only. A refusal can include
  `failed`, `not_run` or `already_delivered` in `error.detail.group_validation`.
- `rollout_order` is `unverified` for several candidates and
  `not_applicable` otherwise. Checks cover the final state only.
- In the repo table, `group_checks` is an ordered list of read-only commands
  in addition to `checks`. `file_groups` is a list of lists of exact
  repo-relative file paths. Both default to empty. An ordinary or planned
  publish that changes part of a file group must include real changes to
  every member. See [publish.md](publish.md#reviewed-publishes-plans).

## Flows

A flow is a JSON file (`<config dir>/flows/NAME.json`, then the main
checkout's `.git-strata/flows/NAME.json`) that the local runner executes step
by step. `flow run NAME [--session S] [--var K=V]... [--skip STEP]...
[--dry-run]` starts it, `flow resume RUN_ID [--rerun STEP | --skip STEP |
--abort]` continues it, `flow cancel RUN_ID` ends it for good, and `flow
status [RUN_ID | --session S | --all]` reads it without the daemon.
`--dry-run` creates and runs nothing; use it to check a flow first. Every
reply is one envelope when the runner stops; read
[errors.md](errors.md#flows) for each outcome. An example:
`examples/flows/release.json` in the git-strata repository.

For `examples/flows/release-strict.json`, set `strict_publish.paths` to
repo-relative paths by repo, and `strict_publish.tests` to the first steps'
names in order. Follow them with one review loop and `gate: "publish"`.
The daemon must support `publish.strict_plan`. Dry runs make no plan.

- I can set `strict_publish.message` to a string such as
  `"fix: {{ change }}"` and `strict_publish.message_for` to a map such as
  `{"hub":"fix(hub): {{ change }}"}`. I supply `change` in `vars` or with
  `--var change=TEXT`. I use only repos in `paths`. The per-repo text
  wins, then the shared text, then the latest usable manual checkpoint
  subject for this session and repo, then `strata publish ID (REPO)`.
  I use plain text and keep secrets out of messages. The plan pins the
  rendered text before tests start.
- I run tests and review in the supplied directory. I keep build outputs
  under `$STRATA_FLOW_OUTPUT_DIR`. If a step changes inputs, I check the
  failed step and its diagnostics in `error.detail` or `flow status` under
  `runs[].diagnostics`. I use `{{ review.diff }}` and the baseline repos
  under `{{ review.base }}` to compare the exact candidate. I pass the
  original evidence token as described under [Handoffs](#handoffs).
- Fix in the source session only when the loop calls `fix`. The runner
  takes fresh checkpoints and repeats all required tests before review.
  Never skip a required step or substitute another publish command.
- The strict publish gate pauses for confirmation only when the publish
  will push to a repo with `publish.push = true` and `publish.confirm = true`.
  For `detail.gate: "publish"` I give the human `detail.command` to run in
  a terminal. It resumes the flow and checks the same plan before confirmation.
  With `publish.push = false` I publish immediately to the local chain.
  Only the later `git-strata push REPO` is gated if confirmation is required.
  I read `flow status RUN_ID` for `runs[].evidence` and each verified step's
  `plan_id`.

- I run ordinary command steps with stdin `/dev/null` and no TTY. If a
  child command needs confirmation, I give the human `detail.command`,
  then run `detail.resume` after the human finishes. The strict publish
  gate above already resumes in the human's terminal. I never fake a
  terminal or edit `run.json`.
- **`review_loop`** (needs `--session`): each round writes
  `reviews/r<ROUND>-<SCOPE>/request.json`, runs `review`, then reads the
  round's `verdict.json`. A reviewer step ends with `git-strata handoff
  verdict --run RUN_ID --review ROUND:SCOPE --status approved |
  changes_requested | blocked [--blocking N] [--summary TEXT]`, with the
  long text in `{{ review.findings }}`. `approved` ends the loop;
  `changes_requested` runs `fix` and the next round, up to `max_rounds`
  (default 2), then parks with `review_rounds_exhausted` (or fails with
  `on_exhausted: "abort"`); `blocked` waits for a human (`review_blocked`).
  No verdict is `verdict_missing`, handled by the step's `error_policy`.
  `{{ review.round }}`, `{{ review.scope }}`, `{{ review.request }}`,
  `{{ review.findings }}`, `{{ review.verdict_path }}`, `{{ review.status }}`
  and `{{ review.blocking }}` are available to `review` and `fix`.
- **`gate: "deps"`** checks dependency proposals: with `scope: "session"`
  (default, needs `--session`) those from the run's session, with `scope:
  "repo"` all of them, on `repos` (default: every repo the flow names).
  Pending ones stop the run at `waiting_human` (`deps_pending`) with one
  `git-strata deps approve ID` per proposal in `detail.commands`; those are
  the human's (Touch ID or TTY). After they approved, `flow resume` checks
  again. A replaced proposal is judged by its replacement. In a repo with
  `sync.deps = "apply"` nobody has to approve one: it stops the run only
  while its dependencies are not installed (not yet, or the install failed),
  or while the daemon is down or too old to tell the mode.
- **In the background**: `flow run NAME --detach` returns once a runner of its
  own has taken over the run. `data` has `run_id`, `state` (`queued`), `pid`
  and `log` (`<run_dir>/runner.log`). Follow the run with `flow status RUN_ID`.
  If the call fails but `data.run_id` is set, the run exists: resume or cancel
  it instead of starting another one.
- **Waiting for the lock**: a run whose flow has a `lock` parks with
  `lock_unavailable` while another run holds it. With `--queue` it waits its
  turn instead, in the order in which the runs were started, also across a
  daemon restart. `--settle-secs N` (0-600) also waits until the lock has been
  free for N seconds; it implies `--queue`. Both need a flow-level `lock` and
  the daemon feature `flow.queue`. If the `cutoff` passes meanwhile, the run
  parks with `cutoff_while_queued`. A resumed run queues again behind the
  others. `flow status` shows `data.queues`, and the position and the holder
  in a waiting run's `queue`.
- **Pre-wait before step 1**: `--wait-pid PID [--settle-secs N]` starts step 1
  only after that process has exited, and N seconds after its exit. It waits
  while it holds the lock. The process is identified when you run the command,
  so a reused PID never hangs the run; if it has already exited, the run goes
  on at once, without the delay (with `--queue`, the delay applies to the lock
  instead). A flow can also set `"wait_until": {"command": "...",
  "interval_secs": 5, "settle_secs": 0, "timeout_secs": N}`: the runner
  repeats the shell command until it exits 0, and goes on doing so for
  `settle_secs`; after `timeout_secs` the run parks with `wait_until_timeout`.
  Both work with `--detach` and stop at the `cutoff`. `flow status` shows
  `prewait` (`phase`, `detail`, `probes`, `last_exit`); probes log to
  `flow/prewait.log`.
- **`flow cancel RUN_ID`** ends an unfinished run, with or without a runner:
  its step gets SIGTERM and after 10 s SIGKILL, its locks are released, and
  the state is `canceled`. There is no way back; to go on later, leave the run
  parked. Repeating it is safe. Cancel only your own runs, or when asked.

## Behaviour notes

On `push REPO` I get a successful no-op with exit 0 only if the chain
already equals origin. I still follow the confirmation rules. On delivery
I check `closed` and `auto_close` for any done-marked sessions judged.
Without confirmation I also get `replayed` (`{from,to,onto,commits,checks_ran}`
or null) and `rebases`. I handle `replay_conflict`, `CheckFailed` or
`replay_deps_unsealed` before a replay can push anything.
I check `data.warnings[]` for `kind: "CheckoutCommits"`. I report its local
`branch`, `count`, up to five newest `shas` and `message`. Only the publish
chain goes to origin. A warning leaves the exit status unchanged.

- In `upstream.repos.R`, optional `shared_paths` lists files changed on
  both sides. `overlap_paths` names confirmed text overlaps. Each list
  shows up to 20 paths. `shared_count` and `overlap_count` include any
  additional paths. An absent overlap count leaves the result unknown.
  The Stop hook uses `overlap_escalation_new` to avoid repeating a notice.

- In `upstream.repos.R`, `conflicts` lists files kept on a move.
  `retained_generated` lists the generated subset as
  `{path, pattern, target, retained_at}`. Regenerate it against the current
  base, verify it and run the `--resolved` fix. Older replies can provide
  only `conflicts_since` and the current policy hint `conflicts_regenerable`.
  A blocked auto-sync separately reports
  `auto.reason = "conflicts"`, `auto.detail.paths`, `auto.target`,
  `auto.since` and `auto.attempts`. See [sync.md](sync.md).

- `checkpoint` may record more than one repo of the session: every path is
  mapped to the session repo whose workspace contains it; paths outside the
  session are skipped. With no paths, every tracked repo of the session is
  scanned. `data.checkpoints` has one row per repo recorded.
- `-m` records a new checkpoint only when something changed since the
  latest one; with no change it returns that latest checkpoint (its id and
  message, not yours). `--tool-call ID` is idempotent per (session, repo, ID):
  every new ID records a row (even with no change), and repeating it returns
  the same rows.
- `history` is read only: it never changes a session, workspace or checkpoint, and
  `--path` is always from the repo's root. `data.session.state` is `open`,
  `closed` or `archived`. For a closed session, `data.session.retention` says from
  when `gc --store` may delete it (30 days after it closed). An archived one keeps its
  checkpoints and changed paths, but its bases and file contents may be gone.
- In `history diff`, `same_base: false` means the session moved to a newer main between
  the two checkpoints: what main changed is part of the diff. `truncated: true` means
  a limit left something out. For `file_limit`, go on with `--cursor`. For
  `file_too_large` or `text_limit`, narrow with `--path` or raise the limit.
  `work_limit` (the lines take too long to compare) is fixed: narrow with `--path`, or
  `history export` both files and compare those. A file's `content.type` is `text`,
  `same`, `binary`, `symlink`, `omitted` or `unavailable`.
- `diff` lists the changed paths and their kinds against the base, from
  current workspace content, checkpointed or not. `diff --between A B`
  also previews paths both sides changed (`both[].preview`, `Clean` or
  `Conflict` hunks). Identical files are not listed; binary / >64 MiB entries
  carry `code: "Binary"` / `"TooLarge"` instead of a preview and the call
  stays ok.
- `grep` with no hits is `ok` with `"hits": []` (not an error). Skipped binary
  or oversized files are listed in `data.skipped`.

Sync replies, resolution flags and every sync reason: [sync.md](sync.md).

## `doctor` checks

`git-strata doctor` reads and reports; it changes nothing, starts nothing and
works without the daemon. `ok` is true whenever doctor ran: read
`data.healthy` and `data.checks`. One check that did not pass makes `healthy` false,
also a `session_idle`, which is no fault. Pass your own `--session S`: without it the
findings of every session are listed. Without `--json` only what did not pass
is listed, the worst first, at most 20 (`omitted` counts the rest).

- `status`: `pass`, `warn` (waits for someone), `fail` (broken), `unchecked`
  (not looked at, never a pass: `blocked_by` names the check in the way,
  `timeout_ms` is the time it had).
- `next`: `{by, run, note}`, null on a `pass` and on a blocked check. `by` is
  - `agent`: run it;
  - `session_agent`: it changes the session it names. Run it when that session
    is yours; for any other session tell the human;
  - `human`: print `run` (or `note` when `run` is null) for the human and stop.
- A `pass` can have a reason too: work under way (`running`, `creating`,
  `adding`, `removing`, `moving`, `restoring`, `installing`,
  `fetch_unfinished`, `old_tree_kept`), something that comes by itself
  (`awaiting_install`, `ready`, `awaiting_publish`, `waiting_for_publish`,
  `waiting_for_install`, `held_by_forks`: main, once no fork of the session can
  be merged into it any more; and on a publish of unknown outcome `landed`,
  origin has its commit, or `not_landed`, nothing was sent: the next publish to
  the repo closes both) or nothing to check (`not_tracked`, `not_following`,
  `no_deps`, `no_fetch_recorded`, `never_fetched`, `nothing_published`,
  `not_compared`, and `not_configured` on a proposal: its repo left the
  config).
- An install with a null `proposal` in `daemon status` belongs to a request
  such as `new` or `sync`. It does not clear an `install_stalled` finding for a
  proposal in the same repo.

| Object | Check | Reasons that are no pass |
| --- | --- | --- |
| `skill` | `sync` | `skill_drift` for differing or blocked copies, `skill_sync_failed` for a recorded failure or blocked automatic update, `skill_state` for unreadable state. Read-only even when automatic updates are on. |
| `memory` | `root` | I check for unsafe permissions (`memory_root`), unsupported formats (`memory_schema`) and a full or persistent backlog (`memory_backlog`). I check support for `memory.read.v1` under `daemon/capabilities`. |
| `config` | `readable` | `no_config`; `invalid_input` with `evidence.position`, or `rule`, `repo` and `field` |
| `daemon` | `running` | `daemon_down`, `not_answering`, `timeout`, `lock_unreadable`; there but not ready, so not to be restarted: `starting`, `upgrading`, `store_unavailable` |
| | `version`, `capabilities` | `daemon_older`, `cli_older`, `daemon_too_old`, `client_too_old`, `store_schema_older`, `features_missing` |
| | `accepting` | `draining`, `sealed` (the app's update or move) |
| | `config` | `not_applied` (run `config reload`), `restart_required` |
| | `warnings` | `daemon_warns`: `evidence.warnings`; the text is in `daemon status`. An `UnknownPublish` is left to `publish:N` |
| `store` | `open` | `store_missing` (none was made yet, or its volume is not mounted), `store_db_missing` (the data is there, the database is gone), `store_not_migrated`, `cli_too_old`, `store_compacting` (for a moment: run doctor again), or `Corrupt`'s reason |
| | `integrity`, `leftovers` | a failed `quick_check`; `removed_session_dirs` (both only without `--session` / `--repo`) |
| `publish:N` | `finished` | `publish_interrupted`, `publish_unknown`: do not publish again, tell the human. What ends it depends on where its commit is: a push, `chain`, a restart of the daemon, or something no command does. `next` says which |
| `proposal:N` | `decided` | `awaiting_approval` (repos with `deps = "confirm"`), `install_failed`, `install_stalled` (the daemon does not get to install it) |
| `repo:R` | `checkout` | `not_configured`, or git's reason |
| | `memory` | I check only the requested repo or tracked repos of a named active session. I leave `memory_cleanup`, `memory_identity`, `memory_manifest` and `memory_read_limit` for owner inspection. A missing edition on first use passes as `empty`. |
| | `fetch` | `fetch_failed`, `no_tracking_ref` |
| | `chain` | `unpushed`, `chain_diverged`, `chain_rewound`, `no_tracking_ref` |
| | `checkout_commits` | For `outside_publish_chain` I report `evidence.branch`, `count` and `shas` to the human. With `count_is_lower_bound: true` I report at least 1,001 commits. I treat this warning as optional because the comparison can time out. |
| `session:S` | `state` | `create_interrupted`, `rm_interrupted`, `state_unknown` |
| | `leftovers` | `add_leftover`: what a failed `add` left |
| `workspace:S/R` | `files` | `workspace_missing`, `git_file_missing`, `shadow_missing`, `shadow_invalid`, `move_failed` |
| | `deps` | `deps_drift`, `deps_set_missing` |
| | `sync` | `behind_main`, `sync_conflicts` (regenerate `evidence.generated`, [sync.md](sync.md)), `session_idle` (behind only because nobody uses the session: leave it, or sync it when you go on with it), `sync_pending`, `sync_stuck`, `waiting_for_push` (neither the daemon nor `sync` moves the session before the human's push), `base_diverged` (the chain comes first) |
| | `trees` | `old_tree_kept` (stale), `old_tree_changed`, `move_leftover`, `move_interrupted` (no other move begins before the human's step, so it blocks `deps` and `sync`), `restore_interrupted` |

A read that fails is a `fail` with that error's own reason and `evidence.code`;
`unreadable` means the user may not read the path. On any check,
`probe_panicked` and `not_reported` are bugs in doctor, and `no_thread` means
that the system was too busy to look: run it again. A session that is being
created or removed has no workspace checks. With `--repo R` only the sessions
that have R are looked at.

`timing` (daemons with feature `daemon_status.stages`) says where the daemon's
work of the last 10 minutes spent its time: `lock_wait`, `scan`, `clone`,
`hash`, `store_tx`, `check`, `git_op`. Stages nest, so they do not add up to
`elapsed_ms`. By default it is `{available, window_s, truncated, slowest}`: the
three slowest operations with their `longest` stage; `truncated` means the
daemon had more slow ones than it keeps. With `--json` it is the daemon's whole
record: every kept operation in `slow`, and `operations` and `totals`, which
count all work since the daemon started. `--session` / `--repo` list only
operations that name it. Without the feature or an answer it is
`{available:false, blocked_by | timeout_ms | error}`.

## `du` figures

Read-only, from the daemon's cache (about 1 s). `as_of` is when a figure was
measured; `stale` / `pending` count units being re-sized in the background.
`logical` = file lengths; `allocated` = blocks per file (a shared clone extent
counts once per file); `private` = blocks only that file owns (APFS private
size); `shared` = allocated - private. A unit's real cost lies between
`private` and `allocated`; freeing it may free less if a base or another
session shares its blocks, and Time Machine snapshots can hold freed blocks.
`savings.live` = logical - private of live sessions; `savings.cumulative`
counts only sessions recorded since `since` (earlier: unknown).
Only `--refresh` measures trash (what it could not measure is tried again after
10 min). `unmeasured` counts the trash entries without a size, which every figure
leaves out; no scan is coming for them, so do not wait for it to drop. Trash sizes
do not expire, so the `as_of` of `total` and `store.all` ignores them. Without the
feature `du.trash_on_request` they count as `pending`.
`store.trash.eligible` is what `git-strata gc` would try to delete; agents do
not run `gc` unless asked. `gc` only renames eligible trash into
`store/trash-purge`; the daemon deletes in the background (`daemon status`
`purge`). `gc --purge-now` skips the 1 h floor, never the reference checks.
The desktop app requires `gc.purge` and `gc.guarded` to start GC. With the latter
it requests exclusion against other collections, publishes and pushes. The CLI
does not request this guard. Never use it to bypass a refusal in the app.

R2 additions: `new T --repo R --base LOCAL_REV` parks at a local commit at or
ahead of main. For several repos, repeat `--base R=REV`; repos without it use
main_tip. It cannot be combined with `--repos`. `publish -m TEXT` repeats as
paragraphs; `--message-for R=TEXT` overrides a repo. New fields require
`new.base` / `new.no_seed_caches` / `publish.message`; old daemons refuse unsupported requested
features before creating/publishing anything. Status adds `ahead` and base_only
for commits on neither the publish target B nor main_tip.

## Desktop menu-bar states

The desktop's read-only tray distinguishes Down (red slash), Alert (red triangle), Checking
(dim ellipsis), Waiting (amber dot), Conflict (violet diamond), Syncing (teal ring), and Normal.
Checking means stale/missing input or unavailable session upstream detail; it is not proof
that the daemon stopped. Conflicts need the session agent and do not count as human waiting.
A non-conflict auto-deferral older than 24 hours appears as one Deferred item per repo,
excluding sessions already covered by stuck apply proposals. Config relax items open Daemon.
Error-class warnings may persist until the cause is dealt with and the human restarts the
daemon. The tray never acknowledges, snoozes, approves or performs daemon writes.
**Open at login** is off by default in the app's Settings (from the Versions modal).
When on, the installed app starts in the menu bar after login without opening the
window. Do not write or delete `~/Library/LaunchAgents/io.github.dickwu.git-strata.login.plist`
yourself, and do not use `launchctl` on that label.


### Config reload

After editing config.toml, run `git-strata config reload`. Its ordinary envelope
`data` contains `outcome` (applied/unchanged/rejected/pending), `generation`, `repos`,
`added`, `changed`, `restart_required`, `pending_relax`, and `reasons`. Check the
repo name in `repos`, even on unchanged (the poll may already have applied it).
Exit 0: applied/unchanged; 2: rejected, old catalog kept; 3: pending, rerun; 4: old
daemon, ask the owner to restart. Other failures use exit 1. No TTY is required.
Relaxations still require the human's `config relax`. Busy/pins_tightened ends the
current operation; rerun from the command boundary. Landed publish rebases can
report Deferred/pins_tightened and are retried by catch-up. Do not restart the
daemon, use launchctl, or add a repo via an unimplemented add-repo command.
