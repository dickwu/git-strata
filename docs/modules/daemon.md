# daemon

**Crate**：`crates/strata-daemon`（lib + bin `git-stratad`）· **设计来源**：design.md §5、§6.2、§8、§9、§12 · **矩阵**：test-matrix 里目标模块为 `daemon` 的行，以及 `—` 行里把替代物写成 daemon / launchd / 本机 unix socket 的行，逐条见 §7 · **邻居版本**：session.md @a324f9c，deps.md @dafdefc，gitio.md @1cd5ac5，confirm.md @229f4e3，overlay.md 与 store.md @08ffa53；publish.md @df9f069；search.md 草案 @aa0414c（只借方法名）

> 本文按 module-rulings.md 写：「T13 daemon」，以及标了 T13 或 Everyone 且约束本模块的增补。后写的、标了 amended 的那条胜。一台机器一个 daemon。方法表是 cli 子命令的对照，名字与下面这张表一致，不改名。控制器在初稿的 16 个之外加了 `resolve_move`、`chain_resolve` 与 `config_relax`。本文不再加别的方法。`Busy` 只用于第一次可见的写之前的等锁（缺省 30 秒）。写之后的等待不受这 30 秒截断。重启报出 `Unknown` 的发布，不重放。不加 `Code`：`Failed` 与 `UnknownMethod` 是 RPC 层的回答。`Code` 停在 40 个（dev-ports 加了 `PortInUse`，cli.md D37；daemon 的 `ports_*` 不返回它，它只由 cli 的端口检查发出）。

## 1. 职责与边界

daemon 是本机唯一的写入口。cli 和钩子经 unix socket 叫它。设计来源是 design.md §5（一台机器一个 launchd agent，daemon 不在时 CLI 只读）、§6.2（checkpoint、每小时全量对账）、§8（按 repo 一把写锁，同会话 checkpoint 串行）、§9 不变量 2、3、6、7。

- **做**：持有每 repo 一把写锁和每会话一条队列；整个生命周期只 `Sessions::open` 一次；跑检查点、发布、推送、gc；在图形会话里经 confirm 弹框；重启后报出不确定的发布；fetch 之后前移锚点、在 `main_tip` 动了之后观察主干；把隔离与 attach 越界告警给人。
- **不做**：不自己签发凭据（confirm 签发，daemon 核对 action）。不查 TTY（`require_tty` 是 cli 的）。不在监听回调里 `flush` 或丢弃任何一个 `Watcher`，也不在回调线程里调 `hint`（裁定写 `Tracker::hint`；overlay @08ffa53 的名字是 `Inbox::hint`）。不持有 `Tracker` 的同时去等队列或 repo 锁。不重放、不删除 `Unknown` 的发布。不自动改主 checkout。不在影子仓库上跑 `git gc`、`git worktree prune`，也不在那里 `git commit`（会触发 auto-maintenance）。不把 `Action::ConfigRelax` 定义进本文（Task 15 才加进 types.md）。

cli 只在连不上 socket 时自己打开 `Sessions`（只读）。daemon 在跑时，cli 不打开第二套 `Sessions`：两套进程内记录会把正在跑的移动报成 `MoveAwaitingRecover`（session.md §2）。

## 2. 依赖

依赖方向是 types.md §8：`strata-daemon` 依赖第 0–4 层，外加 `strata-confirm`。cli 依赖本 crate 的 lib，不依赖 `strata-confirm`。本 crate 是 lib + bin；RPC 的方法与参数类型在 lib 里（Addendum 1 的 T13 条）。

| 模块 | daemon 调用的 | 不调用的 |
| --- | --- | --- |
| store @08ffa53 | `Store::open(root, checkouts)`、`open_read_only`（cli 在 daemon 不在时）、`is_poisoned`、`close`、`quick_check`、`open_publishes`、`gc_repo`、`last_gc_report` | 不写 SQL，不把钉住的三个 flag 放进 store |
| session @a324f9c | `Sessions::open` 一次；`new`、`remove`、`ensure_base`、`ensure_base_for`、`move_workspace`、`resolve_failed_move`、`status`、`recover`、`leftovers`、`select`、`resolve` | 调 `new`、`remove`、`ensure_base`、`ensure_base_for`、`resolve_failed_move` 时不持有 repo 写锁（它们自己取，锁不可重入） |
| deps @dafdefc | `ensure`、`build`、`ensure_target`、`observe_main`、`publish_chain`、`main_tip`、`propose`、`plan_rollout`、`record_rollout`、`open_proposals`、`get_proposal`、`open_files`；实现 `RepoWriteLock`，给出 `InstallEnv` | 不在持有队列或 repo 锁时等建造锁 |
| gitio @1cd5ac5 | 每个 repo 一个 `Git::open`（主 checkout）；`fetch`、`read_ref`、`update_ref`、`merge_base`、`is_ancestor`、`push`、`shadow_drift`、`shadow_at` | 不调用 `Git::command`（crate 私有）。不修影子仓库 |
| overlay @08ffa53 | `checkpoint`、`restore`、`compute`；`Tracker::new`、`watch`、`reset`、`flush`、`hint` 经 `Inbox`、`require_full`；`DEFAULT_DIRTY_CAPACITY` | 不在回调里 `flush` |
| publish @df9f069 | `publish`（入口）、`push`、`assign`、`diff_between`、`chain_ref`、`anchor_ref`；实现 `PublishLocks` | 不自己拼 `stage` / `check` / `commit`，不自己选合并基 B。`chain_rewound` 与 `chain_diverged` 由 `publish::publish` 在 commit 与 push 之前拒绝 |
| search @aa0414c | `attach`、`detach`、`refresh`、`grep`、`files` | 不加 tgrep 的 CLI 旗标 |
| confirm @229f4e3 | 进程里唯一一个 `Confirmer::new`；`require`、`validate`、`probe` | 不序列化 `ConfirmToken`。`TEST_SEAMS == true` 时拒绝启动 |
| types / config | `Config::parse`、`validate`、`RepoConfig::seed_files`、`needs_human_confirm`；`Action`、`Code`、`StrataError`、`ReleaseGroup`、`CheckpointReason`、`PushOutcome` | 不重定义这些类型 |

本文件点名 daemon 必须照做的几条。每条后面是裁定的标题，后写的胜。

1. 整个生命周期只 `Sessions::open` 一次。cli 只在 daemon 没在跑时自己打开（session §2「对 daemon」第 1 条）。
2. 要队列又要 repo 锁：先按 `SessionId` 升序占队列，再拿锁。持锁时不等队列（「Lock order: session queue before repo lock」）。
3. `ensure` / `build` / `ensure_target` / `ensure_base` / `ensure_base_for` 在占队列之前做完，或者先放开队列和 repo 锁再做。顺序是建造锁 → 会话队列 → repo 写锁。没有任何路径在持有队列位置或 repo 锁时等建造锁（「Lock order, extended」）。
4. fetch、push、链与锚点事务都在 repo 写锁里（「Every update of a ref main_tip reads runs under the repo lock」）。任何 fetch 之后用 `publish_chain` 判定要不要前移锚点（「The anchor follows origin along the chain — amended」）。让 `main_tip` 动了的 fetch 之后还调 `observe_main`。
5. `observe_main` 失败是警告 `ObserveFailed`（session 的 `NewWarning`，`kind` 为变体名），不是失败的 `new` 或 `publish`。daemon 再观察一次（「observe_main is best-effort for its callers」）。
6. `index-read-back-refused` 或 `staging-changed`（连字符，以 gitio 9985e4c 的拼写为准，「Attach alert reasons, spelling — final」）时告警，请人看主 checkout 的 `git status` 与 `git diff --cached`。不自动改主 checkout（「An attach that may have written outside its staging is raised to the human」）。
7. `<shadow>/worktrees` 或 `worktrees/<n>` 不是目录时，session 把它挪进 `<shadow>/strata-quarantine/`。daemon 告警。挪失败则结果是 `Unknown`，仍然告警。不在这种影子仓库上跑 `git gc`、`git worktree prune` 或会触发 auto-maintenance 的 `git commit`（「A symlinked worktrees/<n> is quarantined, never kept」及其 amended 条）。
8. 持锁过久就在 `status` 里写出谁持着哪把锁、从什么时候起（「Waits after a call's first visible write are not bounded」）。请求的持锁超过 30 秒算过久；后台的持锁，以及正在移动工作区、做依赖 rollout、建 base、建会话的持锁，门槛另算（§5.2，文末 "Status bar: holder origin, activity and LongHold"）。
9. launchd 没有用户的 PATH。`install` 和 `checks` 用本文写明的 PATH：`HOME/.bun/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin` [我的决定 D1]。`HOME/.bun/bin` 是真机安装时补的：这台机器的 bun 由 bun 自己的安装脚本装在 `~/.bun/bin`，不在 Homebrew，缺了它第一次 `new` 就在 admin 的 `bun install` 上报 `NoSuchPath`（每个会话都要给全部兄弟仓库备依赖）[实现时补的决定]。
10. 确认：daemon 不查 TTY。它核对凭据的 action 与这次请求一致，并且 confirm 说它还没用过、没过期。不符 → `NotConfirmed`。`require_tty` 是 cli 的（「T12 confirm」、confirm.md §5.1）。
11. 钉住的 `deploy_on_push` / `publish.confirm` / `publish.push` 写在配置目录的文件里，不写进 store（Addendum 5 的 T13 条）。调松要 `Action::ConfigRelax { repo: RepoId }`，该变体由 Task 15 加进 types.md，本文不定义。
12. `Store::close(self)` 吃掉 `Store`。daemon 先停掉自己持有的全部 `Arc<Store>` 使用者，再 close。`Store::open` 自己看 `store/clean-shutdown`：标记不在就跑 `quick_check`，失败返回 `Corrupt`，daemon 不听 socket。daemon 不另建干净标记，启动时不调用 `quick_check`。人要的那次只走 `daemon_status` 的 `verify: true`。
13. ToolCall：Edit/Write 的路径经 `Inbox::hint`（裁定的 `Tracker::hint` 就是这个：`Tracker::inbox()` 交出的句柄；overlay @08ffa53 没有 `Tracker::hint`），没有路径清单的工具经 `Inbox::require_full`，然后在请求线程上 `Tracker::flush()`。`hint` 读属性，不在 FSEvents 回调线程上调（「T13 (daemon, from overlay r2)」）。`flush` 返回 `()`。不在回调里 `flush`，也不在回调里丢弃 `Watcher`（「Event flush, amended — corrected by measurement」：回调里对 Watcher 自己的队列 `dispatch_sync` 是 SIGTRAP，exit 133，不是死锁；`FlushSync` 单独在回调里会返回，但 daemon 仍不在回调里调它）。
14. 交换之后，以及 Accept 之后：`Tracker::reset` 再 `watch`。status 列出旧树上的 `holders`（session 的 `OldTreeKept`）。健康为 `Unknown` 的工作区给出 Abandon 与 Accept 两种处理，本文不自动选（「Resolving a failed move」的 T13 部分）。
15. 同一会话的 checkpoint、restore、`rm`、`move_workspace` 串行。进行中的 checkpoint 不取消。`resolve_failed_move` 走同一条队列（session §2 第 3 条，比初稿多这一个）。

`InstallEnv.path` 就是 D1 那条。`InstallEnv.timeout` 用 deps 的缺省 60 分钟，daemon 不另定。`RepoWriteLock` 由本文实现，经 `Ctx` 与 `Sessions::open` 交出去。种子判定是 session 的：`RepoConfig::seed_files()` 返回 `(candidates, explicit)`，daemon 不把候选列表当成显式条目再判一遍。

**上游要求**（邻居还没有的，本文不假装已经有）：

- `deps::RepoWriteLock` 没有 `note_visible_write`。本文用 §5.2 的线程局部规则区分写前与写后的等待 [我的决定 D8]。若将来有调用方在第一次 `with_write` 之前就做了可见的写，deps 应在 trait 上加这个方法，session / publish / overlay 在各自的第一次可见的写处调用。在那之前，本文的规则成立的前提写在 D8。
- gitio @1cd5ac5 没有重钉 `hooksPath` 的函数，并且写明影子仓库的漂移只报告、不修。本文选择只报告，不要求 gitio 加函数 [我的决定 D2]。
- gitio @1cd5ac5 没有把 a..c 重放到 o 上的函数，也没有一次写下链和锚点的 ref 事务。重放是 `Git::replay_commits` [我的决定 D18]。链与锚点的写是 publish.md @df9f069 §2 第 3 条要求 gitio 提供的那一次调用（`update-ref --stdin` 或等价物）。daemon 用这一次，不拆成两次 `update_ref`，不起 git。

## 3. 公开接口（Rust）

RPC 是 JSON 行，一行一个请求，一行一个回答。形状只借 tgrep `SHARED_WORKTREE_INDEXES.md` §「Daemon wire contract v1」的「一行一个 JSON」：不用它的 `jsonrpc` 信封、TCP、instance、lease 或认证。socket 是 `~/Library/Application Support/git-strata/daemon.sock`。目录 `0700`，socket `0600`，同 uid 即可，没有认证通道（design §5、§12）。

请求：`{ "id", "method", "params" }`。`id` 是 JSON 字符串或数字，原样回显。缺 `id`、`method` 或 `params`，或 `params` 对不上该方法的字段（多了、少了、类型不对）→ RPC `Failed`，不是 `Code`。一行超过 16 MiB → `TooLarge`（types.md：帧上限由 daemon 返回这个已有的码）[我的决定 D3]。

成功：`{ "id", "ok": true, "data" }`。`data` 总是有；没有结果时是 `{}`。失败且是上游的 `StrataError`：`{ "id", "ok": false, "error": { "code", "message", "detail"? } }`，`code` 是变体名。失败且是 RPC 层：`{ "id", "ok": false, "error": { "rpc", "message" } }`，`rpc` 只取 `UnknownMethod` 或 `Failed`，没有 `code` 字段。客户端靠有没有 `code` 区分，不把这两个词放进 `Code`。

未知方法 → RPC `UnknownMethod`。参数对不上 → RPC `Failed`。

方法沿用对应 CLI 子命令的名字，`drain` 由桌面应用调用。T14 按这张表绑定。名字不改。除表里这 50 个以外不加方法（`sync` 是 main-sync 加的；`add` 是 session.md D52 加的，`ports_ensure` / `ports_reassign` 是 D39 加的，`webhook_emit` / `webhook_test` 与 `flow_lock` / `flow_locks` 是 webhook-handoff-flow 加的，四个 `archive_*` 是 store v8 加的，三个 `history_*` 是 Session history 加的，四个 `snapshot_*` 是快照加的，三个 `publish_*` 是严格发布计划加的，`fork` / `compare` / `merge` 是分叉加的，`memory_resolve` 用于读取项目记忆）（`tests/rpc.rs` 的 `daemon_md_method_table_matches_rpc` 核对这个数、名字与只读列，review-3 T4）。

| method | 作用 | 是否只读 |
| --- | --- | --- |
| `new` | `session::new` | 否 |
| `add` | `session::add`：给已有会话加仓库的工作区（session.md D52）；排这个会话的队，之后对每个加上的仓库推进锚点（同 `new` 之后） | 否 |
| `status` | 读，不排队，不等写锁 | 是 |
| `sync` | `check:true`（及 `hook`）在任何写操作前分支到只读 lane（唯一的写：会话因没有人用而等着的移动就此到期，见 “Sessions that nobody uses”）；否则交给 `sync_move::run`（Agent moves、report-bound 冲突解决） | 否 |
| `checkpoint` | 记检查点 | 否 |
| `mark` | 设置或清除工作完成标记，不改生命周期或文件 | 否 |
| `restore` | 恢复到一个检查点 | 否 |
| `grep` | `search::grep`；零命中是空列表 | 是 |
| `files` | `search::files` | 是 |
| `diff` | `publish::diff_between` | 是 |
| `deps_propose` | 提议依赖集 | 否 |
| `deps_approve` | 确认后铺开 | 否 |
| `deps_list` | `open_proposals` | 是 |
| `publish` | `stage` 到 `commit`，按配置 `push` | 否 |
| `publish_plan` | 预览同一个 group 中还要提交的仓库与已经落地的仓库（review-2 N2）[实现时补的决定]。缓存未命中时尝试更新私有跟踪 refs，受 drain 准入限制。 | 是 |
| `push` | `publish::push` | 否 |
| `assign` | 点名冲突解决者 | 否 |
| `rm` | `session::remove` | 否 |
| `gc` | `store::gc_repo`；`repo` 为 null 时再 `store::gc_trash`；`store` 时改调 `store::gc_with`，`dry_run` 时只调 `store::gc_preview`（D33） | 否 |
| `resolve_move` | `session::resolve_failed_move`。不查 TTY，不收凭据 | 否 |
| `chain_resolve` | 人对 Rewound / Diverged 的显式处理。接受 origin 不推送；恢复只在快进时推 | 否 |
| `config_relax` | 显式接受一次调松；shown 绑定展示的配置，确认后重新验证 | 否 |
| `config_reload` | 校验并原子发布安全配置，等待新的尝试报告，无 TTY 要求 | 否 |
| `daemon_status` | 锁、队列、Unknown 发布、可选 `quick_check` | 是 |
| `du` | 数据根的磁盘用量，读缓存（§5.12） | 是 |
| `ports_ensure` | `store::ensure_dev_ports`：一个工作区的 dev 端口租约，没有就分配（D39） | 否 |
| `ports_reassign` | `store::reassign_dev_ports`：把租约挪到另一块（D39） | 否 |
| `drain` | 管理 daemon 的停机租约与封口，见 §5.9 | 否 |
| `webhook_emit` | 将事件写入订阅它的出站 webhook 队列 | 否 |
| `webhook_test` | 对指定 webhook 做一次签名投递，返回脱敏诊断 | 否 |
| `flow_lock` | 具名 flow 锁的租约：取得、续租、挂起、释放；排队与离队 | 否 |
| `flow_locks` | 列出 flow 锁表与等待队列 | 是 |
| `archive_stats` | 归档分片的统计与已打开的分片数；不打开分片 | 是 |
| `archive_list` | 从索引列出已归档的会话；不打开分片 | 是 |
| `archive_show` | 一个已归档的会话，连同它的 checkpoint 与发布；只读打开它所在的分片 | 是 |
| `archive_run` | 立即归档一轮 | 否 |
| `history_list` | 按确切的会话 ID 分页列出检查点；会话可以是打开的、已关闭的或已归档的（见 Session history） | 是 |
| `history_show` | 一个检查点的元数据与它记录的改动路径，分页 | 是 |
| `history_diff` | 同一会话两个检查点之间、或检查点与其基线之间的差异；各自从自己的基线重建 | 是 |
| `snapshot_create` | `session::take_snapshot`：排会话队列，给会话的全部仓库拍一个校验过的快照（见 Snapshots） | 否 |
| `snapshot_show` | 一个快照的清单、保护状态与占用者 | 是 |
| `snapshot_list` | 从 store 列出快照 | 是 |
| `snapshot_drop` | `session::release_snapshot`：排所属会话的队列，删除快照的 refs，再放开它钉住的对象 | 否 |
| `publish_prepare` | `publish::strict::prepare`：把一个 group 里每个要提交的仓库钉成一份计划并存下；不提交，不动链，不推送（见 Strict publish plans） | 否 |
| `publish_execute` | 执行一份计划里还没做的部分：逐仓库重新验证，按配置确认、提交、推送。计划 id 不是凭据 | 否 |
| `publish_status` | 一份计划的内容、有效性与各仓库的执行状态 | 是 |
| `fork` | `session::fork`：从一个快照建一个新会话；不排会话队列，同时最多建 4 个（见 Forks） | 否 |
| `compare` | 每个分叉自创建以来改了什么、它的检查结果如何；逐个排分叉的队列拍一次，之后不占队列（见 Comparing forks） | 否 |
| `merge` | `session::merge_fork`：把一个分叉的改动三方合并回父会话；同时占两个会话的队列（见 Merging a fork） | 否 |
| `memory_resolve` | 我只核验活动会话中已跟踪仓库的记忆，不排队、不取写锁（见 Project memory discovery） | 是 |

`params` 的字段（serde，未知字段 → RPC `Failed`）[我的决定 D4]：

Main-sync 的 `sync` 参数是 `{session?: string|null, cwd?: string|null, repos?: [RepoName], check?: bool, fetch?: bool, resolved?: [RepoPath], keep?: [RepoPath], target?: CommitOid|null, generation?: u64|null, accept_diverged?: bool, hook?: bool}`。`fetch` 缺省 true，其余布尔值缺省 false。`check` 回复 `{session, upstream}`，只读本地 refs/store，不取写锁、不 fetch、observe、enroll 或写检查点；唯一的写见上面方法表的 `sync` 行。`hook` 只在 check 时合法：使用缓存，判断 unpublished 前 flush live Tracker，不扫描工作区。非 check 路径先解析 session（选择器或 cwd），再调用 `sync_move::run`；无论成败都重启该 session 的 Tracker，成功回复再尽力附加 `upstream`。features 增加 `status.upstream` 与 `sync`。

`Core.upstream` 是有界历史缓存（repo + base head + main tip，最多 512 条），T2 每轮结束预热。full status/check/publish/rm 补算缺失项；ls/brief/hook 不运行 Git，冷项 `unchecked:true`。会话 `upstream` 与各 `WorkspaceStatus.upstream` 同源；publish 在整个 group 的 rebase 完成后按 session id 返回，rm 在清掉 Tracker/工作区前捕获，Dirty 放在 detail。关闭的会话的 `upstream` 在 teardown 之前读出（`as_of_rm: "before"`，各仓库 `unpublished: false`）。失败只省略 enrichment 并记录日志，不改变 publish/rm 的 code/outcome。

| method | params | data |
| --- | --- | --- |
| `new` | `{ "ticket": string\|null, "repos": [RepoName], "only"?: bool, "agent"?: string\|null, "base"?: {RepoName: string}, "no_seed_caches"?: bool }` | `NewReport`。`only` 为真时会话只有 `repos` 这些工作区（session.md D51）；缺省为假，cli 只在 `--repo` 时才发这个字段，好让新 cli 也能用旧 daemon。`agent`（D38）是创建会话的 AI agent 名；缺省或 null 表示不知道；在调 session 之前按 types.md `AgentName` 校验，不合法 → `InvalidInput`（`detail.reason = "agent"`），什么都不写；不是字符串 → RPC `Failed`。它进会话清单的 `agent`，`new` 的回复与 `status` 里都在 `manifest.agent`（没有就省略这个键）。cli 只在 `daemon_status.features` 含 `"new.agent"` 时才发这个字段。`base` 缺省为空，只有 `new.base` feature 可用时才发送，按 session.md 的 local-base 规则校验。`no_seed_caches` 缺省为假；为真时不克隆 `seed_caches`（session.md §5.1 第 13 步）。cli 只在给了 `--no-seed-caches`、且 `features` 含 `new.no_seed_caches` 时才发送；`add` 没有这个字段 |
| `sync` | `SyncParams {session?, cwd?, repos?, check?, fetch?, resolved?, keep?, target?, generation?, accept_diverged?, hook?, caller_pids?, allow_cwd?, allow_cwd_holders?}`（非 check 映射为 `SyncRequest`） | check: `{session, upstream, base_warnings}`；否则 `{session, fetched, repos, next, upstream?, forks_left?}`; non-check moves, report persistence and legacy conflict acknowledgement (see Main-sync non-check handler) |
| `add` | `{ "session": SessionId, "repos": [RepoName] }` | `{ report: AddReport, anchor_unknown }`（session.md D52） |
| `status` | `{ "cwd": string\|null, "session": string\|null, "all": bool, "chains"?: bool, "summary"?: bool, "workspaces"?: bool }` | 见 §5.4；`chains` 缺省 false。`summary: true`（status-perf C）：只读 store，回 `{ sessions: [SessionSummary] }`（cli.md §3.2 `status --brief`），按 id 升序，选择优先级同普通 status（`all` > `session` > `cwd` > 全部）；不 stat 工作区、不跑 git、不走旧树，不进池。`workspaces: true` 给每个会话带上 `workspaces`，只在 `summary` 时合法，否则 `InvalidInput`（`workspaces_without_summary`）；`summary` 与 `chains: true` 同给 → `InvalidInput`（`summary_with_chains`）。旧 daemon 不认识这两个字段，以 RPC `Failed`「unknown field」拒绝，cli 读 store 回退 |
| `checkpoint` | `{ "session", "repo", "reason": CheckpointReason, "paths": [RepoPath] }` | `Checkpointed`；`paths` 可空 |
| `mark` | `{session: SessionId, state: "done"\|"active", note?: string, agent?: string}` | `{session, mark}`；完成标记见下文 |
| `restore` | `{ "session", "repo", "checkpoint": CheckpointId, "paths": [RepoPath]\|null }` | `Restored` |
| `grep` | `{ "pattern", "session": string\|null, "all": bool, "ignore_case": bool }` | `Hit` 的数组；零命中是 `[]` |
| `files` | `{ "session", "repo", "glob" }` | `RepoPath` 的数组 |
| `diff` | `{ "a": SessionId, "b": SessionId, "repo" }` | `BetweenDiff` |
| `deps_propose` | `{ "session", "repo", "switch": bool, "caller_pids"?: [i32], "allow_cwd"?: bool, "allow_cwd_holders"?: bool }` | 提议；`switch` 为真时附带移动结果 |
| `deps_approve` | `{ "proposal": ProposalId, "sessions": [SessionId]\|null, "caller_pids"?: [i32], "allow_cwd"?: bool, "allow_cwd_holders"?: bool }` | 每个会话一条；`null` = 该 repo 的全部会话 |
| `deps_list` | `{ "repo": RepoName\|null }` | `{proposals:[...]}`；每行含有效的 `mode: "apply" \| "confirm"`，以及可选 `changes` |
| `publish` | `{ "group": ReleaseGroup, "message"?: String, "message_for"?: {RepoName: String}, "shown"?: { RepoName: CommitOid \| null }, "plan"?: [RepoName] }` | 每个 repo 的 commit 与 `PushOutcome`；`group.id` 由 store 分配，客户端传来的值不算数。`shown` 是 cli 给人看过的每个要确认仓库的链顶（D21）。`plan` 是 cli 的 TTY 检查覆盖了的、会推且要确认的仓库（cli.md D23）；给了 `plan` 时，daemon 自己重算出的要提交仓库里，凡是会推且要确认、却不在 `plan` 里的（`publish_plan` 与 `publish` 之间发布历史变了），在弹框、取凭据、写任何东西之前就拒绝：`NotConfirmed`，`detail.reason = "plan_changed"`，`detail.repo`、`detail.planned`；agent 重跑同一条命令即可（重跑时 cli 会把它算进计划并查 TTY）。不给 `plan`（cli 以外的调用方）不做这项检查（review-3 T1）[实现时补的决定]。回复另带 `already_published: [{repo, publish, commit, push}]`：之前已经落地、这次跳过的仓库（D22）。失败时 `detail.repo` 是停下的仓库，`detail.published_before` 是这次已经提交的仓库。停下的仓库若已写了提交（`detail.commit`，如推送超时或被拒），`detail.landed` 是它的那条 `{repo, commit, push}`，`push` 取已知的结果（`Unknown` / `Refused`，没推为 null）（review M4）[实现时补的决定]；`push` 与 `checks_ran` 取 publish 错误 detail 里写明的值，推送成功后才失败（rebase、关行）的是 `Pushed`（review-2 N3）[实现时补的决定]。`repo` / `published_before` / `already_published` 加在该仓库的任何错误上，不只是 publish 本身的：读配置、确认失败或被取消（`require_validated`）同样带上（review-2 N6）[实现时补的决定]。`plan_changed` 的检查仍在逐仓库循环之前（还什么都没写），但它和它读配置的错误走同一套装饰：带 `repo`，以及重算计划时发现已经落地、这次跳过的 `already_published`（这时 `published_before` 必为空，不出现）（review-4 F2）[实现时补的决定]。成功回复另带 `closed`（本组每个会话是否都已关闭）与 `auto_close:{closed, reasons[], rejudged[], sessions}`（§6）。 |
| `publish_plan` | `{ "group": ReleaseGroup, "message"?: String, "message_for"?: {RepoName: String} }` | `{ "subjects": {RepoName: {subject, message_source}}, "repos": [RepoName], "already_published": [{repo, publish, commit, push}] }`。与 `publish` 用同一份重跑过滤（D22）：`repos` 是这次 `publish` 还会提交、会确认的仓库，按名字排序；`already_published` 与 `publish` 会报的一致。不排队、不等待锁，不写 Store、发布链 ref 或工作区、不弹框；必要时在 try_repo 锁里填充私有 remote-tracking ref 缓存。只覆盖按内容判定的落地；会话没被 rebase 时 publish 的 `NoCommit` 回退（D22）只有真正 stage 才知道，这类仓库仍在 `repos` 里（`publish_plan_keeps_a_waiting_sessions_landed_guarded_repo`：rebase 为 `Waiting` 的会话，其要确认的仓库仍在 `repos`，cli 照样要 TTY 与确认；skills 的 reference 照此写明，review-3 T3）。group 为空 → `InvalidInput`。cli 用它把 TTY 检查和确认限制在还要做事的仓库上（cli.md §5，review-2 N2）[实现时补的决定] |
| `push` | `{ "repo": RepoName, "shown"?: CommitOid \| null }` | `{push: PushOutcome, commit}`。`shown` 是 cli 给人看过的链顶（D21）。不要确认的仓库先 fetch，链 `Diverged` 时无头重放再推一次快进，另带 `replayed`（`{from,to,onto,commits,checks_ran}` 或 null）、`rebases`、`warnings`；冲突 `Conflict` `replay_conflict`，不写不推（publish.md D2a）[实现时补的决定]。成功且至少有一个 done 标记会话被判定、`disabled` 或 `extended` 时，在放开 repo 锁之后另带同样的 `closed` 与 `auto_close`；拆分分支（`publish.branch != default_branch`）的推送不跑钩子，也不带这两项。 |
| `assign` | `{ "group": ReleaseGroup, "path": RepoPath, "session": SessionId }` | `{}` |
| `rm` | `{ "session": SessionId, "discard": bool }` | `RemoveReport` |
| `gc` | `{ "repo": RepoName\|null, "store"?: bool, "dry_run"?: bool, "purge_now"?: bool, "guarded"?: bool }` | `{ done, skipped, trash }`；`trash` 是 `TrashReport`（`repo` 为 null 时）或 null |
| `resolve_move` | `{ "session": SessionId, "repo": RepoName, "abandon": bool, "accept": bool }` | `ResolutionReport`。两个布尔必须恰好一个为真，否则 RPC `Failed`，不调用 session |
| `chain_resolve` | `{ "repo": RepoName, "choice": ChainChoice, "shown"?: CommitOid \| null }` | 见 §5.5。`choice` 不是这三个变体名 → RPC `Failed` |
| `config_reload` | `{}` | ReloadReport，见 Config catalog and reload |
| `config_relax` | `{ "repo": RepoName, "shown"?: PinnedFlags \| null }` | `{pins_meta, warnings?}`。`shown` 在反序列化时可省略或为 null，但 handler 会以 `InvalidInput shown_required` 拒绝；支持 `config.reload` 的客户端必须发送展示的 flags。没有凭据字段。见 §5.5 |
| `daemon_status` | `{ "verify": bool, "stages"?: bool, "webhooks"?: bool, "runs"?: bool }` | `holds`, `queues:[{session,holder,since,origin,queued}]`（`origin` 是 holder 的来源：`request` 或 `background`，无 holder 时为 null；加字段，旧客户端忽略）, `repo_waiting`, `warnings`（含 LongWait）, `features`, `sessions_audit_error`（会话审计写入失败信息或 null；见下文 sidecar 说明）；见 §5.4；`verify` 缺省 false。另带 `reconcile: { runs, last }`：§5.9 上一轮的 `scanned`（每个工作区扫出的 `changed`）、`skipped`（队列被占，`holder`）、`failed`、`gc`。状态栏字段 `version`、`pid`、`started`、`activity`、`busy`、`volume`、`scan`（feature `daemon_status.activity`；`volume` 的 `path`、`mount`、`name` 是 feature `daemon_status.volume_name`）见 Status bar fields。支持 `daemon.drain` 时另带 `draining`、`inflight` 与 `store_schema`，见 §5.9。支持 `daemon.handover` 时另带 `handover`，见 Handover parking。支持 `daemon.seal_check` 时另带 `seal_check`，见 §5.9 末尾的 Seal check。支持 `daemon_status.progress` 时另带 `progress`，见 Status bar fields 的 Progress rows。支持 `daemon_status.store_writer` 时另带 `store_writer`，见 Store writer and pass log。支持 `daemon_status.catch_up` 时另带 `catch_up`，见 Sessions that nobody uses。`stages` 为真时另带 `stages`（feature `daemon_status.stages`，缺省 false），见 Stage timing。`webhooks` 为真时另带 `webhooks`（feature `daemon_status.webhooks`，缺省 false），见 Webhook status。`runs` 为真时另带 `runs`（feature `daemon_status.runs`，缺省 false），见 Runs。支持 `daemon.cdhash` 时另带 `cdhash`（小写十六进制，读不到为 null）。再支持 `daemon.cdhash_running` 时，它是本进程**正在运行的映像**的 CDHash：先用 Security.framework（`SecCodeCopySelf` + 带动态信息的 `SecCodeCopySigningInformation`，取 `kSecCodeInfoUnique`），再用内核记录（`csops` `CS_OPS_CDHASH`）兜底，两者都有回答却不一致时报 null 并在 daemon 日志写一条 warn（app 因此视为未确认，不写登记戳），都读不到也是 null，从不看可执行文件路径。只有 `daemon.cdhash` 的 daemon（0.3.6）报的是 `codesign -dv` 路径上文件的结果，文件被替换后就不代表运行中的进程，客户端不能拿它当身份。 |
| `du` | `{ "refresh": bool, "cancel": bool }`（都缺省 false；`cancel` 是 feature `du.cancel`） | 见 §5.12 |
| `ports_ensure` | `{ "session": SessionId, "repo": RepoName }` | `{ "session", "repo", "base", "ports": { "web", "connector", "connector_mcp", "aux" } }` |
| `ports_reassign` | `{ "session": SessionId, "repo": RepoName, "checked": u16 \| null }`（`checked`：cli 查过监听的那个 base，`null` 或缺省 = 它没看到租约；与事务里的租约不同时 `Busy lease_changed`，什么都不动） | `{ "session", "repo", "base", "ports": { "web", "connector", "connector_mcp", "aux" } }` |
| `drain` | `{on: bool, ttl_s?: u32, lease_id?: string}` 或 `{seal: true, lease_id: string, then: "restart" \| "stop" \| "hold"}` | 开租、续租与封口回 `{lease_id}`，解租回 `{}`。错误与停机流程见 §5.9。 |
| `webhook_emit` | `{event, event_id?, hooks?, run_id?, flow?, session?, ticket?, step?, status?, reason?, action_required?, verdict?, handoff_manifest?, summary?, diagnostics?, sync?, dry_run?}` | `{event_id, bytes, clipped, deliveries: [{hook, state, why?}], body?}` |
| `webhook_test` | `{name: string}` | `{hook, url, secret, bearer, signature_header, headers, events, request, response, audit_error}` |
| `flow_lock` | `{op: "acquire"\|"renew"\|"suspend"\|"release"\|"enqueue"\|"dequeue", name, run_id, lease_id?, ttl_s?, flow?, step?, pid?, settle_secs?, queued_at_ms?}` | 取得、续租、挂起：锁表项 `{name, run_id, lease_id, flow, step, state, ttl_s, acquired_at, expires_at, holder: {pid}, held_ms}`，取得另带 `reacquired`；释放：`{name, released}`；排队：等待项另加 `{name, queued, queue_len, holder, lapsed_run}`；离队：`{name, run_id, dequeued}` |
| `flow_locks` | `{}` | `{locks: [锁表项], queues: [{name, waiters: [等待项]}]}`，两者都按 `name` 升序；等待项 `{run_id, flow, pid, position, settle_secs, enqueued_at, promoted, can_claim, ready_in_ms, ready_at, claim_expires_at}`，按次序排列。没有 `flow.queue` 的 daemon 不回复 `queues` |
| `archive_stats` | `{}` | `{enabled, shard_count, session_count, row_count, total_size_bytes, open_shards, shards: [{shard_id, rel_path, created_at, updated_at, session_count, row_count, size_bytes}]}` |
| `archive_list` | `{limit?: usize, offset?: usize, repo?: RepoName}` | `{sessions: [{session_id, shard_id, name, repo_key, state, created_at, removed_at, archived_at, checkpoint_count, publish_count}], open_shards}`，最近移除的在前；`name` 是 ticket，`repo_key` 是逗号连接的 repo 名 |
| `archive_show` | `{session: SessionId}` | `{session, checkpoints, publishes, open_shards}`；索引里没有 → `NoSuchSession` |
| `archive_run` | `{retention_secs?: u64, max_sessions?: usize, compact?: bool}`，缺省取 `[store.archive]`，`compact` 缺省 true | `{archived_sessions, archived_rows, shards_touched, reclaimed_candidates, vacuumed, failed: [{shard_id, session_id, error}], open_shards}`；gc 正在跑 → `Busy`（`gc_running`） |
| `history_list` | `{ "session": SessionId, "repo"?: RepoName\|null, "reasons"?: [ReasonKind], "path"?: RepoPath\|null, "limit"?: u64\|null, "cursor"?: string\|null }` | `{session, checkpoints, next_cursor}`，新的在前；见 Session history |
| `history_show` | `{ "session": SessionId, "checkpoint": CheckpointId, "limit"?: u64\|null, "cursor"?: string\|null }` | `{session, checkpoint, base_stored, changes, next_cursor}`，`changes` 按路径升序 |
| `history_diff` | `{ "session": SessionId, "from": CheckpointId\|null, "to": CheckpointId, "paths"?: [RepoPath], "max_files"?: u64\|null, "max_file_bytes"?: u64\|null, "max_text_bytes"?: u64\|null, "cursor"?: string\|null }`；`from` 必须给出，`null` = `to` 的基线 | `{session, repo, from, to, same_base, totals, files, truncated, truncation, limits, next_cursor}` |
| `snapshot_create` | `{ "session": SessionId, "strict"?: bool, "ttl_s"?: u64\|null, "note"?: string\|null }` | `{snapshot, warnings}`，见 Snapshots |
| `snapshot_show` | `{ "snapshot": SnapshotId }` | 同 `snapshot_create` |
| `snapshot_list` | `{ "session"?: SessionId\|null, "all"?: bool }` | `{snapshots: [行]}`，新的在前，见 Snapshots |
| `snapshot_drop` | `{ "snapshot": SnapshotId }` | `{snapshot, session, state, reason, already, pending, moved, base_rev_unreferenced}`，见 Snapshots |
| `publish_prepare` | `{ "group": ReleaseGroup, "message"?: String, "message_for"?: {RepoName: String}, "validate_group"?: bool, "memory_run"?: RunId\|null }` | 计划文档，见 Strict publish plans |
| `publish_execute` | `{ "plan": PlanId }` | 同 `publish`，另带 `plan_id` 与 `state` |
| `publish_status` | `{ "plan": PlanId }` | 计划文档，见 Strict publish plans |
| `fork` | `{ "snapshot": SnapshotId, "ticket"?: string\|null, "agent"?: string\|null, "no_seed_caches"?: bool }` | `{manifest, fork, warnings}`，见 Forks |
| `compare` | `{ "parent": SessionId, "no_checks"?: bool }` | `{parent, groups, not_compared, next}`，见 Comparing forks |
| `merge` | `{ "from": SessionId, "into": SessionId, "dry_run"?: bool, "cwd"?: string\|null, "caller_pids"?: [int], "allow_cwd"?: bool, "allow_cwd_holders"?: bool }` | `{from, into, dry_run, clean, merge?, snapshot?, repos, left_out, warnings, next}`，见 Merging a fork |
| `memory_resolve` | `{ "session": SessionId, "cwd"?: string\|null, "repo"?: RepoName\|null }` | `{generation, source_hash, repos}`，见 Project memory discovery |

`webhook.emit` 同时声明这两个写方法与 `[webhooks]` 配置。两者都不排会话队列、不取仓库锁；drain 租约存在时返回 `Busy`（`draining` 或 `upgrading`）。

我用 `webhook.flow_diagnostics` 声明 `webhook_emit` 的可选参数 `diagnostics`，缺省时保持原有请求。
我只为 `flow.parked` 和 `flow.failed` 把其中的字段加到 v1 载荷顶层。
我验证错误码和原因（无效时返回 `InvalidInput` / `webhook_diagnostics`）。
我在裁剪前对消息、路径、运行原因、摘要和评审结论中的摘要脱敏。
我先逐行遮盖凭据，再合并各行，并移除诊断中形似凭据的原因字段值。
我限制路径数量并检查 JSON 转义后的字节数。我保留 4095 字节的上限和 `truncated`。
我不打开步骤日志。[字段与预算](../../skills/git-strata/reference.md#outbound-webhooks)

- `webhook_emit` 只接受可订阅的事件。`event_id` 为 8–64 个 `[A-Za-z0-9._-]`，缺省生成 `evt-` 加 26 个随机小写 base32 字符。`hooks` 缺省或为空时选全部。`state` 为 `queued`、`deduped`、`rate_limited` 或 `skipped`（`why` 为 `disabled` 或 `not_subscribed`）；没有匹配时 `deliveries` 为空。`sync` 和 `dry_run` 缺省均为 false。`sync` 等待新入队各项的第一次尝试，返回 `delivered`、`retrying` 或 `rejected`；总共至多等约 11 秒，超时、停机或 drain 时未得到结果的仍报 `queued`，不撤销投递。`dry_run` 优先，只预览裁剪后的 `body`（JSON 对象），不入队，`deliveries` 为空。
- 事件、ID、hook 名或交接路径不合法 → `InvalidInput`（`webhook_event`、`webhook_event_id`、`webhook_hook`、`webhook_manifest_path`）。会话 ID 格式不合法 → `InvalidInput` / `webhook_session`；`session` 只进载荷，不要求会话存在。`handoff_manifest` 必须是 `<root>/handoff/` 之下不含 `..` 的绝对路径。队列不足 → `Busy` / `webhook_queue_full`（`retry_safe: true`）。
- `deps.proposal_created` 只在有启用的订阅者时由 daemon 扫描。`publish`、`deps_propose`、`sync` 返回后提示扫描，另每 60 秒兜底。每仓库首次扫描（含新增仓库）或全部取消订阅后重新启用时，以现有最大提议 ID 为起点，不补发历史。此后新提议进入 `Pending` 时入队，`event_id` 为 `deps-<repo>-<id>`（超过 64 字符只截短仓库名，保留全局唯一的数字 ID），提示人执行 `git-strata deps approve <id>`。游标随 outbox 持久化；队列满时丢弃并审计 `dropped`。
- `deps.proposal_approved`、`deps.proposal_rejected`、`deps.proposal_applied` 是提议终态的 opt-in 事件，同样只在有启用的订阅者时由 daemon 在同一轮提议扫描中检查（`publish`、`deps_propose`、`deps_approve`、`sync` 返回后提示，另每 60 秒兜底）。store v7 没有单独的 approved/rejected 状态：提议从 `Pending` 变为 `Applied` 或 `Superseded`。变为 `Applied` 时发 `deps.proposal_applied`；若该 `Applied` 不是自动应用（`deps_auto` 没有该提议的 `applied` 记录），即由 `deps approve` 应用，或 confirm 模式下已没有会话需要移动，则先发 `deps.proposal_approved`。store 不记录批准本身，所以 `deps.proposal_approved` 只表示「不是由自动路径完成的」：`deps approve` 后仍有会话没移动（被跳过，或用了 `--session`），提议留在 `Pending`，之后由自动路径完成时只发 `deps.proposal_applied`。从 `Pending` 变为 `Superseded`（被更新的提议取代）时发 `deps.proposal_rejected`；草稿（`AwaitingPublish`，没有 `tree`）没有请求过批准，被取代时只保存记录，不发送。
- 升级安全与去重：每个仓库在 outbox 游标中保存基线标记 `deps-life:<repo>:baseline`，每个已处理的终态提议保存 `deps-life:p:<id>`。每仓库首次扫描（含升级后首次启动、新增仓库）或全部生命周期订阅者取消订阅后重新启用时，只记录当时已有的 `Applied`/`Superseded` 提议，不发送，因此不会补发历史。此后扫描到没有记录的终态提议即为新转换：先入队已订阅的事件，再写入记录；重启或重复扫描不会再次发送，不受 24 小时投递去重窗口限制。store gc 删除提议后，下一次扫描删除它的记录（ID 不复用）。`event_id` 分别为 `deps-approved-<repo>-<id>`、`deps-rejected-<repo>-<id>`、`deps-applied-<repo>-<id>`（超过 64 字符只截短仓库名）。载荷在标准信封之后附加 `proposal_id`、`repo`、`state`（`applied` 或 `superseded`）、`mode`（该仓库生效的 `sync.deps`：`apply` 或 `confirm`）和 `origin_session`（主线提议为 null）；其他事件的载荷不变。只订阅了部分生命周期事件时，未订阅的事件不补发。
- 每个 hook 每小时最多 60 个事件。探测和普通入队共用额度；探测只在内存计数，重启后不恢复。超限时不发请求，审计记 `rate_limited`；探测返回 `Busy` / `webhook_delivery_failed`（`rate_limited: true, retry_safe: true`）。
- `webhook_test` 用 `webhook.test` 绕过订阅列表，不入队、不重试；未知或禁用的目标 → `InvalidInput` / `webhook_hook`。诊断只列头名，不含 URL 路径、查询串、签名值或凭据内容。环境变量只报 `{source:"env", name, present}`，文件缺失时 `present:false`，`mode`、`owner_ok` 为 null；未配置 `bearer` 时为 null。凭据检查失败时不发请求，签名时间、签名、HTTP 状态和耗时为 null。失败诊断仍在 `data`，也放在 `error.detail.diagnostic`，供只保留 `StrataError` 的客户端读取。
- 凭据文件缺失 → `NoSuchPath` / `webhook_secret_missing`；其余凭据问题 → `InvalidInput` / `webhook_secret_mode`、`webhook_secret_owner`、`webhook_secret_not_file`、`webhook_secret_empty` 或 `webhook_secret_env_unset`。永久拒绝 → `InvalidInput` / `webhook_rejected`；暂时失败 → `Busy` / `webhook_delivery_failed`（`retry_safe: true`）。

`flow.lock` 声明 `flow_lock` 与 `flow_locks`（`flow_locks.rs`，`Core.flow_locks`），`flow.queue` 声明 `flow_lock` 的 `enqueue`、`dequeue` 与 `flow_locks` 的 `queues`。两个方法都不排会话队列、不取仓库锁、不调用 git。`flow_lock` 是写方法，drain 租约存在时返回 `Busy`（`draining` 或 `upgrading`）。不带 `ttl_s` 的 `renew` 例外：它只推后内存里的到期时刻，drain 期间照常成功，否则 drain 超过租约时，正在运行的步骤会把锁丢给别的 run。`flow_locks` 只读，drain 期间照常回答。flow 锁不是封口的阻塞项。

- 锁名为 `[a-z0-9][a-z0-9._-]{0,63}`（`flow_lock_name`）；`run_id` 为 `RunId`（`flow_lock_run_id`）；`lease_id` 为 32 个小写十六进制字符（`flow_lock_lease_id`），`renew`、`suspend`、`release` 必须带；`flow`、`step` 为 `[a-z0-9][a-z0-9_-]{0,47}`（`flow_lock_flow`、`flow_lock_step`）；`pid` 为正的 `i32`（`flow_lock_pid`）。`op` 不认识 → `flow_lock_op`。`acquire` 只接受 `ttl_s`、`flow`、`step`、`pid`；`renew` 与 `suspend` 只接受 `lease_id`、`ttl_s`；`release` 只接受 `lease_id`；`enqueue` 比 `acquire` 多接受 `settle_secs`、`queued_at_ms`；`dequeue` 一个也不接受；多给的字段 → `flow_lock_params`（`detail.field`）。以上都是 `InvalidInput`，在查表之前拒绝，什么都不写。
- `acquire`：`ttl_s` 缺省 120、上限 600（`flow_lock_ttl`）。空闲或已过期则授予新的 `lease_id`，`reacquired: false`。被同一个 `run_id` 持有（含挂起）则重新激活，保留原 `lease_id` 与 `acquired_at`，换上这次的 `ttl_s`、`flow`、`step`、`pid`，`reacquired: true`。被别的 run 持有 → `Busy` / `flow_lock_held`，`detail` 带 `name`、`holder_run`、`holder_flow`、`holder_step`、`state`、`held_ms`、`expires_at`、`retry_safe: true`。锁空闲但有人排队时只授予队首：别的 run → `Busy` / `flow_lock_queued`（`name`、`head_run`、`queue_len`、`retry_safe: true`）；队首来得太早、锁还在冷却 → `Busy` / `flow_lock_settling`（`name`、`ready_in_ms`、`ready_at`、`retry_safe: true`）。已有 64 把锁时新名字 → `Busy` / `flow_locks_full`（`capacity`、`retry_safe: true`），队首的位置不变。
- `renew`：只续 `active` 的锁，`ttl_s` 缺省沿用原值。`name`、`run_id`、`lease_id` 任一不符、锁已过期或已不存在、或锁已挂起 → `Busy` / `flow_lock_lost`（`detail.state` 为当前状态，无表项时为 null）。挂起的锁不能被续租重新激活：与 `suspend` 竞争的迟到心跳不会把它变回一个 runner 退出后两分钟就过期的租约；恢复只走 `acquire`。
- `suspend`：`active` 或已挂起的锁转为 `suspended`，`ttl_s` 是保留时长，缺省 14400、上限 86400（`flow_lock_ttl`）；再次 `suspend` 重设保留时长。不符 → `flow_lock_lost`。
- `release`：符合则删除，`released: true`；表项已不存在（含已过期）→ 成功，`released: false`；表项属于别的 run 或 `lease_id` 不符 → `flow_lock_lost`。
- `enqueue`：在这把锁的 FIFO 队列里占一个位置，同时是等待者的心跳。等待者反复发送，直到 `can_claim` 为真，再 `acquire`。次序按 `queued_at_ms`：这次等待从何时开始，1970 年起的毫秒数，缺省为第一次 `enqueue` 的时刻；相同则先到先得。同一个 run 带相同的时刻或不带时刻再发，位置不变；带另一个时刻，说明它停过又恢复了，按新时刻重新排。`ttl_s` 是多久没有心跳就离队，缺省 60、上限 600（`flow_lock_ttl`）。`settle_secs` 是锁空出之后的冷却时间，0 到 600（`flow_lock_settle_secs`）。`holder` 是当前持有者 `{run_id, flow, step, state, pid}`，没有则为 null。一把锁至多 64 个等待者（`Busy` / `flow_lock_queue_full`），至多 64 条队列（`Busy` / `flow_locks_full`）。这个 run 已经持有锁 → `queued: false, held_by_self: true, can_claim: true`。
- 轮到：锁释放或过期后轮到队首（`promoted: true`），`ready_at` 是锁空出的时刻加 `settle_secs`，从那时起 `can_claim` 为真。之后 15 秒（`ttl_s` 更短则取 `ttl_s`）内没有 `acquire` 也没有再 `enqueue` 就离队；冷却期间队首和别的等待者一样按 `ttl_s` 心跳。
- `lapsed_run`：这把锁上一个租约没有释放就过期时，是持有它的 run 的 ID，否则为 null，下一次授予时清除。那个 run 的 runner 已经不在或停住了，它的步骤有自己的进程组，可能还在运行。daemon 不检查进程，由等待者检查（[flow.md](flow.md)）。
- `dequeue`：离队，`dequeued` 说明它此前是否在队里。
- 过期：`active` 只看单调时钟（`Instant`，机器睡眠时不走），`suspended` 只看墙上时钟。过期项在下一次调用时清除。`active` 表项的 `expires_at` 是按当前墙上时间推算的估计值。
- 持久化：`<配置目录>/flow-locks.json`（`{v: 1, locks: [...]}`，不含 `held_ms`），在 `acquire`、`suspend`、`release`，以及改了 `ttl_s` 的 `renew` 时原子重写（临时文件 0600、fsync、rename、fsync 目录）；不改 `ttl_s` 的续租、`enqueue` 与 `dequeue` 只在内存里。写失败时这次调用返回 IO 错误，内存表恢复原状，锁没有授予或改动。
- 重启：读回文件。`active` 的租约从启动时刻起给一个完整的 `ttl_s`；`suspended` 的保持原来的墙上到期时间（至多启动时刻加 86400 秒），停机期间已过期的在第一次调用时清除，同样记为 `lapsed_run`。队列与 `lapsed_run` 不写文件。启动时锁文件已存在的 daemon，从第一次 `enqueue` 起 10 秒内不轮到任何人，让原来的等待者都回来，按 `queued_at_ms` 恢复次序。它不知道锁是何时释放的，冷却从启动时刻算起。
- 文件读不出、不是普通文件、超过 1 MiB、JSON 不合法、`v` 不认识，或任一表项不合法、重名、超过 64 项：daemon 不覆盖它，内存表为空，`flow_lock` 与 `flow_locks` 都返回 `Corrupt` / `flow_locks_unavailable`（`path`、`error`），并在 stderr 记一行。每次调用都重读文件，修好或删掉后即生效，不必重启。不能跳过坏的表项：被跳过的锁可能被授予另一个 run。

设计 §6.3 的 `diff --base` 在 publish 草案里没有对应函数。本方法只做 `diff_between`。`--base` 等 publish 补了函数再加参数，不加方法名。

```rust
// crates/strata-daemon/src/lib.rs —— 签名清单（不是实现）
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use strata_confirm::Confirmer;
use strata_deps::{InstallEnv, RepoWriteLock};
use strata_session::{BeforeCheckpoint, Sessions};
use strata_store::Store;
use strata_types::{Code, RepoId, RepoName, SessionId, StrataError};

pub type Result<T> = std::result::Result<T, StrataError>;

/// 写前等锁的上限。只用于这次调用还没写任何对外可见的东西时。
pub const LOCK_WAIT: Duration = Duration::from_secs(30);

/// `locks::BACKGROUND_HOLD_MAX`：后台持锁，以及做长活（移动、依赖 rollout、建 base、建会话）的持锁，
/// 到这个时长才算 `LongHold`（status-bar §3.1、§12.1）。测试经 `Locks::set_background_hold_max`（test-seams）改短。
pub const BACKGROUND_HOLD_MAX: Duration = Duration::from_secs(30 * 60);

/// 一行 JSON 的上限。超过 → Code::TooLarge。
pub const MAX_FRAME: usize = 16 * 1024 * 1024;

/// 全量对账与 gc 的间隔（design §6.2 交给构建者；初稿已定一小时）。
pub const RECONCILE_EVERY: Duration = Duration::from_secs(3600);

/// gc 的保留期（design §7 交给构建者）[我的决定 D5]。
pub const GC_KEEP: Duration = Duration::from_secs(14 * 24 * 3600);

/// D1 的系统部分。配置以后可以覆盖。
pub const DEFAULT_PATH: &str = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin";

/// D1。install 与 checks 的 PATH，也是 plist 里的 PATH：`<home>/.bun/bin:` 加 DEFAULT_PATH。
/// cli 的只读计算（toolchain 行）用同一条，按 `$HOME` 算 [实现时补的决定]。
pub fn install_path_for_home(home: &Path) -> String;

/// RPC 层的拒绝。不是 Code。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RpcReject {
    UnknownMethod,
    Failed,
}

/// 钉住的三个值。一个 repo 一行。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PinnedFlags {
    pub deploy_on_push: bool,
    pub confirm: bool,
    pub push: bool,
}

/// status / daemon_status 里 daemon 自己的告警。会话的告警仍用 session 的 `StatusWarning`，不在这里重定义。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DaemonWarning {
    /// 隔离区里的一条，或还没挪走的链接。
    Quarantine { path: PathBuf },
    /// attach 的 reason 是这两个之一。index 是 `<main>/.git/index`。
    AttachOutside { reason: String, index: PathBuf },
    /// 持锁过久（§5.2）。`origin`、`session` 是 status-bar §3.1 加的（`#[serde(default)]`，旧 daemon 的读作 None）；
    /// `session` 是持锁者的 subject（`locks::with_subject`），没有时是请求自己的会话。
    LongHold { repo: RepoName, method: String, since: SystemTime, origin: Option<Origin>, session: Option<SessionId> },
    /// publishes 里 phase = Unknown 的一行。不重放、不删除。`daemon_status` 每次从 store 现读，行一收就没有；
    /// `warning_times` 的 `raised_at` 是那次发布停下的时刻。
    UnknownPublish { id: u64 },
    /// 不再产生。启动时 Running 已改成 Unknown，按 UnknownPublish 报出。
    PublishRunning { id: u64 },
    /// 配置文件比钉住的值松，还没经 ConfigRelax 接受。
    ConfigRelaxPending { repo: RepoName },
    /// 重载失败；detail 是 StrataError，hash 是尝试读取的配置哈希（读取/哈希计算失败时可为空）。
    ConfigReloadFailed { reason: String, detail: serde_json::Value, hash: String },
    /// 被拒配置中必须重启才能应用的字段。
    ConfigRestartRequired { fields: Vec<String> },
    /// 保留的 catalog 超过 1000 个；只保留最新计数，owner 重启可释放。
    CatalogGrowth { generations: usize },
    /// Store::is_poisoned。
    StorePoisoned,
    /// quick_check 失败，或上一轮 gc 的 partial。
    VerifyFailed { message: String },
    /// 锚点事务比较并交换两次仍没写成。下次 fetch 再试。
    AnchorNotAdvanced { repo: RepoName },
    /// 周期 fetch 失败；按 repo 去重，成功后清除，保留上次成功时间。
    FetchFailed { repo: RepoName },
    /// 单独 `push`（或 restore）的推送结果不确定：暂存目录 `scene`（含 `push.json`）保留。review M6 [实现时补的决定]
    UnknownPush { repo: RepoName, commit: CommitOid, scene: PathBuf },
    /// 会话根下的发布暂存目录 `path`，而发布 `id` 已不在跑：它的结果曾经不确定，或目录没删掉。
    /// 行可能已收成 Done；目录里的 gitfile 通向主仓库。目录没了，告警就撤。
    PublishStagingLeft { id: u64, repo: RepoName, path: PathBuf },
    /// 启动时删掉的 `refs/strata/**/*.lock`（被杀的 ref 事务留下的）。review P1-5（D29）
    StaleRefLock { repo: RepoName, path: PathBuf },
}

/// 谁持着哪把锁。status 在持锁过久（§5.2）时带上；daemon_status 总是带上。
/// `session` 是持锁者的 subject（`locks::with_subject`），没有时是请求自己的会话。
/// `origin`、`elapsed_ms` 是 status-bar §3.1 加的（`#[serde(default)]`，旧 daemon 不带）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockHold {
    pub repo: RepoName,
    pub method: String,
    pub session: Option<SessionId>,
    pub since: SystemTime,
    pub origin: Option<Origin>,
    pub elapsed_ms: Option<u64>,
}

/// `locks::Origin`：持锁或活动为谁做。取锁线程上有请求作用域，或有 session 层的请求标签
/// （`new`/`add` 的分发线程），是 `Request`；否则是 daemon 自己的 `Background`。序列化为 "request" / "background"。
pub enum Origin { Request, Background }

/// `chain_resolve` 的选择。序列化为变体名。恰好一个，没有第四个。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChainChoice {
    /// 把 a..c 干净重放到 origin 的 tip 上。新链，a := o。不推送。
    AcceptOriginReplay,
    /// 丢掉 a..c：链与锚点都改到 o。不推送。
    AcceptOriginDrop,
    /// 把链原样推回去。只在 `is_ancestor(o, c)` 时推。不强推。
    Restore,
}

pub struct Daemon { /* 私有：Store、Sessions、Confirmer、每 repo 一个 Git、Tracker、钉住文件、告警 */ }

impl Daemon {
    /// 生产构造走 bin 的 main，不从库里直接弹框。测试用 `with_seams`。
    pub fn install_agent(bin: &Path) -> Result<PathBuf>;
    pub fn pinned(&self, repo: &RepoName) -> PinnedFlags;
    /// 启动时不清洁才由 main 调用；人要的那次由 daemon_status verify 调用。
    pub fn verify(&self) -> Result<()>;
}

/// 给 Sessions::open 的 BeforeCheckpoint。不进队列，不等 repo 锁，直接 overlay::checkpoint。
pub struct DaemonBefore { /* 私有 */ }

impl BeforeCheckpoint for DaemonBefore {
    fn checkpoint(
        &self,
        ws: &strata_overlay::WorkspaceRef<'_>,
        base: &strata_overlay::Base,
        reason: strata_types::CheckpointReason,
    ) -> Result<strata_overlay::Checkpointed>;
}

/// 给 deps 的写锁。不可重入。写前等 LOCK_WAIT，写后一直等（§5.2）。
pub struct RepoLocks { /* 私有 */ }

impl RepoWriteLock for RepoLocks {
    fn with_write(
        &self,
        repo: &RepoName,
        f: &mut dyn FnMut() -> Result<()>,
    ) -> Result<Result<()>>;
}
```

`BeforeCheckpoint::checkpoint` 在 `move_workspace` 已经持有队列和 repo 锁时被调用。实现不取这把锁、不排在它后面、不进队列。有 `Tracker` 就传 `Some`，daemon 启动后该工作区第一次扫描之前传 `None`。

launchd 的 plist 不进仓库，由 `install_agent` 写到 `~/Library/LaunchAgents/com.gwd.git-stratad.plist`。`ProgramArguments` 是调用时传来的 `bin` 的绝对路径。`StandardErrorPath` 与 `HOME` 都写成绝对路径（launchd 不展开 `~`）。内容：

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>com.gwd.git-stratad</string>
  <key>ProgramArguments</key>
  <array>
    <string>BIN</string>
  </array>
  <key>KeepAlive</key>
  <dict>
    <key>SuccessfulExit</key>
    <false/>
  </dict>
  <key>RunAtLoad</key>
  <true/>
  <key>LimitLoadToSessionType</key>
  <string>Aqua</string>
  <key>ExitTimeOut</key>
  <integer>900</integer>
  <key>ProcessType</key>
  <string>Interactive</string>
  <key>EnvironmentVariables</key>
  <dict>
    <key>PATH</key>
    <string>HOME/.bun/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin</string>
  </dict>
  <key>StandardErrorPath</key>
  <string>HOME/Library/Application Support/git-strata/daemon.err.log</string>
</dict>
</plist>
```

`LimitLoadToSessionType = Aqua` 是 confirm.md §5.2 第 3 步要的：不在图形会话里，LocalAuthentication 弹不出框。`KeepAlive.SuccessfulExit` 为 false，daemon 空闲时继续运行。退出码为 0 时 launchd 保持 job 已加载、未运行，非 0 退出可以触发重启。`RunAtLoad` 与 `ProcessType = Interactive` 是 [我的决定 D7]：前者让 bootstrap 之后就起来，后者让认证框画得出。`ExitTimeOut = 900`（`EXIT_TIMEOUT_SECS`）高于最长的有界 git 调用（attach 600 s），停机时 launchd 等在途的写做完再 SIGKILL（D29）。装上之后 `launchctl bootstrap gui/$UID <plist>`；卸下是 `bootout` 再删 plist。这是库函数，不是 RPC：daemon 没在跑时 cli 在本进程调它。

`strata_confirm::TEST_SEAMS == true` 时 main 拒绝启动，不听 socket，不弹框（confirm.md C8）。

## 4. 数据与不变量

配置目录 `~/Library/Application Support/git-strata/`（design §7 的裁定，不是 design 里旧的 `strata/`）。本模块拥有的文件：

| 文件 | 内容 | 谁写 |
| --- | --- | --- |
| `daemon.sock` | unix socket，`0600` | 听之前 bind；停机时 unlink |
| `daemon.lock` | `flock` 独占，`O_CLOEXEC` | 第二个进程拿不到就退出，不听 socket |
| `pins.json` | 每个 `RepoName` 的 `PinnedFlags` | 见下。不在 store 里 |
| `daemon.err.log` | stderr | launchd |

`pins.json` 是 UTF-8 JSON：`{ "repos": { "<RepoName>": { "deploy_on_push": bool, "confirm": bool, "push": bool, "sync_deps": "apply|confirm", "regenerable": [...] } } }`（`sync_deps` 总是写回，`regenerable` 只在非空时写回）。没有钉的 repo（没有这个文件、文件里没有这个名字：新加的或改了名的 repo）钉成配置的值但 `confirm = true`、`sync_deps = "confirm"`（`confirm_flow::unpinned`）：缺钉就是"要确认"，删掉 `pins.json` 或给 repo 改名都不会调松；配置里的 `confirm = false` 显示为待定的调松，要人发 `config_relax`（D26）。之后：

- 调紧立即生效并写回，不要凭据：`deploy_on_push` false→true，`confirm` false→true，`push` true→false。
- 调松不生效：`deploy_on_push` true→false，`confirm` true→false，`push` false→true。[实现时补的决定]（2026-10-26，peilin："将api 也改为不用确认"）：`confirm_flow::needs_confirm` 只看钉住的 `confirm`；`deploy_on_push` 仍按调紧/调松规则钉住，但只是信息，不单独要求确认。有效值仍是钉住的那份。status 带 `ConfigRelaxPending`。文件变了不弹框，启动、重载、KeepAlive 重启都不弹。要生效必须人发 `config_relax`（§5.5）。

不变量：

| 编号 | 内容 | design §9 |
| --- | --- | --- |
| I1 | 一台机器一个进程。锁文件被占时第二个进程以 `Exists` 退出（`detail.reason = "daemon_running"`）。`Busy` 用于写前等待和配置 fence 的 `pins_tightened` 拒绝 | §5 |
| I2 | 每 repo 一把写锁，不可重入。先到先得。写前等 `LOCK_WAIT`，超时 `Busy`，什么都没写。写后的普通锁等待一直等到拿到；配置收紧是例外：每次 take/wake/grant 都可返回 `Busy pins_tightened`，调用不重试。已落地 publish 的 rebase 记 Deferred，publish 行仍为 Done。new-lock（2026-11-25）：每次放 repo 写锁时，放锁的线程还持着锁，就把默认分支的三个 ref（`refs/strata/remotes/origin/<b>`、`refs/strata/publish/<b>`、`refs/strata/anchor/<b>`）记成这个 repo 的释放点快照；`new`/`add` 的头一步按它算 tip，不排锁（见 new-lock 节） | §8、不变量 6 |
| I3 | 每会话一条队列，先到先得，不可重入。同一会话的 checkpoint、restore、`rm`、`move_workspace`、`resolve_failed_move` 串行。持有者不取消，后来的排队；每次 take/wake/grant 重新检查会话成员，过时的配置代以 `Busy pins_tightened` 拒绝 | §8 |
| I4 | 建造锁 → 会话队列（`SessionId` 升序）→ repo 写锁（一次只拿一个 repo 的）。持有队列或 repo 锁时不等建造锁。reload/relax 的 committer 只能在未持有建造锁、队列或 repo 锁时取得；committer 内不等待这些锁，也不等待凭据或网络 | — |
| I5 | status、grep、files、diff、deps_list、publish_plan、daemon_status 不排队，不等写锁 | §8 |
| I6 | 启动时把残留的 `PublishPhase::Running` 改成 `Unknown`（store 允许这条边），然后由 `status` 和 `daemon_status` 报出。不重放、不删除、不调用 `git push`。留下 Running 不是不变量 6 的不确定状态 | 不变量 6 |
| I7 | 凭据不出进程。RPC 参数里没有能代表「已确认」的字段。action 由 daemon 从请求推出，不采用客户端传来的 | 不变量 7 |
| I8 | 不持 `Tracker` 去等队列或锁。回调线程只调 `Inbox::note` | — |
| I9 | 影子仓库上不跑 `git gc`、`git worktree prune`、`git commit`。`worktrees` 或 `worktrees/<n>` 不是目录时，也不把任何 git 子进程的 git-dir 或 cwd 指到那个影子仓库 | 不变量 2 |
| I10 | 主 checkout 的 index 不被 daemon 改。attach 告警只报告 | 不变量 2 |
| I11 | 请求处理器返回、返回错误或 panic 之后，写锁与队列都已释放（Drop）。锁中毒不把后来的请求卡成 `Busy`：清掉中毒，继续服务 | §8 |
| I12 | 小时对账与 gc 与请求共用同一把 repo 锁和同一条会话队列，不另开一套 | §6.2 |

可见的写沿用 Addendum 3 的定义：工作区、活的 gitfile、别人的 store 行、ref、主 checkout、主对象库。`create_session` 是 `new` 的第一次。publish 的第一次不可收回的写是 `commit_tree` 把对象写进主对象库（publish.md @df9f069 §5.2 第 6 步），不是 daemon 自己的 `update_ref`。restore 的第一次是 `mkdir` 那个暂存目录加 `plan.json`（BeforeRestore 不算，Addendum 5 细化 3）。缓存填充（基线 generation、封存的依赖集、blob）不算。锚点的比较并交换一旦调用，这次命令后面的失败是 `Unknown`，不是 `InvalidInput`，也不是「`Conflict` 且 ref 没变」。

panic：写前 → 该请求 RPC `Failed`，进程继续。写后 → 对该请求答 `Unknown`，现场留下，status 报出。两种都释放锁。

Main-sync pins add `PinnedFlags.sync_deps: Option<SyncDeps>` with serde default
and no skip-on-serialize. For an existing entry, None becomes the configured
value and is written back at startup. No entry/file pins Confirm; malformed
files fail startup. Apply → Confirm tightens; Confirm → Apply needs `config_relax`
and appears as `ConfigRelaxPending` until accepted. `needs_confirm` continues to
look only at publish's `confirm` flag. `Core::effective_sync_deps(repo)` reads the
current pin, including a relaxation accepted after startup, and defaults to
Confirm for an unknown repo. The startup config also receives the effective
value; workers should use the accessor for subsequent passes.

## 5. 流程与算法

### 5.1 启动

顺序固定。初稿的四步都在，前面加上还没碰 store 的检查。

1. `TEST_SEAMS` 为真 → 拒绝启动。
2. `flock` `daemon.lock`。拿不到 → stdout 一行 `Exists`（I1），退出，不 bind。
3. 读 `config.toml`，`Config::parse` 再 `validate`。TOML 失败是 `InvalidInput`，`detail.rule = "toml"`，`message` 键是 toml 的原话。`validate` 报文件顺序里的第一条，daemon 不带着部分配置往下走。
4. 每个 `path` 必须存在且等于它的 realpath（绝对、无尾斜杠、无符号链接分量）。否则 `InvalidInput`，detail 里写出 realpath。通过之后路径原样往下传。
5. 读 `pins.json`，按 §4 调紧或记下待定的调松。
6. `Store::open(paths.store(), checkouts)`，`checkouts` 是配置里的主 checkout。它自己看 `store/clean-shutdown`：标记不在就跑 `quick_check`，不是 `ok` 则返回 `Corrupt`。daemon 不另跑，返回 `Corrupt` 就不听 socket。不建 `daemon.clean`。
7. 每个 repo `Git::open(主 checkout)`。`repo_id` 撞车 → `NameTaken`，不听 socket。
8. `Sessions::open` 一次。之后不再开。
9. `session::recover`。gc 要在它之后，但不在启动里跑：一个 repo 的 gc 可能要几分钟。开始听之后马上做（§5.9 的「启动后的第一次 gc」）。
10. `open_publishes`：每一行 `PublishPhase::Running` 用 `set_publish_phase(id, Running, Unknown, None, now)` 改成 `Unknown`。然后逐个 repo 先结算严格计划留下的认领（publish.md「Claims」），再用本地的跟踪 ref 核对其余的 `Unknown` 行（publish.md §6，不联网，只能证明落地）；剩下的由 `daemon_status` 从 store 报出。再看一遍没移除的会话的根目录，把发布已不在跑的 `.strata-publish-<repo>-<id>` 报成 `PublishStagingLeft`。不调用 `git push`，不重放。
11. 隔离区非空，或 `worktrees` 不是目录 → `Quarantine` 告警，stderr 一行。
12. 然后才 bind socket、听。
13. 对已有的、tracked 的工作区 `Tracker::new(root, DEFAULT_DIRTY_CAPACITY)` 再 `watch`。

听 socket 之前不接受请求。小时计时从开始听算起。

#### 5.1a 等 store

第 3–7 步遇到 I/O 错误（`detail` 带 `errno`/`io_kind`/`io`，例如 macOS TCC 还没放行可移动卷时的 `EINTR`、`EPERM`/`EACCES`），daemon 不退出，在进程内重试：间隔 1 s 起翻倍，封顶 60 s。不退出是为了不让 launchd 的 `KeepAlive` 变成每几秒一次的重启循环（每次重启又去撞 TCC）。

- `daemon.lock` 在整个等待期间一直持有。
- 日志：第一次出错写一行（带错误原文、第几次、多久后重试）；之后只在错误变了，或每 10 分钟提醒一次时再写。成功时写一行 `store available after N attempts`。
- 第一次尝试**之前**就 bind socket（review P1-6，D30；原来第一次出错才 bind，第一次尝试卡在系统调用里时 socket 没人答）。等待期间每个请求都回 `Busy`，带 `since`、`attempts`，失败过还带 `last_error`、`last_error_at`。同一个 listener 之后交给正式的 accept 循环。
- `detail.reason`（与 `detail.state` 同值）：一次尝试失败后是 `"store_unavailable"`，带 `next_retry_in_ms`。还没失败过，或有一次尝试已经越过 `opening_store` 阶段（见下），就是 `"starting"`，直到开始听；它不带 `next_retry_in_ms`。越过之后再失败，又回到 `"store_unavailable"`。
- `SIGTERM`/`SIGINT` 立即结束两次尝试之间的等待。一次尝试成功之后，以及第 8–11 步的各阶段之间，也检查它，收到就不再往下做。两种情况都在 `last_shutdown.json` 记下 `sigterm`，删 socket，退出 0。阶段内部不能中断：正在跑的一次尝试（含 `quick_check` 和 schema 迁移）、整个 `recover`、第 10 步里一个 repo 的核对，都要先做完。
- 配置错误、`Corrupt`、`NameTaken` 等非 I/O 错误照旧：stdout 一行，退出。
- 单个文件系统调用遇到 `EINTR` 先就地重试几次（`strata_apfs::retry_eintr`，5 次），仍失败才进上面的等待。

`"starting"` 的回答带 `detail.startup_progress`，说明启动进行到哪里。它只在内存里。0.3.14 及更早的 daemon 没有这个字段。

| 字段 | 含义 |
|---|---|
| `stage` | 阶段，见下表 |
| `label` | 阶段的英文标题，给人看，可能改写 |
| `current`、`total` | 做完的项数与总项数；没有计数时不出现 |
| `percent` | `current / total` 的整数百分比；没有计数时不出现 |
| `detail` | 可选。前四个阶段是 `store.db` 的大小（如 `2.3 GiB store.db`）；按 repo 计数时是正在处理的 repo |
| `elapsed_ms` | 启动已用的毫秒数。失败过的，从回到 `"starting"` 时重新算 |
| `indeterminate` | 没有计数时为 `true` |

| `stage` | 在做什么 | 计数 |
|---|---|---|
| `opening_store` | 打开 `store.db` | 无 |
| `checking_schema` | 核对 schema | 无 |
| `quick_check` | 没有 `store/clean-shutdown`，或要迁移 schema | 无 |
| `migrating` | 备份 `store.db`，迁移 schema | 无 |
| `opening_repos` | 第 7 步。之后清理过期 ref 锁和第 8 步，不计数 | repo |
| `scanning_sessions` | 第 9 步的 `recover`。只有它的第 1 步计数 | 会话 |
| `reconciling` | 第 10 步的 tracking ref 核对。之后找遗留的发布暂存目录、重建 `rebase_pending`，不计数 | repo |
| `ready` | 第 8–11 步做完，马上开始听 | 1 / 1 |

计数在处理每一项之前报告，所以只有 `ready` 会到 100%。

### 5.2 等锁

每个 RPC 一个线程局部 `visible: bool`，初值 false。

- 该线程上第一次 `with_write`，以及第一次占队列，在 `visible` 为 false 时最多等 `LOCK_WAIT`。超时 → `Busy`，回调没跑，队列没占上。
- 同一 RPC 里之后的 `with_write` 和占队列，或者 `visible` 已是 true，一直等到拿到。status 在持锁过久时写 `LongHold`：该 repo 上正在做长活（移动工作区、依赖 rollout、建 base，或持锁的那个请求自己在建含该 repo 的会话，按请求 id 对应）时，看这件长活当前一步做了多久（这一步若在拿锁之前就开始了，只从拿锁时算起），超过 `BACKGROUND_HOLD_MAX`（30 分钟）才写；其余后台持锁超过 `BACKGROUND_HOLD_MAX` 才写；其余请求的持锁（含 `publish`、`push`）超过 `LOCK_WAIT`（30 秒）就写，与原来一样。
- daemon 在调用会写的函数之前把 `visible` 设上的时机：`session::new` 返回之后（它内部的第一次 `with_write` 在 `create_session` 之前，之后的由「第二次 with_write」这条盖住）。`publish::publish` 自己经 `PublishLocks::with_repo` 拿锁，第一次在 `commit_tree` 之前，放开后再拿的那次已经写过，不等待被 30 秒截断。restore 由 overlay 自己写，daemon 在调用 `restore` 之前已经占上队列，调用期间不再等锁。

前提 [我的决定 D8]：一次 RPC 的第一次 `with_write` 发生在这次 RPC 的第一次可见的写之前。`new` 的 fetch 在 `create_session` 之前取锁，符合。`move_workspace` 由调用方已经持锁再调，它自己不再 `with_write`，符合。若邻居打破这个前提，走 §2 的上游要求，不在这里猜。

队列与锁都是 Drop 释放。panic 也释放（I11）。先到先得：等待队列按到达顺序，不是按线程号。

`publishing` 旗标（按会话）不是锁。`rm` 看见它就等，自己不持有队列、repo 锁或建造锁。checkpoint 在 `publish::publish` 放开队列去 `ensure` 的那段不等它（D14，不重开）。

### 5.3 请求

1. 读一行。对不上方法 → `UnknownMethod`。参数坏 → `Failed`。超帧 → `TooLarge`。
2. 只读方法直接跑，不占队列，不等写锁。写锁被占住时，`status` 在 1 秒内返回。
3. 写方法先做不需要确认就能下的具名拒绝（会话没有、ticket 有歧义、提议不是 Pending）。注定失败的不弹框（confirm.md §5.1 第 2 步）。
4. 要确认的：cli 应已做 `require_tty`。daemon 不查 TTY，也不相信参数里的任何「已确认」。推出 `Action`，在阻塞线程上 `require` 再立刻 `validate`。此时不持有队列或 repo 锁。框开着时第二个 `require` 由 confirm 以 `NotConfirmed`（`prompt_in_progress`）拒绝。核销之后这次确认就用掉了：后面 `Busy`、`OpenFiles`、被取代，人都要重新发命令、重新认证。
5. 要建造的，在占队列之前做完，或先放开队列和 repo 锁再做。`publish` 的这段由 `publish::publish` 自己排（§5.6），daemon 不重写。
6. 占队列（要几个会话就按 `SessionId` 升序全占上，再往下），再拿 repo 锁。持锁时不等队列。`chain_resolve` 不占会话队列，只拿该 repo 的写锁。`resolve_move` 占队列，不由 daemon 拿 repo 锁。
7. 拿到锁之后按锁里重新解析出的请求再推一次 `Action`，与 `token.action` 比。不同 → `NotConfirmed`，什么都不做（confirm.md D2）。`remove` 与 `new` 自己取锁，daemon 不持锁去调它们，所以这两条的 D2 在调用前做一次，锁内的 action 核对由 `remove` 自己做（它按值收凭据）。选择器在 `remove` 取锁之后又变的窗口，本文不另开锁去堵：堵了就与 `remove` 的取锁重入 [我的决定 D9]。
8. 调上游。回答一行 JSON。连接已断：不重放。结果留在 store 里，status 看得到。

`deps_approve` 与 `push`，以及 `rm` 且 `discard`，以及 `chain_resolve` 的 `Restore` 在仓库要确认时：都走第 4 步。初稿点了前两个；`rm --discard` 是 types.md 的第三种 `Action`，同一条顺序。`Restore` 用已有的 `PushDeploy`，不新造 `Action`。`resolve_move` 与接受 origin 不走第 4 步。

### 5.4 status 与 daemon_status

`status` 不排队，不等写锁。读到的可以与持锁者交错，这是裁定要的，不是漏了锁。

组装：`session::status`（或 `all`）的 `SessionStatus`，加上 `overlay::compute` 在读时算出的 `changed`（session §2 第 5 条，daemon 照做）、`Tracker::warnings`、`leftovers`、`deps::attempts`、`open_proposals`、每个 repo 的 `publish_chain`（Rewound / Diverged 时带上 a..c；只在 `chains: true` 时算，否则回复里**没有** `chains` 键，不是 `{}`——缺键是「没算」，`{}` 是「算了但没有」。status-perf D2：CLI 从不发 `chains`；GUI 只在会话详情里发。旧 daemon 不认识 `chains`，以 RPC `Failed`「unknown field `chains`」拒绝，GUI 见到这一种拒绝就去掉它重发一次）。健康 `Unknown` 的工作区带上两个选择：`Abandon` 与 `Accept`，不执行。`OldTreeKept.holders` 原样带上。restore 暂存目录非空时，session 的 `RestoreScene` 已经含 `plan.json` 的路径，不另造。

再加上 §3 的 `DaemonWarning`：隔离、attach、过久的 `LongHold`（§5.2 的门槛）、`UnknownPublish`、`PublishStagingLeft`、`PublishRunning`、`ConfigRelaxPending`、`ConfigReloadFailed`、`ConfigRestartRequired`、`CatalogGrowth`、`StorePoisoned`。没到门槛的持锁不进 `status`（进 `daemon_status` 的 `holds`）。重载成功（含 unchanged）清除 `ConfigReloadFailed` 与 `ConfigRestartRequired`；`CatalogGrowth` 保留最新计数，只提示一次。

`ObserveFailed` 不在 `DaemonWarning` 里重定义。它是 `NewWarning` 或这次 RPC 的 `data.warnings`。

`daemon_status` 同样不等锁。总是列出当前持锁者与队列里在等的人。回复总带 `features`（`strata_daemon::FEATURES`）：这个 daemon 接受的、旧 daemon 没有的请求扩展，现在是 `["new.agent", "session.mark", "publish.auto_close", "session.ports", "status.upstream", "sync", "client.timeout", "old_tree.yield", "sync.cwd_guard", "deps.cwd_guard", "publish.message", "new.base", "rebase.quiet_scope", "config.reload", "daemon_status.activity", "daemon_status.volume_name", "daemon.drain", "new.fetch_skip", "envelope.client", "daemon.handover", "daemon.seal_check", "du.checkouts", "daemon.socket_activation", "daemon.hold_exit", "daemon.drain_prepare", "envelope.request_id", "gc.purge", "daemon.cdhash", "daemon_status.progress", "du.cancel", "daemon.cdhash_running", "du.measured_private", "daemon.request_stop", "webhook.emit", "flow.lock", "new.no_seed_caches", "flow.queue", "store.archive", "daemon_status.store_writer", "du.trash_on_request", "session.history", "daemon_status.stages", "snapshot", "publish.strict_plan", "session.fork", "session.compare", "session.merge", "daemon_status.catch_up", "daemon_status.webhooks", "daemon_status.runs", "gc.guarded", "publish.validate_group", "memory.read.v1", "memory.strict.v1", "webhook.flow_diagnostics"]`（D38、D39；`daemon.drain` 见 §5.9，`status.upstream` 与 `sync` 见 main-sync，`config.reload` 见 Config catalog and reload，`new.fetch_skip` 见 new-lock 节）；没有这个键的 daemon 一个也不支持。`daemon_status.activity` 与 `daemon_status.volume_name` 表示回复能力：前者表示这个 daemon 的 `daemon_status` 带状态栏字段，后者表示其中的 `volume` 还带 `path`、`mount`、`name`，见 Status bar fields。`verify: true` 时调 `Store::quick_check`，这就是裁定要本文点名的那次校验命令：冻结表里没有 `verify` 方法，所以它是这个已有方法的参数 [我的决定 D10]。

stderr 只为给人看的告警打一行：隔离、attach 越界、第一次看见某个影子仓库的 `PrePushGuardDisabled`。同一条不重复打。这些警告 JSON 里都有，不靠人去翻日志；R2 activity-scope 的 once-per-repo 日志提示是下文注明的例外。另有一类带时刻的行只记后台工作，不是告警：每次 gc 与归档的结果，以及占着 store 写连接过久的写，见 Store writer and pass log。

### 5.5 各方法

**`new`**：先校验 `agent`（D38），再不持锁地调 `Sessions::new_as`。它自己 fetch、取锁、`ensure`、`observe_main`。返回的 `warnings` 里有 `ObserveFailed` 时，daemon 对该 repo 再 `observe_main` 一次。再失败仍是警告，`new` 已经成功的不改成失败。然后 §5.7。

**`checkpoint`**：先等队列，等到了再借 `Tracker`。等的时候不持有 `Tracker`。同一会话已有 checkpoint 在跑：排队，不取消，两个都做完，顺序与到达一致。同一 `ToolCall.id` 已经记过：返回那一条，不再写。路径非空 → `Inbox::hint` 再 `flush` 再 `checkpoint(Some(tracker))`。路径空且 reason 是 `ToolCall` → `require_full` 再 `flush` 再 checkpoint。`Manual` 与 `Before*` 用 Tracker 的冷扫（有 Tracker 时），不依赖事件。不拿 repo 写锁。钩子等这次 checkpoint 做完再回答，不先应答 [我的决定 D11]：先应答的话，下一次调用的早期写入会混进这一次。代价是没有路径清单的 ToolCall 在 tool 的树上大约 0.20 秒，超出 design §8 的 200 ms；这是给阶段结束时告诉用户的，不是 daemon 能靠少扫修掉的。

**`restore`**：占该会话的队列，不拿 repo 写锁（Addendum 5）。调 `overlay::restore`。它自己记 `BeforeRestore`。

**`grep` / `files`**：不排队。视图没有就 `search::attach`（缓存填充）。零命中是空列表，不是 `NoMatch`。未知视图 → `NoSuchView`。

实现（review M2）：`OverlaySource::last` 不把 Tracker 上次缓存的 overlay 原样交出去，那是上次 checkpoint 时的样子，之后新建、删除、改名的文件和改过的忽略规则都看不到。每次 attach 时：会话队列此刻空闲（`Locks::try_session`，不等、不排队，仍守 I5）就借出 Tracker 跑 `compute(.., None)`，走全树但缓存让没变的文件不重读，不写 Store 也不写工作区，不依赖 FSEvents 已经送到（flush 不是屏障）；队列被别的请求占着就冷算一次 `reconcile_full`（只读）。都失败才是 None，按 search §5 当 `overlay_not_ready`。下一次 checkpoint 仍和 Store 里最新的 checkpoint 行比，所以搜索刷新缓存不会让 checkpoint 漏记 [实现时补的决定]。

**`diff`**：不排队。`publish::diff_between`。

**`deps_list`**：不排队。`open_proposals`。 Each proposal carries `mode: "apply" | "confirm"`,
the repo's effective pinned sync dependency mode; GUI and tray read this field even if no affected
workspace reports upstream data. Pending proposals may also carry additive
`changes: {summary, packages, truncated, since?}` from `strata_deps::changes`. Enrichment failure
omits `changes` from that reply; proposal state and `mode` are unchanged. Each summary call waits
up to 200 ms for a single worker with a separate 5 s budget. The worker may finish after the
response timeout and populate the blob cache for a later poll (see deps.md §5.13a).
New proposals record `from_head`, and `changes_base` diffs from that head. Missing baselines can
occur in pre-v4 rows and v4/v5 rows written before the constructor fixes; target-only copies can
preserve a missing value. Those rows use the oldest affected session workspace head (the same
tracked / different deps-set predicate as `ws.pending`), labelled `changes.since = "session_base"`.
One shared 16-unit budget covers the entire `deps_list` call: one unit per legacy proposal and
per eligible workspace inspected. Exhaustion omits that proposal's enrichment instead of using
a partially selected baseline; proposals with `from_head` bypass this budget. This caps work
counts, not the wall-clock duration of an individual Git ancestry call. Reads do not request
confirmation, build deps, or acquire a repo write lock.

Upstream status has a separate last-good summary cache keyed by
`(session, workspace BaseGen, generation, proposal id)`. Only a successful full read replaces
that exact key's summary; busy, error and timeout results retain it. Cached reads reuse it,
and a different key cannot inherit it. With no matching cached value, the summary is omitted.

**`publish_plan`**：不排队。`publish` 开头那一步重跑过滤（`rerun_plan`，即 D22 的按选择子、按内容判定）原样跑一遍，返回还要提交的仓库与 `already_published`（review-2 N2）[实现时补的决定]。需要抓取来更新私有跟踪 refs 时，先登记为在途写入，再试取 repo 锁。租约生效时，需抓取的预览返回 `Busy draining`，命中缓存的预览可以继续。

**`deps_propose`**：锁外 `drift`，没有漂移不必提议。有则锁外 `build`。然后占 repo 锁（写前 30 秒）调 `propose`。`switch` 为真：先锁外 `ensure_base_for`，再占该会话队列、拿锁、`plan_switch` 与 `move_workspace`。建造都在占队列之前。写入无 target 的 draft（有 origin）时，`record_proposal` 在同一事务里读 origin 的 lifecycle：`removing` → `InvalidInput`（`reason: "lifecycle"`），`removed` → `NoSuchSession`；不另加锁或队列，建造仍在占锁之前，插入只占 repo 锁。正在关闭或 `rm` 中的过期 `deps propose` 被告知真相，而不是写入无人会看到的行。

**`deps_approve`**：按 deps.md §5.12。不是 Pending → `NoSuchProposal`，不弹框。弹框在占队列之前，action 是 `DepsApprove { proposal }`。锁外 `ensure_target`；`Target::Replaced` 则什么都不移动，把替换提议的 id 交人，批准它是一次新的确认。Ready 时锁外备好基线 generation。然后按 `SessionId` 升序占齐候选会话的队列，再拿 repo 锁。锁里再 `get_proposal`：已被取代 → `NoSuchProposal`，`detail.state` 指向替换的那条，不自动批准。`P.head` 不是 `main_tip` → `HeadMoved`（reason `main_moved`），什么都没写，放开之后 `observe_main`，把现状交人重新确认。然后 `plan_rollout`，对每个 Move 调 `move_workspace`（调用方已持锁），再 `record_rollout`。某个会话 `OpenFiles` 是 data 里的一条，不是整次失败。冷装在队列和锁之外，所以 ToolCall 不等这次冷装。移动阶段持着队列，ToolCall 等移动做完，不等待被取消。

**`publish`**：见 §5.6。

**`push`**：按钉住的值要确认才弹框，action 是 `PushDeploy { repo, branch, url }`，`url` 是弹框前读的 origin 推送 URL（D35）。核对的链顶是 cli 展示给人、随请求发来的 `shown`，不是 daemon 自己在弹框前读的那个（D21）。不占会话队列（不碰工作区）。拿 repo 锁。锁里再对 action，并核对链顶没变、origin 推送 URL 仍是 `url`（不同 → `NotConfirmed`，`remote_changed`，D35）；变了 → `NotConfirmed`，不推，人重新确认（confirm.md §5.1 末尾交给本文的缺口）。然后 `publish::push`。`PushOutcome::Pushed` 之后，若 `publish::push` 还没把链和锚点写成那个 commit，daemon 在同一把锁里调用 publish.md @df9f069 §2 第 3 条的那一次 ref 事务，把两者一起设上。不拆成两次 `update_ref`。放开之后 §5.7。

我在已有确认和目标检查通过后、建暂存目录前识别 `Equal`。无需确认时，我先 fetch。
我保留旧客户端识别的 `NoCommit` 和 `detail.state: "Equal"`，并在 `detail.chain_top`
里附上这次比较的链顶。我不发起 Git 推送，不把这次检查算作 `Pushed`，也不触发
推送后的自动关闭。[新 CLI 将该结果显示为成功的空操作](../upgrade-wire.md#equal-push)。

实现（review M6）：单独 `push` 与 restore 的暂存目录 `<root>/daemon/push/<pid>-<ns>/` 在导出之前先写 `push.json`（`repo`、`commit`），作为这次尝试的持久记录。（review P1-13，D34：先写临时文件、F_FULLFSYNC、改名，再 F_FULLFSYNC 暂存目录和 `daemon/push/`；任何一步失败就删目录、报错、不推送。）结果确定（`Pushed`、`PushRefused` 等）就删掉目录；结果不确定（`Unknown`）就保留目录，告警 `UnknownPush { repo, commit, scene }`，错误的 `detail.scene` 给出路径；重启时扫描这些目录再报一次。不重推。之后同一 repo 一次确定的 `Pushed`，其 commit 包含现场的 commit 时，现场算结清，删目录、撤告警。（review-2 N4）[实现时补的决定] `push.json` 另记 `remote`（`origin`）和 `branch`；只有同一 repo、同一 remote、同一 branch 的确定 `Pushed`（单独 `push`，以及 restore 成功的推送）才结清，且其 commit 须包含现场的 commit。别的分支的现场、以及 N4 之前写的、没有 remote / branch 的记录不自动结清，留给人处理。（review-3 R4）[实现时补的决定] `push.json` 再记仓库身份 `repo_id`（主 checkout common dir 的 realpath，`Git::repo_id`）与推送目的地 `push_url`（推送之前经 gitio `push_url("origin")` 读的，只读本地 config；读不到记 null）。结清要求：这次确定的 `Pushed` 推送之前读到的 `repo_id`、`push_url`，在推送之后重读仍相同，且与现场记录的两项逐字节相等，再加上同一 repo 名、remote、branch 与包含关系。所以 origin 的推送地址在一次不确定的推送之后被改到别的远端，推到新地址的确定推送不结清旧现场；同名而 common dir 不同的仓库也不结清；R4 之前写的、没有这两项的记录不自动结清。地址按字符串比，同一远端的两种写法（别名、`insteadOf` 改写前后）算不同，宁可留着给人处理。（review-4 F1）[实现时补的决定] 推送本身就推到现场记下的那个 `push_url`：单独 `push` 经 publish 的 `push_to`、restore 经 gitio 的 `push_recorded_to`，gitio 不再重读 config。所以记录里的地址就是这次推送实际去的地址，即使 origin 的推送地址在读之后、推之前被改（A→B），或推完又改回（B→A）。结清因此不再在推送之后重读 config 比较：确定的 `Pushed` 就落在记下的地址上，只要求现场的 `repo_id`、`push_url` 与之逐字节相等。读不到推送地址（记 null）时照旧由 gitio 自己读，这种推送不结清任何现场。（review-5 N1）[实现时补的决定] git 对命令行给的地址还会再套 `insteadOf` 改写，所以 gitio 把地址钉住（恒等改写规则；赢不了的 config 在发送前以 `InvalidInput` `url-rewritten` / `url-is-remote-name` 拒绝，见 gitio.md §5.11 第 3 步）。推送之后的核对恢复为兜底：重读的 `PushDest` 须仍等于推送之前的，且 `Git::push_url_exact(push_url)` 仍为真，否则不结清任何现场（保留、照报，留给人处理）。（review-6 漏洞 1）记下的 `push_url` 是裸名、而 common dir 下有老式 `remotes/<名>` / `branches/<名>` 文件时，git 会把它当 remote 名推到文件里的地址；gitio 同样以 `url-is-remote-name` 拒绝，`push_url_exact` 为 false。所以 A→B→A 仍结清 A 的现场（推完已改回 A），推送期间改成 B 或加了改写规则就不结清。（review-6 漏洞 2，D25）[实现时补的决定] gitio 的发送前检查与推送是两个 git 进程，检查之后加、推完又删的改写规则，推后核对查不出来；所以 gitio 让推送进程自己核对它真正要去的地址（守卫 `pre-push`，gitio.md §5.11 第 3 步），不等于记下的 `push_url` 就什么都不发，返回 `InvalidInput`（`url-rewritten`）。单独 `push` 与 restore 因此不会推到 B，旧的 A 现场不被结清。store 的 open 因此把 `daemon` 列为 root 里允许的名字（store.md §5.1 第 3 步）。[实现时补的决定]

**`assign`**：先占被点名会话的队列，再拿该 repo 的写锁，调 `publish::assign`。不确认，不推送。

**`rm`**：`discard` 为真则先弹框，action `RemoveDiscard { session }`，不持队列和锁。然后占该会话的队列。不持 repo 锁地调 `session::remove`（它自己取锁）。`publishing` 为真时先等旗标，不等的时候不持别的锁。进行中的 checkpoint 不取消：队列让 `rm` 排在它后面。

实现（review M5）：`rm` 和 `resolve_move` 都走 `resolve::with_queue_not_publishing`：先不持任何队列和锁地等旗标，再占队列，在队列里再查一次旗标；又为真（publish 正在提交后的无锁间隙，如逐会话 rebase 之间）就交还队列重新等。整段等待合起来以一个锁等待为上限，超时 `Busy`（`reason: "publishing"`），什么都不写。[实现时补的决定]

（review-2 N5）“整段”是一个绝对截止时刻（开始 + 锁等待），每一轮的旗标等待和每一次占队列共用它（`Locks::with_sessions_until`：这一调用里的每次占用都以截止时刻为界，不只是请求的第一次；已有可见写之后照旧不设界）。之前第二轮占队列不设界，可能无限等。在旗标等待里到期是 `Busy` `publishing`；在占队列时到期是 `Busy` `lock_wait`（带持有者）。都不写任何东西。[实现时补的决定]

（review-3 R5）拿到队列位置之后、`f` 开始之前再看一次截止时刻：旗标恰好在最后一次轮询（已过期）时清掉，或者过期后以零时长拿到空闲队列，都不再让 `f` 晚开始，而是 `Busy` `lock_wait`（`deadline: true`），什么都不写。`f` 一旦开始就不再设界。零时长的 try-lock 语义（`try_session`）不变。[实现时补的决定]

**`gc`**：一个 repo 一把锁，调用方持有，调 `gc_repo(repo, GC_KEEP)`。`repo` 为 null 则按 `RepoName` 升序逐个。写前等锁；超时跳过这个 repo，记进 `daemon_status`，不让整次失败。不占会话队列，不等建造锁。`repo` 为 null 时，逐个 repo 做完之后再调 `Store::gc_trash(extra)`（store.md §5.11a），回复的 `trash` 是它的 `TrashReport`。`extra` 是 store 没有行的、git 链接点名的路径：每个影子仓库（`sessions/.repos/<sid>/<repo>.git`）与每个配置仓库的 `.git` 的 `objects/info/alternates` 各行、`commondir`、`worktrees/*/gitdir` 与 `worktrees/*/commondir`。对账循环与启动不调 `gc_trash`：清空 trash 只在人（或被要求的 agent）跑 `git-strata gc` 时发生 [实现时补的决定]（2026-10-26）。参数另有 `store` 与 `dry_run`（都缺省 false，D33）：`store` 时 repo 必须为 null（否则 `InvalidInput`，`reason = "store_with_repo"`），逐个 repo 做完之后调 `Store::gc_with(STORE_GC_KEEP, extra)`（30 天；它的 trash 步与 `gc_trash` 同样保护），不再单独调 `gc_trash`，回复多一个 `store`（`GcReport`，`trash` 为 null）；`dry_run` 只能和 `store` 一起（否则 `InvalidInput`，`reason = "dry_run_without_store"`），只调 `Store::gc_preview` 回 `{ dry_run: true, preview }`，不拿锁、不写任何东西。此前没有任何路径清空 `store/trash`：daemon 只调 `gc_repo`，`Store::gc`（第 5 步删 trash）从未被调用。

**`resolve_move`**：不查 TTY，不返回 `NotTty`，不调用 `Confirmer`，参数里没有凭据。cli 已经查过 TTY，并且人给过选择。`abandon` 与 `accept` 必须恰好一个为真；否则 RPC `Failed`，`resolve_failed_move` 不调用。`publishing` 为真时先等旗标，等的时候不持队列或 repo 锁。然后占该会话的队列。不持 repo 锁地调 `session::resolve_failed_move(session, repo, MoveResolution::Abandon 或 Accept)`（它自己取锁）。`Accept` 之后 `Tracker::reset` 再 `watch`。`Abandon` 不换工作区树，不 reset。不自动选。

**`chain_resolve`**：人对 `ChainState::Rewound` 或 `Diverged` 的显式命令。不查 TTY。不占会话队列（不碰工作区）。branch 是 `cfg.publish.branch`。链 ref 是 `publish::chain_ref(branch)`，锚点 ref 是 `refs/strata/anchor/<branch>`（与 `publish::anchor_ref` 同一字符串）。

1. `choice` 不是 `ChainChoice` 的三个变体名 → RPC `Failed`。
2. 还没拿锁时读一次 `publish_chain`。不是 `Rewound` 也不是 `Diverged` → `InvalidInput`，`detail.reason = "not_rewound_or_diverged"`，不 fetch，不改链 [我的决定 D19]。不加码。
3. `Restore` 且钉住的值要确认（`needs_human_confirm`）：与 `push` 相同。action 用已有的 `Action::PushDeploy { repo, branch }`，不新造变体。不持锁地 `require` 再 `validate`。凭据不出现在 RPC 里。接受 origin 的两个选择不推送，不弹框。
4. 拿该 repo 的写锁（写前 30 秒）。锁里 `fetch`，再读 `publish_chain`。到这里还没有锚点的比较并交换。分类在任何比较并交换之前：
   - 不是 `Rewound` 也不是 `Diverged` → `InvalidInput`（`not_rewound_or_diverged`），不写链，不写锚点，不推。
   - `Restore` 且 `git.is_ancestor(o, c)` 为假 → `InvalidInput`（`not_fast_forward`），不写锚点，不推。
   - `AcceptOriginReplay` 且下面算不出重放范围 → `InvalidInput`（`no_replay_range`），不写锚点。
   `Diverged` 的锚点前移会写 ref。先比较并交换再拒绝，具名拒绝就落在一次可见的写之后。所以拒绝在比较并交换之前。比较并交换一旦调用，这次命令后面的失败是 `Unknown`，不是 `InvalidInput`，也不是「`Conflict` 且 ref 没变」。
5. 分类通过之后才写 ref。链和锚点用 publish.md @df9f069 §2 第 3 条的那一次 ref 事务，一次调用里一起比较并交换。不拆成两次 `update_ref`。两次调用之间崩溃就是过期锚点的窗口。daemon 不起 git。
6. `AcceptOriginDrop`：不调用 `push`，不调用 `replay_commits`。那一次事务把链和锚点都设成 o，对旧的 c 和旧的 a 比较并交换。事务没完成 → `Unknown`，不推，不声称 ref 没变。
7. `AcceptOriginReplay`：不调用 `push`。范围是前移之后的 a..c，不是 o..c。前移后的 a 在内存里算，这一步还不写：会前移时 `m = git.merge_base(o, c)`，`is_ancestor(a, m)` 且 `m != a` 则 `exclusive_base` 是 m，否则是当前的 a。`Rewound` 不前移，`exclusive_base` 就是当前的 a。`replay_commits(exclusive_base, c, o)`。`Conflict` 只在还没有 ref 事务时返回，链和锚点的字节不变。成功之后那一次事务把链设成新 tip、锚点设成 o。事务失败 → `Unknown`。
8. `Restore`：第 4 步已经确认是快进，并且还没有锚点比较并交换。锁里再对 `PushDeploy`（要确认时，含推送 URL，D35），并核对 c 仍是弹框前看到的那个，且就是 cli 发来的 `shown`（D21）；变了 → `NotConfirmed`，不推。然后 `git.push(staging, "origin", chain_ref, branch, timeout)`。staging 用 `attach_staging` 接到 c，推完 `retire_dir`。timeout 与 publish 的 push 相同，本文不另定。argv 由 gitio 保证没有 `--force`、`--force-with-lease` 或 `+` 开头的 refspec；daemon 不另开一条强推路径。`Refused` 且链还没改 → `PushRefused`。`Unknown` → 报出，不重推，不接着做一次把失败说成具名拒绝的比较并交换。`Pushed` 之后才调用那一次 ref 事务，把链和锚点一起设成推上去的 commit。事务失败 → `Unknown`。

   实现（review M7）：不用普通的 `git.push` 再另开事务——那样跟踪 ref 由 push 自己单独推进（失败只记日志），锚点在后一个事务里，崩溃或读者会看到一个动了另一个没动。改用 gitio 的 `push_recorded`（`push_published` 加一组只比较的更新）：远端接受之后，同一个 ref 事务里核对链仍是 c、把跟踪 ref 与锚点一起设成 c，各自对推送前读到的值比较并交换；事务不成 → `Unknown`（本地什么都没动，暂存现场照 M6 保留）。[实现时补的决定]
9. 放开锁。`main_tip` 动了就 `observe_main`，失败只是 `ObserveFailed`。第 4 步的具名拒绝不被这次观察改成 `Unknown`。ref 事务已经调用过的，失败只能是 `Unknown`。

**`config_relax`**：显式接受一次调松。支持 config.reload 的 daemon 还要求 `shown`，确认后在 committer 下重新验证文件与展示的 flags。不查 TTY。不占会话队列，不拿 repo 写锁。文件变了不弹框：启动、重载、KeepAlive 重启都不调用 `require`。调紧仍立即写回，不要凭据。

1. 名字不在配置里 → `NoSuchRepo`，不弹框。
2. 该 repo 的文件并不比钉松 → `InvalidInput`，`detail.reason = "not_relaxed"`，不弹框 [我的决定 D20]。
3. 顺序：`require(Action::ConfigRelax { repo: RepoId })`；`validate` 核对 action 就是这个 repo 的 `ConfigRelax`，并核销凭据；然后才写 `pins.json`。action 由 daemon 从 `repo` 推出，不采用客户端传来的。不符、用过、过期 → `NotConfirmed`，钉不改。confirm 不写任何文件。这条路径能编译：变体在 types.md §4，本文不定义。重载把钉放松的仍然不应用，直到这条命令走完；调紧立即写回，不要凭据。不提供绕过。

### 5.6 publish

RPC `publish` 不自己选合并基 B，也不把 `stage`、`check`、`commit`、`push` 拼成临界区。B 由 `publish::publish` 内部的 `publish::merge_base` 决定（publish.md @df9f069 §5.2 第 2 步、D17）。`Rewound` 在任何 commit 或 push 之前以 `InvalidInput`（reason `chain_rewound`）拒绝，不前移锚点。`Diverged` 以 `InvalidInput`（reason `chain_diverged`）拒绝，不 `commit_tree`、不 `push`，链 ref 的字节不变。daemon 把这两个码原样交出去。自己选链顶会把被人拿掉的提交再推上去；自己选 origin 的 tip 会丢掉 a..c。

daemon 实现 `publish::PublishLocks`（`with_sessions`、`with_repo`），放进 `publish::Ctx`。对组里每个 repo 各调一次 `publish::publish(ctx, group, confirm)`。`confirm` 是已经 `validate` 过的 `PushDeploy`（`url` 是弹框前读的 origin 推送 URL，publish 的闸门在锁里再核对，publish.md D20）；这次不推，或不需要确认，则为 `None`。daemon 不在这次调用外面再占队列或 repo 锁：trait 不可重入，锁由 `publish::publish` 自己拿。

`PublishLocks` 守已有的顺序：会话队列按 `SessionId` 升序，再 repo 写锁；持锁时不等队列；持有队列或 repo 锁时不等建造锁。写前等 `LOCK_WAIT`，写后一直等。一次只进入一个 repo 的 `with_repo`（D15）。`ensure` / `build` 仍在占队列之前或放开之后，由 `publish::publish` 自己排（它的 §5.2 第 1 步与第 8 步）。daemon 不把这段再写一遍。这一点不改（「Lock order, extended」）。建造缺口里 checkpoint 可以跑、`rm` 仍等，仍是 D14，不重开。

`publish::publish` 返回之后，工作区换过基线的，daemon 对该工作区 `Tracker::reset` 再 `watch`。`ObserveFailed` 在 `Published.warnings` 里，不把发布改成失败。

### 5.7 fetch 之后

这一节只用于 `publish::publish` 外面的 fetch（`new` 返回之后）。`publish::publish` 自己在锁里前移，daemon 不再做一次。

分类在调用事务之前。`ChainState::Absent` 或 `Rewound`，或还没 fetch 到（`None`）→ 不调用。会前移时（`Equal`、`Leads`、`Behind`、`Diverged`）在内存里算 `m = git.merge_base(o, c)`（gitio 的，不是 `publish::merge_base`）。`is_ancestor(a, m)` 且 `m != a` 才写。

写用 publish.md @df9f069 §2 第 3 条的那一次 ref 事务：链保持原值，锚点设成 m，同一次调用。不拆成两次 `update_ref`。只改锚点时链也在同一次事务里（publish.md §5.4）。事务一旦调用，失败是 `Unknown`，不是 `InvalidInput`，也不再试一次然后声称锚点没动。`new` 已经成功的，这次 `Unknown` 记进告警，不把 `new` 改成失败。

放开锁之后，若 `main_tip` 与 fetch 前不同，调 `observe_main`（它自己取锁）。失败再调一次。仍失败 → 警告 `ObserveFailed`。`new` 内部已经观察过的，daemon 只在看到 `ObserveFailed` 时再试。两边都做是幂等的。

### 5.8 调松

命令是 `config_relax`（§5.5）。方法表里有这一项。confirm 不写 `pins.json`。路径能编译。文件变松仍然不生效，直到 `config_relax`；调紧立即生效。

### 5.9 小时对账与停机

每 `RECONCILE_EVERY`：每个工作区试着占该会话的队列（不等；占不上就跳过，记进 `daemon_status`）。占上之后借 `Tracker` 做一次不依赖事件的冷扫（`unchanged_since` 作保，不是把每个文件再哈希一遍），更新缓存，不写 checkpoint 行——`CheckpointReason` 没有「小时」这一项，不发明 [我的决定 D16]。放开 Tracker，放开队列。然后 gc，规则同 `gc` 方法。每轮对账之前先清扫一次快照（见 Snapshots），结果写进 `daemon_status.reconcile.last` 的 `snapshots`；daemon 开始服务之后马上也清扫一次，这一次的结果不保留，该让人知道的只写进日志。与请求共用同一把锁和同一条队列。

实现（review M1）：`handlers::serve` 在 accept 循环旁边起一条对账线程，与 accept 循环同生同灭，丢 Tracker 之前先 join。线程先做 §5.1 第 13 步（给每个 Active 会话里 tracked 的工作区建 Tracker 并 watch；队列被占的跳过，由持有它的请求自己建），然后每 `Options::reconcile_every`（生产为 `RECONCILE_EVERY`，测试缩短）跑一轮 `Trackers::reconcile_once`：`Locks::try_session` 不等、不排队；占上就 `compute(.., None)`（不带脏集合 = 走全树，事件整段没来也能发现），只更新缓存。每 20 ms 看一次停机标志，停机不等间隔；正在跑的一轮做完（之后的取锁按 D17 失败）。一轮 panic 记进 `daemon_status`，不拖垮 daemon。上一轮结果写进 `daemon_status.reconcile` [实现时补的决定]。同一条线程每 `SEED_REFRESH_EVERY`（2 s）跑一轮种子刷新（session.md "种子刷新"）：对每个会话先只读地 `seeds_due`，有要换的才 `try_session` 再 `refresh_seeds`；错误与 panic 都吞掉，下一轮再试 [实现时补的决定]（2026-10-26）。

启动后的第一次 gc（`first_gc.rs`）：它原来在 §5.1 第 9 步、开始听之前，重启后的每条命令都得等它做完。现在开始听之后马上跑，每个 repo 持自己的写锁调一次 `gc_repo(repo, GC_KEEP)`。不留给第一轮对账：那在一小时之后，而崩溃可能留下删了一半的基线树，用到它的 `new` 在 gc 做完之前会失败。它在 catch-up 线程上，排在第一轮 catch-up（T2）之前，与原来的先后相同：两者同时跑，catch-up 会碰上 gc 持着的 repo 锁，那些会话要隔几分钟才再试。拿不到 repo 锁、另一个 gc 正在跑（都是 `Busy`）或正在 drain 的 repo，留到下一轮 catch-up（`catch_up_every`，60 s）之前再试，直到每个 repo 做过一次；别的失败记进告警，留给对账。每个 repo 各是一个名为 `reconcile` 的后台 pass，停机和 drain 不等下一个。它不算一轮对账，`daemon_status.reconcile` 不变 [实现时补的决定]。

停机（SIGTERM）：停止 accept。在跑的请求做完。还在排队的以 `ReadOnly` 失败，`detail.reason = "shutting_down"`（types.md 没有 Closed 这个码，映射到已有的「写被拒绝」）[我的决定 D17]。在请求线程上丢掉 Tracker（从而丢掉 Watcher），不在回调里丢。放开全部 `Arc<Store>` 之后 `Store::close`（它写 `store/clean-shutdown`）。不写 `daemon.clean`。unlink socket。放开 flock。正常的 SIGTERM 停机（含 hold 封口后）以 0 退出，收尾错误记入日志与 `last_shutdown.json`。

#### Drain RPC

Desktop callers require the `daemon.drain` feature. `drain{on:true}` creates a lease with a default TTL of 120 seconds and a maximum of 600 seconds. When a lease already exists, a lease-less acquisition returns `Busy draining` without a lease ID. To renew from the current time, send `drain{on:true, lease_id}` with the ID returned by acquisition. An unknown or expired ID returns `Busy lease_lost`. An unsealed lease expires automatically and can be released with `drain{on:false}`.

Write admission, inflight registration, background-pass admission and sealing use the same critical section. A write arriving during an upgrade lease receives `Busy upgrading` with `detail: {reason: "upgrading", retry_safe: true, retry_after_ms: 500, phase: "lease"|"sealed"}` (the request was not started, so the CLI sends it again, as for handover parking). An upgrade lease is one taken or renewed while a soft-phase `drain{prepare}` is active, or one sealed with `then: restart` or `hold`. A plain unsealed lease (no prepare) keeps the 0.3.3 wire, `Busy draining` with no `retry_safe`, and so does a lease sealed with `then: stop`, because that daemon is not coming back on its own. Daemons without `daemon.drain_prepare` answer `Busy draining` with no `retry_safe`. Already admitted work can finish. Read-only calls, including sync checks and store-GC previews, can continue, and so can a `flow_lock` `renew` without `ttl_s`. The worker conservatively refuses cross-session diff, grep and files during a cold lease because they can populate the store or a disk index. A standalone publish preview holds one admission for the entire request. A preview admitted during a lease can read cached refs. If it needs a refresh it returns `Busy draining` before changing any ref. During drain, `status` and sync checks can reuse cached upstream dependency summaries. `deps_list` omits the optional `changes` field.

Background passes wait for release or expiry before starting. These include catch-up, reconciliation, seed refresh, old-tree checks, autonomous config polling, main-follow fetch, automatic dependency work and disk sampling. An admitted `config_reload` ticket can run during drain and keeps its inflight entry through completion, even after a `pending` reply. `drain` is exempt from the fence and from inflight tracking.

Sealing requires the current lease ID and an empty inflight list with no active background passes or holders. Failure returns `Busy lease_lost` or `Busy not_idle`. A background pass can block sealing before it takes a lock visible in `daemon_status`; the refusal therefore names what blocks it (see Seal check below). Dependency-summary workers block sealing through completion, even after a read replies without the summary. A successful `then:"stop"` or `then:"restart"` seal starts orderly shutdown and selects exit 0 or 75 respectively. A matching renewal or a release with a matching or omitted ID returns `InvalidInput sealed`. A `then:"hold"` seal stays in memory without expiry or exit. A matching renewal leaves it sealed. Releasing it requires `drain{on:false, lease_id}` with the matching ID, otherwise it returns `Busy lease_lost`. SIGTERM during a hold shuts down the process with exit 0.

When shutting down from a seal, the daemon stops reading requests and allows up to two seconds for outstanding replies, including the seal acknowledgement. It then closes the write halves of lingering connections.

`daemon_status.draining` is null without a lease and otherwise contains `{lease_id, expires_at, sealed, then}`. `expires_at` is RFC 3339 while unsealed and null once sealed. `then` is null before sealing. `inflight` contains accepted writes as `{method, session?, repo?, phase, started_at}`. Phases are `queued`, `confirming`, `locked` and `running`. A request shows `confirming` only during its authentication call. `started_at` is RFC 3339. `store_schema` reports the schema of the open store as a u32.

**Seal check** (feature `daemon.seal_check`). One predicate, owned by the daemon, decides whether a seal passes. `Drain::seal_check` lists the blockers, and the seal, the `not_idle` refusal and `daemon_status.seal_check` all read it, so `seal_check.idle == true` means a seal would pass at that instant. Once a lease exists nothing new can start, so the answer only moves toward idle. The reply is `{idle, blockers, more}`. `blockers` holds at most 20 entries and `more` counts the rest. Each entry has a `kind`:

- `request`: a write that blocks the lease, with the `inflight` fields `{method, session?, repo?, phase, started_at}`. With `daemon.request_stop` a `grep` or `files` row may also carry `orphaned: true` (its client closed the connection) and `stopping: true` (a drain, handover or shutdown told it to stop); see Orphaned searches.
- `background_pass`: `{name, started_at}` for an admitted pass. The names are `du_scan`, `old_tree_sweep`, `old_tree_check`, `catch_up`, `reconcile` (the first gc after a start too), `refresh_seeds`, `watch_tracked`, `deps_auto_install`, `periodic_fetch`, `deps_summary`, `config_poll`, `volume_sample`, `store_archive` and `snapshot_sweep`.
- `repo_lock`: `{repo, method, session?, since, configured}` for a repo lock held by background work. `configured` is false for a repo a config reload removed, which `holds` omits.
- `session_queue`: `{session, method, since}` for a session queue place held by background work (`queues[].origin == "background"`).

The `not_idle` refusal carries the same list in `detail.blockers` and `detail.more` next to `detail.reason`; older clients read only `reason`. Handover parking reports the blockers it waits on in `handover.waiting_on.blockers` (every request row plus the named passes); `waiting_on.background` stays a count. `drain` request params are unchanged.

Orderly shutdown records `{mode, epoch, close_error, at}` in `last_shutdown.json` in the daemon's config directory. `mode` is `stop`, `restart`, `hold` (SIGTERM during a hold) or `sigterm`. `epoch` is a per-process 128-bit hexadecimal identifier. A store-close error is recorded and logged while the selected exit code remains in effect.

### 5.10 告警与影子仓库

`move_workspace` 或 attach 返回的 `Unknown`，`detail.cause` 的 `reason` 是 `index-read-back-refused` 或 `staging-changed`：`AttachOutside`，stderr 一行，点名 `<main>/.git/index`，请人在那里看 `git status` 与 `git diff --cached`。不自动改，不 `git checkout`，不复位 index。

隔离区有条目，或挪隔离失败（链接可能还在）：`Quarantine`，stderr 一行。该影子仓库不作为任何 git 子进程的 git-dir 或 cwd，直到 session 把它清掉。

`shadow_drift` 的 `PrePushGuardDisabled`（reason 字符串 `pre_push_guard_disabled`）只报告：session 的 `MirrorDrift` 已经带上，daemon 再在第一次看见时打一行 stderr。不重钉，不重建影子仓库 [我的决定 D2]。重钉要往活的影子仓库写 config，gitio 没有这个函数，而且 husky / lefthook 会把它再改回去。include、`config.worktree`、`extensions.*`、gitfile、被换掉的 hooks 目录同样只报告。

旧树上的进程只列在 status 里，不杀（session 的已知限制）。

R2 old-tree worker (queued items superseded by new-lock: each item is now a claim judged in phases, its walk holding no lock; see the new-lock section; the sweeps below are unchanged): startup/periodic half-retired sweeps and queued items use try_session("old_tree") then zero-wait try_repo. Busy locks requeue after 5 s, releasing the queue immediately. Both holders carry one per-item yield flag; any actual bounded/unbounded waiter sets it; zero-bound probes do not. Walks stop at the next directory. Yield, Busy and passes_read_failed retries wait 5 s, or 50 s after three consecutive retries without a completed judgement. Busy or a failed read does not reset escalation. A completed Kept/Retired result is not retried merely because a late waiter set the yield flag. Shutdown does not requeue. Frequent foreground traffic may starve collection until idle. The previous verdict survives yield; status cannot bypass its retry delay. Loop retries are separate from Q scheduling: status can queue a fresh kept Agent/Auto tree during Q. Invalidating verdicts preserves other repos' queued work; completing or dropping a check clears its retry history. Panics are logged; no request is cancelled.

### 5.12 `du`：磁盘用量

只读（`ro = true`），不排队，不拿锁。实现在 `du.rs`，`Daemon.du` 持有 `Du`，daemon 停时停掉后台线程。

**单元**。把数据根切成可分别缓存的单元：`store/blobs/<分片>`、`store/trash/<条目>`、`store/tmp`、`store/store.db*` 与 `LOCK`、`READERS`、`store/` 下其余条目（归档分片在 `store/archives`，算在这里）、`bases/<repo>/<名字>`、`deps/<repo>/<名字>`、`sessions/<sid>`、`sessions/.repos/<sid>` 与 `sessions/.strata-compare`（比较分叉时跑检查的地方，不是会话，算进 `store.tmp`）。每个单元用 `apfs::usage_with` 量（apfs.md §5.10），得到 `logical`、`allocated`、`private`、`files`、`errors`、`exact`。

**缓存**。`<root>/daemon/du/cache.json`（原子写：临时文件加改名），每个单元记 inode、mtime（ns）、`as_of_ms`（量完的时刻；Codex l2r3 #6 之前记的是开始量的时刻，一次超过 10 分钟的遍历量完就已过期）、`took_ms`。schema 钉死（`user_version = 1`），所以不进 store.db，放旁车文件 [实现时补的决定]。新鲜的判定：store.db* 每次调用当场量（Live，便宜）；其余单元 inode 或 mtime 变了、或超过 TTL 就过期。TTL：不可变的（`bases`、`deps` 下不以 `.` 开头的快照、blob 分片）7 天（0.3.8 起；之前 24 h，一轮完整扫描比一天还长，扫描永远收不了尾。根的 inode、mtime 不变时 logical、allocated、文件数不会变，只有 `private` 会随别处的克隆被删或被写而漂移，所以一周懒刷新一次），可变的（`store/tmp`、会话、点目录）10 min；trash 条目没有 TTL，量过一次就一直有效（见下面 Trash on request）。目录的 mtime 只反映直接条目，深处的改动要靠 TTL 兜底，所以会话的数字最多旧 10 分钟。

**回复**。`du` 只读缓存、立即返回（目标约 1 s）：每个分组的数字带 `as_of`（参与的单元里最旧的那个）、`units`、`stale`、`pending`、`unmeasured`、`complete`。过期与缺失的单元（trash 除外）排进队列，由后台线程（`strata-du`，0.3.8 起 3 个工作线程，I/O 与 CPU 都是默认优先级：`setiopolicy_np` 设 `IOPOL_DEFAULT`，`pthread_set_qos_class_self_np` 设 `QOS_CLASS_DEFAULT`；0.3.7 及以前是 4 个线程、utility 级，磁盘忙时冷目录比默认优先级慢至少 7 到 12 倍，一轮完整扫描要 5 个多小时）量完写回缓存；`refresh: true` 把全部单元排进去。一次扫描（pass）开始后不再接收读请求排进来的单元：它量完开始时拿到的单元就结束，结束后的下一次 `du` 才排新的一轮（`pass_closed`）。以前每分钟一次的读会把又过期的单元追加进正在跑的扫描，一轮超过 10 分钟（`MUTABLE_TTL`）就永远结束不了，`du_scan` 的年龄一直涨。扫描进行中读到的数字是缓存里的，`scan` 字段说明扫描还在跑。`scan` 报 `running`、`paused`、`started`、`active`（正在量的单元数）、`done`、`queued`、`full`、`failed`、`unresolved`、`last_full`。公开的 `running` 是「欠一轮完整扫描，或有扫描线程在跑」：`full_started`（一轮正在进行）或 `follow_up`（一次 refresh 在排队）任一存在，`full` 与之相同；`paused` 是「现在没有扫描线程，但欠一轮或队列里还有单元」（0.3.7 起，没有就当 false）。内部的 `running` 只表示扫描线程，`kick`、`resume_if_queued`、`wait_idle` 用它。`refresh: true` 在查 drain 之前就记为 `follow_up`（Codex r3 #7，mythos 计划第 10 片）：drain 期间、没有扫描在跑时到来的 refresh 不会丢，回复 `running: true, paused: true`，drain 结束后 `resume_if_queued` 跑它；能立刻开始时它就是这一轮，`full_started` 重新记为现在。所以调用方的规则是：轮询 `du` 直到 `running` 为 false，此时 `last_full.started` 不早于请求时间就证明这一轮扫过了；取消（`du{cancel}`）或 daemon 重启会结束扫描而不扫这一轮。进度行在暂停时还在，带 `paused: true`，保留 Cancel。`failed` 是历史（每次失败一条）；`unresolved` 每个单元至多一条 `{unit, error, at}`（最近一次的错误），该单元量成功或确认不再存在时删掉。确认不再存在指单元根的 `lstat` 得到 `ENOENT`，或者读得了的目录里已经没有它。读不了的目录（`EACCES`、`EIO` 等）证明不了什么，它下面单元的条目和缓存的数字都留着；单元根的 `lstat` 遇到 `ENOENT` 以外的错误，算这个单元又失败一次，记进 `failed` 和 `unresolved`，缓存的数字不动。一轮 refresh 把量失败的单元算作「带错误量完」；普通的读只在失败 10 分钟（`FAILED_RETRY`）之后才把它重新排队，refresh 总会排，所以一个总是量失败的 checkout 不会让每次轮询都起一轮扫描、`running` 一直为 true（Codex l2r2 #10）。回复里「完成比数字新就先不报」只看完整扫描的计数（`sweeps`），顺带的局部扫描在读的过程中结束，不再把 `running` 强制成 true。普通的读（非 refresh）在把过期单元排进队列之前就取 `scan` 的状态（Codex l2r3 #6），所以一轮结束后的第一次轮询就能看到完成，不会被它自己排进去的下一轮局部扫描遮住；refresh 的回复在排队之后取，报这一轮欠着。测试：`du::tests::a_slow_successful_checkout_does_not_keep_a_refresh_running`（12 分钟的成功遍历，时钟偏移模拟）。一轮完整扫描结束后的 2 分钟（`SWEEP_IDLE`，`idle_until_ms`，按 `Du::clock_ms` 计）里，普通的读不把过期单元排进队列，只排从没量过的单元（`Pending`）；refresh 清掉这个窗口（Codex l3r1 #7）。否则两个慢 checkout（并发遍历 11m55s 与 23m55s）在一轮结束时就有一个已过 10 分钟，桌面端每分钟一次的轮询每次都在 CLI 轮询之前起一轮局部扫描，按 0.3.6 规则等 `running` 为 false 的调用方永远等不到。新的调用方也可以只看 `last_full.started` 不早于请求时间：带这个 `last_full` 的回复，数字一定包含那一轮（`sweeps` 计数保证），不必等 `running` 为 false。测试：`du::tests::two_staggered_slow_checkouts_leave_a_refresh_an_idle_window`。这个窗口在排队时（持扫描锁）再查一次（Codex l3r2 #5）：一次普通的读在一轮扫描进行中把某个 checkout 选为过期，这一轮在它排队之前结束，排队时窗口已经打开，这个过期单元就不排；同一次读选中的从没量过的单元照样排。测试：`du::tests::a_stale_unit_selected_before_a_sweep_ends_is_not_queued_in_its_idle_window`。

**Orphaned searches** (feature `daemon.request_stop`, 0.3.11). `grep` and `files` are read-only but block the lease, because a cold attach builds the shared base index. Before 0.3.11 nothing stopped one whose client had gone, so a build that never returned held a drain forever (2026-12-08: `files` on s-d6koqeo7 ran 22 h, see search.md §5.1). Now each such request gets a stop flag at admission (`Method::cancelable`, `Grep | Files` only) and its row remembers its connection. `State::probe_orphans` runs under the drain lock whenever someone asks about the drain: `daemon_status`, `seal_check`, every `drain` command (again after a prepare or lease turns on), `begin_parking`, and `stop_parking` once `closing` is set. For each row with a flag it polls the registered connection with `poll(POLLOUT, 0)`; `POLLHUP`, `POLLERR` or `POLLNVAL` marks it `orphaned`. A client that only shut down its write side still reads, so it is not orphaned. An orphaned row is stopped (flag set, `stopping: true`) only while a drain is requested (lease, prepare or parking) or the daemon is closing; with no drain it runs on and its answer is simply dropped. Each change is written once to stderr, so to `daemon.err.log` (`git-stratad: inflight files (session …, repo …, Ns): client gone…` / `stopping…`, with method, session, repo and age). The daemon's own `shutdown(Write)` also reads as gone, so nothing probes after it; it runs only once `inflight` is empty. The handler sees the flag at the next stop point and returns `Busy` with `reason: "cancelled"` (`detail.cause`, when a tgrep step stopped, keeps its own error); `grep` never turns a stop into a `skipped` target. The row stays a blocker until the handler returns, so `seal_check.idle` still means nothing runs. Requests with a live client, direct callers with no connection, and every write are never marked or stopped. There is no timeout: a hang with no stop point still shows as a named blocker. Tests: `drain::dispatcher::tests::{peer_gone_is_true_only_once_the_client_closed_its_socket, an_orphaned_search_is_marked_and_stopped_only_once_a_drain_waits, an_orphan_found_after_the_drain_began_is_stopped_on_the_next_probe, a_search_with_a_live_client_is_never_stopped, a_write_on_a_closed_connection_is_never_marked_or_stopped, writes_and_direct_callers_are_never_marked_or_stopped, only_searches_can_be_stopped}`; end to end through the socket, `drain::{an_orphaned_files_request_is_stopped_once_a_drain_waits_on_it, a_files_request_whose_client_only_half_closed_is_never_stopped}`; strata-search `tests/base.rs::{attach_stops_while_waiting_for_the_publication_lock, a_cancelled_attach_issues_no_view}`; vendored tgrep `generations::git::tests` and `generations::tests` (patches 4 and 5, run by their own CI step).

**Soft phase** (feature `daemon.drain_prepare`). Before it takes a lease the updater may send `drain{prepare:true, ttl_s?}`. Writes are still admitted; every running background pass is asked to yield (the same flag a lease sets) and no new pass starts. The reply is `{preparing:true, expires_at, seal_check}` (`seal_check` as in `daemon_status`), so one call both starts the phase and says what still runs. The TTL defaults to 120 s, at most 600 s; sending it again renews it from now, and `drain{prepare:false}` ends it (`{preparing:false}`). It is independent of the lease: a lease may be taken and released while it lasts, and the updater ends it when it gives up or after the swap. `daemon_status.drain_prepare` is null or `{expires_at}`. A request with both `prepare` and `on`/`seal` matches no variant and is refused; older daemons refuse `prepare` the same way, so the updater checks the feature first.

**Hold, then restart** (feature `daemon.hold_exit`). A lease sealed with `then: hold` stays held and still serves reads. A second `seal` with `then: restart` on that same lease turns the hold into a restart: the daemon stops serving and exits 75 after closing the store, so launchd's `KeepAlive` starts the binary at the same path. This lets the updater replace the bundle (one atomic rename; the held process keeps running from its old inode) between the two seals, with no `bootout`. No other second seal is accepted (`InvalidInput sealed`): `stop` and `hold` after a hold, or anything after a restart. Older daemons refuse the second seal, so the updater checks the feature first.

**Socket activation** (feature `daemon.socket_activation`, `launchd_socket.rs`). If the launchd job has a `Sockets` entry named `Listener` for the daemon socket, `startup::bind` takes that socket (`launch_activate_socket(3)`, asked once per process; later binds get a `dup` of it) instead of creating one. It is used when it reports the daemon's own socket path or launchd's private path `/var/run/com.apple.launchd.<random>/Listener` (a real launchd binds there first and hands over a listener that reports that path; a path-only match rejected launchd's socket, so the daemon deleted launchd's file and bound its own — found on a real per-user launchd, 2026-11-30); a listener bound at any other path is not adopted. Once adopted, the daemon never unlinks or re-creates the file (`Core::close` and `Waiting::abandon` skip the unlink): launchd keeps the socket open while the daemon restarts, so a client that connects in that window waits in the backlog instead of getting `ENOENT` or `ECONNREFUSED`. With no `Sockets` entry (`ESRCH`: a manual run, tests, an older plist) it binds as before. `daemon.lock` stays the single-instance guard. Because a connect can start the daemon here, a client that must not start one asks `startup::instance_running(lock_path)` first (`F_GETLK`: it reports the lock without taking it, so it never makes a starting daemon find the lock busy); `git-strata doctor` does. The `Sockets` entry is **opt-in and off by default** (`plist_text` omits it; `plist_text_with(.., true)` and `git-stratad --print-plist --sockets [BIN]` write it) for now. A real per-user launchd (`user/<uid>` domain, Background session, 2026-11-30, `next-version/progress-drain.md`) showed: the socket survives restarts and a seal stop (same inode), a stopped job stays stopped while idle, and the next connect makes launchd start it again (the first reply may be `Busy starting`); `bootout` leaves the socket file behind and `bootstrap` replaces it. Not yet checked in a GUI (Aqua) session. With it on, the entry is `Sockets` → `Listener` (`SockPathName` = the daemon socket path, `SockPathMode` 384, `SockType` stream, `SockListenBacklog` 1024 (`plist::SOCK_LISTEN_BACKLOG`; the kernel still caps it at `kern.ipc.somaxconn`, 128 by default); XML-escaped, a space in the path is fine) unless the path would not fit `sockaddr_un` (104 bytes), in which case the plist has no `Sockets` and the daemon binds as before. launchd creates the socket but not its directory, so the config directory must exist when the job is loaded (`install_agent_with` and the app's setup create it). Clients that connect while the daemon is down wait in the backlog instead of getting `ECONNREFUSED`: a call without a deadline, or with a budget longer than the restart window, gets its reply (`strata-client` test `a_listening_socket_that_accepts_late_is_a_wait_not_daemon_down`); a shorter budget gets a timeout, not `daemon_down`. A burst of more simultaneous connects than the backlog (128 on a default macOS) still gets `ECONNREFUSED` for the rest.

**Cancel** (feature `du.cancel`, appended after `daemon_status.progress`). `du{cancel:true}` gives up the pass in flight: the queue empties, the units being measured get their cancel token (they record nothing, as for a hold) and the pass ends when those workers return. Figures already measured stay, with their `as_of`. For `MUTABLE_TTL` (10 min) afterwards a plain read queues nothing (`quiet_until_ms`), so the status bar's next poll does not start the scan again; `refresh:true` ends that quiet at once. The reply is the usual `du` reply plus `cancel: {cancelled, dropped}` (`cancelled` false when no pass ran, `dropped` the queued units removed). It stays a read-only method (`ro`): it only drops cache work, which the next read would redo. Daemons without the feature refuse the field (`deny_unknown_fields`), so the desktop shows Cancel only when `features` has `du.cancel`. Tests: `du::tests::cancel_empties_the_queue_keeps_the_figures_and_quiets_reads`, `tests/rpc.rs du_cancel_is_an_optional_bool`.

**Project checkouts** (feature `du.checkouts`, appended to `FEATURES` after `daemon.seal_check`). The `du` reply gains a top-level `projects`: `{ all: Agg, repos: { <repo>: Agg + path } }`, where `Agg` is the same object `bases.repos.<repo>` has. Each configured repo has one unit `checkout/<repo>` (kind Mutable, 10 min TTL, inode and mtime checked as for any unit); its path comes from the config the `du` call is pinned to (`Du::set_checkouts`), not from `root.join(key)`. A repo with no figures yet is listed with `complete: false, pending: 1, as_of: null` and zeros (also when its path cannot be read); a repo that left the config, or whose path changed, loses its cached figures. `projects` is not merged into `total` or any group, and `DuParams` is unchanged. A checkout walk yields to a drain like every other unit: it stops mid-tree, records nothing and stays queued for `resume_if_queued`.

**trash**。`store.trash` 另带 `entries`、`eligible{entries, reclaim_min, reclaim_max}`（名字里的时刻早于 1 h 的条目；min 是 private 之和，max 是 allocated 之和）、`young`、`floor_secs`、`gc: "git-strata gc"`。`gc_trash` 还会拒绝被点名的条目，`du` 不算这一项，所以 eligible 是上界。

**Trash on request** (feature `du.trash_on_request`). Nobody reads a trash entry any more, and walking one costs what walking the live tree did, on the volume everyone works on. So only `refresh: true` measures `store/trash/<entry>` and `store/trash-purge/<entry>`. A plain read queues none but those a refresh failed to measure, 10 min after the failure. Their figures do not expire, because nothing changes an entry until the purger deletes it; the `as_of` of `store.all` and `total` leaves them out, or it would stay at the oldest of them for months. An entry without figures counts as `unmeasured`, which every figure has next to `stale` and `pending`, and is left out of the sums, `reclaim_min` and `reclaim_max` included. `complete` ignores it: no scan is on its way for a client to wait for. The `trash_purge` part of the `gc --store --dry-run` preview has the count too.

Most entries bring their figures along. A rename keeps inode and mtime, so `Du::carry` gives an entry the figures its directory had under the old name: at the end of `rm` (`on_remove`), and on the next `du` for what gc retired or queued for deletion. It does that only if the figures were still fresh when the directory was retired, which the entry's name says. For a session that means at most 10 min old and from the second half of its life: sized right after `new` and removed a few minutes later, it would pass for almost empty. Its root's mtime does not count, because every publish and every move makes names there. A sweep that finds a base, deps or trash unit gone leaves its figures to the next `du`, which carries or drops them. gc retires a base generation one level below the unit `bases/<repo>/<tree>`, so a unit with a single generation remembers that directory as well (`only_child` in the cache file); a unit with several has no figures for any one of them. Older daemons measured new trash on the next read, and all of it again every 7 days. Tests: `du::tests::{only_a_refresh_sizes_trash, a_failed_measurement_is_retried_whatever_the_unit, figures_follow_a_directory_into_the_trash, the_first_figures_of_a_session_do_not_follow_into_the_trash, expired_figures_do_not_follow_into_the_trash, a_report_loses_no_figures_of_what_is_retired_meanwhile}`, `tests/du.rs::what_gc_retires_keeps_its_figures`.

**节省**。会话的 `savings` = logical − private：若是普通拷贝要多花的字节。`savings.live` 是活会话之和。`savings.cumulative` 来自 `<root>/daemon/du/sessions.jsonl`：`new` 处理器成功后把会话两个单元排到队首，量完记一条 `new`（已有会话第一次量到记 `seen`）；`rm` 成功后记一条 `rm`，带上缓存里最后的数字。每个会话取最后一条相加；`since` 之前的会话是 `unknown`。

**创建耗时**。`new` 处理器量自己调 `sessions.new` 的墙钟时间，记在那条 `new` 记录的 `create_ms` 上（`seen`、`rm` 和旧记录没有这个字段）。`sessions.list[]` 每项带 `create_ms`（没有则 null）；`savings.cumulative` 加 `timed`（既有 `create_ms` 又量过的会话数）、`create_ms`（它们的耗时之和）、`timed_logical` 与 `timed_files`（同一批会话的 logical 字节和文件数），让界面拿同一批会话的耗时和体量对比。

**写操作期间让开（status-perf D8）**。`rm`、`deps switch`/`deps approve` 的移动、publish 之后的 rebase 会检查工作区有没有被打开的文件；du 的扫描线程持有会话里的目录 fd，会让这项检查误判为 `OpenFiles`。所以这些写操作先对涉及的会话拿 du hold（`Du::hold_sessions`，顺序固定为「会话队列 → du hold → repo 锁」）：在 `scan` 锁里登记 hold、把这些会话的单元移出队列、对正在扫的单元置位它那一次扫描自己的取消 token，然后在条件变量上等它们结束，最多 5 s（`HOLD_WAIT`）。超时：`Busy`，`detail.reason = "du_cancel_timeout"`，什么都不做、不再查打开的文件。hold 期间这些会话的单元不进队列（`report`/`refresh`/`new` 的排队都跳过），被取消的扫描不写缓存（最后一次取消检查与写缓存在 `scan` 锁里，与登记 hold 串行），缓存保留上次的数字和 `as_of`。hold 在写操作结束时释放（`rm` 在 `on_remove` 之后），释放不排队，也不碰之后新扫描的 token；下一次 `du` 会把过期单元排回去。publish 的 rebase 发生在落地之后，hold 超时只是这次取锁的 `Busy`，rebase 照旧无上限地重试，不会变成 publish 的错误；落地前的取锁不拿 hold。`restore` 不需要：它的 OpenFiles 检查只看可写映射。测试：`du::tests::a_hold_*`、`a_cancelled_scan_keeps_the_last_figures`、`session_of_decodes_unit_keys`。

**准确度**。private 是 APFS 的 `ATTR_CMNEXT_PRIVATESIZE`：只属于这个文件的块；被克隆共享的 extent 一次也不算。allocated（`ATTR_FILE_DATAALLOCSIZE`）对每个持有它的文件各算一次。一个单元的真实占用在 private 与 allocated 之间；删掉它能释放的也在这个区间，且 Time Machine 快照可能留住释放的块。没有公开的 API 能问"删掉这棵树能释放多少"：`F_LOG2PHYS_EXT` 要逐文件逐 extent 调用，太慢，也只给物理偏移、不给引用计数，所以不用 [实现时补的决定]（2026-10-26）。测试：`du::tests`（单元划分、新鲜判定、缓存回答与排队、改动/新建/删除的失效、重开读缓存）与 `tests/daemon.rs::du_sizes_sessions_records_new_and_rm_and_gc_empties_trash`。

### 5.11 复杂度

design §8 的数字落在 overlay 与 session 上。daemon 加的约束：checkpoint 不拿 repo 写锁，所以不被同 repo 的 publish 检查拖进那 200 ms；无争用时分发加占队列应小于一次 `status` 的读。publish 持锁跑检查是裁定接受的长持有，不是 daemon 要压进 200 ms 的路径。新建会话的 5 秒目标是 session 的；daemon 不在 `new` 外面再串一次冷装。

## 6. 失败与恢复

| 情形 | 回答 | 写了什么 | 之后 |
| --- | --- | --- | --- |
| 未知方法 | RPC `UnknownMethod` | 无 | 调用方改方法名 |
| 参数坏、缺 id、未知字段 | RPC `Failed` | 无 | — |
| 一行超过 16 MiB | `TooLarge` | 无 | 缩小请求 |
| 第二个进程 | `Exists`（reason `daemon_running`），进程退出 | 无 | 用已在跑的那个 |
| 写前等锁或等队列超时 | `Busy`（计入 `daemon_status.busy`） | 无 | 重试 |
| 写后等锁或等队列 | 一直等；持锁过久（§5.2 的门槛）时 status 点名持有者 | 已写的留下 | 人看 status |
| 会话正在做 checkpoint | 排队，不取消 | 无新的，直到轮到 | 做完再跑 |
| 凭据不符、用过、过期、action 不对 | `NotConfirmed` | 无 | 重新确认 |
| 要确认的推送，链顶在弹框之后变了 | `NotConfirmed` | 无 | 重新确认 |
| `resolve_move` 两个布尔都真或都假 | RPC `Failed` | 无 | 只给一个选择 |
| `chain_resolve` 的 choice 不对 | RPC `Failed` | 无 | — |
| 链不是 Rewound / Diverged 却来 `chain_resolve` | `InvalidInput`（reason `not_rewound_or_diverged`） | 链不动，锚点比较并交换还没调用 | 不必处理 |
| 接受 origin | 不调用 `push`。drop 与 replay 的链和锚点同一次 ref 事务 | replay 在事务之前 `Conflict` 时 ref 不动；事务之后只有 `Unknown` | 人再决定要不要另一次 `push` |
| 锚点事务已调用之后失败 | `Unknown` | 不声称 ref 没变 | 不重放，不改成 `InvalidInput` 或 `Conflict` |
| 恢复但 o 不是 c 的祖先 | `InvalidInput`（reason `not_fast_forward`） | 无 push | 改用接受 origin。gitio 不强推 |
| 恢复要确认而凭据不符 | `NotConfirmed` | 无 push | 重新确认 |
| 上次推送不确定 | status 报出 `UnknownPublish`，不重放、不删行。结果得到证明（commit 或它的副本已在 origin，或 origin 和链都没有它）就把行收成 `Done`，告警随之消失；哪些操作会核对、各能证明什么，见 publish.md §6 | 行还在；暂存目录也还在，行收了以后由 `PublishStagingLeft` 报出 | commit 还在链上时由人决定：`git-strata push REPO` 推上去，或用 `git-strata chain` |
| 崩溃留下的 Running 发布 | 先 `set_publish_phase(Running → Unknown)`，再当 Unknown 报出，不重放 | 行变成 Unknown | 人决定。留下 Running 会让下一次 publish 一直 Busy |
| `observe_main` 失败 | 警告 `ObserveFailed`，再试一次 | 调用本身已完成的留下 | 下次观察补上 |
| attach 越界 | `Unknown` 原样透传，加告警 | 现场留下 | 人看主 checkout 的 index，daemon 不改 |
| 隔离挪失败 | `Unknown`，告警 | 链接可能还在 | 不在该影子仓库上跑 git |
| 停机时还在排队 | `ReadOnly`（reason `shutting_down`） | 无 | 重启后重试 |
| daemon 没在跑 | cli 的只读命令仍可用；`publish` 与 `push` 由 cli 以 `ReadOnly` 拒绝 | 无 | 见 §7 |
| 处理器 panic，写前 | RPC `Failed`，锁已释放 | 无 | 进程继续 |
| 处理器 panic，写后 | `Unknown`，锁已释放 | 现场留下 | status 报出 |
| 配置调松 | 不生效，直到 `config_relax` 走完 require、validate、写钉。文件变了不弹框。调紧立即生效 | 钉住的值不变 | 人发 `config_relax` |
| TOML 或校验失败 | `InvalidInput` | 不听 socket | 改配置 |
| 两个 repo 同一个 `RepoId` | `NameTaken` | 不听 socket | 改配置 |
| `path` 不是 realpath | `InvalidInput`，detail 带 realpath | 不听 socket | 改成 realpath |

> daemon 没在跑时写命令的码以 cli.md D2（2026-10-23）为准：`Busy`，`detail.reason = "daemon_down"`；上表与 §7 `cli_readonly_commands_work_without_daemon` 里的 `ReadOnly` 不再沿用。

结果不确定的按不变量 6：保留现场，不重放，不清理，status 报出。daemon 重启后同样报出。

## 7. 测试清单

| 测试名 | 断言 | 来源（矩阵行 或 新增） |
| --- | --- | --- |
| `concurrent_checkpoints_same_session_serialize` | 同一会话两个 checkpoint 同时到，第二个排队，两个都完成，顺序与到达一致，没有一个被取消；types.md 里没有 InFlight 这个码 | `layerfs-daemon/tests/store_commit.rs::a_held_producer_does_not_hold_workspace_metadata_or_read_capacity` |
| `rm_queued_behind_in_flight_checkpoint` | checkpoint 进行中收到 `rm`，`rm` 在该 checkpoint 完成之后才执行，不取消它，不返回 `Busy` | `layerfs-daemon/tests/store_commit.rs::a_held_producer_does_not_hold_workspace_metadata_or_read_capacity` |
| `unknown_publish_reported_on_restart_not_replayed` | 一行 `Unknown` 重启后仍在 status 里；一行 `Running` 被改成 `Unknown` 再报出；两种都不调用 `git push`，也不重放 | 新增 |
| `cli_readonly_commands_work_without_daemon` | daemon 没听 socket 时，`status`、`grep`、`files` 仍返回 JSON（cli 直接读）；`publish` 与 `push` 失败并说明 daemon 没在跑（`ReadOnly`） | 新增 |
| `status_does_not_wait_on_write_lock` | 写锁被占住时，`status`、`grep`、`files`、`diff`、`deps_list`、`daemon_status` 都在 1 秒内返回 | `layerfs-api/tests/sdk_reads_during_publish.rs::reads_do_not_wait_for_a_held_publication_lane` |
| `busy_only_before_first_write` | 调用还没写时，锁超过 30 秒 → `Busy`，什么都没写；已经写过的调用在普通竞争下等到拿到；配置 fence 的 `Busy pins_tightened` 仍立即返回 | `layerfs-persistence/tests/writer_admission.rs::queued_writers_outlive_the_old_window_and_all_succeed` |
| `quarantine_is_an_alert` | 隔离区有一条链接时，status 的 warnings 点名它，stderr 有一行，且这次启动没有对那个影子仓库跑 `git gc`、`worktree prune` 或 `git commit` | 新增 |
| `locks_released_on_return_error_and_panic` | 处理器正常返回、返回 `Err`、panic 之后，repo 写锁与会话队列都已释放；随后的请求不是因为中毒而 `Busy`；原错误原样返回 | `layerfs-telemetry/tests/observations.rs::optional_windows_release_on_return_error_and_unwind` |
| `second_instance_refused_then_reacquired` | 持有期间第二个进程得到 `Exists`（reason `daemon_running`），不是 `Busy`；停机后 1 秒内新进程能拿到锁并 bind | `layerfs-telemetry/tests/platform.rs::concurrent_final_handles_release_the_owned_writer` |
| `concurrent_sessions_different_files_all_commit` | 多个会话同时 checkpoint，各改不同文件，全部成功，改动都在 | `layerfs-daemon/tests/concurrent_commits.rs::concurrent_fs_writes_of_different_files_all_publish` |
| `lost_rpc_reply_is_not_replayed` | 写方法已完成但连接断开：daemon 不重放；另一个客户端的 `status` 只报告现状，不替那次丢失的回复裁定 | `layerfs-daemon/tests/mount_control.rs::original_lost_control_reply_is_not_replayed_or_settled_by_an_observer` |
| `status_sees_in_flight_without_cancelling` | checkpoint 进行中时另一个调用的 `status` 能看到进行中；同一时刻的 `rm` 排队而不是在产生效果之前以 `Busy` 拒绝；checkpoint 随后完成 | `layerfs-daemon/tests/mount_control.rs::another_control_channel_observes_running_commit_and_refuses_unmount_before_effect` |
| `e2e_checkpoint_restore_matches_oracle` | 真实 `git-stratad` 与 CLI：`new`、外部进程改工作区、经 socket `checkpoint`、再 `restore` 到新目录，结果与独立 oracle 一致。没有 Linux 安装、Store 安装或认证握手 | `layerfs-daemon/tests/r5_1_actual_daemon_commit.rs::r5_1_the_actual_daemon_commits_a_change_by_external_bash_and_a_fresh_mount_is_exact` |
| `repo_write_lock_is_first_come_first_served` | 同一 repo 的写请求按到达顺序执行 | `layerfs-persistence/tests/writer_admission.rs::queued_writers_are_admitted_first_come_first_served` |
| `shutdown_fails_queued_lets_holder_finish` | 停机时在跑的请求先完成；排队的以 `ReadOnly`（reason `shutting_down`）失败；停机之后的新连接被拒 | `layerfs-persistence/tests/writer_admission.rs::closing_the_store_fails_every_queued_writer_typed_and_lets_the_holder_finish` |
| `checkpoint_during_publish_does_not_cancel` | publish 的 fetch/检查/commit/push 阶段，同一会话的 checkpoint 与 `rm` 排队，publish 不被取消，也不返回错误码；建造缺口里 checkpoint 可以跑完，`rm` 仍等到 `publishing` 清除（「T10 publish / T13 daemon (from 3d)」，缺口是 D14） | 新增 |
| `no_auth_facade_observation` | 信封没有 scope、token 或 observed 标记。同 uid 的 JSON lines 即连接 | `layerfs-api/tests/observed_control.rs::facade_observation_is_explicit_and_does_not_persist_on_channel` |
| `no_auth_reply_token` | 答复没有 token 校验阶段 | `layerfs-api/tests/observed_control.rs::observed_reply_keeps_original_exact_token_validation` |
| `no_linux_install_path` | 没有受保护配置、Store 安装或 Linux 二进制安装。未改动不由 daemon 跑安装来证明 | `layerfs-daemon/tests/kernel_application.rs::actual_daemon_install_hello_bind_status_no_constructor_and_session_end` |
| `no_auth_observation_identity` | 没有观察身份或 worker 槽。状态经 `status` | `layerfs-daemon/tests/observed_application.rs::equal_calls_and_reused_slot_have_distinct_public_observation_identity` |
| `no_auth_diagnostic_sink` | 没有诊断 sink。不重放、不替未知回复定论，由 `lost_rpc_reply_is_not_replayed` 承载 | `layerfs-daemon/tests/observed_application.rs::diagnostic_sink_failure_does_not_repeat_or_hide_successful_bind` |
| `no_auth_traced_diagnostic` | 没有 traced 诊断层。连接是普通的 unix socket | `layerfs-daemon/tests/observed_application.rs::traced_diagnostic_failure_is_reported_and_keeps_the_connection` |
| `no_auth_traced_scope` | 答复不带遥测 scope | `layerfs-daemon/tests/observed_application.rs::traced_records_share_the_scope_and_untraced_replies_stay_plain` |
| `failure_keeps_scene_no_replay` | 失败保留现场，不重放（不变量 6）。没有诊断围栏 | `layerfs-daemon/tests/observed_application.rs::resource_and_output_failure_preserve_original_status_reply` |
| `daemon_does_not_idle_exit` | 空闲不退出。`KeepAlive` 为真。没有「Workspace 绑定让进程保持」的关系 | `layerfs-daemon/tests/observed_application.rs::an_idle_daemon_exits_and_a_workspace_keeps_it` |
| `no_binary_frame` | 没有 8192 字节定长记录，也没有截断前缀校验。一行一个 JSON | `layerfs-bridge/tests/control_records.rs::commands_are_bounded_exact_and_reject_every_truncated_prefix` |
| `no_binary_reply_frame` | 没有定长答复。不确定的发布由 status 报出、不重放 | `layerfs-bridge/tests/control_records.rs::replies_preserve_scoped_status_conflict_and_known_publication` |
| `no_binary_tag_extension` | 没有二进制 tag。字段增补由 serde 承担，未知字段是 RPC `Failed` | `layerfs-bridge/tests/control_records.rs::duplex_block_is_additive_and_bounded_fields_are_refused_before_send` |
| `no_branch_page_frame` | 没有 Branch 分页。RPC 一次返回 JSON | `layerfs-bridge/tests/control_records.rs::branch_page_bounds_are_checked_before_encoding_or_allocating_records` |
| `no_tcp_nodelay_auth` | 不用 TCP，不设 `TCP_NODELAY`，没有认证握手 | `layerfs-bridge/tests/duplex.rs::successful_duplex_channels_enable_nodelay_on_both_authenticated_sockets` |
| `no_noise_window` | 没有 Noise 记录或固定密文窗 | `layerfs-bridge/tests/duplex.rs::authenticated_duplex_records_stream_beyond_one_window_with_fixed_buffers` |
| `no_nonce_record_limit` | 没有 nonce，没有记录上限。超帧是 `TooLarge`，不是 RecordLimit | `layerfs-bridge/tests/duplex.rs::oversized_unattempted_record_does_not_consume_a_nonce` |
| `confirm_is_not_channel_auth` | 没有对端静态身份。需要人的动作走 confirm，与 socket 无关 | `layerfs-bridge/tests/duplex.rs::wrong_static_identity_fails_the_actual_handshake` |
| `no_encrypted_record` | 没有加密记录帧，也没有双方向隔离 | `layerfs-bridge/tests/duplex.rs::malformed_record_quarantines_both_directions_before_body_allocation` |
| `no_tamper_replay_frame` | 没有认证记录的篡改检测。不重放由不变量 6 承担 | `layerfs-bridge/tests/duplex.rs::corrupted_authenticated_record_retains_the_crypto_failure_without_replay` |
| `no_duplex_eof_fence` | 没有 duplex 的终端 EOF 或平台 fence | `layerfs-bridge/tests/duplex.rs::terminal_reply_retains_eof_and_original_platform_fence_outcome` |
| `no_duplex_trailing_byte` | 没有 wait_peer_end，也没有终端多余字节状态机 | `layerfs-bridge/tests/duplex.rs::terminal_trailing_input_keeps_original_byte_work_and_has_no_second_read` |
| `no_duplex_read_timeout` | 没有 wait_peer_end 的读超时阶段 | `layerfs-bridge/tests/duplex.rs::terminal_read_error_keeps_phase_and_original_fence_attempt` |
| `no_observed_prefix` | 没有 observed scope 前缀。一行 JSON 就是请求 | `layerfs-bridge/tests/observed_records.rs::one_checked_scoped_layer_preserves_point_request_capacity` |
| `no_observed_wrapping` | 没有 observed 包裹，也没有内层 tag | `layerfs-bridge/tests/observed_records.rs::observed_lifecycle_and_nesting_are_rejected_before_inner_decode` |
| `no_zero_scope` | 没有全零 scope 的拒绝阶段 | `layerfs-bridge/tests/observed_records.rs::zero_scope_is_rejected_before_inner_body_decode` |
| `no_cleanup_tags` | 没有清理请求的二进制 tag 或 Live/Held/Queued/Gone 状态字节 | `layerfs-bridge/tests/observed_records.rs::cleanup_has_exact_additive_tags_and_checked_state` |
| `no_traced_prefix_tag` | 没有 traced 前缀 tag | `layerfs-bridge/tests/observed_records.rs::traced_observation_differs_only_in_its_prefix_tag` |
| `no_telemetry_beside_reply` | 答复旁边没有遥测 | `layerfs-bridge/tests/observed_records.rs::observed_reply_carries_telemetry_beside_the_unchanged_reply` |
| `concurrent_sessions_are_not_refused_for_a_sibling` | 不同会话的并发调用各答各的，不因为兄弟调用正处在两步之间就被拒 | `sdk/js/test/verify/concurrent_unmount_real.mjs` |
| `same_machine_unix_socket` | stratad 与 CLI 同机，socket 在配置目录，没有 `daemonHost` | `sdk/js/test/trace.mjs::daemon-host` |
| `no_container_daemon_host` | 没有容器回环，也没有 `LAYERFS_DAEMON_HOST` | `sdk/js/test/verify/daemon_host_real.mjs` |
| `readiness_is_socket_connect` | 就绪 = socket 可连接。没有 stderr 标记或子串标记 | `layerfs-sandbox/tests/engine_lifecycle.rs::stderr_and_substring_markers_never_satisfy_readiness` |
| `no_container_archive_of_the_binary` | daemon 是 launchd agent，不把可执行文件打进容器档案 | `layerfs-sandbox/tests/engine_lifecycle.rs::streamed_private_archive_exact_marker_endpoint_and_borrowed_cleanup` |
| `idle_close_is_not_ours` | 空闲关闭不是本 daemon 的行为；重启与对账是 §5.1，不是回收容器 | `sdk/js/test/verify/idle_close_real.mjs` |
| `anchor_advances_after_fetch` | fetch 之后、仍在 repo 锁里，`ChainState` 为 Equal、Leads、Behind 或 Diverged 且 `git.merge_base(o, c)` 是旧锚点的后代时，锚点比较并交换到该 commit；Absent 与 Rewound 不动 | 新增 |
| `observe_failed_does_not_fail_new_or_publish` | `observe_main` 返回错误时 `new` 与 `publish` 仍成功，`data.warnings` 含 `ObserveFailed`；daemon 再观察一次 | 新增 |
| `toolcall_does_not_wait_out_approve_ensure` | `deps_approve` 的 `ensure_target` 冷装期间，该会话的 ToolCall checkpoint 不等待；移动阶段才排队 | 新增 |
| `config_relax_not_applied_on_reload_then_confirmed_without_restart` | reload 调松只记 pending_relax / ConfigRelaxPending，pin 字节不变，不弹框；确认后立即采用，后续 reload 不撤销 | `tests/reload.rs` |
| `config_relax_not_applied_on_restart` | 停机期间把 `deploy_on_push` 从 true 改成 false，重启后推送仍要确认；status 含 `ConfigRelaxPending`；没有弹框 | 新增 |
| `config_relax_does_not_prompt_on_file_change` | 只改 `pins` 所对的配置文件、不发 `config_relax`：`require` 调用次数为 0。调紧立即写回，不要凭据 | 新增 |
| `config_relax_writes_pin_after_validate` | 顺序是 `require`，然后 `validate` 核销，然后才写 `pins.json`。validate 失败则钉的字节不变。confirm 不写这个文件 | 新增 |
| `hint_and_flush_off_callback_thread` | FSEvents 回调里只有 `Inbox::note`。`hint`、`flush`、丢弃 `Watcher` 都发生在请求线程或停机线程。回调里不 `dispatch_sync` 到 Watcher 的队列 | 新增 |
| `release_daemon_has_no_test_seams` | `TEST_SEAMS` 为真的二进制拒绝启动，不听 socket | 新增 |
| `long_hold_named_in_status` | 请求持锁超过锁等待（生产 30 秒）时，`status` 写出方法、repo、开始时间、`origin` 与会话 | 新增 |
| `resolve_move_exclusive_choice` | `abandon` 与 `accept` 都真或都假 → RPC `Failed`，`resolve_failed_move` 没被调用。恰好一个为真才调用，选择与布尔对应 | 新增 |
| `resolve_move_skips_tty_and_confirm` | 不返回 `NotTty`，不调用 `Confirmer`。参数里多一个凭据字段 → RPC `Failed` | 新增 |
| `resolve_move_queues_and_does_not_hold_repo_lock` | 占该会话队列之后才调用；调用时 daemon 不持有 repo 写锁。`Accept` 之后 `Tracker::reset` 再 `watch` | 新增 |
| `chain_resolve_accept_origin_does_not_push` | `AcceptOriginReplay` 与 `AcceptOriginDrop` 的全程 `git.push` 调用次数为 0。drop 与 replay 各只调用一次 ref 事务，不是两次 `update_ref`。replay 的范围是前移之后的 a..c，不是 o..c。事务之前 `Conflict` 时链的字节不变 | 新增 |
| `chain_resolve_restore_pushes_only_fast_forward` | `is_ancestor(o, c)` 为假 → `InvalidInput`（reason `not_fast_forward`），`git.push` 不调用。为真才 `push` 一次，src 是链 ref，dst 是 `publish.branch`。没有第二条强推路径 | 新增 |
| `chain_resolve_restore_is_pinned_against_url_rewriting` | （review-5 N1）现场记下 A 之后（导出暂停时）加一条把 A 改写到 `alt/<名>` 的前缀 `insteadOf`：commit 落在 A、alt 不变；推后核对看到 origin 的目的地变了，原有指向 A 的现场不结清。修之前推送落在 alt | 新增 |
| `standalone_push_refuses_a_url_rewritten_while_staging` | （review-5 N1）单独 `push` 在导出暂停时加一条匹配串恰好是 A 的 `insteadOf`（指向 B）：返回 `InvalidInput`（`url-rewritten`），A、B 都不变，原有指向 A 的现场不结清。修之前推送落在 B、A 的现场被结清 | 新增 |
| `chain_resolve_restore_rule_added_between_check_and_push_is_refused` | （review-6 漏洞 2）restore 推送时，在 gitio 检查之后（`pause_push_after_check`）加一条 `url.<B>.pushInsteadOf=A`，推送之后、推后核对之前（`pause_push_before_record`）删掉：restore 失败，A、B 都不变，原有指向 A 的现场保留。去掉守卫时推送落在 B、restore 报 `pushed`，测试失败 | 新增 |
| `chain_resolve_restore_pushes_to_the_recorded_url_across_a_b_a` | （review-4 F1）现场记下 A 之后（导出暂停时）把 origin 的 `pushurl` 改成 B，推送记录之前（`pause_push_before_record`）再改回 A：commit 落在 A、B 不变，原有指向 A 的现场被结清。修之前推送落在 B、A 不变 | 新增 |
| `chain_resolve_restore_checks_push_deploy` | 钉住的值要确认时，恢复走与 `push` 相同的 `Action::PushDeploy` 核对；不符不推。接受 origin 不弹框 | 新增 |
| `confirmed_push_is_bound_to_the_approved_url`（tests/resolve.rs） | 要确认的 `chain_resolve Restore` 与 socket 上的 `push`：确认通过之后（测试 seam `seams::set_after_confirm`）把 `remote.origin.pushurl` 改到另一个裸仓库 → `NotConfirmed`（`remote_changed`，`detail.now` 是新 URL），链与锚点不变，两个远端都没收到东西；弹框文字带 origin 的 URL；去掉改动后同样的请求推上去（review P1-15） | 新增 |
| `chain_resolve_refs_under_repo_lock` | fetch、那一次 ref 事务、以及恢复的 `push` 都在该 repo 写锁的闭包里。分类没通过时 ref 事务的调用次数为 0 | 新增 |
| `publish_calls_publish_not_stage` | RPC `publish` 调用 `publish::publish`，不调用 `stage`、`check`、`commit`。`Rewound` / `Diverged` 原样交出 `InvalidInput`（`chain_rewound` / `chain_diverged`），daemon 不选链顶，也不选 origin 的 tip 当 B | 新增 |
| `holder_origin_request_vs_background_at_the_locks`（tests/locks.rs） | 取锁线程有请求作用域（含零等待的 `try_repo`，如 `publish_plan`），或只有请求标签（`new`/`add` 的分发线程）：`origin` 为 `request`，方法与会话取请求的。都没有（main-sync、对账的 gc、catch-up）：`background`，方法是 `daemon` 或 `try_repo` 给的名字 | 新增（status-bar §11.1） |
| `subject_names_the_hold_and_nests_without_touching_long_waits`（tests/locks.rs） | `with_subject` 的会话出现在 `holds[].session`、`LongHold.session` 与等待者 `Busy` 的 `holder_session` 上；嵌套、unwind 之后都恢复；`LongWait` 仍记请求自己的会话 | 新增（status-bar §3.1、§12.7） |
| `long_hold_rule_by_origin_and_exempt_work`（tests/locks.rs） | 请求持锁（含 `publish`）超过锁等待即 `LongHold`；后台持锁到 `background_hold_max` 才算；做长活的持锁只看长活当前一步的时长，且这一步最多从拿锁时算起（一步早于拿锁、持锁还短：不算）；建会话只豁免同一请求 id 的持锁，别的请求的不豁免 | 新增（status-bar §3.1、§12.1、Q16） |
| `catch_up_move_hold_has_session_and_activity`（tests/activity.rs） | catch-up 的移动停在 `move.prepare`：tool 的持锁是 `catch_up`、`background`，会话是被移动的那个；`activity` 恰好一条 `move`（`cause: catch_up`，`phase: prepare`）；`daemon_status` 在移动持锁时照常回答（5 秒内）；这一轮跑完 `activity` 与 `holds` 都空 | 新增 |
| `sync_move_hold_is_exempt_until_its_step_passes_the_max`（tests/activity.rs） | `sync` 的移动只有一条 `move`（`cause: sync`）；持锁超过锁等待也不 `LongHold`；`background_hold_max` 改短之后才 `LongHold`（`origin: request`，会话） | 新增 |
| `publish_hold_past_the_lock_wait_is_long_hold`（tests/activity.rs） | Q16：publish 停在 `commit_tree` 之前，持锁超过锁等待即 `LongHold`（`publish`、`request`、会话），`activity` 有一条 `publish`；它自己之后的 rebase 移动是 `cause: publish` | 新增 |
| `new_and_add_holds_are_their_requests`（tests/activity.rs） | `new`、`add` 的持锁是 `request`，方法 `new`/`add`（`add` 带会话）；`session_create` 带当前一步与会话；建完会话之后 main-follow 的持锁不再豁免，超过锁等待即 `LongHold`（`new`/`add`、`request`） | 新增 |
| `add_hold_inside_its_session_creation_is_exempt`（tests/activity.rs） | `add` 建会话的 `observe` 一步持 front 的锁（停在 main 记录的 compare-and-swap 前）：持锁超过锁等待也不 `LongHold`，`session_create` 在 `observe` 步；`background_hold_max` 改短之后才 `LongHold`（`add`、`request`、会话） | 新增 |
| `deps_install_shows_while_it_runs`（tests/activity.rs） | main-sync 安装期间有一条 `deps_install`（`background`，`proposal` 为字符串），不持锁；装完清空 | 新增 |
| `deps_rollout_parents_its_moves`（tests/activity.rs） | `deps_approve` 的 rollout：`deps_rollout`（`sessions: 1`，`done: 0`，正在移动的会话）与它的 `move`（`cause: deps`）；持锁超过锁等待也不 `LongHold` | 新增 |
| `activity_entry_removed_on_panic`（tests/activity.rs） | 移动里 panic：回答是处理器 panic，`activity` 与 `holds` 都空 | 新增 |
| `long_hold_and_lock_hold_read_old_payloads`（src/startup.rs） | 旧 daemon 的 `LongHold`、`LockHold`（没有 `origin`、`session`、`elapsed_ms`）照样读出，缺的为 None | 新增 |

`second_exporter_waits_then_busy_never_exists` 不在本表。后写的裁定把它交给 session 的登记时去重（「T13 / T10 notes (from gitio 60b1cf5)」），本文不再写。

3d `interrupted_transfer…` 的并发导出半边同样归 session，不归本文。

## 8. 实现任务（TDD）

### Task 1: RPC 信封与方法表

**Files:**

- Create: `crates/strata-daemon/src/rpc.rs`
- Test: `crates/strata-daemon/tests/rpc.rs`

**Interfaces:**

- Consumes: 无上游。`Code` 不增加
- Produces: §3 的信封、`RpcReject`、`MAX_FRAME`、表里的 19 个方法名

- [ ] **Step 1: 写失败的测试**：`no_auth_facade_observation`、`no_auth_reply_token`、`no_binary_frame`、`no_binary_reply_frame`、`no_binary_tag_extension`、`no_branch_page_frame`、`no_tcp_nodelay_auth`、`no_noise_window`、`no_nonce_record_limit`、`no_encrypted_record`、`no_tamper_replay_frame`、`no_duplex_eof_fence`、`no_duplex_trailing_byte`、`no_duplex_read_timeout`、`no_observed_prefix`、`no_observed_wrapping`、`no_zero_scope`、`no_cleanup_tags`、`no_traced_prefix_tag`、`no_telemetry_beside_reply`、`no_auth_observation_identity`、`no_auth_diagnostic_sink`、`no_auth_traced_diagnostic`、`no_auth_traced_scope`、`confirm_is_not_channel_auth`、`same_machine_unix_socket`、`no_container_daemon_host`、`readiness_is_socket_connect`、`no_container_archive_of_the_binary`。未知方法断言 `error.rpc == "UnknownMethod"` 且没有 `code`。参数坏断言 `Failed`。超帧断言 `TooLarge`。
- [ ] **Step 2: 跑测试，确认失败**

Run: `cargo test -p strata-daemon --test rpc`

Expected: FAIL（方法未定义）

- [ ] **Step 3: 写让测试通过的最少实现**：§3 的一行一个 JSON。不抄 tgrep 的 jsonrpc 字段。
- [ ] **Step 4: 跑测试，确认通过**

Run: `cargo test -p strata-daemon --test rpc`

Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add crates/strata-daemon/src/rpc.rs crates/strata-daemon/tests/rpc.rs
git commit -m "feat(daemon): json-lines rpc envelope"
```

### Task 2: 锁、队列与停机

**Files:**

- Create: `crates/strata-daemon/src/locks.rs`
- Test: `crates/strata-daemon/tests/locks.rs`

**Interfaces:**

- Consumes: `RepoWriteLock`
- Produces: `RepoLocks`、`LOCK_WAIT`、会话队列、`LockHold`

- [ ] **Step 1: 写失败的测试**：`concurrent_checkpoints_same_session_serialize`、`rm_queued_behind_in_flight_checkpoint`、`status_does_not_wait_on_write_lock`、`busy_only_before_first_write`、`locks_released_on_return_error_and_panic`、`repo_write_lock_is_first_come_first_served`、`shutdown_fails_queued_lets_holder_finish`、`long_hold_named_in_status`、`concurrent_sessions_different_files_all_commit`、`concurrent_sessions_are_not_refused_for_a_sibling`、`status_sees_in_flight_without_cancelling`、`checkpoint_during_publish_does_not_cancel`、`toolcall_does_not_wait_out_approve_ensure`
- [ ] **Step 2: 跑测试，确认失败**

Run: `cargo test -p strata-daemon --test locks`

Expected: FAIL

- [ ] **Step 3: 写让测试通过的最少实现**：§4 的 I2–I5、I11，§5.2。写后的等待用测试接缝把 `visible` 设上，不依赖邻居先改 trait。
- [ ] **Step 4: 跑测试，确认通过**

Run: `cargo test -p strata-daemon --test locks`

Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add crates/strata-daemon/src/locks.rs crates/strata-daemon/tests/locks.rs
git commit -m "feat(daemon): repo lock, session queue, busy before write"
```

### Task 3: 启动、单例、Unknown 与隔离

**Files:**

- Create: `crates/strata-daemon/src/main.rs`
- Create: `crates/strata-daemon/src/startup.rs`
- Test: `crates/strata-daemon/tests/startup.rs`

**Interfaces:**

- Consumes: `Store::open`、`quick_check`、`open_publishes`、`gc_repo`、`session::recover`、`Sessions::open`
- Produces: 单例锁、§5.1 的顺序。不产生 `daemon.clean`

- [ ] **Step 1: 写失败的测试**：`unknown_publish_reported_on_restart_not_replayed`、`second_instance_refused_then_reacquired`、`quarantine_is_an_alert`、`release_daemon_has_no_test_seams`、`daemon_does_not_idle_exit`、`idle_close_is_not_ours`、`no_linux_install_path`
- [ ] **Step 2: 跑测试，确认失败**

Run: `cargo test -p strata-daemon --test startup`

Expected: FAIL

- [ ] **Step 3: 写让测试通过的最少实现**：§5.1。gc 在 recover 之后、listen 之前。残留的 `PublishPhase::Running` 改成 `Unknown`，然后报出，不重放。
- [ ] **Step 4: 跑测试，确认通过**

Run: `cargo test -p strata-daemon --test startup`

Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add crates/strata-daemon/src/main.rs crates/strata-daemon/src/startup.rs crates/strata-daemon/tests/startup.rs
git commit -m "feat(daemon): single instance, recover, then listen"
```

### Task 4: 确认、钉住、PATH 与 plist

**Files:**

- Create: `crates/strata-daemon/src/confirm_flow.rs`
- Create: `crates/strata-daemon/src/plist.rs`
- Test: `crates/strata-daemon/tests/confirm_flow.rs`

**Interfaces:**

- Consumes: `Confirmer::require`、`validate`、`probe`；`Action`；`RepoConfig::needs_human_confirm`
- Produces: `install_agent`、`pins.json`、`PinnedFlags`、`DEFAULT_PATH`

- [ ] **Step 1: 写失败的测试**：`config_relax_not_applied_on_restart`、`config_relax_does_not_prompt_on_file_change`、`config_relax_writes_pin_after_validate`，外加：弹框时不持有队列或 repo 锁；action 不符 → `NotConfirmed`；daemon 不返回 `NotTty`；`InstallEnv.path` 等于 D1；plist 含 `Label`、`KeepAlive`、`LimitLoadToSessionType = Aqua`、D1 的 PATH。
- [ ] **Step 2: 跑测试，确认失败**

Run: `cargo test -p strata-daemon --test confirm_flow`

Expected: FAIL

- [ ] **Step 3: 写让测试通过的最少实现**：§5.3 第 4 步、§4 的钉、§5.5 的 `config_relax`、§3 的 plist。不在本文定义 `ConfigRelax`；变体已在 types.md，这条路径能编译。重载把钉放松的仍然不应用，直到 `config_relax`；调紧立即生效。
- [ ] **Step 4: 跑测试，确认通过**

Run: `cargo test -p strata-daemon --test confirm_flow`

Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add crates/strata-daemon/src/confirm_flow.rs crates/strata-daemon/src/plist.rs crates/strata-daemon/tests/confirm_flow.rs
git commit -m "feat(daemon): confirm order, pinned flags, launchd plist"
```

### Task 5: fetch 之后的锚点、观察与告警

**Files:**

- Create: `crates/strata-daemon/src/fetch_after.rs`
- Test: `crates/strata-daemon/tests/fetch_after.rs`

**Interfaces:**

- Consumes: `publish_chain`、`main_tip`、`observe_main`、publish.md @df9f069 §2 第 3 条的一次 ref 事务、`gitio::merge_base`、`is_ancestor`
- Produces: §5.7、`DaemonWarning::AttachOutside`、`AnchorNotAdvanced`

- [ ] **Step 1: 写失败的测试**：`anchor_advances_after_fetch`、`observe_failed_does_not_fail_new_or_publish`、`hint_and_flush_off_callback_thread`，外加 attach 两个 reason 的告警测试（不改 index），以及 `PrePushGuardDisabled` 只报告、不写影子 config。
- [ ] **Step 2: 跑测试，确认失败**

Run: `cargo test -p strata-daemon --test fetch_after`

Expected: FAIL

- [ ] **Step 3: 写让测试通过的最少实现**：§5.7、§5.10。锚点与链同一次 ref 事务，不拆成两次 `update_ref`。
- [ ] **Step 4: 跑测试，确认通过**

Run: `cargo test -p strata-daemon --test fetch_after`

Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add crates/strata-daemon/src/fetch_after.rs crates/strata-daemon/tests/fetch_after.rs
git commit -m "feat(daemon): anchor after fetch, observe warning, attach alert"
```

### Task 6: 端到端与 daemon 不在时的只读

**Files:**

- Test: `crates/strata-daemon/tests/daemon.rs`
- Test: `crates/git-strata/tests/readonly_without_daemon.rs`

**Interfaces:**

- Consumes: 上面各任务的签名；cli 的只读路径（`Store::open_read_only`）
- Produces: 无新签名

- [ ] **Step 1: 写失败的测试**：`e2e_checkpoint_restore_matches_oracle`、`cli_readonly_commands_work_without_daemon`、`lost_rpc_reply_is_not_replayed`、`failure_keeps_scene_no_replay`
- [ ] **Step 2: 跑测试，确认失败**

Run: `cargo test -p strata-daemon --test daemon`

Expected: FAIL

- [ ] **Step 3: 写让测试通过的最少实现**：§5 的启动与请求串起来。只读回退在 cli，断言在 cli 的测试里，契约在本文。
- [ ] **Step 4: 跑测试，确认通过**

Run: `cargo test -p strata-daemon --test daemon`

Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add crates/strata-daemon/tests/daemon.rs crates/git-strata/tests/readonly_without_daemon.rs
git commit -m "feat(daemon): rpc, locks, and unknown-publish report"
```

### Task 7: `resolve_move` 与 `chain_resolve`

**Files:**

- Create: `crates/strata-daemon/src/resolve.rs`
- Test: `crates/strata-daemon/tests/resolve.rs`

**Interfaces:**

- Consumes: `session::resolve_failed_move`、`MoveResolution`、`publish_chain`、`gitio::is_ancestor`、`gitio::push`、`gitio::fetch`、publish.md @df9f069 §2 第 3 条的一次 ref 事务、`Git::replay_commits`（D18）、`Action::PushDeploy`、`publish::publish`
- Produces: `ChainChoice`。不加 `Code`

- [ ] **Step 1: 写失败的测试**：`resolve_move_exclusive_choice`、`resolve_move_skips_tty_and_confirm`、`resolve_move_queues_and_does_not_hold_repo_lock`、`chain_resolve_accept_origin_does_not_push`、`chain_resolve_restore_pushes_only_fast_forward`、`chain_resolve_restore_checks_push_deploy`、`chain_resolve_refs_under_repo_lock`、`publish_calls_publish_not_stage`
- [ ] **Step 2: 跑测试，确认失败**

Run: `cargo test -p strata-daemon --test resolve`

Expected: FAIL（方法未定义）

- [ ] **Step 3: 写让测试通过的最少实现**：§5.5 的两段。接受 origin 的路径里没有 `git.push`。恢复只在 `is_ancestor(o, c)` 时推，argv 交给 gitio，daemon 不加强推参数。
- [ ] **Step 4: 跑测试，确认通过**

Run: `cargo test -p strata-daemon --test resolve`

Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add crates/strata-daemon/src/resolve.rs crates/strata-daemon/tests/resolve.rs
git commit -m "feat(daemon): resolve_move and chain_resolve"
```

## 9. 构建者决定记录

| 决定 | 选择 | 理由 | 日期 |
| --- | --- | --- | --- |
| D1 显式 PATH | `HOME/.bun/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin` | launchd 没有用户 PATH。git 与 cargo（含 clippy、rustfmt，与 rustup 同版本）在 Homebrew；bun 不在 Homebrew，在 `~/.bun/bin`（2026-10-26 真机安装时改正：原先写「bun 在 Homebrew」不对，第一次 `new` 因此失败）[实现时补的决定]。`~/.cargo/bin` 仍不在里面；fvm 的 Flutter、staff-api 的 php 在配置里写绝对路径。配置以后可以覆盖 | 2026-10-23；2026-10-26 改 |
| D2 影子仓库漂移只报告 | 不重钉 `hooksPath`，不要求 gitio 加函数 | gitio @1cd5ac5 写明不修。重钉会与 husky / lefthook 对打，并且要往活的影子仓库写。status 已有 `MirrorDrift` | 2026-10-23 |
| D3 帧上限 | 16 MiB，超过 → `TooLarge` | types.md 把帧上限指给 daemon，又不许加码。16 MiB 装得下一次大的 diff，又挡得住不换行的灌入 | 2026-10-23 |
| D4 params 未知字段 | RPC `Failed` | 打错的字段若被忽略，cli 与 daemon 会各跑各的。冻结表的字段就这些 | 2026-10-23 |
| D5 gc 保留期 | 14 天 | design §7 交给构建者。store 的 `keep` 要一个值；Removed 会话与 BeforeRemove 的内容留两周 | 2026-10-23 |
| D6 残留的 Running | 启动时 `set_publish_phase(Running → Unknown)`，然后当 Unknown 报出，不重放 | store 允许这条边。留下 Running 不是不变量 6 的不确定状态，下一次 publish 会一直 Busy，没有命令能清。旧的「不改行」撤回 | 2026-10-23 |
| D7 plist 的 RunAtLoad 与 ProcessType | 都写上 | `KeepAlive` 与 `Aqua` 是裁定。没有 `RunAtLoad`，bootstrap 之后不一定起来。`Interactive` 让认证框画得出。Label、PATH、socket 路径不是这条决定 | 2026-10-23 |
| D8 写前与写后的等待 | 同一 RPC 里第一次 `with_write` / 占队列在 `visible == false` 时有界，之后无界 | trait 上没有 `note_visible_write`，邻居不能反向依赖 daemon。前提：第一次取锁在第一次可见的写之前。打破前提时走 §2 的上游要求 | 2026-10-23 |
| D9 `remove` 的锁内再核对 | 调用前核对一次；锁内由 `remove` 核对 action | session 要求调用时不持锁，锁又不可重入。confirm.md D2 的选择器窗口留着，不发明 session 没有的回调 | 2026-10-23 |
| D10 按需 quick_check | 只有 `daemon_status` 的 `verify: true` 调用 `quick_check` | 启动时的检查是 `Store::open` 看 `store/clean-shutdown`。标记不在它就跑，失败返回 `Corrupt`，daemon 不听。daemon 不再建 `daemon.clean` | 2026-10-23 |
| D11 钩子等 checkpoint | 做完再回答 | 先应答会把下一次调用的早期写入算进这一次。没有路径清单的冷扫大约 0.20 秒，超出 200 ms，阶段结束时告诉用户 | 2026-10-23 |
| D14 publish 的建造缺口 | 建造前放开队列与 repo 锁；`rm` 仍等 `publishing`；checkpoint 在缺口里可以跑 | 同时满足「不持队列等建造锁」和「不取消进行中的 publish」。3d 那条在 commit/push/move 阶段仍是排队 | 2026-10-23 |
| D15 一次一把 repo 锁 | 按批次里的 repo 顺序，做完一个再拿下一个 | 一组跨 repo 时两把锁没有裁定过的顺序。一次一把不会死锁 | 2026-10-23 |
| D16 小时对账不写 checkpoint | 只刷新 Tracker 缓存 | `CheckpointReason` 没有小时这一项。发明一种会写出人没要的检查点 | 2026-10-23 |
| D17 停机时排队的写 | `ReadOnly`，reason `shutting_down` | types.md 没有 Closed。`ReadOnly` 含「写被拒绝」。映射说在这里 | 2026-10-23 |
| 对账间隔 | 1 小时 | 初稿已定，落实 design §6.2 交给构建者的间隔 | 2026-10-23 |
| 第二个进程的码 | `Exists`，不是 `Busy` | 矩阵写明码由本文定，且 `Busy` 只用于写锁。`Exists` 是「要建的已经在」里最近的一个 | 2026-10-23 |
| D18 重放函数 | `Git::replay_commits(exclusive_base, tip, onto) -> Result<CommitOid>` | 见下。gitio @1cd5ac5 没有这个函数。daemon 不起 git | 2026-10-23 |
| D19 链处理的 reason | `not_rewound_or_diverged`、`no_replay_range`、`not_fast_forward`，码都是 `InvalidInput` | 控制器不许加码。这三种都是写链或推送之前的具名拒绝 | 2026-10-23 |
| D20 没有待调松仍叫 `config_relax` | `InvalidInput`，reason `not_relaxed`，不弹框 | 文件变了不弹框。没有待接受的调松时，显式命令也不该弹出一个空框 | 2026-10-23 |
| D21 确认绑定展示过的链顶（review H2） | `push`、`publish`、`chain_resolve` 带 cli 展示过的链顶 `shown`（没展示链 = `null`，缺省同 `null`）。要确认时，repo 锁里读到的链顶不是它 → `NotConfirmed`（reason `chain_moved`，detail `confirmed`/`now`），不暂存、不提交、不推。`publish` 在 `strata_publish::publish_bound` 里、fetch 之后核对 [实现时补的决定] | 凭据只有 `PushDeploy { repo, branch }`，不含提交；只比 daemon 自己弹框前读的链顶，盖不住"cli 展示之后、daemon 读之前"那段，人会推出没见过的提交 | 2026-10-23 |
| D23 推送去记下的地址（review-4 F1） | 单独 `push` 与 restore 先读 `PushDest`、写进 `push.json`，再把其中的 `push_url` 原样交给 gitio 推送（`push_published_to` / `push_recorded_to`）；结清只看这个地址，不在推送之后重读 config | review-4 F1：gitio 原先在发送前再读一次 config，期间地址变了（A→B，或 A→B→A）会让记录与实际目的地不一致，进而留错现场或结清错现场。一次读、一处用，记录就是真相 | 2026-10-24 |
| D24 钉住推送地址、恢复推后核对（review-5 N1） | gitio 推送时把记下的 `push_url` 钉住，不让 git 再按 `insteadOf` 改写；结清之前重读 `PushDest` 须不变、`push_url_exact` 须为真 | review-5 N1：git 对命令行地址仍套改写规则，推送可能去了 B 而记录写着 A；D23 去掉了推后重读，改写规则就会让旧的 A 现场被错误结清。钉住修根因，推后核对兜底查与推之间的窗口 | 2026-10-24 |
| D25 检查与推送用同一份 config（review-6 漏洞 2） | gitio 推送子进程带守卫 `pre-push`（经 `GIT_CONFIG_COUNT` 设 `core.hooksPath`，转给人的钩子之前撤掉）：git 读完 config、算好改写、发送之前，守卫核对它要去的地址等于记下的 `push_url`，不等就什么都不发（`InvalidInput` `url-rewritten`），等于再跑人自己的 `pre-push`。另把老式 `remotes/<名>`、`branches/<名>` 文件也算作同名 remote（review-6 漏洞 1） | review-6：检查（一个 git 进程）与推送（另一个）之间加、推完又删的规则能把推送带到 B 并让 A 的现场被结清。不可变快照做不全：仓库自己的 config 没有环境变量能换，要冻结只能换私有 git 目录，会改变钩子与凭据的环境；在推送进程内、它唯一一次 config 读取之后核对实际目的地，是同一份 config，没有窗口，且覆盖所有来源。代价：被改写时 git 已连上 B 读 ref 广告（不发对象）（review-7 起人的钩子与其中再起的 git 看不到守卫的覆盖） | 2026-10-24 |
| D22 冲突后修好重跑（review H4） | 仍按仓库逐个发布，不做跨仓库原子（用户 2026-10-23：主要用户是 agent，冲突 → 修 → 继续）。某个仓库失败，错误 detail 带 `repo`（停下的仓库）和 `published_before`（这次已提交的仓库及 commit / push）。重跑同一个批次：按选择子逐个判断，用 stage 自己的选择规则（`strata_publish::selection::selects`，只读查询，daemon 不调 stage：精确路径、改名来源、目录下的一切）（review-2 N1）。选中了当前 checkpoint 任何条目的选择子（新内容或改过的内容，目录选择子下新加的文件也算）照常交给 stage；什么都没选中的选择子（会话在那里的内容等于基线），只有在“同一会话、同一仓库、最新一条 `done` 且有 commit、提交过它之下文件（`outcome.paths`，且在那次该会话的某个选择子之下）的 publish 行”里，这些文件在那个 commit 里的 mode 和 blob 与 checkpoint 基线完全相同，才算已经落地并从批次里去掉——按内容比，不按路径名。一个片段的选择子全部去掉就跳过，写进回复的 `already_published`；部分去掉的，剩下的选择子照常发布（落地了 {a, b}、之后只改了 a，重跑只提交 a，不会因 b 而 `NoMatch`）。内容不同（例如落地后别人在上游又改了它）或从没落地的、拼错的选择子，留在批次里，stage 照常 `NoMatch` [实现时补的决定]。会话没被 rebase（Waiting）时 publish 返回 `NoCommit`，若该仓库的每个片段都被同一会话的某条 `done` 行覆盖（选择子相等或一个在另一个之下），也算 `already_published`（`NoCommit` 说明与链上内容无差别，不丢内容）。全部落地 → `ok`，`published` 为空。跳过的仓库不要确认 [实现时补的决定] | 第一次冲突后重跑，已经落地的仓库 checkpoint 已被 rebase 清空，整次 `NoMatch`，agent 卡住；或者重复提交 | 2026-10-23 |
| D26 缺钉要确认（review P0-1） | 没有 `pins.json`、或文件里没有某个 repo 名时，该 repo 钉成配置值但 `confirm = true`，配置更松就记 `ConfigRelaxPending`，只有 `config_relax`（Touch ID）能采用；cli 的 `needs_confirm` 对缺文件、缺名一律要确认。改名的 repo 按新名算缺钉 | 原来第一次启动（或删掉文件后的启动）直接采用配置，删文件/改名再调松配置就绕过了 Touch ID，与 help/README "缺钉算要确认" 矛盾。代价：全新安装时 `confirm = false` 的 repo 要各做一次 `git-strata config relax R`。否决：按"store 是否新建"判断首装（删 store 也能绕过）；按路径把旧名的钉迁给新名（路径也能改） | 2026-10-27 |
| D27 连接有上限、结束即释放（review P1-3） | 服务循环（和等待期的应答器）同时最多服务 `MAX_CONNS = 128` 个连接，满了就不 accept，客户端在 listen backlog 里等；为停机保留的连接克隆在连接结束时删掉 | 原来每个连接的克隆一直留到停机（fd 泄漏），线程数没有上限。否决：给连接加读超时（peer 拥有连接，长等待是合法的） | 2026-10-27 |
| D28 du 的锁只有一个顺序（review P1-4） | `Du` 的三把锁固定按 `recorded` → `scan` → `cache` 取；`report` 先读扫描队列再拿 cache 锁，不在 cache 锁里拿 scan 锁 | 原来 `report` 持 cache 再拿 scan，而 `scan_json`/扫描收尾持 scan 再拿 cache，`du` 和 `status` 并发时会 ABBA 死锁（单测可复现）。否决：合并成一把锁（扫描收尾要长时间持 scan） | 2026-10-27 |
| D29 启动清理残留 ref 锁、停机宽限 900 s（review P1-5） | `Daemon::start` 在第 8 步前、持实例 flock，对每个 repo 在其写锁下删掉 mtime 早于本次启动的 `refs/strata/**/*.lock`，各记一条 `StaleRefLock` 告警并打印一行；比启动新的锁留着（可能是活着的 `git pack-refs`）。plist 写 `ExitTimeOut = 900` | 原来 SIGKILL（launchd 默认约 20 s 的宽限、断电、自己的 killpg）落在 prepare 与 commit 之间就留下锁，git 和 daemon 都不清，之后那条 ref 的事务全失败、`rm` 卡在 pin CAS。只有 daemon 写 `refs/strata/`，所以启动时清是安全的。否决：拒绝 `daemon stop`（launchd/重启不经过它） | 2026-10-27 |
| D30 等待期应答器先起（review P1-6） | `main` 拿到实例锁后、第一次 `prepare_locked` 之前就 `waiting::answer_early`（bind + 应答 `Busy starting`），失败才在第一次出错时再试；apfs 内部 `EINTR` 重试最多 64 次 | 原来第一次出错才 bind：第一次尝试卡在 TCC 里时 socket 一声不响，`daemon status` 只能超时；apfs 的 `retry` 无限重试 EINTR，外层有界的 `retry_eintr`/启动等待回不来、也看不到 SIGTERM | 2026-10-27 |
| D31 写者中毒就退出重启（review P1-7） | `serve` 的接受循环每轮看 `store.is_poisoned()`；中毒就停止接受、排空在途连接、告警一次，以 `Unknown{reason:"store_poisoned_restart"}` 返回，`main` 以失败退出，launchd `KeepAlive` 拉起新进程重开 store（没有干净关停标记，所以跑 quick_check）。已有 `stop` 或 `restart` 封口时依 §5.9 保留选定的退出码（0 或 75），记录收尾错误。 | 原来中毒之后 daemon 一直活着，每个写都 `Unknown poisoned`，直到有人手动重启；进程内重开不行：Turso 每进程每文件一个 `Database`，不会重跑 WAL 恢复 | 2026-10-27 |
| D32 重跑过滤容忍已被清掉的提交（review P1-8） | `landed_content` 读最新 `Done` 行的提交时，`tree_of`/`tree_items` 报 `NoSuchCommit`/`NoSuchPath` 就当作“证明不了已落地”，返回 `None`：选择器留着，由 stage 如实回答（`NoMatch`/`NoCommit` 后的 H4 兜底） | 那个提交被 replay 或 `chain --accept-origin drop` 挪出链、再被 git gc 清掉后，同一会话任何“内容没变”的选择器都让整个 publish 以 `NoSuchCommit` 失败，agent 只能改文件或开新会话 | 2026-10-27 |
| D33 全局 gc 只在人要求时跑（review GS-09，P1-12） | `Store::gc`（删已移除会话过了保留期的行与 checkpoint、已决提议、已结束的尝试、旧 gc 记录、无引用的 blob、`store/tmp`、trash，再做 2 GiB 的 blob 校验）此前没有调用方。现在只由 `gc` 方法在 `store = true` 时调用（`git-strata gc --store`），保留期 `STORE_GC_KEEP` 30 天，比 `GC_KEEP` 长：删掉的 checkpoint 无法重建。启动、对账循环都不调它。`dry_run` 先给 `gc_preview`（只读、不记 `gc_runs`）。trash 步改用与 `gc_trash` 相同的引用集（行与 git 链接），被点名的条目记进 `trash_refused`。在跑的发布、Unknown 的发布点名的会话照 store.md §5.11 留着。自动定期跑留待人决定。测试：`store_gc_is_opt_in_and_previews_first`（daemon）、`gc_preview_counts_and_writes_nothing`、`gc_trash_step_spares_referenced_trash`（store）、cli 的 `shape_is_this_doc_not_a_golden` |
| D34 推送记录先落盘再推送（review GS-10，P1-13） | `with_staging` 写 `push.json` 走 临时文件 → 写入 → F_FULLFSYNC（卷不支持就 fsync）→ 改名 → F_FULLFSYNC 暂存目录与其父目录 `daemon/push/`；任何一步失败：删掉目录、返回错误、不导出不推送 | 原来是 `fs::write` 不 fsync：推送已到远端后断电，重启时没有暂存目录，这次结果不确定的推送永远不会被报告。测试 `standalone_push_needs_a_durable_scene_record`（seam `set_scene_sync_fails` 让 fsync 报 EIO：推送被拒、origin 不变、不留目录；关掉后正常推送） |
| D35 确认绑定推送 URL（review P1-15） | `push`、`publish`、要确认的 `chain_resolve Restore`：弹框前读 origin 推送 URL 放进 `PushDeploy.url`（弹框文字显示它，用户信息写成 `***`）。`push` 与 `Restore` 在 repo 锁里、暂存之前用 `check_approved_url` 比此刻的推送目标，`publish` 由 publish 的闸门比（publish.md D20）；不同 → `NotConfirmed`（`remote_changed`，detail 的两个 URL 去掉令牌），不暂存、不推。测试 seam `seams::set_after_confirm` 在确认通过之后跑一个钩子 | 原来凭据不含远端：弹框之后改 `remote.origin.pushurl`，批准的推送会去别处 | 2026-10-27 |
| D36 描述符用完时不卡死（事故 2026-10-27） | 启动时把软 `RLIMIT_NOFILE` 抬到 `min(10240, 硬上限)`（`raise_fd_limit`，launchd 默认 256）。accept 循环遇到 EMFILE/ENFILE：每 10 s 至多记一行（次数、当前描述符数、连接数），退避 20 ms 翻倍到 1 s，放掉一个预留的 `/dev/null` 描述符让下一次 accept 有位置；预留重开不了时，进来的客户端得到 `Busy`（`reason = too_many_open_files`）并被关掉；`try_clone` 失败也答 `Busy`，不再静默关闭。`daemon_status` 多一个 `fds: { open, limit, accept_errors }` | 原来 EMFILE 时每 20 ms 静默重试；macOS 上 accept 失败会直接关掉那个客户端，CLI 看到 `socket_closed`，daemon 自己不留任何记录。测试 `tests/fds.rs`：60 轮 status/files/grep/daemon_status 描述符数不涨；压到上限时客户端得到 `Busy` 或关闭而不挂住，放开后恢复服务 |
| D37 plist 设 `SoftResourceLimits.NumberOfFiles = 10240`（事故 2026-10-27） | LaunchAgent 的 plist 写入软描述符上限 10240（与 `FD_LIMIT` 同值），硬上限不动；`raise_fd_limit` 仍在启动时兜底 | 已装的 plist 要重新 `install` 并重启 daemon 才生效；在那之前由 `raise_fd_limit` 生效 |
| D38 记录创建会话的 agent（2026-10-27） | `new` 多一个可选的 `agent`（`NewParams.agent`，`#[serde(default)]`），校验成 `AgentName` 之后交给 `Sessions::new_as`，存进 `sessions.agent`（store schema v2，store.md §4.4a）。`daemon_status` 多一个 `features: ["new.agent"]`，cli 据此决定发不发这个字段。启动时 `Store::open` 迁移 v1 的库；迁移的 COMMIT 结果不确定（`reason = "migration_commit"`）时不在进程内等待重试（`waiting::retryable` 排除它），daemon 退出由 launchd 重启，新进程重跑 WAL 恢复再看版本 | 旧 daemon 的 `NewParams` 是 `deny_unknown_fields`，收到 `agent` 会拒绝整个 `new`；所以新 cli 先看 `features`，旧 cli 不发也照常工作。测试：`tests/rpc.rs::new_agent_is_an_optional_string`、`tests/daemon.rs::new_records_the_agent_and_daemon_status_lists_the_feature`、`waiting.rs` 的 `retryable` 单测 |
| D39 dev 端口租约（2026-10-28，dev-ports 设计） | 启动时按 config 的 `[dev_ports]`（config.md §2.6，随配置一起校验）给 store 设 `DevPortsPolicy::probing(blocks)`；之后 `new` / `add` 在 store 的事务里给每个新工作区分一块。新 RPC `ports_ensure`（参数 `{session, repo}`）、`ports_reassign`（参数 `{session, repo, checked}`，`checked` 不符时 `Busy lease_changed`，防止一次过期的检查替换掉别人刚换好的租约）排这个会话的队（`with_sessions`），所以与 `rm` 的 Active → Removing → Removed 串行；store 在写事务里再核一次生命周期。`features` 加 `session.ports`。旧 daemon 收到这两个方法回 `UnknownMethod`，在执行任何东西之前；cli 据此报 `Unsupported daemon_too_old`，不必先探 `features`。daemon 只分配端口，不探测谁在监听，也不启动、不杀任何 dev server | 端口租约要在多个会话之间唯一，分配必须在唯一的写者里；排会话的队避免给一个正在删除的会话发新租约 |

### rm-followups（2026-10-29，[实现时补的决定]）

- **追赶循环** `catch_up_loop`：启动时与每 `CATCH_UP_EVERY` = 60 s 一次，对每个仓库不等锁地重建 `rebase_pending`，再对到期的行以 `Auto` 重试（退避 quiet·2^(k−1)，封顶 30 min）；不带 RequestScope；会话锁不等待，拿到后重查；用户的请求到来时让路（下文 “Catch-up gives way to user work”）；没有人在用的会话不跟随 main（下文 “Sessions that nobody uses”）。
- **启动第 10 步**在仓库锁里重建 `rebase_pending`；旧树队列在启动时收入崩溃后留下的 Auto 旧树，按持久化的 `move_activity` 基线判断（缺基线 → 保留）。
- `status`/`ls`/`--brief` 经共享的 `rm_notes` 带上 `last_rm`、`rebase_pending` 行、保留的旧树与 `leftovers`；daemon 把 `rm` 的拒绝/失败写进 `rm_attempts`。
- 自动关闭因 `open_files` 被拒绝时，我在 `auto_close.sessions[S].detail` 中保留去重排序的 `pids` 和与 `rm` 一致的 `open` 明细。写入审计记录和 `rm_attempts` 前，我已遮盖参数中的常见凭据。daemon 写的完成标记和 `last_rm` 均按拒绝当时的记录显示进程、父 pid、命令、持有方式和路径，不按旧 pid 重查进程。我保留其他来源的完成标记。标记仍限 2000 个 UTF-8 字节。

### Catch-up gives way to user work

A catch-up move holds its session's queue place and its repo's lock while it
runs. What a user waits for goes first. `handlers::UserFirst` (the daemon's
`strata_publish::pending::Pace`) gives each move one flag, which goes up for
good when

- a request queues for a lock that the move holds: its repo's lock, or its
  session's place, also for another repo of that session
  (`locks::with_yield_to_requests`). The daemon's own work that queues there
  waits, because a move costs too much to start over for it. So does a checkpoint
  that is not part of a publish: an agent's hook sends one after every command, and
  the move would never be made while the agent is at work;
- a `publish`, `publish_plan`, `publish_prepare`, `publish_execute`, `push` or
  `sync` (not `sync --check`) is admitted, whatever repo it names
  (`Background::move_flag`): clones on one volume slow each other down (apfs.md
  §5.9), so a move of another repo holds it up as well. No move starts while one of
  them runs. One that waits for a human's confirmation does not count until it has
  that;
- a publish of the move's own checkout is admitted, even if it waits for a human.
  Its checkpoint names the base that it was made on, so after the move it would be
  refused, and the human would have confirmed it in vain. The run of a plan
  (`publish_execute`) is left out, because a plan stands when its workspace follows
  main (publish.md, "A move is no edit");
- a drain, its soft phase or handover parking begins, or the daemon ends. The
  pass ends then too.

Somebody always publishes somewhere, which must not keep a session behind for
good. So publishes and syncs elsewhere stop the move of a checkout only while it
has been behind (`first_at`) for less than `OTHERS_FIRST` (10 min), which is well
within the time that a session counts as in use (below). In short, for a move of a
checkout that has been behind for less than that, for one that has been behind for
longer, and for one that a request needs (below):

| What comes | Less than 10 min | Longer | Needed |
| --- | --- | --- | --- |
| a publish or a sync elsewhere | stops it | no matter | no matter |
| a publish of this checkout | stops it | stops it | waits for it |
| a sync of this checkout | stops it | stops it | waits for it |
| another request that queues for one of its locks | stops it | stops it | stops it, unless one that needs it waits already |
| a checkpoint outside a publish, or the daemon's own work, that queues for one of its locks | waits for it | waits for it | waits for it |
| a drain, the end of the daemon | stops it | stops it | stops it |

What waits does so as behind any other writer: at most the lock wait for the first
lock that it takes.

The move looks at its flag before it writes its intent, between the steps of
its preparation, at each directory it walks and once more before the swap
(session.md, "Moves that give way"). Up to there it is taken back: the workspace
was never touched, the staging goes to the trash and the intent reads
`Refused`. From the swap on it runs to its record, and the old tree is left to
the old-tree worker. The outcome is `CatchUp::Yielded`: the pending row stays as
it was, no attempt is counted and no backoff follows, so the next pass starts
the move over. The same goes for a try that finds a request at work already: one
that holds one of the locks, or that publishes the session. The main-edit previews
before the moves stop for every publish and sync, however long a session has been
behind. They only warn early, and a later pass makes them.

A base that is being built is finished, since every session that moves to that
main needs it, but none is begun for a move that is to give way. Its registration
clones the dependencies under the repo's lock (8 to 18 s were seen), so a request
for that repo may wait for this, once for each new main. A publish of another repo
waits for no lock then, but shares the disk with it.

**A move that a request needs.** A push that replays the chain replaces commits
that checkouts are based on. Such a checkout (its row's `source` is `replay`, and its
commit is on neither the publish target nor main) has to get onto the copy first:
until then `publish` refuses it with `base_not_on_main` and `sync` with
`base_diverged`. If its move gave way to one of them, that request would get the
error, and so would the next. So the requests that need this very checkout wait
for the move, and once one does, the move is finished, whoever else comes, even if
that request has given up by then (`locks::with_yield_to_others`,
`locks::request_checkouts`). They are `sync`, `publish`, `publish_plan`,
`publish_prepare` and the `BeforePublish` checkpoint that the CLI takes before those
three. To any other request that queues for one of its locks the move gives way as
ever, but publishes and syncs elsewhere do not stop it.

They can only wait for a move that has its locks. While it still checks the workspace
or builds the new base, it has none, and a request is refused as ever. So is one that
comes before the pass has got to that checkout, and one that began on the old base. A
pass makes the needed moves first. While the session publishes it begins none: that
publish moves the session too.

Nobody has anything to recover then, so `detail.fix` says what helps
(`strata_publish::pending::replay_fix`):

- **To wait** (the text starts with `wait:`). Like every move of the daemon this one
  needs a quiet workspace: nothing written there for `rebase.quiet_secs`, and no process
  in it. The user leaves it alone for a few minutes and runs the same command again. When
  the pass tries this move and cannot make it, it tries again after one such period. The
  wait does not double each time, as it does for a session that is only behind main.
- **To push**, if the push replaced the commit but could not send the copy. In a repo
  that pushes (`publish.push`) no pass moves the checkout before the copy is on origin,
  so somebody has to run `git-strata push`.
- **To approve a `sync --accept-diverged`**, if no wait helps. The session changed what
  main has changed too (reason `conflicts`; the waits between the tries do double here,
  until one of those files changes), or the copy has other dependencies and
  `rebase.deps_changed` is `wait` (`deps_changed`). The text for waiting names the same
  way out, for when three tries did not help, or when a program has to stay in the
  workspace, such as the agent itself. This sync drops nothing, because main has the
  copy, with all of the replaced commit. It reports conflicts as any `sync` does. The
  workspace is still on the replaced commit then, so the call that resolves them needs
  the flag as well. An agent never passes the flag before a person has approved it.

`sync` goes to main's tip. It does not get to the copy if the repo does not follow main,
if it publishes to another branch, or if main's tip does not have the copy. The daemon
alone can make the move there, and the text says what lets it: for `conflicts` to keep
the session's version of those files somewhere else until the workspace has moved, for
`deps_changed` to set `rebase.deps_changed = "move_source"`. There is no way out for a
program that has to stay in such a workspace.

A publish of several repos takes a checkpoint of each first, one after the other, and
the one of another repo stops the move like any request. Then this refusal follows as
well.

`publish_plan` never queues behind a writer, but it waits for a catch-up holder
(`Locks::try_repo_yielded`), at most the lock wait. Behind any other holder, or
when another writer is next, it is refused at once as before.

Other background holders do not give way. Main-sync and periodic fetch hold a
repo lock for short steps only. A gc (each repo's first one after a start, then
the one in the reconcile pass) holds it for its whole run, which can take
minutes, and a request for that repo waits for it.

Tests: `tests/catch_up_yield.rs` here and in `strata-publish`,
`tests/unit/stop_flag.rs` and, in `tests/locks.rs`,
`a_move_gives_way_to_a_request_and_not_to_background_work`,
`a_checkpoint_waits_for_a_move_unless_it_is_for_a_publish`,
`a_move_is_finished_for_the_request_that_needs_it` and
`a_plan_waits_for_a_move_and_for_nothing_else`.

### Sessions that nobody uses

A move costs disk time that everybody shares, and a checkout that nobody looks at
again gains nothing from it. So the catch-up pass has only sessions in use follow
main (`src/usage.rs`, which `UserFirst` hands to `strata-publish` as `Pace::in_use`).
A session is in use for `IN_USE_FOR` (30 min)

- after it was made;
- after a request that worked in it or delivered from it: `publish`,
  `publish_execute` (every session of the plan), `sync`, `mark` to `active`, `add`,
  `assign`, a `checkpoint` that found something new, `restore`, `snapshot_create`,
  `merge` (not a dry run), `deps_propose`, `ports_ensure`, `ports_reassign` and
  `resolve_move`, all but the checkpoint also when the request failed;
- after a request that asked whether anything changed: a `sync --check`, which an
  agent or its Stop hook sends, and any other `checkpoint`, which an agent's hook
  sends after every command.

The time runs from the end of the request, however long that took. Once a person or an
agent has marked the session done, only the second kind counts, and only if the request
came in after the mark: an agent checks a finished session too. The mark that the
daemon sets when auto-close refuses (`by.kind` `daemon`) changes nothing. A move is
often what the close still needs, so the session goes on following main for the rest of
its 30 minutes.

Everything else is no use. The app reads every session there is. `session exec` asks
the daemon only if the workspace has no port lease yet. Edits alone are not seen, but
the next checkpoint or check is. If the store cannot be read, the session is in use.

What the CLI sends before a publish is no use either: the `BeforePublish` checkpoint,
`publish_plan` and `publish_prepare`. The publish itself is one, and it is noted when it
is done. Were the session in use before that, its other rows would be due when the
publish is over, and one that brings new dependencies keeps auto-close from closing the
session (`deps_pending`). One case of this is left. An agent whose hook sends a
checkpoint after every command uses its session from the first command on, so a publish
within a minute of an agent's return, before a pass has moved the other checkout, can
still end that way: the session is marked done, and the next publish or push of its
repos closes it.

Nothing is stored: after a restart of the daemon a session is idle until its next
request, unless it was made within the last 30 min.

**What the pass does for the others.** It still records what they are behind, and a
newer main changes that target as ever. But instead of a try their `rebase_pending`
rows get the reason `session_idle` (`strata_store::SESSION_IDLE`), with no attempts
and no backoff, all rows of a repo in one write. Git is asked once about each target,
not about each row. The pass also makes no main-edit previews for these sessions. A
pass can take long, so a session is asked about again when its turn comes.

The use itself makes the rows due (`Store::end_idle`, before the request is answered):
the reason is `pending` again, and `first_at` starts over. So nothing says that nobody
uses a session once somebody has, but for the answer to the very `sync --check` that
ended the wait, which was put together before.

Only following main waits like this, that is rows with the `source` `main`. The move of
a session to its own publish, or to the copy of a commit that a push replaced
(`publish`, `replay`), is the rest of what a user asked for and is made whoever uses the
session. Auto-close needs it, and until the latter is made `publish` and `sync` refuse
the session. A row whose last attempt ended in a conflict keeps the reason `conflicts`,
because somebody has to settle that, and one that waits for forks waits as before.

`sync`, the rebase that belongs to a publish and a deps rollout that a person approved
move an idle session like any other. A push that replays the chain moves only the
sessions whose own commit it replaced (`plan_replay`). The user who pushes does not wait
for those that are only behind. If such a row names a replaced commit, the push drops it
(`pending::reconstruct`), and the next pass gives the session its new target.

**What says so.** `daemon_status.catch_up` (feature `daemon_status.catch_up`) is
`{ idle_after_secs, idle: [{ session, repos }] }`: the checkouts of configured repos
whose row has that reason, ordered by session. It is `null` if the store cannot be read,
because then nobody knows. In `status` and `sync --check` the repo has
`auto: { state: "waiting", reason: "session_idle", attempts: 0 }` and its real `behind`;
`since` is when it fell behind, or when its last use ended. That is never escalated to
the Stop hook, which also leaves an agent in peace about it once the session is marked
done, and gives no `AutoRebaseStuck`. `doctor` has a finding for each (cli.md).

**What waits with them.**

- A session that a person or an agent marked done stays where it is. If its last edits
  got to main through another session, a move would find them there and drop them.
  Without one they still count as unpublished, and no later push closes the session.
  `git-strata sync` makes the move, after which `rm` or the next push of its repos ends
  the session.
- An idle session keeps its base generation and its dependency set, so gc keeps those.
- In `apply` mode a Pending proposal stays open until every tracked session that is no
  fork has moved. Auto-close does not wait for that: neither a proposal that only the
  use of the session would bring in, nor one that the session has landed itself, holds
  it open ([p1-autoclose.md](../p1-autoclose.md), clause 6). If main's dependencies
  change again before then, the next proposal replaces it. Its webhook is then
  `deps.proposal_rejected`, although every session in use got it.
- The moves were what built the base of main's tip in the background. While nobody uses
  any session of a repo there is none, and the first `new`, `sync` or publish after that
  builds it. `compare` answers `siblings_not_built` until then for checks that need that
  repo as a sibling.
- The checks of a publish read the session's own copy of a `check_siblings` repo, however
  far that is behind. After a break, sync first.

Tests: `tests/idle_sessions.rs`; in strata-publish `tests/catch_up_yield.rs`; in
strata-store `tests/pending_idle.rs`.

### Main-sync background scheduling

`main_sync` and `periodic_fetch` own background dependency preparation and
fetching, separately from the T2 catch-up thread. Each repo has at most one
install job and one periodic fetch; all automatic dependency decisions use
`Core::effective_sync_deps` (including check siblings via PublishLocks).
Workers export the proposal tree into a private temporary directory under
`<root>/daemon/main-follow` and remove it on every exit. They retain failed
install staging owned by strata-deps. T2 reconciles and moves sealed targets;
it never cold-installs dependencies in apply mode.

When `sync.fetch_secs > 0`, a non-split repo is fetched at most once per
interval (failures count). The bounded, noninteractive fetch writes only
`refs/strata/fetch/<default>`, with no daemon lock held. It skips an occupied
repo or an already-running periodic job. After preparing temporary canonical exports
and install-input keys outside the lock, it try-locks the repo and
requires a fast-forward from the pre-fetch tracking value. One ref transaction
verifies the staging ref and CASes the tracking ref against that pre-fetch
value; a concurrent update or rewind is not overwritten. Losing that
try-lock or CAS to a concurrent fetch skips the round: it is recorded with
error `skipped: …` and adds no FetchFailed. It then calls
`advance_anchor_locked`, `observe_main_locked` and T4 without taking the repo
lock recursively. A changed main tip discards its prepared key until the next
reconcile. `record_fetch` preserves the last successful fetch time across
failures; FetchFailed is deduplicated per repo and cleared on success.
Startup removes `daemon/main-follow/<pid>-…` and `daemon/sync/<pid>-…`
exports whose owning process is gone (a killed daemon skips Drop).

T4 also runs after each new/add, publish group rebase, standalone push,
chain-resolution fetch and sibling fetch. Turning periodic fetch off affects
freshness only; every T2 pass still reconciles local refs after reconstruction.
These workers add no feature flag of their own; `status.upstream` and the
`sync` RPC are advertised separately (cli.md §3.2).

The current gitio API exports whole trees, so key preparation uses its canonical
checkout export (including CRLF, filters and encodings), then hashes only
install_inputs. A selective canonical export can reduce temporary I/O later;
raw blob extraction is not equivalent. Exports are not registered base generations.

### Main-sync non-check handler

`sync_move::run(&Daemon, SyncRequest) -> Result<Value, StrataError>` handles
the mutating path. `SyncRequest` is exported by strata-types and carries
session, optional repos, check, fetch (default true), resolved/keep paths,
target, generation, and accept_diverged. The daemon advertises `sync`.
The RPC dispatcher routes `check` (and `hook`) to the read-only lane before
any mutation, maps the wire `SyncParams` to `SyncRequest`, and adds the
best-effort `upstream` object to a successful reply.

After any legacy-only acknowledgements described below, the handler fetches
the remaining following default branches under repo locks, records
fetch success/failure, runs fetch-after anchor maintenance and observes
main. Failed fetches continue against local refs. It then runs the
complete T4 (`main_sync::reconcile`: observe + enroll/retarget, including
deps-only identity reconciliation), even when the fetch did not move the
tip. Split/non-following repos return `{"result":"not_following","following":false}`.
If they have retained generated files, the per-repo reply includes only
acknowledgement guidance for those files. With `--resolved`/`--keep` they
only acknowledge the named workspace conflicts
(O7, D-b) under the session
queue and repo lock and return `conflicts_cleared` with `following: false`.

Dependency keys come from a temporary target export. Apply-mode sync checks
worker Installing state and otherwise ensures before taking a session queue
or repo lock. Confirm, OwnChange and Drift retain the pinned set and move
source only. The actual scan/preview/swap runs under
`with_queue_not_publishing` then the repo lock, rechecks target, generation,
input ownership and G0, and uses walk_activity for G2/G4. A running own
publish returns waiting after the bounded wait. Successful repos precede
any later error in `detail.done`.

When the base is current and generated files still need acknowledgement,
plain sync returns `result: "retained_generated"` with the recorded paths,
patterns, target commits and times. The repo's `fix` names the paths with
shell-safe `--resolved` arguments. Both `next` fields direct the agent to
regenerate against the current base and verify the output first. A move
keeps its `moved` or `source_only` result and adds the same details. A
partial acknowledgement lists any remaining generated files. Existing
dependency waits keep their own state. An older path-only conflict matching
the current policy gets `review_required` on a no-op sync, without guessing
the original rule or time. The daemon does not run a generator.

Conflict reports are persisted before `Conflict sync_conflict`. Outside the
acknowledgement cases below, `--resolved`/`--keep` require target/generation
(`resolution_binding_required` if omitted) and a path in that saved report;
unchanged bytes need explicit keep. With a supplied binding, missing/stale
reports return HeadMoved and a fresh report. Name every reported conflict path
in one call, mixing `--resolved` and `--keep` as needed. A partial submission makes
no move: `detail.conflicts` contains only remaining blockers, and `detail.resolved`
/ `detail.kept` list choices accepted in that request. Their original saved rows
(ours blob and conflict regions) are retained, but choices are not persisted for
automatic replay. Repeat accepted names with the same flags and unchanged accepted
bytes, add newly resolved names, and use the same target/generation. This repeat
is idempotent; omitted names are not reapplied. HeadMoved regenerates the report
without those choices and invalidates the old binding.

Unbound acknowledgement covers legacy-only requests (every named path in
`ws.conflicts`, none in the saved report) and named conflicts in non-following
repos. Legacy-only requests work even behind/diverged and with a separate report,
which is preserved. The check runs under the queue, repo lock and G0 before fetch,
T4, tip/divergence lookup or move preparation. It clears only named paths and
returns `{"result":"conflicts_cleared","following":true|false,"resolved":[...],"kept":[...]}`;
base/head/generation stay unchanged, and an acknowledgement-only request has an
empty `fetched` map. A bound request mixing legacy-only and report paths returns
`resolved_unrelated`: acknowledge the legacy-only paths in one call, then resolve
report paths with their binding in another. No-op sync otherwise leaves conflicts
intact. For stored paths, upstream takes `conflicts_since` from the completed
move matching the workspace generation. The following repo's `fix` names
legacy-only paths first. When only report paths remain, it includes the saved
target and generation. An actual move from a diverged base requires explicit acceptance only after neither chain
nor tracking ref reaches the old head; read errors fail closed.

Dependency `waiting` and `source_only` replies use the same decoration: `deps.state`, the
matching Pending `deps.proposal` when present, and
`deps.fix: "ask the human: git-strata deps approve P"` only for `waiting_human`
with that proposal. This includes an already-current source tree. `own_change`
and `drift` retain their state/details without an approval fix. Relay the state,
proposal and any supplied fix to the human and stop; only
`installing` or `publishing` waits get bounded retries. Upstream rows with
`following: false` emit no sync fix; ignore their behind count for sync and only
acknowledge named conflicts.

### R2 visibility and cwd amendments

D8 remains unchanged: only a request's first pre-visible take is bounded;
later takes can wait indefinitely. daemon_status adds queues entries
`{session, holder, since, queued:[method…]}` from FIFO state mutexes, never by
acquiring the held queue. Repo/session waiters older than LOCK_WAIT produce
LongWait `{repo?, session?, method, since, attempt_since}` alongside LongHold.
Live FIFO waits use their own attempt start. An expired `with_lock_unbounded`
attempt logs and records a LongWait before retrying, retained in daemon_status
warnings even after its FIFO entry disappears. (new-lock, 2026-11-25: session's
pin and unpin no longer take the repo lock, so `with_lock_unbounded` and
`with_cleanup_lock` are gone and no production path calls `record_long_wait`
now; the record and its warning are kept for any later caller.) Records are deduplicated by
repo/session/method, replacing the previous attempt. Both since and
attempt_since describe the latest expired or currently long-waiting attempt,
never a cumulative retry age. This diagnostic does not change the lock budget.
A successful repo-lock acquisition clears only the expired warning for that
repo/session/method, before running the operation; unrelated waits remain.
There is no 600 s daemon long_wait bound. Disconnects never cancel handlers;
failed reply writes are tolerated without replay.

FEATURES adds sync.cwd_guard, deps.cwd_guard, old_tree.yield and client.timeout
(informational). SyncParams forwards cwd as SyncRequest.caller_cwd, with
defaulted caller_pids, allow_cwd and allow_cwd_holders. Canonical component
containment refuses caller cwd before fetch/anchor/queue work, even when no
movement would result; check/hook remain read-only. Explicit/Agent movers refuse
other Cwd holders before swapping. Only caller-chain Cwd holds under allow_cwd
and daemon direct-child Cwd holds are exempt; fd/map protections stay. A child
exiting mid-scan may produce a transient named refusal. Params stay strict;
old CLI defaults are safe. CLI retries only explicit unknown-field parser
rejections, after local checking. The desktop app's Approve sends no override and
skips held sessions; its Move anyway sends allow_cwd_holders for one named session,
after the same prompt. Move warnings distinguish held_old_tree and cwd_stale.

For cwd-based status selection, staging/retained cwd returns NoSuchSession
with reason stale_cwd and the live workspace path. An explicit session selector
still works from stale cwd; Removed sessions are excluded from this diagnosis.
Normal live workspace status adds no warning.

### R2 protocol additions

FEATURES adds `publish.message`, `new.base`, and informational
`rebase.quiet_scope`. New/Publish/PublishPlan params keep deny_unknown_fields;
new fields have defaults, and the CLI sends them only after feature discovery.
`new.base` is a repo-to-local-revision map; no line fields are introduced.
`publish_plan.subjects` is a sibling of the existing string-array `repos`.

Pins retain their exact schema. After successful replacement, pin_new, tighten,
and config_relax changes append/fsync a 0600 audit.jsonl sidecar, rotating at
1 MiB with one .1 file. Auto-close writes a second sidecar `sessions-audit.jsonl`
(`SESSIONS_AUDIT_FILE`, same rotate rules), so pin history is not rotated away by
session traffic. `daemon_status` always includes `sessions_audit_error`: null when
there is no recorded session-audit write failure, otherwise the last error string
from recording an auto-close event to `sessions-audit.jsonl`. As required by the
auto-close design §7, a failure is logged and reported here; it never changes the
publish/push reply or undoes a completed close. A later successful session-audit
record clears the error back to null. Read both pin files for pins_meta; corrupt/missing history
only loses timestamps. Files larger than 1 MiB + 64 KiB are ignored with a warning
that names the file and size. An append failure never undoes a confirmed pin change;
config_relax replies with audit_write_failed. LocalAuthentication does not
disclose biometric versus password success, so auth is local_authentication
for a confirmed relaxation and startup for automatic tightening/new pins.

`daemon_status.warnings` keeps its JSON shape. Additive `warning_times` entries
carry the same warning plus raised_at; LongHold uses its hold start and LongWait
uses its current or recorded attempt start, while
synthesized VerifyFailed/StorePoisoned use first sighting in this daemon run.
The CLI preserves alerts and adds alerts_at. A committed conflict deferral warns
`AutoRebaseStuck` on its first attempt. For open_files, recent_writes and
changed_during_move the threshold remains three attempts or 30 minutes.
Waiting, unpushed, installing and unfinished publish rows do not escalate.
The hook revalidates the full pending snapshot under the latch lock.
Activity deferrals keep their session, repo and row creation time identity.
For conflicts, the target and path set determine whether to notify again.
Stored workspace paths have an independent latch keyed by the workspace
head and path set, rechecked against the active session even at zero behind.
Status reads never consume a latch.
The latch is in memory: restarting the daemon permits one more hand-back for
each still-stuck episode. Any `hook:true` caller consumes it, including an old
CLI that ignores `escalation_new`; AutoRebaseStuck remains visible until the
row stops qualifying or disappears.

Periodic fetch and T2 warm main-edit warnings after releasing the repo lock.
T2 does this before trying a move, including during backoff. A busy repo,
session or drain skips the scan. Open files or recent writes allow a stable
shared-path comparison but postpone the text merge preview. A racing write,
move or retarget invalidates the result. No request starts this work.

For a pending conflict with saved retry inputs, a cache miss first checks
the blocking paths. If neither side changed, the worker skips the merge
preview even when an unrelated commit changed the target. The blocking
paths remain visible in `auto.detail`. Status and publish replies omit the
private retry inputs.

The cache holds at most 512 results keyed by session, repo, base generation
and head, main target, workspace generation and config hash. The background
pass checks activity before reusing a result. Both full and cached reads
require a matching pending target. The hook rechecks the workspace and row
before consuming a separate in-memory notice. It compares full path sets,
including paths beyond the display limit. Confirmation can upgrade a shared
file warning. Repeated reads and retries alone never trigger it. An actual
conflict deferral still takes priority.

Successful non-discard rm overrides upstream unpublished with false from its
landed judgment, retaining regenerable details. Discard and Dirty refusals keep
the pre-rm values. Successful rm marks upstream.as_of_rm=before for history.

R2 implementation clarification: a cold split publish branch has no private
tracking ref, and a previously parked base can already have reached origin
since the cached snapshot. On a missing target or rejected cached ancestry,
preflight uses a zero-wait repo lock to fetch the configured main/publish refs
into Git's object/private tracking caches and rechecks. It never queues behind
a writer, creates a publish row, or moves a chain, anchor, or workspace. This
cache-fill exception keeps the read request safely retryable and prevents a
permanent false refusal on non-following split repos. The normal cached fast
path performs no fetch. Status marks an ahead/diverged graph unchecked when B
is unavailable rather than guessing that no publish target contains it.

R2 activity warnings `quiet_skip_tracked` and `deps_dir_tracked` are once-per-repo daemon-log warnings. Tracked matches remain counted; they never reject a move. Pin audit appends delimit an unterminated tail before writing the next record, preserving earlier complete history.

## Config catalog and reload (phase 1)

`config.reload` in FEATURES advertises `config_reload {}` (write RPC, strict
unknown-field rejection), source snapshots and `config_relax {repo, shown}`.
`config_reload` waits for an attempt that began reading after the request counter
was incremented. Its report is the envelope's data, with the shape and exit codes
in [config.md](../config.md#hot-reload-configreload). `daemon_status.config` exposes
`generation`, `hash`, `loaded_at`, `last_attempt` and `restart_required`.
`ConfigReloadFailed` and `ConfigRestartRequired` warnings surface in status, the
GUI modal and the feature-gated tray status line; no notification is sent.

A mutex-protected append-only arena owns immutable catalogs. An Acquire/Release
index publishes a fully built value. Every RPC pins one index before RequestScope;
scoped session helpers inherit it with spawn_pinned. Background items pin at entry.
Missing bindings return Corrupt/no_pinned_catalog; a lock take without a binding
counts as generation 0. Git clones already share their Arc-backed internals.
The insert-only lock map reuses Arc FIFOs; Held owns the Arc and never retains a
map read guard while waiting or executing. Paths.root and status.parallel stay
fixed, so immutable startup borrows of these fields remain valid.

The committer is acquired with no build lock, queue or repo lock held (I4). It
serializes reload and accepted relaxations, never waits for a human or network,
and rechecks the current generation after preparation. Validation, same-volume,
repo identity, retained store state and recovery checks precede publication. New
loop pairs are fallibly spawned and parked; failure cancels them. The reload
worker also supervises these loops in its scope. Pins are written durably before
FIFOs/fences/catalog publication and releasing latches. No request waits for reload;
`toolcall_does_not_wait_out_approve_ensure` remains an invariant. The config source uses SHA-256 from macOS CommonCrypto; per-repo cache keys
use the workspace's existing BLAKE3 implementation. Neither adds a dependency. Tracker inputs and upstream summaries/tips carry the source
configuration key so late old writebacks cannot satisfy new reads.

After reconciliation, a changed push/confirm/regenerable/sync_deps flag stores a
monotonic fence before publishing the index. No nonexistent `stricter` helper is
needed; deploy_on_push changes do not fence. Waiters check fences at every wake;
session queues read the manifest membership under the queue grant, including
repos added while waiting. Store reads are not cached at enqueue. Closing Locks
wakes reload waiters too, including poisoned-store exit, before connection joins.

Fence handling spans multiple crates: strata-session's unbounded helper and
strata-deps seal stop retrying Busy/pins_tightened. Seal closes the attempt as
interrupted and releases build ownership. New rolls back through teardown; add
uses exempt cleanup unpins. Remove checks between open-files validation and
teardown, never within teardown (which new rollback also calls).
collect_session_leftovers has an ordinary fenced take before Removing. Removal
unpins after Removing are exempt. strata-publish wraps the whole post-landing
rebase attempt, including base_for/base registration, and records the ordinary
`defer_pending` outcome, never `mark_unfinished`. Thus landing closes Done.

Main-sync logs fence exits at debug, other non-ReadOnly errors at warn. A fenced
deps_auto pass can leave its durable row Installing, as a stop would; a later
pass resumes or supersedes it when the applicable policy permits. Fetch results prepared under changed repo settings are
discarded at revalidation. Relaxation publishes without a fence, retains other
pins, and cannot overwrite a concurrent committed reload from an old snapshot.


### Review-round implementation choices

Hot-added Git handles and repo identity lookups use the operation's pinned
catalog, including workspace moves, sync, dependency rollout and publish rebase.
Hot-add checks the same shadow quarantine enumeration as startup, filtered by
repo name: `<root>/sessions/.repos/<session>/<repo>.git/strata-quarantine`.
The scan uses no-follow metadata at each directory boundary and for entries;
retained quarantine entries without store rows still require an owner restart.

New-repo stale-lock cleanup and pending reconstruction run before the new FIFO
is published. That FIFO is unreachable to requests, so taking it is unnecessary.
A pre-prompt `shown` mismatch is `InvalidInput action_changed`; a change after
confirmation is `NotConfirmed action_changed`. An added repo appears in both
`added` and `changed` (as `repos.<name>`). These are deliberate deviations from
the design's wording. CatalogGrowth retains only the latest count and alerts
once. A fenced old-tree check requeues the item to enter a fresh catalog later.

The worker still polls its condition variable every 20 ms when idle. Tightening
wakes session queues, and each waiter rereads membership under its FIFO mutex.
Those bounded efficiency follow-ups are deferred; they do not weaken the fence.

### Session completion marks (P1)

`daemon_status.features` includes `session.mark` and `publish.auto_close`; the latter
advertises the publish/push auto-close reply extension used by the skill.
`mark` is a non-confirming write
under the session queue (`with_sessions`), with no repo lock or file operation.
Its params reject unknown fields. Only lifecycle Active or Unknown may be marked
or unmarked; other lifecycles return `InvalidInput` with `detail.reason: "lifecycle"`.
Missing sessions return `NoSuchSession`; queue contention uses the existing `Busy` rules.

`state: "done"` writes `{state: "done", note?, by: {kind: "agent"|"cli"}, at}`;
`at` is RFC3339. A valid detected/explicit `agent` selects kind `agent`, otherwise
`cli`; attribution is informational. P1 persists the kind only. Notes must be
1–2000 UTF-8 bytes. Tab/newline are allowed; every other byte below 0x20 is refused
with `InvalidInput reason: "note"`. `state: "active"` takes no note and deletes
the mark and its metadata, returning `mark: {state: "active"}`.

Full `status`, store-only summaries (`ls` / `status --brief`) and `sync{check:true}`
include optional `mark` for a marked session. An absent mark means active, including
older stores/readers. No archive, export, events, or checkpoint reason changes are
part of P1. Optional landed counts are omitted in this marking-only cut.

F1: once the Tracker is reconciled on the current base, `unpublished` means its
live overlay is nonempty. A historical checkpoint on an old base or containing
reverted edits does not make the current tree unpublished. Cold/reset trackers
remain conservatively unpublished until scanned; the Stop hook keeps its existing
`unwrap_or(true)` rule.

## Status bar fields (P-b)

`daemon_status.features` lists `daemon_status.activity`, followed by
`daemon_status.volume_name`. Both announce reply capabilities, not request
extensions. `daemon_status.activity`: a daemon
that lists it sends every key below on every `daemon_status` reply (empty or
null where stated), and a client treats the reply as one of this step only when
the string is present. No method and no request field were added, and no CLI
command requires the feature. Timestamps are RFC 3339 strings
(`strata_types::serde_rfc3339`), or null for a time that cannot be written
(before 1970); durations are integer milliseconds from a monotonic clock. Every key is read from memory (a cache, counters or the
activity registry), never from the file system or the store, and none waits for
`du`'s `scan` or `cache` mutex.

- `version` (string) is the daemon crate's `CARGO_PKG_VERSION`, `pid` (number)
  its process id, `started` (string) the time this process started
  (`Core.started`).
- `activity` (array, oldest first, `[]` when idle) is the long work in flight.
  Each item is `{id, kind, origin: "request"|"background", repo, session,
  started, elapsed_ms, step_elapsed_ms}` plus the fields of its kind: `move`
  (`cause`: `catch_up`, `publish`, `sync`, `deps`, `replay` or `merge`; `phase`:
  `checkpoint`, `prepare`, `recheck`, `swap`, `pin`, `record`, `old_tree` or
  null), `deps_rollout` (`sessions` in total and `done`; `session` is the child
  being moved, or null), `base_build` (`tree`), `session_create` (`repos`,
  `step`; `repo` is null, and `session` is the new session's id from the
  start: the id is minted before the activity begins),
  `deps_install` (`proposal`), `publish` (`step`: `verify` while a strict plan
  is pinned or checked, which publishes nothing, else null; `session_ids`),
  `push` and `old_tree_check` (`n`;
  `phase`: `revalidate`, `walk`, `commit`, `restore` or null). For a kind
  without steps `step_elapsed_ms` equals `elapsed_ms`.
- `holds[]` items gain `origin` and `elapsed_ms`. Their `session` is the subject
  the holder works on when it names one (a catch-up move names the session it
  moves), else the request's session as before.
- `LongHold` gains optional `origin` and `session`; older payloads without them
  still parse. Which holds raise it and after how long is in "Status bar: holder
  origin, activity and LongHold" below; on a daemon with this feature every
  `LongHold` is abnormal.
- `busy` is `{total, recent, truncated}`: the `Busy` replies requests got.
  `Server::handle` records a reply whose code is `Busy` and whose
  `detail.reason` is `lock_wait` or `du_cancel_timeout`; other `Busy` reasons
  (`reentrant`, `lease_changed`, `pins_tightened` …) are not counted. A
  `recent` entry is `{at, method, session, reason, scope: {repo?, session?},
  holder, holder_session}`. `method` and `session` are the refused request's;
  `scope` is the lock it waited for (`detail.lock`, else the error's `repo` and
  `session`, else the one session of a `du_cancel_timeout`); `holder` and
  `holder_session` come from the error's detail, null when it has none.
  `recent` keeps the last 50 replies younger than 10 min, oldest first, and
  `truncated` says the ring dropped one younger than that; `total` counts since
  start. A reply is counted when its handler returns, so it stays visible after
  the hold that caused it is gone.
- `volume` is `{free, size, as_of}` in bytes, or null before the first
  successful sample and after a failed one. A detached thread (`strata-volume`)
  samples the data root's file system with `strata_apfs::volume_space`
  (apfs.md) at start and every 10 s; `as_of` is the sample's time. On APFS both
  figures are the whole container's, which its volumes share: `free` leaves out
  purgeable space, so it is below what Finder calls available, and
  `size - free` is not what git-strata uses. With FEATURES
  `daemon_status.volume_name` the object also says which volume it measured:
  `path` (the data root, `paths.root`), `mount` (`statfs` `f_mntonname`, e.g.
  `/Volumes/GWD`) and `name` (`ATTR_VOL_NAME`, e.g. `GWD`), read with
  `strata_apfs::volume_label` in the same sample; `mount` and `name` are left
  out when only that read fails. One volume is enough: the data root holds the
  store, the session trees and the dependency trees, and store open refuses a
  checkout on another volume (`CrossVolume`), so it is every volume git-strata
  writes its bulk to (the config dir's small logs and socket aside). A 0.2.3
  daemon measured the same root without naming it.
- `scan` is `{running, paused, active, queued, done, full, unresolved_n}`, the size scan
  of §5.12, from counters the scan updates each time it changes its state.
  `active` is the units being measured, `unresolved_n` the length of `du`'s
  `scan.unresolved`.
  0.3.8 adds `measured_bytes` and `measured_files` (absent from older daemons):
  the private bytes (APFS private size) and files of the units measured since the
  pass started, a running total (units are uneven, so no percentage). 0.3.8 sent
  the allocated size in `measured_bytes`, which counts a shared clone extent once
  per file (9.1 TB shown on a volume holding 1.3 TB); later versions send the
  private size under the same name, for wire compatibility, and list the feature
  `du.measured_private`; the desktop app shows the bytes only when the daemon lists it, so
  a new app with a 0.3.8 daemon does not label the allocated size "private". `du`'s `scan` and the
  `du_scan` progress row (`measured_bytes` only) carry them too; the status bar
  shows "3.2 TB private" beside the unit count.
- Queue order (0.3.8): a read queues its due units sessions and project
  checkouts first, then the small store units and `.name` staging trees, then
  bases and deps, and `store/trash` / `store/trash-purge` last (since
  `du.trash_on_request` only those a refresh asked for); within a rank a
  never-measured unit goes before a stale one. Only the order changed.
- Guarded GC (feature `gc.guarded`). The Desktop sets `guarded: true` on its global
  `gc` write. Omission means false. The flag leaves dry runs read-only. I use
  the drain admission mutex to check and register the request together, including
  requests replayed after a cancelled handover. A conflicting GC write returns
  `Busy gc_running`. A publish, publish execution, push or chain resolution in
  any phase blocks guarded GC with `Busy publishing`. Once guarded GC starts,
  those requests get `Busy gc_running` until its request guard drops. The mutex
  itself is released before any store or filesystem work.
  Before sweeping orphans the handler checks running and unknown publish rows and
  the daemon's unknown push warnings. An unreadable store returns `Busy unsure`.
  `Busy unknown_outcome` carries `publishes` (IDs) and `pushes` (repos).
  Background deletion continues independently. The guard has no effect on
  periodic repo cleanup or the scope, age floor and reference checks of a GC.
- Trash purger (`purge::run`, feature `gc.purge`; 0.3.8): `PURGE_THREADS` = 3
  threads at the default I/O and QoS priority (`du::worker_io`; 0.3.7 had one
  thread at utility priority, which on a busy volume left staged entries
  undeleted for hours). Each drain-bounded step takes only entries no other
  thread has claimed.

`du`'s `scan` gains `active` and `unresolved` (§5.12). `unresolved` holds one
`{unit, error, at}` per unit whose last measurement failed and drops it when the
unit is measured or confirmed gone: its root's `lstat` gives `ENOENT`, or a
listing that could read its directory no longer has it. A directory that cannot
be listed (`EACCES`, `EIO` …) proves nothing, so the units under it keep their
entries and cached figures; an `lstat` failing with another error is one more
failure of that unit. `failed` stays the history of every failure.

Codex l2r2 #10: a requested sweep counts a unit whose measurement fails as done
with that error (`unresolved`). A plain read queues such a unit again only
`FAILED_RETRY` (10 min) after its failure, a refresh always does, so a checkout
whose walk always fails cannot keep a pass running on every poll. That goes for
every unit, also for one a plain read does not queue otherwise: trash, or one
whose older figures are still fresh. `report` holds
back a completion newer than its figures by a counter of finished full sweeps
(`sweeps`), not by every pass: an incidental partial pass ending during a read
no longer forces `running`.

`git-strata daemon status` copies `activity`, `busy`, `volume`, `scan`,
`version`, `pid` and `started` into `data` when the daemon sent them, and
leaves them out against an older daemon.

Code: `busy.rs` (`BusyLog`, a leaf mutex taken after the handler has returned),
`volume.rs` (`Volume`; dropping `Core.volume` stops the thread), the `Counts` of
`du.rs` (copied while the `scan` mutex is held, so each counter follows the
scan's changes in order; a reader may see the six a moment apart). Tests: `tests/status_bar.rs`, `busy::tests`, `volume::tests`,
`du::tests::counts_mirror_the_scan_state`,
`du::tests::unresolved_is_one_entry_per_unit_until_measured_or_gone`,
`du::tests::a_failed_lstat_keeps_the_unit_unresolved`,
`du::tests::an_unlistable_directory_keeps_its_units` and
`tests/rpc.rs::features_keep_their_order_and_append_the_reply_capabilities`.

## Status bar: holder origin, activity and LongHold

Status-bar design r3.1 §3.1, §11 and §12 (phase P-b). Every change is additive:
old clients ignore the new keys and fields, and payloads from an older daemon
still deserialize (the new fields read as `None`). No request field changes.

**Whose a hold is.** A hold's `origin` is `request` when the taking thread has a
request scope (`Server::handle`) or carries the session layer's request tag
(`strata_session::observe`: set beside the request scope, and copied by
`catalog::spawn_pinned` to the dispatch workers of `new` and `add`); otherwise
it is `background`. The tag also gives a worker's holds the request's method
and session instead of `daemon`, and with them a waiter's `Busy` `holder` and
the worker's own `LongWait`, live or expired. The expired-wait key is built
the same way where the wait is recorded and where the worker's take clears it,
so the two still pair. `take_bound` still reads the request scope only, so a
worker's takes stay bounded as before. Each tag also carries a per-request id
(`RequestTag.id`, numbered by the daemon); a hold records the id of the thread
that took it, and a session creation records the id of the request that began
it.

`locks::with_subject(session, f)` names the session a lock's work is on:
`holds[].session`, `LongHold.session` and a waiter's `Busy` `holder_session`
show the subject, else the request's own session. `LongWait` keeps the waiting
request's own session. Catch-up's rebase take
(`PublishLocksNoWait::with_rebase_sessions`), publish's own step and its
rebase take name their session when they take exactly one; `sync` names the
session it resolved. Subjects nest and are restored on every exit, unwinding
included.

**`holds[]`** items gain `origin` and `elapsed_ms` (how long the lock has been
held, in milliseconds).

**Progress rows** (feature `daemon_status.progress`). `daemon_status.progress` is an array of rows the status bar can draw as a progress bar, `[]` when nothing runs. Each row is `{id, source:"daemon", kind, done, total, unit, elapsed_ms, cancel}`. The size scan comes first: `kind:"du_scan"`, `done`/`total` in units (`total` = done + queued + active), `cancel:"cancel"` (send `du{cancel:true}`), and `paused` (true while a drain holds the owed sweep back; the row stays, with its Cancel). The other admitted background passes from `seal_check` follow with `unit:"s"`, `done`/`total` null (no determinate figure), their `elapsed_ms`, and `cancel:null`. Built by `startup::progress_rows`; test `progress_tests::progress_lists_the_scan_first_then_other_passes_with_elapsed_time`. Older daemons lack the key; the desktop then derives the scan row from `scan` (`done`, `queued`, `active`).

**`activity[]`** lists the long, normal work in flight, oldest first. Each item
is `{id, kind, origin, repo, session, started, elapsed_ms, step_elapsed_ms}`
(`started` is RFC 3339) plus the fields of its kind:

| `kind` | Shown while | Fields | Step timer |
| --- | --- | --- | --- |
| `move` | a `move_workspace*` runs (session observer). `sync`'s move begins as `sync_one` enters the repo lock; the session layer's move of the same session and repo joins it, so one move is one entry | `cause`: `catch_up`, `publish`, `sync`, `deps`, `replay` or `merge`, from the method of the request it runs for (`publish_execute` counts as `publish`, background work is `catch_up`); `phase`: `checkpoint`, `prepare`, `recheck`, `swap`, `pin`, `record`, `old_tree`, or null before the checkpoint | the move |
| `deps_rollout` | `deps_approve` holds its repo lock for the rollout | `sessions`, `done`; `session` is the one it moves now (null between moves) | from the rollout's start to its first move, then restarted at each session move |
| `base_build` | a base is registered under the repo lock (session observer) | `tree` | the build |
| `session_create` | `new` or `add` runs (session observer) | `repos`, `step` (`new`: `head`, `base`, `enroll`, `root`, `workspace`, `seed_caches`, `git`, `pin`, `seed_files`, `finalize`, `observe`; `add`: `head`, `base`, `build`, `record`, `observe`); `repo` is null | restarted at each step |
| `deps_install` | a dependency set that is not sealed yet is installed, or adopted from the main checkout: main-sync's automatic install, or one that a request waits for, such as `new`, `sync`, `publish`, `deps_propose` or `deps_approve` (session observer). It holds no lock | `proposal`: the id, as a string, of the proposal it is made for; null when it is for none | the install |
| `old_tree_check` | the old-tree worker runs a claim (new-lock §3.5; its walk holds no lock) | `n`: the move whose old tree it judges; `phase`: `revalidate`, `walk`, `commit`, `restore`, or null before the first | restarted at each phase |
| `publish` | publish's own step holds its session queue places | `step`: `verify` while a strict plan is pinned or checked, which publishes nothing, else null; `session_ids`: its sessions, also when they are several and `session` is null | the publish |
| `push` | `push` holds the repo lock | — | the push |

The registry (`Core.activity`) is a map behind one leaf mutex, held only to
insert, update, remove or copy entries: never across work, never while taking
another lock. Each entry belongs to a guard that removes it on drop, unwinding
included. `daemon_status` copies the registry before it reads any lock FIFO or
the store, and reads `LongHold` and `holds[]` right after it, before the store,
so a hold and the work behind it are shown as of nearly one moment. The session
crate reports moves, base builds, session creation and dependency installs
through `strata_session::observe::Observer`, which the daemon installs per
thread (`Server::handle`, and the catch-up pass for its background moves); the
session crate never depends on the daemon. Checkpoint, restore, auto-close,
gc, the reconcile pass, the half-retired sweep and fetches are not activity;
their holds are reported as before. The old-tree worker's claims are activity
since new-lock (`old_tree_check`, reported through the same observer, which
the worker installs on its thread); a claim's short phase-2 hold of the repo
lock still shows in `holds[]` as `old_tree`, `background`.

**`LongHold`** is raised by `daemon_status` for a held repo lock when
- exempt long work is in flight on that repo (a move, deps rollout or base
  build of that repo, or a session creation that includes the repo and was
  begun by the same request as the hold, matched by request id) and that
  work's current step, the youngest when several match, has run longer than
  `locks::BACKGROUND_HOLD_MAX` (30 minutes). The step counts from the take at
  the earliest: a step that began before the lock was taken (a session
  creation that waited for it) does not make a young hold long;
- otherwise, the hold is `background` and has lasted longer than
  `BACKGROUND_HOLD_MAX`;
- otherwise (a request hold, `publish` and `push` included: Q16), it has lasted
  longer than the lock wait (`LOCK_WAIT`, 30 s), as before.

`LongHold` gains `origin` and `session`, both `#[serde(default)]`.
`warning_times` keeps the hold's start for it. Tests shorten the maximum at run
time with `Locks::set_background_hold_max` (test-seams), not with an `Options`
field.

## Stage timing

Feature `daemon_status.stages`. `daemon_status {"stages": true}` adds
`stages`: where requests and background passes spent their time. The field is
opt-in, so a client that polls the status gets the reply it always got.
`git-strata doctor` is its client.

| Stage | Timed around |
| --- | --- |
| `lock_wait` | the wait for a repo's write lock or a session's queue place (`locks.rs`) |
| `scan` | an overlay scan, first or repeated (`strata-overlay` `compute.rs`) |
| `clone` | one `clonefile` (`strata-apfs`) |
| `hash` | hashing a scan's changed files, and hashing the clone of a file as the store takes it in; content stored from memory is not timed |
| `store_tx` | one store write transaction, the wait for the writer included |
| `check` | one command of a repo's `checks` |
| `git_op` | one git subprocess |

The timers are `strata_types::stage::start(Stage::X)` (types.md, "Stage
times"); each records into the counters of its thread's operation, and does
nothing on a thread without one. `activity::enter_request` and
`enter_background` install the counters beside the request tag, and
`spawn_pinned` helpers inherit them. Work handed to a pool is timed on the
thread that waits for it.

Stages nest: a scan includes the git calls and the hashing it does, and the
clones of large files a checkpoint's scan stores. They therefore do not add up
to an operation's `elapsed_ms`, and time in none of them is not shown.

```json
{"operations":5,
 "totals":{"clone":{"count":3,"total_ms":47,"max_ms":40}, "…every stage…":{}},
 "slow":[{"at":"2026-12-21T22:09:11Z","method":"new","origin":"request","session":null,"repo":"tool",
   "elapsed_ms":1864,"stages":{"git_op":{"count":43,"total_ms":1051,"max_ms":129}}}],
 "slow_ms":100,"window_s":600,"truncated":false}
```

- `operations` and `totals` count since the daemon started. An operation is one
  request or one pass of `catch_up` or `old_tree_check`; it is counted when it
  ends, so the asking `daemon_status` is not in its own reply.
- `slow` lists the operations of the last `window_s` seconds that took
  `slow_ms` or longer, the slowest first, each with the stages it ran.
  `session` and `repo` are what the request named or resolved on the way; a
  publish has the one of its batches, and none when they are of several. At
  most 50 are kept; `truncated` says one inside the window was pushed out.
- Everything is in memory, of fixed size, and gone after a restart. The mutex
  is a leaf, held to add one operation or to copy.

Code: `stages.rs` (`StageLog`, in `Core.stages`; `Subject::of`).
Tests: `stages::tests` and `tests/stages.rs`.

## Webhook status

Feature `daemon_status.webhooks`. `daemon_status {"webhooks": true}` adds
`webhooks`: the `[webhooks.<name>]` tables in force, each with how its last
delivery went. It is opt-in like `stages`; the desktop app asks for it while a
session's detail is open. Nothing is sent: `webhook_test` is the probe.

```json
{"hooks":[{"name":"grok","enabled":true,
   "url":{"scheme":"https","host":"hooks.example.com","port":443,"path":"<redacted>"},
   "events":["flow.waiting_human","flow.failed"],"queued":0,
   "last":{"at":"2026-12-24T18:02:11Z","event":"flow.failed","session":"s-abcdefgh",
     "outcome":"delivered","http_status":200,"error":null}}],
 "unavailable":false}
```

- `hooks` is in name order and has the disabled ones too. The webhooks are the
  daemon's, not a session's: an event goes to all that subscribe to it, unless
  a `webhook_emit` names the hooks it is for.
- Left out, because it is a secret or can hold one: the URL after its host, the
  values of extra headers, the key and the token, and where they are read from.
- `queued` counts the deliveries that are not settled, retries included.
- `last` is the newest settled delivery of the last 24 hours, or null. `outcome`
  is `delivered`, `rejected`, `gave_up` or `expired`; an event that the hook no
  longer wanted when its turn came is no delivery. `error` is the audit's kind
  (`timeout`, `dns`, `connect`, `tls`, `http_status`, `spawn`, `other`), or
  `credentials` when the key or token could not be read and nothing was sent.
  It comes from the end records of `webhook-outbox.jsonl`, so it outlives a
  restart. Records that 0.3.18 or older wrote have the time and outcome only.
- `unavailable` says that the daemon could not read that file when it started:
  it then delivers nothing until it is restarted with a good one.
- The read takes the notifier's mutex, which is also held while a delivery is
  written to that file, so it can wait for one disk sync.

Code: `notify/status.rs`, `Outbox::last`. Tests: `tests/unit/notify_status.rs`.

## Runs

Feature `daemon_status.runs`. `daemon_status {"runs": true}` adds `runs`: what
the requests and background passes that do long work go through, line by line,
while they go on and for a while after. `activity[]` has only the current step
of each piece of work, which a client that polls can miss, and `stages` adds up
what has ended. The field is opt-in like `stages`; the desktop app asks for it
while it shows the output of a run.

```json
[{"id":1798136885047,"method":"publish","origin":"request","session":"s-abcdefgh","repo":"tool",
  "started":"2026-12-24T18:28:05Z","elapsed_ms":9310,"state":"running","error":null,
  "sections":[{"id":17,"kind":"publish","step":null,"…the other fields of an activity…":0,"ended":true},
    {"id":18,"kind":"move","phase":"swap","…":0,"ended":false}],
  "entries":[{"ms":114,"section":17,"kind":"begin"},
    {"ms":506,"section":17,"kind":"stage","name":"check","about":"bun test","took_ms":5304},
    {"ms":6011,"section":17,"kind":"stage","name":"git_op","about":"push","took_ms":1250},
    {"ms":7259,"section":17,"kind":"end"},
    {"ms":7688,"section":18,"kind":"begin"},
    {"ms":9301,"section":18,"kind":"step","name":"swap"}],
  "dropped":0}]
```

- A run is one request that writes, or one pass of `catch_up`; a dependency
  install of the main sync is one of its own. It is listed from its first
  section on, so a read, a checkpoint and a request that is refused at once
  never are, and neither is a `compare`, whose checks are no activity. Those
  that go on come first, then the newest.
- `session` and `repo` are what the request named or resolved on the way, each
  null where that is not one: `repo` for a publish of several, `session` for a
  `new`, both for a pass and a `publish_execute`. The sections say it for each
  piece of work.
- `state` is `running`, `done` or `failed`. `done` says that the request was
  answered without an error, and what it did is in that answer; or that nothing
  went wrong in a pass or in an install of the main sync, which may have put
  work off.
- `error` is null or `{code, reason, message, session, repo}`, `reason` being
  the error's `detail.reason`. A request has the one it was answered with,
  `Unknown` too when it panicked after it may have written. A pass has the first
  one that stopped a piece of its work, and `session` and `repo` say which:
  `session` is null where a whole repo failed. In any other run both are null.
  A pass that panicked has `failed` and no `error`.
- An install that fails inside a move that goes on without it, such as a rebase
  onto a main with other dependencies, is told in the daemon's log only.
- `sections` are the run's activities in the order they began, each with the
  fields it has in `activity[]` and `ended`. The times of one that ended stand
  still. A strict plan has a `publish` section per repo that checks the plan
  (`step: "verify"`) before the ones that publish. The `old_tree_check`s go on
  all the time and are left out.
- `entries` are in the order they began, `ms` after the run did. `section` is
  the section's `id`, or null for what happened between them or on a helper
  thread while several were open. A `step` lasts until the next one of its
  section. A `stage` is one from "Stage timing": `about` is the command of a
  `check` and git's subcommand for a `git_op`, and `took_ms` is null while it
  goes on.
- A stage is there once it has taken 50 ms (`lock_wait`, `scan`) or 250 ms (the
  others); a `check` always is. `clone`, `hash` and `store_tx` are told only
  when they end, at the place where they began.
- What a check or an install prints is not in it, because that can hold secrets.
  Its last lines are in the error that a publish or an install is answered with
  when the command fails. The command of a check is shown as configured, its
  words joined by spaces, without the quotes around them.
- Kept in memory: the runs that go on and the 20 of each origin that ended last;
  of one run the last 300 entries and 100 sections, where `dropped` counts the
  entries that went. A restart ends them all. The `id`s come from
  the clock, so a later daemon does not use one again.

Code: `runs.rs` (`RunLog`, in `Core.activity.runs`), told by `activity.rs` and,
through `strata_types::stage::Watch`, by the stage timers. Tests: `runs::tests`
(`tests/unit/runs.rs`) and `tests/runs.rs`.

## Configuration preflight and upgrade startup

`git-stratad --check-config PATH` reads the supplied TOML and checks the
configuration, canonical paths and volume compatibility. A new data root may
be absent. Its nearest existing ancestor must be a canonical directory on a
volume that supports APFS clones. A dangling symbolic link in that path fails
preflight. The repo directories must be on the same volume. The command opens
no store or socket and creates no directories.
It prints one JSON line, `{"ok":true,"error":null}` on exit 0. On exit 1,
`ok` is false, `error` contains a `StrataError`, and stderr carries the
message. Argument failures follow the same format.

`git-stratad --print-plist [ABSOLUTE_BIN]` renders the LaunchAgent without
installing it. It requires an absolute `HOME`. Both the print flag and the
installer use `RunAtLoad` and set `KeepAlive.SuccessfulExit` to false. A
non-zero daemon exit permits a launchd restart. A successful exit leaves the
loaded job stopped until a start is requested or the agent is loaded at the
next login. `git-strata daemon start` kickstarts a stopped job without `-k`
and bootstraps an unloaded agent. An enabled job that is already running
returns `{already:true}`. A disabled label returns `Unsupported` with
`detail.reason = "agent_disabled"`, even if the job is running.
`git-strata daemon stop` waits for launchd's explicit service-not-found
reply (exit 113 for that label and GUI domain).

Under the store writer lock, the daemon writes a durable `{root, migrating_to}`
marker to `~/Library/Application Support/git-strata/store_state.json` after
verifying the migration backup and before starting the migration. A fresh
store writes the marker before publishing its database. Rejected opens before
these boundaries leave the prior snapshot intact. A successful open writes
`{root, user_version, migrated_from, at}`, using the verified source schema
for a migration and null otherwise. The timestamp is UTC RFC 3339. Readers treat an absent or unreadable
snapshot, a `migrating_to` marker or a `root` that differs from the
configured data root as an unknown schema. A failed or interrupted migration
leaves the marker in place. If the final snapshot write fails, startup
reports the failure. A later successful open can refresh `user_version`
with `migrated_from` set to null.

## new-lock: release-point snapshot, `new`/`add` without the repo lock, the lock-free old-tree worker

Design new-lock r7.1 (2026-11-25). The session side is session.md §9
"new-lock".

**Release-point snapshot (I2).** `Locks` keeps, per repo, a
`strata_deps::RefSnapshot { origin, chain_top, anchor, generation, valid }`
of the default branch: the three refs `publish_chain` reads. A repo write
lock's release (`Held` dropped, before the FIFO is released, so it covers
`repo_take`, `try_repo` and the cleanup take) refreshes it while the releasing
thread still holds the lock. The refresh first stats the refs' files
(`Git::strata_refs_stamp`); if they are unchanged since the last good read
only the generation moves, otherwise one bounded `for-each-ref`
(`read_strata_refs`) reads them. A failed read, or a release while the thread
unwinds, marks the snapshot not valid; the refresh runs under `catch_unwind`
and the FIFO is released whatever happens. Every write of the three refs
happens under the repo's write lock, so a snapshot is always the state at the
end of some critical section. The source (`set_ref_source`: the repo's `Git`
and default branch) is set at startup, which then computes every snapshot
under its lock, and when a reload adds a repo, which computes it before the
repo's lock is published. A missing snapshot counts as not valid.

**The lock trait for `new` and `add`.** `RepoWriteLock` gains
`try_write_as(repo, holder, f)` (a zero-wait take labelled with the request's
method), `is_shut_down`, `ref_snapshot`, `wake` and `config_epoch`. Where
`new`/`add` no longer take the lock (the head step on the snapshot, the
shadow and its attach, the pin) they call `is_shut_down` and `check_fence`
instead and refuse as the take would have. `rm`'s unpin and `add_unpin`, also
without the lock, call only `is_shut_down`: the cleanup's fence exemption is
unchanged.
`new`'s observation and its follow-ups after the session exists (`after_new`:
anchor, re-observation, reconcile) are unchanged and still wait for the lock.

**`lock_wait` detail.** A `Busy` `lock_wait` refusal's detail gains, beside
`lock`, `holder` and `holder_session`: `holder_origin` (`request` or
`background`), `holder_since` (RFC 3339) and `held_ms`, all absent when the
lock was between holders at the timeout. For lock waits the daemon adds `retry_safe: true`
in two places before workspace changes: `add`'s initial session-queue wait, and a
head-step refusal in which every failed repo failed with `lock_wait`. CLIs from 0.3.2 retry these certified `new`/`add`
refusals. A daemon advertising `new.fetch_skip` may include
`NewWarning::FetchSkipped` in the JSON warnings array.

**The old-tree worker.** `old_tree_loop` claims one queued old tree at a time
(`Sessions::claim_old_tree`, waiting at most 100 ms); a key of a session with
a foreground guard is not claimed. The claim then takes the drain's
background pass (refused: `release_old_tree_claim(claim, true)`, sleep 100 ms)
and is admitted to the catalog, installs the activity observer and runs
`run_old_tree_claim` with `WorkerLocks`:

- phase 0's `try_session(session, "old_tree")` registers a yield flag
  (`locks::with_yield`): a request that queues for the place stops phase 0's
  checks, not phase 1;
- phase 2's `try_session` does not yield; its repo take is
  `Locks::repo_abortable(repo, "old_tree", abort)`: bounded by the lock wait
  and given up once `abort` holds (a guard registered); `wake_repo` makes the
  waiter look at it again.

A busy, yielded or deferred claim is retried after `OLD_TREE_RETRY` (5 s), 50
s from the third consecutive retry. A reversible drain pauses walks and
requeues interrupted claims. On a sealed stop or restart, SIGTERM or the end
of serving, the watcher stops walks and calls `Sessions::stop_old_tree_claims`.
This wakes an idle claim before the server joins its workers, so shutdown
does not depend on the queue timer. The loop checks the stop request directly.
A claim stopped by shutdown writes no verdict and is not retried. A panic is
logged and the claim's drop guard ends it.

**Foreground guards** (`Sessions::old_tree_guard`), each registered before any
queue place or repo lock: `rm` before its `discard_action` preflight (no
deadline, held to the request's end), `restore`, `sync` once per request
before its fetch and acknowledgements (no deadline), `deps_approve` before its
queue places, and the foreground publish rebase for every batch session
(strata-publish). `resolve_move` and the strict auto-close use
`resolve::with_queue_guarded`: their admission deadline starts before the
guard, and a guard still waiting at the deadline is withdrawn and the caller
gets `Busy` `lock_wait` with `deadline: true`. Background catch-up and the
never-waiting T2 rebase only check `old_tree_claim_in_flight`: a claim of the
session in flight defers them with `Busy` `lock_wait` (holder `old_tree`),
registering nothing.

**Reload.** A reload that changes a repo's configuration bumps that repo's
config epoch after the new catalog is published (`Locks::bump_config_epoch`).
A claim reads the epoch when it is claimed, before the worker admits a
catalog, so a judgement made under the old configuration is never recorded.

**Activity.** A claim is an `old_tree_check` activity (`n`, `phase`:
`revalidate`, `walk`, `commit`, `restore`). It is not exempt long work: its
phase-2 hold is `background` and becomes a `LongHold` only past
`BACKGROUND_HOLD_MAX`.

Tests: `tests/new_lock.rs` (head step, snapshot, `--base`, fences, unpin,
`holder_*` fields, certified refusals) and `tests/old_tree_yield.rs` (phase 1
holds no lock and shows as activity, the phase-0 yield, the bounded and the
busy phase 2, guards with and without a deadline, `rm` past the lock wait).

## Bundled agent skill

I ship the files under `skills/git-strata/` in both binaries through
`strata_daemon::skill`. The production entry point schedules a background
check after startup and listener setup succeed. The test worker skips it.
The CLI has a once-per-release fallback for a Homebrew upgrade before the
daemon restarts.

Each automatic writer requires a release build without test seams at the exact
`/Applications/GIT STRATA.app/Contents/MacOS/` path for `git-strata` or
`git-stratad`. Only the official tag build embeds the public signing
certificate fingerprint. I use `codesign --verify --strict -R` to check the
app and the executable against that certificate and their respective
identifiers. The executable must match the running CDHash. The CLI worker
also checks the caller's image hash. `CFBundleShortVersionString` in the
installed `Info.plist` must match the compiled version.

I recheck the app executable, running binary's file, plist, writer lock
and saved preferences around each automatic exchange. A late opt-out
stops publication. Failures are logged and, when state can be written,
recorded for `doctor`. They leave daemon startup and publish results alone.

The separate `~/.agents/.git-strata-skill.lock` serializes both writers.
`~/.agents/.git-strata-skill.json` records the version, BLAKE3 hashes by
location and filename, the last complete scan, migrated lock paths (hashed), last failure
code and default-on `auto_update` preference. I use
`git-strata skill auto-update off` to disable automatic writes. These files
require no config or database migration.

Only the fixed home-relative directories in `skill/locations.rs` are
candidates. Independent copies include CC Switch and Gemini. Automatic checks
never create an absent skill or follow a linked directory. A link to the
canonical copy follows a refresh of that copy naturally. Writes stage a
sibling tree and use `rename_rooted_guarded` with `Swap` or, for a first
install, `Excl`. For modified or unknown copies, `clone_sibling_rooted` pins
both ends of a safety clone before the exchange. The exchange moves the
actual original to its permanent backup name, including late edits.
I check both identities and the incoming contents before rollback. I
inventory the clone and remove only verified entries, children first, with
`remove_rooted_checked`. A failed exchange can leave the clone for recovery.
Unexpected local files count as edits.
Failure at one agent leaves other locations eligible for updates. A partial
refresh records the successful copies and stays eligible for a retry.

The global skills CLI lock
uses `$XDG_STATE_HOME/skills/.skill-lock.json` when set and otherwise
`~/.agents/.skill-lock.json`. Migration takes the external CLI's exclusive
mutex, saves the original, removes only `skills["git-strata"]` and swaps in
the edited JSON. I verify the mutex, backup and JSON bytes before accepting
the exchange. If the lock or entry is missing, I check for a pending external
write before recording completion. I never create a missing lock.

## Worker fixtures

The `test-seams` feature enables `git-stratad-test`. Cargo integration tests
supply a short temporary fixture root, a HOME and a config directory. A test
process receives the root and config directory as its two arguments. Its harness
sets HOME on the child. In-process tests pass the same layout in startup options.

Before opening `daemon.lock` or binding the early listener, startup checks HOME,
the config directory and file, the socket, and the administrative paths used
by store initialization, cleanup and the ref sweep. A
missing leaf is allowed. A symlink in any of these paths, a parent traversal or
a path outside the fixture aborts startup. The worker validates the config it
actually uses again on each open attempt. An omitted data root resolves to
`.strata` under the fixture HOME. The test process uses a scripted confirmer
and allows only the Git file transport. In-process workers pass fixture HOME,
XDG_CONFIG_HOME and this same transport policy to foreground Git commands,
periodic fetch and search-index builders.

`fixture::FakeLaunchd` records bootstrap, bootout, enable, disable, print and
kickstart for a test label in a synthetic `fixture/<name>` domain.
The production adapter currently implements the existing bootstrap and bootout
operations. The other four operations return `Unsupported` until a caller is
implemented. Tests use ordinary temporary APFS directories for these checks.

Run the worker harness with `cargo test -p strata-daemon --test worker_fixture`.
The U5 source checks run with `cargo test -p git-strata --test custody`.

## Versioned request envelopes

`daemon_status.features` advertises `envelope.client`. An unannotated
request uses the original envelope. An announced `client` version
is logged once on receipt. A failed diagnostic write leaves dispatch and replay
available. The parser refuses a release below `MIN_CLIENT`
with `InvalidInput client_too_old` before invoking any handler. Unknown keys
still receive the original RPC `Failed` parser reply with the request ID.

**Request ids** (feature `envelope.request_id`, slice 10). A request may carry
`request_id`: 8 to 64 of `[A-Za-z0-9_-]`; anything else is an RPC `Failed`
parser reply. For an admitted request (a write, `drain`, a sync check or a
GC preview) the daemon records the reply, before writing it to the socket, in
memory and in `<config dir>/request-ids.jsonl` (24 h TTL, at most 4096 ids,
replies over 64 KiB in memory only; compacted on start). The same id again
gets that reply with the new `id`, even during a lease and from the next
daemon after an upgrade; nothing runs twice. While the first request still
runs, the same id gets `Busy request_in_flight` (`retry_safe: true`,
`retry_after_ms: 500`). The id under another method is `InvalidInput
request_id_reused`. Not recorded: `retry_safe` refusals (nothing started; a
retry must run) and requests refused before admission. Limit: a daemon that
dies between a handler's commit and the record can run a retry again. Older
daemons refuse the key (`unknown envelope field`), so clients send it only
when the feature is advertised. The file is a sidecar, not a store table: no
schema change, and an older daemon after a rollback ignores it.

A handover owner can use `StrataError::upgrading` to refuse an unadmitted
request. The detail identifies the handover, phase and retry delay. Genuine
startup continues to answer `Busy starting` or `Busy store_unavailable`.
The per-root schema snapshot in `store_state.json` also records
`daemon_version` so a CLI encountering a newer local schema can name the
matching release before it connects to a daemon.

## Handover parking

The worker control entry point starts parking and a matching abort resumes the
same worker. The service dispatcher decides under the drain mutex whether to
admit a potentially writing method or park its complete request. This covers
every write-class method, including drain controls, sync checks and dry-run GC,
plus standalone `publish_plan`, `diff`, `grep`, and `files`. A cross-base diff
can store blobs, and a cold search can publish an index. Each permitted
handler retains one guard for its lifetime. Other read-only methods can run.
New background passes wait until parking ends.

The queue holds up to 64 connections and 32 MiB combined. The byte count
includes each frame's newline and all bytes the reader has already taken past
it. Parked sockets leave the shutdown registry and still count toward the
connection limit. On abort their first frames run once in sequence order.
Each connection then consumes its saved read-ahead and continues serving.
Terminal stop answers untouched parked frames and their complete read-ahead
by ID with retry-safe `Busy upgrading`. On a healthy worker it waits for
previously admitted requests, including lock waiters, and background passes.
Overflow receives `Busy upgrading` with `retry_safe: true` and
`retry_after_ms: 2000` before the handler starts.

A successful `daemon_status` can serve as the App's same-stream identity
check. That stream, a stream that acquired a drain lease, and a request
presenting a lease ID on a fresh stream are generation-bound. When a write
on a bound stream meets parking, all subsequent complete in-limit frames
on that stream receive the same refusal, by ID in order. The detail includes
`generation_changed: true`. Refusal continues after abort until the peer
closes or the stream has been idle for five seconds.

Workers advertising `daemon.handover` return `handover: null` when idle.
During parking or abort replay the object has `id`, `phase` (`park` or
`resuming`), `to` (target PID), `parked` (queued first frames), and
`waiting_on`. Its `inflight` array uses the existing inflight row shape and
includes all admitted methods in the parked set. Its `background`
count includes each admitted background pass through completion.

## Archive of removed sessions

`archive.rs` runs the archiver of store.md §5.13 on a background thread that
starts once the daemon is ready. The first pass waits `startup_delay_secs`, the
next ones `interval_secs`. The thread looks at the config every second, so a
reload of `[store.archive]` (config.md §2.8) counts at once: a shorter interval
does not wait for the old one to end, and `enabled = false` stops the passes.
It also closes the shards that `archive_show` opened and nobody uses any more.
The thread runs at normal priority, although nobody waits for its result:
while it deletes rows, every other write to the store waits for it. Copying to
the shards and compaction run on the same thread, at the same priority.

A pass is a background pass (`store_archive`): it does not start while a drain
lease exists, and a drain or a shutdown ends it after the transaction that is
running or waits for its turn. When it finds a gc running it tries again after a minute. What a pass
could not move gets a line on stderr, once for each session or shard: it fails
again in every pass.

The feature `store.archive` announces the four `archive_*` methods and the
`[store.archive]` table. `archive_run` is a write method; it runs one pass on the
request's thread, whatever `enabled` says, and takes no session queue and no
repo lock.

## Store writer and pass log

**Store writer** (feature `daemon_status.store_writer`). The store has one
writer connection, so one slow operation keeps every command waiting that has to
record something. `daemon_status.store_writer` is `{ op, since, elapsed_ms,
waiting }`: the store operation that has the writer (`gc_repo`,
`record_publish`, …), since when (RFC 3339) and for how long, and how many
writes wait for their turn. The first three are null while nothing is written;
the object itself is always there. `Store::writer_status` (store.md §5.15) takes
no lock, so the reply does not wait for the write it describes.

`store_writer::watched`, around everything the worker does with the open store,
looks at the same status every 200 ms, also while the daemon starts and while a
stop waits for the last write. A write that has had the writer for 5 s gets one
line on stderr, and another one when it has ended, with its time and the most
writes seen waiting. Every batch of a gc is a write of its own, so a long gc
whose batches are short gets no line here.

**Pass log.** git-stratad installs no `tracing` subscriber, so a `tracing` event
is lost. `pass_log` prints one line on stderr for every pass of gc and of the
archiver instead, also when the pass found nothing to do or failed; launchd keeps
stderr in `daemon.err.log`. The lines of this section start with the time,
because launchd adds none:

```
git-stratad: 2026-12-22T19:10:05Z gc tool: base_gens=3 base_trees=1 dirs_retired=4 (2.4 s)
git-stratad: 2026-12-22T19:10:38Z gc app: Busy (lock_wait): waited 30000 ms before anything was written (0.0 s)
git-stratad: 2026-12-22T19:11:02Z store archive: nothing to do (0.1 s)
git-stratad: 2026-12-22T19:12:40Z store writer: gc_repo has been writing for 5 s; 3 writes wait
```

A line has the counts of the pass's report that are not zero, or the code, the
reason and the message of its error, and the time the pass took without the wait
for the repo lock. `gc <repo>` is `Store::gc_repo`, from the first gc after
a start, the hourly pass or the `gc` method; `gc --store` and `gc trash` are the
other two steps of that method. Its first step, the sweep of session directories
without a session, prints one `gc orphans: …` line for each one it retired or had
to leave, and nothing otherwise. `store archive` is one pass of the archiver, by
itself or through `archive_run`.

## Session history

Workers advertising `session.history` answer `history_list`, `history_show` and
`history_diff`, which read what a session's checkpoints recorded (store.md "Session
history", overlay.md "Recorded versions"). They take no repo lock, wait in no session
queue, write nothing, and run while requests are parked. The code is `src/history.rs`,
tested by `tests/history.rs`.

`session` is a `SessionId`, never a ticket or a cwd. It may be an open, a closed or an
archived session. Every other method except `snapshot_list` and `archive_show` still
refuses a removed one, with `NoSuchSession` or `InvalidInput` `lifecycle`, and reading
its history does not bring it back.

All three replies carry `session`:
`{id, ticket, state, repos, created, removed, archived, retention}`, with the times
null when they do not apply. `retention` is null while the session is open.

| `state` | `retention.days` | `retention.reclaimable_from` | `retention.content_pinned` |
| --- | --- | --- | --- |
| `closed` | 30 (`STORE_GC_KEEP`) | `removed` + 30 days. From then on `gc --store` may delete the session, unless it was archived first or a snapshot pins it | true |
| `archived` | null, its rows are not deleted | null | false. The daemon's own `gc_repo` takes a base older than 14 days (`GC_KEEP`) that nothing else uses, and `gc --store` takes the recorded files |

- **`history_list`**: `checkpoints: [{id, repo, base, at, reason, entries}]`, newest
  first. `repo`, `reasons` (any of them) and `path` (a change at it or under it) filter.
- **`history_show`**: `checkpoint` as above, `base_stored` (manifest and directory are
  both there), and `changes`, the recorded entries by path. Each is
  `{path, kind, from?, blob?, mode}` against the checkpoint's base, and one with content
  adds `size` and `stored` (null and false: its content is gone).
- **`history_diff`**: from checkpoint `from`, or with `from: null` from the base of `to`,
  to checkpoint `to` of the same repo. Each side is rebuilt from its own base. When
  `same_base` is false, what main changed between the two bases is part of the diff.
  `from` and `to` in the reply are `{checkpoint, at, base}`. `files`, `totals` and
  `truncation` are those of overlay.md; `truncated` is `truncation` not being empty, and
  `limits` are the ones in force.

`next_cursor` is null on the last page. It goes back unchanged as `cursor`, with the
same session, checkpoints, filters and paths; the limits may differ. These have
bounds:

| Field | Range | Default |
| --- | --- | --- |
| `history_list` `limit` | 1–500 | 50 |
| `history_show` `limit` | 1–2000 | 200 |
| `history_diff` `max_files` | 1–2000 | 200 |
| `history_diff` `max_file_bytes` | 0–16777216 | 1048576 |
| `history_diff` `max_text_bytes` | 0–4194304 | 262144 |

A number outside is refused, not clamped: a shorter answer than the caller asked for
must not pass for all there is.

| Code | `detail.reason` | When |
| --- | --- | --- |
| `NoSuchSession` | `no_history` | the id never existed, or `gc --store` deleted the session. Nothing is left to tell the two apart, so the message explains both; `detail.retention_days` is 30 |
| `NoSuchSession` | `history_deleted` | `gc --store` has begun to delete the session (store.md "Session history"), or a session past its retention has no checkpoint at all: a gc up to 0.3.14 deleted those before the session, so if it was interrupted neither an empty list nor `NoSuchCheckpoint` would be true. `detail.retention_days` is 30 |
| `NoSuchCheckpoint` | — | the session has no such checkpoint |
| `NoSuchRepo` | `not_in_session` | `repo` is not one of the session's (`detail.repos`) |
| `NoSuchPath` | `base_missing` | a base the diff needs is gone; `detail.session_state` |
| `NoSuchPath` | `not_in_version` | neither version has `detail.path` |
| `InvalidInput` | `cursor_mismatch`, `cursor_malformed` | the cursor came with other options, or is not one |
| `InvalidInput` | `limit` | `detail.{field, min, max}` |
| `InvalidInput` | `repo_mismatch` | `from` and `to` are checkpoints of two repos (`detail.from`, `detail.to`) |
| `Corrupt` | `content_mismatch`, `archive_session_missing` | stored content or the archive index is damaged |

There is no export method on purpose. `git-strata history export` calls
`history::export` in its own process (cli.md "Session history"). A daemon that created
files at a path a client chose would let a sandboxed client write outside its sandbox.

## Snapshots

`snapshot_create`, `snapshot_show`, `snapshot_list` and `snapshot_drop` expose
the snapshots of `strata-session` (session.md "Snapshots"). Feature `snapshot`
advertises all four; a daemon without it answers `UnknownMethod`.
`src/snapshot.rs` adds the session queue, the warm Trackers, the wire shapes and
the sweep.

- `snapshot_create` waits in the session queue like any other write and runs
  under it. It uses the live Trackers of the tracked repos, so files that they
  know are not read from disk again, and puts them back afterwards. An untracked
  sibling has none and is scanned from the start each time. `ttl_s` is 60 seconds
  to 90 days (`SNAPSHOT_TTL_S`; otherwise `InvalidInput` `ttl` with `min` and
  `max`) and defaults to 7 days (`SNAPSHOT_KEEP`). `note` follows the rules of a
  completion mark's note.
- `snapshot_show` and `snapshot_list` take no queue and no lock, and work for
  sessions that were removed. `snapshot_show` reads the refs of the snapshot.
- `snapshot_drop` waits in the queue of the session that owns the snapshot.
  Dropping one twice succeeds with `already: true`. One that an unfinished
  operation holds is refused at once (`Busy` `snapshot_held`).
- **Cancelling.** A client that goes away does not stop a capture: it runs to its
  end, and the snapshot is listed. A drop during a capture waits for it, like
  every write at most `LOCK_WAIT` (30 s, then `Busy` `lock_wait`), and then
  releases what it made.

**`snapshot`**, in the replies of create and show. Every key is always present;
one that does not apply is null.

| Key | Meaning |
| --- | --- |
| `id`, `session`, `strict`, `note`, `created`, `expires` | The request |
| `state` | `capturing`, `ready`, `expired`, `releasing` or `released`. `expired` is a ready snapshot past its expiry: it still protects, but do not start work from it |
| `complete` | Nothing was left out (`Snapshot::is_complete`). Null before the capture verified |
| `reason`, `released` | Why and when it was given up: `dropped`, `expired`, `failed` or `interrupted` |
| `capture` | `{started, verified, attempts}`. Null before the capture verified |
| `repos` | By repo: `SnapshotRepo` (types.md "Snapshots") with `deps.drift` added. Null before the capture verified |
| `pins` | By repo: `{state, ref, oid}`, where `state` is `held`, `missing`, `moved` (with `actual`) or `unknown` (with `error`). Empty once released |
| `held_by` | The unfinished operations that keep it from being released |

`snapshot_list` rows have the same keys up to `released`, and `repos` as a list
of names. Released snapshots are listed only with `all`, until gc deletes them or the
archiver moves their session.

**`warnings`** of create and show are computed from what is stored, so show
repeats what create said. Each has `kind`, `repo` and `message`:

- `uncaptured`, with `what` and `count`: the snapshot leaves this content out.
- `deps_drift`, with `drift`: the sealed dependency set no longer matches.
- `ref_lost`: the ref of a ready snapshot is missing or moved, so
  git may collect the commit.
- `ref_unknown`: the repo could not be asked, for example because it is missing
  from the config.

**Replies of a release.** `snapshot_drop` answers `{snapshot, session, state,
reason, already, pending: [{repo, error}], moved: [{repo, oid}],
base_rev_unreferenced: [{kind, repo, oid}]}`. With something `pending` it is
still a success, with `state: "releasing"`: every object stays protected and the
sweep goes on with it. `base_rev_unreferenced` names a commit that no ref
contains any more, as `rm` does, also when the snapshot's ref was already gone.

**`rm` of a session whose local base only snapshots keep** adds
`base_rev_snapshot_only: [{kind, repo, oid, snapshots: [{snapshot, state,
expires}]}]` to its reply. `expires` is null for one that is being taken or
released: it may go with the next sweep. Without a snapshot the same commit is in
`base_rev_unreferenced`.

**The sweep** releases expired snapshots, finishes half-done releases and gives
up captures whose request or daemon ended (`release_if_due`). It runs on the
reconcile thread, once right after the daemon starts serving and then before
each hourly pass, so that the gc in that pass can take what it freed. It is not
part of the startup sequence: many expired snapshots would delay it by a git call per repo.
Each snapshot is judged under `try_session`; a busy session is skipped, and so
is a snapshot that an unfinished operation holds. The sweep is the background
pass `snapshot_sweep` or part of `reconcile`, so it does not start during a
drain and stops between two snapshots when one begins.

`daemon_status.reconcile.last.snapshots` is the result of the sweep before the
last pass, `{released, skipped, failed}`:

- `released`: the reply of each release.
- `skipped`: `{snapshot, session, holder}` when the queue of the session was
  taken, `{snapshot, session, error}` when the release answered `Busy`, for
  example because an unfinished operation holds the snapshot.
- `failed`: the reply of a release that left something `pending`,
  `{snapshot, session, error}`, or `{error}` when the snapshots could not be
  listed. A panic in either is such an `error` too (`Unknown` `panicked`), and
  after one over a snapshot the sweep goes on with the next.

The result is `{panicked: true}` when the sweep panicked anywhere else. The pass
goes on all the same.

Nobody waits for these results, and that of the sweep at start is not kept. So
the daemon's log (`Options::alert`) names, once per daemon each: a commit that no
ref contains any more, a ref that something else moved, and what could not be
released. A log that cannot be written does not stop the sweep.

**gc.** Every gc keeps what a snapshot pins (store.md "Snapshots (schema v9)").
`gc{store: true}` reports the released records it deleted as `snapshots`, and
its dry run counts them.

Tests: `tests/snapshot.rs`, `tests/snapshot_end.rs`, and the parameter cases in
`tests/rpc.rs`.

## Strict publish plans

`publish_prepare`, `publish_execute` and `publish_status` expose the strict plans
of `strata-publish` (publish.md "Strict publish plans"). Feature
`publish.strict_plan` advertises all three; a daemon without it answers
`UnknownMethod`. `src/strict_plan/` adds the filter for what has landed, the
stored plan, one run at a time and the wire shapes. `publish` and `publish_plan`
behave as before.

**`publish_prepare`** drops the selectors whose content has landed, as `publish`
does, and keeps their proofs. A proof counts while its commit is on the chain or at
origin; without one the selector is pinned like the others. It then pins the repos
that are left in name order, each under the queues of its sessions and the repo
lock, after a fetch. A plan is stored only when every repo could be pinned, and it
can be run for 24 hours (`PLAN_KEEP`). When everything had landed there is nothing
to run: the reply has `state: "done"` and the proofs, nothing is stored, and
`plan_id`, `created` and `expires` are null.

With `memory.strict.v1` I accept an optional `memory_run` on this write
only. I use a typed run ID to [locate a possible strict flow](#background-observation-and-restart).
I return the same plan document and keep the existing admission,
deduplication and confirmation rules. Omission or null skips observation.

Feature `publish.validate_group` adds `validate_group` to `publish_prepare`
only. It defaults to false. When true, the daemon finishes every candidate
first, pins read-only siblings, matches sealed dependencies and runs
[group validation](publish.md#group-validation) before recording the plan.
If everything already landed the report has an empty list. A failed
preflight returns the error with `detail.repo` and the available
`detail.group_validation` rows. A command failure names `check_kind`
(`checks` or `group_checks`), index and output tail.

I use the [publish seed policy](publish.md#55-检查) for configured
checks, including checks of the replayed tip before a headless push.
I build the private index first, then supply ignored, untracked files
from the main checkout. I report `command`, `exit_code` and up to
8 KiB of `output_tail` on `CheckFailed`. I mask credentials in the command
and output before I record the error.

**`publish_status`** waits for no queue and no lock, fetches nothing and writes
nothing. It also answers for a plan that is running, done or past its expiry,
until gc deletes the plan (store.md "Schema v10").

**`publish_execute`** delivers what is left:

1. A plan has one run at a time. A second caller gets `Busy` `plan_running` at
   once and starts nothing.
2. A repo that has its commit is reported in `already_published` and left alone,
   also when its push was refused or never sent: a run never pushes such a commit
   again. `git-strata push` does. An entry whose push was never sent has `stopped`
   `Interrupted` beside `push: null`, which alone is a repo that does not push;
   `publish` and `publish_plan` mark such a commit the same way. Once a push has
   brought it to origin, the entry reads `Pushed`. A commit that a human took off
   the chain before origin had it has `stopped` `Dropped`, however its push ended.
   There is nothing to push then. Origin means the branches that strata fetches
   (`default_branch` and `publish.branch`): a commit that waits on another one, such
   as an open pull request, counts as dropped too. This is asked anew for every
   answer, so the mark goes once origin has the commit. The entry's `fix` is the
   command that plans again what the repo lost: the plan's own commit there, and
   what had landed without being pushed when the plan was made. The `fix` of a
   refusal has that repo as well, and auto-close does not list the entry as
   `push_refused`. A repo has one entry. When several commits had landed, a plan
   names the newest one, and `publish` names one that was never sent, if there is
   any. It does so too where the answer would be `NoCommit` because no publish of
   its session explains another file of the request. When `publish_prepare` refuses
   a repo, `detail.already_published` names such a commit of it.
3. What an earlier run left without an end is settled first (publish.md
   "Claims"): from git, the ref audit and origin, never by doing it again. While
   that proves nothing the answer is `Unknown` `plan_unknown`. When origin could not
   be asked (its fetch failed, or another call holds the repo) and nothing here
   tells, that error is the answer. Either way no repo of the plan is started, and
   what is there stays as it is.
4. Every repo that is left is verified, and so is every repo where all that was
   asked for had landed. A problem in the last one refuses the run before anyone
   is asked and before the first commit. A group plan then repeats the
   combined preflight before any new claim or confirmation. On a partial
   run, it also verifies each delivered participant's tree without
   publishing that repo again.
5. Then repo by repo, in the plan's order: the confirmation of §5.5 if the push
   needs one, the checks of the plan again under the repo lock, the commit, the
   push. The id only names the plan. It approves nothing, and an approval given for
   one run or one repo counts for no other.
6. The first failure ends the run. Its detail has `published_before` and
   `already_published` like that of `publish`, `plan`, and in `plan_state` how far
   the plan is (`state` below). The next `publish_execute` goes on with the repos
   that have no commit yet, under the same checks.
7. A run that reaches its end judges the sessions for auto-close, as `publish`
   does.

**The document** that `publish_prepare` and `publish_status` answer. A key that
does not apply is null. Left out instead are `from` (no rename) and `content` (a
deletion) of a file, `rules.push_url` of a repo that does not push, the `detail` of
a problem that has none, and `stopped` and `landed_later` in `landed`.

| Key | Meaning |
| --- | --- |
| `plan_id`, `created`, `expires` | The plan |
| `state` | How far the runs got: `not_started`, `running`, `partial`, `done` (every repo is `committed` or `pushed`) or `unknown`. It does not say whether the rest can run; `validity` does |
| `validity` | `{ok, problems}`: whether a run could start what is left, by what is known here. Each problem is the refusal a run would give (`code`, `message`, `detail`) with its `repo`. Origin may have moved since, so only a run gives the final answer. Null while the plan runs, while an outcome is not known, and when nothing is left |
| `repos` | One entry per repo that gets a commit: its `PlanRepo` (types.md "Publish plans"), with the keys below |
| `repos[].batches[].files`, `repos[].diff` | The first 200 entries each. `files_total` and `diff_total` are exact |
| `repos[].checks` | Mandatory `commands` and pinned `siblings`. In a group plan the sibling list contains read-only inputs and `rules.group_checks` lists the additional commands. |
| `group_validation` | Only when requested. `repos[]` gives `repo`, `source` (`candidate`, `session_pin` or `main_tip`), `tree`, `deps`, `status`, `checks_ran`, `group_checks_ran` and the candidate's `inputs_hash` or sibling's `session`. `rollout_order` is `unverified` across repos and otherwise `not_applicable`. |
| `repos[].confirm` | A run will ask a human before this repo's push |
| `repos[].execution` | The repo's claim: `{state, publish, commit, push, attempts, steps, stopped, claimed, updated}`. `state` is `not_started` (a run may start it), `running`, `committed` (the repo does not push), `committed_not_pushed` (the run ended before its push), `pushed`, `rejected` (the commit is on the local chain and the remote refused it) or `unknown`. `attempts` counts the publishes begun for the repo (two for a run that has to install dependencies first), `stopped` is what ended the last one early, or `Dropped` when the commit of a `committed_not_pushed` or `rejected` repo was taken off the chain since. Without a claim `attempts` is 0 and the rest is null |
| `repos[].execution.steps` | `{commit, ref, push, rebase, auto_close}`, each with a state of its own: `not_requested`, `not_started`, `running`, `done`, `rejected`, `waiting` or `unknown`. `rebase` and `auto_close` are looked at again for every answer, because the catch-up moves the sessions and a later push closes them after the run. For `rebase` a session that is only behind main has moved: main-follow makes no row while there is one of the session's own publish. A step that a dead run was at does not read `running`: it is `unknown`, or `not_started` for the `commit` of a repo where nothing was delivered and for an `auto_close` whose sessions are still open |
| `landed` | The selectors that need no commit: `{repo, session, checkpoint, path, publish, commit, push}`. `push` is how the commit's push stands by now, with `stopped` and `landed_later` as in `already_published` (without `fix`). A push that was there before the plan is just `Pushed` |

| `code`, `detail.reason` | When |
| --- | --- |
| `InvalidInput`, `no_such_plan` | No plan has this id: a wrong id, or gc deleted it |
| `Busy`, `plan_running` | Another call runs the plan (`plan`, `fix`) |
| `Unknown`, `plan_unknown` | What an earlier run did in a repo is not known (`plan`, `publish`, `commit`, `push`, `fix`) |
| `HeadMoved`, `plan_target_moved` and `Drift`, `plan_expired` | A pinned fact is another one now (publish.md "Strict publish plans"). The plan stays as it is and is never rebuilt; `fix` is the command that makes a new one |

`publish_prepare` gives the refusals of `publish`, and `Busy`
`workspace_changing` when a file is written while it is being pinned. The `fix` of
`baseline_moved` names the `--prepare` command.

**A plan keeps its sessions open while it has work left.** The daemon's own close
refuses with `plan_pending` (`docs/p1-autoclose.md` §2, clause 8) when the session
is in a plan of which

- a run is going on and has not finished a repo yet,
- a repo has an outcome that is not known, or
- a repo has not been published, and the next run could still do it, whether or
  not the plan has been run before.

Every session of the request counts, also one whose part had landed before. The
detail has `plan`, `repos`, `state` (`running`, `unknown` or `not_started`) and
`plans` with all of them. A plan that is done, has expired or no longer matches
lets go: the run that finishes it judges its sessions again, and so does a later
push, because a session that was not closed is marked done. `git-strata rm` does
not ask: who removes the session ends the plan.

Tests: `tests/strict_plan.rs`, `tests/strict_claims.rs` (restarts, a dead run, a lost
push, the hold), and the parameter cases in `tests/rpc.rs`.

## Forks

`fork` makes a session from a snapshot (session.md "Forks"). Feature
`session.fork` advertises it; a daemon without it answers `UnknownMethod`.
`src/fork.rs` bounds how many are made at once and shapes the reply.

- It waits in no session queue: nobody knows the new session before the reply,
  and the store holds the snapshot. At most 4 forks are made at the same time
  (`FORKS_AT_ONCE`), since each clones every repo of the snapshot. A request
  waits up to `LOCK_WAIT` (30 s) for a place; then `Busy`, reason `fork_queue`,
  with `limit` and `retry_safe: true`. Nothing was created by then. A daemon that
  is closing answers `ReadOnly` `shutting_down` at once.
- `ticket` and `agent` follow the rules of `new`.
- **Reply.** `manifest` is that of the new session. `fork` is the store's record:
  `{session, parent, snapshot, state, created, repos}`, with `{tracked, head, base,
  parent_generation, parent_checkpoint?, ref, checkpoint?}` for each repo.
  `warnings` has `{kind, repo, message}` and more by kind: `uncaptured` as in the
  snapshot, since what that left out is not in the fork; `deps_drift` (`drift`),
  measured in the finished fork; `conflicts` (`count`, `paths`), files the parent
  has not merged with main; `seeds_skipped` (`paths`), seeds of the main checkout
  that were not copied. `parent_closed`, `parent_moved` and `parent_leaving` have `repos`
  in place of `repo`: why the fork cannot be merged, or will not be able to
  (`ForkReport.parent`).

**What a fork is refused.** `publish`, `publish_plan`, `publish_prepare`, `sync`
without `check`, `add` and `assign` answer `InvalidInput` with reason
`fork_candidate` and the `session`, `parent` and `snapshot`, before anything is
written.

**What passes it by.** Main is never followed for a fork, nor for a session that a
fork can still be merged into: `sync --check` and `status` report `following: false`,
and their `behind` still counts. The parent's row also has `held_by_forks: true`,
which tells it from a repo that is configured not to follow main. Neither has a
`fix`, with one exception: a move that the parent's own publish or a replay asked for
is not held back, and while it is pending the parent's `fix` is the sync that ends it.
A deps rollout skips forks, a push reports no rebase for them, and a completion mark
on a fork closes nothing.

A move to main that was due before the session had a fork waits (`FixedBases::holds`):
`auto` has the state `waiting` and the reason `held_by_forks`, without the `detail` of
its last attempt. It is not escalated to the Stop hook and gives no `AutoRebaseStuck`.
Auto-close still reads the stored reason, so a conflict that stopped the move keeps the
session open. After a push or a publish of another session, auto-close does not judge a
done-marked session that a fork can still be merged into. Its own full publish closes it
as always. A fork that is made while such a close is under way can still lose its parent,
which the trash keeps; the reply then has the warning `parent_closed` as a rule.

**A `sync` of the parent** goes through. It takes the session off the base that it shares
with its forks, so none of them can be merged any more. The reply names those that could
be merged before in `forks_left: [id]`, and `next` says so too. Without such a fork the
field is absent. When a sync of several repos moved some and failed in the next, the field
is in the error's detail, beside `done`.

**`status`** has `forked_from: {session, snapshot}` for a fork and `forks: [id]`
for a parent.

Tests: `tests/fork.rs`, and the unit tests in `src/fork.rs`.

## Comparing forks

`compare` says what every fork of a session did since it was made, and how its checks
come out. Feature `session.compare` advertises it; a daemon without it answers
`UnknownMethod`. `src/compare.rs` holds it; nothing is ranked and nothing is stored.

- **Which forks.** Those of `parent` that are not removed, oldest first. The parent may
  be closed. Without any: `InvalidInput` `no_forks`.
- **One capture each.** A fork is read once, as a snapshot that is taken under its queue
  with its warm Trackers and released with the answer. When the fork is busy then, the next
  sweep finishes the release; when the daemon dies first, the capture expires after 24
  hours. All the rest is read from the captures, without any queue, so work in a fork can
  go on while its checks run. A fork whose queue stays taken for `LOCK_WAIT`, that keeps
  changing, or that is not a finished, healthy session is in `not_compared` with its error,
  and the others are compared.
- **One comparison at a time** runs checks, because two would share a directory and spoil
  each other's times. The second is refused at once: `Busy` `compare_running`,
  `retry_safe: true`. `no_checks` takes no turn.
- **Checks.** Each state is put together in one private directory and checked there
  (publish.md "Checks of a comparison"): first the state that the forks of a snapshot
  started from, then each of them. For the checks of each repo that is done anew, with all
  repos of the state side by side. So a comparison clones every repo of the session once per
  state and checked repo. `check_siblings` that the session does not have are the same for
  all states; one whose base is not built is not built here either. The checks of a repo run
  for a fork only if the repo or one of its `check_siblings` differs from the start, in files
  or in the dependency set, and for the start only if they run for some fork. A line of
  `checks` is ended after 15 minutes. An error while a state is put together for the checks of
  one repo is their result (`skipped`), and the next ones are tried.
- **Ending early.** The comparison stops when the daemon closes (`ReadOnly`
  `shutting_down`) or when nobody waits for the answer any more (`Busy` `client_gone`),
  also in the middle of a check. A drain waits for it, as for a publish.

**Reply.** `{parent, groups, not_compared: [{session, error}], next}`. A group is the forks
of one snapshot, which began as the same state; the results of two groups say nothing about
each other.

| Key | Meaning |
| --- | --- |
| `groups[].snapshot` | The snapshot the forks were made from |
| `groups[].start.repos.<repo>` | `{head, deps, checks}` of the state they started from, for each tracked repo |
| `groups[].forks[]` | `{session, ticket, comparable, differs, repos}` |
| `differs[]` | `{reason, repo, message}`: why the results of this fork cannot be held against those of another. `other_deps` (another dependency set than the start), `deps_not_sealed` (no set is sealed for its inputs), `left_out` (content that no checkpoint holds), `checks_skipped`. The sets are those that the checks ran with. Where none ran, other install inputs or another base count as another set |
| `comparable` | `differs` is empty |
| `repos.<repo>.totals` | `{files, added, removed, uncounted}`; `uncounted` files are not text, or too large |
| `repos.<repo>.files[]` | `{path, change, from?, added?, removed?}`, where `change` is `added`, `modified`, `deleted` or `renamed`. At most 200; `omitted.files` counts the others |
| `repos.<repo>.install_inputs`, `packages` | The changed files that dependencies are installed from, at most 200 (`omitted.install_inputs`), and the packages they change (deps.md §5.13a) |
| `repos.<repo>.left_out` | As `uncaptured` of a snapshot, and the kind `hidden`: files of the start that the fork changed and that no scan lists any more (session.md "Files no scan lists") |
| `repos.<repo>.deps` | `{set, drift}`: the set its base has, and what no longer matches it |
| `repos.<repo>.checks` | By `state`: `none` (none configured), `not_asked`, `not_needed` (neither the repo nor its `check_siblings` differ from the start), `ran` with `{passed, seconds, cpu_seconds, runs}`, or `skipped` with `{reason, message, error?}` |

`runs[]` has for each line of `checks` the `command`, `passed`, `exit_code` or `signal`,
`timed_out`, `seconds`, `cpu_seconds`, and the end of its output unless it passed.
`seconds` is one run, in a fixed order, on a machine that does other work too.

Tests: `tests/compare.rs`.

## Merging a fork

`merge` brings what a fork did back into the session it was made from (session.md "Merging
a fork"). Feature `session.merge` advertises it; a daemon without it answers
`UnknownMethod`. `src/merge.rs` keeps both sessions still, lends their Trackers and shapes
the reply.

- **Queues.** It runs under the queue places of both sessions (`with_queues_guarded`). The
  wait for them, for a running publish of the parent and for the old-tree worker counts
  toward one `LOCK_WAIT`. A dry run takes them as well. Repo locks are taken one at a time;
  once a workspace was replaced, the merge waits up to 10 minutes for the next one instead
  of `LOCK_WAIT`, because stopping there would leave it half done. Both limits hold although
  the request has its queue places by then (`Locks::with_repo_within`, which
  `RepoWriteLock::with_write_for` calls).
- **Shells and open files.** `cwd`, `caller_pids`, `allow_cwd` and `allow_cwd_holders` are
  those of `sync`. A caller that stands in any tracked workspace of the parent is refused
  (`OpenFiles` `caller_cwd`), also when the merge would not change that one; a dry run is
  not. A running size scan lets go of the parent first, as for every move.
- **Not cancelled.** A client that goes away does not stop a merge, and a drain waits for
  it. `daemon_status.activity` shows its moves with the cause `merge`.
- **At start** the daemon ends the merges that were cut off, once `recover` has settled the
  open moves. `status` has `half_merged` for a parent that is merged in some repos only, and
  names the repo that a human has to settle first (`uncertain`).

**Reply.**

| Key | Meaning |
| --- | --- |
| `from`, `into`, `dry_run` | The request |
| `clean` | Every repo merges without a decision |
| `merge`, `snapshot` | The number of the recorded merge, and the parent as it was before, kept 7 days. Absent when nothing was merged; `snapshot` also when no workspace changed |
| `repos.<repo>` | Every repo that both sessions track: `{since, fork_from, fork_to?, before?, after?, files, merged, lww, conflicts, install_inputs, now_ignored?, now_visible?, old_tree?}` (session.md) |
| `files[]` | `{path, change, from?}`: what changes in the parent. Empty: its workspace stays the one it is |
| `conflicts[]` | `{path, kind, ours_path, theirs_path, base, ours, theirs, hunks}`: `ours` is the parent, `theirs` the fork (overlay.md "Three-way merge") |
| `left_out` | By repo: what the fork's workspaces hold and no checkpoint does. It is not merged |
| `warnings[]` | `{kind, repo, message}` and more: `uncaptured`, `install_inputs`, `now_ignored`, `now_visible`, `cwd_stale`, `held_old_tree`, `checkpoint_failed`, `merge_not_ended` |
| `next` | What to do now |

A list has at most 200 rows, and `omitted` counts the others by its name. The regions of
all conflicts together have at most 256 KiB of text; `conflicts[].omitted.hunks` counts
those that did not fit.

**Conflicts.** A dry run that finds some succeeds with `clean: false`. Without `dry_run`
the answer is `Conflict` `merge_conflicts`: its detail is the reply, with `fix` in place of
`next`, and nothing was merged. The other refusals are those of session.md.

Tests: `tests/merge.rs`, and the parameter cases in `tests/rpc.rs`.

## Project memory records and retention

I use [memory/format.rs](../../crates/strata-daemon/src/memory/format.rs)
and [memory/retention.rs](../../crates/strata-daemon/src/memory/retention.rs)
to compute and check one repository's edition in memory. I take a verified
strict round, its terminal UTC instant, the complete pinned `PlanRepo` and
the settled outcome for that repo. These helpers do no I/O and grant no
delivery or publication authority.

### OKF v0.3 bundle

I generate exactly three indexes and one note per retained entry. I use
UTF-8, LF line endings and a final newline for Markdown. I link every note
directly from each index, newest first, using the paths below.

| Index | Relative link to each note |
| --- | --- |
| `index.md` | `wiki/sources/<id>.md` |
| `wiki/index.md` | `sources/<id>.md` |
| `wiki/sources/index.md` | `<id>.md` |

I put `okf_version: "0.3"`, a title and a description in root frontmatter.
I omit frontmatter in both nested indexes. Each `Publish record` uses a
fixed title, description, status, tags and first-person body. I put the
completion time in `generated.at` as RFC 3339 UTC, the opaque entry ID in
`urn:git-strata:memory:<id>`, `1` in `x-strata-schema` and the full
`PlanRepo.diff` length in `x-strata-changed-paths`. I record that required
tests passed and review was approved. I use `committed` for a local commit
and `pushed` for a change confirmed at origin. I make no claim about who
pushed or whether deployment occurred.

I omit repository names, siblings, other repos' totals, changed filenames,
branches, source IDs, messages, commands, personal data and arbitrary text. The
[synthetic bundle](../../crates/strata-daemon/tests/fixtures/memory/bundle/index.md)
shows the exact profile for one push.

### Private manifest and revision

I use `content_hash` as 64 lowercase hex digits. For each digest below I
prefix every field, including the domain, with its byte length as a big-endian
`u64`. I use the ASCII spellings of typed IDs and the UTF-8 bytes of text.

| Digest | Ordered fields |
| --- | --- |
| Entry ID | `memory.entry.v1`, the [repo key](../config.md#project-memory-and-repository-identity), plan ID |
| Directory guard | `memory.guard.v1`, 16 volume UUID bytes, file ID and birth seconds since the Unix epoch as big-endian `u64` values, birth nanoseconds within the second as a big-endian `u32` |
| Entry facts | `memory.facts.v1`, run ID, plan ID, one round byte, scope, input fingerprint, this repo's base tree, candidate tree, commit, outcome label, complete note bytes |

I serialize [manifest.json](../../crates/strata-daemon/tests/fixtures/memory/manifest.json)
as compact JSON with fields in this order. I store `schema` (1), `repo_key`,
`guard`, `evicted_through` (initially null), `entries` and `files`. Each entry
stores `order`, `outcome`, `changed_paths` and the private `facts` digest. An
order tuple holds `completed_at` with `secs_since_epoch` and `nanos_since_epoch`,
then `id`. I sort the file map by bundle-relative path and record each file's
`bytes` and `hash`. I hash the exact manifest bytes to obtain the revision.
I use just those 64 hex digits for `CURRENT`. Neither file ends in a newline.

I check the pointer, schema, binding, limits, order, unique IDs and eviction
boundary. I regenerate the complete bundle and manifest and require byte
equality, including the file set. I never follow a supplied link or use a
manifest path to locate a note. I can verify the format after the original
evidence expires. This check cannot establish authorship.

### Per-repo limits

I order by descending completion instant, then descending entry ID bytes.
An identical retained record changes nothing. If the same ID has different
facts, I report `memory_duplicate` and keep the original bytes and age.
I reject a projection that cannot fit alone before evicting anything.

I keep at most 256 entries and 268,435,456 logical bytes per repo. I count
each note, all three indexes, the manifest and `CURRENT` with checked
addition outside the manifest. Equality fits. I cap each note at 4 KiB and
the indexes plus manifest at 1 MiB. I remove the oldest entry and regenerate
until both limits hold. I retain only the greatest evicted order tuple in
`evicted_through` and include its bytes in every recalculation. I ignore late
arrivals at or below that tuple, including after restart. A newer claim for
the boundary ID also conflicts. An incoming oldest record can advance the
boundary without changing any retained note.

### Vault ownership and recovery

I keep each [vault](../../crates/strata-daemon/src/memory/vault.rs) under
`<root>/memory/v1/repos/<repo-key>/`. I use the applied catalog and a
previously verified binding. I let only the daemon's background worker
publish a verified projection. I expose no memory write command or RPC.

| Relative path | What I keep |
| --- | --- |
| `.lock` | An empty, stable file outside the editions. I never recreate a missing lock in a visible vault. |
| `CURRENT` | The 64 lowercase hex digits of the committed revision. I treat a missing or malformed pointer in a visible vault as damage. |
| `editions/<revision>/` | I keep the private `manifest.json` and the read-only `bundle/` together. |
| `.stage-<nonce>/` | I reserve one directory for building or retiring an edition. On first use I reserve a sibling of the repo directory for the whole unpublished vault. |
| `.next` | I sync the proposed pointer here before a swap. Immediately after the swap it holds the old pointer until cleanup. |

I open the canonical data root without following links. I reject checkout
or Git common-directory overlap, a root writable by others, extended ACLs
and mounts that ignore ownership. Below the root I require the effective
user to own each component. I use `0700` directories and `0600` files,
with `0500` directories and `0400` files in a published bundle. I check
the stored spelling, physical device, type and identity through pinned
descriptors. I reject links, special files, unexpected entries and excess
bytes. I never take a filename from a manifest or follow a Markdown link.
These checks cannot protect against a process with the same user identity.

I read without taking a writer lock or creating anything. An absent repo
is empty. I open just the [edition](../../crates/strata-daemon/src/memory/edition.rs)
named by `CURRENT`, validate all the bytes, then recheck the binding,
catalog, directories and pointer. If a rotation invalidates the snapshot
I discard the result and report `memory_changed`. I never serve a stage or
choose a revision by directory order.

I take nonblocking exclusive locks on the repo directory and `.lock`.
The directory lock covers first use and replacement of the lock file.
I derive the stage name from the repo key, directory guard and parent
inode so a restart can find the same slot without searching sibling vaults.
I read the head under the lock and finish verified cleanup before another
build. I check free space, write the manifest first, build without hard
links, seal the bundle and sync files and directories from the bottom up.
I install the edition with an exclusive rename and sync both parents.
I recheck both editions, the binding, lock and pointers. I serialize only
the final catalog check and rename with catalog publication. For first use
I install the entire initialized repo with an exclusive rename. For an
initial race I reopen and lock the winner before discarding an empty
reservation. For an update I swap `.next` with `CURRENT`. I sync the
parent before retirement.

I treat a failed durability check after the switch as
`memory_outcome_unknown` and preserve the evidence. On restart I trust
only a validated head. I never promote an interrupted first build. I
allow at most one other copy and move a verified retiree back to the
reserved stage before unsealing its directories. I remove only files
whose bytes match the bound manifest, recheck the directory chain before
each unlink and remove the manifest last. An interrupted cleanup can
therefore continue from a verified subset. I leave foreign, conflicting
or unrecognized data in place and suppress further publication. A cleanup
failure after a durable switch is `memory_cleanup`. I keep no backup of
evicted entries. An open descriptor or a filesystem snapshot can still
retain their blocks.

### Verifying strict delivery for project memory

I call [`Core::verified_memory`](../../crates/strata-daemon/src/strict_plan/memory.rs)
with a pinned data directory, a run, a source session, a plan and the
repository bindings from prepare. I derive the handoff location from the
applied root. I use the [completed strict flow](flow.md#inspecting-a-completed-strict-flow)
verifier in `strata-flow`. It releases both handoff locks before I read
the store. I never start a runner or read a workspace to reconstruct proof.

I compare the frozen selectors with the union of the stored batch paths and
already-landed paths for that session. I require the same nonempty set of
repositories in the bindings, the final reviewed version, the selectors
and the plan's candidates. I compare both tree IDs for every candidate.
I count paths from its full stored diff, including entries beyond the
200 shown in a status reply. I give no entry to a check sibling, another
session member or a landed selector.

I check the [claims and publish rows](publish.md#delivery-evidence-for-project-memory)
while the plan is idle. I reread the evidence and recheck the applied
catalog, data directory, checkout resolution and common-directory guards.
I discard the whole result if a participant fails or a binding changes.
Only then do I render one projection per candidate, with the terminal
transition time and the verified outcome. I can use retained rows after
auto-close or plan expiry. If GC removed the plan or its proof I leave a gap.

I return no projection for a canceled, failed or superseded run. I report
an unfinished or locked run or an executing plan as busy. I keep source
errors private and return fixed reasons. I finish verification before
opening any vault for writing.

### Background observation and restart

I start one optional [observer](../../crates/strata-daemon/src/memory/worker.rs)
alongside the other serving loops after startup. An idle first scan creates
nothing. After [prepare](../../crates/strata-daemon/src/strict_plan/prepare.rs)
stores a nonempty plan with a run hint, I make a single nonblocking offer.
I take the ID, candidate repos and creation time from the stored plan.
I require a single source session across all batches and already-landed
paths. The hint supplies no destination, approval or delivery facts.
I never enqueue from execution, status or a webhook.

I capture the data root's identity from its open directory. Each offer takes
the candidate bindings from the pinned catalog, tries the queue once and
does no filesystem or Git work. I coalesce by run and plan, keeping the
original age. The queue holds at most 256 locators. An absent worker, a
contended queue or a full queue can leave a gap.

I never turn a missed offer or worker failure into a publish error.
The worker alone checks the terminal run and [settled delivery](#verifying-strict-delivery-for-project-memory).
I never prompt, run tests, retry delivery or change auto-close for memory.
I keep manual offers, deterministic passes and fault injection behind
`test-seams`.

I persist a [private locator](../../crates/strata-daemon/src/memory/pending.rs)
under `<root>/memory/v1/pending/<digest>.json` before checking the run.
I derive the filename from the typed run and plan IDs. I store only the
version, offer time, run, plan, source session, root digest and repo names
with their binding digests. I cap each file at 64 KiB and the directory
at 256 entries, including temporary and unrecognized files. I use private
directories and files (`0700` and `0600`), sync the temporary file, install
it with an exclusive rename and sync the directory. I check the descriptor
chain, filename, canonical bytes, root and bindings again on recovery.
I reopen each checkout through the daemon's Git opener before polling or
retiring work, even at expiry. I discard a verified unpublished temporary
file without polling it. I leave unknown formats, binding mismatches and
unsafe files for inspection. I never scan old handoffs for work or
retarget an observation to another checkout.

I take `memory_observe` background admission for each pass, with no
publish or session queue place. I rotate through at most 16 due locators
per pass. I double the retry delay from one second to at most 60 seconds
for a live run, contention or transient failure. I defer work while the
configuration on disk differs from the applied catalog. I yield between
locators and repositories for drain or shutdown. I retire failed, canceled,
superseded and pruned work without a note. I expire a locator 14 days
after the original offer, independently of the plan's execution deadline.

I verify the complete source before each attempt. A busy repo leaves the
other verified participants free to finish. After an interruption I check
each current edition for the same entry, finish any necessary locked
cleanup and write only missing entries. I remove the locator once I can
account for all participants or retire the observation. A missing source
never undoes an entry already committed. I keep bounded failure reasons
by binding in memory and log at most one fixed warning per minute, without
identifiers, paths or source text.

## Project memory discovery

I advertise `memory.read.v1` for the read-only `memory_resolve` RPC. I take
an exact active session ID, check an optional absolute workspace `cwd` and
apply an optional single `repo` filter before looking up any edition. I use
[the tracked session scope](../../crates/strata-daemon/src/memory/scope.rs)
and [the vault reader](../../crates/strata-daemon/src/memory/vault.rs).
I enter no write admission or session queue, take no writer lock and create
no directory. A rejected or changed scope returns no rows.

I return the applied catalog's `generation` and `source_hash` (the
`daemon_status.config.hash` of the source bytes) and a `repos` array sorted
by name. Each row has `repo`, `state`, `revision`, `path`, `entries`, `bytes`,
`oldest_at`, `newest_at`, `max_entries`, `max_bytes` and `reason`.

- For `ready` I return the verified revision, its absolute bundle path,
  retained count, logical bytes and earliest and latest UTC completion times.
- For `empty` I return zero counts. For `unavailable` I return null counts
  and a fixed reason. In both cases the revision, path and times are null.
- I always include the two [retention limits](#project-memory-records-and-retention).
  Only an unavailable row has a non-null reason. I never return source text,
  private metadata or a raw diagnostic.

I limit discovery to ten seconds and reject an encoded reply over
16 MiB, including its envelope and ID, with `TooLarge` / `memory_read_limit`.
I echo the request ID unless even the refusal with that ID would exceed
the frame limit. In that case I use a null ID as for an oversized request.
I never truncate the set to fit.
