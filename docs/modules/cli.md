# cli

**Crate**：`crates/git-strata`（bin `git-strata`）· **设计来源**：design.md §5、§6、§8、§9 不变量 3、6、7 · **邻居版本**：daemon 方法表以本文冻结的名字为准（T13 可并行改写，不跟它的草稿改名），confirm.md @229f4e3，types.md 的 JSON 约定与闭集 `Code`，config.md 的 `needs_human_confirm`

> 本文按 module-rulings.md 写：「T14 cli」，以及标了 T14 或 Everyone 的增补。后写的裁定压过本文初稿里冲突的句子，冲突记在 §9。`require_tty` 在这里，不在 daemon。需要 RPC 的子命令对应 daemon 的方法，方法名不改；`handoff` 只操作本地文件。成功与失败缺省都是一行 JSON：`{ok, data, error}`。`data` 总是有，空时是 `{}`。零命中的 grep 是空列表。确认类命令在非 TTY 上、在连接 daemon 之前拒绝。没有环境变量、没有 flag 能跳过确认。cli 不发明 `Code`。

## 1. 职责与边界

cli 是人与钩子的入口。它不持有 repo 锁，不进会话队列，不弹 LocalAuthentication 框（那是 daemon 经 confirm 做的），不签发、不校验 `ConfirmToken`。它做的是：解析参数、检查 TTY、把人要看的计划打到 stderr、把参数收成一次 RPC、把回答打成一行 JSON。

- **做**：§3 的子命令；`git strata` 与 `git-strata` 是同一个二进制（D1）；Claude Code 的 `PostToolUse` / `SessionStart` 命令行；daemon 没在跑时的只读路径。
- **不做**：不调用 `strata-confirm`。不自己 `Command::new("git")`（要 git 的只读路径走 gitio 已经规定的函数）。不新增错误码。不提供跳过确认的 flag（design §11 第 5 条，不变量 7）。`skill update --force` 也会重写内容已经一致的本地副本，不影响任何确认要求。不自动批准被取代的提议，不自动处理 Rewound / Diverged 的发布链，不在没有人选的情况下处理失败的移动。

输出风格借用 `gwd`：机器只读这一行 JSON；成功退出 0，普通错误 1；`config reload` 另用 2（拒绝）、3（pending）、4（旧 daemon）；分支只看 `error.code`，不看 `message`。给人看的提示只写 stderr，不进 JSON（types.md §7）。

daemon 没在跑时，只读命令直接读 store 与工作区。`handoff` 的读写都不需要 daemon。需要 daemon 的写命令失败并说明要请人先跑 `git-strata daemon start`（agent 不自己起停 daemon，D38）。

## 2. 依赖

| 模块 | 用到的 |
| --- | --- |
| daemon | lib 里的 RPC 类型。方法名见 §3，一一对应。cli 依赖 `strata-daemon` 的 lib，不依赖 bin |
| handoff | `Layout`、`HandoffFile` 与 v1 清单和判定文件；目录、锁和写入约定见 [handoff.md](handoff.md) |
| types | `Code`、`StrataError`、`Action`、`RunId`、`SessionId`、`RepoName`、`RepoPath`、`CheckpointId`、`ProposalId`、`Checkpoint`、`PushOutcome`、`SessionManifest`。信封见 §4 |
| confirm @229f4e3 | 不调用 `require`。只在确认类命令上先 `require_tty`。等人的上限要大于 confirm 的 `PROMPT_TIMEOUT + CANCEL_GRACE`（60 s + 5 s） |
| session | 本地只读路径打开 `Sessions`（session.md：cli 只在 daemon 没在跑时自己打开）。`resolve`、`select`、`status`、`resolve_failed_move` 的结果类型 |
| deps | `open_proposals`、`Proposal`。批准时展示的就是这条 `Proposal`，不另造一种计划 |
| search | `grep`、`files`、`Hit`。零命中是空 `Vec` |
| publish | `diff_between`、`PushOutcome`。链的判定不在 cli 重写 |
| config | `RepoConfig::needs_human_confirm`（`publish.confirm \|\| deploy_on_push`；[实现时补的决定]（2026-10-26，peilin："将api 也改为不用确认"）改为只看 `publish.confirm`，`Pins::needs_confirm` 取钉住的 `confirm` 与文件的较严者）。读 `~/Library/Application Support/git-strata/config.toml` |

crate 依赖到 `strata-daemon` 的 lib 为止，不含 `strata-confirm`（types.md §8）。外部 crate：`clap`、`serde_json`、`libc`（`isatty`）。

**上游要求**（方法表里还没有、T14 的后写裁定要求有命令。名字若 daemon 已定成别的，改本文，不改行为）：

1. `resolve_move`：包装 `session::resolve_failed_move`。人在 status 里看过现场之后选 Abandon 或 Accept，没有选择就不运行（「Resolving a failed move」）。
2. `chain_resolve`：包装 publish 对 Rewound / Diverged 的显式处理。`--accept-origin replay` 与 `--accept-origin drop` 不推送，不取凭据。`--restore` 才推：只在 `is_ancestor(o, c)` 时是快进，否则在任何 push 之前以已有的 `InvalidInput` 拒绝，不加码；仓库要确认时用已有的 `PushDeploy`，不新加 `Action` 变体。gitio 从不强推。推送与链/锚点事务在 repo 写锁里，由 daemon 拿锁，cli 不拿（「Every update of a ref main_tip reads runs under the repo lock」）。
3. 钉住的 `deploy_on_push` / `publish.confirm` / `publish.push` 写在配置目录里的哪个文件，由 daemon.md 点名。cli 只读它，用来在连接之前决定要不要 `require_tty`。

调用方：人的终端，以及 Claude Code 钩子。没有别的 crate 调用 cli。

## 3. 公开接口（Rust）

```rust
/// stdin 是终端才返回 Ok。否则 Code::NotTty，message 说明这条命令要在终端里跑。
/// 不读环境变量，不看 flag。失败时还没有连接 socket。
pub fn require_tty() -> Result<(), StrataError>;
```

子命令与冻结的方法名：

| 命令 | daemon 方法 | TTY | 确认 |
| --- | --- | --- | --- |
| `git-strata new` | `new` | 否 | 否 |
| `git-strata add` | `add` | 否 | 否 |
| `git-strata status` | `status` | 否 | 否 |
| `git-strata checkpoint` | `checkpoint` | 否 | 否 |
| `git-strata restore` | `restore` | 否 | 否 |
| `git-strata history list` / `show` / `diff` | `history_list` / `history_show` / `history_diff`（读）；daemon 没在听时只读 store | 否 | 否 |
| `git-strata history export` | 不连 daemon：只读 store，在本进程里建一个新目录 | 否 | 否 |
| `git-strata memory path` / `status` | `memory_resolve`（只读），我只连接已运行的 daemon | 否 | 否 |
| `git-strata memory query` / `lint` | 我在本地读取前后各调用一次只读的 `memory_resolve`，不发送查询文本 | 否 | 否 |
| `git-strata grep` | `grep` | 否 | 否 |
| `git-strata files` | `files` | 否 | 否 |
| `git-strata diff` | `diff` | 否 | 否 |
| `git-strata deps propose` | `deps_propose` | 否 | 否 |
| `git-strata deps approve` | `deps_approve` | 是 | `DepsApprove` |
| `git-strata deps list` | `deps_list` | 否 | 否 |
| `git-strata handoff init` | 本地文件，只读 store | 否 | 否 |
| `git-strata handoff path` | 本地文件，按会话选择时只读 store | 否 | 否 |
| `git-strata handoff verdict` | 本地文件，按会话选择时只读 store | 否 | 否 |
| `git-strata handoff prune` | 本地清理，只读 store | 否 | 否 |
| `git-strata webhook emit` | `webhook_emit`（写） | 否 | 否 |
| `git-strata webhook test` | `webhook_test`（写） | 否 | 否 |
| `git-strata flow run` | 本地文件；流程声明锁时 `flow_lock`（写；`--queue` 时先排队，要 `flow.queue`），配置有 webhook 时 `webhook_emit`（写） | 否。步骤的子进程没有 TTY，闸门命令让运行停在 `waiting_human` | 否 |
| `git-strata flow status` | 本地文件；`flow_locks`（读，不可用时只记 `locks_error`） | 否 | 否 |
| `git-strata flow resume` | 同 `flow run`，流程取自 `flow/resolved.json` | 否 | 否 |
| `git-strata flow cancel` | 本地文件；流程有锁时 `flow_lock`（写）：离队，以及没有 runner 时释放挂起的锁，后者连不上 daemon 就拒绝 | 否 | 否 |
| `git-strata publish` | `publish`（总是先 `checkpoint`，再 `publish_plan`） | 是，当这次还要提交的仓库里有要推且钉住的值要确认的（review-2 N2） | 每个这样的仓库一次 `PushDeploy`，在该仓库 `commit_tree` 之前。不推的仓库、已经落地的仓库不确认 |
| `git-strata publish --prepare [--validate-group]` | `publish_prepare`（写；先 `checkpoint`） | 否 | 否。不提交也不推送 |
| `git-strata publish --plan` | `publish_execute`（写；先读 `publish_status`） | 是，当计划里还没做的仓库要推且要确认 | 同 `publish`。计划 id 不是凭据，每次执行都重新确认 |
| `git-strata publish status` | `publish_status`（读） | 否 | 否 |
| `git-strata push` | `push` | 是，当仓库要确认 | `PushDeploy` |
| `git-strata assign` | `assign` | 否 | 否 |
| `git-strata mark` | `mark` | 否 | 否 |
| `git-strata rm` | `rm` | `--discard` 时是 | `RemoveDiscard` |
| `git-strata gc` | `gc` | 否 | 否 |
| `git-strata snapshot create` / `drop` | `snapshot_create` / `snapshot_drop`（写） | 否 | 否 |
| `git-strata snapshot show` / `list` | `snapshot_show` / `snapshot_list`（读） | 否 | 否 |
| `git-strata fork` | `fork`（写） | 否 | 否 |
| `git-strata compare` | `compare`（写） | 否 | 否 |
| `git-strata merge` | `merge`（写） | 否 | 否 |
| `git-strata du [--refresh]` | `du` | 否 | 否 |
| `git-strata skill` | 本地读写全局技能副本，使用二进制内嵌文件，不发 RPC | 否 | 否 |
| `git-strata doctor` | 只读：daemon 持有实例锁时 `daemon_status`，其余只读 store、本地 ref 与文件系统（见 Doctor） | 否 | 否 |
| `git-strata daemon start` | — | 否 | 否 |
| `git-strata daemon stop` | — | 否 | 否 |
| `git-strata daemon status` | `daemon_status` | 否 | 否 |
| `git-strata resolve` | `resolve_move`（上游要求 1） | 是（D18） | 否。没有 `Action` 变体，不弹框 |
| `git-strata chain` | `chain_resolve`（上游要求 2） | 选择本身要 TTY（D18）。不要确认的仓库分叉时，`push` 自己无头重放（publish.md D2a），`chain` 本身不变。`--restore` 且仓库要确认时，连接前再按 `push` 的钉住值查一次 | `--restore` 且要确认：`PushDeploy`。`--accept-origin replay` / `drop`：不取凭据 |
| `git-strata config reload` | `config_reload`（先限时 5 s 探测 `config.reload` feature） | 否 | 否 |
| `git-strata config relax` | `config_relax` | 是 | `ConfigRelax`。`require_tty` 之后连接并弹框，与其他确认命令相同。不因文件变化而跑，也不处理收紧 |
| `git-strata session ports` | 先只读 open store；没有租约时 `ports_ensure`，`--reassign` 时 `ports_reassign`，`--all` 不调 | 否 | 否 |
| `git-strata session exec` | 同上，没有租约时 `ports_ensure` | 否 | 否 |

`git-strata daemon start` 查询本登录用户的 LaunchAgent。未加载时执行 `bootstrap`，已加载但未运行时执行不带 `-k` 的 `kickstart`，已启用且运行时返回 `{already:true}`。plist 缺失返回 `InvalidInput no_plist`，已禁用返回 `Unsupported agent_disabled`，请在 GIT STRATA 中完成升级。无法从 `print` 核验已加载 job 的 plist 时，拒绝启动。`stop` 执行 `bootout` 后每 100 ms 查询一次，最多等待 10 s。只有目标 label 和 GUI 域的明确未找到回复（退出码 113）才证明卸载。其他初始查询失败为 `Unknown launchctl`（`step: print`），等待超时为 `step: bootout_wait`。两个命令均供人使用，不连接 socket，且保留 D38 的登录 HOME 和外部 plist 检查。两个命令都先拿 `~/Library/Application Support/git-strata/launch.lock` 上的启动闸门（与 app 自己发起的启动互斥，最多等 30 s。`start` 拿不到为 `Busy launch_in_flight`，什么都不改；`stop` 拿不到也照常进行：不经闸门原子写意图、bootout、再复查，回复带 `ahead_of_launch: launch_gate_held`，复查期间 app 仍持有闸门就算启动子进程还在，见下）。`stop` 在闸门内先持久写 `stop_intent.json`（job 已卸载时也写），写不进去就不停，回 `Unknown stop_intent_unwritable`；闸门一直持有到确认卸载。`stop` 还会等 app 留下的 `launch_inflight.json`，但最多 75 s（app 对 launchctl 子进程的硬上限加余量）：到时还没消失，或已过上限而 app 的 label 变更子进程仍在，就不再等、照常写意图并 bootout，再复查最多 15 s（期间重新加载的 job 再 bootout）；复查每一轮先看子进程、再看 job，子进程刚落地就退出的 bootstrap 也会被看到并 bootout。这时回复多出 `ahead_of_launch`（`launch_unsettled` / `launch_child_overdue` / `launch_gate_held` / `launch_child_unknown`）、`rebootouts`，子进程仍在时加 `launch_child_running: true`。标记已过上限而查子进程的 pgrep 失败时也照常复查（`launch_child_unknown`，回复带 `launch_child_unknown: true`），失败的查询当作子进程可能还在，复查跑满 15 s。复查里每次 bootout 都要等 launchd 确认卸载（最多 10 s，否则 `step: bootout_wait`）；复查结束时 job 仍在就回 `Unknown launchctl`（`step: bootout_wait`），不报成功（Codex l2r2 #3）。所以 `daemon stop` 总能在有限时间内完成。`start` 在闸门内删掉 `stop_intent.json`，删不掉同样报错。

`git-strata publish --assign <file> <session>` 与 `git-strata assign` 是同一次 `assign` 调用，不是第二套实现（D13）。

### 3.1 参数

选择器（不含 `webhook emit` 的载荷字段）：`--session` 接受 `SessionId` 或 ticket。对不上 → 透传 `NoSuchSession`。ticket 对上不止一个会话 → 透传 `AmbiguousMatch`，`detail` 列出候选 id。不传时用 cwd：`session::resolve`；对不上任何工作区，而这条命令又需要会话 → `NoSuchSession`。`--all` 与 `--session` 同时给 → `InvalidInput`，`detail.reason = "both_selectors"`。

