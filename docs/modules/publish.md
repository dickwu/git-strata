# `publish` 模块

**Crate**：`crates/strata-publish` · **设计来源**：design.md §4、§6.3、§6.5、§6.7、§6.9、§8、§9 不变量 3、4、6、7 · **矩阵**：目标模块为 `publish` 的 43 行（3a 1、3c 7、3d 34、3e 1），以及理由点名 publish 的 5 行 `—`（3c 2、3d 3）；3b `:26` 里的 Publish 是 LayerFS 的步骤名，不是本模块，不引用 · **邻居版本**：gitio.md @1cd5ac5，deps.md @dafdefc，session.md @a324f9c，confirm.md @229f4e3，overlay.md 与 store.md @08ffa53，types.md 与 config.md 同 `docs/module-docs`（08ffa53）

> 本文按 module-rulings.md 写：「T10 publish」，以及标了 T10 或 Everyone 的增补。后写的、标了 amended 的裁定覆盖先写的。发布链的判定不在本文重写：`deps::publish_chain` 是唯一一份（"The chain predicate lives in deps"）。锚的前移按 "The anchor follows origin along the chain — amended"。fetch、push 与链/锚点事务都在 repo 写锁里（"Every update of a ref main_tip reads runs under the repo lock"）。建造依赖集在占队列和拿锁之前，或在放开它们之后（"Lock order, extended"）。第一次可见的写之后的等锁不受 `ctx.env.timeout` 截断（"Waits after a call's first visible write are not bounded"）。`observe_main` 失败只是警告 `ObserveFailed`，发布照常成功。`ConfirmToken` 只引用 types.md §4，不重新定义，也不调用 confirm。不加错误码。`PushOutcome` 只引用 types.md，JSON 是 `kind` + `message`。

## 1. 职责与边界

publish 把一个 `ReleaseGroup` 变成真实 git 仓库里的一个 commit，写在发布链 `refs/strata/publish/<branch>` 上，按配置推送，然后把参与的会话接到新基线。

| 负责 | 对应 design / 裁定 |
| --- | --- |
| 按路径、hunk 级的三方合并；一次发布组里每个 repo 至多一个 commit | §6.5 第 3 步、§6.7 |
| 合并基线 B：只在 `publish_chain` 为 `Leads` 时取链顶，否则取 origin 的 tip | §6.7；"The chain predicate lives in deps" |
| 锚点 `refs/strata/anchor/<branch>` 与链在同一段 repo 写锁里一起改 | "The publish chain carries an anchor" |
| 真实目录上的只读检查；会改文件的命令在跑之前拒绝 | §6.5 第 4 步、config.md §2.3 |
| `commit_tree` 与比较并交换地前进发布链；按配置推送 | §6.5 第 5 步、§6.7 |
| 推送前核对 daemon 交来的 `ConfirmToken.action` | §6.9、不变量 7 |
| 冲突时停下整组，`assign` 点名解决者 | §6.5 第 3 步 |
| 发布后 `rebase_session`；依赖集必须变时经 `deps::propose` 等待 | §6.5 第 7 步、不变量 4 |
| `diff_between`：两边都碰的路径给出三方合并预览 | §6.3 |

明确不负责的事，以及交给谁：

| 事项 | 归谁 |
| --- | --- |
| 链领先、相等、落后、回退、分叉的判定 | deps（`publish_chain`）。本文只调用 |
| 锚点 ref 的比较并交换、`--index-output`、clean 过滤器、`attach_staging` | gitio。本文不另写一份 index 配方 |
| 签发、核销凭据；TTY | confirm 签发与核销，cli 做 `require_tty`。本文只核对 `action` |
| 工作区目录的原子交换 | session（`move_workspace`） |
| overlay 的计算、`.lww` 规则文件的语法、rebase 投影 | overlay |
| 发布记录的表 | store。本文采用它暂定的 `Running` / `Done` / `Unknown`，不改词汇（增补 4） |
| 占队列、有界等待、重启后报出 `Unknown` | daemon。本文给出它必须守的顺序 |
| 接受 origin 或把链原样推回去的显式命令 | cli（T14）。本文不自动做（D2）。接受 origin 重放的范围是锚点前移之后的 `a..c` 接到 o 上，不是 `o..c` |

## 2. 依赖

直接依赖的 workspace crate：

| crate | 用到的 | 理由 |
| --- | --- | --- |
| `strata-types` | `ReleaseGroup`、`Batch`、`PublishTarget`、`PushOutcome`、`ConfirmToken`、`Action`、`Code`、`StrataError`、`RepoConfig`、`RepoPath`、`CommitOid`、`TreeOid`、`BaseGen`、`SessionId`、`RepoName`、`RepoId` | types.md 是跨模块名字的唯一来源。`PushOutcome` 与 `ConfirmToken` 在 types.md 定义，本文不重新定义（"Everyone (from the T1 re-review)"） |
| `strata-deps` | `publish_chain`、`PublishChain`、`ChainState`、`main_tip`、`propose`、`ProposeArgs`、`key_of`、`is_input`、`open_proposals`、`observe_main`、`ensure`、`Ctx` | 链的判定只有一份。落地与等待按 deps.md @dafdefc §5.12 |
| `strata-gitio` | `fetch`、`read_ref`、`is_ancestor`、`merge_base`、`remote_ref`、`tree_of`、`export_tree`、`attach_staging`、`stage`、`commit_tree`、`merge3`、`is_binary`，以及还没有的一次 ref 事务（§2 第 3 条）、`blob_bytes`（第 5 条）、记录 `Pushed` 时同时写远端跟踪 ref 和锚点的那一次调用（第 6 条）。不用两次 `update_ref` 写链和锚点 | gitio.md @1cd5ac5 的调用表；`blob_bytes` 在 @f16bb0d 仍没有。git 子进程只经这些函数 |
| `strata-overlay` | `compute`、`rebase`、`RebaseOptions::for_move`、`lww_matches`、`LwwRules::parse`、`Overlay`、`MERGE_MAX_BYTES`。`LwwRules::load` 只在 rebase 经 `for_move` 用，发布时的规则不从导出目录读 | 发布后投影。批次内容来自已记录的 checkpoint，不来自现场目录 |
| `strata-session` | `move_workspace`、`ensure_base_for`、`status` 读到的 `WorkspaceState` | 交换由 session 做。`ensure_base_for` 在锁外 |
| `strata-store` | `record_publish`、`set_publish_phase`、`publish_record`、`open_publishes`、`record_ref_change`、`checkpoint`、`get_blob` | 发布行与 ref 审计。本文不写 SQL |
| `strata-apfs` | `mkdir_rooted`、`open_rooted`、`rename_rooted`、`remove_rooted`、`symlink_rooted`、`get` 侧经 store 的 `get_blob_rooted` | 写 staging 不跟随符号链接（增补 8）。本文不自己调 `*at` |

不依赖 confirm、search、cli、daemon 的 crate。daemon 把锁与队列交给本文，本文不实现它们。

**谁调用本模块**

- **daemon**（daemon.md 还没写）：`publish`、`push`、`assign`。它在调用前做这些事，本文把它们当契约：
  1. 需要确认时，cli 已做 `require_tty`；daemon 已让 confirm 签发并核销 `Action::PushDeploy { repo, branch }`，再把凭据按值交来。本文不再调用 confirm。
  2. 先按 `SessionId` 升序占住本组要移动的会话的队列位置，再拿 repo 写锁。持着 repo 写锁时从不等队列（"Lock order: session queue before repo lock"）。
  3. 同一会话的 `rm` 或 checkpoint 若在本次发布进行中到达，排在 repo 写锁后面，发布完成之后再跑，不取消本次发布，没有 `InFlight` 这个码（增补 1 的 T10/T13 条）。
  4. 重启时读 `open_publishes`，把 `Running` 改成 `Unknown` 并报出，从不重放（store.md §5.9；T13）。
  5. 任何让 `main_tip` 移动的 fetch 之后调 `observe_main`；观察失败再观察一次。那次锚点前移由 daemon 在同一段锁里做（deps.md §2 第 6 条）。本文只规定自己这次调用里的前移。
- **cli**（cli.md 还没写，T14）：`publish`、`push`、`assign`、`diff --between`。被回退或分叉的链由显式命令处理（接受 origin，或恢复）。接受 origin 把锚点前移之后的 `a..c` 重放到 o 上，不是 `o..c`，所以不会把 origin 已经有的提交再放一遍。恢复只在 `is_ancestor(o, c)` 时是快进；gitio 从不强推。本文不实现那两条命令。`pin_unpushed` 只在 `publish.branch` 等于 `default_branch` 时有意义，本文不钉新会话。

**对 deps 的契约**（deps.md @dafdefc §2 对 publish 的六条，加上 §5.12）：带目标的 `propose` 在 repo 写锁里调用。落地由本文判定（§5.8）。`observe_main` 在放开锁之后调用，失败只报 `ObserveFailed`。链与锚点的写、fetch、push 都在 repo 写锁里。`ensure` / `build` 在占队列之前，或在放开队列与锁之后。

**对 gitio 的用法**（gitio.md @1cd5ac5 §5.9，不另写 index 配方）：冲突在内存里判定，B 上的字节与 `.lww` 经 §2 第 5 条的单路径读取，不导出。通过之后才 `export_tree(B 的 tree, staging)` → `attach_staging(staging, gitdir, B)` → 写入合并后的文件 → `stage(staging, 批次路径)` → `commit_tree` → 一次 ref 事务 → 记录 `Pushed` 的那一次调用（§2 第 6 条）。index 只经 `attach_staging` 与 `stage`。不传第二套 `GIT_INDEX_FILE` 或 `--index-output`。链与锚点不拆成两次 `update_ref`。publish 不起 git。

**对 store**：采用 `PublishPhase { Running, Done, Unknown }`，不要求改词汇（增补 4）。`record_publish` 在第一次可见的写之前调用，它是本次操作自己的意图行，不算可见的写（增补 3）。Removed 的会话被 `record_publish` 拒绝（`NoSuchSession`）；本文在那之前就占住队列，所以 gc 拆批的窗口里插不进这次发布（"A Removed session takes no new pins"）。

**上游要求**（对方模块还没有、本文需要的）：

1. daemon 的会话队列：按 `SessionId` 升序一次占多把，持着 repo 写锁时不能再等。本文不定义这个类型。
2. daemon 在 `attach_staging` 或 `push` 返回 `Unknown` 且 `detail.reason` 为 `staging-changed` 或 `index-read-back-refused` 时，向人告警并点名 `<main>/.git/index`（增补 8 的拼写终稿是连字符）。本文把这个 reason 原样放进自己的 `Unknown.detail`。
3. gitio 提供一次 ref 事务，在一次调用里比较并交换地写下链和锚点（`update-ref --stdin` 或等价物）。gitio @1cd5ac5 还没有这个调用。publish 不起 git，也不用两次 `update_ref` 代替。本地提交时链的前进和锚点的写走这一次调用。崩溃留下的链与锚点不一致，不靠把过期的锚点读成 `Leads` 来补上；status 报出这个不一致。记录 `Pushed` 的锚点不走这之后的另一次调用（第 6 条）。
4. `assign` 写在这次发布的 `publishes` 行上（`outcome.assigned`）。store 若不能在 `Done` 之后改这一列，由 store 加这一笔写。不另建文件。
5. gitio 提供 `blob_bytes(tree, path) -> Result<Option<TreeBlob>>`，`TreeBlob { bytes, mode }`。从一个 tree 读一个路径，不建目录。路径不在 tree 里为 `None`，不是目录。`mode` 是 git 的 `100644`、`100755` 或 `120000`；符号链接是 `120000`，字节是目标，不是一个内容碰巧是目标的普通文件。路径在 tree 里是目录时不返回文件字节，也不在磁盘上建目录。gitio @f16bb0d 没有这个调用。publish 用它读 B 上的文件字节、可执行位和符号链接，以及 `.strata/lww`（含 `%include`，最多 16 个文件，然后 `LwwRules::parse`）。不用 `export_tree` 来判定冲突或取 mode，也不用 `LwwRules::load` 去读一份导出。
6. 记录 `Pushed` 的那一次 gitio 调用，同时比较并交换远端跟踪 ref（`refs/strata/remotes/origin/<branch>`）和锚点，都设成推上去的 commit。publish 不起 git。这次调用提交之前，推送没有完成，不返回 `Pushed`。远端已经收下、这次调用还没提交就崩溃：结果是 `Unknown`；之后的 fetch 若显示锚点不在 origin 上，是 `Rewound`，不是 `Leads`。§5.4 的前移不修补这个窗口，不把 a 设成 o。

## 3. 公开接口（Rust）

```rust
// crates/strata-publish/src/lib.rs —— 签名清单（不是实现）
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use strata_deps::{self as deps, ChainState, PublishChain};
use strata_gitio::{self as gitio, Git};
use strata_store::{PublishPhase, Store};
use strata_types::{
    Action, BaseGen, CommitOid, ConfirmToken, PushOutcome, ReleaseGroup, RepoConfig, RepoName,
    RepoPath, SessionId, StrataError, TreeOid,
};

pub type Result<T> = std::result::Result<T, StrataError>;

/// 一次发布调用的上下文。各字段由 daemon 持有，按引用传入。
pub struct Ctx<'a> {
    pub store: &'a Store,
    pub git: &'a Git,
    pub cfg: &'a RepoConfig,
    pub repo: &'a RepoName,
    /// 该 repo 的 deps 上下文。`rebase_session` 用它调 `key_of`、`propose`、`observe_main`。
    pub deps: &'a deps::Ctx<'a>,
    /// 占队列与 repo 写锁。见 §5.1。
    pub locks: &'a dyn PublishLocks,
}

/// daemon 提供的两把资源。顺序由 §5.1 规定，trait 本身不强制。
/// 闭包把结果放进它捕获的槽里。外层只区分「还没进入闭包就 `Busy`」和「闭包跑过」。
/// 返回值不经 trait 传出，与 deps 的 `RepoWriteLock` 相同。
pub trait PublishLocks: Sync {
    /// 按升序占住这些会话的队列位置，跑完 `f` 再放开。
    /// 外层 Err 只有占锁前的 `Busy`（有界等待，缺省 30 s）。`f` 没跑。
    fn with_sessions(&self, sessions: &[SessionId], f: &mut dyn FnMut() -> Result<()>) -> Result<Result<()>>;
    /// 拿到 repo 写锁后跑 `f`。占锁前等不到 → 外层 `Busy`。已有可见的写之后，实现不得用 `ctx` 的超时截断这次等待
    /// （"Waits after a call's first visible write are not bounded"）。
    fn with_repo(&self, repo: &RepoName, f: &mut dyn FnMut() -> Result<()>) -> Result<Result<()>>;
}

/// `refs/strata/publish/<branch>`。`branch` 来自 `RepoConfig.publish.branch`，不来自 `default_branch`。
pub fn chain_ref(branch: &str) -> String;

/// `refs/strata/anchor/<branch>`。
pub fn anchor_ref(branch: &str) -> String;

/// 计划里的 `merge_base`。薄包装，判定只在 deps [我的决定 D1]：
/// `publish_chain` 为 `Leads` 时返回链顶，其余返回 origin 的 tip。
/// `None`（还没 fetch）→ `NoSuchBranch`。不写 ref。
pub fn merge_base(git: &Git, cfg: &RepoConfig) -> Result<CommitOid>;

/// 只放本组选中的路径。冲突在内存里判定，不建目录，不写 commit。
pub fn stage(ctx: &Ctx, group: &ReleaseGroup, base: &CommitOid) -> Result<Staged>;

/// `validate_commands` 在建 staging、`attach_staging`、`gitio::stage` 之前就跑。会改文件 → `CheckMutates`，一条都不跑，不建目录。
pub fn check(cfg: &RepoConfig, staged: &Path) -> Result<ChecksRan>;

/// `commit_tree` 之后用 gitio 的一次 ref 事务前进链和锚点。`commit_tree` 已把对象写进主对象库之后，对外不返回 `HeadMoved`：比较并交换失败是 `Unknown`，`HeadMoved` 只在 `detail` 里。不重新合并、不重试。
pub fn commit(git: &Git, staged: &Staged, parent: &CommitOid, expected_chain: Option<&CommitOid>, message: &str) -> Result<CommitOid>;

/// 核对凭据的 `action`，再调 §2 第 6 条记录 `Pushed` 的那一次调用。不调用 confirm。
/// 不需要确认时 `confirm` 为 `None`。需要而没有、或 action 不符 → `NotConfirmed`，那次调用不启动。
pub fn push(git: &Git, cfg: &RepoConfig, staging: &Path, confirm: Option<ConfirmToken>) -> Result<PushOutcome>;
/// [实现时补的决定]（review-4 F1）同 `push`，`url` 给了就经 gitio `push_published_to` 推到恰好这个地址，
/// 不再读 origin 的 config。daemon 传它记进推送现场的 `push_url`。`push` 即 `push_to(.., None)`。
/// [实现时补的决定]（review-5 N1）gitio 现在把推送地址钉住、不让 git 再按 `insteadOf` 改写；赢不了钉住的
/// config 在发送前以 `InvalidInput`（`url-rewritten` / `url-is-remote-name`）拒绝，什么都没发。`push_to` 原样
/// 返回这个错误；发布流程第 7 步的推送照它对任何推送错误的一贯处理，记为 `Unknown`（不重推）。
/// [实现时补的决定]（review-6，daemon D25）检查之后才加的改写规则、老式 `remotes/` / `branches/` 文件同样拒绝：
/// 推送进程自己核对它要去的地址（gitio 的守卫 `pre-push`），不等就什么都不发，也是 `InvalidInput`（`url-rewritten`）。
pub fn push_to(git: &Git, cfg: &RepoConfig, repo: &RepoName, staging: &Path, confirm: Option<ConfirmToken>, url: Option<&str>) -> Result<PushOutcome>;

/// 把解决者记在这次发布的 `publishes` 行上（`outcome.assigned`）。不写文件，不合并、不推送。
pub fn assign(store: &Store, id: u64, path: &RepoPath, session: SessionId) -> Result<()>;

/// 发布后把一个会话接到新基线。依赖集必须变时登记提议并等待，会话留在旧基线上。
pub fn rebase_session(ctx: &Ctx, session: SessionId, repo: &RepoName, new_base: BaseGen, head: CommitOid) -> Result<RebaseReport>;

/// 只读。两边钉的基线不同时，先把旧的一方按 overlay 的 rebase 投影到新基线（design §6.3）。
pub fn diff_between(ctx: &Ctx, a: SessionId, b: SessionId, repo: &RepoName) -> Result<BetweenDiff>;

/// 一次发布组的入口。`confirm` 只在这次调用自己会推送时才用。
pub fn publish(ctx: &Ctx, group: &ReleaseGroup, confirm: Option<ConfirmToken>) -> Result<Published>;
```

模块内部的类型（types.md §2.1：定义在所有者的 §3，别人按名字用）：

```rust
/// staging 工作树、合成后的 tree、这次真正写入的路径。
pub struct Staged {
    /// `<布局根>/<repo>`，已由 `attach_staging` 接上。
    pub worktree: PathBuf,
    /// `attach_staging` 的私有 git 目录，不在主 checkout 里。
    pub gitdir: PathBuf,
    pub tree: TreeOid,
    /// 进了 index 的路径，按 `RepoPath` 升序。
    pub paths: Vec<RepoPath>,
    /// deps-drift §2.5：检查用的不是布局会话所钉的集合时的警告
    /// （`DepsSubstituted` / `DepsReinstalled`）。standalone `stage` 恒为 `None`。
    pub deps_warning: Option<PublishWarning>,
}

/// 跑完的检查条数。没配置时为 0（D3）。
pub struct ChecksRan {
    pub ran: u32,
}

/// 一次发布的结果。commit 已在链上就是成功，后面的 rebase 失败不把它改成失败（§6）。
pub struct Published {
    pub id: u64,
    pub commit: CommitOid,
    pub checks_ran: u32,
    /// 这次没推时为 `None`。
    pub push: Option<PushOutcome>,
    pub rebases: Vec<(SessionId, RebaseReport)>,
    pub warnings: Vec<PublishWarning>,
}

/// 不是 `Code`。发布已经成功。
pub struct PublishWarning {
    /// `ObserveFailed`，或 deps-drift 的三种（§6）。
    pub kind: WarningKind,
    pub detail: serde_json::Value,
}

pub enum WarningKind {
    ObserveFailed,
    /// 检查用了已 sealed 的、对应 staged 安装输入的集合（deps-drift §2.2）。
    DepsSubstituted,
    /// 这次发布为 staged 安装输入冷装了集合，检查用它（deps-drift §2.4）。
    DepsReinstalled,
    /// 冷装后输入快照删不完（`detail.path`）；daemon 启动时再清。
    DepsInputsLeft,
}

pub enum RebaseReport {
    /// 工作区已换到新基线。`dropped` 是离开 overlay 的路径。
    Moved { dropped: Vec<RepoPath> },
    /// 新基线要另一个依赖集。会话仍钉旧基线。`proposal` 是登记或提升后的那一条。
    Waiting { proposal: deps::Proposal },
    /// `move_workspace` 在交换前发现依赖目录上有打开的文件。会话不动。发布已经成功。
    OpenFiles { detail: serde_json::Value },
}

pub struct BetweenDiff {
    pub only_a: Vec<RepoPath>,
    pub only_b: Vec<RepoPath>,
    /// 两边都有的路径。预览合不上时 `preview` 为 `Err(Conflict)`，不是整次调用失败。
    pub both: Vec<(RepoPath, Result<Merge3Preview>)>,
}

pub struct Merge3Preview {
    pub merged: bool,
    /// 冲突时逐 hunk 的文本，受 §4 的上限约束。
    pub hunks: Vec<HunkPreview>,
}

pub struct HunkPreview {
    pub start: u32,
    pub ours: String,
    pub theirs: String,
    pub truncated: bool,
}
```

每个函数可能返回的码（透传的不改写）：

| 函数 | 自己返回的码 | 透传 |
| --- | --- | --- |
| `merge_base` | `NoSuchBranch`（还没 fetch） | `publish_chain` 里 gitio 的码 |
| `stage` | `Conflict`、`NoCommit`、`NoMatch`、`NoMergeBase`、`Binary`（只出现在 `diff_between` 的条目上）、`TooLarge`（预览条目）、`InvalidInput`（类型转换缺一半、非 UTF-8 链接目标） | `NoSuchCheckpoint`、`NoSuchSession`、`Corrupt` |
| `check` | `CheckMutates`、`CheckFailed` | `validate_commands` 的码 |
| `commit` | `InvalidInput`（`git-identity`，对象还没写）。对象已写入之后只有 `Unknown`，`HeadMoved` 只在 `detail` | `NoSuchCommit`、`Unknown` |
| `push` | `NotConfirmed`、`PushRefused`、`NoCommit`（链不领先，这次没有可推的） | `Unknown`（超时）、gitio 在子进程起来之前的码 |
| `assign` | `NoSuchPath`（没有这次发布的行，或路径不在那次 `Conflict.detail` 里）、`IsDirectory` | — |
| `rebase_session` | 不把 `OpenFiles` 变成整次发布的失败 | `propose`、`move_workspace`、`ensure_base_for` 的码 |
| `publish` | 上表在第一次可见的写之前的那些 | 写了之后只有 `Unknown` |

`Code` 仍是 39 个。`chain_rewound`、`chain_diverged`、`main_moved`、`publish_open`、`publish_unknown`、`link_target`、`git-identity` 都放在已有码的 `detail.reason` 里，不新增变体。

```rust
/// 测试接缝。只在 `test-seams` 下编译，不进发布的二进制（增补 4）。
/// 要在两步之间做事的测试用停住，不用 errno 故障点。
#[cfg(feature = "test-seams")]
pub enum PublishFault {
    /// `commit_tree` 之前停住。
    PauseBeforeCommit,
    /// `commit_tree` 成功、链与锚点的 ref 事务之前停住。此时对象已在主对象库，算可见的写。此后对外只有 `Unknown`。
    PauseAfterCommit,
    /// 记录 `Pushed` 的调用里，子进程起来之后、那次调用提交之前停住，用来造超时。
    PauseDuringPush,
    /// 记录 `Pushed` 的那一次调用提交之前停住，用来造「远端已收下、锚点还没一起写上」。结果不是 `Pushed`，也不是 `Leads`。
    PauseBeforePushRecorded,
    /// 每个会话的发布后 rebase 之前停住：队列和 repo 锁都已放下，行仍是 `Running`（`publishing` 间隙）。review M5 的测试用。[实现时补的决定]
    PauseBeforeRebase,
    /// 检查兄弟仓库重新核对之后、布局建立和克隆它们之前停住（D21）。
    PauseAfterSiblingPlace,
    /// R1 关闭之后、冷安装之前停住（deps-drift §2.4），不持有任何发布锁。
    PauseBeforeColdInstall,
    /// 冷安装之后、第二轮之前停住（deps-drift §2.4），不持有任何发布锁。
    PauseAfterColdInstall,
}
```

## 4. 数据与不变量

### 4.1 目录

一次发布的布局根是 `<paths.root>/sessions/<sid>/.strata-publish-<repo>-<release-id>/`。`sid` 是本组里这个 repo 的批次中最小的 `SessionId`，这样多会话组也有一个确定的位置 [我的决定 D4]。它是真实目录。路径上任何一截是符号链接，或者这个名字本身是符号链接，都在写之前拒绝（`NotDirectory`），不跟随。

布局根里面：

| 路径 | 是什么 |
| --- | --- |
| `<repo>/` | 被发布的仓库。只在内存合并与凭据闸门都过了之后，`export_tree` 创建，`attach_staging` 接上。检查的 cwd 是这里 |
| `<sibling>/` | 配置里其余每个 repo 一份，是该会话所钉基线的 `clonefile`，不是活的工作区。这样 `../<sibling>` 与工作区里的相对路径相同，检查不会写进活的工作区 |
| `.git-<repo>/` | `attach_staging` 的私有 git 目录。不在主 checkout 里。gitfile 的 commondir 是主 checkout |
| `+tmp/` | 检查的 `TMPDIR`/`TMP`/`TEMP`（§5.5），第一条检查前建，0700。没有检查就不建 |

具名返回不留下这个目录，也不留下能进主 ref 库的 gitfile。冲突在建目录之前就返回，hunk 在 `Conflict.detail` 里，没有目录可留。目录一旦建了，具名返回之前必须 `apfs::remove_tree_rooted` 完成；删不完则这次返回 `Unknown`，发布行保持 `Unknown`，status 报出。成功并完成 rebase 之后同样删掉它。删的时候不跟随符号链接。

`includeIf` 的限制照 gitio 再写一遍（增补 6 的 T10 条）：主 checkout 的 `gitdir:` 与 `onbranch:` 条件包含不作用于 staging 的 `stage` 与 `push`；`hasconfig:remote.*.url:` 在 staging 里生效。本文不另做补救。

### 4.2 Store

`record_publish` 写下 `publishes` 行（`phase = Running`）和 `publish_items`。路径原样照抄，不展开改名；展开是本文在调用之前做的（§5.3）。`set_publish_phase` 只走 `Running → Done`、`Running → Unknown`、`Unknown → Done`。

`outcome` 的形状由本文规定：

```json
{
  "repo": "tool",
  "commit": "<40 hex>",
  "checks_ran": 0,
  "push": { "kind": "Pushed" },
  "warnings": [{ "kind": "ObserveFailed", "detail": {} }],
  "rebase": [{ "session": "s-k3q7xm2a", "kind": "Moved" }],
  "stopped": "Conflict",
  "assigned": [{ "path": "src/a.ts", "session": "s-k3q7xm2a" }]
}
```

`push` 没有推时为 `null`。推了就嵌 types.md 的 `PushOutcome`（`kind` + `message`）。`stopped` 只在没有发布成功、行却收成 `Done` 时出现，值是那个码的名字（D16）；对账收的行另有 `Dropped` 和 `Interrupted`（§6）。`reconciled` 只在对账收的行上。`assigned` 由 `assign` 写上，不写在工作树里。`record_ref_change` 的 `confirmed` 只存 `Action`，不存 `ConfirmToken`。

### 4.3 不变量

| # | 不变量 | 落实 |
| --- | --- | --- |
| P1 | 一次 `ReleaseGroup` 里每个 repo 至多一个 commit。同一 repo 的批次按 `batches` 的顺序做三方合并 | design §6.5、§4 |
| P2 | 只提交选中的路径。未选的路径不进 staging 的 index，也不进 commit | 不变量 3 |
| P3 | 合并按路径，不按 inode。特殊 mode 位不进 git。可执行位可以 | T7、T10 |
| P4 | 链与锚点的写、fetch、push 都在 repo 写锁里。持锁时不 `build`、不 `ensure` | 锁顺序裁定 |
| P5 | 推送需要确认时（`deploy_on_push` 或 `publish.confirm`），没有匹配的 `Action::PushDeploy` 就不推。没有 flag、环境变量或配置能绕过。[实现时补的决定]（2026-10-26，peilin："将api 也改为不用确认"）：需要确认只看 `publish.confirm`；`deploy_on_push` 只是信息，不再单独构成门（config.md V5 撤销）。调松 `confirm` 仍要人跑 `config relax` | 不变量 7 |
| P6 | 推送超时留下链，记 `Unknown`，重启只报出，不重放 | 不变量 6 |
| P7 | 新基线要换依赖集时登记提议；有效 `sync.deps = apply` 时经 Auto 门走 C3，`confirm` 保留人类 `deps approve`。C2 可先移源码、保留旧依赖并报告待处理状态（main-sync） | 不变量 4、8；design §6.4 |
| P8 | 具名拒绝不得留下指向主 checkout 的 gitfile。`validate_commands`、凭据核对、内存里的冲突判定都在 `attach_staging` 与 `gitio::stage` 之前。冲突不建目录，hunk 在 `Conflict.detail`。目录一旦建了，具名返回之前 `remove_tree_rooted` 必须完成，gitfile 不再是进主 ref 库的路径。删不完则返回 `Unknown`，发布行保持 `Unknown`，status 报出。`commit_tree` 把对象写进主对象库之后，对外只有 `Unknown`，`HeadMoved` 只在 `detail` 里 | 增补 3；本轮修订 |
| P9 | `.lww`：组内后应用的批次胜；同一会话里较大的 `CheckpointId` 胜。不按 mtime | T10 |

发布时用的 `.lww` 规则从 B 的 tree 读，经 `gitio::blob_bytes`（§2 第 5 条）取 `.strata/lww` 和它的 `%include`，再 `LwwRules::parse`。不导出，不用 `LwwRules::load`。rebase 仍用新基线目录里的规则（`RebaseOptions::for_move`）。两边只在这次发布改了 `.strata/lww` 时不同，那是该有的差别（增补 5 的 T10 条）。

单个 hunk 的 ours / theirs 文本上限是 4096 字节，按 UTF-8 字符边界截断 [我的决定 D5]。超限的 hunk 带 `truncated: true`。同一冲突里没超限的 hunk 保持原文。空目录不进 tree。

## 5. 流程与算法

### 5.1 锁

全序：建造锁 → 会话队列（`SessionId` 升序）→ repo 写锁（"Lock order, extended"）。

本文的两次临界区都短，除了检查与推送。检查与推送留在第二段锁里，因为合并与比较并交换必须是同一段锁里的一次合并（3d `lane_merge` 与 `concurrent_commits`：取锁前落地的别人的发布并进这一次合并；链顶在读过之后又被推进则不重新合并、不重试，对外是 `Unknown`，`HeadMoved` 只在 `detail` 里）。放开锁再合并会让并发的不相交发布停在那一次失败上，与那两行矛盾。检查不是 `build`。`ensure` / `build` 从不在持锁时调用。

占锁前的等待到时是 `Busy`，什么都没写。`commit_tree` 之后的等锁一直等到拿到。

deps-drift 的冷装（§5.2 第 4 步）在第一轮放开 repo 写锁与会话队列之后、第二轮占队列之前做，只持建造锁（deps.md §5.3）。冷装期间同 repo 的别的发布可以拿到队列与锁并完成；为同一集合的第二个发布在建造锁上等，之后拿到已 sealed 的集合。

### 5.2 `publish(ctx, group, confirm)`

按 repo 分组。一个调用只处理 `ctx.repo` 那一组批次；别的 repo 由 daemon 各调一次。批次为空，或没有这个 repo 的批次 → `InvalidInput`。

1. **锁外，任何 ref 写之前。** 读已有的 `publish_chain`。`None` → 第 2 步先 fetch。`Rewound` → `InvalidInput`（`chain_rewound`），不前移锚点，这一步还没写行。`Diverged` 不在锁外拒绝：前移要在锁里的事务里做完，再拒绝。不自动重放（D2）。然后 `ensure` 会话正钉着的依赖集（锁外）。新 tree 的集合还不知道，放到第 8 步、放开队列与锁之后。然后备好检查要的兄弟（D21）：本 repo 有 `checks` 且 `check_siblings` 非空时，读布局会话 L（最小 `SessionId`）的 manifest；在 L 里的兄弟用 L 所钉的基线，不在 L 里的兄弟由 `siblings::prepare` 取它此刻的 main tip：在那个兄弟自己的 repo 写锁里 `fetch` + 按 §5.4 前移它的锚点 + `main_tip`（一次只拿一把锁，不嵌套在别的 repo 锁里）；放锁后 `ensure_base`（可能冷装依赖）与 `observe_main`（失败 → 警告 `ObserveFailed`，发布不失败）。锚点事务出错 → `Unknown`（`anchor_transaction`，`detail.cause` 是原错误）；`Busy` / `Unknown` 原样返回并加上 `detail.sibling`；具名的取不到（没有 origin 分支、带类型的 fetch 失败、`ensure_base` 的具名拒绝）记为缺失，有缺失 → `InvalidInput`（`siblings_missing`），此时还没写行、没占队列、没碰本 repo 的锁、没建目录。
2. **占队列，再记行，再拿 repo 写锁。** 队列是本组这个 repo 的会话，按 `SessionId` 升序。占住之后 `rm` 进不了这个会话，然后才 `record_publish`（"A Removed session takes no new pins"）。会话已 Removed → `NoSuchSession`；checkpoint 不存在 → `NoSuchCheckpoint`。这一行是意图行。锁里：`git.fetch("origin", publish.branch)`；按 §5.4 前移锚点；再读 `publish_chain`。`Rewound` → `InvalidInput`（`chain_rewound`），这次没有锚点写，按 D16 把行收成 `Done`。`Diverged` → 同样的码（`chain_diverged`），但若第 5.4 节的前移已经完成，那是做完的副作用，这次拒绝不是「什么都没写」。两种都不 `commit_tree`，记录 `Pushed` 的那一次调用不启动，链 ref 的字节不变。`merge_base` 得到 B，用的是锁里这一次读到的链，不是锁外的计划（D17）。
3. **闸门，在任何 staging 写之前。** `validate_commands`。会改文件 → `CheckMutates`，不建目录，检查进程不启动。这次要推（`publish.push`）且 `cfg.needs_human_confirm()` 时，凭据必须在场，且 `action` 等于 `PushDeploy { repo: ctx.repo.clone(), branch: cfg.publish.branch.clone(), url }`，`url` 是此刻 `git remote get-url --push origin` 的值；只有 `url` 不同 → `NotConfirmed`（`reason = "remote_changed"`，`detail.confirmed`/`detail.now` 是去掉令牌的两个 URL，D20）。否则 `NotConfirmed`，不建目录，不 `attach_staging`，不 `gitio::stage`，不 `commit_tree`，记录 `Pushed` 的那一次调用不启动。凭据按值移走。不核对 nonce、不过期：那是 daemon 核销时 confirm 做的。`publish.push` 为假时这次不看凭据。然后在内存里做 §5.3。B 上每个路径的字节和 `mode`，以及 `.lww`，都经 `blob_bytes` 读取，不调用 `export_tree`。可执行位和 `120000` 来自这个 `mode`。会话所钉基线的字节来自已有的基线目录，checkpoint 的字节来自 blob 存储。冲突 → `Conflict`，hunk 在 `detail` 里，不建目录。合成结果与 B 相同 → `NoCommit`，不建目录。这些具名拒绝按 D16 收成 `Done`。没有 gitfile。
4. **staging。** 闸门过了才建目录。导出在锁里做，对象是锁里刚读到的 B：`export_tree(tree_of(B), <布局根>/<repo>)`。B 的 tree 很大时这段锁会拉长；这是为了后面的一次合并，不在锁外导出再碰运气 [我的决定 D12]。然后 `attach_staging`。兄弟目录用 `clonefile` 放进布局根，源是各会话所钉的基线 generation，不是活的工作区。建目录之前先 `siblings::place`：再读一次 L 的 manifest（期间 `add` 进来的兄弟改用它的钉，只克隆一次）；L 所钉兄弟的基线目录不在 → `Corrupt`（store 损坏，不拿 main tip 顶替）；第 1 步备好的 generation 再查一次 `has_base_gen` 与目录在场，被 gc 收走 → `siblings_missing`（`base_collected`），不建目录。L 之外的兄弟克隆进 `<布局根>/<兄弟>/`；克隆失败 → 删布局根，删完 → `siblings_missing`（`clone_failed`，原因留在 `cause`），删不完 → `Unknown`（D21）[实现时补的决定]。本 repo 自己的依赖集（布局会话所钉的那份 sealed 集）用 `deps::clone_into` 克隆进 `<布局根>/<repo>/`，检查才找得到 `node_modules`/`vendor` 里的可执行文件；这是私有克隆，检查写不到 sealed 集；锁里不安装，所钉的集已 sealed，不在则 `Corrupt`；导出里已有（被 git 跟踪）的依赖目录保留跟踪内容、不覆盖；依赖目录不进 tree，`gitio::stage` 只暂存计划里的路径（review H3）[实现时补的决定]。写入内存里已经合并好的文件，再 `gitio::stage`。

   **集合选择（deps-drift §2.2，只在 `build` 的 `select` 为 `Publish` 时）。** 本 repo 有 `checks` 且克隆进了依赖目录时，`gitio::stage` 之后算 staged 工作树的安装输入 hash h（`deps::input_records` + `hash_records`）。h 等于所钉集合 P 的 `inputs_hash` → 照旧用 P。计划写到 P 的依赖目录之下（配置改过、P 用旧的 `deps_dirs` 建成）→ `Drift`（`deps_select_failed`，`sub = "tracked_overlap"`，`dirs`，`fix`）。否则按 h、平台、toolchain、配置键算集合 id：store 里有 → 删掉克隆进来的 P、克隆那个集合，警告 `DepsSubstituted`（第二轮里正是刚装的那个 → `DepsReinstalled`；第二轮命中别的集合 → `DepsSubstituted` 带 `after_install`）。没有 → 第一轮把安装输入快照到 `deps/<repo>/.inputs/<行 id>`（`deps::snapshot_inputs`，不在会话根），返回 `Drift`（`deps_install_needed`）；第二轮仍没有 → `Drift`（`deps_drift`，`detail.install` 是第一轮装的集合）。这一段的错误带 `detail.stage = "deps_select"`；`Unknown` 在布局删完之后改写成 `Drift`（`deps_select_failed`，原错误在 `cause`），不让行停在 `Unknown`；布局删不完则照旧 `Unknown`，快照已删，不冷装。单纯的输入不一致只警告、不拒绝发布（peilin 的决定 D1）；会停下的是上面列出的情形（`tracked_overlap` 与其他 `deps_select_failed`、冷装后仍不符的 `deps_drift`、冷装失败）。

   **两轮（deps-drift §2.1）。** `publish_bound` 至多两轮。第一轮 R1 返回 `deps_install_needed` 时：R1 按 D16 收成 `Done`，`outcome.stopped = "Drift"`，`outcome.deps` 是这份 detail（这一信号只出现在 R1 的 outcome 里，不对外返回）；然后锁外 `cold_install`：用布局会话所钉基线目录加上快照的输入 `deps::build`，删快照（删不完 → 警告 `DepsInputsLeft`）；再跑第二轮 R2（新的一行，`allow_install = false`）。所以一次成功的发布在历史里可能是两行（D11）。冷装失败 → 原码返回（D10-A），`detail.stage = "deps_install"`、`publish = R1`、`deps_drift`（诊断），没有 `Unknown` 行；同样的输入再发布时 deps 的失败记录给出 `Unknown`/`previous_attempt`，不再装。standalone `stage` 用 `Select::PinnedOnly`：永远用 P，不替换、不冷装。

   从 `attach_staging` 起，gitfile 的 commondir 是主 checkout；`gitio::stage` 会把对象写进主对象库。这两步都在凭据闸门之后。这一步之后若要具名返回，先按 §4.1 删完目录。