| 命令 | 参数 | 不合法 |
| --- | --- | --- |
| `git-strata new` | `--repos a,b`（至少一个 `RepoName`）。ticket 用 `--ticket T` 或第一个位置参数，二者给了同一个字段；都不给则没有标签。ticket 只是标签，不进路径。`--repos` 只选 tracked，每个配置的 repo 都建工作区；cli 在 stderr 提示一行 `note: --repos tracks …`（D35） | 空 `--repos`；ticket 形如 `SessionId` 由 session 返回 `ReservedName`，cli 透传 |
| `git-strata new`（精简） | `--repo R`，可重复或逗号分隔：只有这些 repo 建工作区，全部 tracked（session.md D51；daemon `new` 的 `only = true`）。ticket 同上 | 与 `--repos` 同给 → `InvalidInput`，`detail.reason = "repo_flags"`；两个都不给 → `InvalidInput` |
| `git-strata new --no-seed-caches` | 不克隆 `seed_caches`，两种形式都可用；`add` 没有这个 flag，之后加的 repo 照常克隆 | daemon 没有 `new.no_seed_caches` → `Unsupported`（`daemon_too_old`），什么都不发。状态探测超时 → `Busy`（`client_timeout`），不当成旧 daemon；`--base` 同样 |
| `git-strata new` 的 agent | `--agent NAME`（可选，`new` 与精简形式都有）。创建会话的 AI agent，按 D36 检测：`--agent`，否则 `STRATA_AGENT`（空 = 没设），否则 Claude Code（`CLAUDECODE`、`CLAUDE_CODE_SESSION_ID`、`CLAUDE_CODE_ENTRYPOINT` 任一非空 → `claude-code`）、Codex（`CODEX_THREAD_ID`、`CODEX_SANDBOX` → `codex`）、Cursor（`CURSOR_AGENT` → `cursor-agent`），按这个顺序取第一个；都没有就不记 | `--agent` 或 `STRATA_AGENT` 不是合法的 `AgentName`（types.md）或不是 UTF-8 → `InvalidInput`，`detail = {reason: "agent", source: "--agent" \| "STRATA_AGENT"}`，在连 daemon 之前，什么都不发 |
| `git-strata add` | `--repo R`（至少一个，可重复或逗号分隔）`[--session S]`，不给 = cwd 的会话（session.md D52） | 没有 `--repo` → `InvalidInput`（`repos`）；未知 repo 透传 `NoSuchRepo`；会话不是 `Active` 透传 session 的码 |
| `git-strata new` / `add` 的重试 | `[--timeout SECS] [--progress]`（new-lock §4）：`--timeout` 只限定重试，不限定单次调用；`--timeout` 优先于 `GIT_STRATA_TIMEOUT`，都不给 = 600 s，0 = 不限。只重发 daemon 证明可重放的拒绝（`Busy`，`detail.reason = "lock_wait"` 且 `detail.retry_safe = true`），见 §5 的 new-lock 小节 | `--timeout` 或 `GIT_STRATA_TIMEOUT` 不是有限的非负秒数 → `InvalidInput`，`detail.reason = "timeout"`，在发送之前 |
| `git-strata status` | `[--all]` 或 `[--session S]`。都不给 = cwd 的会话。`[--brief]`：只读 store 的摘要（§3.2，D36）；`[--timeout SECS] [--progress]` | — |
| `git-strata ls` | `[--table]`：成功时 stdout 只有表格（D36，对 D19 的修订） | — |
| `git-strata checkpoint` | `--tool-call [ID]` 与 `-m MSG` 二选一；`ID` 省略或为空时取钩子 stdin JSON 的 `tool_use_id`（§3.5，D22）。`[--session S]`。`--path P` 可重复，P 是工作区里的路径，cli 收成相对该 repo 根的 `RepoPath` | 两个都给，或两个都不给 → `InvalidInput`，`detail.reason = "checkpoint_reason"` |
| `git-strata restore` | `<checkpoint>`（十进制 `CheckpointId`，超过 `i64::MAX` → `InvalidInput`）`[paths…]` `[--session S]` | 非数字 id → `InvalidInput` |
| `git-strata history list` | `[--session S] [--repo R] [--reason REASON]... [--path P] [--limit N] [--cursor C]`。S 是确切的 `SessionId`（已关闭、已归档的会话也行），或活会话的 ticket；不给 = cwd 的会话。P 总是从 repo 根写起。`--limit` 1–500，缺省 50 | `--reason` 不是已知的名字 → `args`；cursor 与它原来的会话、过滤条件不符 → `cursor_mismatch`；都是 `InvalidInput`。见下文 Session history |
| `git-strata history show` | `<checkpoint> [--session S] [--limit N] [--cursor C]`。`--limit` 1–2000，缺省 200 | 非数字 id → `InvalidInput` |
| `git-strata history diff` | `<from> <to>`，或 `<checkpoint> --base`（与它自己的基线比）。`[--session S] [--path P]... [--max-files N] [--max-file-bytes B] [--max-text-bytes B] [--cursor C]` | `<to>` 与 `--base` 都给或都不给 → `args`；两个 checkpoint 属于不同的 repo → `repo_mismatch`；都是 `InvalidInput` |
| `git-strata history export` | `<checkpoint> --to DIR --path P... [--session S]`。DIR 是要新建的目录，上级必须存在；相对路径按当前目录 | DIR 已存在 → `Exists` / `target_exists`；上级不存在 → `NoSuchPath` / `target_parent_missing`；DIR 就是 strata 的数据目录、配置目录或某个主 checkout，或者在它们里面 → `InvalidInput` / `target_protected`；拷贝途中 DIR 的上级目录被改名，或没拷完的副本被别的进程动过 → `NoSuchPath` / `export_moved` |
| `git-strata memory path` / `status` / `lint` | `[--session S] [--repo R]`。工作区外我用活动会话 ID 或唯一的 ticket。默认取会话跟踪的全部仓库，也可指定其中一个 | 缺少会话 → `memory_session`，范围不符 → `memory_scope`，旧工作区 → `stale_cwd` |
| `git-strata memory query` | `TEXT [--limit N] [--session S] [--repo R]`。我用 `--` 分隔以短横线开头的文本。文本必须含非空白字符，长度为 1–512 个 UTF-8 字节。所有仓库合计最多返回 N 条，范围 1–20，默认 5 | 文本或数量越界 → `InvalidInput` / `memory_query` |
| `git-strata grep` | `<pattern>`。`[--session S]` 或 `[--all]`。都不给 = cwd 的会话（design §6.3；压过初稿“不给就是全部”，见 §9）。没有 `--repo`，没有 type / encoding / glob 之类的 tgrep 选项（T11） | 空 pattern → `InvalidInput` |
| `git-strata files` | 可选的一个位置参数 glob，交给 search 的 `files`；不给 = 该视图全部文件（D11）。选择器同 grep。没有别的 flag | — |
| `git-strata diff` | 三选一：`--base`（缺省，cwd 或 `--session` 相对它钉住的基线）、`--session S`（该会话相对它的基线）、`--between A B`（两个选择器）。`--repo R` 在 `--between` 时必填；否则用 cwd 的 repo。`--session S` 既没有 `--repo` 也不在某个 repo 的工作区里时，cli 扫该会话的全部 repo（8 个线程），取有内容改动或有 checkpoint 的那一个；没有一个合格 → `repo: null`、三个空数组；多于一个 → `InvalidInput`，`detail.reason = "repo"`，`detail.candidates` 列出候选 [实现时补的决定，2026-10-27] | 两种模式同时给 → `InvalidInput`，`detail.reason = "diff_mode"` |
| `git-strata deps propose` | `[--session S] [--repo R] [--switch] [--allow-cwd] [--allow-cwd-holders]`。repo 缺省 = cwd 的 repo。`--switch`：本会话（只有提议者）立刻换到提议的依赖集，不确认（design §6.4 第 3 步、deps §5.10 `plan_switch`）；别的会话不动 [实现时补的决定，review M3] | — |
| `git-strata deps approve` | `<id>`（`ProposalId`）。`[--sessions S,S] [--allow-cwd] [--allow-cwd-holders]`，不给 = 该 repo 的全部会话，由 daemon 展开 | 非数字或超过 `i64::MAX` → `InvalidInput` |
| `git-strata deps list` | `[--repo R]`。不给 = 全部 repo 的未关闭提议 | — |
| `git-strata handoff init` | `[--session S] [--flow NAME] [--ticket TEXT] [--keep-days N] [--json]`。保留天数缺省 14；记录会话的工作区，`--ticket` 优先于会话的 ticket | 缺 store → `NoSuchPath` / `store_missing` |
| `git-strata handoff path` | `[--run RUN_ID] [--session S] [--step NAME \| --review ROUND:SCOPE] [--file FILE] [--create] [--plain \| --json]`。文件名与目录选择见 [handoff.md](handoff.md) | 两种输出旗标同给 → `InvalidInput` / `output_mode` |
| `git-strata handoff verdict` | `[--run RUN_ID] (--step NAME \| --review ROUND:SCOPE) [--status STATUS [--evidence TOKEN] [--summary TEXT] [--blocking N] [--non-blocking N] [--artifact NAME=PATH]... \| --from-file PATH] [--json]`。不给写入参数就是读。严格评审须提交原请求的版本标识或完整 v2 草稿 | `InvalidInput` / `verdict_status`、`verdict_schema` 或 `TooLarge` / `verdict_size` |
| `git-strata handoff prune` | `[--run RUN_ID] [--older-than DAYS] [--keep N] [--dry-run] [--json]`。天数和数量只覆盖本次；`--run` 跳过这两个阈值，仍保护活跃 run 与现存会话。`--dry-run` 不写文件 | 缺 store → `NoSuchPath` / `store_missing`；[保留策略](handoff.md#retention) |
| `git-strata webhook emit` | `--event EVENT [--hook NAME]... [--event-id ID] [--run RUN_ID] [--flow NAME] [--session ID] [--ticket TEXT] [--step NAME] [--status TEXT] [--reason TEXT] [--gate NAME] [--action COMMAND] [--resume COMMAND] [--verdict-file PATH] [--summary TEXT \| --summary-file PATH] [--sync] [--dry-run]` | 两种 summary 互斥；`--session` 只是载荷里的会话 ID，不按 ticket 或 cwd 选会话。见下文 Webhooks |
| `git-strata webhook test` | `<NAME>`，已启用的 hook 名 | 未知或禁用 → `InvalidInput` / `webhook_hook` |
| `git-strata publish` | `[--from S:path]` 或 `[--from S:repo:path]` 可重复。path 是 `RepoPath`（D31）。发布的是这些路径当下的内容：cli 先对每个批次记一条 `BeforePublish` checkpoint，再把它的号交给 `publish`（review L1）；没有选旧 checkpoint 的参数。点到 `Renamed` 的任一半由 publish 选中整个改名，cli 不拆开。一个都不给且 stdin 是 TTY：交互选择（§5.4）。不给且不是 TTY → `InvalidInput`，`detail.reason = "no_batch"` | `S:path` 缺冒号，或 path 不是 `RepoPath` → `InvalidInput` |
| `git-strata publish --prepare` | 选择与消息同 `publish`（`--from`、`-m`、`--message-for`）。返回一份计划，见 Publish plans | 与 `--dry-run`、`--assign`、`--plan` 互斥 → `InvalidInput` / `args` |
| `git-strata publish --plan` | `<PLAN_ID>`。只执行计划里还没做的部分 | 与 `publish` 的其他参数互斥 → `args`；形状不对 → `plan_id`，都不连接；没有这份计划 → `no_such_plan` |
| `git-strata publish status` | `<PLAN_ID>` | 同上 |
| `git-strata push` | `<repo>` | 未知 repo 透传 `NoSuchRepo` |
| `git-strata assign` | `--file PATH --session S`。PATH 是 `RepoPath`。不需要确认（design §6.9） | 缺一 → `InvalidInput` |
| `git-strata rm` | `--session S` `[--discard]`。`--discard` 会丢掉未发布改动，所以要确认 | 不给会话 → `InvalidInput` |
| `git-strata gc` | 无 | — |
| `git-strata du` | `--refresh` | 缺省 false：只返回缓存，过期的单元在后台重算；true：后台把全部单元重算一遍，立即返回 |
| `git-strata archive` | `stats`；`list [--limit N] [--offset N] [--repo R]`；`show SESSION_ID`；`run [--retention-secs S] [--max-sessions N] [--no-compact]`。都接受 `--json`（缺省就是信封）。`run` 省略的值取 `[store.archive]`；`--max-sessions 0` 只压缩 | 不是会话 id → RPC `Failed`；没有归档 → `NoSuchSession` |
| `git-strata skill status` | `[--json]`，缺省为 JSON 信封。只读 | — |
| `git-strata skill update` | `[--force]`，也重写已是当前内容的副本。只更新已有目录 | — |
| `git-strata skill install` | `[--agent AGENT]...`，可重复或以逗号分隔。缺省为 `agents` | 未知位置 → `InvalidInput` / `skill_agent` |
| `git-strata skill show` | `[FILE]`，缺省为 `SKILL.md`。只接受内嵌文件名 | 未知文件 → `InvalidInput` / `skill_file` |
| `git-strata skill auto-update` | `on` 或 `off`，缺省开启 | — |
| `git-strata doctor` | `[--session S] [--repo R] [--json] [--timeout SECS]`。`--session` / `--repo` 只看该会话 / repo；`--json` 列出全部检查与完整计时；`--timeout` 是全部检查的时间预算，缺省 30 s，0 = 不限 | 会话对不上透传 `NoSuchSession` / `AmbiguousMatch`；未知 repo 透传 `NoSuchRepo`；repo 不在该会话里 → `NoSuchRepo`，`detail.reason = "not_in_session"` |
| `git-strata resolve` | `--session S --repo R`，以及 `--abandon` 与 `--accept` 恰好一个。没有缺省 | 缺选择、或两个都给 → `InvalidInput`，`detail.reason = "no_choice"` 或 `"both_choices"`。不连接 |
| `git-strata chain` | `--repo R`，以及恰好一个：`--accept-origin replay`、`--accept-origin drop`、`--restore`。没有缺省。`--restore` 在 `!is_ancestor(o, c)` 时不连接、不推 | 缺选择、或两个都给 → `InvalidInput`，`detail.reason = "no_choice"` 或 `"both_choices"`。不连接。不能快进 → `InvalidInput`，`detail.reason = "not_ancestor"`，在任何 push 之前 |
| `git-strata config reload` | 无参数 | 旧 daemon 返回 Unsupported daemon_too_old（退出 4），不发未知 RPC |
| `git-strata config relax` | `<repo>` | 未知 repo 透传 `NoSuchRepo`。文件变了不会自己跑这条命令 |
| `git-strata snapshot create` | `[--session S] [--strict] [--keep-days N] [--note TEXT]`。不给会话 = cwd 的会话；`N` 是 1 到 90，缺省 7 | `N` 越界 → `InvalidInput` / `args`；`--note` 不合规 → `InvalidInput` / `note`，都在连 daemon 之前 |
| `git-strata snapshot show` / `drop` | `<SNAPSHOT_ID>` | 形状不对 → `InvalidInput` / `snapshot_id`，不连接；没有这个快照 → `no_such_snapshot` |
| `git-strata snapshot list` | `[--session S] [--all]`。不给会话 = 全部；会话 id 也可以是已删除的会话，ticket 只认活会话。`--all` 连同已放开的一起列 | — |
| `git-strata fork` | `--snapshot ID --ticket T [--no-seed-caches]`。两个都必填：几个分叉只有 ticket 能让人分清。记录的 agent 取自 `STRATA_AGENT` 或检测（D36），没有 `--agent` | 缺一 → `InvalidInput` / `args`；快照 id 形状不对 → `InvalidInput` / `snapshot_id`，都不连接 |
| `git-strata compare` | `--parent S [--no-checks]`。会话 id 也可以是已删除的会话，ticket 只认活会话 | 缺 `--parent` → `InvalidInput` / `args`，不连接 |
| `git-strata merge` | `--from S --into S [--dry-run] [--allow-cwd] [--allow-cwd-holders]`。两个会话都必填，id 或 ticket；cwd 与 pid 链随请求发出，与 `sync` 相同 | 缺一 → `InvalidInput` / `args`，不连接 |
| `git-strata session ports` | `[--session S] [--repo R]`，或 `--all`（只读，列出全部活会话的工作区，没有租约的 `ports: null`、`reason: "unleased"`，不分配）。`--check`：每个端口的监听者与状态。`--reassign`：把恰好一个工作区的租约挪到别的块，把查过的 base 作为 `checked` 发给 daemon，租约在此期间被别人挪过 → `Busy lease_changed`（D37）。没有空闲块的工作区是一条 `ports: null`、`reason: "ports_exhausted"` 的记录，其他工作区照常列出（`exec` 仍报错） | `--all` 与 `--session` 或 `--repo` 同给 → `both_selectors`；`--reassign --all` → `reassign_one`；`--reassign` 选中多个工作区 → `ambiguous_repo`（`detail.repos`）；都是 `InvalidInput` |
| `git-strata session exec` | `[--session S] [--repo R] [--tauri] [--no-check] -- <cmd…>`：在恰好一个工作区里、带着它的端口环境变量（§3.2）用 `execvp` 替换本进程跑命令（D37） | 选中多个 → `ambiguous_repo`；cwd 在另一个会话工作区里 → `cwd_mismatch`；`--tauri` 认不出启动方式 → `tauri_launcher`（`detail.fix`）；都是 `InvalidInput`。`--` 之后没有命令 → `args` |

未知子命令 → `InvalidInput`，`error.detail.commands` 是已知的第一级名字，按字母序：`add`、`archive`、`assign`、`chain`、`checkpoint`、`compare`、`config`、`daemon`、`deps`、`diff`、`doctor`、`du`、`files`、`flow`、`fork`、`gc`、`grep`、`handoff`、`help`、`history`、`ls`、`mark`、`memory`、`merge`、`new`、`publish`、`push`、`resolve`、`restore`、`rm`、`session`、`skill`、`snapshot`、`status`、`sync`、`webhook`。`git-strata deps`、`git-strata daemon`、`git-strata config`、`git-strata session`、`git-strata handoff`、`git-strata webhook`、`git-strata archive`、`git-strata history`、`git-strata memory`、`git-strata skill` 或 `git-strata snapshot` 后面没有第二级 → 同样 `InvalidInput`，`detail.commands` 只列那一组：`approve` / `list` / `propose`，`start` / `status` / `stop`，`relax` / `reload`，`exec` / `ports`，`init` / `path` / `prune` / `verdict`，`emit` / `test`，`list` / `run` / `show` / `stats`，`diff` / `export` / `list` / `show`，`lint` / `path` / `query` / `status`，`auto-update` / `install` / `show` / `status` / `update`，或 `create` / `drop` / `list` / `show`。`git-strata publish` 的第二级可以没有，只有 `status` 一个；写错时 `detail.commands` 是 `["status"]`。

`-h` / `--help` 与 `--version` 走 clap 的文本，打在 stdout，退出码 0。它们不套信封（D19）；`git-strata help [TOPIC|COMMAND…]` 成功时也输出纯文本，且不读取环境或配置；未知主题返回 `InvalidInput` / `help_topic` 错误信封。另有三个成功输出例外。`skill show` 原样输出内嵌 Markdown，`ls --table` 只打表格（D36），`handoff path --plain` 只打路径加一个换行。三者出错时照常是完整错误信封、退出码 1。`handoff` 组的 `--json` 是缺省信封的显式写法。

### 3.2 每个子命令的 `data`

Main-sync adds `git-strata sync [--session S] [--repo R]... [--check] [--no-fetch] [--resolved PATH | --keep PATH]... [--target HEAD --generation N] [--accept-diverged] [--allow-cwd] [--allow-cwd-holders] [--timeout SECONDS] [--progress] [--hook]`.
`--target` and `--generation` go together. `--resolved` / `--keep` are forwarded without them;
the daemon requires both (`resolution_binding_required`) unless a named-conflict acknowledgement
applies: legacy-only requests (every named path in `ws.conflicts`, none in the saved report), or
named workspace conflicts in non-following repos. Legacy-only requests work even behind/diverged
and with a separate report, which is preserved. Before fetch/preparation, acknowledgement clears
only named conflicts and returns the per-repo reply
`{"result":"conflicts_cleared","following":true|false,"resolved":[...],"kept":[...]}` without moving
base/head/generation. A bound request mixing legacy-only and report paths returns
`resolved_unrelated`; use two calls. The CLI forwards non-check requests to the daemon; it does
not implement moves locally. `sync --check` returns `{session, upstream}` from local refs/store
and exits zero even when upstream is not clean. An older daemon's `unknown_method` becomes
`Unsupported reason=daemon_too_old`. A move that takes a session off the base of its forks
names them in `forks_left`, and `next` says so (daemon.md "Forks").

For `retained_generated`, regenerate each listed file against the current
base and verify it before running the repo's `fix`. A current base can
still require this step. `review_required` asks the agent to inspect older
kept paths without retention metadata. The Stop hook names each recorded
pattern and retention commit, even when other paths need a manual merge.

Partial `Conflict` replies make no move and list only remaining conflicts in `detail.conflicts`,
with accepted names in `detail.resolved` / `detail.kept`. Choices are not persisted for automatic
reuse: repeat those names with the same flags and accepted bytes, plus newly resolved names,
using the same `--target` / `--generation`. HeadMoved invalidates them with a fresh report.
`waiting` and `source_only` carry `deps.state` and the matching pending `deps.proposal` when
present. Only `waiting_human` with that proposal receives
`deps.fix: "ask the human: git-strata deps approve P"`; `own_change` and `drift` get no approval fix.

Full status adds optional `status.upstream` and `status.workspaces.R.upstream`. Each tracked healthy repo (health Ok and no live move scene; a scene whose latest intent is Done, Abandoned or Refused is history and does not exclude the repo) reports following, behind (capped at 1000), capped, diverged/base_only (commit ids, at most 20), main/base_head, at most 20 commits with author/subject/own (the `sessions:` publish trailer), pending deps including package summary (with `deps.error`, the stored `{message, detail}` whose `detail.staging` is the kept install scene, when state is `install_failed`), auto state, conflicts, conservative unpublished and, only when following is true, a sync command. For `following: false`, ignore behind for sync and only acknowledge named conflicts; no sync fix is emitted. `clean` requires zero behind and no deps/auto/conflicts; unpublished alone does not make upstream unclean. `as_of` is the oldest known successful fetch among included repos, omitted when any freshness is unknown. Failed fetches retain the last success.

`ls` and `status --brief` add `behind: {R: {behind: number|null, unchecked: bool}}`; brief also puts behind/unchecked on each workspace. These are cache-only, including after a base changes; a cold cache or local fallback reports null/unchecked without Git or a workspace scan. T2 warms the cache. Publish success carries `data.upstream` keyed by session, computed after post-publish rebase and preserved through the CLI's existing push-outcome classification. Rm success carries its pre-teardown upstream; Dirty carries `error.detail.upstream`. Upstream failures omit enrichment without changing outcome/code.

#### Optional Stop hook

After deploying a daemon that advertises `sync` as well as `status.upstream`, the human may add:

```json
{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"git-strata sync --check --hook"}]}]}}
```

This mode reads `{cwd, stop_hook_active}` on stdin and resolves the session from that cwd. It reads only cached upstream and store/Tracker state, flushing the Tracker without scanning. A cold history cache supplies no behind count.
For a following repo, unpublished work together with a positive behind count
or pending dependencies triggers the usual sync reminder. Stored conflicts
instead name the kept paths and workspace head even when behind is zero or
unknown. Check the files, regenerate derived output and use the suggested
`--resolved` command. A conflict deferral names the blocking paths and target
on the first check and asks the agent to run sync for the report.
Before a move, a fresh `overlap_escalation_new` notice names the main head
and shared files. Only `overlap_paths` prompts the agent to plan a merge.
The hook suggests plain sync and leaves resolution flags to the actual
report. A consumed notice suppresses the generic behind reminder for that
repo. Independent activity and recorded conflict notices still apply.
The daemon deduplicates each kind by repo, session, target and path set.
Older daemons lack the conflict latches and may repeat a reminder.
A clean workspace waiting for background movement is not blocked. The block is a plain `{decision:"block",reason:"…"}` line, with sync/resolve/check/publish instructions; deps-only reasons say main's dependencies changed. A session marked done is told to run the sync from outside and to stay out of the workspace (a shell inside it holds the session open); run `git-strata mark --session S active` first if you mean to keep working. If it is only behind main, the hook says nothing: a finished session stays where it is. A session closed by the daemon after a publish that landed everything is gone, so the hook never names it. `stop_hook_active:true` is always silent, preventing a second block. A five-second process timer covers stdin, setup, socket connect/send/read and output; `call_within` gets the remaining budget. Every error, timeout, unknown method or non-workspace is silent and exits zero. This mode is an exception to the ordinary JSON envelope.

类型按 types.md §2.2 序列化：字段名 snake_case，`Option` 为 `None` 不输出，时间是 RFC 3339 UTC，带数据的枚举用 `kind`。cli 不重新定义 `SessionStatus`、`Proposal`、`Checkpoint`、`Hit`、`PushOutcome`、`NewReport`、`RemoveReport`、`ResolutionReport`。

| 命令 | 成功时的 `data` | 按条目返回、不让整个调用失败 |
| --- | --- | --- |
| `new` | `NewReport`；`manifest.agent` 是记下的 agent（没有就省略）。agent 没能记下时（daemon 太旧，D36），`warnings` 多一条 `{kind: "AgentNotRecorded", agent, reason: "daemon_too_old"}`，stderr 一行同样的意思 | — |
| `add` | `AddReport`：`{ session, added: {<repo>: WorkspaceState}, already: {<repo>: WorkspaceState}, warnings }`；锚点未知的 repo 打在 stderr | — |
| `new` / `add` 的 `FetchSkipped` | `warnings` 里的 `{kind: "FetchSkipped", repo, holder, holder_session, last_fetch_at}`（new-lock §2.2：repo 忙，到期的 fetch 被跳过，基线是上次 fetch 的 main）原样留在 data；cli 另在 stderr 每条写一行 `warning: <repo>: fetch skipped, the repo is busy (<holder> (session <S>)); the base is main as last fetched (last fetched at <t>)` | — |
| `status` | 一个会话：`SessionStatus`（顶层带 `id`、`ticket`（无则 null）；`manifest.id`、`manifest.ticket` 与之重复，**已弃用**，下一个大版本去掉，新代码读顶层）。warning `OldTreeKept`（status-perf A1）：`changed` 可为 `null`（daemon 还没在后台检查这棵旧树，同时带 `unchecked: true`，此时 `holders` 为空；daemon 不在、走本地回退时总是这样）；检查过的带 `checked_at`（RFC 3339）。旧 GUI 读到 `null` 应当当作「未知」。`--all`：`{ "sessions": [SessionStatus, …] }`，按 `SessionId` 升序。健康为 `Unknown` 的工作区带 `choices: ["abandon", "accept"]`。工作区有 `drift` 时它另带 `fix`（`cd ~ && git-strata deps propose --session <S> --repo <R> --switch`）与 `note`（publish 会用 staged 安装输入对应的依赖集跑检查，但工作区仍是旧的依赖；deps-drift §2.7）。`OldTreeKept` 的 `holders` 原样透传 | — |
| `status --brief` | 只来自 store（status-perf C）：`SessionSummary` = `{ id, ticket（无则 null）, state, created（RFC 3339）, repos: [RepoName], phase?, workspaces: [{ repo, health_stored, path, checkpoint }] }`。`state` 是 store 的 lifecycle（`Creating`/`Active`/`Removing`/`Unknown`），没有只能从文件系统得出的 `Missing`；`health_stored` 是 store 记录的健康（`Ok`/`Unknown`），工作区目录缺失在这里看不出；`checkpoint` 是最新检查点，untracked 或没有则 null。不算 drift、seeds、mirrors、旧树，不 stat 工作区，不跑 git。一个会话：该对象；`--all`：`{ "sessions": [SessionSummary, …] }`，按 id 升序。daemon 不在或 daemon 不认识 `summary`/`workspaces` 时读 store，并带 `source: "local"` | — |
| `ls` | `{ "sessions": [{ id, ticket, state, mark?, created, repos, phase? }, …], "source"? }`：全部未 Removed 的会话，按 id 升序，字段同上（没有 `workspaces`）。`source: "local"` 同上。`--table`：`ID  TICKET  STATE  MARK  REPOS  CREATED`（ticket 为空写 `-`，repos 用逗号连），不套信封 | — |
| `checkpoint` | `{ "checkpoints": [Checkpoint, …] }`，该次工具调用或 `-m` 在每个被记的 repo 上的那一行。幂等命中时就是已有的那几行，不是新 id | — |
| `restore` | `{ "checkpoint": CheckpointId, "session": SessionId }` | — |
| `history list` / `show` / `diff` | daemon 的回复原样（daemon.md "Session history"）；daemon 没在听、直接读 store 时形状相同 | 内容已被回收：`show` 的条目 `stored: false`，`diff` 的文件 `content.type = "unavailable"`。被上限截掉的在 `truncation` 里 |
| `skill status` | `{ embedded_version, installed_version, auto_update, last_error, blocked_reason, locations: [{ agent, path, status }] }` | 位置的状态包括 `missing`、`deleted`、`symlink`、`blocked`、`current`、`outdated`、`modified`、`unmanaged` |
| `skill update` / `install` | `{ embedded_version, installed, updated, backups, auto_update }`。`installed` 是副本数，`updated` 列出改动的位置，`backups` 列出备份路径 | — |
| `skill auto-update` | `{ auto_update }` | — |
| `history export` | `{ "session", "checkpoint", "target", "files", "symlinks", "bytes" }`。`target` 是新目录的绝对路径 | —（要么全部导出，要么什么都不留下） |
| `memory path` | `{repos:[{repo,state,revision,path,reason?}]}`，我只返回已核验的绝对路径 | `empty` 与 `unavailable` 的 `path`、`revision` 为 null，后者带 `reason` |
| `memory status` | `{repos:[{repo,state,revision,entries,bytes,oldest_at,newest_at,max_entries,max_bytes,reason}]}` | 我用 0 表示空仓库的计数，无法核验时用 null 并给出原因 |
| `memory query` | `{repos:[{repo,state,revision,hits:[{id,path,completed_at,outcome,excerpt}],reason?}]}` | 我对无匹配的仓库保留空数组。查询不完整时返回 `CheckFailed` / `memory_query_incomplete` 和可用的部分结果 |
| `memory lint` | `{repos:[{repo,state,revision,passed,counts,reason?}]}` | 我按原因统计每个仓库遇到的首个问题。核验失败时返回 `CheckFailed` / `memory_lint` 和各仓库的结果 |
| `grep` | `{ "hits": [Hit, …] }`。零命中是 `"hits": []`，`ok` 为 true，不是 `NoMatch`。`hits` 这个键总在 | 前 8000 字节含 NUL 的文件跳过，不进 `hits`。被跳过的放 `skipped: [{ "session", "repo", "path", "code": "Binary" }]`。超过 64 MiB 的同样按条目，`code` 为 `TooLarge`，不读内容。非法 UTF-8 按宽松解码，每个坏序列一个 U+FFFD，不让整条输出失败（D9） |
| `files` | `{ "paths": [ { "session", "repo", "path" }, … ] }`。没有匹配是空数组 | — |
| `diff` | `{ "repo": RepoName \| null, "only_a": [FileChange], "only_b": [FileChange], "both": [BothChange] }`。`repo` 是这次比的那个 repo（缺省规则见 §2），`null` 只在 `--session` 缺省扫描没有命中时出现。相对基线时只有 `only_a` 有条目（会话相对基线），`only_b` 与 `both` 为空数组。字节相同的文件不列出 | 二进制或超阈值的条目不带 `preview`，改为 `code`：`Binary` 或 `TooLarge`。调用仍然 `ok` |
| `deps propose` | `Proposal`；带 `--switch` 时是 `{ "proposal": Proposal, "switched": { "session", "kind": "moved"\|"skipped", "code"?, "message"?, "detail"? } }`。本会话有打开的依赖文件等原因没换：`kind = "skipped"`、带 `code`（如 `OpenFiles`），提议照样记下，仍是 `ok: true`（同 D17） | `OpenFiles`（在 `switched.code` 里） |
| `deps approve` | `{ "results": [ { "session", "kind": "moved"\|"skipped", "code"?, "message"?, "detail"? } ] }`（搬动失败的那一条带 `message`，即它的错误说明）。某个会话 `OpenFiles` 则那一条 `kind = "skipped"`，`code = "OpenFiles"`，其余照常。全部跳过仍是 `ok: true`（D17） | `OpenFiles` |
| `deps list` | `{ "proposals": [Proposal, …] }`，按 `ProposalId` 升序。daemon 返回的每行带有效的 `mode: "apply" \| "confirm"`；没有提议则空数组 | — |
| `handoff init` | `{run_id, handoff_dir, manifest, session, pruned}`，两个绝对路径；`session` 可为 null | `pruned` 是建目录前顺带清理掉的 run ID；清理失败只在 stderr 写一行 `note:` |
| `handoff path` | `{run_id, path}`，`path` 为绝对路径 | `--plain` 见 §3.1 |
| `handoff verdict` | `{run_id, path, verdict}`，读写同形 | 写入时创建缺失的目录并更新清单 |
| `handoff prune` | `{pruned, would_prune, skipped: [{path, reason}]}`；前两个分别为实删和预览的 run ID 数组 | 直接删除，不进 trash；成功也要检查 `skipped` |
| `webhook emit` | `{event_id, bytes, clipped, deliveries: [{hook, state, why?}], body?}`；只有 `--dry-run` 带 `body`（JSON 对象） | 看每个 `state`，包括 `rejected` |
| `webhook test` | `{hook, url, secret, bearer, signature_header, headers, events, request, response, audit_error}`；失败也保留 daemon 给的脱敏诊断 | — |
| `publish` | `{ "commits": { "<repo>": CommitOid }, "checks_ran": <u32>, "waiting": [Proposal, …], "pushes": [ { "repo", "outcome": PushOutcome } ], "already_published": [ { "repo", "publish", "commit", "push" } ], "closed": bool, "auto_close": { "closed": bool, "reasons": [], "sessions" } }`。`pushes` 只含这次真的推了的仓库。`already_published` 是重跑时之前已经落地、这次跳过的仓库（daemon.md D22，review H4）。`closed` 与 `auto_close` 与 `upstream` 一样由信封透传：`closed` 是整组的；`auto_close.sessions[<S>].closed` 说这次是否关闭了某个会话（完整落地且配置允许时为 true）。`already_published` 里有 `Refused` 推送时信封仍是 `ok: false` `PushRefused`，并带 `closed: false`；带 `stopped: "Interrupted"` 的条目（计划的那次运行在推送之前中断，见「Publish plans」）同样如此，`detail.reason` 是 `push_not_sent`；`--plan` 带 `stopped: "Dropped"` 的条目（commit 已被人从链上拿掉）也是，`detail.reason` 是 `commit_dropped`。多仓库时某个仓库失败（如 `Conflict`），前面已经提交的仓库照样写进 `data.commits` / `data.pushes`，`error.detail.repo` 是停下的那个仓库。没有检查的仓库 `checks_ran` 为 0，不是错误。冲突不是成功：整次 `ok: false`，`error.code = "Conflict"`，`detail` 用 publish 给的清单，cli 不再截断。`ok: true` 只在每个 `outcome` 都是 `Pushed`（或 `pushes` 为空）时成立，不能把 `Unknown` 藏进成功。`commit_tree` 之后推送超时：`ok: false`，`error.code = "Unknown"`，链留下，`data.pushes` 仍带那个 `PushOutcome`。远端拒绝不在这次里改写成成功：`publish.push` 为假时不推，`PushRefused` 留给之后单独的 `git-strata push`；这次若已经推了且远端拒绝，`ok: false`，`error.code = "PushRefused"`，链留下。这两种情况下停下的仓库的提交和推送结果都在 `data.commits` / `data.pushes` 里（取自 daemon 的 `detail.landed`，review M4） | — |
| `publish --prepare` / `publish status` | daemon.md「Strict publish plans」的计划文档 | stderr 是终端时另打一份摘要 |
| `publish --plan` | 同 `publish`，另带 `plan_id` 与 `state` | 之前已经提交的仓库在 `already_published` |
| `push` | 我在链与 origin 相等时返回 `{status:"noop", repo, branch, commit?}`，退出码为 0。两种成功结果都可能带 `warnings`。实际推送返回 `PushOutcome`（`kind` + `message`）。`Refused` 不在成功里出现，publish 已把它转成 `PushRefused`。另带 `closed` 与 `auto_close`（形状同 `publish`），仅当该仓库有 done 标记的会话被判定、`disabled` 或 `extended` 时出现（push 也能关闭会话） | — |
| `assign` | `{}` | — |
| `rm` | `RemoveReport` | `OpenFiles` 时我按 pid 读取 `error.detail.open` 中的绝对路径、`kind` 和 `ppid`。每组首条没有 `argv` 时，我看 `command`。旧 daemon 可能只返回 `pid, command, path, hold`。 |
| `snapshot create` / `show` | `{ snapshot, warnings }`（daemon.md「Snapshots」） | 每条 `warnings` 在 stderr 写一行 |
| `snapshot list` | `{ snapshots: [...] }`，新的在前 | — |
| `snapshot drop` | `{ snapshot, session, state, reason, already, pending, moved, base_rev_unreferenced }` | 删不掉的 ref 在 `pending`，`state` 停在 `releasing`；三个数组的每一条都在 stderr 写一行 |
| `fork` | `{ manifest, fork, warnings }`（daemon.md「Forks」） | 每条 `warnings` 在 stderr 写一行 |
| `compare` | `{ parent, groups, not_compared, next }`（daemon.md「Comparing forks」） | 每个分叉在 stderr 写一行摘要，每条 `differs` 与 `not_compared` 各写一行告警。检查没通过也是退出码 0 |
| `merge` | `{ from, into, dry_run, clean, merge?, snapshot?, repos, left_out, warnings, next }`（daemon.md「Merging a fork」） | 每个仓库改了几个文件、每个冲突、每条 `warnings` 在 stderr 各写一行。有冲突时 `--dry-run` 成功，`clean` 为 false；否则是 `Conflict` / `merge_conflicts`，同样的内容在 `error.detail` |
| `gc` | `{}`；`--store` 时 `{ store: GcReport }`；`--store --dry-run` 时 `{ dry_run: true, preview: GcPreview }` | daemon 回复里的 `skipped` 与 `trash`（`removed`、`young`、`refused`、`stuck`）打到 stderr；`--store` 时再打 `trash_refused`、`stuck` 与 `corrupt`（D33） |
| `du` | daemon `du` 的回复原样（daemon.md §5.12） | — |
| `archive stats` / `list` / `show` / `run` | daemon `archive_*` 的回复原样（daemon.md §3 的方法表）。旧 daemon 没有 feature `store.archive` → `Unsupported`（`daemon_too_old`） | — |
| `daemon start` / `stop` | `{ "already": true }` 或 `{}` | — |
| `daemon status` | 见 §3.3。daemon 没在跑也有这个对象 | — |
| `resolve` | `ResolutionReport` | — |
| `chain` | `{ "repo", "choice", "outcome": PushOutcome }`。`choice` 是 `accept_origin_replay`、`accept_origin_drop` 或 `restore`。replay 与 drop 不推，没有 `outcome`，改为 `"refs_moved": true`，也不带凭据。`--restore` 的 `outcome` 与 `push` 相同：超时是 `Unknown`，`ok` 不能为 true | — |
| `session ports` | `{ "leases": [ { "session", "repo", "path", "tauri_app_root", "ports": { "web", "connector", "connector_mcp", "aux" }, "env": { … }, "check"? } ] }`。`path` 是工作区根（realpath）；`tauri_app_root` 是 cwd（不在工作区里时是工作区根）往上、工作区之内最近的含 `src-tauri/tauri.conf.json` 的目录，没有为 `null`。`env` 是 `exec` 会设的九个变量：`PORT` 与 `STRATA_DEV_PORT`（web）、`STRATA_CONNECTOR_PORT`、`STRATA_CONNECTOR_MCP_PORT`、`STRATA_AUX_PORT`、`STRATA_SESSION`、`STRATA_REPO`、`TAURI_CONNECTOR_PROJECT`（`tauri_app_root`，没有就是工作区根）、`STRATA_TAURI_DEV_CONFIG`（`{"build":{"devUrl":"http://localhost:<web>"}}`）。`check` 只在 `--check` 时有：每个角色 `{ state, listeners: [{pid, command, in_workspace}] }`，`state` 是 `free`、`ours`、`foreign`、`unidentified`、`probe_error` | — |
| `session exec` | 成功时没有信封：本进程已被命令替换，stdout、stderr 与退出码都是命令的。只有在 `execvp` 之前或在它上面失败才打信封：命令找不到 → `NoSuchPath`，其它 → `InvalidInput`，`detail.reason = "exec"` | — |

`grep` / `files` / `diff` 的路径按 `RepoPath` 的字节序排列（NFC，区分大小写）。不按 inode，不分页，一次把结果放进这一个 JSON（D10）。

`diff` 的接线类型是 cli 自己的，只活在 JSON 里。hunk 的字段用 publish 给出的，cli 不另定一份：

```rust
/// 一边有、另一边没有的路径。`kind` 序列化为变体名。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChange {
    pub path: RepoPath,
    pub kind: ChangeKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChangeKind { Added, Deleted, Modified }

/// 两边都碰过的路径。`code` 为 `Binary` 或 `TooLarge` 时没有 `preview`。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BothChange {
    pub path: RepoPath,
    pub kind: ChangeKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<DiffPreview>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<Code>,
}

/// `hunks` 的元素是 publish 的合并预览，cli 不重新定义 hunk。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum DiffPreview {
    Clean { hunks: Vec<serde_json::Value> },
    Conflict { hunks: Vec<serde_json::Value> },
}
```

`status` 在健康为 `Unknown` 的工作区上加的 `choices` 是 `MoveResolution` 的 JSON 字符串（`abandon`、`accept`），不是新枚举。

### 3.3 `daemon status` 的 `data`

```json
{"running":true,"socket":"/Users/…/Library/Application Support/git-strata/daemon.sock","session":"s-k3q7xm2a","holders":[{"repo":"tool","since":"2026-10-23T00:00:00Z"}],"unknown_publishes":[],"alerts":[],"config":{"generation":1,"hash":"<SHA-256>","loaded_at":{"secs_since_epoch":1792713600,"nanos_since_epoch":0},"last_attempt":null,"restart_required":[]}}
```

- `running`：daemon 是否在听 socket。没在跑时 cli 本地造这份对象，`running` 为 false，`holders` 与 `unknown_publishes` 为空数组，不假装知道锁。
- `session`：cwd 能解析出会话才有，否则省略。daemon 回答了时，这个查找（读 config、开 store）放在另一个线程里，最多等 2 秒（`STATUS_LOOKUP_WAIT`）；超时就省略 `session`，加 `"session_lookup": "timed_out"`，信封照常 `ok`。SessionStart 钩子不会因为 store 一时读不动而卡住。daemon 没在跑时直接查。
- `holders`：谁持着哪把 repo 写锁、从什么时候起。daemon 在跑时由 `daemon_status` 填。
- `features`：daemon 支持的扩展（daemon.md D38，现在是 `["new.agent", "session.mark", "publish.auto_close", "session.ports", "status.upstream", "sync", "client.timeout", "old_tree.yield", "sync.cwd_guard", "deps.cwd_guard", "publish.message", "new.base", "rebase.quiet_scope", "config.reload", "daemon_status.activity", "daemon_status.volume_name", "daemon.drain", "new.fetch_skip", "envelope.client", "daemon.handover", "daemon.seal_check", "du.checkouts", "daemon.socket_activation", "daemon.hold_exit", "daemon.drain_prepare", "envelope.request_id", "gc.purge", "daemon.cdhash", "daemon_status.progress", "du.cancel", "daemon.cdhash_running", "du.measured_private", "daemon.request_stop", "webhook.emit", "flow.lock", "new.no_seed_caches", "flow.queue", "store.archive", "daemon_status.store_writer", "du.trash_on_request", "session.history", "daemon_status.stages", "snapshot", "publish.strict_plan", "session.fork", "session.compare", "session.merge", "daemon_status.catch_up", "daemon_status.webhooks", "daemon_status.runs", "gc.guarded", "publish.validate_group", "memory.read.v1", "memory.strict.v1", "webhook.flow_diagnostics"]`，与 `strata_daemon::FEATURES` 同序），daemon 在跑时原样透传。旧 daemon 可能没有这个键。`publish.auto_close` 表示 publish / push 的回复带 auto-close 的结果。`daemon_status.activity` 表示 daemon 的回复带下一条的状态栏字段，`daemon_status.volume_name` 表示其中的 `volume` 还带 `path`、`mount`、`name`。`daemon.drain` 表示 daemon 支持桌面应用的停机租约。
- `activity`、`busy`、`volume`、`scan`、`version`、`pid`、`started`：状态栏字段（feature `daemon_status.activity`，见 daemon.md Status bar fields），daemon 回了哪个就原样透传哪个；旧 daemon 或 daemon 没在跑时省略。`activity` 是在跑的长任务；`busy` 是请求收到的 `Busy`（`{total, recent, truncated}`，`recent` 只留最近 10 分钟）；`volume` 是数据根所在卷的 `{free, size, as_of}`（字节，还没取样成功或取样失败为 null；feature `daemon_status.volume_name` 时另带 `path`（数据根）、`mount`（挂载点）、`name`（卷名））；`scan` 是 du 扫描的计数；`version`、`pid`、`started` 是 daemon 的版本、进程号与启动时刻。
- `draining`、`inflight`、`store_schema`：支持 `daemon.drain` 的 daemon 返回这些字段时原样透传。支持 `daemon.seal_check` 时同样透传 `seal_check`（`{idle, blockers, more}`，与封口用的是同一个判断）。支持 `daemon.drain_prepare` 时同样透传 `drain_prepare`（升级软阶段：null 或 `{expires_at}`）。租约期间被拒的写请求返回 `Busy upgrading` 且 `retry_safe: true`，CLI 按升级重试处理（与 handover 停靠相同）。Move 的 `hold` 封口生效时，stderr 提示打开 GIT STRATA 完成或取消迁移。
- 支持 `daemon_status.store_writer` 时，CLI 原样透传 `store_writer`（`{op, since, elapsed_ms, waiting}`）：现在占着 store 写连接的操作、从什么时候起、占了多久，以及还有几个写在等。没有写在进行时前三个为 null。
- 支持 `daemon_status.catch_up` 时，CLI 原样透传 `catch_up`（`{idle_after_secs, idle: [{session, repos}]}`）：因为没有人在用它们的会话而留在旧 main 上的检出（daemon.md “Sessions that nobody uses”）。没有这样的检出时 `idle` 是空数组；daemon 读不了 store 时 `catch_up` 为 null。
- 支持 `daemon.handover` 时，CLI 会原样透传 `handover`。空闲时该字段为 null。暂停写请求时可看到交接 ID、阶段、目标 PID、排队数，以及尚在执行的请求和后台任务数。
- `config`：daemon 返回时原样透传；daemon 没在跑或旧 daemon 没有这个键时省略。`generation`、`hash`、`loaded_at` 描述当前已应用的 catalog；`last_attempt` 在尚无重载尝试时为 null，之后是 ReloadReport 加 `at`，拒绝时另带 `reason`；`restart_required` 是该次尝试要求重启的字段列表。
- `fds`：daemon 的文件描述符计数（`open`、`limit` 等），daemon 在跑时原样透传 `daemon_status` 的 `fds`（D35）。
- `alerts`：隔离区、`index-read-back-refused`、`staging-changed` 这类要人看的项，原样透传 daemon 的 warnings。每条同时在 stderr 打一行。

### 3.4 RPC

请求一行：`{"id":"<十进制>","method":"<上表的方法名>","params":{…}}`。`id` 从 1 递增。回答一行：同一个 `id`，加上信封。`id` 对不上 → `InvalidInput`，`detail.reason = "rpc_id"`。 唯一例外是 daemon 的 fd-reserve shed 回答：`id:null`、`ok:false`、`error.code:"Busy"` 且 `detail.reason:"too_many_open_files"`；client 原样返回该错误。只读请求写入失败后仍尝试读一行（shed 可能已排入回答）：`call_within` 的连接、发送、读取共用同一个总预算，只使用其剩余时间；无法更新 socket timeout 时以非阻塞方式只读已排队的数据；普通 `call` 没有 deadline。写请求只有在末尾换行已发出后断线才返回 `Unknown socket_closed`；换行未发出就断线返回 `Busy daemon_down`，不重发。预算耗尽返回 `client_timeout`，携带 `phase` 和 `request_sent`；完整写请求为 `Unknown`，只读或未完整发送的请求为 `Busy`。

daemon 的 `UnknownMethod` 与 `Failed` 不是 `Code`。cli 收成 `InvalidInput`：`detail.reason` 为 `"unknown_method"` 或 `"rpc_failed"`，`detail.method` 是发出去的方法名（D7）。上游的 `StrataError` 原样放进 `error`，码不改写。

socket 是 `~/Library/Application Support/git-strata/daemon.sock`。没有环境变量能改这个路径。

桌面应用通过 `daemon.drain` 能力调用 `drain` RPC。CLI 无对应子命令（Q12）。

### 3.5 Claude Code

`PostToolUse` 的命令行就是：

```text
git-strata checkpoint --tool-call
```

Claude Code 不设 `TOOL_USE_ID` 这类环境变量；工具调用的 id 在钩子 stdin 的 JSON 里（`tool_use_id`，与 `session_id`、`cwd`、`tool_name`、`tool_input` 并列）。`--tool-call` 不带值或带空值时，id 取 stdin JSON 的 `tool_use_id`。stdin 是 TTY、不是 JSON、或其中 `tool_use_id` 缺失或为空 → `InvalidInput`，`detail.reason = "checkpoint_reason"`，与现在相同。`--tool-call ID` 带非空值时用命令行的值，stdin 只用来取路径。[实现时补的决定]（D22）

会话从钩子的 cwd 解析，不在命令行上传 `--session`。一次钩子可以记下不止一个 repo，不能只记 cwd 所在的那个。`--tool-call` 存在且 stdin 不是 TTY 时，读 stdin 的一个 JSON 对象（Claude Code 的钩子输入）：`tool_input.file_path`、`tool_input.file_paths`、`tool_input.edits[].file_path` 都收成绝对路径。每条绝对路径落到哪个会话仓库，就记哪个仓库：工作区是 `<root>/sessions/<session-id>/<repo>/`，用路径前缀对上，不调用 `Sessions::open`。从 tool 工作区来的 `../hr-core` 一旦变成绝对路径，落在同一会话的 `hr-core` 里，就必须记在 `hr-core` 上，不能丢掉，也不能记成 cwd 那个 repo 的检查点。落在这个会话之外的路径跳过，不让 cwd 的检查点因此失败。没有路径的工具（`Bash`）对这个会话每个 tracked repo 走 `Inbox::require_full`，不是只扫 cwd。stdin 是 TTY 时只认命令行上的 `--path`，映射规则相同（D5）。

同一个 `--tool-call` ID 再来一次是同一条检查点（幂等）。键是（会话，repo，id），与 types.md 的 `CheckpointReason::ToolCall` 一致。cli 先查 store 里已有的 `Checkpoint` 行，不调用 `Sessions::open`：这次要记的每个 repo 都已经有这个 id → 返回那些 `Checkpoint`，不再请 daemon 记第二条。缺了的才连接。daemon 没在跑、而 id 已经都在 → 仍返回那些行（这是读）。daemon 没在跑、而 id 是新的 → `Busy`，`detail.reason = "daemon_down"`，什么都不写。

`SessionStart` 的命令行是 `git-strata daemon status`。它打出的那一行信封里有 daemon 是否在跑，以及 cwd 能解析出的会话 id。没有第二行散文。

安装：把 `git-strata` 放在 `PATH` 上。`git strata` 能用，是因为 git 会执行 `PATH` 上的 `git-strata`，参数是 `strata` 后面的那些。`argv[0]` 两种叫法都进同一个 clap 应用，不另写一套子命令，仓库里不放包装脚本（D1）。

钩子由人写进 Claude Code 的设置，本文不生成文件：

```json
{"hooks":{"PostToolUse":[{"matcher":"Edit|Write|Bash|MultiEdit","hooks":[{"type":"command","command":"git-strata checkpoint --tool-call"}]}],"SessionStart":[{"hooks":[{"type":"command","command":"git-strata daemon status"}]}]}}
```

## 4. 数据与不变量

cli 不拥有表。`handoff` 命令直接管理数据根下的 [handoff 目录](handoff.md)，不发 RPC。它读的配置目录是 `~/Library/Application Support/git-strata/`（design 裁定：不是 `~/Library/Application Support/strata/`）。

每一行输出：

```json
{"ok":true,"data":{},"error":null}
{"ok":false,"data":{},"error":{"code":"Busy","message":"the daemon is not running; ask the human to run `git-strata daemon start`","detail":{"reason":"daemon_down"}}}
```

- 一行，紧凑（`serde_json` 的紧凑格式，不是 pretty），末尾一个 `\n`，stdout 上没有别的字节（D12）。
- `ok`、`data`、`error` 三个键都在。`data` 不是 null；没有结果时是 `{}`。成功时 `error` 是 null，不是省略。这压过 types.md §7“失败时没有 `data`、成功时没有 `error`”和 3b 那一行的同句：T14 的裁定是 `data` 总在（§9）。
- `error` 是一个 `StrataError`：`code` 是变体名，`message` 总在，`detail` 按 types.md 省略 `None`。`Busy` 且 daemon 没跑时 `detail` 总有，`reason` 为 `"daemon_down"`。
- `error.code` 必须是 types.md `Code` 的变体名。闭集 40 个（dev-ports 加了 `PortInUse`，D37），cli 自己不发明码。对不上的 RPC 层名字按 D7 收成 `InvalidInput`。
- 程序只按 `error.code` 分支。`message` 的措辞可以改。
- 退出码：信封 `ok` 为 true 且 stdout 的 write 与 flush 都成功 → 0。普通错误、参数/传输/stdout 错误 → 1；`config reload` 的 rejected → 2、pending → 3、daemon_too_old → 4。
- stdout 写失败（管道关掉、flush 失败）按 3b：退出码 1，能写 stderr 就写一行 `stdout_write_failed`，不写半行 JSON，不 panic，不在 `Drop` 里吞掉 flush 错误。显式 `flush` 并检查。

不变量：

1. 不变量 7：`deps approve`、要确认的 `push`、会推且要确认的 `publish`、要确认的 `chain --restore`、`config relax`、`rm --discard` 在 `require_tty` 失败时不连接、不发 RPC、不弹框（`publish` 例外：总是先发 `BeforePublish` checkpoint 与只读的 `publish_plan`，检查基线并知道哪些仓库已经落地；不发 `publish`、不弹框、不取凭据，D23）。没有 flag、环境变量或配置项能跳过。配置文件把 `deploy_on_push` 写成 false 也不够：钉住的值若仍要确认，照样先查 TTY（读上游要求 3 的文件；文件不存在则用 `needs_human_confirm()`；文件读不出则当作要确认，D21）。不推的仓库、以及 `chain` 的 replay / drop，不取 `PushDeploy`。
2. 不变量 6：cli 自己不清理现场。连接在请求写出去之后断开，写命令返回 `Unknown`，`detail.reason = "socket_closed"`，因为不知道 daemon 写到了哪一步。读命令在同样的断开上返回 `Busy`，`detail.reason = "daemon_down"`（读还没写任何东西）。
3. 不变量 3：cli 不提供绕过推送确认的开关。`assign` 不确认，与 design §6.9 一致。
4. 一次确认对上的就是那一次计划。被取代的提议、主干已经移开的 head、Rewound / Diverged 的链，都是另一次命令，不是这次命令的重试。

## 5. 流程与算法

The CLI takes no repo lock or session queue. Status/sync use one deadline across connect/send/reply: status 30 s, status --all 120 s, sync 600 s. `--timeout SECS` overrides `GIT_STRATA_TIMEOUT`; 0 disables it. This is client policy, not a daemon 600 s bound: sync may still be queued or cold-installing. Other commands keep unbounded calls; `new` and `add` use their `--timeout` only to bound retries (see "new-lock: `new`/`add` retry by default" below), never one call. Hooks retain their private five-second process deadline even when the regular timeout flag or
`GIT_STRATA_TIMEOUT` is set. Daemon D8 is unchanged: later/post-visible takes stay unbounded.

共同的五步：

1. 解析子命令。未知子命令 → `InvalidInput`，`detail.commands` 见 §3.1。不到第 2 步。
2. 确认类，以及 D18 的 `resolve` 与 `chain` 的选择：`require_tty`。要确认的 `chain --restore`、`config relax` 也在连接前查 TTY。`publish` 是例外（D23）：总是先连 daemon 发每个批次的 `BeforePublish` checkpoint 与只读的 `publish_plan`，再只对还要提交且要推、要确认的仓库查 TTY；不是 TTY 时同样返回 `NotTty`，不发 `publish`、不弹框、不取凭据（review-3 T4）。TTY 检查失败即返回 `NotTty`，不到第 3 步；计划阶段的 `Busy` 和基线拒绝保留原错误（D23）。`resolve` / `chain` 在这一步之前就拒绝缺选择或两个都给，同样不连接。`chain --restore` 且 `!is_ancestor(o, c)` → `InvalidInput`，`detail.reason = "not_ancestor"`，不连接、不取凭据、不推。
3. daemon 在听：写一行请求，读一行回答，原样映射到信封（上游的码不变）。`UnknownMethod` / `Failed` 按 D7。
4. daemon 没在听：`status`、`grep`、`files`、`diff`、`deps list`、`daemon status` 走本地只读路径（§5.1），`history` 直接只读 store（见 Session history），`doctor` 照常检查（见 Doctor）。其余返回 `error.code = "Busy"`，`detail.reason = "daemon_down"`，`message` 请人先跑 `git-strata daemon start`（agent 只转告，D38）。不新加码（D2）。
5. `checkpoint --tool-call ID`：先按 §3.5 查本地。已经都有则返回那几条，不再请 daemon 记第二条。

确认类在第 3 步之前多做一次展示，仍然不发写请求：

1. `deps approve`：读那条 `Proposal`（daemon 在跑就经 `deps_list`，否则 `deps::open_proposals`；两种都不调用 `Sessions::open`）。把 `id`、`repo`、`state`、`from`、`to`、`from_inputs`、`to_inputs`、`tree`、`head` 打到 stderr。凭据只有 `DepsApprove { proposal }`，不含会话：弹框前再逐行列出这次会移动的会话 id（只读的 rollout 计划里判定为移动的那些；同样不调用 `Sessions::open`）。然后才发 `deps_approve`。daemon 弹框。回答是 `NoSuchProposal`：把 `error.detail` 打到 stderr；`detail.state` 若是一个 `ProposalId`，或 `detail.replacement` 是一条 `Proposal`，再把那条替换提议的同样字段打到 stderr。进程到此退出，不发第二次 `approve`。`HeadMoved` 且 `detail.reason = "main_moved"` 同样：打出 `detail.tip`，不重试，不批准另一个 head。
2. 要确认的 `push`，会推且要确认的 `publish`，以及要确认的 `chain --restore`：先按 §4 判断要不要 TTY（钉住的值；读不出当作要确认）。要确认才展示。凭据只有 `PushDeploy { repo, branch }`，不含提交：stderr 列出这次确认的 a..c 里每个 commit，不只写链顶。`publish` 对批次里每个要推且要确认的仓库各准备一次 `PushDeploy`，在该仓库的 `commit_tree` 之前；没有则该仓库 `NotConfirmed`，这个仓库不提交（front 就是要推且要确认的仓库）。不推的仓库不确认。然后才发请求。daemon 弹框。链在展示之后变了，由 daemon 拒绝；cli 不重发。为此 cli 把展示过的链顶随请求发出（`push`/`chain_resolve` 的 `shown`，`publish` 的 `shown: { repo: top }`，没展示链为 `null`），daemon 在锁里比它（daemon.md D21，review H2）。`publish` 每个仓库的推送结果按 `push` 映射，写进 `data.pushes`：`commit_tree` 之后超时是 `Unknown`，链留下，`ok` 不能为 true；`publish.push` 为假时这次不推，`PushRefused` 留给之后单独的 `git-strata push`。
3. `rm --discard`：stderr 打一行会话 id 和“未发布的改动会被丢掉”。然后发 `rm`。
4. `config relax`：`require_tty` 之后限时 5 s 探测 `config.reload` feature。新 CLI 展示 config.toml 的 flags，发 `config_relax {repo, shown}`，daemon 核对它们与已应用 source 一致；对旧 daemon 只发 `{repo}`，保持 strict params 兼容。文件尚未 reload → `config_not_applied`；缺 shown → `shown_required`。确认后重新验证展示值，变化时 `action_changed`。不因配置文件变化自动弹框。收紧不走这条命令。

`resolve` 在发 RPC 之前把该工作区的 `scene` 和两条 `choices` 打到 stderr，并写明这次 flag 选的是哪一条。`chain` 的 replay / drop 不取凭据；`--restore` 只有在上面第 2 步要确认时才取 `PushDeploy`。两个命令都只发一次 RPC。

设计 §8 的数字不是 cli 自己的预算：checkpoint 改 50 个文件 < 200 ms、热 `grep` < 300 ms，由 daemon / search 达到。cli 加上的只有参数解析、一行 JSON、以及确认类在连接前的 TTY 检查。确认类的等待是人的时间，上限不由 cli 截断。

### 5.1 本地只读路径

只在第 4 步、且只对那六个命令，并且只在 daemon 没在跑时。不调用 `launchctl`，不创建会话，不调用任何 store 写方法。daemon 在跑时，`open_proposals` 与 `--tool-call` 的查找只读 store 的行或走只读 RPC，不调用 `Sessions::open`。再开一个 `Sessions` 会把进行中的移动报成 `MoveAwaitingRecover`。

1. 读 `config.toml`，`Config::parse` 失败 → 透传 `InvalidInput`（`detail.rule = "toml"` 由 types 填的原样保留）。
2. 仅在 daemon 没在跑时按 session.md 打开 `Sessions`：每个 repo 一个 gitio 的 `Git`（打在主 checkout 上），store 以读者打开（WAL，读者不堵写者）。交给它的 `RepoWriteLock` 立刻返回 `Busy`，从不等待；`BeforeCheckpoint` 若被调用则返回 `InvalidInput`，`detail.reason = "readonly_client"`。只读路径不得走到会调用它们的函数。daemon 在跑时不执行这一步。
3. `status` → `Sessions::status` / `list`。`changed` 用 session 已经规定的读时重算。健康 `Unknown` 时 cli 自己加上 `choices`。
4. `grep` / `files` → 进程内 attach、查询、detach。零命中是空列表。flag 只有 §3.1 那两个。
5. `diff` → `publish::diff_between` 或相对基线的只读比较，形状按 §3.2。
6. `deps list` → `deps::open_proposals`。
7. `daemon status` → §3.3 里 `running: false` 的那份。cwd 能解析出会话才填 `session`。

`ls` 与 `status --brief`（D36）不走上面这几步：daemon 以 `status{summary:true}` 回答；只在 `CallError::Down`（socket 连不上），或 daemon 以 RPC `Failed` 且 message 含 ``unknown field `summary` `` / ``unknown field `workspaces` ``（早于它的 daemon，参数 `deny_unknown_fields`）时，以 `Store::open_read_only` 读 store（不开 `Sessions`、不建 `Git`），`data.source = "local"`。其它 daemon 错误照常返回，不回退。选择器只读 store：`--session` 查 id / ticket，`--all` 列 store，cwd 只把 cwd 与 `<root>/sessions` 各 realpath 一次再按路径分量对 store 的会话与 repo 名比，不 stat、不 canonicalize 任何工作区路径。

本地打开失败（store 打不开、配置缺路径）透传那个码，不改写成 `daemon_down`。`daemon_down` 只表示 socket 连不上。

`session ports` 与 `session exec` 不在这六个命令里，但不论 daemon 在不在跑，都先以读者打开 store 读租约（`Store::dev_port_leases`，不打开 `Sessions`，不写）；租约在就不连 daemon，所以 daemon 停着时已有租约的工作区照样能 `exec`。没有租约（或 `--reassign`）才连 daemon，连不上返回 `daemon_down`（D37）。v1 的 store 当作没有租约。

`history` 也不在这六个命令里：它只以 `Store::open_read_only` 打开 store，不开 `Sessions`、不建 `Git`，因为历史不看任何工作区。

### 5.2 幂等的检查点

`--tool-call` 的查找只读 store 里该会话已有的 `Checkpoint` 行，不调用 `Sessions::open`。`reason.kind = "ToolCall"` 且 `reason.id` 相等即命中。要记哪些 repo 按 §3.5 的路径映射，不是只记 cwd。没有路径时，对该会话每个 tracked repo 各查一次。`-m` 不按 id 幂等，但也不保证每次一条新行：与最新的 checkpoint 相比没有变化时，overlay 返回那条最新的（它的号与 message，`recorded = false`，overlay.md §5.6 第 4 步）。例外：最新的那条是 snapshot 或 merge 记的（它们的名字从不进提交信息），这时 `-m` 照记一行新的，带上这次的 message。新的 `--tool-call` id 即使没有变化也记一行（review M8）。（review L1）

### 5.3 stderr

我在全部 `memory` 命令中跳过待确认提议提示。其他命令的 JSON 成功之后，若这次解析出了会话，再读一次 `deps::open_proposals`（store 的读者，不发写 RPC，不调用 `Sessions::open`）。这次读在写信封之前。对该会话仍是 Pending 的提议非空、且 `data` 是对象时，加一个键 `data.pending_proposals: [{ "id": ProposalId, "repo": RepoName }]`；没有就不加这个键。stderr 是终端时每条再打一行 `pending proposal <id> for <repo>`，不是终端（代理、管道）时不打，代理只看信封。这次附加读失败当作没有，不影响信封的 `ok` 和退出码（D20）。`status` 的 `data` 里照常有 `pending`。

回答里的 `alerts`，以及 `status` 里要人看的 warnings（隔离区、attach 的 `index-read-back-refused` / `staging-changed`），各在 stderr 打一行。不改 `ok`。

### 5.4 交互式发布选择

`git-strata publish` 没有 `--from`、且 stdin 是 TTY：先取 cwd 会话的 `status`，把有改动的路径按编号打到 stderr，读 stdin 的编号或路径，空行结束，收成 `--from` 等价的批次。读到的不是编号也不是路径 → `InvalidInput`，不发 `publish`。选路径不是确认，不代替 `PushDeploy`。批次收齐之后，按 D23 总是先发 checkpoint 与 `publish_plan`，再对还要提交的、要推且要确认的仓库 `require_tty`（review-3 T4：不是在连接前），并在该仓库 `commit_tree` 之前各取一次 `PushDeploy`。

## 6. 失败与恢复

| 情形 | 码 | 连了 daemon 吗 | 留下什么 |
| --- | --- | --- | --- |
| 非 TTY 上的确认命令：`deps approve`、要确认的 `push`、会推且要确认的 `publish`、要确认的 `chain --restore`、`config relax`、`rm --discard`，以及 D18 的 `resolve` 与 `chain` 的选择 | `NotTty` | 否（`publish` 例外：所有批次先发 checkpoint 与 `publish_plan`，只有剩余确认仓库才查 TTY，D23） | 无（`publish` 只留下 `BeforePublish` checkpoint） |
| `chain --restore` 且 `!is_ancestor(o, c)` | `InvalidInput`（`not_ancestor`） | 否 | 无 push |
| 要推且要确认的仓库，在它的 `commit_tree` 之前没有匹配的 `PushDeploy` | `NotConfirmed` | 是 | 这个仓库没有 commit。不回滚别的仓库 |
| 未知子命令、缺选择、两个选择都给、参数格式错 | `InvalidInput` | 否 | 无 |
| daemon 没跑，且是写命令（新的 `--tool-call` 也算写） | `Busy`（`daemon_down`） | 否 | 无 |
| 已有的 `--tool-call` 再来，daemon 没跑 | 成功，返回已有行 | 否 | 无新行 |
| 上游拒绝 | 上游的码 | 是 | 上游已经留下的 |
| 提议已被取代 | `NoSuchProposal` | 是 | 无移动。stderr 有替换提议。不自动批准 |
| 批准时 head 已不是主干 tip | `HeadMoved`（`main_moved`） | 是 | 无移动。不重试 |
| 链 Rewound / Diverged，人还没用 `chain` | 透传 publish 的 `InvalidInput`（`chain_rewound` / `chain_diverged`） | 是 | 无。人用 `git-strata chain` |
| 凭据被取消、用过、过期、action 不符 | `NotConfirmed` | 是 | 一次一用。人重新跑命令 |
| 请求写出去之后 socket 断了，且是写命令 | `Unknown`（`socket_closed`） | 曾经是 | 不清理。人看 `status` |
| stdout 已关，或 flush 失败 | 无 JSON（写不出） | 视命令而定 | 退出码 1 |
| RPC `UnknownMethod` / `Failed` | `InvalidInput`（`unknown_method` / `rpc_failed`） | 是 | 无 |

cli 不重放 `Unknown`，不删除现场，不在失败后改跑 `gc` 或 `rm`。

## 7. 测试清单

| 测试名 | 断言 | 来源（矩阵行 或 新增） |
| --- | --- | --- |
| `every_command_emits_ok_envelope` | §3 每个命令的成功输出都是一行紧凑 JSON，独立解析器（不是 `serde_json`）能还原；三个键都在；`data` 不是 null；成功时 `error` 为 null；没有结果的命令 `data` 是 `{}`。不断言两空格缩进 | `layerfs-telemetry/tests/timer_json.rs::json_matches_the_documented_shape` |
| `envelope_keys_always_present` | 三个键都在。成功时 `error` 为 null，不省略。失败时 `error` 是对象，`data` 不是 null。`data` 为 `{}` 只在这次失败没有结果时成立。`commit_tree` 之后的推送超时是 `ok: false`，`error.code` 为 `Unknown`，`data.pushes` 仍在，不得为了让 `data` 变成 `{}` 而丢掉 `pushes`。本行的“另一个键不出现”不沿用 | `layerfs-telemetry/tests/timer_json.rs::outcome_and_incomplete_fields_are_opt_in` |
| `json_escaping_round_trips` | `data` 里的路径与 `message` 含引号、反斜杠、制表、换行、控制字符、非 ASCII 时，独立解析器还原出原字符串 | `layerfs-telemetry/tests/timer_json.rs::escaping_round_trips_through_an_independent_parser` |
| `stdout_write_failure_is_nonzero` | stdout 在写信封时被关闭：进程退出码 1，不 panic，不把该次调用报成成功 | `layerfs-telemetry/tests/timer_json.rs::writer_failures_propagate` |
| `stdout_format_write_failure_is_nonzero` | 同上，覆盖格式化写失败这条同源用例 | `layerfs-telemetry/tests/timer_format.rs::writer_failures_propagate` |
| `stdout_flush_failure_is_nonzero` | 显式 flush 失败（`BufWriter` 的 `Drop` 会吞掉）也是退出码 1 | `layerfs-telemetry/tests/timer_json.rs::a_flush_failure_is_surfaced` |
| `error_codes_match_types_md` | 故意触发的每个 `error.code`，以及 `skipped[].code` 与 `BothChange.code` 里的码，都是 types.md `Code` 的变体名。闭集 40 个，测试从枚举读名字，不在 cli 里抄第二份。RPC 的 `UnknownMethod` 不出现在 `error.code` 里 | 新增 |
| `hook_checkpoint_is_idempotent_per_tool_call` | 同一个 `--tool-call` 对同一会话同一 repo 跑两次：两次 `data.checkpoints[].id` 相同，store 里该键只有一行；第二次没有发写 RPC。从 tool 工作区来的 `../hr-core` 记在同一会话的 `hr-core` 上，不丢掉，也不记成 cwd 的 repo。会话外的路径跳过，cwd 的检查点不因此失败。一次钩子可以记下不止一个 repo | 新增 |
| `daemon_up_read_does_not_open_sessions` | daemon 在跑时，`open_proposals` 与 `--tool-call` 的查找不调用 `Sessions::open`。第二次打开会把进行中的移动报成 `MoveAwaitingRecover`，这个测试断言没有第二次打开 | 新增 |
| `confirm_commands_refuse_non_tty` | `deps approve`、`needs_human_confirm` 的 `push`、批次里有要推且要确认的仓库的 `publish`（front 即是）、要确认的 `chain --restore`、`config relax`、`rm --discard` 在非 TTY 上退出码 1，`error.code` 为 `NotTty`，socket 上没有字节（`publish` 在会话读不到时同样没有；`non_tty_refused_before_prompt` 断言真实会话上只发了 checkpoint 与 `publish_plan`，D23）。`non_tty_rerun_of_a_landed_guarded_repo_is_not_gated`：要确认的仓库已经落地，非 TTY 重跑成功、`already_published` 带它、不弹框；内容再变则 `NotTty`，不发 `publish`。`non_tty_publish_refuses_a_guarded_repo_the_plan_left_out`（review-3 T1）：计划里没有那个仓库（已落地），`publish` 到达前另一条 Done 行落地了不同内容，daemon 回 `NotConfirmed` `plan_changed`，没有弹框，链和 origin 不变。`chain` 的 replay / drop 在非 TTY 上也是 `NotTty`，且不取凭据 | 新增 |
| `readonly_works_without_daemon` | socket 不存在时 `status`、`grep`、`files`、`diff`、`deps list`、`daemon status` 仍是信封；`publish` 与 `push` 是 `Busy`，`detail.reason` 为 `daemon_down` | `sdk/js/test/trace.mjs::store` |
| `history_is_read_from_the_store_alone` | daemon 没跑时 `status` 的检查点列表来自 store 的只读打开，不要求 socket | `layerfs-api/tests/operator_history.rs::history_is_read_from_the_store_alone` |
| `binary_file_is_marked_not_rejected` | 内容含 NUL 的文件：`diff` 该条 `code` 为 `Binary`，没有 hunk，整个命令仍 `ok`；`grep` 不把该文件的字节当文本命中，放进 `skipped` | `sdk/js/test/binary_write.mjs::blob` |
| `lossy_utf8_one_fffd_per_bad_sequence` | `grep` 命中行与 `diff` hunk 里的非法 UTF-8 按每个坏序列一个 U+FFFD 解码，命令不失败 | `sdk/js/test/exec_output.mjs::binary` |
| `diff_lists_content_changes_only` | 新增、删除、修改按内容列出；字节相同不算变更，不出现在列表里。没有游标，没有 inode 身份字段 | `layerfs-api/tests/diff_resume.rs::a_resumed_walk_lists_what_the_whole_walk_lists_after_its_cursor` |
| `diff_omits_hunks_for_binary_and_ignores_inode` | 硬链接身份不输出；类型变化按条目给出；二进制文件省略 hunk，调用不失败 | `layerfs-api/tests/sdk_compare.rs::diff_preserves_hardlink_identity_type_changes_and_hunk_omission` |
| `grep_skips_nul_and_keeps_valid_hits` | 含 NUL 的文件按 `Binary` 跳过；非法 UTF-8、多字节字符、超长行的停止点与“按行可观察”的结果一致。不断言窗口或块的扫描策略 | `layerfs-api/tests/sdk_text_scan.rs::grep_and_read_give_the_window_scan_results` |
| `no_multi_fault_order` | 不保留：clap 先拒绝参数，再解析会话与路径。没有“同一次调用里两处故障谁先报”的契约。错误码名字仍只来自 types.md | `layerfs-api/tests/method_refusal_order.rs::the_first_fault_met_is_the_refusal` |
| `path_order_is_repopath_ord` | 不保留 inode 分片续点。输出按 `RepoPath` 字节序，不按目录组件的 64 项分片 | `layerfs-api/tests/sdk_compare.rs::traversal_continues_at_64_and_65_children_in_component_order` |
| `no_pagination` | 不保留字节窗口与续页。`grep` / `files` / `diff` 各一次输出完整 JSON | `layerfs-api/tests/sdk_compare.rs::byte_limited_windows_preserve_diff_grep_and_glob_membership` |
| `conflict_json_is_not_windowed` | 不保留 `conflictsTruncated` 之类的窗口标志。`Conflict` 的 `detail` 是 publish 给的完整清单，cli 不再截 | `layerfs-api/tests/sdk_merge_diagnostics.rs::sdk_conflict_keeps_its_outcome_and_explicit_byte_window_flags` |
| `shape_is_this_doc_not_a_golden` | 不保留 SDK 方法表 golden。每个子命令的 `data` 以 §3.2 为准 | `layerfs-api/tests/sdk_method_golden.rs::public_methods_answer_as_recorded` |
| `one_method_table` | 不保留 public/operator 两张分发表。cli 到 daemon 只有 §3 这一张表 | `sdk/js/test/packaging.mjs::dispatch` |
| `results_live_in_data_not_a_log` | 不保留 trace 行。会话 id、检查点 id、commit oid 只出现在 `data` 里 | `sdk/js/test/trace.mjs::ids` |
| `listing_is_one_document` | 不保留按字节分页的列表协议。`files` 的 `paths` 一次给完 | `layerfs-content/tests/filesystem_read.rs::listing_is_bounded_by_bytes_as_well_as_count` |
| `superseded_proposal_is_not_auto_approved` | `deps approve` 得到 `NoSuchProposal` 且 `detail.state` 是另一个 id：stderr 有那条替换提议的 id，进程退出码 1，socket 上只有第一次请求 | 新增 |
| `resolve_and_chain_require_an_explicit_choice` | `resolve` 不带 `--abandon`/`--accept`、`chain` 不带三个动作之一：`InvalidInput`，不连接。两个都给同样不连接。非 TTY 上即使 flag 齐也是 `NotTty`，不连接。`chain --restore` 且 `!is_ancestor(o, c)`：`InvalidInput`，`detail.reason = "not_ancestor"`，不推、不取凭据。replay / drop 不取凭据 | 新增 |
| `launch::tests::stop_waits_until_launchd_drops_the_agent` | 模拟 launchctl 在 bootout 之后还列出服务三次：`stop` 一直轮询到不再列出才成功（D24）。原 `daemon_stop_waits_until_launchd_drops_the_agent`，改为单元测试（D38） | 新增 |
| `publish_from_bad_paths_are_input_errors_not_not_tty`、`publish_from_prefix_is_caught_in_a_single_repo_session` | 配置里有要确认的仓库、非 TTY：`S:app/a.txt` → `InvalidInput` `from_repo_prefix`（`expected = S:a.txt`），`S:nope/b.txt` → `InvalidInput` `from_path`，两个仓库都有的路径 → `AmbiguousMatch` `from_repo`；都不是 `NotTty`，daemon 收不到请求（D30） | 新增 |
| `publish_from_prefers_the_changed_repo_and_takes_a_repo_qualified_form` | 两个仓库都有的路径：没有 checkpoint 改过 → `AmbiguousMatch`，`expected[0] = S:app:src/x.ts`；只有 app 的 checkpoint 改过 → 发布到 app；`S:app:src/y.ts` → 发布到 app；两个都改过 → `AmbiguousMatch`，`changed_in = [app, lib]`；`S:lib:nope.txt`、`S:zzz:src/x.ts` → `InvalidInput` `from_path`（D31） | 新增 |
| `daemon_start_stop_refuse_a_foreign_home_without_launchctl` | 临时 HOME 下 `daemon stop`/`start` 都是 `InvalidInput` `foreign_home`；PATH 只有记录器，记录器一次也没被调，socket 上没有字节（D38）。原 `daemon_start_stop_do_not_use_the_socket` 的完整起停序列移到 `launch::tests::start_stop_cycle_and_already` | 新增 |
| `launch::tests::*`、`plist::tests::*` | 模拟 launchctl：外来 HOME、登录 home 解析不出 → 零次调用；别名 HOME + 规范 path + plist 已删 → print、bootout、轮询；外来 agent 不停也不答 `already`；尾斜杠；`path` 行解析（嵌套、`stderr path`、带空格） | 新增 |
| `git_strata_is_the_same_binary` | `argv[0]` 为 `git-strata` 时，`status` 与经 git 的外部子命令约定传入的同样参数走同一个分发，没有第二棵命令树 | 新增 |

## 8. 实现任务（TDD）

### Task 1: 信封与写失败

**Files:**
- Create: `crates/git-strata/src/envelope.rs`
- Test: `crates/git-strata/tests/envelope.rs`

**Interfaces:**
- Consumes: types.md 的 `StrataError`、`Code`
- Produces: 一行 `{ok, data, error}`，以及 write/flush 失败时的退出码 1

- [ ] **Step 1: 写失败的测试**：`every_command_emits_ok_envelope`、`envelope_keys_always_present`、`json_escaping_round_trips`、`stdout_write_failure_is_nonzero`、`stdout_format_write_failure_is_nonzero`、`stdout_flush_failure_is_nonzero`、`error_codes_match_types_md`
- [ ] **Step 2: 跑测试，确认失败**

Run: `cargo test -p git-strata --test envelope`
Expected: FAIL（信封模块还不存在）

- [ ] **Step 3: 写让测试通过的最少实现**：紧凑 JSON、三键都在、显式 flush、`Code` 名字从 types 的枚举来
- [ ] **Step 4: 跑测试，确认通过**

Run: `cargo test -p git-strata --test envelope`
Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add crates/git-strata
git commit -m "feat(cli): json envelope and write failures"
```

### Task 2: TTY 闸门与确认

**Files:**
- Create: `crates/git-strata/src/tty.rs`
- Test: `crates/git-strata/tests/confirm_gate.rs`

**Interfaces:**
- Consumes: `require_tty`；config 的 `needs_human_confirm`；daemon 钉住的三个 flag 的文件（上游要求 3）
- Produces: 非 TTY 的 `NotTty`，且 socket 无字节

- [ ] **Step 1: 写失败的测试**：`confirm_commands_refuse_non_tty`、`superseded_proposal_is_not_auto_approved`、`resolve_and_chain_require_an_explicit_choice`
- [ ] **Step 2: 跑测试，确认失败**

Run: `cargo test -p git-strata --test confirm_gate`
Expected: FAIL（闸门还不存在）

- [ ] **Step 3: 写让测试通过的最少实现**：§5 的确认顺序；替换提议只展示、不发第二次 RPC
- [ ] **Step 4: 跑测试，确认通过**

Run: `cargo test -p git-strata --test confirm_gate`
Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add crates/git-strata
git commit -m "feat(cli): require tty before confirm"
```

### Task 3: 子命令、只读路径与钩子

**Files:**
- Create: `crates/git-strata/src/main.rs`
- Test: `crates/git-strata/tests/cli.rs`

**Interfaces:**
- Consumes: §3 的方法表；daemon 没在跑时才 `Sessions::open`；search 的 `grep` / `files`；`deps::open_proposals`
- Produces: 子命令全集、本地只读路径、`--tool-call` 幂等

- [ ] **Step 1: 写失败的测试**：`hook_checkpoint_is_idempotent_per_tool_call`、`daemon_up_read_does_not_open_sessions`、`readonly_works_without_daemon`、`history_is_read_from_the_store_alone`、`daemon_start_stop_do_not_use_the_socket`（D38 之前的名字；已由 launch.rs 的 U* 单元测试和 `daemon_start_stop_refuse_a_foreign_home_without_launchctl` 取代）、`git_strata_is_the_same_binary`，以及 §7 里 `binary_file_is_marked_not_rejected` 到 `listing_is_one_document` 的各行
- [ ] **Step 2: 跑测试，确认失败**

Run: `cargo test -p git-strata --test cli`
Expected: FAIL（子命令还没分发）

- [ ] **Step 3: 写让测试通过的最少实现**：§3 的表、§5 的五步、§5.1 的只读打开。不添加 tgrep 的 CLI 选项
- [ ] **Step 4: 跑测试，确认通过**

Run: `cargo test -p git-strata --test cli`
Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add crates/git-strata
git commit -m "feat(cli): subcommands, readonly path, hook idempotency"
```

核对：`rg -o 'git-strata [a-z]+' docs/modules/cli.md | sort -u | wc -l` 至少 14。

## 9. 构建者决定记录

| 决定 | 选择 | 理由 | 日期 |
| --- | --- | --- | --- |
| D1 `git strata` | 同一二进制。git 执行 `PATH` 上的 `git-strata` | 初稿已定。两套实现会分叉。不放包装脚本 | 2026-10-23 |
| D2 daemon 没跑 | 写命令 `Busy`，`detail.reason = "daemon_down"` | 初稿已定。不加码。types.md 把这种情况写成 `ReadOnly` 的那半句不沿用：人能从 reason 看出要先启动 | 2026-10-23 |
| D5 钩子 stdin | `--tool-call` 且 stdin 非 TTY 时读 Claude Code 的钩子 JSON，取出 `file_path` / `file_paths` / `edits[].file_path` | daemon 要把 Edit/Write 的路径送进 `Inbox::hint`。命令行仍是简报里的那一条，路径不靠人再写一遍 | 2026-10-23 |
| D6 Client deadlines (R2) | status 30 s / --all 120 s; sync 600 s; flag > env; 0 unlimited. Refused/missing socket immediately daemon_down with socket_exists. Timeout reason is client_timeout: complete write → Unknown; read/incomplete frame → Busy. waited_secs includes any parser-rejection attempt and resend. sync --check --hook ignores --timeout and GIT_STRATA_TIMEOUT and keeps its five-second process budget. | No cancellation or replay after the final newline; no inference that a queued write started. | 2026-11-03 |
| D7 RPC 层错误 | `UnknownMethod` / `Failed` 收成 `InvalidInput`，reason 为 `unknown_method` / `rpc_failed` | 这两个不是 `Code`。最近的已有码是参数不被接受 | 2026-10-23 |
| D9 二进制与非法 UTF-8 | `skipped[]` 与 `preview.code`；文本按每个坏序列一个 U+FFFD | 3e 把形状交给 cli。整个调用不因一个二进制文件失败 | 2026-10-23 |
| D10 排序与分页 | `RepoPath` 字节序；一次输出，不分页 | 3d 的续页与 inode 序不保留，排序得有一个确定的规则 | 2026-10-23 |
| D11 `files` 的 glob | 一个可选位置参数，不是 flag | search 的 `files` 要 glob。T11 禁止的是 tgrep 那种选项，不是这个位置参数 | 2026-10-23 |
| D12 行尾 | 紧凑 JSON 后恰好一个 `\n` | “一行”要能被按行读取。多出来的字节会让独立解析器失败 | 2026-10-23 |
| D13 `publish --assign` | 与 `git-strata assign` 同一次 `assign` | design §6.5 的写法与冻结的方法名都要能用，不能变成两个实现 | 2026-10-23 |
| D15 plist 路径 | `~/Library/LaunchAgents/com.gwd.git-stratad.plist`，域 `gui/<uid>` | `start` 没有路径就无法 bootstrap。Label 用 daemon 已定的 `com.gwd.git-stratad` | 2026-10-23 |
| D16 重复 start/stop | 已启用且正在运行，或已确认卸载（stop），返回 `data.already = true` | `launchctl bootstrap` 对已加载的服务会失败。人再跑一次不该看成故障 | 2026-10-23 |
| D24 `stop` 等服务真正卸下 | `bootout` 之后轮询 `print`，收到目标 label 和域的明确未找到回复才返回，最多 10 s | 真实安装里 `stop` 后立刻 `start` 得到 `already` 而 daemon 没在跑。[实现时补的决定] | 2026-10-26 |
| D30 `publish --from` 的路径错误先报 | `--from S:PATH` 的 PATH 在会话里找不到仓库时，不再先对全部配置仓库做 TTY 检查（那会把路径错误变成 `NotTty`），直接返回：PATH 以会话里某个仓库名开头且去掉它之后在该仓库存在 → `InvalidInput` `from_repo_prefix`，`detail {path, session, repo, expected}`（单仓库会话也查）；多仓库会话里没有仓库有它 → `InvalidInput` `from_path`，`detail {path, session, repos, expected}`，message 写明 SESSION:PATH 格式；几个仓库都有 → `AmbiguousMatch` `from_repo`（不变）。这些都只读 store 与工作区，socket 上没有字节。会话不存在（`NoSuchSession`，含完整 publish 关闭之后的重试）同样直接返回，不再先做 TTY 检查，避免把已关闭的会话报成 `NotTty`；其它读不到（如 store 不存在的 `NoSuchPath`）仍先做 TTY 检查（`confirm_commands_refuse_non_tty`）。[实现时补的决定] | 真实使用里 `publish --from S:staff-api/x` 在非 TTY 上得到 `NotTty`，agent 以为要人类，实际是路径写错；路径错误不是要确认的动作，不变量 7 不涉及 | 2026-10-26 |
| D31 `publish --from` 指定仓库、按 checkpoint 消歧 | 新增 `--from S:REPO:PATH`：第一个与第二个 `:` 之间的文本是会话里的某个仓库名时当作 REPO，否则第一个 `:` 之后全部是 PATH（`S:PATH` 不变，PATH 里可以有 `:`；以 `<repo>:` 开头的 PATH 写成 `S:<repo>:<repo>:...`）。REPO 的工作区（磁盘或 base）没有 PATH、或 REPO 形似仓库名但不在会话里 → `InvalidInput` `from_path`。`S:PATH` 有几个仓库都有时，取会话里 checkpoint 改过该路径（目录则其下任一路径）的那一个仓库；没有或不止一个改过 → `AmbiguousMatch` `from_repo`，`detail {path, session, candidates, changed_in, expected}`，`expected` 是每个候选的 `S:REPO:PATH`。只读 store，纯 cli 改动，daemon 不变。[实现时补的决定] | 真实使用里 #9301 的 `src/utils/apis/locationDuty.ts` 在 admin 与 tool 都存在，只有 admin 改过它，`--from` 无法指到 admin，发版被卡 | 2026-10-27 |
| D17 全部跳过 | `deps approve` 每个会话都 `OpenFiles` 时仍 `ok: true`，条目里是 skipped | types.md：按条目返回，其余照常移动。没有“全部跳过”这个码 | 2026-10-23 |
| D18 选择要 TTY | `resolve`，以及 `chain` 的 replay / drop：非 TTY 返回 `NotTty`，不连接，不取凭据。`chain --restore` 在仓库要确认时走与 `push` 相同的 `PushDeploy`，会弹框。不再说 chain 从不弹框 | 裁定要求没有人的选择就不运行。replay / drop 不推，所以不取凭据。`--restore` 是推送，用已有的 `PushDeploy`，不新加 `Action` 变体 | 2026-10-23 |
| D19 Help text | help, --help, --version: text stdout, exit 0. help runs before environment/config setup; unknown topic → InvalidInput help_topic. | Each output ≤ 4096 bytes, except `rm --help` ≤ 8192 (amended 2026-11-06: RM_AFTER carries the per-reason auto-close recovery map); index ≤ 1536. Full gate only in help gate; command summaries retain anti-bypass guidance. | 2026-11-03 |
| D20 待确认提示 | 成功之后读 `deps::open_proposals`，不调用 `Sessions::open`，失败不影响退出码。2026-10-27 起放进 `data.pending_proposals`，stderr 那行只在终端上打 | design §6.4 第 4 步要每次 CLI 都提示。不能为了提示再发一次写 RPC，也不能再开一个 `Sessions` | 2026-10-23 |
| D21 钉住的值读不出 | 当作要确认，先 `require_tty` | 读不出就放行，等于让一份坏文件跳过 TTY 检查 | 2026-10-23 |
| D23 publish 的 TTY 检查只看还要做事的仓库（review-2 N2） | cli 总是先发每个批次的 `BeforePublish` checkpoint，再发只读的 `publish_plan`（daemon.md §4），然后只对 `repos` 里那些要推且要确认的仓库 `require_tty`、展示链顶、发 `shown`。全部已经落地 → 不查 TTY，`publish` 回 `already_published`。还有要确认的仓库且不是 TTY → `NotTty`；在此之前送到 daemon 的只有这些 checkpoint 和 `publish_plan`：不发 `publish`，不弹框，不取凭据。checkpoint 或 `publish_plan` 失败、批次有确认仓库且不是 TTY → 通常为 `NotTty`，原错误放在 `detail.plan_error`；`Busy` 和基线拒绝保留原码，不包装。计划需要刷新缓存而 repo 锁被占时回 `Busy lock_wait`，等持锁者完成后重跑。即使没有要确认的仓库也先发 `publish_plan`，让 R2 基线门检查全部批次；旧 daemon 已接受此方法，新消息字段仍由 `publish.message` 功能探测控制。`publish` 请求带 `plan`：TTY 检查覆盖了的那些仓库（可以为空）。`publish_plan` 与 `publish` 之间历史可能变（别的发布落地了不同内容），daemon 重算后多出来的要确认仓库不在 `plan` 里 → 在弹框、取凭据之前 `NotConfirmed`（`plan_changed`），什么都不写；agent 重跑，cli 重新计划并查 TTY（review-3 T1）。[实现时补的决定] | agent 重跑是主流程（D22）：之前要确认的仓库已经落地、只剩不用确认的仓库时，非 TTY 的重跑不该因已经落地的仓库被拒。checkpoint 只是记录当下内容，不是要确认的动作；不变量 7 守的是发布、弹框和凭据 | 2026-10-24 |
| D22 钩子的工具调用 id | `--tool-call` 不带值或为空 → 取 stdin JSON 的 `tool_use_id`；仍缺或为空 → `InvalidInput`（`checkpoint_reason`）。§3.5 的命令行改为 `git-strata checkpoint --tool-call`。[实现时补的决定] | Claude Code 不设 `TOOL_USE_ID` 环境变量，原命令行会传空串，每次钩子都失败 | 2026-10-23 |
| D31 `--repo` 与 `add` | `new --repo R`（可重复）给精简会话；不带时保留 `--repos` 的整套布局；新命令 `add [--session S] --repo R…`。`NoSuchRepo` 的 `not_in_session` 带 `detail.fix` 原样给出这条 `add` 命令。cli 只在 `--repo` 时给 daemon 发 `only` | 见 session.md D51/D52。新 flag 不改 `--repos` 的含义，旧用法与旧 daemon 都不受影响。否决：给 `--repos` 加 `--only` 修饰 | 2026-10-27 |
| D32 路径落在哪个工作区：末尾的符号链接不跟随（review P1-9） | `checkpoint`/`restore` 等把路径映射到会话与 repo 时，最后一个分量是符号链接就只解析它的父目录、保留链接名；这样落在某个工作区里就用它（链接条目本身）；链接本身不在任何工作区里（外面指进来的链接）才跟随到目标 | 原来整条路径 canonicalize：`restore CP link` 恢复的是链接指向的文件，改过的链接原样不动 | 2026-10-27 |
| D33 `gc --store [--dry-run]`（review P1-12） | 全局 store gc 是显式的选项，不是 `gc` 的缺省：`--store` 调 daemon 的 `gc { store: true }`（30 天保留期，daemon.md D33）；`--dry-run` 要求 `--store`（clap `requires`），走只读的 `gc { store: true, dry_run: true }`，回 `{ dry_run: true, preview }`，什么都不改。帮助里写明先跑 `--dry-run` |
| D34 推送计划写出目标 URL（review P1-15） | 要确认的 `push`/`publish`/`chain --restore` 在 stderr 的计划里多一行 `  to <origin 推送 URL>`（用户信息写成 `***`），读不出就写一句说明；弹框文字也带这个 URL（confirm.md §5.6），daemon 在锁里核对它没变（daemon.md D35） | 人批准的是推到哪里，不只是哪个分支 | 2026-10-27 |
| D36 `ls`、`status --brief`、`ls --table`（status-perf C，D4/D6） | 新增 `ls [--table]` 与 `status --brief`，只读 store（§3.2、§5.1）。daemon 方法不新增：`status` 多两个可选参数 `summary`、`workspaces`（daemon.md §4）。**修订 D19**：`ls --table` 成功时 stdout 是表格不是信封；出错仍是信封、退出码非 0。推迟到 daemon-independence r5：`--wait N`、`Busy starting` 不回退的语义、共享等待机制 | `status --all` 在 8 会话 42 工作区上要 30–60 s，大半是工作区与旧树的文件系统工作；列会话不需要这些。人看的列表要能直接读 | 2026-10-28 |
| D35 `--repos` 的提示与 `daemon status` 的 `fds` | `new --repos` 时 cli 在 stderr 写一行 `note: --repos tracks A,B; every configured repo still gets a workspace (pass --repo R for only these)`；`--repo` 时不写。`daemon status` 把 daemon 的 `fds` 原样放进 data。`new` 失败已回滚时错误带 `detail.rolled_back = true`（session.md D56），cli 原样透传 | 事故 2026-10-27：agent 把 `--repos tool` 当成只建 tool，得到 23 个工作区；`fds` 在 daemon 里有、cli 丢了。提示走 stderr，不改 data | 2026-10-27 |
| D36 `new` 记录 agent | 检测见 §3.1。只有检测到 agent 时，cli 先用 `daemon_status`（读超时与写超时 `PROBE_DEADLINE` = 5 秒，`rpc::call_within`）看 `features` 有没有 `new.agent`：有才在 `new` 的参数里带 `agent`；没有、超时或出错就不带，会话照常建，加 `AgentNotRecorded` 警告。探测之后 daemon 换成了旧版、拒绝了 `agent`（RPC `Failed` 且消息含 ``unknown field `agent` ``，那时什么都没执行）：去掉 `agent` 重发一次 `new`，同样加警告；别的错误一律不重发。没检测到 agent 不探测、不发字段，与以前的请求逐字节相同。测试的 `Home::cmd` 去掉 `GIT_*`、`STRATA*`、`CLAUDE*`、`CODEX*`、`CURSOR*` 环境变量，跑测试的 agent 不会漏进被测命令 | 旧 daemon 的参数拒绝未知字段，直接发会让新 cli 配旧 daemon 时 `new` 整个失败；探测一次比失败后猜原因可靠。`tests/agent.rs`：新 daemon 拿到 agent；旧 daemon 从没见过这个字段且会话带警告；探测后换成旧 daemon 只重发一次；别的拒绝不重发；没有 agent 不探测；不合法的显式值什么都不发；探测有上限；在进程内 daemon 上端到端（`STRATA_AGENT`、`--agent` 压过环境、`CLAUDE_CODE_ENTRYPOINT`、都没有） | 2026-10-27 |
| D37 `session ports` / `session exec`（dev-ports，peilin 定） | 并行的 `tauri dev`（不同会话）各用自己的端口，已提交的配置一字不改。daemon 在 `new` / `add` 时给每个会话工作区租一块 4 个端口（store.md §4.4 `dev_ports`，config.md §2.6）；主 checkout 没有租约，用项目的默认端口。cli：(1) 选择：`--session` / cwd 的会话，再 `--repo` / cwd 的 repo / 全部 repo。(2) 租约：先读 store（只读 open，daemon 不在跑也行）；没有才调 `ports_ensure`，daemon 不在跑时透传 `daemon_down`（D3：agent 不启动 daemon）。旧 daemon 回 `UnknownMethod`（`InvalidInput unknown_method`）→ `Unsupported`，`detail.reason = "daemon_too_old"`；不先探 `features`，因为未知方法在执行任何东西之前就被拒绝。(3) 检查（`exec` 默认做，`--no-check` 跳过；`ports --check` 只报告）：对每个端口，`/usr/sbin/lsof -nP -iTCP:<p> -sTCP:LISTEN` 找监听者，再按监听者的 cwd 是否在工作区里分 `ours` / `foreign`；没有监听者时做绑定探测（`0.0.0.0`、`[::]`、`127.0.0.1`），被占是 `unidentified`，探测出错是 `probe_error`。动作表，第一条命中的为准：有本工作区的监听者 → `PortInUse already_running`（`exec` 与 `--reassign` 都拒绝）；`--reassign` 其余情况都继续；有 `foreign` → `PortInUse foreign`，`detail.fix` 是 `git-strata session ports --reassign --session S --repo R`；有 `unidentified` → `Busy port_unidentified`；有 `probe_error` → `Busy port_probe_error`。cli 从不杀进程，也不自动换端口：换由用户（或 agent 按 `fix`）显式跑 `--reassign`。(4) `exec`：cwd 在所选工作区里就留在原地；cwd 不在任何会话工作区里就 chdir 到工作区根；在另一个工作区里 → `cwd_mismatch`。设上九个变量（覆盖继承的值），`execvp`。(5) `--tauri`：把 `--config <STRATA_TAURI_DEV_CONFIG>` 加进 tauri dev 的参数，让 `build.devUrl` 指向 web 端口。直接启动（`tauri dev`、`cargo\|npx\|bunx\|pnpx tauri dev`、`pnpm exec tauri dev`）插在第一个 `--` 之前；包脚本（`bun\|pnpm\|yarn\|npm run X`，必须写 `run`）只在 `package.json` 的脚本恰好是一条字面的 `[NAME=v…] (tauri\|bunx tauri\|npx tauri) dev [opts]`（或裸的 `[bunx\|npx] tauri`，此时转给脚本的第一个参数是 `dev`：`bun run tauri dev`，npm 去掉自己的 `--` 后算，`npm run tauri -- dev` 也行）、不赋 `exec` 要设的变量、不含裸 `--` 时追加在末尾（`npm run` 先补一个 `--`）；命令里再有裸 `--` 会落到 app 而不是 tauri，拒绝。不带 `run` 一律拒绝（包管理器可能跑同名的自带命令，如 `bun test`、`pnpm help`、`yarn workspace`；impl-r2）；脚本名以 `-` 开头拒绝（`npm run --prefix=../x dev` 会被 npm 当成选项，impl-r2 B1）；会换包的选项（`--prefix`、`--filter`、`-w`、`--workspace`、`--cwd` 等）以及 npm 在它的 `--` 之前的任何选项都拒绝，因为跑的就不是校验过的那个脚本（impl-r1 B1）。认不出 → `InvalidInput tauri_launcher`，`detail.fix` 教用 `sh -c 'tauri dev --config "$STRATA_TAURI_DEV_CONFIG"'`。启动方式在拿租约之前就校验，失败不写任何东西 | 端口冲突是并行会话的常态；把端口交给进程（而不是改 `tauri.conf.json`、`.env`）就不碰已提交的文件。只检查不杀进程，是因为监听者可能是另一个会话或人自己的 dev server | 2026-10-28 |
| D38 `daemon start`/`stop` 只管登录用户的 LaunchAgent（2026-10-28 事故） | 见 §3.2。`gui/<uid>` 域按用户不按 HOME，临时 HOME 的 `daemon stop` 曾把正在用的 agent 卸掉；临时 HOME 的 `start` 会让 daemon 读真实 store（plist 不设 HOME）。所以 HOME 必须是登录 home，否则 `foreign_home`；装上的 agent 来自别的 plist → `foreign_agent`。agent 从不起停 daemon，`daemon_down` 时继续干活并告诉人。测试只用 `Launchctl` 模拟或只有记录器的 PATH | 否决：按 HOME 换 label（launchd 与 GUI 都认固定 label）；没有 `path` 行时拒绝（人就停不了自己的 daemon） | 2026-10-30 |

### R2 deadlines, cwd guards and help topics

`call_within` recomputes remaining time before every syscall, including a
nonblocking connect. ECONNREFUSED/ENOENT immediately mean daemon_down with
socket_exists; local read fallbacks remain available for stale sockets.
EINTR/EAGAIN retries and EINPROGRESS completion stay within the deadline.
Timeout detail includes method, waited_secs, phase and request_sent. The final
newline is the dispatch boundary: incomplete requests are Busy; complete writes
are Unknown with outcome in_progress and “may still run”. Reads are Busy and
never trigger fallback (including brief status). One 2 s daemon_status probe
adds holds/queues when available, or daemon_status: unresponsive. Older daemons
may omit queues. A timeout closes the socket without cancelling daemon work.

A TTY or --progress enables stderr waiting notes every 15 s, using 2 s probes.
stdout remains one compact JSON envelope; never combine stderr into a jq pipe.

Non-check sync sends defaulted caller_pids/allow_cwd/allow_cwd_holders. A strict
old daemon's explicit unknown-field rejection permits local checking and one
resend without new fields, using the same absolute deadline. The local sync
guard selects tracked workspaces from the manifest; untracked siblings cannot
move. For a resolution spanning multiple selected repos, it uses saved report
paths and legacy workspace conflicts to identify exactly one repo, matching
the daemon. Zero or multiple matches return `ambiguous_resolution`; a cwd in
another repo does not block the resend. Other errors, especially Unknown, never
permit resend. No extra capability probe is added. The daemon guards caller cwd before
fetch/anchor/queue work, even for up-to-date, non-following and acknowledgement
requests; check/hook are exempt. Run `cd ~ && git-strata sync --session S`, then
cd back. The additive compatibility path also covers deps approve/propose --switch.
Run `cd ~ && git-strata deps propose --session S --repo R --switch`, then cd
back to the workspace path. From inside, `--allow-cwd` accepts the caller PID
chain's stale cwd. A skipped `OpenFiles` switch with `detail.reason = cwd_holders`
needs `--allow-cwd` for that chain, other holders to cd out, or an explicit
`--allow-cwd-holders` override. Other `OpenFiles` skips need the processes holding
deps files stopped (only if you started them); neither cwd flag bypasses those
file or mapping protections.
Legacy deps guards check rollout candidates only and exempt direct children of
the daemon when its pid can be identified from its instance-lock descriptor.

`git-strata help` lists topics and commands: gate, push-guards, errors,
errors-publish, publish-plans, output, headless, sync-ack. `help <command…>` matches that
command's --help byte for byte. Full gate/push texts remain single macros.
`<command> --help` describes the installed version.

### R2 core additions

new --base and publish -m/--message-for are feature-gated. Publish always asks
for a read-only plan after BeforePublish checkpoints, including unguarded
repos; base_* and baseline_moved refusals remain their own errors on non-TTYs.
The plan prints each gated repo's chosen subject. CLI reconstruction preserves
message_source by repo. The error fix for baseline_moved is a literal publish
command; unsafe base recovery fixes begin "ask the human". daemon status keeps
alerts unchanged and adds alerts_at/pins_meta. A stuck deferred auto-rebase
can trigger one Stop-hook hand-back even when unpublished=false or behind=0;
non-following repos receive no sync recommendation.
The base-safety instructions live in `git-strata help errors-publish`, linked
from publish command help, so the combined message/base flags keep `--help`
within its 4 KiB budget.

## Config reload

`git-strata config reload` is agent-safe and needs no TTY. It checks the daemon's
`features` for `config.reload`, sends `config_reload {}`, and prints the normal
`{ok,data,error}` envelope. `data` is the ReloadReport documented in
[config.md](../config.md#hot-reload-configreload). Exit 0 means applied/unchanged;
2 rejected, 3 pending after 15 seconds (rerun), 4 daemon too old, 1 argument,
transport, output or invalid-report failure. Rejected, pending, too-old and
invalid-report replies also print their message to stderr; argument and transport
failures use the ordinary JSON error path without that notice. Output failures
print a stderr diagnostic. An old daemon gets exactly:
"this daemon loads config only at start; ask the owner to restart it". The CLI
never restarts it. After editing config, check membership in data.repos and read
pending_relax before using a newly configured repo. config add-repo is phase 2.

For config relax, the CLI sends shown flags only to a daemon with config.reload;
old daemons keep the existing repo-only request. New daemons refuse old clients'
repo-only relaxation with InvalidInput/shown_required. Other RPC Params retain
deny_unknown_fields; no API version bump or implicit lifecycle action is added.


`config reload` is agent-safe. Its feature probe is bounded; the reload request
itself has no client deadline and waits for the daemon's fresh-attempt report. The normal envelope preserves
the full report in `data`, including rejected, pending, and unrecognized outcomes.
Rejected reports expose their first daemon reason (`parse`, `invalid_config`,
`restart_required`, `stale_rows`, `spawn_failed`, etc.), falling back to
`config_rejected`. Other reload reasons are `reload_pending`, `daemon_too_old`,
and `invalid_reload_report`. See [config.md](../config.md#hot-reload-configreload).

### Session completion marks (P1)

A full publish closes its session. `git-strata mark --session S done --note "what landed and what is left"`
records completion and itself removes no files, releases no workspace, changes no lifecycle
and deletes no checkpoints, but the daemon can close a done session on a later publish or push
of its repos once everything has landed. Resume with `git-strata mark --session S active`,
which clears the mark, note and attribution. `rm` remains available when `data.auto_close`
says it is yours; a fully landed publish needs no manual `rm`.
A `Dirty` refusal should be handed back as a done mark with the unpublished work
explained; an agent must never run `rm --discard` or try to bypass its gate.

`--session` is required and resolves an id or ticket like `rm` (`AmbiguousMatch`
for several matches). States are exactly `done` and `active`. `--note` is optional
for done, 1–2000 UTF-8 bytes; tab and newline are allowed, other C0 controls refused
(`InvalidInput reason: "note"`). Active takes no note. `--agent` has the same
flag/environment/marker precedence as `new`; only setter kind is stored in P1.
The CLI requires the `session.mark` feature before sending `mark`; older daemons
return `Unsupported reason: "daemon_too_old"`, without attempting the write.
No TTY or confirmation is needed. The usual envelope carries `{session, mark}`.

Full status, summaries, `ls`, and `sync --check` carry the optional mark;
`ls --table` adds MARK (`active` for an absent mark). Status reports `unpublished`
from the reconciled live overlay. Edits checkpointed and then reverted remain
restorable but do not count as unpublished, nor does an old checkpoint after its
content has landed on main. A cold/reset tracker stays conservative until scanned.

### new-lock: `new`/`add` retry by default

`new` and `add` no longer wait behind a busy repo lock (session.md, new-lock section).
A repo whose due fetch cannot take its lock is skipped and reported as a
`FetchSkipped` warning (§4 table); a bounded lock wait that expires before anything
was created comes back as `Busy` with `detail.reason: "lock_wait"` and
`detail.retry_safe: true`. The daemon certifies a pre-write lock wait in two places: the head
step of `new`/`add` when every failed repo failed with `lock_wait` (it wrote nothing
but fetch records and tracking refs), and `add`'s session-queue take when it expired
before `Sessions::add` started.

- `wait::retry` sends the same params again, unchanged, while the reply is such a
  certified refusal, sleeping 1 s and doubling to 10 s. Any other reply, success or
  failure, a bare `lock_wait` without `retry_safe` included, is returned at once. An
  older daemon never sets `retry_safe`, so against one the CLI retries nothing.
- `--timeout SECS` (else `GIT_STRATA_TIMEOUT`, else 600; 0 = unlimited) is the retry
  budget. It is checked only between attempts and never bounds one call: the first
  attempt and every retry use the unbounded `rpc::call`, so a `new` waiting in
  `after_new` (§5.1 steps after the session exists) runs past it. A bad value is
  `InvalidInput reason: "timeout"` before anything is sent.
- On stderr (TTY or `--progress`), before each retry and on the last refusal, one
  line names the holder from the refusal's detail:
  `waiting (45s): new; repo tool held by sync (session s-uijvlo3l, request, 2m10s); retrying`
  (`giving up` once the budget is spent, `held by (handing over)` when the lock was
  between holders). A `lock_wait` that is not retried ends `; not retried`.
- The last certified refusal once the budget is spent gains `detail.retries`,
  `detail.waited_ms` and `detail.fix` ("no session or workspace was created or
  changed (fetch records and tracking refs may have); rerun, or pass --timeout 0 to
  keep retrying"); `retry_safe` and the holder fields stay as the daemon sent them.
- `new`'s unknown-`agent` resend (D36) stays inside one attempt, so a daemon swapped
  for an older one between the probe and the call is still handled once.
- An agent whose own tool timeout kills `new` must check `git-strata ls` for the
  ticket before running it again: the session may have been created after the kill.
- Against a daemon before 0.3.2 the CLI keeps that daemon's blocking `new`/`add`.
  A CLI before 0.3.2 surfaces a certified `Busy lock_wait` directly and passes
  `FetchSkipped` through in `warnings`. CLI 0.3.2 retries certified `new`/`add`
  refusals.

## Retrying an upgrade refusal

Each application RPC probes `daemon_status{verify:false}` for `envelope.client`.
The bootstrap probe uses the legacy envelope. The public `daemon status`
command validates the floor on its own unannotated status reply. A supported peer receives
`client` with the CLI release; a peer announcing a release below `MIN_DAEMON`
returns `Unsupported daemon_too_old` on the client. If the serving worker
changes, its exact RPC `Failed` with `unknown envelope field "client"` permits
one resend without that field. Handler errors and lost write replies do not
permit this fallback.

`Busy upgrading` with boolean `retry_safe: true` uses the GS-2 backoff for
one RPC. Its capability probe, both parameter variants and its single envelope
downgrade share that budget and backoff. The budget is `--timeout SECS`, then `GIT_STRATA_TIMEOUT`, then
600 seconds. Zero is unlimited. A command's earlier writes stay completed.
`new` and `add` retain their certified busy-repo retry. `--wait` adds the
pre-dispatch `starting` and `store_unavailable` refusals. A failed connection
returns immediately. Each status/sync attempt shares one I/O deadline across negotiation and parser
fallback. A certified retry gets a fresh I/O deadline. The Stop hook keeps its
private five-second process deadline even when the regular timeout flag or
`GIT_STRATA_TIMEOUT` is set. When a write deadline expires after its
newline was sent, `Unknown client_timeout` reports `outcome: in_progress`.

**Request ids** (slice 10c). When the probed `features` include
`envelope.request_id`, every write sends a fresh `request_id` (32 hex digits)
per parameter set, and all retries of that set reuse it. Two more refusals are
then retried with the same budget and backoff: `Unknown socket_closed` (the
connection closed after the request was sent; the CLI adds `retry_safe: true`
and `request_id` to the detail) and the daemon's `Busy request_in_flight`
(`retry_safe`, the first send is still running). The daemon replays the
recorded reply, so a resent write runs once. Once the budget is spent the last
`socket_closed` carries a `fix` saying it may have run. Without the feature,
and for reads, nothing changes: no `request_id`, and `socket_closed` returns at
once.

A newer local store is reported as `Unsupported cli_too_old` before the
checkpoint command sends an RPC. The repair identifies the release from
`store_state.json` when its root and schema agree with the failed open.


## Webhooks

Both commands first require `daemon_status.features` to list `webhook.emit`,
even before reading input files. Otherwise: `Unsupported` / `daemon_too_old`,
no write. Neither has a local fallback. They use the ordinary single-line
envelope and exit 0/1. The write RPCs retain the usual drain/upgrade handling
(`Busy` / `draining` or `upgrading`). See [daemon.md §3](daemon.md).

`emit` accepts exactly `flow.waiting_human`, `flow.failed`, `flow.parked`,
`flow.completed` (the default subscriptions), `review.blocked`,
`deps.proposal_created`, `step.completed`, `deps.proposal_approved`,
`deps.proposal_rejected` and `deps.proposal_applied`. Repeating `--hook` selects a
subset; omission considers all hooks. Neither case overrides `enabled` or
`events`. The daemon generates `evt-` plus 26 random base32 characters unless
`--event-id` supplies 8–64 `[A-Za-z0-9._-]` characters. Deduplication is per
hook and ID (24 h, bounded history). `--flow`, `--session`, `--ticket`,
`--step`, `--status` and `--reason` set the corresponding fields. Any of
`--gate`, `--action` and `--resume` supplies
`action_required:{gate,command,resume,see:null}`. Nothing is executed. Never
put credentials in payload fields or input files.

- `--run RUN_ID` sets `run_id` and reads the [handoff manifest](handoff.md#webhook-emit)
  under the configured root, even for `--dry-run`. The CLI sends its absolute
  path as `handoff_manifest` and takes `flow`, `session` and `ticket` from the
  manifest only where the corresponding flags were omitted. Nulls stay null.
  Without `--run` there is no lookup; both `run_id` and `handoff_manifest`
  are null. Failure to load local config (`config_unreadable`) or read a
  valid manifest stops the command before `webhook_emit`. The daemon drops
  paths over 1100 JSON-escaped bytes (null, `handoff_manifest` in `clipped`).
- `--summary` supplies text directly. `--summary-file` reads UTF-8 up to
  64 KiB, refusing larger files (`TooLarge` / `webhook_summary_size`). The
  daemon cleans and clips accepted text; `bytes` is the final body length
  (≤4095), `clipped` lists affected fields.
- `--verdict-file` reads a v1 step or review verdict or a v2 review verdict. `--run`
  alone never selects a verdict. If both `--run` and a file `run_id` are
  present they must match (`InvalidInput` / `verdict_schema`).
  Only `{kind,status,round,scope,blocking,summary,path}` goes to the daemon;
  `path` is the CLI argument, including if relative. No referenced file
  is followed. Over 2048 bytes → `TooLarge` / `verdict_size`; invalid JSON
  or projection → `InvalidInput` / `verdict_schema`; newer version →
  `Unsupported` / `handoff_schema`. Both inputs require regular files, not
  symlinks. Missing → `NoSuchPath`, unreadable or invalid summary encoding →
  `InvalidInput`, with `webhook_summary_file` or `webhook_verdict_file`.
- Normal states: `queued`, `deduped`, `rate_limited`, `skipped` (`why`:
  `disabled` or `not_subscribed`). With no matches `deliveries` is empty,
  still a success. If local config then shows no hooks the CLI also writes
  `note: no webhooks configured` once to stderr, even without a TTY.
  `--sync` waits up to about 11 s for first attempts (`delivered`, `retrying`,
  `rejected`; still pending → `queued`). `--dry-run` takes precedence: no
  queue or POST, empty deliveries, clipped `body` included.
- `InvalidInput`: `webhook_event`, `webhook_event_id`, `webhook_hook`,
  `webhook_run_id`, `webhook_flow`, `webhook_session`, `webhook_step` or
  `webhook_manifest_path` (daemon path check). `Busy` / `webhook_queue_full` is
  retry-safe. Persistence failure → `Unknown` / `webhook_outbox`. Invalid clock
  → `InvalidInput` / `webhook_timestamp`; body construction failure → `Corrupt`
  / `webhook_payload`.

`test NAME` sends one `webhook.test` to the enabled hook regardless of its
subscription list, without queueing or retrying. It shares the 60/hour cap.
`data` shows credential metadata, header names, a redacted URL and signature,
request ID, byte count and response status/timing, never credential values or
response content. On failure the CLI also copies `error.detail.diagnostic`
into `data` if present; otherwise `data` is `{}`. A missing key or bearer file
is `NoSuchPath` / `webhook_secret_missing`; `InvalidInput` covers
`webhook_secret_mode`, `webhook_secret_owner`, `webhook_secret_not_file`,
`webhook_secret_empty`, `webhook_secret_env_unset` and permanent rejection
(`webhook_rejected`). Transient failure or rate limit → `Busy` /
`webhook_delivery_failed` (`retry_safe:true`).

## Publish preview

`git-strata publish --dry-run --from SESSION:REPO:PATH` takes the usual
before-publish checkpoints, asks the daemon for `publish_plan` and returns
its `repos`, `subjects` and `already_published` in the success envelope.
The command ends before confirmation, commit or push. Planning errors reach
the caller directly.

## Publish plans

`publish --prepare`, `publish --plan ID` and `publish status ID`
(`src/publish_plan.rs`) are the command line of the strict plans (daemon.md
"Strict publish plans"). `publish --from` and `publish --dry-run` are unchanged.

- **Older daemons.** All three ask for the feature `publish.strict_plan` first.
  Without it the answer is `Unsupported` `daemon_too_old` with `detail.feature`.
  `--prepare` asks before its first checkpoint, so nothing was written.
- **`--prepare`** selects as `publish` does: `--from`, or the picker on a TTY, with
  `-m` and `--message-for`. It records the `BeforePublish` checkpoints, sends
  `publish_prepare` and returns the plan as `data`. No TTY or confirmation. When
  nothing is left to plan but the push of a commit in `data.landed` was refused or
  never sent, the answer is the `PushRefused` that `publish` gives for it, with the
  same `data`.
- **`--validate-group`** requires `--prepare`. Check `publish.validate_group`
  before any checkpoint and again on the preparation call. Send
  `validate_group: true` only on request. An older daemon gives
  `Unsupported` / `daemon_too_old`. Keep the flag when preparing again.
  The plan and its status expose `data.group_validation`. Terminal output
  names each repo's source and check counts and warns about unverified
  sequential rollout. File group errors require explicit selection.
- **`--plan ID`** reads the plan first (`publish_status`). When a repo that was not
  started yet has a push that needs a human, it needs a TTY: `NotTty` with
  `detail.command` otherwise. As for `publish`, the daemon, the pin and config.toml
  are asked, and one that wants a human is enough. If the plan cannot run any more
  by what is known here, that refusal is returned instead of `NotTty`, because a
  human could not run it either. Before the prompt, stderr shows for each such repo
  the target, the commit subject, the changed paths, the `git diff` command for the
  whole change and the unpushed commits that go out with it. Control characters and
  invisible ones are spelled out, so that a file name cannot rewrite or hide what is
  being approved.
- **The reply** of `--plan` is the envelope of `publish` with `data.plan_id` and
  `data.state`. The exit code and `error` follow the same rules: a refused push is
  `PushRefused` with the commit in `data.commits`. A run that fails after a repo got
  its commit has both keys too.
- **A commit that was never sent.** The daemon marks an `already_published` entry
  with `stopped` `Interrupted` when the run that made the commit died before its
  push. `push: null` alone would read as a repo that does not push, so the answer is
  `PushRefused` `push_not_sent` with `repo`, `commit` and `fix` (`git-strata push
  REPO`), for `publish` as well as for `--plan`, until the commit is at origin.
  The entries of `data.landed` are marked in the same way.
- **A commit that was dropped.** When a human took a plan's commit off the chain
  (`chain --accept-origin drop`) before origin had it, its entry has `stopped`
  `Dropped`, whether the push was refused, never sent or never answered.
  `git-strata push` would have nothing to send, so the answer of `--plan` is
  `PushRefused` `commit_dropped` with `repo`, `commit` and the entry's `fix`, a
  `publish --prepare` of what the repo lost. A dropped commit stays in the answers
  of its plan, so one that can still be pushed is named before it. The entries of
  `data.landed` are marked too, without `fix`.
- **`status ID`** returns the plan as `data`. It succeeds for a plan that is over
  or can no longer run; `data.state` and `data.validity` say so. How far each repo
  got is `execution` with its `steps`, as the daemon has recorded it: asking again
  gives the same answer, also after a restart.
- **stderr.** `--prepare` and `status` print a summary only when stderr is a
  terminal, because the JSON has the same facts. A repo that a run has claimed
  gets a line with its steps.
- `--plan` takes no other option of `publish`: what it does was decided by the
  plan. An id of the wrong shape is `InvalidInput` `plan_id`, before any
  connection.

Tests: `tests/publish_plan.rs`, and the plan's cases in `tests/confirm_gate.rs`.


### next-gc：`gc --purge-now` 与 `rm --discard --no-trash`

桌面应用的全局回收请求使用 `gc.guarded`。CLI 沿用原参数，不发送 `guarded`。桌面回收尚未返回时，新的回收写请求、发布、推送或链恢复会在执行前收到 `Busy`（`gc_running`）。只读预览不受影响。

- `gc --purge-now`：只用于普通全局 `gc`（与 `--store`、`--dry-run` 互斥，clap 在解析时拒绝；daemon 对 `store`、repo、`dry_run` 同时给出时回 `InvalidInput`，`reason = purge_now_scope`）。守卫只去掉 1 小时年龄下限；`sessions.root`、`workspaces.path`、`deps_attempts.staging`、`move_intents.staging` 与 git 链接（alternates、worktree 的 gitdir 与 commondir）点名的条目照旧留下。参数只在给出时才发送：旧 daemon 的 `deny_unknown_fields` 会拒绝它，不会悄悄退回成不带 `--purge-now` 的 gc。`gc` 现在只把够老的条目改名进 `store/trash-purge/`，立刻返回 `trash = { removed: 0, staged, young, refused, stuck, purge }`；删除由 daemon 的清理线程在后台做（store.md §5.11c），进度看 `daemon status` 的 `purge`。
- `rm --session S --discard --no-trash`：`--no-trash` 要求 `--discard`（clap `requires`），同样要 TTY（`require_tty_for("rm --discard --no-trash")`，非 TTY 回 `NotTty`，不连接 daemon）与 `--discard` 原有的确认。daemon 在 remove 成功之后，把这次 retire 的目录（`trash` 与 `orphans[].trash`）用 `trash_stage_entries` 改名进清理队列，不看年龄，引用检查照旧；某个条目仍被点名则留在 trash 并列在 `no_trash.refused`，gc 正在跑（`Busy`）则 `no_trash.error` 说明，条目留在 trash 由之后的 gc 处理，remove 本身已完成。

## Bundled skill

I use `git-strata skill status` to check global installations without a daemon.
The local command group shares `strata_daemon::skill` with the production
daemon. `show` works before environment setup. Other commands require an
absolute `HOME`. `install` creates only the requested missing directories
(default `~/.agents/skills/git-strata`) and only refreshes selected locations.
`update` refreshes all existing copies. Both preserve local changes in a
sibling backup before replacing the directory. `skill auto-update off`
persists independently of `config.toml`. I can still update explicitly.
If a later step fails, including the final state save, I can find completed
updates and backup paths in `error.detail.updated` and `error.detail.backups`.

After a bundle upgrade, a normal invocation can start a detached copy of
the same release CLI with private stdio. The worker checks the caller's
CDHash and verifies both signatures against the release certificate. It
rechecks the installed version, opt-out and last completed refresh under
the shared writer lock.
For publish, push, chain and daemon control even the initial home-directory
check runs in that child. The daemon can still be running the previous
release. Help, version, `doctor`, `skill`, `memory`
and the documented hooks (`daemon status`, `checkpoint --tool-call` and
`sync --check --hook`) never schedule this work. No daemon method, feature
negotiation or wire format changed.

## Doctor

`git-strata doctor` (`src/doctor/`) reads what a session depends on and
reports it as checks. The user-facing description and the list of reasons are
in `skills/git-strata/reference.md`, "`doctor` checks".

**It changes nothing.**

- I use [local memory probes](../../crates/git-strata/src/doctor/memory.rs)
  under the same clock. I check `memory/root` without listing vaults.
  I treat a missing memory tree as normal. I warn on unsafe permissions,
  unknown formats or a pending directory that is full or has remained
  nonempty and unchanged for 14 days. I use `daemon/capabilities` to check
  `memory.read.v1`. I pin the config before the status probe and check it
  again before reading memory. I skip a root blocked by a pending edit.
  I recheck the instance lock before requesting timing. If the daemon
  stopped after the first status reply, I continue the local checks offline.
- I check `repo:R/memory` only for the configured `--repo` or the tracked
  set of an active `--session`, narrowed by `--repo` if supplied. I verify
  the current edition locally even offline. I fail corrupt, over-limit or
  mismatched editions and warn about staging or retirement residue.
  I show no memory paths, private IDs, note text or counts. I never take
  the writer lock, prune or repair.
- The independent `skill/sync` probe uses the same read-only inspection as
  `skill status`, including without a usable config. It warns on `skill_drift`,
  `skill_state` or `skill_sync_failed`. The last check covers a recorded
  failure and a live `blocked_reason` from the XDG path, writer lock, state
  directory permissions or bundle check. The permission check creates no files.
  Missing or deliberately removed installations need no repair.
- It asks the daemon for `daemon_status` and no other method: `status`,
  `publish_plan`, `grep` and `files` queue work or build an index.
- It connects only while a process holds the daemon's instance lock
  (`strata_daemon::startup::instance_running`, `F_GETLK`, which does not take
  it). With the launchd `Sockets` entry launchd owns the socket and starts
  `git-stratad` for the first client, so a socket that accepts is no proof that
  a daemon runs, and a connect would start one.
- The store is opened read-only (`Store::open_read_only`). The database is not
  written. As for every command that reads the store, three files beside it are
  created when they are missing: `READERS` (empty), whose shared lock keeps a
  compaction away until doctor ends (store.md §5.14), the engine's log (empty)
  and its `-tshm` file, the memory in which readers note themselves.
  `Sessions` is never opened: a second one reports a move in flight as
  interrupted (§5.1).
- Main's position is the tracking ref the daemon's last fetch left
  (`refs/strata/remotes/origin/<branch>`). Evidence says when that was
  (`as_of`, `ok_at`); nothing is fetched to find out.

**Checks.** Each has `object`, `check`, `status`, `reason`, `evidence` and
`next`; `<object>/<check>` is its id. What was not looked at is `unchecked`
with `blocked_by` (the id of the check in the way) or `timeout_ms`, and never
`pass`. `healthy` is "every check passed", so one unchecked item is enough to
make it false, and so is a session that is behind only because nobody uses it
(`session_idle`). The envelope is `ok: true` whenever doctor ran; `ok: false` is
left for arguments it cannot use.

**Probes** (`probe.rs`). Each object is looked at on its own thread, at most
`status.parallel` at once, for at most a third of the budget and never beyond
its end. A thread out of time is left behind, because a wedged volume blocks a
read for good; it only reads, and ends with the process. A probe names the
checks it owes up front. One it did not report is `unchecked`/`timeout` when
the time ran out, else `fail`: `no_thread` when the system gave the probe none,
which another run may get, and `probe_panicked` or `not_reported` for a bug in
doctor. Each
list of the store (sessions, publishes, proposals) is a probe of its own, so a
slow one keeps no other back, and so is each open publish and proposal, as
judging one reads the store and may ask the daemon again. The files in the
config directory are read before any probe and without a limit.

**A daemon that is not ready.** One that starts, upgrades or waits for the
store's volume holds its lock and refuses with `starting`, `upgrading` or
`store_unavailable`. That refusal is the reason of `daemon/running`, and no
step restarts the daemon then: a restart would cut off a migration and does
not mount a volume.

**`store/integrity`** (`quick_check`) holds one read snapshot while it runs,
and a migration gives up when a reader stays. So it runs only when the store
has this CLI's schema and the daemon either answered or does not run; else it
is blocked by `store/open` or `daemon/running`.

**Work under way.** A `running` publish, a `creating` session or a `preparing`
move in the store is either happening or was interrupted. It may have begun
after the daemon was asked, so one answer that does not list it (`activity`,
`inflight`) proves nothing. Doctor then asks again and reads the row again: it
is interrupted when the second answer does not list it either and the row is
still open. When the daemon does not answer that time, the check is blocked
and `daemon/running` says so, whatever another probe was answered since. A
`merge` begins the moves of all its repos before it swaps the first, and
`activity` has a move only for the repo it works on. So for a move of the
parent the request in `inflight` counts as well.

The step for an interrupted move, creation or removal is starting the daemon
(again), whose startup settles it (`Sessions::recover`). A move that had not
swapped the trees is cleared, and one that had goes to `resolve`; until then
no other move of the workspace begins, so its `trees` check blocks `deps` and
`sync`. A session is marked `unknown`, and a person discards it. For a publish
see below. No startup settles these two: a restore that stopped, which is run
again first, and only if it refuses does a person clear its directory; and
what a failed `add` left, which goes with the session (`add` refuses the repo
while its place is taken).

**Records that change meanwhile.** The daemon goes on working while doctor
reads. A workspace probe that found something reads its session once more. If
the session was moved since, the probe takes its checks back and looks at the
new record, and what it has no time left for is unchecked. If the session is
gone or being removed, it only takes them back.

**A publish nobody works on** is still `running` in the store
(`publish_interrupted`) or already `unknown` (`publish_unknown`). A running one
holds up its own sessions only: `publish`, `rm` and `resolve` refuse them,
`sync` waits, and the daemon puts off their moves. An unknown one keeps its
repo from taking any other until it is settled (publish.md §6). Any publish to
the repo fetches and settles first, so only what that leaves open is a finding.
A running one is never settled: the daemon's next start makes it unknown.
`strata_publish::place_of` reads where the commit is from the same refs and
records as the settlement does, and the step depends on that:

- Only on the chain of `publish.branch`: whatever settles the chain settles the
  publish, so it gets the step of the repo's `chain` check. A push that has to
  replay the chain sends a copy, which counts. A running one is pushed first and
  the daemon restarted after that.
- Only on the chain of another branch, as `publish.branch` has changed since
  (`evidence.branch`): no push sends that chain, and no command is given. The
  human sets `publish.branch` back and pushes, or merges the commit into the
  branch it names now: the settlement takes the commit on any branch of origin.
- On neither, but the checkout's history is shallow or the failed publish could
  not remove its staging directory (`evidence.staging`): the settlement leaves
  such a row open, and the note says what is in the way.
- On neither, and the records of an unknown one name another branch than
  `publish.branch` does now (`evidence.branch`): a warning. The settlement has
  to read that branch and leaves the row open where origin lost it. Doctor
  cannot tell, as it only knows what was last fetched.
- On origin (`landed`), or on neither, which includes a publish that had no
  commit yet (`not_landed`): no finding for an unknown one, and the daemon's
  restart for a running one.

`daemon/warnings` leaves the daemon's `UnknownPublish` to these checks.

While the checkout cannot be read nobody can tell, so the check is blocked by
`repo:R/checkout`. No command is offered for a repo that left the config either,
as every one refuses it. The human may have removed the repo on purpose.

**Not findings.** A fetch still recorded as `fetching`, or a round skipped for
other work, did not fail, and a repo that no session has was never fetched. A
pending proposal of a repo with `deps = "apply"` is the daemon's to install;
only `deps = "confirm"`, in the config or in the pins, makes it wait for a
human. The daemon looks for such a proposal every minute, and one that three
rounds left alone is a finding after all (`install_stalled`): an install that
is refused before it begins is recorded nowhere. It is none while a publish, a
push or an approval has the repo, as the install waits for these. A
`deps_install` activity with a null `proposal` belongs to another request.
It does not count as work on the pending proposal. Once the set is installed,
whoever did it, the daemon goes on from there (`ready`), also
after its own install failed. Nothing waits for a proposal of a repo that left
the config. A repo with `follow_main = false` is not behind. Nor is a fork,
which keeps the base it was made on, or its parent for as long as the fork can
be merged into it (`held_by_forks`, also when the daemon had begun to move the
parent): `sync` refuses the one and would leave the fork of the other behind.
The old tree of a finished move is normal while a process is in it and is stale
after two of the daemon's hourly sweeps, unless the store has marked it as
holding something the workspace has not.

**A move the daemon put off** (`rebase_pending`) is a finding once it could
happen: not while its publish has no commit yet (`waiting_for_publish`), nor
while the new dependencies are missing (`waiting_for_install`), which have
checks of their own. `sync` makes the move at once where it gets to that
commit. It goes to main's tip, which with `pin_unpushed` is the top of the
publish chain, pushed or not. Where `sync` does not get there and the repo
pushes its publishes, the daemon waits for origin to have the commit, and the
step is the human's push (`waiting_for_push`). `sync` also refuses a workspace
whose own commit is not on main (`base_diverged`). After a push that replayed
that commit, the daemon moves the session to the copy, once nobody works in it,
and the step is `status`. It cannot if the reason is a conflict or other
dependencies. Then the step is the human's `sync --accept-diverged`, which drops
nothing, provided that `sync` gets to the copy.

**A session that nobody uses** stays behind main until it is used again (daemon.md,
"Sessions that nobody uses"). That is a `warn` with the reason `session_idle` and the
number of `commits`: the checkout is behind, whatever the cause. Its step is `sync`, for
the agent that has the session, and the note says that it can wait. There can be many of
these findings, so the short list has them after all others.

**A base that is not on main** (`base_diverged`) comes from a chain that main
went past. The chain comes first, and that is the human's. A push that replays
it moves its sessions too. `chain` moves none, whatever the choice; the session
then needs `sync --accept-diverged`, which its agent may run only when the human
says so.

**Forks before moves.** No fork can be merged into a session that has left the
base they share. Where a step ends in such a move (`base_diverged`,
`waiting_for_push`, `sync_pending`, `sync_stuck`, or the approval of a proposal),
its note names the sessions that it moves although forks can still be merged into
them, and has the wanted ones merged first.

**Steps** (`step.rs`). `next.by` has three values. Any agent may run
`agent` steps to inspect state, apply a human's config or refresh existing
skill copies. `session_agent` steps
(`sync`, `sync --resolved`, `deps propose --switch`) change a session, so only
the agent that works in it may (skill, hard rule 2). Everything that asks for
a terminal, touches the daemon or needs the checkout's credentials is
`human`. Every step is one enum value. One test puts every command through the
real argument parser; another has the list of commands an agent may get, and
whatever is not on it has to be the human's. `tests/doctor.rs` (the contract
and the daemon), `tests/doctor_work.rs` (sessions and workspaces) and
`tests/doctor_publish.rs` (publishes, proposals and the chain) run the steps
that act on a session or a repo. One that changes something ends its finding,
or stops with `NotTty` where it asks a human; `status` and `git fetch
--dry-run` only show something. What `resolve` sends after the confirmation is
sent by the test, to see that the daemon takes doctor's choice. `daemon start`,
`daemon stop`, `daemon status` and `gc` are compared as text only: a test must
not reach a real daemon.

**Redaction** (`report.rs`). Evidence is structured fields, never a file's
content. Of an error only its first line is kept. In every string the home
directory becomes `~` where a path starts with it, also by its name on the
data volume (`/System/Volumes/Data/…`). A URL keeps its scheme and host, and
an ssh remote its host: `user@host:path`, or `host:path` where the path has a
`/`. Both go up to the next space, and 300 characters are the limit. In
`next.run` only the home directory is replaced,
so that the command still runs. A probe that panics prints nothing, because
the text of a panic may quote what was read: `probe_panicked` has the place in
the source as its evidence.

**Scope.** `--session` leaves out other sessions and repos, `--repo` other
repos and the sessions that have not got it (so also what a failed `add` of it
left in one of those). Either also leaves out `store/integrity`
(`quick_check`) and `store/leftovers`, which read the whole store. With
`--session` and a store or session that cannot be read, no repo is looked at:
nobody can say which it has. "Pending plans" are dependency proposals, planned
publishes a session waits for, and open publishes; the answer of `publish_plan`
is computed on request and never stored. A strict plan is stored but not listed:
`publish status` shows it, and its publishes are open publishes like any other.

**Timing** is `daemon_status {stages: true}` (daemon.md, "Stage timing"), sent
only to a daemon that lists `daemon_status.stages`. A scoped run lists the
operations that name its session or repo; an operation that names none (a `new`
of two repos, a background pass) is only in an unscoped run. The counts and
totals are the daemon's, since it started, and are not scoped; so the default
form leaves them out and says `truncated` instead.

## Flows

`flow run NAME`, `flow status`, `flow resume RUN_ID` and `flow cancel RUN_ID`
drive the `strata-flow` runner (design.md §5.3, §4). The engine owns the state
machine, `run.json` and the step children; the CLI supplies the documents, the
run directory, the daemon's named locks, `webhook_emit`, repo paths and the
SIGINT/SIGTERM flag. There is no `--yes` or `--force`, and nothing here opens a
terminal: steps get stdin `/dev/null`, so a gated command (`publish`, `push`,
`deps approve`, …) answers `NotTty` and the run waits for a human.

- **Loading.** Layer 1 is `<config dir>/flows/NAME.json`, layer 2 the main
  checkout's `.git-strata/flows/NAME.json` for the flow's repo (`--repo`
  overrides it; the repo's configured publish branch is the default branch
  for `branches.<glob>`, `--branch` overrides it). At least one layer must
  exist. Then `repos` / `branches` overrides, `--var K=V`, `--skip STEP`, and
  the static checks. A layer file is a regular file of at most 256 KiB holding
  a JSON object. Failures are `InvalidInput` / `flow_invalid` with
  `{rule, step, field, message}`; neither a value nor a parser message is
  echoed. A `review_loop` step needs `--session`, and so does a
  session-scoped `gate: "deps"` step (`flow_needs_session`); a gate's
  `repos` must be configured repos (see [flow.md](flow.md)).
- **Review loops and deps gates.** The runner in `strata-flow` runs them
  ([flow.md](flow.md)). For a gate the CLI supplies the proposals: the
  read-only `deps_list` per repo, or `strata_deps::open_proposals` on the
  read-only store when the daemon is down, plus the session's
  `Superseded` proposals from the read-only store's history (`deps_list`
  lists open ones only); a replacement is followed through
  `strata_deps::get_proposal` on the read-only store. Only the
  `id`, `repo`, `origin` and `state` of a listed proposal are read.
- **`--dry-run`** stops after the checks: `data` has `layers`
  (`{layer, path, found}`), the merged flow (`resolved`), and per step
  `skipped` / `skip_reason` (`skip`, `var_preset`) and a `preview` with every
  reference whose value is already known rendered; captures and other
  per-run values stay as written. Nothing is created, and the daemon is not
  contacted.
- **Strict publishing.** [Strict flows](flow.md#strict-publish-flows) require
  `publish.strict_plan` before creating the run or taking a checkpoint.
  `CliHost` shares the ordinary plan preparation, read and delivery code.
  The local export uses both tree IDs and the full diff from the stored plan.
  I send rendered `strict_publish.message` and per-repo
  `strict_publish.message_for` values through the existing `publish_prepare`
  fields. For any repo without a message I look up its newest manual
  subject through the before-publish checkpoint in the read-only store.
  I keep the same text on a transport retry and let the plan supply it
  on resume.
  Reviewers must pass `--evidence {{ review.evidence }}` with `--status`
  or give a complete [v2 draft](handoff.md#versioned-reviews).
  The publish gate runs in the host. For a guarded push the human command
  is `git-strata flow resume RUN_ID` in a terminal. It checks the same
  evidence before the normal TTY and daemon confirmation. Neither initial
  `--skip` (F17) nor resume `--skip` (`flow_resume_step`) is allowed on
  the required tests, review or publication.
- **Automatic memory.** I pass the current `RunId` from `CliHost::prepare_plan`
  through [plan capture](../../crates/git-strata/src/publish_plan.rs).
  After checkpointing I recheck `publish.strict_plan` and use that same
  negotiated call to decide whether to attach `memory_run`. I omit the
  field without `memory.strict.v1` or room in the frame. I use the
  [parser-only fallback](../upgrade-wire.md#strict-flow-observation)
  without repeating checkpoints. I send no hint for a standalone
  `publish --prepare`, including with `--validate-group`. I add no
  command, flag, prompt, progress line or result field for observation.
- **Feature checks.** A flow that declares any lock needs `flow.lock`; a run
  that waits in the lock queue needs `flow.queue`, also when it is resumed; a
  config with any `[webhooks.*]` needs `webhook.emit`. Without them:
  `Unsupported` / `daemon_too_old`, before the run directory exists. A lock
  cannot be done without, so it is never dropped.
- **Run directory.** The store must exist (it is never bootstrapped). The run
  is a handoff run (`handoff init`'s allocation, with `flow` set and the
  flow's `handoff.keep_days`), and the validated flow is frozen in
  `flow/resolved.json` (`0600`). Resume reads that copy and never reloads
  config.
- **Locks.** `acquire` sends `{name, run_id, flow, step, pid}`; the daemon's
  `ttl_s` sets the heartbeat, which renews every active lease each
  `ttl_s / 3` on its own thread. `flow_lock_lost` marks the lease lost (the
  runner finishes the step, then parks with `lock_lost`); any other renewal
  failure (`daemon_down`, `draining`, `upgrading`) is retried every 10 s
  without touching the step. A stop that is not final suspends the flow lock
  for `lock_hold_secs` (`0` releases it); a final state, including
  `resume --abort`, releases it.
- **Queue.** `--queue` waits for the flow's `lock` instead of parking with
  `lock_unavailable`. `--settle-secs N` (0-600, else `InvalidInput` /
  `flow_lock_settle_secs`) also waits until the lock has been free for N
  seconds, and implies `--queue` without `--wait-pid`. A flow without `lock`:
  `InvalidInput` / `flow_queue_needs_lock`. Order, daemon restarts and
  expired leases are described in [flow.md](flow.md).
- **`--wait-pid PID`** starts step 1 only after that process has exited;
  `--settle-secs N` is then the delay after the exit. The process is
  identified when `flow run` starts. PID 0 and numbers past `i32::MAX`:
  `InvalidInput` / `flow_wait_pid`.
- **`--detach`** runs the flow in a background process of its own
  (`flow _run`, `src/flow/detach.rs`) and returns once that process has taken
  over the run: `data` is `{run_id, flow, state: "queued", detached: true,
  pid, handoff_dir, log}`, `log` being the runner's `runner.log`. If the
  process ended first, the envelope has its error, or `Unknown` /
  `flow_detach_failed` (`exit`, `signal`) if it reported none, and `pid` is
  null. If it has done neither after 20 s: `Unknown` / `flow_detach_pending`
  (`retry_safe: false`), with `pid`. `data` is the same in all these cases,
  and the run can be resumed or canceled.
- **Webhooks.** Each transition goes through `webhook_emit` with the event ID
  `<run_id>.<seq>`, `run_id`, `flow`, `session`, `ticket`, `step`, `status`,
  `reason`, `action_required`, a verdict projected as for `webhook emit
  --verdict-file`, and `handoff_manifest`. The flow's `webhooks` only narrow
  the configured hooks (`false` drops a hook, `{events}` keeps it for those
  events); the daemon still applies each hook's own subscription. A
  transition that ends a review loop on `blocked` or exhausted rounds also
  sends `review.blocked`, with the same event ID, to exactly the hooks that
  subscribe to it (after the flow's narrowing) and get no `flow.*` event of
  that transition. A failed send leaves the event `pending` in `run.json`
  for the next runner.
  On `flow.parked` and `flow.failed` I send the transition's optional
  `diagnostics` with [capability negotiation](../upgrade-wire.md#flow-webhook-diagnostics).
  I mask credentials in the run reason, summary and verdict summary before
  the RPC, including when the peer only accepts the original fields.
  I omit `diagnostics` from a companion `review.blocked` event and keep
  its verdict summary masked.
- **Outcomes.** stdout is one envelope when the runner stops; progress
  (event and step names only) goes to stderr. `data` is always
  `{run_id, state, handoff_dir, step, events}`, `events` being the events
  this invocation recorded. A strict run with a candidate adds `plan_id`.
  `flow status` includes `evidence` and `step.review_round` on strict run
  entries and `plan_id` on their verified steps. `completed` is ok. `waiting_human` is `NotTty` /
  `flow_waiting_human` with `{run_id, gate, command, commands, resume, cause,
  step}` (`cause` `deps_pending`: gate `deps_approve`, one `git-strata deps
  approve ID` per pending proposal in `commands`; `review_blocked`: no
  command, read the round's `findings.md`). `parked` is `Busy` /
  `flow_parked` with `{run_id, cause, step, fix, retry_safe: false}` (`cause`
  includes `review_rounds_exhausted`). `failed` is `flow_step_failed` with
  the step's own code from its envelope (`detail.step_error`) or
  `CheckFailed`, plus `{step, exit, log, step_reason}` (`step_reason` is the
  step record's reason, such as `verdict_missing`, `deps_unavailable` or
  `review_rounds_exhausted`); other causes are `flow_failed` with `detail.cause`
  (`corrupt_state` → `Corrupt`, `engine_error` → `Unknown`, `aborted` and the
  rest → `CheckFailed`). `canceled` is `Busy` / `flow_canceled`
  (`retry_safe: false`). SIGINT or SIGTERM parks the run (`interrupted`) and
  the command exits 130 or 143 after printing the envelope.
  For a strict publish check that parks or fails the run, I retain the
  flow's `reason` and add `command`, `exit_code` and `output_tail` to
  `error.detail`. I also report the failed step's `step_error` and
  `step_reason` on a park. I can read the check diagnostics later in
  `flow status` at `runs[].steps[].error.detail`.
  After `flow resume RUN_ID --abort` I see `cause: "aborted"` with null
  `exit`, `step_reason` and `step_error`. I use `flow status` to inspect
  the check that parked the run.
  For `candidate_changed` I report the failed command's step and plan
  in `error.detail`. I keep `data.step` and `data.plan_id` for resuming.
  I check `changed_paths`, `changed_path_count`, `exit_code` or `signal`
  before I redirect generated files to `$STRATA_FLOW_OUTPUT_DIR`.
  I can inspect the latest stop at `runs[].diagnostics` in `flow status`.
- **`flow resume RUN_ID [--rerun STEP | --skip STEP | --abort]`**, and
  `flow run NAME --resume RUN_ID [--skip STEP]` (NAME must match:
  `InvalidInput` / `flow_mismatch`). Refusals leave the run as it is and
  carry `data: {}`: a finished run (`InvalidInput` / `flow_finished`), a live
  runner (`Busy` / `flow_running`), a stale step whose process group is alive
  (`Busy` / `flow_step_still_running`), and a step with an unknown outcome
  resumed without a choice (`InvalidInput` / `flow_resume_choice`), and a
  choice naming another or an already finished step (`InvalidInput` /
  `flow_resume_step`). A `queued` run whose runner is gone counts as
  stopped. A run started with `--queue` that no longer holds the lock queues
  again, behind the runs that already wait. The built-in `branch` on resume is
  the flow repo's configured publish branch.
- **`flow cancel RUN_ID`** ends a run for good, whether a runner drives it or
  not, and releases its locks. `data` is `{run_id, flow, state: "canceled",
  dequeued, signaled_pid, handoff_dir}`: whether the run was in the lock
  queue, and the runner that got SIGTERM or null. Canceling it again succeeds
  with the same `data`. A `completed` or `failed` run: `InvalidInput` /
  `flow_finished`. A step that outlived its runner: `Busy` /
  `flow_step_still_running` (`step`, `pgid`). Only the daemon can release a
  suspended lock, so a run that holds one is refused with the daemon's error
  (`daemon_down`, …) when it cannot be reached. These refusals change
  nothing. With a live runner the command waits up to 20 s for it, and then
  answers `flow_step_still_running`, or `Busy` / `flow_cancel_pending`
  (`pid`, `retry_safe: true`); the runner goes on with the cancel.
- **`flow status [RUN_ID | --session S | --all]`** reads
  `<root>/handoff/*/flow/run.json` and needs no daemon. Without RUN_ID it
  lists the session's runs (cwd's session by default, every run when there
  is none), newest first: `{run_id, flow, state, stale, session, ticket,
  created, updated, handoff_dir, step, reason, wait, prewait, last_event,
  pending_events, steps, locks}`. `stale` is a `running` or `queued` run whose
  `flow/run.lock` no runner holds. Variable values are never shown. An
  unreadable `run.json` is listed with `error: {code, reason}` (with RUN_ID
  it is the error). `data.locks` is the daemon's lock table without lease
  IDs, and `data.queues` the runs that wait for each lock; a waiting run in
  `data.runs` also has `queue: {lock, position, queue_len, promoted,
  can_claim, ready_at, holder}`. When the table cannot be read both are null
  and `data.locks_error` names the reason.

### Session history

`git-strata history list | show | diff | export` reads what a session's checkpoints
recorded. The code is `src/history.rs`, tested by `tests/history.rs`.

**Which session.** A `--session` value with the form of a session id is taken as it is,
whatever became of the session: this is the only way to a closed or an archived one.
Any other value is a ticket and is looked for among live sessions, as in every other
command, and without `--session` the cwd's session is used. When a ticket finds
nothing, the message adds that a closed session is found by its exact id only.

**Where it is read.** list, show and diff ask the daemon. When none is listening, the CLI
opens the store read only and calls the same functions of `strata_daemon::history`, so
the reply is the same. A daemon without `session.history` is refused with `Unsupported`
(`daemon_too_old`) before the request is sent. Any other error is returned as it is.

**`export` never asks the daemon.** The CLI reads the store and creates the files itself:
they appear only where the caller may write, which holds for an agent in a sandbox and
for the folder permissions macOS grants to a terminal. It refuses a target that is, or
is inside, the store's root, the configuration directory or any configured main checkout
(`target_protected`), and a target that exists in any form (`target_exists`). The
checks and the one-step rename are overlay.md "Recorded versions". It handles no
signals: Ctrl-C ends it at once, no target appears, and the unfinished copy stays in
its `.strata-export-*` directory, as the help says.

`--path` is always a path from the repo's root and is not resolved against the cwd: a
closed session has no workspace to be in. A trailing `/` is allowed.

None of the four changes a session, a workspace or a checkpoint. `restore` is still the
only command that puts recorded content back into a workspace, and only into a live one.

## Snapshots

`git-strata snapshot create|show|list|drop` (`src/snapshot.rs`) calls the
daemon's `snapshot_*` methods and returns the reply as `data` unchanged
(daemon.md "Snapshots"). None of them needs a TTY or a confirmation, and none
works without a daemon.

- **Older daemons.** Every subcommand checks for the feature `snapshot` first.
  Without it the answer is `Unsupported` `daemon_too_old` with
  `detail.feature`, and nothing else was sent. That question and the request are
  one call (`Ctx::begin_gated`, like `mark`), so `--wait` and the retry budget
  cover both.
- **Checked locally.** `--keep-days`, `--note` and the shape of a snapshot id
  are refused before the daemon is asked. `--keep-days N` is sent as `ttl_s`.
- **Selecting.** `create` resolves an id, a ticket or the cwd like other
  commands. `list --session` takes a valid session id as it is, because a
  snapshot can outlive its session; only a ticket needs a live one.
- **stderr.** `create` and `show` print one `warning:` line per entry of
  `data.warnings`. `drop` names refs it could not delete yet, refs that something
  else moved, and commits that no ref contains any more. The JSON has the same
  facts.
- `create` can take as long as reading every workspace of the session twice, or
  three times with `--strict`, and waits in the session queue. Like other writes
  it has no deadline.

Tests: `tests/snapshot.rs`.

## Forks

`git-strata fork --snapshot ID --ticket T [--no-seed-caches]` (`src/fork.rs`)
calls the daemon's `fork` and returns the reply as `data` unchanged (daemon.md
"Forks"). It needs no TTY and no confirmation, and does not work without a daemon.

- **Older daemons.** The feature `session.fork` is checked on the same call, like
  `snapshot`. Without it the answer is `Unsupported` `daemon_too_old`, and nothing
  else was sent.
- **Retries.** `Busy` `fork_queue` is sent again until `--timeout` is spent, as
  `new` does for `lock_wait` (§5). Only a refusal that the daemon marks
  `retry_safe` is repeated, so no second fork is made.
- **stderr.** One `warning:` line per entry of `data.warnings`.

Tests: `tests/fork.rs`.

## Comparing forks

`git-strata compare --parent S [--no-checks]` (`src/compare.rs`) calls the daemon's
`compare` and returns the reply as `data` unchanged (daemon.md "Comparing forks"). It
needs no TTY and no confirmation, and does not work without a daemon.

- **Older daemons.** The feature `session.compare` is checked on the same call, like
  `fork`.
- **Time.** It takes as long as the checks of every fork, one after the other, and has no
  deadline. `Busy` `compare_running` is sent again until `--timeout` is spent.
- **stderr.** A line at the start that the checks run, one line per fork with its totals
  and how its checks came out, and a `warning:` line per entry of `differs` and
  `not_compared`. The checks of a repo have `passed`, `failed` or `timed out`, or were
  `skipped`. They `still fail` when every command that fails failed in the start too, which
  is not the fork's doing.

Tests: `tests/compare.rs`.

## Merging a fork

`git-strata merge --from S --into S [--dry-run]` (`src/merge.rs`) calls the daemon's
`merge` and returns the reply as `data` unchanged (daemon.md "Merging a fork"). It needs
no TTY and no confirmation: it writes to a session, never to a branch, and the parent as
it was before is kept as a snapshot. It does not work without a daemon.

- **Older daemons.** The feature `session.merge` is checked on the same call.
- **Cwd.** The cwd and the pid chain of the caller go along, with `--allow-cwd` and
  `--allow-cwd-holders` as for `sync`.
- **Retries.** None after a refusal, as for `sync`: the caller decides.
- **stderr.** One line per repo with the number of files, one per conflict, and one
  `warning:` line per entry of `data.warnings`; the same when the merge ends in
  `merge_conflicts`.

Tests: `tests/merge.rs`.

## Project memory discovery

I use [memory.rs](../../crates/git-strata/src/memory.rs) for `memory path`,
`status`, `query` and `lint`. I check the daemon's instance lock before the probe
and before sending [`memory_resolve`](daemon.md#project-memory-discovery).
I require `memory.read.v1` on that probe and use the same negotiated read
call. I give the complete read a ten-second deadline. A shorter positive `--timeout`
or `GIT_STRATA_TIMEOUT` shortens it. Zero keeps the ten-second cap.

I compare the config bytes with the daemon's applied hash before I parse
them or open the read-only store. I resolve the actual cwd and an optional
session selector together with [the shared selector](../../crates/strata-daemon/src/memory/scope.rs).
I send an exact session ID, an absolute cwd guard only for a workspace and
an optional single repo name. I reject a stale workspace, conflicting
session or untracked sibling. I never look for a different session.

I check the returned generation and source hash against the probe, recheck
the file and match the ordered rows to the active session's tracked repos.
I accept a ready path only under the expected root with the exact v1 layout,
a lowercase 64-hex repo key and the returned revision. I omit paths from
`status` and expose no note text, proposal IDs or private diagnostics.
I keep `empty` and `unavailable` rows alongside ready repos. A scope or
catalog change discards the whole answer. I report a missing capability or
a post-probe `UnknownMethod` as `Unsupported` / `daemon_too_old` with
`detail.feature` set to `memory.read.v1`.

For `query` and `lint` I verify each ready edition again with the
[daemon library's local reader](../../crates/strata-daemon/src/memory/vault.rs).
I derive the key from the configured checkout and use the reported path
only for comparison. I use the same descriptor checks, byte limits,
canonical renderer, index and retention validation as the daemon. I check
the resolution a second time under the original deadline before returning
any rows. I discard results after a change in tracked membership, workspace
generation, binding, applied config or edition. I reject an encoded envelope
over 16 MiB with `TooLarge` / `memory_read_limit`.

I search only the generated title and body. I split the query on Unicode
whitespace and match all terms as literal substrings ignoring case. I
rank by descending completion instant, ascending repo name and ascending
entry ID before I group the limited hits by repo. I return relative note
paths and fixed excerpts up to 512 UTF-8 bytes. I send no search text to
the daemon. I use non-sensitive terms because process arguments can be visible.

I report lint findings by reason in `counts`. I stop at the first failure
in each repo. An empty or valid repo has `passed:true` and `counts:{}`.
I keep empty hit lists on successful searches. On an unavailable repo I
return `CheckFailed` with `memory_query_incomplete` or `memory_lint`, safe
partial rows and the fixed reason on that repo.

## Push results and checkout commits

I map only the [equal-chain reply](../upgrade-wire.md#equal-push) to a
successful no-op. I keep the confirmation gate and never infer delivery
from the checkout. With a guarded push I compare the chain with the
daemon's tracking ref. Without confirmation I fetch before comparing.

I report `CheckoutCommits` in `data.warnings` when the checked-out local
branch contains commits outside the publish chain. I include `branch`,
`count`, up to five newest full `shas` and a message. I use the commit
reported by the push, including after a replay. For a missing or behind
chain I compare with origin to avoid warning about commits already there.
I give the optional Git commands after push a shared ten-second budget
including repository discovery and ref reads. I skip an unavailable
comparison. I never push, replay or move checkout
commits as a result of this check. In `doctor` I report an independent
`checkout_commits` warning with reason `outside_publish_chain`. I report the
chain first, then count at most 1,001 checkout commits in doctor. At that
limit I set `evidence.count_is_lower_bound` to `true`. I leave a diverged
or rewound chain to its existing finding.