5. **检查。** §5.5。仍在同一段锁里，仍在 `commit_tree` 之前。非零退出要返回 `CheckFailed` 时，先 `remove_tree_rooted`。删完、gitfile 不再是进主 ref 库的路径，才返回 `CheckFailed`。删不完 → `Unknown`，发布行保持 `Unknown`，status 报出，不返回 `CheckFailed`。
6. **提交。** `commit_tree` 把对象写进主对象库，这是不可收回的可见写。此后任何失败对外都是 `Unknown`，现场留下，不删链、不删对象、不重放。链与锚点用 gitio 的一次 ref 事务写下（§2 第 3 条），`expected` 是锁里读到的链顶，没有链时为不存在。事务失败 → `Unknown`，`detail` 里保留 `HeadMoved` 的期望值与实际值（3d `:197`）。不返回 `HeadMoved` 作为对外的码。不重新合并、不重试。
7. **推送。** `publish.push` 为假 → 停在本地，`push` 为 `None`。要推：同一段锁里调用记录 `Pushed` 的那一次 gitio 调用（§2 第 6 条）。它提交时，远端跟踪 ref 和锚点一起变成推上去的 commit。提交之前推送没有完成，不返回 `Pushed`，§5.4 不把这个窗口前移成 `Leads`。`Refused` → 链留在本地，布局根删掉（结果是确定的，没有现场要留）；这发生在可见的写之后，所以对外是 `Unknown`，`detail.kind = "PushRefused"`，远端原话留在 `detail.message`。单独的 `push` 调用还没写过，仍返回 `PushRefused`。超时、连接中断，或远端已收下而这次调用还没提交 → `Unknown`，链留下，行记 `Unknown`，不重放。之后的 fetch 若显示锚点不在 origin 上，是 `Rewound`，不是 `Leads`。
8. **放开锁，再放开队列。** 然后 `observe_main`（它自己取锁）。失败 → 警告 `ObserveFailed`，发布仍成功。新基线的依赖集与会话当前的不同时，在这里、锁外 `ensure` 那个集合（"Lock order, extended"）。然后再按升序占队列、拿锁，对每个参与会话做 §5.8。rebase 失败不把已成功的发布改成失败。
9. **收尾。** 全部会话都 `Moved` 或明确 `Waiting` / `OpenFiles` 时，`set_publish_phase(Running, Done, outcome)`。有会话的 rebase 在可见的写之后失败 → 行记 `Unknown`，commit 仍在结果里。成功之后删掉布局根；删不完则行记 `Unknown`，status 报出这个目录。

`publish.push` 为假时，之后的 `push(repo)` 是另一次调用：链已在。凭据在记录 `Pushed` 的那一次调用之前核对，没有则 `NotConfirmed`，链不动。那次调用提交之前推送没有完成，锚点不另写。

### 5.3 合并

每个路径的三边：base 是该会话所钉基线上的版本，ours 是该会话选中的 checkpoint 里的版本，theirs 是当前结果，起点是 B 上的版本（design §6.5 第 3 步；gitio 的约定：ours 是会话，theirs 是上游）。多个批次碰同一路径时按 `batches` 的顺序依次合并。内容来自 checkpoint 的 blob 与基线目录，不读活的工作区，所以选中之后的修改不进这次 commit。

选中规则：

- 批次路径对不上该会话这个 checkpoint 的任何条目 → `NoMatch`。
- 点了 `Renamed` 的 `path` 或 `from` 的一半 → 两条都算选中（增补 1）。
- `Untracked` 与 `Added` 一样发布。
- 文件与符号链接的互换、或同一路径上的 mode 变化，是一条 `Modified`（或 `Added`），mode `120000` 表示符号链接。不是同一路径上的 `Deleted` + `Added`（增补 4）。
- 目录与文件的互换仍是一对：该路径的新条目，加上旧树下每条被删的子路径。一对必须在同一批次里。缺一半 → `Conflict`，`detail.reason = "type_pair"`。
- 符号链接目标不是 UTF-8 → `InvalidInput`，`detail.reason = "link_target"`，在 `commit_tree` 之前。

字节规则：

- 两边相对 base 都没改 → 保持。
- 只有一边改 → 取那边。权限（可执行位）与内容分开比：一边只改可执行位、另一边改内容，结果两者都要。B 一侧的可执行位和符号链接来自 `blob_bytes` 的 `mode`（`100755` 与 `120000`），在任何导出之前。git 只记录 `100644` / `100755`，`700` 这类完整 mode 不进 commit。符号链接不是普通文件。
- 两边都改、内容哈希相同 → 不冲突，二进制也一样。
- 两边都改、哈希不同：任一边是 `is_binary`，或任一边超过 `overlay::MERGE_MAX_BYTES`（64 MiB）→ 整文件 `Conflict`，不读超限文件的内容，不做逐字节 diff3。没超限的文本交给 `gitio::merge3`。干净 → 取合并结果。冲突 → 整组停下。
- 一边删除、另一边修改同一路径 → `Conflict`。
- 两边都删、其中一边把内容放到新路径（改名）→ 旧路径删除，新路径保留，无冲突。不追随 inode：目录改名之后，另一边对旧路径的修改是「删对改」，冲突，不跟着到新路径。
- 两边把同一文件改成不同的新名字 → 旧名消失，两个新名都留，内容各自保留。不是硬链接。
- 删除与新增的路径不相交 → 都留。
- 两边都新增、字节相同 → 留一份。字节不同 → `Conflict`。
- 空目录不写入 tree。

`.lww`（规则经 `blob_bytes` 从 B 读，不导出）：只有两边都改了的命中路径才决议。组内后应用的批次整文件胜出，不试 `merge3`，不算冲突。同一会话的多个批次，较大的 `CheckpointId` 胜，不管它在 `batches` 里的位置。不按 mtime。没被命中的路径照常三方合并。没有 unit，依赖目录不参与合并。B 上参与合并的文件字节和 `mode` 同样经 `blob_bytes`，不经 `export_tree`。路径不在 tree 里是 `None`，不是目录。

13 个路径级结果（3d 的 `merge_root_oracle`，inode 语义不保留）：

| 用例 | 路径级结果 |
| --- | --- |
| disjoint | 两边的路径都在，无冲突 |
| text-merge | hunk 不重叠，一个合并结果 |
| text-conflict | 同一 hunk → `Conflict`，整组停下 |
| modify-delete | `Conflict`，清单里有该路径 |
| move-directory | 旧路径的删除加上新路径的新增，无冲突，两个方向一样 |
| move-and-edit-inside | 不追随 inode。一边改名（旧路径删除 + 新路径新增），另一边改旧路径下的文件 → `Conflict`（删对改）。这是重新裁定，与 LayerFS 的「编辑跟着走」不同 |
| revive-deleted-parent | 按路径：父路径被删又被加回，是删除与新增，不相交的子路径留着 |
| directory-becomes-file | 必须成对。一对齐 → 旧树的子路径删除、该路径变成文件。缺一半 → `Conflict`。不按 inode 把目录「变成」文件 |
| add-add-same | 字节相同，留一份，无冲突 |
| add-add-different | `Conflict` |
| 排序边界名 `n1` / `n1.y` / `n1-z` / `n1x.txt` | 都进 tree，顺序是 git 的 tree 序（字节序），不是语言的字典序 |
| delete-directory-against-delete-inside | 两边都是删除，结果这些路径都不在 |
| both-move-elsewhere | 无冲突：旧路径两边都删，两个新路径都留。丢掉的只是硬链接组 |

合成后的 tree 与 B 的 tree 相同 → `NoCommit`，不产生空提交，不推。

### 5.4 锚点

o = `publish_chain.origin`，c = 链顶，a = 锚点。前移只在 repo 写锁里、经 §2 第 3 条的那一次 ref 事务做，对旧的 a 比较并交换。只改锚点时，同一次事务里链保持原值，不另写一次。

`publish_chain` 为 `Equal`、`Leads`、`Behind` 或 `Diverged` 时，取 `m = git.merge_base(o, c)`（gitio 的函数，不是本文的 `merge_base`）。`is_ancestor(a, m)` 且 `m != a` 时把 a 设成 m。`Equal` 与 `Leads` 的 m 是 o，`Behind` 的 m 是 c，`Diverged` 的 m 是分叉点。`Absent` 与 `Rewound` 不前移。`Behind` 时不把 a 设成 o：那会让 a 超过 c，之后只丢掉 c 之上的人的提交就会读成 `Rewound`。这个前移不用于「远端已收下、记录 `Pushed` 的调用还没提交」的窗口。那个窗口是 `Unknown`，或在锚点已经不在 origin 上时是 `Rewound`，不是 `Leads`，这里不把 a 设成 o。

本次发布自己的写：B 是 origin 的 tip 时，同一次事务里把链设成新 commit、把 a 设成 B。推送的锚点不在 `Pushed` 返回之后另写。记录 `Pushed` 的那一次调用同时比较并交换远端跟踪 ref 和锚点（§2 第 6 条）。那次调用提交之前，推送没有完成。远端已经收下、这次调用还没提交就崩溃：结果是 `Unknown`；之后的 fetch 若显示锚点不在 origin 上，是 `Rewound`，不是 `Leads`。上面的前移不修补这个窗口。不拆成两次 `update_ref`。D11 不能覆盖这条裁定，已撤回。

### 5.5 检查

我在候选树和依赖集合确定后、第一条检查开始前调用
[`seed_for_checks`](session.md#53-种子文件seed_plan-与-seed_files)。
我从主 checkout 取当前种子文件，避免在多个会话中任选一个会话的本地改动。
我只往检查目录写副本，不把种子加入索引、候选树或安装输入快照。
我在组合验证、执行前复查和无头重放的检查中也使用同一套规则。
组合检查改写种子副本时，我按 `group_input_changed` 拒绝。

我用同一条管道按到达顺序读取 stdout 和 stderr，在 `CheckFailed.detail`
中保留 `command`、`exit_code` 和末尾最多 8 KiB 的 `output_tail`。
我按实际命令的参数边界识别带引号或转义的选项，再对命令和输出中的凭据脱敏。
我在丢弃较早的输出前保留脱敏状态。即使标签已移出缓冲区，我也会继续遮盖
跨行的引号内容和续行值。若缓冲区从一行的中间开始，我会遮盖该行的剩余部分。
我在进程被信号终止或没有启动时返回空退出码，并分别附上 `signal` 或
`spawn_error`。启动失败时输出为空字符串。

`RepoConfig::validate_commands` 在建目录、`attach_staging`、`gitio::stage` 之前就跑。argv 里有 `--write`，或 `cs-fix` 没有 `--dry-run` → `CheckMutates`，检查进程不启动，不建目录。闸门过了之后，在 `<布局根>/<repo>` 里按序跑 `checks`，cwd 是该目录，不经 shell（config.md §2.4）。非零退出 → 先删掉布局根（§5.2 第 5 步），删完才返回 `CheckFailed`，`detail` 带命令、退出码、输出末尾 8 KiB。不提交。删不完则不是 `CheckFailed`。

**临时目录**（check-tmpdir，0.2.x）：第一条检查启动前建 `<布局根>/+tmp`（0700），每条检查的 `TMPDIR`（带结尾 `/`）、`TMP`、`TEMP` 都指向它。它随布局根一起删（`CheckFailed` 时、发布成功收尾时；会话 `rm` 时整个会话根进 trash）。不同发布、不同会话之间不共享：工具写在 `$TMPDIR` 里的缓存（例如没设 `tmpDir` 的 phpstan 结果缓存）不会再指向已删掉的会话或旧布局里的 `vendor/`。代价是这类缓存每次发布都是冷的；每次布局路径不同、依赖是克隆进布局的，跨发布复用本身就会引用已删的路径。`XDG_CACHE_HOME` 不改：用它的工具按内容做键，改成每次发布的目录只会让它们变冷。`+` 不是合法的 repo 名字字符，所以 `+tmp` 不会和兄弟 repo 撞名。建不了 → 按启动失败处理（`CheckFailed`，`spawn_error` 带 `+tmp` 路径，布局根先删）。布局根因 `Unknown` 留下时，`+tmp` 跟着留下，随布局根一起处理。无头重放（resolve.rs）同样调 `check`，那里的 `+tmp` 在 `daemon/push/<pid>-<stamp>/` 场景里，随场景删除。macOS 的 Unix socket 路径上限是 104 字节；默认根下 `TMPDIR` 约 80 字节，在 `$TMPDIR` 里建 socket 的检查只剩很短的文件名余量，`paths.root` 更深时会失败。这是把目录放在布局根里换来的（随布局清理、和会话同生命周期）。只有 `checks` 换临时目录；`install`、`dev exec` 和 agent 自己的 hook 沿用调用方的环境（检查本来就去掉全部 `GIT_*`）。

配置了 0 条 → 不失败，`checks_ran = 0`（D3）。结果与 `outcome` 里都写这个数。

检查目录里的依赖是 staged 安装输入对应的集合（§5.2 第 4 步的集合选择）：输入没变时是布局会话所钉的 P，变了时是替换或冷装来的集合，并带警告。没配检查时不选、不算 hash、不冷装。

兄弟布局是给 tool 的 `bun dev-link.mjs --sync-only` 与 admin 的 `./dev-link.sh` 用的（config.md §2.3 第 5 条）。front 的 `dev-link.sh` 不在 `checks` 里，本文也不跑它。这些 `../<兄弟>` 由 repo 的 `check_siblings` 列出（config.md §2.2），布局会话没有某个兄弟时由发布从它的 main tip 基线补上（§5.2 第 1、4 步，D21），补不上就 `siblings_missing`，检查不跑，不会因为兄弟缺失得到误导的 `CheckFailed`。staging 带 `.git`，`bun.lock` 在导出里是被跟踪的，所以 admin 的 self-heal 不会删它。

### 5.6 `push` 与确认

`needs_human_confirm` 为真时，凭据的 `action` 必须是 `PushDeploy { repo, branch }`，`branch` 等于 `cfg.publish.branch`，`url` 等于此刻 origin 的推送 URL（不同 → `remote_changed`，D20），推送目标就是这个 URL（不再经 `insteadOf` 改写）。不符 → `NotConfirmed`，记录 `Pushed` 的那一次调用不启动。人的 `pre-push` 钩子由 gitio 在那次调用里跑，cwd 是 staging 根，环境里有 `STRATA_PUBLISH=1`。钩子拒绝按 gitio 的 porcelain 归类，本文不另解析。那次调用提交之前不是 `Pushed`。

链不领先 origin（`publish_chain` 不是 `Leads`）→ `NoCommit`，不推。不要确认的仓库，daemon 的 `push` 先 fetch，`Diverged` 时先无头重放再推（D2a）。

我保留 RPC 的 `NoCommit` 和 `detail.state`，在 `Equal` 时补上 `detail.chain_top`。
我只在 CLI 的独立 `push` 命令里把这个组合映射成退出码 0 和 `data.status: "noop"`。
我不记录 `Pushed`，不启动推送或事后自动关闭，也不跳过已有的确认检查。
我用实际链顶检查主 checkout 分支上的额外提交，只给出 `CheckoutCommits` 提醒。

### 5.7 `assign`

把 `{ "path", "session" }` 写进这次发布行的 `outcome.assigned`。不写文件，不在会话根下留工作树。行不存在，或路径不在那次 `Conflict.detail` 里 → `NoSuchPath`。`path` 是目录 → `IsDirectory`。不合并、不推送、不占 repo 写锁。下一次 `publish` 若仍选这条路径，批次的会话必须是被点名的那一个，否则 `Conflict`，`detail.reason = "assigned"`。这只是点名，不代替人把文件改好。

### 5.8 `rebase_session`

只对本次 `ReleaseGroup` 里这个 repo 的参与会话。别的会话不动：先落地的会话保持它自己那次 commit 的内容；后合并落地的会话才在 rebase 之后同时含两边的文件。

deps.md §5.12 的顺序，不改：

1. 锁外 `(N_inputs, N) = key_of(ctx.deps, 新基线目录)`。目录还没有就先 `ensure_base_for`（锁外，缓存填充）。
2. repo 写锁里：主干没有离开这次的 head，s 有开着的草稿，且 overlay 里 `is_input` 为真的路径这次都发布了、发布之后也没再改 → `propose(Session { s }, 带目标 (tree, head))`。若已发布的 head 在新 tip 之前，按 deps.md §5.12 第 2 步处理迟到的草稿。只发布了一部分 → 不调，草稿留着。`D.from == N` → 也不调。
3. `N == s.base.deps` → 占队列（若还没占）、拿锁、`move_workspace`。交换前 session 自己复查打开的文件。
4. 否则会话留在旧基线上，锁里 `propose(Main, 带目标)`。返回 `Waiting`。这次的 head 不是主干的 tip 时不登记（deps.md §5.12 第 4 步）：`Waiting` 里是会话在等的那条 Pending，一条都没有时返回 `Deferred`（`state`，`detail.main_moved`）。commit 推到 origin 之后，内容与 mode 恰在其中的路径不再让 `rm` 得 `Dirty`（session.md §5.6 第 4.2 步，D57）。
5. `main_tip` 等于新的 head 时，放开锁之后 `observe_main`。失败只报 `ObserveFailed`。

`move_workspace` 的 `head` 是这次的 commit。已发布且与会话当前内容一致的路径离开 overlay（`rebase` 的 `dropped`）。选中之后才有的修改留着，进入下一次 checkpoint。新基线上别人发布的、本会话没有的路径，出现在换过的工作区里。

`OpenFiles` 按会话放进 `RebaseReport`，不失败这次发布。人关掉进程之后再移，不重放 commit。

### 5.9 `diff_between`

只读，不占 repo 写锁。两边 `overlay::compute`。只在一边有的路径进 `only_a` / `only_b`。两边都有的用与 §5.3 相同的三边做预览。钉的基线不同时，先把旧的一方用 `overlay::rebase`（`RebaseOptions::for_move`）投影到新基线，再比。超过 64 MiB 的文件该条目返回 `TooLarge`，不读内容。二进制该条目返回 `Binary`，不给 hunk。整次调用不因此失败。

预览的是两边工作区的当前内容，checkpoint 过的与没 checkpoint 的修改一样。没投影的一方从工作区按路径读字节（不跟随符号链接），读出的 BLAKE3 必须等于扫描时的值，不等或文件已不在 → 该次调用返回 `Busy`（`detail.reason = "workspace_changed"`），重试即可；超过 64 MiB 的不读，照上面返回 `TooLarge`。要投影的一方，先用 `put_blob_rooted` 把 overlay 里的 blob 存进 store（overlay §5.8 的前提），这是缓存填充，不算对外写入（overlay.md Addendum 6 refinement 4），存出来的 id 与扫描不符同样是 `Busy`（`workspace_changed`）；store 只读时这一步透传 `ReadOnly`。从不因为修改还没 checkpoint 而返回 `Corrupt`。[实现时补的决定]

### 5.10 复杂度

| 操作 | 复杂度 | 目标 |
| --- | --- | --- |
| `merge_base`、锚点前移 | 三次 ref 读 + 一次 `merge-base` | 小于 100 ms，不含 fetch |
| 合并 | 只对两边都改的文件调用 `merge3`，O(行数 × 改动) | 两个会话、各改 50 个不重叠文件，锁内合并小于 2 s（不含检查与 fetch） |
| 检查 | 命令自己的用时 | 不另加目标。锁被它占着；占锁前的等待因此可能 `Busy` |
| 推送 | 网络用时 | 超时由调用方传入，缺省与 gitio 的推送超时相同 |
| rebase | 一次 `key_of` + 一次 `move_workspace` | 热路径（依赖集没变）小于 1 s，不含克隆 |

design §8 没有给发布单独的秒数。上表是本文的验收数字，首个 spike 之后可以改。

## 6. 失败与恢复

具名拒绝不得留下指向主 checkout 的 gitfile（P8）。`validate_commands`、凭据核对、内存里的冲突判定都在 `attach_staging` 与 `gitio::stage` 之前，这些拒绝不建目录。目录一旦建了，具名返回之前 `remove_tree_rooted` 必须完成；删不完则返回 `Unknown`，发布行保持 `Unknown`，status 报出，不把这次收成 `Done`。删得完的具名拒绝才按 D16 收成 `Done`，`outcome.stopped` 记下那个码。人从 `detail` 看到的仍是那个具名码。写成 commit 对象之前，git 自己说不清原因的失败（离线、超时，对外也是 `Unknown`）同样收成 `Done`，`stopped = "Unknown"`，原错误留在 `outcome.error`：链没有动，而推送只送链，所以什么都没发布出去。它的目录还在、或查不了时，行仍留 `Unknown`。重启不会重放一条 `Done`。意图行本身不是可见的写。本文不删行（store 的行只由 gc 删，而 `publishes` 永不删）。

`commit_tree` 把对象写进主对象库之后，对外只有 `Unknown`。`HeadMoved` 只出现在 `detail` 里，不是对外的码。

| 情形 | 对外的码 | 留下什么 | 之后 |
| --- | --- | --- | --- |
| 链与锚点的那一次事务失败 | `Unknown`，`detail` 保留 `HeadMoved` | commit 对象在。事务是一次调用，不留下「链已前进、锚点没写」的半截 | 不重试、不重合并。status 报出，直到对账确认链和 origin 都没有它（下文）。已有的不一致不读成 `Leads` 来补 |
| 同一次调用里，commit 已写入之后推送被拒 | `Unknown`，`detail.kind = "PushRefused"`（cli 报 `PushRefused`）。远端明确拒绝是确定的结果：行收成 `Done`，`outcome.stopped = "PushRefused"`，带 `commit`、`push`（D19） | 链在本地。布局根已删；删不掉的由 daemon 报成 `PublishStagingLeft` | 人处理后再 `push`，或下一次发布连同这个 commit 一起推。不自动重推。单独的 `push` 调用还没写过，仍返回草稿表里的 `PushRefused` |
| commit 已写入之后的任何错误（review-2 N3） | `Unknown`，`detail.commit`；另带 `detail.push`（已知的推送结果，`PushOutcome` 的 JSON，含推送成功后 rebase / 关行失败时的 `Pushed`；没推为 null）和 `detail.checks_ran`；链 ref 事务失败（commit 已写、还没推）也带 `push: null` 和 `checks_ran`（review-3 R3）；行关不上（`row_moved` / `row_not_closed`）时只把 `commit` / `push` / `checks_ran` 这三个结果键从原错误拷过来，原错误的 `kind` / `message` 只留在 `detail.cause` 里，外层错误仍是记录失败而不是被包住的拒绝（review-3 T2） [实现时补的决定] | 不变 | daemon 把它们放进 `detail.landed`，信封里不丢已落地的结果 |
| 推送超时或连接中断 | `Unknown` | 链在本地，行是 `Unknown` | 重启只报出，不重放。之后对账（下文） |
| 推送之后的 I/O、rebase 写到一半 | `Unknown` | 现场留下 | 不重放。已进链的 commit 由 status 报出，不当成没发生 |
| `observe_main` 失败 | 无（警告 `ObserveFailed`） | 发布已成功 | daemon 再观察 |
| 兄弟的锚点事务、冷装或基线登记不确定（D21） | `Unknown`，`detail.sibling`；锚点事务另带 `reason = "anchor_transaction"` 与 `detail.cause` | 无发布行、无目录；兄弟那边的现场按 session / deps 的规则留下 | 人看 `detail` 处理后重跑 |
| L 所钉兄弟的基线目录不在 | `Corrupt`，`detail.sibling` | 无目录 | store 损坏，不用 `add` 修，也不拿 main tip 顶替 |

具名拒绝（目录已删完，或还没建）：

| 情形 | 码 | 写了什么 |
| --- | --- | --- |
| 等队列或等 repo 锁超时 | `Busy` | 无 |
| `Rewound` | `InvalidInput`（`chain_rewound`） | 无。不前移锚点 |
| `Diverged` | `InvalidInput`（`chain_diverged`） | 锚点前移若已完成，那是做完的副作用，不是「什么都没写」。没有 commit，链 ref 不变 |
| 同一 hunk、类型转换缺一半、删对改 | `Conflict` | 无目录。hunk 在 `detail` |
| 检查会改文件 | `CheckMutates` | 无进程，无目录 |
| 检查非零 | `CheckFailed` | 无 commit。目录已删完，gitfile 不在。删不完则不是这一行，是 `Unknown`，行保持 `Unknown` |
| 要确认而没有匹配的凭据 | `NotConfirmed` | 这次调用没推。链上已有的 commit 只可能来自早先 `push = false` 的成功发布 |
| 合成结果与 B 相同 | `NoCommit` | 无 commit |
| 这个 repo 已有 `Running` 或 `Unknown` 的发布行 | `Busy`（`publish_open` 或 `publish_unknown`） | 无。不覆盖那一行，不重放 |
| 会话已 Removed | `NoSuchSession` | 无 |
| 检查要的兄弟补不上（D21） | `InvalidInput`（`siblings_missing`）。`detail`：`repo`、`session`（L）、`missing[]`（`repo`、`why` 为 `main_tip_unavailable` / `base_unavailable` / `base_collected` / `clone_failed`、`next`、`cause`）、`fix` = `git-strata add --session <L> --repo …` | 第 1 步拒绝时无行、无目录；第 4 步拒绝时目录已删完，行按 D16 收成 `Done`。兄弟的锚点前移若已完成，那是做完的副作用 |
| 等兄弟的 repo 锁超时 | `Busy`，`detail.sibling` | 无行、无目录 |

`Unknown` 的行挡住这个 repo 的下一次发布，直到它的结果得到证明（D19）。证明只有两种，都在 repo 写锁里读。什么都不重放，读失败时行不动。

- **落地了**：某个跟踪 ref `refs/strata/remotes/origin/*` 含有行的 commit（`outcome.commit`，没有就取这行记下的链 ref 更新），或重放它得到的副本（`Git::landed_copy`，与 auto-close 同一个判定）。跟踪 ref 只由 fetch 和确认了的推送写。行收成 `Done`：`push = Pushed`，`reconciled = { remote, branch, copy? }`，落地的是副本时才有 `copy`；没有 `paths` 就用 commit 对它第一父提交的差异补上，否则 `assign` 不会结束，重跑也认不出已发布的文件。
- **没落地**：行所去的分支刚从远端读过，而所有跟踪 ref 和所有发布链 `refs/strata/publish/*` 的历史里既没有这个 commit，也没有带这次发布 id 的副本。推送送的总是链 ref，所以 commit 上链之前没有推送；发布只往链上加，重放会带上链上已有的，所以它要么没上过链，要么被人用 `chain --accept-origin` 拿掉了。后者只在 origin 已离开那次推送所依据的 tip 时才做得成，而服务器只从那个 tip 更新分支，在途的推送也不可能再落地。行收成 `Done`：`commit = null`；`stopped` 为 `Dropped`（上过链）、原错误的码，或 `Interrupted`（daemon 停在半途，没有错误可记）；`reconciled = { remote, branch, commit }`。行带着 `error`、又没写成 commit 时，布局根还在就不收（P8）。

严格计划留下的行先按它的认领结算（「Claims」）：没动到链的收成 `Done`、`commit: null`，commit 已在链上但没推的收成 `Done`、`push: null`。认领说不清的行再按上面两种证明看；收掉之后，它的认领按同一个证明再结算一次。

行所去的分支取自它自己记下的 ref 更新，没有记录才用今天的 `publish.branch`。行的 `ended` 不改。对账的时机：

| 时机 | 能给出的证明 |
| --- | --- |
| 每次 `publish` 的第 2 步之前：fetch 今天的分支，以及没收的行所去的分支 | 两种 |
| `push` 确认之后，`chain --accept-origin` / `--restore` 之后 | 两种 |
| 后台 fetch 与 `sync` 的 fetch，只限 `publish.branch` 就是默认分支的 repo | 两种 |
| `new`、`add` 之后（同一限制），daemon 启动时：只读本地的跟踪 ref | 只有落地 |

`place_of` 给只读的调用者（`git-strata doctor`；daemon 也用它看严格计划里没推上去的 commit 是否已被人拿掉，那时行已经收了）同一套判据：不加锁、不联网、不写，只从本地 ref 和 store 说出这一行的 commit 在哪里（`Place`：`Origin`、`Chain { branch, commit }`、`Nowhere`、`Staging(路径)`（只对没收的行）、`Untold`）。改 `judge` 时一起改它，`tests/reconcile.rs` 核对两者一致。

检查兄弟的 fetch（D21）从不对账。对不上的行仍是 `Unknown`，照旧 `Busy publish_unknown`：commit 还在链上（人用 `git-strata push REPO` 推上去，或用 `chain` 决定）；行所去的分支 fetch 不到；浅克隆里查不到（历史不全，查不到不等于没有）。`UnknownPublish` 告警按 store 里的行现算，行一收就没有。对账不删布局根：行收了而目录还在，由 `PublishStagingLeft` 报出，直到人删掉它。不挡住别的 repo。会话删除是否被挡由 session 定，本文不代它拒绝 `rm`。

deps-drift（§5.2 第 4 步）：

| 情形 | 对外 | 行 |
| --- | --- | --- |
| 有已 sealed 的对应集合 | 成功，警告 `DepsSubstituted`（`detail`：`repo`、`session`、`pinned`、`used`、`inputs`、`cause` = `unswitched` / `selection` / `base_moved` / `mixed`、`paths`、`hint`、`message`，能直接 switch 时有 `fix`） | 一行 |
| 没有，冷装成功 | 成功，警告 `DepsReinstalled`（同上，另有 `first_row`、`install_ms`） | R1 `Done`/`stopped = "Drift"`（`outcome.deps.reason = "deps_install_needed"`），R2 正常 |
| 冷装成功、第二轮输入又变了（main 又落了改输入的提交） | `Drift`（`deps_drift`，`detail.install`） | R1、R2 都 `Done`/`stopped = "Drift"` |
| 冷装失败 | 原码（如 `Unknown`/`install_failed`），`detail.stage = "deps_install"`、`publish = R1`、`deps_drift` | R1 `Done`；无 `Unknown` 行 |
| 选择本身失败（toolchain `--version` 失败、快照 hash 不等） | `Drift`（`deps_select_failed`，`cause`） | `Done`/`stopped = "Drift"`，不挡下一次发布 |
| 选择的具名错误（如 toolchain 不在 PATH → `NoSuchPath`，快照被换成 symlink → `NotDirectory`） | 原码，`detail.stage = "deps_select"` | `Done`/`stopped` 为那个码 |
| 写到所钉集合的依赖目录 | `Drift`（`deps_select_failed`，`sub = "tracked_overlap"`） | `Done` |

替换或冷装之后的失败（`CheckFailed`、提交后的 `Unknown` 等）在 `detail.deps_warning` 里带那条警告；daemon 的提交后失败条目也带它。

善后自己又失败（清理 staging 时出错）时，外层仍是 `Unknown`，原始 `detail` 留在 `detail.cause` 里。不因为内层是 `Busy` 之类的具名码就把外层改回去。

## 7. 测试清单

| 测试名 | 断言 | 来源（矩阵行 或 新增） |
| --- | --- | --- |
| `merge_base_prefers_local_chain_when_ahead` | 链 `Leads` 且锚在 origin 上 → B 是链顶。`Absent`、`Equal`、`Behind`、`Rewound`、`Diverged` → B 是 origin。没 fetch → `NoSuchBranch`。函数只调 `deps::publish_chain`，不自己比祖先 | 新增（D1；"The chain predicate lives in deps"） |
| `anchor_advances_to_merge_base_not_origin_when_behind` | `Behind`：下一次锁里的事务把 a 设成 `git.merge_base(o, c)`，即 c，不是 o。`Equal` 且 a ≠ o 时 a 变成 o。`Diverged` 时 a 变成分叉点。比较并交换的期望值是旧的 a | 新增（"The anchor follows origin along the chain — amended"） |
| `anchor_does_not_advance_when_absent_or_rewound` | `Absent`（没有链）与 `Rewound`（a 不在 o 上，或没有 a）不写锚点 | 新增（同一条裁定） |
| `chain_rewound_or_diverged_refuses_before_write` | 两种状态都返回 `InvalidInput`，`detail.reason` 分别是 `chain_rewound`、`chain_diverged`。没有 `commit_tree`，没有 `push`，链 ref 的字节不变。`Rewound` 不写锚点。`Diverged` 若已做完锚点前移，那是副作用，这次拒绝不是「什么都没写」 | 新增（D2） |
| `publish_branch_is_not_default_branch` | `publish.branch ≠ default_branch` 时，B 与推送目标都是 `origin/<publish.branch>`。`pin_unpushed` 在这时不起作用。本文不钉新会话 | 新增（增补 1 的 T9/T10 条；config.md 的 `publish`） |
| `stage_only_selected_paths` | 未选路径不进 `gitio::stage` 的参数，也不进 commit 的 tree。选中 `Renamed` 的一半时，两条路径都在 | 新增（不变量 3）；`layerfs-workspace/tests/captured_namespace_rebound.rs` 的成对要求由 `type_transition_pair_required` 承担 |
| `two_sessions_nonoverlapping_hunks_merge_clean` | 两个会话改同一文件的不同 hunk，中间至少隔一行 → 一个 commit，两处改动都在 | 新增（计划）；`layerfs-api/tests/merge_root_oracle.rs::merged_roots_of_every_rule_case` 的 text-merge |
| `same_hunk_conflict_stops_whole_group` | 同一 hunk 两边都改 → `Conflict`，`detail` 里有 hunk 的 ours / theirs。无目录，无 gitfile，无 `attach_staging`，无 `gitio::stage`，无 commit、无 push | 新增（计划）；`layerfs-daemon/tests/concurrent_commits.rs::stale_workspace_commits_of_one_file_give_one_conflict` |
| `same_bytes_do_not_conflict` | 两个会话把同一文件写成相同字节，含 400 KiB 二进制 → 无冲突，commit 里是那份字节 | `layerfs-api/tests/sdk_written_back.rs::a_merge_of_two_sides_that_wrote_the_same_bytes_does_not_conflict` |
| `rename_both_sides_keeps_both_names_not_hardlinks` | 两边把同一文件改成不同名字 → 旧名不在，两个新名都在，内容各自一份。`lstat` 的 nlink 都是 1 | `layerfs-api/tests/merge_by_serial.rs::a_file_renamed_on_both_sides_keeps_both_names_as_links` |
| `delete_against_edit_conflicts` | 一边删掉路径，另一边改它 → `Conflict`，`detail` 列出该路径 | `layerfs-api/tests/merge_by_serial.rs::a_deleted_directory_against_an_edit_below_conflicts` |
| `delete_directory_against_move_keeps_moved` | 一边删 `/d1`，另一边把它改名为 `/moved`，两个方向都试 → `/d1` 不在，`/moved` 下的文件在，内容不变 | `layerfs-api/tests/merge_by_serial.rs::a_deleted_directory_against_a_move_keeps_the_moved_directory` |
| `delete_against_disjoint_add_keeps_add` | 一边删 `/d1` 下原有文件，另一边新增 `/d1/new.txt` → 结果里只有 `new.txt` | `layerfs-api/tests/merge_by_serial.rs::a_deleted_directory_against_an_add_below_keeps_only_the_add` |
| `one_sided_exec_bit_kept` | 一边只把可执行位置上，另一边改别的文件 → 两个改动都在。mode `0700` 进 commit 时是 `100755`，不是 `0700` | `layerfs-api/tests/merge_by_serial.rs::a_one_sided_mode_change_is_kept` |
| `chmod_and_content_merge` | 同一文件一边只改可执行位、另一边改内容，两个方向 → 无冲突，新内容与新可执行位都在 | `layerfs-api/tests/merge_metadata_only.rs::a_chmod_survives_a_content_edit_of_an_inline_file` |
| `merge_root_oracle_path_level` | §5.3 的 13 行各有一个 fixture，断言与那张表一致。`move-and-edit-inside` 是 `Conflict`，不是编辑跟着走。`directory-becomes-file` 成对时成功，缺一半时 `Conflict`。`both-move-elsewhere` 两个新名都在、nlink 为 1。边界名在 tree 里的顺序是 git 的字节序。不比较跨构建的根哈希 | `layerfs-api/tests/merge_root_oracle.rs::merged_roots_of_every_rule_case` |
| `lww_later_batch_wins` | 命中 `.lww` 的文件两边都改 → 不冲突，组内后应用的批次整文件胜出。只有一边改 → 取那边，不决议 | `layerfs-content/tests/merge_units.rs::only_units_both_sides_changed_are_decided_and_ours_wins_a_tie`；`layerfs-api/tests/merge_units.rs::units_come_before_lww_rules_which_still_apply_outside` |
| `lww_later_checkpoint_wins_within_session` | 同一会话两个批次，`CheckpointId` 较大的那份胜，即使它在 `batches` 里靠前。不读 mtime | 新增（T10 的 `.lww` 条；3d `:45` 写明不按 mtime） |
| `deps_dirs_are_not_merge_units` | 没有 unit 参数。依赖目录里的文件不进合并。空的、重叠的、写坏的 unit 概念都不存在，发布不因此 `InvalidInput` | `layerfs-api/tests/merge_units.rs::a_unit_both_sides_changed_comes_whole_from_the_later_side`；`layerfs-api/tests/merge_units.rs::ours_is_kept_on_a_tie`；`layerfs-api/tests/merge_units.rs::deleting_or_retyping_the_unit_root_is_a_change`；`layerfs-api/tests/merge_units.rs::renames_across_and_within_a_unit`；`layerfs-api/tests/merge_units.rs::a_directory_moved_out_of_a_lost_unit_is_restored_beside_its_move`；`layerfs-api/tests/merge_units.rs::overlapping_units_belong_to_the_first_listed`；`layerfs-api/tests/merge_units.rs::malformed_units_are_refused_before_any_work`；`layerfs-api/tests/merge_units.rs::units_that_decide_nothing_leave_the_root_byte_identical` |
| `type_transition_pair_required` | 目录换成文件时，批次只有新文件、没有子路径的删除 → `Conflict`，`detail.reason = "type_pair"`。两半都在 → 一个 commit，旧子路径不在，新文件在 | 新增（T10；3c `captured_namespace_rebound` 的改写指向本文） |
| `file_to_symlink_is_one_modified` | 同一路径从文件变成符号链接，checkpoint 里是一条 mode `120000` 的 `Modified` → commit 里该路径是符号链接，目标是 blob 的字节。不要求第二条 `Deleted` | 新增（增补 4 "Same-path type change"） |
| `untracked_publishes_as_added` | `Untracked` 条目进 commit，与 `Added` 相同 | 新增（增补 1） |
| `empty_directory_absent_from_tree` | 批次只含一个新建的空目录 → 该目录不在 tree 里。工作区里的空目录不动 | `layerfs-workspace/tests/captured_namespace_states.rs::fresh_directories_get_headers_even_with_no_name` |
| `binary_and_oversize_conflict_without_byte_diff` | 两边都改、哈希不同：前 8000 字节有 NUL，或文件超过 64 MiB → `Conflict`，一次整文件 hunk，不调用会读完全部内容的 diff。持锁期间读的字节数有上限（超限文件只读哈希） | `layerfs-daemon/tests/lane_merge.rs::the_lane_does_not_compare_a_large_file_byte_by_byte` |
| `hunk_text_cap_keeps_small_hunk_exact` | 两处冲突，一处超过 4096 字节、一处只有一行：小的 ours / theirs 与输入逐字节相同，大的 `truncated = true`，长度不超过 4096。`detail` 里 hunk 的个数是 2 | `layerfs-bridge/tests/sdk_merge_values.rs::oversized_hunks_are_explicit_and_small_conflicts_keep_exact_text` |
| `no_commit_when_identical_to_base` | 选中的路径与 B 无差异 → `NoCommit`，无 commit，链 ref 不变 | `layerfs-workspace/tests/captured_namespace.rs::an_empty_capture_returns_the_base_root_identity` |
| `special_mode_bits_never_written` | 条目带着 setuid 位进入（不该发生）时，commit 里该 blob 的 mode 是 `100644` 或 `100755`，没有 setuid / setgid / sticky。目录 mode 不写、不警告 | 新增（T7 / T10） |
| `staging_refuses_to_follow_a_symlink` | 布局根的位置是符号链接，或任一上级是符号链接 → `NotDirectory`，链接目标的 mtime 不变，没有 `commit_tree` | 新增（任务：不跟随符号链接写 staging） |
| `stage_goes_through_gitio_stage` | `take_git_calls` 里写 index 的命令只有 gitio 的 `attach_staging` 与 `stage`。没有第二份 `--index-output` 由本文拼出 | 新增（gitio.md §5.9 的用法） |
| `check_mutating_command_is_config_error` | `--write`，或 `cs-fix` 没有 `--dry-run` → `CheckMutates`。检查进程的 argv 没有出现在记录里。不建目录，不 `attach_staging` | 新增（计划；config.md §4.2） |
| `check_failed_does_not_commit` | 检查退出码非零，且 `remove_tree_rooted` 完成 → `CheckFailed`，`detail` 含命令与退出码，无 commit，布局根不在，gitfile 不在。删不完 → `Unknown`，发布行保持 `Unknown`，不返回 `CheckFailed` | 新增（design §6.5 第 4 步） |
| `zero_checks_reports_zero_ran` | `checks` 为空 → 成功，`checks_ran = 0`，`outcome` 里也是 0 | 新增（D3；config.md §2.3 第 2 条） |
| `staging_has_the_publishing_repos_sealed_deps` | 检查跑只在 sealed 依赖集里的 `node_modules/.bin/lint` 能成功；staging 里改依赖文件不影响 sealed 集；依赖目录不进 staged tree | 新增（review H3） |
| `sibling_layout_matches_workspace` | tool 的检查 cwd 的 `../<sibling>` 解析在布局根里，不在活的会话目录里。admin 的 staging 有 `.git`，`bun.lock` 是已跟踪文件 | 新增（config.md §2.3 第 5 条；D4） |
| `commit_cas_failure_is_not_retried` | 读过链顶之后、ref 事务之前，另一边推进了链 → 不重新合并。`commit_tree` 已把对象写进主对象库之后，对外是 `Unknown`，`HeadMoved` 只在 `detail` 里，带期望值与实际值。不把 `HeadMoved` 当作对外的码 | `layerfs-daemon/tests/lane_merge.rs::a_commit_landing_before_the_lane_is_merged_in_the_lane`；`layerfs-daemon/tests/mount_control.rs::an_unresolved_moved_head_failure_is_answered_and_not_dropped` |
| `deploy_on_push_without_confirm_stops_before_push` | [实现时补的决定]（2026-10-26，peilin："将api 也改为不用确认"）：改名 `confirm_without_a_matching_token_stops_before_push`，组合改为 (deploy_on_push, confirm) ∈ {(true,true),(false,true)}；另加 `deploy_on_push_without_confirm_pushes_headless`：`deploy_on_push = true`、`confirm = false` 不带凭据就推，记录的 `confirmed` 为空。原文：`deploy_on_push` 或 `publish.confirm` 为真、凭据缺失或 `action` 不是 `PushDeploy` 的这个 repo 与分支 → `NotConfirmed`。`attach_staging`、`gitio::stage`、`commit_tree` 都没被调用。记录 `Pushed` 的那一次调用不启动。没有 gitfile | 新增（计划；不变量 7） |
| `push_timeout_keeps_chain_reports_unknown` | 推送超时后链 ref 仍是新 commit，结果 `Unknown`，`publishes` 行是 `Unknown`。重启后 status 报出同一行，不调用 `push` | 新增（Review Focus 5）；`layerfs-daemon/tests/mounted_commit_failures.rs::f3_unknown_history_outcome_keeps_custody_and_the_mount_still_serves`；`layerfs-daemon/tests/store_commit.rs::unknown_history_acknowledgement_retains_original_intent_and_capture` |
| `push_refused_keeps_local_chain` | 远端拒绝 → 链仍指向新 commit，对外 `Unknown`，`detail.kind = "PushRefused"`，`detail.message` 是远端原话；行 `Done`，`stopped = "PushRefused"`（D19）。`refused_publish_does_not_block_the_next`、`unknown_row_is_reconciled_when_the_remote_has_the_commit` 与 `tests/reconcile.rs` 覆盖 D19 | 新增（types.md `PushRefused`；写了之后不交具名码） |
| `push_false_leaves_chain_local` | `publish.push = false` → 记录 `Pushed` 的那一次调用不启动，链指向新 commit，`Published.push` 为 `None` | 新增（design §6.7） |
| `a_confirmed_push_is_bound_to_the_approved_url` | `publish.confirm = true`，凭据的 `url` 是原来的 origin，`remote.origin.pushurl` 已改到另一个裸仓库 → `NotConfirmed`（`remote_changed`，`detail.confirmed`/`now`），不暂存、不推，链不动，两个远端都没收到；去掉 `pushurl` 后同一凭据推上去（review P1-15，D20） | 新增 |
| `pushed_sets_anchor_to_pushed_commit` | `Pushed` 只在同一次 gitio 调用提交之后返回：那次调用比较并交换远端跟踪 ref 和锚点，锚点等于推上去的 commit。提交之前推送没有完成。远端已收下而这次调用没提交就崩溃 → `Unknown`；之后 fetch 显示锚点不在 origin 上 → `Rewound`，不是 `Leads`，§5.4 不把 a 设成 o | 新增（"The publish chain carries an anchor"） |
| `no_flag_or_env_bypass` | 设置任意环境变量或在配置里把 `confirm` 写成假、但 `deploy_on_push` 仍为真 → 仍要凭据。[实现时补的决定]（2026-10-26，peilin："将api 也改为不用确认"）：测试改为 `confirm = true` 时设任意环境变量仍要凭据（`confirm = false` 本身就是不要确认）。本文不读绕过用的 flag | 新增（不变量 7） |
| `post_publish_rebase_drops_published_paths` | 发布并 rebase 之后，参与会话的 overlay 不再含已发布且内容一致的路径。B 先发布与 A 不相交的 `from-b`，A 再发布 `from-a` 并 rebase 之后，A 的目录里既有 `from-b`（内容 bravo）也有 `from-a`（内容 alpha） | `layerfs-daemon/tests/negative_entries.rs::a_name_another_workspace_added_shows_after_the_merged_install`；`layerfs-overlay/tests/kept_live.rs::folding_a_failed_capture_into_a_kept_row_counts_it` |
| `later_edits_survive_rebase` | 选中 checkpoint 之后又写的字节不进这次 commit，rebase 之后仍在工作区里，下一次 checkpoint 看得到 | `layerfs-workspace/tests/captured_namespace.rs::mutations_after_the_capture_are_absent_from_its_root_and_present_in_the_next`；`layerfs-daemon/tests/store_commit.rs::later_mutation_survives_capture_publication_and_known_install`；`layerfs-workspace/tests/namespace_view.rs::known_install_folds_a_capture_and_keeps_later_namespace_changes` |
| `rebase_waits_when_deps_must_change` | 新基线的 `key_of` 与会话当前依赖集不同，且没有可提升的、已全部发布的草稿 → `Waiting`，会话的 `base` 不变，锁里有一次 `propose(Main, …)` | 新增（不变量 4；deps.md §5.12） |
| `landed_draft_promoted_under_repo_lock` | 草稿的安装输入路径这次都发布了 → 锁里 `propose(Session { s }, 带目标)`。`to` 与新 id 相同则提升；不同则先改登记再提升。提升之后该会话不再因这条草稿 `OwnChange` | 新增（deps.md §5.12 第 2 步；"T10 publish (from the deps r2 re-review)"） |
| `partial_input_publish_does_not_promote` | 安装输入路径只发布了一部分 → 不调用 `propose(Session { s })`，草稿还在 | 新增（deps.md §5.12） |
| `first_lander_keeps_exact_tree` | 两个会话并发，先后落地。先落地的会话 rebase 到它自己的 commit，目录里没有后一个会话的文件。后一个会话 rebase 到合并 commit，目录里两边的文件都有 | `layerfs-daemon/tests/mounted_parallel_commits.rs::parallel_workspace_commits_keep_distinct_captures_and_one_admission_each` |
| `open_files_does_not_fail_a_landed_publish` | `move_workspace` 返回 `OpenFiles` → `Published` 仍成功，该会话的 `RebaseReport::OpenFiles`，链上有 commit | 新增（§5.8） |
| `observe_failed_is_a_warning` | `observe_main` 返回 `Busy` 或 `Unknown` → `Published` 成功，`warnings` 里有一条 `kind = ObserveFailed`，会话生命周期不变 | 新增（"observe_main is best-effort for its callers"） |
| `publish_does_not_build_while_holding_repo_lock` | 测试锁记下每一段持锁。`ensure` / `build` 的调用时刻全部在占队列之前，或在两段锁都放开之后。持锁期间的调用列表里没有它们 | 新增（"Lock order, extended"） |
| `failed_publish_keeps_overlay` | `Conflict` 或 `CheckFailed` 之后，会话 overlay 与发布前相同，`status` 仍报有未发布改动 | `layerfs-overlay/tests/kept_live.rs::folding_a_failed_capture_into_a_kept_row_counts_it` |
| `injected_failure_after_commit_is_unknown` | 在 `commit_tree` 之后的第一步、中间一步、最后一步各注入一次失败 → 每次都是 `Unknown`，之后的步骤不再调用，已写入的 commit 对象还在，overlay 不动 | `layerfs-workspace/tests/captured_namespace_custody.rs::the_first_middle_and_last_failure_of_each_call_kind_lands_in_its_expected_slot` |
| `second_attempt_does_not_overwrite` | 行还是 `Running` 或 `Unknown` 时再调用 `publish` → `Busy`，`detail.reason` 为 `publish_open` 或 `publish_unknown`。原行的 `outcome` 不变，没有第二次 `commit_tree` | `layerfs-workspace/tests/captured_namespace_custody.rs::a_second_attempt_in_the_same_scope_is_refused_by_its_deciding_record`；`layerfs-daemon/tests/mount_control.rs::an_original_unknown_blocks_another_commit_and_normal_unmount`；`layerfs-daemon/tests/store_commit.rs::nested_storage_unknown_keeps_original_capture_and_blocks_another_commit` |
| `rebase_failure_still_reports_the_commit` | commit 已在链上，rebase 没跑成（注入失败）→ status 读到的记录里有这个 commit，不把它显示成没发生 | `layerfs-daemon/tests/mount_control.rs::status_retains_known_publication_when_the_engine_is_unavailable`；`layerfs-daemon/tests/store_commit.rs::known_publication_survives_an_unattempted_local_install` |
| `uncertain_cleanup_stays_unknown` | 具名失败之后，清理布局根又失败 → 对外 `Unknown`，`detail.cause` 是原来的码，目录还在 | `layerfs-daemon/tests/mount_control.rs::a_definite_commit_failure_whose_capture_is_not_resolved_answers_unknown` |
| `restart_reports_unknown_never_replays` | 行是 `Unknown`，进程重启 → `open_publishes` 含这一行，没有任何代码路径调用 `push` 或 `commit_tree` | 新增（T10；T13） |
| `disjoint_concurrent_publishes_all_land` | 四个会话各改不同文件，同时发布：repo 写锁内串行，四个文件都在最后的链顶里，每个会话各一个成功结果 | `layerfs-daemon/tests/concurrent_commits.rs::stale_workspace_commits_of_different_files_all_publish` |
| `conflict_already_landed_stops_the_group` | 取锁之后的那一次合并遇到冲突 → 整组 `Conflict`，已在链上的前一个 commit 不被覆盖 | `layerfs-daemon/tests/lane_merge.rs::a_conflict_landing_before_the_lane_follows_the_conflict_rules` |
| `concurrent_publish_matches_serial_oracle` | 两个会话对同一 repo 并发发布，含一次合并与一次同路径冲突：成功的次数等于链上新增的 commit 数，冲突那次是 `Conflict`，最终 tree 等于按结果重放的串行顺序。期间的 status 读不取 repo 写锁 | `sdk/js/test/verify/direct_locking_real.mjs` |
| `pre_write_wait_is_busy_post_write_wait_is_not` | 占锁前等待超过设定的上界 → `Busy`，无 commit。`commit_tree` 之后持锁者再占 60 s → 这次调用等到拿到，不返回 `Busy` | 新增（"Waits after a call's first visible write are not bounded"） |
| `assign_names_resolver_and_does_not_push` | `assign` 把 `{ path, session }` 写进这次发布行的 `outcome.assigned`。不写文件，不调用 `push`，不调用 `commit_tree`。下一次别的会话选这条路径 → `Conflict`，`detail.reason = "assigned"` | 新增（design §6.5 第 3 步） |
| `diff_between_previews_both_sides` | 只在 A 的路径进 `only_a`，只在 B 的进 `only_b`，两边都有的带 hunk 预览。不占 repo 写锁，不写 ref | 新增（design §6.3） |
| `non_utf8_link_target_refused_before_commit` | 符号链接目标含非 UTF-8 字节 → `InvalidInput`，`detail.reason = "link_target"`，无 commit 对象 | 新增（"Recorded paths and link targets are UTF-8"） |
| `removed_session_is_nosuchsession` | 批次里的会话已 `Removed` → `NoSuchSession`，无 `publishes` 新行 | 新增（"A Removed session takes no new pins"） |
| `sibling_outside_the_session_comes_from_its_main_tip`、`stage_supplies_the_siblings_too` | 瘦会话（D51）发布 tool：`../admin` 在、内容是 admin 的 main tip，探测检查看得到它，发布成功；admin 的 fetch 在它自己的锁里 | 新增（D21） |
| `sibling_in_the_layout_session_uses_its_pin`、`an_add_between_prepare_and_place_uses_the_new_pin` | L 里有 admin → 用 L 的钉，不取更新的 main tip、不 fetch admin；prepare 之后 `add` 进来 → `place` 不再补，只克隆一次 | 新增（D21） |
| `unfetchable_sibling_refuses_before_the_row_with_an_add_hint` | origin 没有兄弟的分支 → `siblings_missing`，`fix` 是 add 命令；无发布行、无目录、检查没跑、本 repo 的 ref 不变；推上分支并 `add` 之后发布成功 | 新增（D21） |
| `busy_sibling_lock_is_busy_with_the_sibling_named`、`sibling_anchor_failure_is_unknown_before_the_row` | 兄弟锁等超时 → `Busy`；锚点事务失败 → `Unknown`（`anchor_transaction`）；都带 `detail.sibling`，无行 | 新增（D21） |
| `a_sibling_cold_install_failure_refuses_before_the_row`、`an_uncertain_sibling_base_registration_is_unknown_keeping_its_detail` | 兄弟冷装失败、基线登记不确定 → `Unknown`，`ensure_base` 的 `detail`（`op`、`phase`、`kept`、`retired`、`cause`）原样保留，另加 `detail.sibling`；无行、无目录；冷装失败后 deps 留着那次 attempt（`previous_attempt`），处理之前重试仍是 `Unknown`，不会不带兄弟就发布 | 新增（D21） |
| `the_sibling_anchor_is_advanced_so_a_later_rewind_reads_rewound` | 兄弟的链 Leads、origin 已含链顶但本地 origin ref 还旧：准备兄弟时 fetch 并把锚点前移到链顶；之后 origin 被回退 → 兄弟的链读成 `Rewound`，不会误判成 `Leads` 再推一次 | 新增（D21） |
| `a_collected_prepared_base_is_base_collected`、`a_base_removed_after_place_refuses_with_the_layout_gone`、`a_clone_of_a_vanished_base_is_clone_failed` | place 之前或之后基线被收走 → `siblings_missing`（`base_collected` / `clone_failed`），布局根已删；基线回来后重试成功 | 新增（D21 的 gc 竞争） |
| `a_pinned_sibling_with_no_base_dir_is_corrupt` | L 所钉兄弟的基线目录不在 → `Corrupt`，`detail.sibling` | 新增（D21） |
| `no_checks_means_no_siblings_prepared`、`a_sibling_is_fetched_under_its_own_lock_before_the_publishing_repo` | 没有 `checks` 或没有 `check_siblings` → 不碰兄弟的锁；有时兄弟的锁先拿、先放，不嵌套在本 repo 的锁里 | 新增（D21） |
| `headless_replay_supplies_the_check_siblings`、`headless_replay_with_a_missing_sibling_is_siblings_missing`、`a_leads_push_is_not_refused_for_a_missing_sibling`、`a_busy_or_unknown_sibling_prep_stops_even_a_leads_push`、`push_scene_cleanup_is_rooted_and_checked`、`resolve::tests::*scene*`（strata-daemon） | D2a 重放的现场里有 `../admin`；补不上 → `siblings_missing`（`session` 为 null，`fix` 是重试 push），ref 不变、不推、无现场；`Leads` 不需要兄弟，照推；但兄弟准备 `Busy` / `Unknown` 时连 `Leads` 也挡住，什么都不推不写，原因消失后同一 push 成功；现场清理走 rooted、检查结果，没删干净 → `Unknown`（`cleanup`），推成功的带 `detail.push`，失败的带 `detail.cause` | 新增（D21 × D2a） |

不保留与替代、理由点名本模块的 `—` 行。断言列写结果，不把 inode 语义写成要实现的行为。

| 测试名 | 断言 | 来源（矩阵行 或 新增） |
| --- | --- | --- |
| `no_per_job_kv` | 不保留。staging 是目录加 `gitio::merge3`，没有 per-job KV，也没有按角色预热的对象缓存 | `layerfs-overlay/tests/indexed_operation_record.rs::complete_keys_and_full_file_scopes_never_alias_other_custody`；`layerfs-workspace/tests/shared_cache_client.rs::constructed_objects_are_staged_by_role_within_a_bound_and_placed_without_a_fetch` |
| `edit_does_not_follow_directory_by_inode` | 不保留，理由：按路径，不按 inode。一边把目录改名，另一边改旧路径下的文件 → `Conflict`，编辑不出现在新路径上。千文件规模的「改名后编辑仍跟随」同样不保留，文本合并由 `two_sessions_nonoverlapping_hunks_merge_clean` 承担 | `layerfs-api/tests/merge_by_serial.rs::an_edit_follows_a_moved_directory`；`layerfs-api/tests/sdk_merge_scale.rs::m1_both_sides_change_1000_moved_files` |
| `unknown_is_not_replayed_without_a_container` | 替代。没有上传与 start。不确定的失败留下现场、不重放，由 `push_timeout_keeps_chain_reports_unknown` 与 `restart_reports_unknown_never_replays` 落实；daemon 负责重启时的报出 | `layerfs-sandbox/tests/engine_lifecycle.rs::lost_upload_and_start_keep_original_owner_and_refuse_replay` |

覆盖：目标模块为 `publish` 的矩阵行 43 行（3a 1、3c 7、3d 34、3e 1），加上理由点名 publish 的 `—` 行 5 行（3c 2、3d 3），共 48 行，全部出现在上面两张表的来源栏里。3b `:26` 的 Publish 是 LayerFS 步骤名，不计入。主表 63 个测试，其中来源栏以「新增」开头的 37 个；不保留表 3 个，不单独实现。

## 8. 实现任务（TDD）

六个任务按顺序做。§7 主表里的每个测试恰好落在下面某个任务的第一步。不保留表的三行不实现。公共脚手架在 `crates/strata-publish/tests/support/mod.rs`：裸仓库、`Git`、`Store`、一个记下持锁区间的 `PublishLocks`、可注入的 `publish_chain`。Task 1 建立它。

### Task 1: 链、锚点与合并基线

**Files:**
- Create: `crates/strata-publish/src/chain.rs`
- Test: `crates/strata-publish/tests/chain.rs`

**Interfaces:**
- Consumes: `deps::publish_chain`、`gitio::merge_base`、`gitio::is_ancestor`、§2 第 3 条的一次 ref 事务
- Produces: `chain_ref`、`anchor_ref`、`merge_base`、锚点前移

- [ ] **Step 1: 写失败的测试**：`merge_base_prefers_local_chain_when_ahead`、`anchor_advances_to_merge_base_not_origin_when_behind`、`anchor_does_not_advance_when_absent_or_rewound`、`chain_rewound_or_diverged_refuses_before_write`、`publish_branch_is_not_default_branch`
- [ ] **Step 2: 跑测试，确认失败**

Run: `cargo test -p strata-publish --test chain`
Expected: FAIL（函数未定义）

- [ ] **Step 3: 写让测试通过的最少实现**：`merge_base` 只调 `deps::publish_chain`。前移用 gitio 的 `merge_base`，不用本文的包装。`Behind` 不写 `a = o`。
- [ ] **Step 4: 跑测试，确认通过**

Run: `cargo test -p strata-publish --test chain`
Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add crates/strata-publish/src/chain.rs crates/strata-publish/tests/chain.rs crates/strata-publish/tests/support/mod.rs
git commit -m "feat(publish): chain ref and anchor advance"
```

### Task 2: staging 与路径级合并

**Files:**
- Create: `crates/strata-publish/src/stage.rs`
- Test: `crates/strata-publish/tests/stage.rs`

**Interfaces:**
- Consumes: `gitio::export_tree`、`attach_staging`、`stage`、`merge3`、`is_binary`；`overlay::lww_matches`；`store::checkpoint`
- Produces: `stage`、`Staged`

- [ ] **Step 1: 写失败的测试**：`stage_only_selected_paths`、`two_sessions_nonoverlapping_hunks_merge_clean`、`same_hunk_conflict_stops_whole_group`、`same_bytes_do_not_conflict`、`rename_both_sides_keeps_both_names_not_hardlinks`、`delete_against_edit_conflicts`、`delete_directory_against_move_keeps_moved`、`delete_against_disjoint_add_keeps_add`、`one_sided_exec_bit_kept`、`chmod_and_content_merge`、`merge_root_oracle_path_level`、`lww_later_batch_wins`、`lww_later_checkpoint_wins_within_session`、`deps_dirs_are_not_merge_units`、`type_transition_pair_required`、`file_to_symlink_is_one_modified`、`untracked_publishes_as_added`、`empty_directory_absent_from_tree`、`binary_and_oversize_conflict_without_byte_diff`、`hunk_text_cap_keeps_small_hunk_exact`、`no_commit_when_identical_to_base`、`special_mode_bits_never_written`、`staging_refuses_to_follow_a_symlink`、`stage_goes_through_gitio_stage`、`non_utf8_link_target_refused_before_commit`
- [ ] **Step 2: 跑测试，确认失败**

Run: `cargo test -p strata-publish --test stage`
Expected: FAIL（函数未定义）

- [ ] **Step 3: 写让测试通过的最少实现**：§5.3。index 只经 gitio。符号链接不跟随。超限文件不读内容。
- [ ] **Step 4: 跑测试，确认通过**

Run: `cargo test -p strata-publish --test stage`
Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add crates/strata-publish/src/stage.rs crates/strata-publish/tests/stage.rs
git commit -m "feat(publish): path-level stage and merge"
```

### Task 3: 检查

**Files:**
- Create: `crates/strata-publish/src/check.rs`
- Test: `crates/strata-publish/tests/check.rs`

**Interfaces:**
- Consumes: `RepoConfig::validate_commands`、`checks`
- Produces: `check`、`ChecksRan`

- [ ] **Step 1: 写失败的测试**：`check_mutating_command_is_config_error`、`check_failed_does_not_commit`、`zero_checks_reports_zero_ran`、`sibling_layout_matches_workspace`
- [ ] **Step 2: 跑测试，确认失败**

Run: `cargo test -p strata-publish --test check`
Expected: FAIL（函数未定义）

- [ ] **Step 3: 写让测试通过的最少实现**：§5.5。先 `validate_commands`。cwd 是布局根下的仓库目录。
- [ ] **Step 4: 跑测试，确认通过**

Run: `cargo test -p strata-publish --test check`
Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add crates/strata-publish/src/check.rs crates/strata-publish/tests/check.rs
git commit -m "feat(publish): read-only checks"
```

### Task 4: 提交、推送与不确定结果

**Files:**
- Create: `crates/strata-publish/src/push.rs`
- Test: `crates/strata-publish/tests/push.rs`

**Interfaces:**
- Consumes: `gitio::commit_tree`、§2 第 3 条的一次 ref 事务、`push`；`ConfirmToken`；`store::set_publish_phase`、`record_ref_change`
- Produces: `commit`、`push`、`Published`

- [ ] **Step 1: 写失败的测试**：`commit_cas_failure_is_not_retried`、`deploy_on_push_without_confirm_stops_before_push`、`push_timeout_keeps_chain_reports_unknown`、`push_refused_keeps_local_chain`、`push_false_leaves_chain_local`、`pushed_sets_anchor_to_pushed_commit`、`no_flag_or_env_bypass`、`injected_failure_after_commit_is_unknown`、`second_attempt_does_not_overwrite`、`uncertain_cleanup_stays_unknown`、`restart_reports_unknown_never_replays`、`pre_write_wait_is_busy_post_write_wait_is_not`、`removed_session_is_nosuchsession`
- [ ] **Step 2: 跑测试，确认失败**

Run: `cargo test -p strata-publish --test push`
Expected: FAIL（函数未定义）

- [ ] **Step 3: 写让测试通过的最少实现**：§5.2 第 3 步的凭据闸门在 `attach_staging` 之前；第 6–7 步与 §5.6、§6。凭据只核对 `action`。超时留链。链与锚点一次事务。记录 `Pushed` 的调用同时写远端跟踪 ref 和锚点，提交之前不是 `Pushed`。
- [ ] **Step 4: 跑测试，确认通过**

Run: `cargo test -p strata-publish --test push`
Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add crates/strata-publish/src/push.rs crates/strata-publish/tests/push.rs
git commit -m "feat(publish): commit, push, and unknown"
```

### Task 5: 发布后 rebase、assign 与 diff

**Files:**
- Create: `crates/strata-publish/src/rebase.rs`
- Test: `crates/strata-publish/tests/rebase.rs`

**Interfaces:**
- Consumes: `deps::key_of`、`propose`、`is_input`、`observe_main`；`session::move_workspace`、`ensure_base_for`；`overlay::rebase`
- Produces: `rebase_session`、`assign`、`diff_between`、`RebaseReport`

- [ ] **Step 1: 写失败的测试**：`post_publish_rebase_drops_published_paths`、`later_edits_survive_rebase`、`rebase_waits_when_deps_must_change`、`landed_draft_promoted_under_repo_lock`、`partial_input_publish_does_not_promote`、`first_lander_keeps_exact_tree`、`open_files_does_not_fail_a_landed_publish`、`observe_failed_is_a_warning`、`publish_does_not_build_while_holding_repo_lock`、`failed_publish_keeps_overlay`、`rebase_failure_still_reports_the_commit`、`assign_names_resolver_and_does_not_push`、`diff_between_previews_both_sides`
- [ ] **Step 2: 跑测试，确认失败**

Run: `cargo test -p strata-publish --test rebase`
Expected: FAIL（函数未定义）

- [ ] **Step 3: 写让测试通过的最少实现**：§5.7、§5.8、§5.9。`ensure` 在锁外。`propose` 在锁里。
- [ ] **Step 4: 跑测试，确认通过**

Run: `cargo test -p strata-publish --test rebase`
Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add crates/strata-publish/src/rebase.rs crates/strata-publish/tests/rebase.rs
git commit -m "feat(publish): rebase, assign, and diff"
```

### Task 6: 并发

**Files:**
- Test: `crates/strata-publish/tests/concurrent.rs`

**Interfaces:**
- Consumes: Task 1–5 的入口 `publish`
- Produces: 无新签名

- [ ] **Step 1: 写失败的测试**：`disjoint_concurrent_publishes_all_land`、`conflict_already_landed_stops_the_group`、`concurrent_publish_matches_serial_oracle`
- [ ] **Step 2: 跑测试，确认失败**

Run: `cargo test -p strata-publish --test concurrent`
Expected: FAIL（锁还没把两次发布串起来时，同路径的两次会同时写链）

- [ ] **Step 3: 写让测试通过的最少实现**：§5.1 的持锁范围。合并与比较并交换在同一段锁里，只合并一次。
- [ ] **Step 4: 跑测试，确认通过**

Run: `cargo test -p strata-publish --test concurrent`
Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add crates/strata-publish/tests/concurrent.rs crates/strata-publish/src/lib.rs
git commit -m "feat(publish): one merge under the repo lock"
```

## 9. 构建者决定记录

| 决定 | 选择 | 理由 | 日期 |
| --- | --- | --- | --- |
| D1 `merge_base` 的形状 | 薄包装。只在 `Leads` 时返回链顶，其余返回 origin 的 tip。没 fetch → `NoSuchBranch` | 计划要这个名字。判定只有 deps 一份，两份会在锚上分叉 | 2026-10-23 |
| D2 不自动重放回退或分叉的链 | `InvalidInput`，`chain_rewound` / `chain_diverged`。显式命令归 T14 | 自动重放会把被人拿掉的提交推回去。裁定把「是否自动」交给 T10 | 2026-10-23 |
| D2a 不要确认的仓库，`push` 无头重放分叉的链 [实现时补的决定] | daemon `push`（resolve.rs `push_replaying`）：仓库钉住的 `confirm` 为假时先 fetch；`Leads` 照常推；`Diverged`（锚点仍在 origin 上）把未推的 `a..c` 逐个 `replay_commits` 接到 o 上，任何一个接不上 → `Conflict`（`replay_conflict`，`detail.commit` / `origin` / `chain`），不写 ref、不推；接上了先用本仓库按新 tree 的输入找到的 sealed 依赖集重跑检查（没 sealed → `InvalidInput` `replay_deps_unsealed`，锁里不安装；检查失败 → `CheckFailed`），再一次事务挪链与锚点，再经原来记录的、钉住 URL 的 `push_to` 推一次快进，不强推、不重试；最后把头在被重放提交上的会话按 §5.8 rebase 到对应副本。`Rewound` 仍 `chain_rewound`；要确认的仓库走原路径，分叉是 `NoCommit`，`chain` 仍归人 | D2 怕的是把人拿掉的提交推回去，那是 `Rewound`；`Diverged` 时人没拿掉任何东西，只是别人在 origin 上加了提交，重放只接未推的部分，冲突就停。要确认的仓库每次推送本来就有人在场，交给 `chain`。放在 `push` 而不是给 `chain` 开无头入口：代理本来就跑 `push`，`chain` 仍守 cli D18，重放还会重跑检查。（2026-10-26，peilin：staff-api `config relax` 之后无头推送被 non-ff 拒） | 2026-10-26 |
| D21 发布自己补检查要的兄弟 [实现时补的决定] | `RepoConfig.check_siblings` 列出检查要在 `../<名字>` 找到的 repo（admin：admin-shared、admin-time-off；tool：另加 hr-*、quick-start；front 无）。布局会话 L 里有的用 L 的钉；没有的，发布在锁外取它此刻的 main tip（兄弟自己的锁里 fetch + 前移锚点 + main_tip，放锁后 `ensure_base` / `observe_main`），建目录前 `place` 再核对，克隆进布局根。补不上 → `InvalidInput siblings_missing`，`fix` = `git-strata add --session <L> --repo …`，每项 `next` 写具体出路；`Busy` / `Unknown` 原样返回带 `detail.sibling`；L 所钉的基线不在 → `Corrupt`。D2a 的无头重放同样补（`session` 为 null，`fix` 是重试 push）：`push` 有 `checks` 与 `check_siblings` 时总是先 prepare（`Busy` / `Unknown` 挡住这次 push），具名缺失只在真的要重放时才拒绝；重放现场的清理改成 rooted 且检查结果：没删干净 → `Unknown`（`reason = "cleanup"`、`detail.scene`；推成功的保留 `detail.push`，失败的保留 `detail.cause`），与发布第 9 步删布局根的规则一致 | D51 的瘦会话（如 `new --repo admin --repo staff-api`）发布 admin 时 `../admin-shared` 不在，`dev-link.sh` 什么都没链上，`tsc` 报误导的错（Inter 的 `CheckFailed`）。依赖写在 shell 脚本里，解析脚本太脆，所以显式配置。main tip 等于 `add --repo S` 此刻会钉的那份。gc 竞争靠「失败干净、重试」而不是再加一把锁的嵌套。（2026-10-28，peilin 批准 (a)+(b)） | 2026-10-28 |
| D3 零条检查 | 成功，并写出 `checks_ran: 0` | config.md 把这件事交给本文。静默跳过会让人以为检查跑过了 | 2026-10-23 |
| D4 staging 的位置 | 最小 `SessionId` 的会话根下，`.strata-publish-<repo>-<release-id>/`。仓库在其中的 `<repo>/`，兄弟是所钉基线的克隆，不是活的工作区 | 草稿要求会话根、真实目录、兄弟布局。多会话组没有唯一的根，取最小 id。克隆兄弟是为了检查的 `../` 不写进活的工作区 | 2026-10-23 |
| D5 hunk 文本上限 | 4096 字节，UTF-8 字符边界。超限的带 `truncated`，同冲突里的小 hunk 保持原文 | 裁定要求本文定上限。3d 的那一行要求小 hunk 精确 | 2026-10-23 |
| D18 推到给定地址（review-4 F1） | [实现时补的决定] 新增 `push_to`，可带调用方解析好的推送地址；发布流程自己的推送不变（仍由 gitio 读） | daemon 的单独 push 要推到它记进现场的地址，记录与实际目的地才一致 | 2026-10-24 |
| D12 导出在锁里 | `export_tree` 的对象是锁里刚读到的 B，在同一段锁里导出再合并。导出在凭据闸门和内存冲突判定之后 | 锁外导出再合并，会让并发的不相交发布得到 `HeadMoved`，与 3d 的「全部落地」矛盾。闸门之前不建目录 | 2026-10-23 |
| D16 具名拒绝的相位 | 目录已删完、或还没建目录时，返回具名码之前把 `Running` 收成 `Done`，`outcome.stopped` 记下那个码。删不完则行保持 `Unknown`，不收成 `Done`。v0.3.15：写成 commit 对象之前的 `Unknown`（git 离线、超时）按同一规则收，`stopped = "Unknown"` | `publishes` 只允许进 `Done` 或 `Unknown`。留着 `Running`，重启会把一次干净的 `Conflict` 报成不确定。删不完的 gitfile 不能靠收成 `Done` 假装没有 | 2026-10-23 |
| D17 合并基线取锁里的读 | 锁外的计划与锁里的 `publish_chain` 不一致时，用锁里的 B 做这一次合并，不因此 `HeadMoved`。对象已写入之后，对外是 `Unknown`，`HeadMoved` 只在 `detail` 里 | 草稿写「与计划不一致就 `HeadMoved`」。3d 的并发行要求取锁前落地的不相交发布并进这一次合并、全部落地。两处不能同时成立，矩阵行的断言取胜。草稿的「不重新合并、不重试」留在比较并交换失败上 | 2026-10-23 |
| D19 拒绝收行、Unknown 对账（review P0-2） | 推送被远端明确拒绝时行收成 `Done`（`stopped = "PushRefused"`）；`Unknown` 行对远端对账，结果得到证明就收成 `Done`（`reconciled`，§6） | 原来拒绝也记成 `Unknown`，而 `Unknown` 没有出口，repo 永远 `Busy publish_unknown`。拒绝时远端没收、本地链留着，结果是确定的。对账起初只认"远端已含这个 commit"。v0.3.15 起也认重放出的副本，以及"origin 和链都没有它"：前者的 commit 被重放换掉，后者从没上链或被人丢弃，原来都永远对不上，repo 一直 `Busy`。其余仍留 `Unknown`。否决：自动重推（重放）；提供"手工清行"命令（会把未知当成已知） | 2026-10-27 |
| D20 确认绑定推送 URL（review P1-15） | `PushDeploy` 带 `url`（弹框前读的 origin 推送 URL，弹框文字显示它）。repo 锁里的闸门再读一次 origin 推送 URL，与凭据不同 → `NotConfirmed`（`remote_changed`），不暂存、不推；相同则推到凭据里的那个 URL。URL 里的用户信息在弹框、cli、错误 detail 与 store 记录里都写成 `***` | 原来凭据只有 repo 与分支：弹框之后改了 `remote.origin.pushurl`（或 `url`），人批准的推送会去一个没见过的远端 | 2026-10-27 |

草稿里的 D1、D2、D3 保持原选择。D11（两次 `update_ref`，失败的那次靠下一次前移补上）撤回：它覆盖了「链与锚点同一次 ref 事务」的裁定。上游要求在 §2 第 3 条。

### rm-followups（2026-10-29，[实现时补的决定]，design: git-strata-review-notes/rm-followups/design.md r10）

自动移动因冲突推迟时，预览与实际移动共用 `conflict_detail`。回复保留
`detail.count` 和前 20 个 `detail.paths`。超过 20 个路径时还附带完整路径集合的
`paths_hash`，让 Stop hook 能识别未列出的路径变化。重试间隔不变。

T2 的 `catch_up_with_preview` 在登记或更新目标并释放仓库锁后、尝试移动前，
把 `PreparedMain` 交给 daemon。只读预览复用这轮已有的导出目录，按需为
同一目标生成一次 manifest，不创建基线、不写检查点。用旧树和目标树的 Git
条目比对会话的 tracked 修改，重命名两端都算，排除未跟踪文件。工作区空闲时，
用目标树的 `.strata/lww`、`PreviewBlobs` 和 `rebase_conflicts` 检查交集。
只有 `merge3` 返回冲突文本块的路径才算重叠。二进制、超限、删除与类型冲突
仍由移动时的检查处理。预览不更改任何移动条件或退避计时。

- **`MovePolicy::{Explicit, Auto, Agent}`**：`after_publish`、`rebase_replayed` 与 daemon 的追赶走 `Auto`；rollout 与显式 move 仍是 `Explicit`。`Auto` 的门：G0 状态；G1 整个工作区根的 `open_files`；G2 按 ActivityScope 的元数据遍历（跳过依赖目录与移动会改名带走的种子缓存，后者只看最上面几层，见 session.md “Seed caches change trees by rename”；保留 tracked 文件与嵌套 seed cache），`quiet_secs` 内有写或扫描中变了 → 推迟；G3 `rebase_preview`（`PreviewBlobs`，不写 store），非 regenerable 的冲突 → 推迟；G4 在锁里：从 BeforeRollout checkpoint 重算冲突、`begin_move` 同一事务写 `move_activity` 基线、第 14 步再走一遍 G2 与 `open_files_many`（`Busy` + `auto_deferred` → `Deferred`）、交换后 Phase F 发现迟到的写就写通知并保留旧树。任何门不过都是 `RebaseReport::Deferred{reason, detail, proposal}`，从不强挪。
- **C2**：`deps_changed = "move_source"`（缺省）且新依赖键不同时，先在锁里记下依赖提案（提升的草稿，否则 Main old→n；目标 commit 不是主干的 tip 时同 §5.8 第 4 步，不登记），再只把源码挪到（发布的树，旧依赖集），不安装、不预热；`Moved{deps_pending}`，发布报告 JSON 带漂移提示。`wait` = 原来的 `Waiting`。
- **`rebase_pending`**（pending.rs）：`record_publish` 事务里写计划（planned_*），`commit_into` 成功后在仓库锁里提升；按可达性解决（含提交后失败的 `publish_unfinished`）；daemon 启动与 replay 开始时在仓库锁里重建；推迟以 `UPDATE … WHERE rev` 更新；`finish_move` 事务里消费。追赶 `catch_up`：每仓库不等锁，退避 quiet·2^(k−1)，封顶 30 min；请求在等的移动（下文的 `needed`）每次只等一个 quiet，不加倍，理由是 `conflicts` 时除外；过期的目标 `discard_pending_target`；运行中的发布 → `busy`。每一行由 `Pace::turn` 带着让路标志执行，给谁让路由它按这一行的 `first_at` 与 `needed` 决定（`needed`：`source` 是 `replay`，而且工作区所在的 commit 不在发布目标也不在 main 上，`publish` 与 `sync` 在它移动之前都会拒绝）：尝试前标志已举起就不尝试，移动在换入之前遇到它就撤回，标志举起后才推迟、或推迟是因为有请求占着锁或正在发布这个会话，也一样；要让路的移动不再开始建造基线，已开始的建造会做完。结果都是 `CatchUp::Yielded`，行原样保留，不计尝试，也不退避（daemon.md “Catch-up gives way to user work”）。没有人在用的会话（`Pace::in_use` 为假）不跟随 main，即 `source` 为 `main` 的行不尝试移动：结果是 `CatchUp::Idle`，这些行一次写成理由 `session_idle`、零次尝试；理由是 `conflicts` 的行不改，过期的目标照样丢弃。会话自己的发布和 replay 的副本（`publish`、`replay`）不论有没有人在用都照常移动（daemon.md “Sessions that nobody uses”）。
- **旧树保留**（old_tree.rs `collect_old_tree`）：有通知或缺基线 → 保留；被持有则重置计数；两次相隔 Q 的干净检查才退役；保留的 Auto 旧树重新排队。

### Main-sync and O7

Main-sync upstream reporting is daemon enrichment: after `publish_bound` returns and the whole
publishing group's post-publish rebase has run, the reply adds `upstream` keyed by each original
session id (including rerun/already-published batches). Enrichment failure cannot change the
publish result. The CLI preserves the field while retaining its existing push outcome/error rules.
Default-branch fetches in publish, unknown-publish reconciliation and sibling preparation record
fetch success/failure in `repo_fetch`; publishing a split branch does not claim default-branch freshness.


`MovePolicy::Agent` uses `walk_activity` rather than the Auto quiet-window /
whole-workspace-holder gates and dispatches to `move_workspace_agent`.
The sync daemon handler owns dependency preparation and report-bound
resolution; ordinary publish rebases remain Auto.

Before merging a release group's paths, `stage::plan` intersects each
batch's selected changes (including rename sources) with that session's
workspace conflicts. Any intersection returns `Conflict`,
`detail.reason = "move_conflict"`, `paths`, per-session conflicts, and fix
`cd ~ && git-strata sync --session S --repo R --resolved PATH` (or `--keep PATH`, naming each conflict's session and repo), with the
report's `--target … --generation …` when the named paths belong to its saved report. Neither LWW
nor a new checkpoint acknowledges these conflicts. Publishing other paths
remains allowed. Legacy-only requests (all named paths in `ws.conflicts`, none
in the saved report) can be acknowledged without target/generation through
`Store::clear_conflicts`, even behind/diverged or with a separate saved report.
That report is preserved and the acknowledgement does not move the workspace.
Non-following repos also support named acknowledgements. A bound request mixing
legacy-only and report paths returns `resolved_unrelated`; use two calls.

This guard includes `retained_generated` paths even after the generator
rewrites them. Verify the regenerated output against the current base and
acknowledge it before publishing. A fresh checkpoint leaves the guard intact.

### Main-sync: T4 reconcile and C3 dependency moves

`main_follow` runs after new/add, publish's group rebase, standalone push,
chain resolution and check-sibling fetches, and after reconstruction in every
T2 pass. Split-branch repos are excluded. Only Active, tracked, healthy
workspaces without an unresolved scene or open move intent are enrolled.
A behind workspace gets a `source=main` target; an ahead or diverged workspace
is left alone. A resolved move's retained scene JSON is audit history only
when its latest intent is Done, Abandoned or Refused.

Committed main/publish targets advance only to strict descendants; unfinished
or unpushed publish targets stay put. Retargeting refreshes `from_tree` and
`from_deps`, clears `to_deps`, and preserves open-files/recent-writes/conflicts
backoff. A row that waits for its session to be used (`session_idle`) goes on
waiting, whatever its target. Keys are shared per immutable tree within each
pass and recomputed with the current toolchain/install identity on the next
pass. Exports and keys
are prepared outside the repo lock; the locked reconcile rechecks the tip and
uses `observe_main_locked`. No locked helper acquires the repo lock again.
The pending rows of all sessions are written at once, with
`Store::change_pending`, after each session has been looked at. When one of them
fails, the changes for those before it are written and the error is returned.

For a blocking conflict, T2 compares the last projection's inputs outside
the locks. A new target alone leaves the timer intact. A change to a
blocking path in the session or on main allows a retry on the first idle
pass. Open files and the quiet window still apply. A timed attempt deferred
by either activity check carries the previous conflict inputs forward.
Each new conflict replaces those inputs and increments the attempt count.
Missing or unreadable inputs leave the normal schedule in effect. Every
attempt still checks the pending revision, reachability and move gates.

In an effective `sync.deps=apply` repo, T4 also enrolls `(main tree, old deps)`
residue with `to_deps=key(tree)`, even after a proposal settled or an earlier
observation failed. Changed identities get a new owning Pending proposal.
OwnChange/Drift and terminal unsealed installs have no deps-only row. An
unsealed deps-only target records its proposal and defers with `installing` or
`waiting_install` and normal backoff; it never takes C2 or reports a no-op move.
`already_based` drops it only once its dependency target is met.

An attempt can be for a commit that main has left. A session with an unresolved
scene keeps its old target, the copy a replay made can lie below the chain's
top, origin can refuse the publish that wrote the commit, and a force-push can
take origin back to before it. The attempt goes through the same gates. When
the known tip differs, it files no proposal for that old commit. Approval and
the proposer's switch both require the tip (`HeadMoved`, `main_moved`).
An unaccepted or partially published change keeps its draft. For inputs proven
to have landed on an ancestor of the tip, a current Pending with the same set
allows promotion directly at the tip. A different set makes that Pending
supersede only the landed draft, preserving the current approval ID. If main
reverted the change and that decision is already Applied, the draft can link
to it only while its head and set still match the main record. The attempt
names the Pending proposal that the session waits for. A deps-only row
defers with `state` and `main_moved`, unless
that proposal is for the set it wants. The next observation of main replaces a
stale Pending of either origin. A change of head alone preserves the proposer
when the target set is unchanged (deps.md §5.9).

One combination does not catch up by itself. With `sync.deps = "apply"` and
`deps_changed = "wait"`, take a target that stays put (unfinished, unpushed or a
replay's copy). Once main has gone on to another deps set, nothing installs the
target's own set. If nobody had installed it before, the session stays on its old
base until it runs `git-strata sync`, which goes to main's tip, or until somebody
approves the tip's proposal. Neither works for a session whose commit a push replaced:
both refuse to leave a commit that is not on main. There a person approves a
`sync --accept-diverged` (`pending::replay_fix`).

C3 precedes C2: Auto + apply + a sealed target + the rollout classifier's
OwnChange/Drift checks moves the full `(tree, new deps)` through G0–G4.
`base_for` builds that actual target before the gates, with T2's no-wait lock
behavior; no temporary `(tree, old deps)` base is built to discover the key.
Draft promotion/proposal bookkeeping remains intact. Unsealed source targets
keep C2/wait behavior; apply-mode Auto does not prewarm on the T2 thread.
After C3 and during T2, `settle_auto` requires a sealed target. A tracked
workspace still on another set counts if its commit is in the history of the
target or the proposal's `from_head`. After a rewrite, a committed publish or
replay move from the current base into the target history also counts.
An unreadable history or move record keeps the proposal open. A parked local
base outside both histories with no such move stays out of the rollout.
Unknown and Creating sessions count. Removed sessions and forks do not.
In apply mode `auto_applied` records the decision and its audit together.
In confirm mode only an empty rollout settles automatically.

### R2 messages and base gate

`publish` and `publish_plan` accept optional `message` and `message_for` only
when the daemon advertises `publish.message`. Paragraphs from repeated flags
are joined; per-repo text wins. Text rejects empty subjects, over 64 KiB, C0
controls except newline/tab, and reserved trailer keys after case/whitespace
normalization; reserved-key errors identify the offending `detail.line` and
one-based `detail.line_number`. Fully trailer-shaped user final paragraphs join
the generated `sessions`, `paths`, `Strata-Publish` block; mixed prose stays separate. Paths
count the B-to-final-staged-tree diff. Recovery uses the exact publish trailer,
falling back to a legacy subject only when that trailer is absent.

Without flags, the latest distinct manual checkpoint subject per session is
joined in batch order (100 characters, word boundary, ellipsis). The body lists
the window's manual subjects. A checkpoint that a snapshot recorded
(`CheckpointReason::snapshot_id`) names no work and is skipped. A prior closed row consumes its checkpoint window
when its commit is known from outcome.commit or recovered from an applied
ref-audit update, including an Unknown row with NULL outcome after startup.
Preview and execution share this recovery; preview does not rewrite the row.
Pre-commit stopped rows do not consume messages. The body is bounded so generated
checkpoint messages including trailers fit 60 KiB. The
chosen text is inserted immutably in v6 before publish starts; legacy is NULL.
The plan has additive `subjects[repo]` and replies identify `message_source`.

At step 3, under the repo lock and before staging, every batch's current
workspace head must be an ancestor of B **or** main_tip. Its checkpoint baseline
tree must equal tree_of(ws.head); deps-only switches and equal-tree commits
pass. A changed tree returns `HeadMoved baseline_moved` with a literal rerun
command. An unacceptable head returns `InvalidInput base_not_on_main`, capped
base-only history, and a human hand-off. If a push replaced that head, nobody has to
recover anything and the fix is another one (`pending::replay_fix`): to wait for the
daemon's move to the copy, to push the copy first if the repo pushes and origin does not
have it, or to have a person approve a `sync --accept-diverged` where the daemon cannot
make that move (daemon.md, "Catch-up gives way to user work"). Plan
and full-group preflight run this gate before any per-repo Touch ID prompt; the
locked gate rechecks after fetch.
B may be a leading publish-chain top, including split publish branches.

Cold/stale-ref preflight: before inserting an intent row, a missing B or a
cached base_not_on_main result refreshes the configured main and publish
tracking refs under the repo lock, then rechecks. The daemon plan does the same
cache fill with a zero-wait lock. Only object/private tracking caches change;
no publish, anchor, workspace or store mutation is performed by the plan.

### new-lock: the old-tree guard of `rebase_session` (2026-11-25)

The old-tree check now runs on a lock-free worker (session.md, new-lock section)
that may hold a session's queue place briefly and its repo lock for the final
comparison. A rebase must not race it, so `rebase_session` takes the session
crate's old-tree guard of every batch session before their queue places:

- A foreground rebase (locks that wait) takes the blocking guard
  (`Sessions::old_tree_guard(sessions, None)`): a claim in flight is stopped or
  routed to its non-retiring exit and the rebase starts once none is in flight.
  The guard is held for the whole rebase loop.
- T2's try-only rebase never stops or waits for the worker: if a claim of a batch
  session is in flight (`Sessions::old_tree_claim_in_flight`) it refuses with
  `Busy`, `detail = {reason: "lock_wait", lock: {session}, holder: "old_tree",
  holder_session}`, and is deferred exactly like a rebase behind a busy queue
  place.

### Strict publish plans

`publish --prepare` fixes a publish so a person can review it, and
`publish --plan <ID>` delivers that and nothing else. The module is `strict`; the
stored shape is `PublishPlan` ([types.md](../types.md), "Publish plans"). `publish`,
`publish_bound` and `publish_with_messages` behave as before: a run of a plan is
the same flow of §5.2 with a `strict::Run`, which adds checks and takes none away.
The confirmation of §5.6 in particular is asked for as ever. A plan is no token.

[Strict flows](flow.md#strict-publish-flows) use the same plans. A runner
exports `PlanRepo.tree` for tests and review and compares it against
`target.base_tree`. An approval is local to that run, round, scope and
export. The daemon still verifies source, settings, target, staging and
claims on execution. A source fix starts a new plan with new test evidence.

For a repo with checks I pin the `seed_files` setting in `PlanRepo.rules`.
I distinguish default candidates (`null`) from an explicit list, including
an empty list. A changed setting expires the plan. I read the current
files only for the checks and store no seed contents in the plan.
For an older plan without that rule I keep the original unseeded checks.

**`strict::prepare(ctx, ask)`** pins one repo and returns a `PlanRepo`:

1. With no lock held: `validate_commands`, the check siblings (D21, a missing one
   refuses), and the reconciliation of the repo's `Unknown` rows.
2. With the queue places of the batch sessions and the repo lock: no open publish
   (§6), a fetch, B by D17, the base gate and the merge of §5.3. The candidate is
   the tree that `stage::build` would commit. It is built in
   `store/tmp/<plan>-<repo>`, which is removed again.
3. Still under the locks, every workspace is scanned and compared with the
   checkpoints the plan names. A file that changed in between is `Busy`,
   `workspace_changing`, with `session`, `repo` and `paths`.

By default it writes no publish row or commit, pushes nothing and runs no
checks. What stays are git objects that nothing refers to and the private
tracking ref the fetch moved. Refusals are the ones an ordinary publish gives
(`NoMatch`, `Conflict`, `NoCommit`, `base_not_on_main`, …).

**A run** compares every pinned fact twice. `strict::verify` does it before anyone
is asked to confirm. `Run::hold` does it again after the fetch and before staging,
with the repo lock and the queue place of every session the plan names in the repo;
`Run::hold_candidate` compares the staged tree before the repo's `checks` start. The
first difference refuses the run. Nothing is committed or pushed, the row (when
there is one) closes `Done` with the refusal in `outcome.refused`, and `detail.fix`
is the `publish --prepare` command that asks for the repos still open. A run never
makes a new plan by itself. `outcome.plan` of every row a run closed is the plan's
id.

`strict::inspect` finds the same differences from what is here, for
`publish status`: no lock, no fetch, nothing built, and one finding does not hide
the next. Origin may have moved since, so only a run gives the final answer.

| `code`, `detail.reason` | `detail.why` | The run found |
| --- | --- | --- |
| `HeadMoved`, `plan_target_moved` | | B is another commit than the plan's, or origin's branch no longer contains the commit it stood at (`branch`, `planned`, `now`, `planned_origin`, `now_origin`) |
| `Drift`, `plan_expired` | `ttl` | the plan is past `expires` |
| | `config_changed` | a setting that decides the run is another one (`fields`: `key`, `planned`, `now`) |
| | `source_changed` | a selected path does something else, or something new is under a selector (`session`, `count`, the first 20 `paths`) |
| | `session_removed` | the session or its workspace of the repo is gone |
| | `landed_commit_gone` | in a repo that gets no commit: the commit that holds a landed selector is on neither the chain nor origin any more (`session`, `publish`, `commit`, `count`, `paths`) |
| | `check_sibling_moved` | a repo of `check_siblings` is at another version (`sibling`, `planned`, `now`) |
| | `group_candidate_moved` | a resume found that an already delivered participant's current publish tip no longer has the checked tree, or that the commit was dropped |
| | `candidate_mismatch` | staging gave another tree than the reviewed one (`planned`, `now`); the layout is removed |

Every one of them carries `plan`, `repo` and `fix`. The base gate applies to a run as
well (`base_not_on_main`): to the commits the pinned checkpoints were made on, and to
the ones the workspaces stand on by now. The move after the publish would otherwise
take a workspace off a commit that left main, with what only that commit holds.

- **Same source means same effect.** A workspace is compared by what each path
  holds: git mode and content, or nothing. Checkpoint numbers, times, how a rename
  is paired and paths nobody selected do not count, so a newer checkpoint of the
  same content changes nothing. The scan only decides whether the run may go on.
  The commit is staged from the plan's checkpoints, never from the workspace.
- **A move is no edit.** The daemon moves an idle workspace onto a newer main by
  itself, so the base a workspace stands on is not held. A path that main left
  alone between the two bases must hold what was pinned. Where main changed the
  path too, the workspace must hold the pinned content or the candidate's. An edit
  after the move is `source_changed`, as one before it is. Three moves read as an
  edit too, and a new plan holds: two sessions of the plan and main changed one file;
  main changed a file with a checkout conversion whose mode the session changed; main
  now ignores a selected new file.
- **The settings** are `default_branch`, `publish.branch`, `publish.push`, whether
  a push needs a human, `checks`, `check_siblings`, `install`, `install_inputs`,
  `deps_dirs`, and origin's push URL without its credentials. `publish.auto_close`
  is not one: it decides nothing about the commit.
- **One advance is legal.** When a repo of the plan has its commit, a later repo
  whose checks read it may find the tree that the plan put there. `Run::done`
  names the repos with a commit. Any other version is `check_sibling_moved`, also
  when the daemon moved the layout session's own copy of the sibling onto a newer
  main: the checks read the base of that copy.
- **What had landed is held too.** `PublishPlan.landed` lists the selectors that
  need no commit. New content under one of them is `source_changed`, although no
  batch names it. Once the workspace stands on a main that has the content, the
  path is no change of the session any more, and that is no difference.
  `strict::landed` tells whether the proof still holds: the commit, or the copy a
  replay made of it, is on the chain or at origin.
- **Only `check_siblings` are pinned** of what stands beside the repo during its
  checks. Staging also lays out the session's other repos (§5.2 step 4). They are not
  part of the plan, and the tree that is committed does not depend on them.

[实现时补的决定] A plan pins the deps set of a check sibling with its tree, because
the checks read both. A plan therefore expires when a sibling only got new
dependencies.

### Group validation

For `publish --prepare --validate-group` I use two passes. First,
`strict::prepare_for_group` builds every final candidate with the usual
merge, selection and source checks. It defers D21 until all participants
are known. Then `strict::group::validate` runs outside the session queues
and repo locks, before the daemon records the plan.

1. Every participant supplies `PlanRepo.tree`, even if another participant
   names it in `check_siblings`. For other names required by `checks` or
   `group_checks`, look in the contributing sessions for a pinned base.
   Different pins for the same name refuse with `Drift` /
   `group_sibling_conflict`. With no pin, use D21's main-tip fill under
   that sibling's own lock. Record the source, tree and dependency set.
2. Export those exact trees side by side in a new private directory under
   `store/tmp`. Each participant gets a private staging index checked
   against its candidate tree. No workspace or unselected overlay is copied.
   Read-only siblings supply inputs and run no commands of their own.
3. Resolve each export's install inputs, platform, toolchain and installation
   settings through `strata_deps::facts_of`. Clone only the matching sealed
   set, even if the session uses a different one. For a read-only pin the
   set must match its base. A missing seal, changed key, unknown toolchain
   or pending matching proposal under `sync.deps = "confirm"` stops the
   preflight with `Drift` / `group_deps_unavailable`. No candidate install,
   switch or approval is implicit. D21 may still build a missing main base.
4. Run each participant's mandatory `checks` followed by its `group_checks`,
   in plan order with the §5.5 command rules and private temporary directory.
   The checks can read `../<repo>`. The daemon verifies exported files and
   install-input hashes after each command, including new members of
   install-input directories. A failed command, changed input or dependency mismatch
   stops before any publish claim. Rooted cleanup runs on success and
   refusal, with `Unknown` / `cleanup` if removal fails.
5. Store evidence only for a successful preflight. The settings include
   `validate_group` and `group_checks` so a downgrade cannot silently
   execute the plan without group validation. Execution checks the pins and
   repeats the preflight for open repos before the first confirmation and
   commit. A resumed run verifies the current publish tips of delivered
   repos against their checked trees and skips their commands.
   Normal mandatory checks still run at each
   commit, with the same combined siblings and sealed dependencies.

The report describes the final combination. `rollout_order: "unverified"`
means that a sequential deployment can expose an untested intermediate
combination. A later confirmation, concurrent change, check or push can
still stop a run after an earlier repo committed. Existing claim recovery
applies. A status read reports preparation evidence and reruns no checks.

**File groups.** For every publish with configured `file_groups`, I compare
each group of exact paths to the merged, filtered Git diff against B.
Deletion, mode changes and both ends of a rename count. If only part of
a group changes, `InvalidInput` / `file_group_incomplete` reports
`groups[].{index,selected,missing}`. Review and select the counterparts
explicitly. This adds no selectors or generator and leaves the ordinary
`.strata/lww`, `type_pair` and `retained_generated` gates in place.
Nonempty file groups are pinned as strict plan settings.

Tests cover the layout and selection in `tests/siblings.rs`, the
pre-commit barrier in the daemon's `tests/strict_plan.rs` and negotiation
in the CLI's `tests/publish_plan.rs`.

### Claims

A run of a strict plan claims a repo before it touches git, and writes down every
step (`PlanRepoResult`, [types.md](../types.md) "Publish plans"; the table is in
[store.md](store.md) "Schema v10"). An ordinary publish has no
claim, and nothing here applies to it. The order for one repo:

1. The publish row, its items, the planned rebase and the claim, in one
   transaction; `commit` is `running`. A repo that another run has, or that has
   its commit, is refused with `Busy` `plan_claimed`. A session that went while a
   human was asked is `session_removed` here too, and nothing is written.
2. Staging, the comparison with the reviewed tree, and the checks.
3. `commit_tree`. Then `commit` `done` with the id and with what the chain's ref
   holds (`replaced`), and `ref` `running`. If that cannot be written, no ref moves.
4. The ref transaction and its audit row, then `ref` `done`. If that cannot be
   written, the run ends without a push.
5. `push` `running`. If that cannot be written, nothing is sent. The push and its
   audit row, then `done`, `rejected` with the remote's words, or `unknown`. A repo
   with `push = false` is `not_requested` from the start.
6. `rebase` `running`; the sessions move; then `done`, `waiting` when one stayed
   where it was (the catch-up moves it later), or `unknown` when it failed halfway.
7. The publish row closes. The daemon records `auto_close`.

A step is in the store before git or the remote can see it, so a crash leaves at
most one step to find out about. No step writes over another one's answer: a
rejected or lost push leaves the commit `done`.

**`strict::recover`** finds it out, under the repo lock and without a fetch. It
reads git and writes only to the store, and it leaves a row that is `Running`
alone. Where it finds nothing, the reconciliation of the row (§6) may: that one
reads more of origin, and it alone can prove that a commit did not land.

| Step without an end | Proof | It becomes |
| --- | --- | --- |
| `ref` | the chain or origin's tracking ref contains the commit or a replayed copy of it, or the audit says `applied` | `done` |
| `ref` | the chain's ref still is `replaced`, or the audit says `head_moved` | `not_started`, like `commit`: nothing was delivered, and a run may claim the repo again |
| `push` | the tracking ref of the plan's branch, or of the branch the repo publishes to by now, contains the commit or a replayed copy of it, or the audit says `pushed` | `done` |
| `push` | the audit says `refused` | `rejected` |
| either | §6 closed the row because the commit landed, on whatever branch | `done` |
| `ref` | §6 closed the row because the commit did not land | `not_started`, like `commit` |
| `push` | §6 closed the row because the commit did not land: `git-strata chain --accept-origin` took it off the chain | `rejected`; `push_message` says that neither origin nor the chain has it |
| either | none of these | `unknown`, with all that is known about it |

- A push that was `rejected` or never sent becomes `done` when a later push of the
  repo brings the commit to origin: `git-strata push`, or any publish, whose push
  sends the whole chain.
- The row closes `Done` once `commit`, `ref` and `push` all have an end, with
  `outcome.commit`, `outcome.push` and `outcome.recovered` (the steps).
  `outcome.stopped` is `PushRefused`, `Interrupted` for a commit that was never
  sent, or, for a run that delivered nothing, the code of its error (`Interrupted`
  when it could record none). `ended` stays the time at which the run stopped, as
  in §6: an assignment made since then is not one that this publish ends. For a run
  that died while the daemon lived on, it is the time of the last step it wrote.
  Until all three have an end, the row stays `Unknown` and holds up the repo's next
  publish like any such row (§6). So does the row of a run that wrote no commit and
  could not remove its staging directory, until the directory is gone. A row that
  §6 closed keeps the outcome it got there.
- `recover` is part of each reconciliation of the repo's `Unknown` rows (before a
  publish, after a fetch or a push, and when the daemon starts): it runs first,
  and once more when a row was closed. It also runs after the push of any publish
  and at the end of every run.
- `strict::settle` comes before a plan goes on. Its caller holds the only run of
  the plan, so a row that is still `Running` belongs to a run that died, and it
  becomes `Unknown` first. Origin is asked for the plan's own branch, also when the
  repo publishes to another one by now. When that branch is gone, it is asked for the
  one the repo publishes to. Nothing is sent or done again. An error says that origin
  was not asked (the fetch failed, or the repo lock was taken) and that the claim is
  still open. That origin has no such branch is an answer and no error: the claim ends
  by what else is known, or stays `unknown`.

A plan never makes a second commit for a repo and never sends a push twice. A
commit that did not get to origin goes out with the next push of the repo
(`git-strata push REPO`). `git-strata chain --accept-origin drop` takes it off the
chain with the others. The claim still says that it was delivered, so the plan does
not publish the repo again: whoever drops the commit and wants the change after all
prepares a new plan.

Tests: `tests/strict_claims.rs` with crashes at `seams::FailPoint`, and the rules of
the table in `src/strict/recover.rs`.

### Delivery evidence for project memory

I use the [daemon's read-only check](daemon.md#verifying-strict-delivery-for-project-memory)
after a completed strict round. I require aggregate `done` and check each
claim against its pinned batches, publish ID and closed `Done` row. I match
the plan, repository and commit and require finished commit and ref steps.
If the row includes recovered steps, I check their delivery fields against
the recorded outcome. I treat rebase and auto-close separately.

| What I record | Proof I require |
| --- | --- |
| `committed` | The plan pinned `publish.push = false`, the push step is `not_requested`, the row records no push, and the commit or its replay survives on a local chain or at origin. A later push leaves this observation local. |
| `pushed` | The plan requested a push, progress is `pushed`, and the claim and row confirm `Pushed`, or I can verify a later landing as described below. |

After a refusal or an interrupted run that never sent its push, the claim
can advance while the original row stays unchanged. Even with a `done`
claim I require `handlers::refresh_refused` to find the commit or a
recorded replay on the local origin tracking ref. I make no claim about
the original attempt, who sent the change or deployment.

For each already-landed selector I also match the previous publish's
session, repository, commit and push evidence. I require a changed file in
that row under both the landed selector and a selector of the original
batch. The two checkpoints can differ. I check Git once per earlier
publish even if it covers several paths.

I withhold the entire observation for an unresolved refusal, an unsent
or dropped commit, or any partial, running, unknown or contradictory
delivery. I never fetch, reconcile, ask for confirmation, retry delivery
or update a store row.

### Forks

A fork (session.md "Forks") holds work that its parent has not published, and it
keeps the base it was made on. Two rules follow.

- **Nothing is published from a fork.** `gate::check` refuses a group with a
  batch of a fork: `InvalidInput`, reason `fork_candidate`, with `session`,
  `parent` and `snapshot`. The gate runs for the plan, before the confirmation of
  a publish and again under the repo lock, so no prompt is shown and nothing is
  written. There is no override.
- **Nothing automatic moves a fork or its parent.** `main_follow` enrolls no
  session for which `Store::fixed_bases().is_fixed` is true: a fork, or the parent
  of one that can still be merged into it (store.md). A `source=main` row that was there
  before waits (`CatchUp::NotDue`, `FixedBases::holds`) and is due again when there is no
  such fork any more. A move that is on its way when the fork is made does not begin its
  swap: the store refuses it (`Busy` `held_by_forks`), and the row waits from then on. A row
  that asks for what the session has already is dropped, held or not. Two kinds of row are
  not held back: that of the parent's own
  publish, which it asked for, and that of a replay, after which its old commits are
  on no branch any more. The parent then has another base than its forks. A replay
  plans the parent by the commit it is on: `plan_replay` leaves out a row that
  waits, so the parent goes to the copy of that commit and not to the row's target.
  `settle_auto` does not count forks, since no proposal ever moves one.

Tests: `tests/fork_base.rs`; the daemon's `tests/fork.rs` covers the RPCs.

### Checks of a comparison

`Bench` runs the configured checks of a state that nobody publishes (daemon.md "Comparing
forks"). The checks of one repo get a place in which all repos of the state are side by side,
so they find also a repo that the configuration does not name. All of them have their
changes there. (A publish puts the pinned bases of the other repos beside the one it checks,
without what the session changed in them.) Every place is the same directory,
`<root>/sessions/.strata-compare`, and empty at first. So nothing a check derives from its own
path differs between two states, and none sees what those of another repo left behind.

- `place` puts one repo there the way a publish stages it: a clone of its base with the
  sealed dependencies, the changes on top, and a git repository of its own that has them
  staged. When the state has other install inputs than its base, the dependency set that
  is sealed for those takes the place of the one from the base. The result is the set that
  is there now. `None` means that none is sealed; the caller then runs no check that looks at
  this repo. Nothing is ever installed.
- **File times.** Everything in the clone of a base gets the time of this moment, except for
  its `deps_dirs`, and the changes on top are newer still. A clone has the times of its base.
  To a build cache outside of the place, such as cargo's `build.target-dir`, a file would then
  look older than what another state, or an earlier comparison, built from its own version of
  it. So every state is built anew there, which also makes their times comparable.
- `supply` adds the `check_siblings` that the session does not have. `ready_siblings` finds
  them, once for all states: the base of the main tip that is known here. A publish would
  fetch the tip and build its base; here one that is not built is refused (`InvalidInput`
  `siblings_not_built`, with the command that builds it).
- `check` runs every line of `checks`, also after one that failed, with the environment
  and the private `TMPDIR` of a publish check. A `CheckRun` says how the line ended, its
  `seconds` and its `cpu_seconds`, the processor time of the check and of the children it
  waited for. A line runs as a process group and prints to a new file. When that takes more than
  64 MiB on disk its start is given back (`F_PUNCHHOLE`), since only the end is shown. When
  the line ended, took longer than the limit or is stopped, what is left of the group is
  killed. A helper that made itself a daemon is not in the group any more and stays, as after
  a publish. If the next state's checks ask it, it can answer for the state that started it.
  So a check that uses one, such as a build server, should end it.
- Unlike a publish, it does not look whether a check changed tracked files: nothing is
  committed, and the next state gets fresh copies.
- The place goes with the `Bench`, however that ends. `clear` removes what a daemon that was
  killed left there; the next one calls it at start.

Tests: `tests/bench.rs`, and the unit tests in `src/timed.rs`.
