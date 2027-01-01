# gui 模块（设计提案）

**Crate**：`crates/strata-client`（新，从 cli 抽出的纯传输层）＋ `apps/desktop/src-tauri`（新，crate `git-strata-desktop`，lib `strata_desktop_lib`，不在核心 workspace 里）· **前端**：`apps/desktop/`（Next.js 静态导出）· **设计来源**：daemon.md §3–§6、confirm.md §1 §3 §5、cli.md §1 §3、config.md、types.md §8、README「Install and daemon」「Confirmation gate」 · **参照工程**：R2（github.com/dickwu/r2，已确认的技术栈）· **UI 方法**：frontend-design skill

> 状态：提案，未实现。第三版（2026-10-27，r3.9）。第二版（ed7a85a）按 peilin 的回答（t49u）定下 D1–D10；Codex 与 Claude 复核了第二版（review-notes/gui-merged.md），peilin 10:28 回答了四个问题（D11–D14）。本版逐条处理复核结论：每条结论在哪一节落地，见文末「复核对照」表。第三版的确认复核（review-notes/gui-r3-*.md）又提出 4 条阻断与若干小项，已在 r3.1 就地修正；r3.1 的再复核（gui-r3.1-*.md）指出停机栅栏仍有检查与停机之间的空档，r3.2 改为 daemon 内原子封口；r3.2 的再复核（gui-r3.2-*.md）指出封口后的 60 s 自退会被 KeepAlive 拉起一个未封口的新进程、旧 daemon 迁移挡不住已建立的连接，r3.3 改为「封口即退出 + 退出码决定是否拉起」与「旧 daemon 无客户端连接才迁移」，r3.3 的再复核指出「客户端已断开、处理线程还在跑」的请求核验不到，peilin 选 (a)（11:31），r3.4 改为按副本数核验连接线程，并按 peilin 11:32（t51u）把迁移收窄到他本机这一套旧安装，见「复核对照」的 r3 部分。r3.4 的再复核（gui-r3.4-*.md）指出 ⓪ 要求的 `version` 字段旧 daemon 根本没有，另有监听 socket 认法、停机顺序等小项；r3.5 按 peilin 的要求把身份核对改为四项检查，用实录的 `daemon_status` 回答与 lsof 样本（review-notes/r3.5-samples/）改写 ⓪ ②，并吸收 10-27 inter 的 daemon 事故（/tmp/stratad-incident/）：旧 daemon fd 用尽时迁移一律按「核验不了」拒绝，bundle 的 daemon 必须接受数据根下的 `search/`。r3.5 的再复核（gui-r3.5-*.md）两家都无阻断；r3.6 吸收 Claude 的三条非阻断：`status{all:true}` 单独 60 s 超时、超时与 EOF 分开措辞，bootout 前按时钟重算 reconcile 余量，实录样本脱敏后作为测试 fixture 提交（`apps/desktop/src-tauri/tests/fixtures/legacy/`，见其中 README）、改正样本计数，迁移一节的 `v1:` 行号全部改按 c98794f 重新核对。r3.7 按 peilin 13:2x 的决定（t55u「打包可以参考 R2 用 github」，D15）把 P-pack 从「干净的 macOS 虚拟机」改到 GitHub Actions 托管 runner，§6「打包与签名」与 §8.1 P-pack 段改写，工作流与脚本已提交（未推送）。r3.8 记下 P1 前端实现时的取舍（§8.1「P1 实现记录」），设计本身不变。r3.9 按 peilin 14:1x 的决定（D16）定下 Q-cert：签名身份只存在于 GitHub secret，本机不留备份。本文只写设计，不含代码；daemon 侧要加的东西全部列在 §3.4，分期写进 §8.1。

### 决定表

| # | 决定 | 来源 | 落在 |
|---|---|---|---|
| D1 | GUI 是项目主入口：放在本仓库 `apps/desktop`，README 与引导先讲 app；cli 保留，主要给 agent 用 | t49u | §1、§5.6 |
| D2 | 实时看到后端分配（会话、工作区、基线 / 依赖集、克隆、存储）：daemon 新增只读 `watch` 事件流；轮询保留为回退 | t49u | §5.3 |
| D3 | 没有 Apple Developer ID：只做自签名（稳定身份），不公证；引导里写 Gatekeeper 首次打开步骤 | t49u | §6 |
| D4 | daemon 与 cli 打进 `.app`；App 用 `git-stratad --print-plist` 生成用户 LaunchAgent plist，其 `ProgramArguments[0]` 指向 bundle 内的 daemon | 版本升级设计 Q3（取代 D4 原方案） | §5.7 |
| D5 | 界面只用英文 | t49u | §5.2 |
| D6 | 关窗不退出，常驻菜单栏 | t49u | §5.8 |
| D7 | 强调色深青石蓝：浅色 `#2E6F8E`，深色 `#6FB3D2`（对比度 ≥ 4.5:1，§8.2） | 按建议，r3 修正 | §8.2 |
| D8 | 同意新增 daemon 只读方法（清单与分期见 §3.4） | 按建议 | §3.4 |
| D9 | App 标识为 `io.github.dickwu.git-strata`；用户 LaunchAgent 继续用 `com.gwd.git-stratad`。默认数据根与 plist PATH 去个人化 | 版本升级设计 Q3（取代 D9 的 label 变更） | §5.7 |
| ~~D10~~ | ~~gc 需要 Touch ID（`Action::Gc`）~~ —— **撤销**，见 D11 | — | — |
| D11 | **gc 不走 Touch ID**。删掉 `Action::Gc` 和 gc 门；GUI 用普通确认对话框，文案如实说 gc 做什么（每仓库 `gc_repo`，全局 gc 另加 `gc_trash`），并说明 daemon 启动时与每小时 reconcile 时本来就会自动 gc | peilin 10:28 | §5.5 |
| D12 | **推送批准绑定目标 URL**：由 impl/v1 的另一位 worker 在核心 daemon 里实现——门之前解析出实际 push URL，写进计划与 Touch ID 文案，锁内复核，不一致返回 `remote_changed`。GUI 依赖这一点，不自己读 remote | peilin 10:28 | §4 G2、§5.4 |
| D13 | **打包验证作为并行轨道 P-pack**（在哪里跑见 D15），和 UI 工作同时进行：SMAppService.agent + 自签名、TCC 与 Touch ID 框显示的名字、内部二进制的 Gatekeeper / quarantine、plist.rs 回退 | peilin 10:28 | §8.1 |
| D14 | 工期 6–7 周（一人），接受 | peilin 10:28 | §8.1 |
| D15 | **P-pack 用 GitHub Actions 托管 macOS runner，照 R2**，不再需要干净虚拟机；签名用 secret 导入的稳定自签名身份，ad-hoc 只作对照。工作流只手动或 `desktop-pack-v*` tag 触发，不随推送 main 运行；何时上线 CI 由 peilin 定 | peilin 13:2x（t55u） | §6、§8.1 |
| D16 | **签名身份只存 GitHub secret，本机不留备份**。`make-signing-identity.sh` 在临时目录里生成、打印 `gh` 命令，peilin 确认上传后（y/N）覆写并删除本机的 .p12、口令与临时钥匙串，从不碰登录钥匙串与搜索列表。代价：secret 丢了只能换新身份，DR 变，所有用户重新授权一次 | peilin 14:1x | §6、§9 Q-cert |

## 1. 职责与边界

gui 是 git-strata 的**主入口**（D1），给人用的桌面 app：看 daemon 健康与告警、看各会话在各仓库的状态和改动、看后端分配（基线、依赖集、克隆、磁盘）、在需要时批准（发布 / 推送 / 依赖提议 / 丢弃会话 / 放宽配置），以及首次使用的引导、升级与迁移。目标用户是一个开发者，同时看着几个 agent 在 git-strata 会话里干活；他打开窗口要回答的问题只有三个：**谁改了什么、什么在等我、磁盘还够不够**。

- **做**：
  - Tauri v2 外壳；业务在 Rust 侧，经 `strata-client` 调 daemon 的 RPC，JS 只做展示与交互状态。
  - 订阅 daemon 的 `watch`（§5.3），把「某物变了」转成 Tauri 事件；前端据此刷新对应查询。连不上 watch 时按 §5.3 的统一表轮询。
  - 调确认类方法**之前**，把 daemon 给出的计划原样展示出来，并把 `shown` / `plan` / `planned` 原样带回 daemon（§5.4）。计划全部由 daemon 算，GUI 不在本地读 git 或 store（G5）。
  - 首次使用引导、daemon 的安全重启（drain，§5.9）、升级与从旧安装迁移、回滚（§5.7）。
  - 系统通知（daemon 掉线、待批提议、`Unknown` 结果、告警）。
- **不做**：
  - 不弹 LocalAuthentication、不签发也不缓存任何「已确认」状态（确认只在 daemon 的 `Confirmer::require`，confirm I7）。
  - 不打开 `paths.root` 之下和任何仓库工作树里的文件（G5，理由见 §6 TCC）。daemon 不在时不走 cli 的本地只读路径，只显示「daemon 未运行」和启动按钮。
  - 不提供 cli 没有的写操作，不提供「跳过确认」「全部批准」「自动批准被取代的提议」。
  - 不在 JS 里拼 RPC、不在 JS 里判断能否推送。
- **与 cli 的关系**：cli 随 app 分发（bundle 内 `Contents/MacOS/git-strata`，引导里链接进 PATH），主要给 agent 和钩子用。GUI 与 cli 是同一组 RPC 的两个客户端，共用 `strata-client` 的传输层。cli 的 `require_tty` 只是 cli 自己的前置过滤，不是安全边界（confirm.md §1：agent 同 uid，可以直接连 socket）；真正的门在 daemon。
- **design.md 的修订**：design.md §2「不做」里「图形界面。v1 只有 CLI」与 §10 第 5 条「v1 无 GUI」在本版同一提交里改为「v1 先出 CLI；GUI 按 docs/modules/gui.md 在 v1 之后做，daemon 仍是唯一的权威与确认门」。

## 2. 依赖

### 2.1 目录与 workspace 布局

```
git-strata/
├─ Cargo.toml                 # 核心 workspace：members 增加 crates/strata-client；
│                             # exclude 增加 apps/desktop/src-tauri（tauri 不进核心 Cargo.lock、cargo test、clippy）
├─ crates/
│  ├─ strata-client/          # 新：纯传输层与线上数据类型（§3.1），只依赖 strata-types、serde、serde_json
│  ├─ git-strata/             # src/rpc.rs 变成对 strata-client 的 re-export；本地计划读取留在 cli
│  └─ strata-daemon/          # client.rs 在 P0 不动（语义不同，见 §3.1）；P2 起用 strata-client 的数据类型序列化回答
└─ apps/desktop/              # 照 R2 的仓库根布局，挪到 apps/desktop 下
   ├─ package.json            # bun；scripts 与 R2 同名：dev / build / tauri:dev / check / test
   ├─ next.config.ts          # output:'export', distDir:'dist'
   ├─ public/fonts/           # 自托管 woff2 + OFL（R2 规则）
   ├─ src/app/ src/components/ src/lib/ src/stores/ src/hooks/
   └─ src-tauri/              # 自己的 Cargo.lock；path 依赖 ../../../crates/strata-client 与 strata-types
      ├─ Cargo.toml  tauri.conf.json  capabilities/default.json  Info.plist
      ├─ src/{main.rs, lib.rs, commands/, watch.rs, poller.rs, events.rs, tray.rs, lifecycle/, onboarding/}
      └─ LaunchAgents/io.github.dickwu.git-strata.daemon.plist   # 仅当 P-pack 选定 SMAppService 时打包
```

打出来的 bundle：

```
GIT STRATA.app/Contents/
├─ MacOS/git-strata-desktop        # GUI
├─ MacOS/git-stratad               # daemon
├─ MacOS/git-strata                # cli（可选链接到 /opt/homebrew/bin 或 /usr/local/bin）
├─ MacOS/strata-pack-probe          # 打包验证探针
├─ Resources/config.toml          # Set up 的模板
├─ Library/LaunchAgents/io.github.dickwu.git-strata.daemon.plist   # P-pack 探针使用，生产不注册
└─ Info.plist                      # GitStrataStoreSchema 与 GitStrataDowngradeFloor                      # 不设 LSUIElement（窗口模式有 Dock 图标，关窗后切 Accessory，§5.8）
```

三个可执行文件用同一个签名身份签（§6），identifier 分别是 `io.github.dickwu.git-strata`、`…git-strata.daemon`、`…git-strata.cli`。

desktop 放在核心 workspace 之外（`exclude`）的理由：核心的 `cargo test --workspace` / clippy / CI 时间与 Cargo.lock 都不受 tauri 依赖树影响；desktop 只经 path 依赖用 `strata-client` 与 `strata-types`，改动两边仍在编译期同步（desktop 的 CI 单独跑）。

### 2.2 技术栈（照 R2，已定）

| 层 | 选择 | 理由 / 与 R2 的关系 |
|---|---|---|
| 外壳 | Tauri 2.12 | R2 同款 |
| 前端 | Next.js 16 静态导出、React 19、TypeScript | R2 同款；产物是 `dist/` |
| 包管理与测试 | Bun（`bun test`） | R2 规则：只用 Bun；tauri CLI 用 devDependency `@tauri-apps/cli` |
| 组件 | AntD 6 + @ant-design/icons 6 | R2 同款；`App.useApp()` 取 message/notification/modal |
| 样式 | Tailwind 4 + R2 的 CSS 变量 | 共用 R2 的 token 与壳 |
| 状态 | Zustand（UI 状态）、TanStack Query 5（daemon 数据） | R2 同款；Query 不设定时刷新，由 Rust 事件按 §5.3 的失效表触发 refetch |
| 长列表 | react-virtuoso | 会话 × 仓库、文件、检查点 |
| 代码 / diff | Monaco（DiffEditor，只读） | R2 同款 |
| 动效 | framer-motion | 只用在 §8.2 那一处 |
| Rust↔前端 | 普通 `#[tauri::command]` + `generate_handler!`；流式用事件 | R2 同款；不用 tauri-specta，类型两边手写 |
| 插件 | opener、os、notification、updater、process、dialog、**single-instance**；tauri `tray-icon` feature | R2 子集加 notification 与 single-instance；**不要 fs、http 插件**（G5）；SMAppService 经 `objc2-service-management` |

与 R2 的约定差异：命令返回 `Result<T, GuiError>`，`GuiError = { code, message, detail }` 与 cli 信封的 `error` 同形，界面按 `code` 与 `detail.reason` 分支（cli.md：不看 message）。

### 2.3 crate 依赖

- `strata-client` → `strata-types`、`serde`、`serde_json`。**不依赖** store、gitio、deps、session、daemon。types.md §8 在 P0 增加一层：`strata-client` 与 `strata-types` 之上、其余 crate 之下，只依赖第 0 层；daemon、cli、desktop 可以依赖它。
- `git-strata-desktop` → `strata-client`、`strata-types`、`tauri` 与插件、`tokio`，以及 `rustls`（`ring`，供 in-app 下载在绕过插件 `check()` 时安装 rustls CryptoProvider）。菜单栏直接使用已锁定版本的 `objc2`、`objc2-foundation`、`objc2-app-kit`、`objc2-core-graphics`、`block2`；`png` 仅为 dev-dependency（资源比对与预览）。`tauri` 固定在 `~2.13` minor，因为使用 `with_inner_tray_icon`。不依赖 store / session / overlay / confirm / daemon。
- 本地计划读取（cli 的 `show::push_plan`、`confirm.rs` 的 `planned_moves`）**留在 cli**，不进 strata-client；GUI 用 daemon 的计划方法（§3.4）。等 daemon 有了计划方法后 cli 是否也改用，是 cli 自己的事（§9 Q-cli-plan）。

## 3. 公开接口（Rust）

### 3.1 strata-client 的契约

我在解析旧 daemon 的 `CheckFailed` 时，分别对命令、错误消息、启动错误和
输出末尾脱敏。输出达到旧版截断长度时，我先判定首行可能缺少凭据标签，
再对其余行脱敏。清理失败时，我同样处理嵌套在 `detail.cause` 中的检查错误，
并保留外层 `Unknown`。

**纯**：只有线协议、错误映射和数据类型，没有文件系统、没有 store、没有 git。分两步长出来：

**P0（机械抽取，行为零变化）**：把 `crates/git-strata/src/rpc.rs` 原样搬过去，cli 的 `rpc.rs` 改成一行 re-export，cli 其它文件一个字不改（rebase 友好）。

```rust
// crates/strata-client/src/lib.rs —— P0 的全部公开项，与今天 git_strata::rpc 完全相同
pub enum Kind { Read, Write }
pub enum CallError { Down(StrataError), Failed(StrataError) }
impl CallError { pub fn into_error(self) -> StrataError; }
impl From<CallError> for StrataError;
pub fn daemon_down(socket: &Path) -> StrataError;           // Busy, detail.reason = daemon_down
pub fn listening(socket: &Path) -> bool;                    // 只 connect，不发数据
/// 一次连接一个请求；字符串 id 自增并校验；ok → data；StrataError 原样；
/// rpc 层的 UnknownMethod / Failed → InvalidInput，detail.reason = unknown_method / rpc_failed。
/// Write 发出后连接断 → Unknown socket_closed（不重发）；Read → Busy daemon_down。无读超时。
pub fn call(socket: &Path, method: &str, params: Value, kind: Kind) -> Result<Value, CallError>;
```

- `strata_daemon::client`（测试与 daemon 自用，语义不同：写方法 socket 不在 → `Busy daemon_down`，回答丢失 → `Unknown reply_lost`，id 固定为 1）P0 **不动**，避免改 daemon 的测试期望；P2 再决定是否换成 strata-client（§9 Q-daemon-client）。
- 「方法不存在」的判断是 `code == InvalidInput && detail.reason == "unknown_method"`，**不是** `Code::Unsupported`；GUI 的「旧 daemon → 退回轮询 / 功能置灰」按这个判断。

**P2 起（加法）**：

- **回答类型**：GUI 用到的回答结构（`DaemonStatus`、`SessionSummary`、`AllocationInventory`、`PushPlan`、`PublishPlanDetail`、`DiffText`、`ConfigEffective`、`WatchAck`、`Event`）定义在 strata-client，daemon 用同一个类型序列化（serialize 端是 daemon，deserialize 端是 GUI）。新字段一律 `Option` 或带默认值；反序列化忽略未知字段。
- **参数**：参数结构仍在 `strata_daemon::rpc`（`deny_unknown_fields`，types.md 现行规定不动）。strata-client 只提供参数**构造函数**（返回 `Value`），契约测试（§7）在 strata-daemon 的测试里把每个构造函数的输出喂给 daemon 的参数结构解析，保证两边一致。
- **版本**：`daemon_status.api: u32`（缺省视为 0 = 今天的 daemon）。GUI 按 api 开关功能，不靠试错。
- **类型化包装**：`Client { socket }` 上每个方法一个函数，内部就是 `call(..)` + 反序列化。

### 3.2 Tauri 命令（`src-tauri/src/commands/`）

**Current read flights:** `daemon_status`, `deps_list` and `status{all}` share a key only when
parameters are identical. The tray poller may join a flight; a window caller never joins one.
Another window flight still returns `request_in_flight`. Behind a poller flight, the window
waits under one total deadline, discards its result, then starts its own read with a full deadline
(total at most 2×). The Start and Setup probes follow the poller rule: the window polls the same
status meanwhile, and neither read may turn the other away. Single-session status and `du`
keep refuse-on-busy. Request params and `deny_unknown_fields` are unchanged; no new feature is
added to FEATURES, and upstream-derived states require the existing `status.upstream` string.
Each blocking flight records once with its per-key generation, then removes its slot, then
publishes the watch result. Late replies still record; older generations change nothing.
Caller timeout observations are separate from reply generations. Refresh-after-event gates
therefore keep their guarantee that a successful window result began after the event.


一个 RPC 方法对应一个命令，参数只收标识符与 daemon 给过的计划值，不收「已确认」之类的布尔：

| 文件 | 命令 | RPC | 类别 |
|---|---|---|---|
| health.rs | `daemon_status` | daemon_status | 只读 |
| lifecycle/ | `daemon_start`、`daemon_restart`、`daemon_stop`、`drain_set` | 本机 launchctl / SMAppService + `drain` | 见 §5.9 |
| sessions.rs | `sessions_summary`、`session_status`、`session_changes`、`checkpoints` | status（summary / 单会话）、`changes` | 只读 |
| diff.rs | `diff_text` | `diff_text`（session vs base、session vs session） | 只读 |
| storage.rs | `allocations`、`du`、`gc` | `allocations`、du、gc | 只读 / 普通确认的写（D11） |
| deps.rs | `deps_list`、`deps_approve` | 同名（`planned` 绑定，§5.4；Move anyway 另带 `allow_cwd_holders`） | 写，Touch ID |
| publish.rs | `push_plan`、`push`、`publish_prepare`、`publish`、`chain_resolve`、`resolve_move`、`restore` | 同名；`publish_prepare` = checkpoint + 本地组装 batches + publish_plan detail（§5.4；`assign` 只在 Conflict 对话框） | 写，按 pins 需 Touch ID |
| sessions.rs | `rm` | rm（`discard` 时 Touch ID） | 写 |
| config.rs | `config_effective`、`config_relax`、`config_tighten` | `config_effective`、config_relax；tighten 写 config.toml 后走 §5.9 重启 | 写 |
| onboarding/ | `onboarding_state`、`write_initial_config`、`register_agent`、`unregister_agent`、`link_cli`、`migrate_legacy`、`rollback_legacy`、`capture_login_path`、`open_privacy_pane` | 本机，参数全是固定值或经 dialog 选的路径（§4 G3） | 见 §5.6、§5.7 |
| tray.rs | 无命令；托盘菜单只打开主窗口到对应项 | — | — |

写命令是 `async`，内部 `spawn_blocking(client.call(..))`，开始和结束各发一次 `strata://op`。中间进度来自 daemon 的 watch（`op.*`、`confirm.*`），不是 GUI 猜的。

### 3.3 Tauri 事件

| 事件 | 负载 | 来源 |
|---|---|---|
| `strata://link` | `{state: watching / polling / down, since, last_heartbeat}` | watch.rs / poller.rs |
| `strata://invalidate` | `{queries: [QueryKey], reason: event kind / resync / poll}` | §5.3 的失效表 |
| `strata://progress` | `{op, phase, repo?, session?}`（来自 daemon 的 progress 类事件） | watch.rs |
| `strata://op` | `{op_id, method, phase: started / done / failed, result?}` | 写命令 |

前端照 R2 的规矩：先 `listen` 再 `invoke`，组件卸载时取消。

### 3.4 daemon 需要新增或修改的接口（按期）

daemon.md §5 的方法表与「共 21 个方法」那句、`tests/rpc.rs::daemon_md_method_table_matches_rpc` 每期随实现一起改，同一提交里写 daemon.md 增补。下表是全部改动；不在表里的，GUI 不用。

| 期 | 方法 / 改动 | 只读？ | 内容 | 文档增补 |
|---|---|---|---|---|
| P2 | `status` 加参数 `summary: bool`（缺省 false） | 是 | 只读 store：每会话的 ticket、仓库、每仓库 `changes_at_checkpoint{count, checkpoint, at}`（该会话该仓库**最新检查点**的 overlay 条目数——历史值，不含检查点之后的编辑；界面写 "as of last checkpoint, <time>"，不当作当前改动数）、最后检查点、最后活动时间；**不跑** drift / shadow_drift / open_files | daemon.md §5 status 行 |
| P2 | `changes {session, repo}`（新） | 是 | session **当前工作区**相对其基线的改动路径与类型（与 cli `diff` 今天的算法相同，cmds.rs:592 起，读工作区现状，不写检查点）；回答带 `computed_at`；算不了（工作区不可读、跟踪器降级）→ `fresh: false` + `reason`，界面显示 "unknown"，不显示旧数 | 方法表 +1 |
| P2 | `diff_text {session, repo, path, against: base / {session}, max_bytes}`（新） | 是 | 两侧文本或 `binary / missing / too_large / symlink{target}`，各带版本标识；`path` 走 RepoPath 校验 | 方法表 +1 |
| P2 | `allocations {repo?}`（新） | 是 | 基线代（`base_gens`）、依赖集（`deps_sets`）、工作区引用（`workspaces`）、进行中的依赖构建（`deps_attempts`）、数据根所在卷的 free / total（复用 P-b `daemon_status.volume` 的缓存，不在回答时调用文件系统）；大小取 du 缓存（带 `as_of`） | 方法表 +1 |
| P2 | `push_plan {repo}`（新） | 是 | daemon 读出的 chain 顶（= 要传回的 `shown`）、要推的提交（oid + 标题）、分支、**解析后的目标 URL**（D12，来自 impl/v1）、pins 是否要确认、`deploy_on_push`、Touch ID 框将显示的文字 | 方法表 +1；confirm.md §5 文案含 URL |
| P2 | `publish_plan` 加参数 `detail: bool` | 是 | 每仓库要发布的提交、chain 顶、pins、目标 URL、已发布跳过项、`waiting_proposals`、Touch ID 文字 | daemon.md §5 publish_plan 行 |
| P2 | `daemon_status` 加字段 | 是 | `api`、`epoch`、`draining`、`inflight[]`（§5.9）、`pending_prompt`（见下）、`confirm`（仅 `probe: true` 时探测，结果缓存 60 s）；`version`、`pid`、`started` 已由 P-b 提供。P-b 仅用 `daemon_status.activity` feature，不加 `api`，不改变旧 App 的轮询节奏；`activity[]` 用于展示工作，与 drain 的准入请求列表 `inflight[]` 不同 | daemon.md §5 daemon_status 行 |
| P2 | `Confirmer::pending() -> Option<PendingPrompt{action_kind, method, reason_text, started_at}>`（新，在 **strata-confirm** 的 confirmer.rs） | — | 今天的门是 `Mutex<()>`，`prompt_in_progress` 靠 `try_lock`（confirmer.rs:146-158），里面没有框的信息。新增 `Mutex<Option<PendingPrompt>>`：拿到门之后写入，用 guard 的 Drop 在**每条**退出路径清空；只读，不影响门 | confirm.md §3 |
| P2 | `config_effective`（新） | 是 | 三份分开给：**daemon 当前已应用的 catalog** 配置与 pins（`Catalog.source/config/pins`，catalog.rs）、磁盘上现在的 config.toml、待处理的放宽；`revision` = **已应用文本**的哈希（与 `daemon_status.config.hash` 相同），另给 `on_disk_differs: bool`，界面写 "Edited since the config was applied" | 方法表 +1 |
| P3 | `deps_list` 回答里每个提议加 `planned_moves[]` | 是 | daemon 用与锁内复核**同一个函数**算出的移动（今天 cli 在 confirm.rs 本地算）；方法数不变 | daemon.md §5 deps_list 行、types.md PlannedMove |
| P3 | `deps_approve` 加参数 `planned: Option<Vec<PlannedMove>>` | 否 | 与 `shown` 同理：daemon 锁内重算 planned moves，不等 → `NotConfirmed plan_changed` | daemon.md §5 deps_approve 行、types.md PlannedMove |
| P3 | `config_relax` 加参数 `revision: Option<String>` | 否 | 绑定人看过的**已读入**内容（不是磁盘上的字节），不等 → `NotConfirmed config_changed` | daemon.md §5 config_relax 行 |
| P3 | push / publish 的 URL 绑定 | 否 | **由 impl/v1 实现**（D12），GUI 只处理 `remote_changed` | impl/v1 自带增补 |
| P4 | `watch`（新） | 是 | §5.3：连接专用模式、单一事件序列、重放与快照协议 | 方法表 +1；daemon.md 新增 §5.x「watch 线协议」；rpc I1 增加 `Busy too_many_watchers` |
| P5 | `drain {on: bool, ttl_s}` / `drain {seal: true, lease_id, then: restart / stop}`（新） | 控制 | §5.9：可续租的拒收新写请求；准入与 inflight 同一临界区；原子封口后 daemon 立即自己退出，退出码由 `then` 决定（restart 75 → launchd 拉起；stop 0 → 留在停止状态）；写 `last_shutdown.json` | 方法表 +1；daemon.md §5.9 停机步骤 |
| P5 | cli `daemon start` | — | 服务已加载但没在跑（stop 封口以 0 退出后的状态）时 `kickstart`（不带 `-k`），不再回 `already: true`（c98794f:crates/git-strata/src/launch.rs:57 今天只看「已加载」）；已在跑才回 `already: true` | cli.md `daemon start` 行 |
| P5 | plist、退出码与日志 | — | plist 加 `ExitTimeOut 900`，`KeepAlive` 改为 `{SuccessfulExit = false}`；main.rs 退出码按封口模式（restart 75 / stop 与 SIGTERM 0，close 出错不改退出码，记进 `last_shutdown.json`）；daemon 自己把 stderr 重定向到 `~/Library/Logs/git-strata/daemon.log`（10 MiB 轮转一份）；PATH 从旁路文件读（§5.7） | daemon.md §5.9、config.md 新增 daemon-env.toml |
| P6 | bundle 的 daemon 必带的修复（迁移与首次启动的前置；由 impl/v1 / main 的负责人做，GUI 只核对） | — | ① `Store::open` 接受数据根下的 `search/`：`LAYOUT_NAMES`（crates/strata-store/src/open.rs:30，今天是 store / bases / deps / sessions / daemon，c98794f、impl/v1 7eb1aa6、本分支相同）加 `search`——strata-search 在 `paths.root.join("search")` 写索引（crates/strata-search/src/base.rs:165），今天的 open 对它报 `NotEmpty` "is not empty and is not a strata store"（open.rs:356-375），10-27 事故里 daemon 就因此打不开 store；② conns 泄漏修复（f696efe）；③ 每工作区 watcher 的目录 fd / kqueue 泄漏修复（事故样本 25 组）；④ fd 余量：plist 设 `SoftResourceLimits.NumberOfFiles`（如 4096）或启动时把 RLIMIT_NOFILE 软值提到硬上限，`daemon_status` 加 `fds{open, limit}`；由 `store_open_accepts_search_dir`、`daemon_fd_steady_after_connections` 把关 | store.md 布局一节、daemon.md §5.9 |
| P6 | label 改名 | — | cli 的 `launch.rs` 一个版本周期内两个 label 都认；新安装不再有默认数据根 | cli.md、config.md |

方法表从 21 个变为 28 个：P2 新增 5 个（changes、diff_text、allocations、push_plan、config_effective）→ 26；P4 加 watch → 27；P5 加 drain → 28。`gc` 不变（D11）。

## 4. 数据与不变量

GUI 不拥有持久业务数据。它写的东西都由人按按钮触发：首次的 `config.toml`（文件不存在时）、迁移时对 `config.toml` 的显式化改写（§5.7，先备份）、「Require confirmation」改写的 `confirm` 字段（§5.4）、旁路文件 `daemon-env.toml`（§5.7）、LaunchAgent 注册、`~/.local/bin/git-strata` 符号链接、前端偏好（WebView localStorage：主题、强调色、侧栏）。

不变量：

- **G1 无绕过**：GUI 进程里没有能让 daemon 认为「已确认」的东西：没有 token、没有缓存的 LAContext、没有「本次已批准」。（confirm I7，design §9 不变量 7。）
- **G2 所见即所批**：确认类调用携带的 `shown`、`plan`、`planned`、`revision` 只能来自刚展示给人的那份 daemon 计划。daemon 锁内复核：chain 顶（`chain_moved`）、发布组（`plan_changed`）、planned moves（`plan_changed`）、配置内容（`config_changed`）、**推送目标 URL（`remote_changed`，D12，impl/v1）**。对话框打开期间收到相关失效事件（§5.3）就作废重取。
- **G3 人手触发（界面规则，不是安全边界）**：确认类命令只能由主窗口里的一次点击发起；不绑全局快捷键、命令面板只能打开对话框、不注册 URL scheme、不响应 AppleScript。这只约束 GUI 自己；同 uid 的 agent 可以直接连 socket，所以安全只靠 daemon 的门（G1、G2）。引导类命令（§3.2 onboarding）只收固定值或经系统对话框选出的路径，不收任意路径或命令。
- **G4 无自动化面**：发布构建里没有 `tauri-plugin-connector`、MCP、WebSocket 端口。
- **G5 不读数据卷**：GUI 进程不打开 `paths.root` 之下和任何仓库 `path` 之下的文件，计划、diff、分配都经 daemon。唯一例外是引导时用系统对话框选目录（只拿路径，不读内容）。
- **G6 不信任仓库内容**：diff、路径、提交信息、ticket、提议理由都是 agent 写的，按纯文本渲染（Monaco 只读、AntD 文本），不渲染 HTML / Markdown，严格 CSP。
- **G7 托盘不批准、不显示 agent 文本**：托盘只显示种类、编号、仓库名与受影响会话数（如 "Deps proposal 12 in tool · 2 sessions"），不显示 ticket、提交标题、提议理由；点击只打开主窗口到对应对话框；Quit 只退 GUI。
- **G8 bundle 内 cli 与外部 cli 同权**：bundle 里的 `git-strata` 没有额外能力，确认仍由 daemon 弹框。
- **G9 不在有写操作时重启 daemon**。运行中的 daemon 先按 §5.9 drain、封口。`bootout` 前须禁用 label 并复查，目标只能是仍保持 `hold` 封口的同一进程，或已核验停止或未提供服务的 job。`kickstart` 只用于启动，始终省略 `-k`。GUI 从不向 daemon、更新探测子进程（`--version`、`codesign`、`pgrep`）或任何别人的进程发 SIGKILL。唯一的例外是 GUI 自己派生的、改变登记的 `/bin/launchctl` 子进程（`kickstart`、`disable`、`enable`、`bootout`、`bootstrap`）：派发 15 s 后不再等它的回答但不发信号，派发 60 s 后发 SIGTERM，再过 10 s 仍未退出才发 SIGKILL，且只发给仍未回收的这个子进程（`service/bounded.rs` 的 `AtDeadline::Ceiling`，只有 `service/launchctl.rs` 构造它；`crates/git-strata/tests/custody.rs` 只放行这一行）。`print` / `print-disabled` 到时只发 SIGTERM。

## 5. 流程与算法

### 5.1 界面与线框

壳照 R2：36 px 标题栏（⌘K）+ 264 / 56 px 侧栏 + 主区（52 px 工具栏 + 内容 + 30 px 状态栏），右侧可选 Inspector。

窗口底部状态栏（S1）是 daemon 状态的主要入口：左侧为运行状态。守护进程健康（可达且数据新鲜）时，左侧只显示状态点，完整说明（`Daemon running · Live · updated just now`）放在悬停提示与无障碍名称中；检查中、过期、不可达、启动中、等待卷等非健康状态仍在栏内保留短标签，以免被忽略。新鲜度或错误说明不画在栏里，出现在悬停提示与无障碍名称中。随后最多三个状态片，余项收进 `+N` 并打开详情。状态片显示需要处理的事、后台活动与尺寸扫描计数；正常后台工作为蓝色，异常持锁为琥珀色，`LongHold` 不单独变红。右侧保留节省量、会话数与主题；卷剩余空间只在 daemon 确实报告时出现（0.2.2 尚不报告）。存储下界与原始数值放在详情中，完整规则见文末 "Status bar states"。

```
┌ titlebar ─────────────────────────────────────────── ⌘K Search sessions ─┐
├ sidebar ──────────┬ Waiting for you ────────────────────────────────────── ┤
│ Waiting for you 2 │  Deps proposal 12 · tool         [Review]             │
│ Sessions        5 │  Push staff-api (needs Touch ID) [Review]             │
│  ● fix login      │                                                        │
│  ● deps bump      │  Active sessions                                       │
│  ○ spike (idle)   │  fix login   ▮▮▮▮▮  tool 3 files · staff-api clean     │
│ Allocations 41 GB │  deps bump   ▮▮▮▯▯  tool: waiting for deps 12          │
│ Daemon    healthy │                                                        │
│ Settings          │                                                        │
├───────────────────┴───────────────────────────────────────────────────────┤
│ ●  Auto-rebase work · tool · 2 min                 up to X saved · N sessions │
└──────────────────────────────────────────────────────────────────────────┘
```

| 屏 | 内容 | 数据 |
|---|---|---|
| **Home = Waiting for you + Active sessions** | 上半：所有需要人的事（待批依赖提议、需确认的推送 / 发布、`ConfigRelaxPending`、`Quarantine`、`UnknownPublish`、`Conflict` 待选、`prompt_in_progress`）；每项一个 Review 按钮。下半：每个活动会话一行横向小地层条（§8.2），点开进详情。空态："Nothing needs you right now. Agents can keep working." | daemon_status、status summary、deps_list |
| **Daemon** | 运行状态（§5.9 的五种状态分开显示）、版本（daemon 提供时）、`store_unavailable`（附 TCC 引导）、告警与后台活动（按 DaemonWarning kind 写人话，原始 JSON 放在 Details）、Restart / Stop | daemon_status |
| **Sessions** 列表 / 详情 | 列表：ticket、id、仓库数、改动数、最后活动；详情：左侧地层柱，右侧每仓库状态、改动文件、检查点、restore | status summary、status（单会话）、changes |
| **Diff** | 左文件树，右 Monaco DiffEditor 只读；session vs base、session vs session | changes、diff_text |
| **Publish / push** | §5.4 | push_plan、publish_plan detail |
| **Dependencies** | 提议、影响的会话、planned moves | deps_list、deps_approve |
| **Allocations** | 基线代与依赖集（谁引用、大小、创建时间）、进行中的克隆与依赖构建、卷剩余空间（daemon 提供时）、du 的 private 下界（"at least"）、trash 条目与 `as_of`；allocated 仅在 Details 中并说明克隆重复计数，gc 按钮见 §5.5 | allocations、du、watch |
| **Settings** | 引导各步状态、daemon PATH、[Open at login](#58-菜单栏常驻d6)、迁移与回滚、日志位置 | 本机 |

#### Main-sync attribution (wave 1)

`waitingGroups` groups the Sessions header by repository. Each proposal shows `Deps #N · from main`
or its origin session link, one line of `changes.summary`, and affected sessions derived only from
that repo's `ws.pending`. Each `ticket · session-id` opens the existing detail modal. Legacy summaries
carry “since session base”. Each `deps_list` proposal carries `mode: "apply" | "confirm"`,
the repository's effective pinned dependency mode, even without affected sessions or
summary enrichment. The GUI and tray use that row's `mode` first, including before
capability/session polls arrive or after the last affected workspace moves. For older
replies without `mode`, they use workspace mode only when `status.upstream` is advertised:
at least one affected workspace must match the proposal in apply mode and none may match
in confirm mode. Otherwise they fall back to `confirm`. The existing confirm-mode
review/Touch ID flow is retained.

Apply-mode proposals are collapsed under
“Applying from main”, with moved/deferred counts. They enter the waiting count only for install
failure, own dependency changes, drift, an unhealthy/scene/not-following workspace, divergence,
waiting-human state, or a non-conflict deferral strictly older than 24 hours.
A workspace that does not follow main because its session has forks (`held_by_forks` in
its upstream row) is not one of these: it is counted as “held by forks” and moves again
once they are removed. Its details say so, and show a sync command only when the daemon
sends a `fix`, which it does while a move after the session's own publish is pending.
A workspace whose session nobody uses (`auto.reason` `session_idle`) needs no human either,
however long that lasts: it is counted as “not in use”, and its details say that it
stays behind main until somebody uses the session again.
The shared age predicate excludes `auto.reason=conflicts`; `since` measures the pending row's original `first_at`, not time spent in the current state. Bad/missing dates do not pass the threshold. Unhealthy workspaces and scenes
retain human attention and their specific GUI reason even when upstream data is absent.

The waiting list and session detail show separate entries when a repo has
both stored paths and a blocked auto-sync. Each names the session agent when
known and lists the affected paths. “Auto-sync blocked · 3 commits behind”
uses `auto.detail.paths`, `auto.since` and `auto.attempts`. Its sync command
requests the conflict report. “Up to date · regenerate 1 file” uses a
checked zero behind and the recorded `retained_generated` entries.
Each generated path shows its pattern and retention commit. The wait
starts at the oldest retention time. For mixed lists, the agent also
reviews the other kept files. The agent regenerates against the current
base and verifies the output before using `--resolved PATH`. Older replies
fall back to the pinned path classification and completed move time.
A missing classification gives neutral kept-file guidance.
The app ignores a plain sync suggestion for kept paths from older daemons.
Without upstream enrichment, stored paths still offer Review. Copy never runs a command.

For a pending main advance, the session and waiting list show the total
number of shared files. A confirmed text overlap names the first path and
counts any others. The waiting list links to the session and keeps these
advisories out of the human and conflict counts. A blocked auto-sync carries
the preview on its existing card. Older replies without preview fields keep
the previous display.

The `status.upstream` capability gates cached `↓N` list badges and the detail modal's per-repo “From main”
sections (behind/unchecked/capped, up to 20 commit subjects, deps summary/state/mode, auto reason,
since and attempts, conflict paths and the suggested command). `auto.target`, when present, is
`{head, tree}`; fetch freshness is top-level `upstream.as_of`, not a per-repo field.
Old replies without either proposal mode or the capability keep confirm waiting behavior and
show no upstream section or badge. The tray follows the same stuck threshold
and adds only counts and fixed copy; tickets, subjects, paths and agent reasons remain excluded (G7).
Home also shows Deferred (one per repo, excluding sessions already covered by a stuck apply
proposal) and ConfigRelaxPending (one per repo, opens Daemon). A Deferred entry opens the
oldest eligible session, breaking equal dates by session id. Agent conflicts do not increase
the human waiting count. Missing session-level enrichment is listed by session id in Home and Daemon;
no cause is inferred from the missing data.

### 5.2 写作规则

- 界面只用英文（D5），文案集中在 `src/lib/copy.ts`。
- 动作名一致：`Publish` → `Published`；`Approve` → `Approved`；`Push` → `Pushed`；`Discard session` → `Discarded`。
- 错误说发生了什么、怎么修：`Daemon isn't running. Start it to see live sessions.`；`git-stratad can't read /Volumes/…: allow Removable Volumes for it in Privacy & Security.`（授权对象名以 P-pack 实测为准，§8.1）
- 句首大写，不用全大写标签。
- 对话框先告诉人 Touch ID 框会说什么：`macOS will ask for Touch ID. The prompt says: "push staff-api main to git@github.com:…"`。文字取自 daemon 计划里的 `prompt_text`，不是 GUI 自己拼的。弹框的进程名以 P-pack 实测为准。

### 5.3 实时更新：`watch`（D2）

#### 5.3.1 daemon 侧

1. **连接专用模式**：`watch` 只能是一个连接上的**第一个**请求。`serve_connection` 解析出 `watch` 后不再进入请求循环，把连接交给订阅者循环，这个连接之后只出不进（客户端再写数据被忽略，读到 EOF 结束）。同一连接上先发别的请求再发 `watch` → `rpc Failed`。实现上 `serve_connection` 的处理函数返回 `Reply | Stream(Subscription)`，两种分支各自写。
2. **订阅者循环**（就在原来的连接线程里，不另起写线程）：
   - 循环 `recv_timeout(250 ms)` 等「有新 seq」的通知；每轮先查**停机谓词**，为真就写一行 `{"kind":"bye"}`（尽力）后关闭。daemon 停机时作用域线程的 join 因此最多等 250 ms + 一次写超时。**停机谓词必须包含外部 SIGTERM**：今天 SIGTERM 只置 main.rs 的 `TERM`（main.rs:11-14），作为 `external` 传给 `serve`；accept 循环看 `stopping() || external` 退出（startup.rs:447-453），但不置 `self.stop`，而 `request_stop` 只是测试钩子。P4 让 `serve` 在因 `external` 退出 accept 循环时先调 `request_stop()`，再进入 join，订阅者循环只看 `stopping()` 即可（与 reconcile 循环 handlers.rs:356 的组合谓词等价）。store-wait 服务（waiting.rs:240）也调 `serve_connection`，P4 的 `Reply | Stream` 改动同样覆盖它（它不接受 watch，回 `rpc Failed`）。
   - socket 设写超时 2 s。**任何写失败或写超时都直接关闭连接**，不在同一连接上补发 `resync`（半行之后再写会破坏分帧）。客户端带着游标重连，由握手决定补发还是快照。
   - 每 15 s 无事件时写 `{"kind":"heartbeat","seq":<head>}`，供客户端判活。
3. **单一事件序列（hub）**：所有生产者调 `hub.publish(class, kind, key, data)`。hub 内一个分发线程按到达顺序处理：`state` 类先进入按 `(kind,key)` 合并的待发表（100 ms 窗口，最多 4096 个 key，满了立即冲刷）；`progress` 类与 `health` 不合并，但发出前先把待发表冲刷掉，保证总序不乱。冲刷时在 hub 锁内分配 `seq`（epoch 内从 1 单调递增，无空洞）并追加到环形日志。
4. **环形日志与重放**：日志保留最近 4096 条且不超过 4 MiB（单条 ≤ 16 KiB，`data` 只放摘要）。订阅者不持有自己的队列，只持有游标 `next_seq`，直接从日志读——不存在「重放量大于队列」的问题。订阅者的游标落到日志最旧一条之前（慢客户端）→ 关闭连接，客户端重连后会拿到 `resync: true`。
5. **握手**：请求 `{"method":"watch","params":{"v":1,"since":{"epoch":E,"seq":N}|null}}`；回答一行 `{"ok":true,"data":{"v":1,"epoch":E',"head":H,"resync":bool}}`。规则：`since` 为 null、epoch 不同、`N > H`、或 `N+1` 早于日志最旧一条 → `resync: true`，之后从 `H+1` 开始推；否则 `resync: false`，先补发 `N+1..=H`，再接实时。握手在 hub 锁内取 `H` 并登记订阅，保证 `H` 之后的事件一条不漏。
6. **epoch**：daemon 启动时生成 128 位随机数（十六进制）。
7. **事件信封**：`{"v":1,"epoch":E,"seq":n,"class":"state"|"progress"|"health","kind":"…","key":"…","at":"rfc3339","data":{…}}`。事件是「某物变了」加小摘要，全量仍用只读方法取。
8. **订阅者上限** 8 个，超出 → `Busy`，`detail.reason = too_many_watchers`（rpc I1 增补）。只读，不进会话队列，不拿仓库锁。
9. **版本**：`v` 只做加法；客户端忽略未知 kind 与字段。

#### 5.3.2 事件从哪里来（生产者表）

daemon 不拥有领域逻辑（基线、依赖集、克隆写在 session / deps / store 里），所以 daemon 不在这些 crate 里插钩子，而是在**自己能看到的边界**上产生事件：

| kind | class | 产生点 | 何时算「已发生」 |
|---|---|---|---|
| `session.created` / `session.removed` | state | `new` / `rm` 处理函数返回 Ok 之后 | store 事务已提交 |
| `workspace.changed`（key session/repo） | state | daemon 跑 `compute` 处理完跟踪器 inbox 之后（checkpoint、reconcile handlers.rs:212-219、search handlers.rs:265-281），以及 restore / resolve_move 返回之后。**没有** FSEvents 驱动的即时处理（inbox 属于 strata-overlay 的 Tracker，tracker.rs:48-67），所以这是「检查点 / reconcile 驱动」，不是逐次编辑实时；界面的改动数照 §3.4 标时间 | overlay 已更新 |
| `base.created` / `base.removed`、`deps_set.created` / `deps_set.removed`、`deps_build.started` / `deps_build.finished` | state | `deps_build.started` 由 **daemon 处理函数**在调用 strata-deps 构建（handlers.rs:863-871 调 `ensure_target`）**之前**发，含义是「已请求构建」；领域 crate 不知道 hub，不加回调。`deps_build.finished` / `base.created` 在该调用返回后发。其余（`*.removed`、`deps_build.finished`、`deps_set.created`）用**分配差分**：每个写处理函数前后、reconcile 与自动 gc 前后，各读一次 store 的 `base_gens`、`deps_sets`、`deps_attempts` 的 id 与状态，做差——差分只当作「终态清单失效」，不承诺看见中间态 | 行已提交 |
| `clone.started` / `clone.finished` | progress | FSEvents 监视 `<root>/bases` 与 `<root>/deps`（复用 strata-apfs 的 watch 包装，track.rs 同款），看到暂存目录出现 / 改名；不依赖 store | 文件系统事件，仅作进度 |
| `proposal.created` / `proposal.changed` | state | 写处理函数与 reconcile 前后对 open proposals（id、状态）做差 | 行已提交 |
| `op.started` / `op.finished`（method、repo、session、结果 kind） | progress | 每个写处理函数入口 / 出口 | — |
| `publish.finished` / `push.finished` | state | 处理函数返回之后（含部分成功的逐仓库结果摘要） | 已提交 |
| `confirm.prompting` / `confirm.resolved` | progress | confirm_flow 调 `Confirmer::require` 前后（Action 种类、方法、仓库 / 提议；不含任何可复用的东西） | — |
| `du.updated` / `gc.finished` | state | du 扫描结束；gc（手动与自动）结束 | — |
| `health` | health | hub 分发线程每秒比较一次告警集合、`store_unavailable`、`draining`、inflight 数 | — |
| `config.changed` | state | 不产生（配置只在启动时读，§5.4），GUI 靠 `config_effective` | — |

分配差分只读 id 与状态列，每次几毫秒，写处理函数本来就是串行的，开销可接受；progress 类事件同时反映在 `daemon_status.inflight` 里，重连的客户端能从快照恢复「正在进行」的状态。

#### 5.3.3 GUI 侧

**Implemented tray poller:** independent Rust tasks remain active with the window visible or
hidden. `daemon_status` runs first, normally every 10 s; `deps_list` every 30 s; `status{all}`
every 30 s, or 120 s without `api`. A kind's `last_attempt` advances when a poller starts/joins
or a window starts (not when a window waits/is refused). Due sleeps use the remaining cadence,
rechecking visibility/recovery at most 5 s apart; there is also a separate 5 s render timer.
Faster visible-window reads therefore suppress redundant polls. A hung session read cannot
block the health task. Recent Down/file-handle evidence restricts polling to daemon_status;
the first status Ok makes sessions/deps due again. Without a `fds` object, health uses 30 s and
hidden windows do not poll sessions/deps. This gentle legacy plan lets those inputs age into
Checking (deps after 90 s; legacy sessions after 300 s), and still costs roughly two leaked
descriptors/minute on the old leaking build until it is upgraded. Frontend background timers
are not relied on for tray freshness. The watch/summary table below describes the later watch
interface, not the current tray's read transport.


- **watch.rs**：一个线程读流。重连退避 0.5 s → 10 s。45 s 收不到任何行（含 heartbeat）判定失联，关掉重连。旧 daemon（`unknown_method`）或 api 不够 → 切到 poller。
- **快照协议**：收到 `resync: true` 时：记下 `H`；对失效表里的「全部」查询发 refetch；期间到达的事件照常处理（它们只会再触发一次 refetch）。因为事件只用于失效、数据都从只读方法取，「快照与事件交错」最多导致多取一次，不会丢更新。游标 = 最后处理的 seq。
- **失效表**（事件 → 前端查询键）：

| 事件 | 失效的查询 |
|---|---|
| `session.*` | sessionsSummary、waiting |
| `workspace.changed` | sessionsSummary、session(id)、changes(id, repo)、打开中的 diffText(id, repo, *) |
| `base.*`、`deps_set.*`、`deps_build.*`、`clone.*` | allocations |
| `proposal.*` | depsList、waiting；打开中的 deps 对话框作废重取 |
| `publish.finished`、`push.finished` | session(id)、pushPlan(repo)、publishPlan(*)、waiting；打开中的发布 / 推送对话框作废重取 |
| `op.*`、`confirm.*` | progress（不走 Query，直接更新 zustand） |
| `du.updated`、`gc.finished` | du、allocations |
| `health` | daemonStatus、waiting |
| `resync` / 重连 | 全部 |

- **watch/summary 的轮询计划（当前菜单栏读方法见本节开头）**：

| 状态 | daemon_status | status summary | deps_list | du | allocations |
|---|---|---|---|---|---|
| watch 正常，窗口可见 | 30 s（兜底） | 不轮 | 不轮 | 不轮 | 不轮 |
| watch 正常，窗口隐藏 | 60 s | 不轮 | 不轮 | 不轮 | 不轮 |
| 轮询回退，窗口可见 | 2 s | 5 s | 10 s | 60 s | 10 s |
| 轮询回退，窗口隐藏（托盘） | 10 s | 30 s | 30 s | 不轮 | 不轮 |

完整的单会话 `status`（含 drift 等昂贵检查）只在该会话详情可见时取，10 s 一次，外加窗口获得焦点时一次。从托盘打开任何对话框前先强制取一次新数据。

### 5.4 确认类流程

共同规则：计划全部由 daemon 给（G5）；对话框里展示的东西和传回 daemon 的绑定值来自同一份回答；主按钮不设默认回车；等待态显示「Look for the Touch ID prompt」；daemon 返回 `prompt_in_progress` 时显著提示（见 6）。

1. **push**：`push_plan{repo}` → 展示仓库、分支、**目标 URL**（D12）、要推的提交（oid 短码 + 标题，等宽）、`deploy_on_push`、pins 是否要确认、Touch ID 文字 → 人点 `Push` → `push{repo, shown}`。pins 不要求确认时明说 "This repo pushes without confirmation"，并给 "Require confirmation…"（见 7）。
2. **publish**（照 cli confirm.rs 的顺序）：`publish_prepare` = ① 对组内每个 (session, repo) 做 `checkpoint{session, repo, reason: BeforePublish, paths}`，参数取法与 cli confirm.rs 完全相同；② 人在对话框里按路径分批时，GUI 在本地组装草稿 `ReleaseGroup.batches`（检查点 id + 选中的路径，与 cli confirm.rs:537-555 的检查点 → batches 组装同款，数据来自 `changes` 与 ① 的检查点 id），不调任何写方法；**`assign` 不是分批调用**——它给一个**已存在的**发布的冲突路径指定解决会话（rebase.rs:339 起，路径不是该发布的冲突 → `NoSuchPath`），只在 Conflict 对话框里用（cli `publish --assign` 同款，confirm.rs:309-327）；③ `publish_plan{group, detail: true}`。展示每仓库的提交、目标 URL、跳过项、`waiting_proposals` → 人点 `Publish` → `publish{group, shown: {repo → chain 顶}, plan: <计划里的仓库集合>}`。`plan` 必须发，daemon 用它判 `plan_changed`。
3. **deps approve**：`deps_list` 的提议里带 daemon 算的 `planned_moves`（§3.4 P3 行）→ 展示 → `deps_approve{proposal, sessions, planned}`（线上字段名是 `proposal`，rpc.rs:154）。`sessions` 的语义：`null` = 所有受影响的会话，列表 = 只这些；GUI **从不发 `[]`**（`[]` 表示一个也不移，界面上没有这个选项）；全选时发 `null`，部分选择时发列表，一个都没选时按钮置灰。只因为有进程停在工作区里而没移成的会话，结果行里有「Move anyway…」：先过一步单独的说明，再发 `deps_approve{proposal, sessions: [S], allow_cwd_holders: true}`，弹的是同一个 Touch ID 提示；不是恰好一个会话时后端直接拒绝（见「Sessions that could not move」）。
4. **rm --discard**：展示会话、各仓库**当前**未发布的改动（对每个仓库现调 `changes`；`fresh: false` 时写 "Couldn't read current changes"，仍允许人决定，但不显示数字）→ `rm{session, discard: true}`。
5. **config relax**：`config_effective` 展示**正在执行的**值（放宽作用于它）；磁盘文件与之不同时另起一行 "Edited since the config was applied" 并列出差异 → `config_relax{repo, revision}`（revision 是已读入文本的哈希）。
6. **结果处理**：一律按 `code` 与 `detail.reason` 分支：

| 结果 | 界面 |
|---|---|
| ok | `Pushed` / `Published` / `Approved`… |
| `NotConfirmed` + `cancelled` / `timeout` | `Not pushed`，非错误样式，可再点 |
| `NotConfirmed` + `prompt_in_progress` | 醒目横幅："Another Touch ID prompt is already open: "<pending_prompt.reason_text>" (from <method>, <time>). If you didn't start it, cancel it in the prompt." 数据取 `daemon_status.pending_prompt`；不自动重试 |
| `chain_moved` / `plan_changed` / `config_changed` / `remote_changed` | "This changed since you looked. Review it again."，作废并重取计划；`remote_changed` 额外写明 URL 变了，从哪个变到哪个（来自 detail） |
| `Unsupported`（无 GUI 会话、无密码） | 指向系统设置 |
| `Unknown`（`push_unknown`、`socket_closed`、`interrupted`） | 不重试，标为「结果未知」，引导看 status 与 README |
| 发布部分成功 | 逐仓库一行：Published（提交）/ Pushed / Already published（跳过）/ Refused（reason）/ Unknown / Not started；整体标题按最差的一项写 |
| 其它 reason | 显示 message 与 reason 原文，不猜 |

7. **Require confirmation（收紧）**：支持 `config.reload` 的 daemon 会轮询配置，也接受 `config_reload {}`；改写 config.toml 的该仓库 `confirm` 字段后（先备份），可运行 `git-strata config reload` 等待应用结果。收紧在 catalog 发布时生效，旧操作在下一次相关取锁时收到 `Busy pins_tightened`；不需要重启。在确认应用成功之前，不把文件中的 configured 值当作已生效的 enforced 值；`daemon_status.config` 与 `ConfigReloadFailed` / `ConfigRestartRequired` 告警给出应用状态。放松仍须 `config_relax` 确认。只有旧 daemon 或 restart-only 字段才需要由 owner 按 §5.9 安全重启；字段范围见 [config.md](../config.md#hot-reload-configreload)。

### 5.5 gc（D11）

- 不走 Touch ID，不新增 Action。普通 AntD 确认对话框，标题 `Run garbage collection`。
- 文案如实写：
  - 全局 gc 先做："Moves leftover directories of removed sessions to the trash."（`sweep_orphans`，在各仓库之前）
  - "For each repo, removes base generations and dependency sets older than 14 days that no session uses (moved to trash first)."（`gc_repo(GC_KEEP)`，GC_KEEP = 14 天，在仓库锁内）
  - 全局 gc 另加："Then empties trash entries older than 1 hour that nothing points to."（`gc_trash`，TRASH_FLOOR = 1 小时）
  - "The daemon already removes old base generations and dependency sets on its own at startup and every hour. Trash is only emptied when you run this."（自动的只有 `gc_repo`：startup.rs:392-396、reconcile handlers.rs:228-236；`gc_trash` 只在手动全局 gc 里跑，handlers.rs:587-594）。单仓库入口只用第一句的前半，不提 trash。
  - 预计可回收：du 的 `reclaim_min`–`reclaim_max` 与 `as_of`；写明是估计。只含量过的条目，`unmeasured` 是没算进去的条目数。
- 单仓库 gc（`gc{repo}`）与全局 gc 分两个入口；结果展示 daemon 返回的回收量与逐仓库结果。
- 已实现（0.3.19）：全局 gc 的按钮在 daemon 状态窗口的 Trash 一节与 Storage 窗口里，写法见文末 "Trash and garbage collection"。单仓库入口未做。
- 有 `UnknownPublish` 或 `UnknownPush` 告警、另有 gc、publish 或 push 在跑、或状态不完整时，按钮禁用并写明原因。后端在确认时重读 `daemon_status`。缺少 `gc.purge` 或 `gc.guarded` 就不发送写请求。daemon 受理带 `guarded: true` 的回收时排除并发请求，在第一次写之前复查未决结果，具体见文末。

### 5.6 首次使用引导（D1）

README 第一节改成「下载 app → 首次打开 → 引导」，cli 用法挪到 "For agents"。每步可检测、可重做，状态由 `onboarding_state` 计算：

0. **Gatekeeper 首次打开**（app 外，写在 README、DMG 背景与发布说明里）：macOS 15 起右键「打开」不能绕过未公证 app：双击 → 被拦 → 系统设置 › 隐私与安全性 › **Open Anyway** → 管理员密码。非管理员账户做不了这一步，README 写明。终端替代：`xattr -dr com.apple.quarantine "/Applications/GIT STRATA.app"`。
1. **位置检查**：app 若在 DMG 卷里（`/Volumes/…` 且卷是只读映像）或被 App Translocation 运行（路径含 `/AppTranslocation/`），**不允许**注册 daemon、链接 cli，只显示 "Move GIT STRATA to Applications, then open it again."。记录已注册的 bundle 路径；以后启动发现路径变了，提示重新注册与重建链接。
2. **内部二进制的 quarantine**：Open Anyway 只放行主程序；daemon 与 cli 若仍带 `com.apple.quarantine`，在注册前由 app 从**自己的 bundle** 去掉这个属性（P-pack 验证是否必要、bundle 不可写时怎么办）。
3. **迁移检测**：发现旧安装（§5.7）先走迁移。
4. **配置**：没有 config.toml 时用系统对话框选数据根、添加仓库，按 config.md V1–V3 校验；建议「与第一个仓库同卷的 `<volume>/.strata`」，人确认。根与仓库是否同一 APFS 卷由 daemon 启动时校验，失败的 InvalidInput 原样显示。
5. **核验配置**：Set up 保留现有 `config.toml`，或根据原生文件夹选择器生成新的配置。使用 bundle 内的 `git-stratad --check-config` 核验。保留的配置每次都要确认可能的 store 迁移。
6. **注册 daemon**：写入指向 bundle 的用户 LaunchAgent（§5.7），按需启用后 bootstrap。核对版本、程序路径与应答 pid 后提供 CLI 链接安装。
7. **权限（TCC）**：数据根在外置卷时，需要「可移除宗卷」授权。授权对象（git-stratad 还是 GIT STRATA）以 P-pack 实测为准，文案照实写。检测 `store_unavailable`，`open_privacy_pane`。
8. **确认能力**：先发 `daemon_status{}` 取 `api`；`api ≥ 1` 才发 `daemon_status{probe: true}`（`DaemonStatusParams` 是 `deny_unknown_fields`，rpc.rs:246-251，旧 daemon 收到 `probe` 会回 `rpc_failed`）；不可用时说明要设登录密码 / Touch ID。
9. **命令行工具**：cask 的 `binary` 把 bundle 内的 `git-strata`、`git-stratad` 链到 `$(brew --prefix)/bin`；DMG 安装或修复时用按钮 `cli_link_install`，两个名字都链到 `/opt/homebrew/bin`（没有该前缀时用 `/usr/local/bin`，仅在用户点按钮时经 osascript 提权）。空路径和悬空链接可占用；指向 `Cellar/` 或 `opt/` 的 formula 链接和其他条目一律不覆盖（`cli_link_formula` / `cli_link_occupied`）。formula 已冻结在 0.3.3：LaunchAgent 已指向 bundle（`can_link_cli`）后，`cli_link_replace_formula` 先预检（daemon 在 bundle、无外来条目），再执行固定 argv 的 `brew uninstall --formula dickwu/tap/git-strata`，复核 daemon 与 formula 链接已消失，最后才写 app 的链接；顺序不可颠倒，因为 `brew uninstall` 按 receipt 删除 bin 里的两个名字，哪怕它们已指向 app。命令不接受任何跳过确认的参数，确认在 UI。失败时的状态：卸载前失败什么都没变；卸载后写链接失败返回 `cli_link_after_uninstall`，提示重试 Install command-line tool。之后用第 5 步拿到的 PATH 检查 `git-strata` 解析到哪里。
10. **Claude Code 钩子**：给出 `SessionStart` / `PostToolUse` 片段，命令写**绝对路径**（复制时展开为 `/Users/<you>/.local/bin/git-strata`），因为钩子不一定继承交互 shell 的 PATH；只提供 `Copy`，不改 `~/.claude`。

### 5.7 LaunchAgent、升级与迁移（D4、D9、D13）

**用户 LaunchAgent（版本升级设计 Q3）**。Move 和 Set up 用 bundle 内的 `git-stratad --print-plist <bundle>/git-stratad` 生成 `~/Library/LaunchAgents/com.gwd.git-stratad.plist`，`ProgramArguments[0]` 为 bundle 内 daemon 的绝对路径。执行者清空继承环境，向渲染命令显式传入核验过的登录 `HOME` 与固定 `PATH`。bundle 内供 P-pack 验证的 SMAppService plist 保持未注册。新用户 plist 包含 `KeepAlive = { SuccessfulExit = false }`、`RunAtLoad` 和 `ExitTimeOut = 900`。退出码 0 让已加载的 job 保持停止，非 0 退出由 launchd 按节流规则拉起（§5.9）。

**服务命令**。`service/` 只用绝对路径 `/bin/launchctl`，清空继承环境，每次调用限 15 s。`print`、`kickstart`、`bootout`、`disable`、`enable` 的目标都是 `gui/<uid>/com.gwd.git-stratad`；`print-disabled` 读取 `gui/<uid>` 域；`bootstrap` 接收域与该用户的 plist 路径。`print` 只有退出码 113 且明确报告此 label 在此 GUI 域找不到时才判定未加载，其他失败保留为探测错误。`print-disabled` 读取完整表中的同名 label，缺项或明确的空表表示默认启用。

**D38 作用域**。`realpath(HOME)` 必须与 `realpath(getpwuid_r(getuid()).pw_dir)` 相同，否则 Start 和修改栅栏返回 `foreign_home`。`launchctl print` 的顶层 `path` 先去掉键和值两侧的空白，再按路径别名归一。若结果与该登录 home 的 plist 不同，返回 `foreign_agent`。Start 仍允许没有 `path` 行的 job。修改已加载 job 的栅栏需要完整的输出和可核对的 plist 路径。GUI 先核对已加载的 job，所以本 home 没有 plist 时也可能报 `foreign_agent`，同一情形 CLI 报 `no_plist`。`legacy_agent` 遇到 D38 拒绝时回 `state: "foreign"` 与 `refusal`，下线横幅说明原因。`foreign_agent` 的提示仅在旧安装已停用的前提下给出人工终端步骤 `launchctl bootout gui/$(id -u)/com.gwd.git-stratad`。

**启动是幂等的**。daemon 已应答时无需启动。已加载的 job 走 `kickstart`（无 `-k`）；明确未加载且已有 plist 时走 `bootstrap`。界面区分无 plist、已安装未加载、已禁用、已加载未运行和运行中。手动停用的 label 由用户保留，Move 和升级先要求它启用。Set up 对遗留的禁用记录先 `enable`，再 `bootstrap`。

**升级**。下载后验签并保留回滚副本，再执行 §5.9 的停稳与卸载流程。job 已确认卸载且 label 处于禁用状态后才安装，恢复 bundle 的过程中也保留栅栏。bundle 验证成功后恢复先前启用状态；真正的 `bootstrap` 由重新打开的 App 执行，这样 launchd 为新二进制盖印约束，而不是为完成替换的旧进程。用户 plist 仍指向原 bundle 路径。完成时核对新 daemon 的版本、bundle 程序路径，以及 `daemon_status.pid` 与 `print` 的 pid 一致。回滚前核对 store schema 兼容性。仓库不在用户 plist 里写 LaunchConstraint / SpawnConstraint。自签名构建没有 Team ID，macOS 会在 bootstrap 时把约束钉在该次构建的 cdhash 上；用 KeepAlive 或 `kickstart` 拉起已替换的二进制会因约束不匹配被杀掉，launchd 随后卸掉 job。版本或 cdhash 与正在运行的 daemon 不同时，Restart daemon 改为封口 `then: stop`，再 disable → bootout → enable → bootstrap。等待新进程期间，若连续两次看到 job 未加载，会再 bootstrap 一次；若再次被卸掉则失败（`agent_removed`）。打开 App 后，若 daemon 未在运行，且上次成功注册的版本或 cdhash 与当前 bundle 不同（或尚无记录），则对已有的用户 plist 执行 disable/bootout（已加载时）再 enable/bootstrap，而不用 kickstart。同一构建被 Stop 后再次打开不会自动启动；其余情况仍可用 Start daemon。

**Move the daemon into the app**。识别同一 label 的 formula 安装，比较并备份旧 plist。运行中的 daemon 必须支持 `daemon.drain`；用 §5.9 的 `hold` 封口并卸载。已加载但程序缺失时按同节的未提供服务分支核验。确认卸载后原子替换为指向 bundle 的用户 plist，恢复启用状态并 `bootstrap`，最后核对版本、程序路径和应答 pid。Move 保留原有配置、数据根与会话。

**原 P5 设计中的日志与 PATH**。日志方案由 daemon 在 `GIT_STRATA_SELF_LOG=1` 且 stderr 不是 TTY 时把输出重定向到 `~/Library/Logs/git-strata/daemon.log`，10 MiB 轮转一份。兼容旧 plist 的 `StandardErrorPath`。PATH 方案用 `~/Library/Application Support/git-strata/daemon-env.toml` 保存 `path`，缺少该文件时使用编译时默认值。`config.toml` 保持原有的表，以便旧版 daemon 在回滚时仍可读取。当前 Move 比较生成的用户 plist 与旧 plist，原来的 PATH 等用户改动按差异处理。

**历史迁移方案（旧版 `~/.cargo/bin` 安装）**。以下步骤记录早期设计和 fixture 的来源。当前 Move 以版本升级设计 §6.2 的 drain 与封口为准。

**范围（peilin 11:32，t51u）**：只覆盖 peilin 这台 Mac 上现有的这一套——用本仓库编出（2026-10-27 实测：运行中的 `git-stratad` pid 29858 是 c98794f，10:23 安装；`git-strata` 11:57 安装，应为 924a3f3）、`cargo install` 到 `~/.cargo/bin`、由 `com.gwd.git-stratad` LaunchAgent 起的 daemon。**不做通用的旧版兼容**：不支持别的安装位置、别的 label、别的版本区间。开源用户一律是全新安装，走 §5.6 的引导，看不到迁移入口。
1. **检测**（每次启动都做，不只首次）：旧 plist 存在、`launchctl print gui/<uid>/com.gwd.git-stratad` 有记录、`~/.cargo/bin` 下有旧二进制、PATH 里排前面的 `git-strata` 不是 bundle 的。两个 label 同时加载时显示警告（两个 daemon 会争 daemon.lock）。检测到的只要不是下面「身份核对」认得的那一套，迁移入口不出现，只显示 "An older git-strata install was found that this app can't migrate automatically" 与 README 的手动步骤。
2. **显式化配置**：旧 config.toml 没有 `[paths]` 时，旧 daemon 用的是默认根 `/Volumes/GWD/inter/.strata`（`Paths::default_root()`）。新版不再有默认根，所以迁移先把**旧 daemon 实际使用的根**写成显式的 `[paths] root = "…"`（备份为 `config.toml.bak-<时间>`，改写前后给人看 diff）。这一步对旧版也合法，回滚无害。
3. **旧 daemon 的身份核对、准入栅栏与静止核验（不需要改旧二进制）**：旧 daemon 没有 `drain` 与 `inflight`（api 0）。已建立的连接还能随时再发请求（c98794f:crates/strata-daemon/src/rpc.rs:505-520 的 `serve_connection` 按帧循环分派）；更麻烦的是客户端已经断开、处理线程还在跑的请求——旧 daemon 先跑完处理函数，写回答失败才发现客户端没了（c98794f:rpc.rs:520 的 `reply.write_to`），这样的 push 可能刚过确认、正要拿 repo 锁（c98794f:crates/strata-daemon/src/handlers.rs:1157 起的 `push`），此刻既没有客户端、没有持锁、没有子进程，也没有确认框。所以核验的对象是**旧 daemon 里还活着的连接线程**，不是客户端。下面行号带 `c98794f:` 的指**正在运行的旧 daemon 的源码**（main 线 c98794f，身份与连接核验以它为准；它的 startup.rs 与本分支 HEAD 相同）。r3.5 及以前这里有一批 `v1:` 行号（指 rebase 前的 impl/v1，现存为 `backup/impl-v1-pre-rebase-1155` = 07da8b5），r3.6 已全部按 c98794f 重新核对改写；rebase 后的 impl/v1 是 7eb1aa6，其中 1060b72 → f696efe、6381f45 → fca23c1。c98794f **不含** f696efe（`conns` 不删、没有 128 连接上限）与 fca23c1（旧 plist 没有 ExitTimeOut）。
   ⓪ **身份核对（四项检查，全部满足才认得；不认得就拒绝）**：(1) label 是 `com.gwd.git-stratad`；(2) `launchctl print gui/<uid>/com.gwd.git-stratad` 的 `program` 解析符号链接后是 `~/.cargo/bin/git-stratad`（实测 `program = /Users/<user>/.cargo/bin/git-stratad`）；(3) GUI 经 socket 读到的 `daemon_status` 回答的 `data` 里**没有** `api` 键；(4) `data` 的键集合**恰好**是 `{holds, repo_waiting, warnings, verify, reconcile}`，不多不少（新 daemon 的 `daemon_status` 多一个 `features` 键（impl/agent-id，例如 `["new.agent"]`），按这一条它不会被认作旧 daemon，这正是要的；c98794f:crates/strata-daemon/src/startup.rs:515-523；`reconcile` 的值是 `{runs, last}`，startup.rs:441，`runs` 为 0 时 `last` 是 null）。**实录回答**（2026-10-27 12:02 CDT，pid 29858，请求 `{"id":"1","method":"daemon_status","params":{"verify":false}}`，脱敏后存为 `apps/desktop/src-tauri/tests/fixtures/legacy/daemon_status-c98794f.json`，23 个 repo 名换成 repo-01…repo-23）：`{"data":{"holds":[],"reconcile":{"last":null,"runs":0},"repo_waiting":{"repo-01":0,…共 23 个 repo，全为 0…},"verify":null,"warnings":[]},"id":"1","ok":true}`。cli 的 `git-strata daemon status` 输出是 cli 重新组装的（`running / socket / holders / unknown_publishes / alerts`，924a3f3:crates/git-strata/src/cmds.rs:865-889，实录见同目录 cli-daemon-status-924a3f3.json），不是 daemon 的原始键，核对只用 GUI 自己读到的原始回答。**不看版本**：旧 daemon 的回答里没有 `version` 字段（r3.4 的版本条款不成立，已删），`git-stratad` 也没有 `--version`；GUI 只把 `~/.cargo/bin/git-strata --version` 的输出（实测 `git-strata 0.1.0`，clap 版本串）写进迁移日志供诊断，**不作为准入条件**。迁移里对旧 daemon 的每次 RPC 都由 GUI 的 migrate 模块自己开连接并设读写超时（`set_read_timeout` / `set_write_timeout`；P0 原样搬迁的 `strata_client::call` 没有读超时，不改它，cli 行为不变），**按方法分开**：`daemon_status{verify:false}` **5 s**（只读内存里的计数，正常几毫秒，答不上来就是 accept 不动或卡死）；`status{all:true}` **60 s**（它对每个会话跑 drift / shadow_drift / open_files，会话多、工作区大时正常也要几秒到几十秒，5 s 会把忙误判成坏）。每轮先发 `daemon_status`、答了才发 `status{all:true}`，所以 fd 用尽在 5 s 内就认出来，60 s 只等一个确认还活着的 daemon。任何一项不符、连不上、超时或读到 EOF → 不迁移（见 ③，三种情形的措辞不同）。
   ① **摘掉 socket 路径**：把 `daemon.sock` 改名为 `daemon.sock.migrating-<随机后缀>`（同目录 rename；目录 0700、socket 0600，c98794f:startup.rs:527-540，只有同 uid 与 root 能连）。新连接一律连不上（cli 得到 `Busy daemon_down`，不会自动拉起 daemon，rpc.rs:57），这是准入栅栏；改名后的路径只有 GUI 知道。旧 daemon 只在 bind 与退出时碰 socket 路径，服务中不再检查，所以已有连接与 GUI 经新路径的连接照常工作。
   ② **静止核验**（全部满足，**连续两次、间隔 ≥ 2 s**；任一次不满足就从头等）：
      - **连接线程按副本数核验**：`/usr/sbin/lsof -nP -a -p <旧 pid> -U -F pfdn`，把旧 daemon 的 unix socket fd **按 DEVICE（内核 socket 地址，`d` 字段）分组**。同一个连接的几个 fd 是 `try_clone`（dup）出来的，地址相同。c98794f 每接受一个连接：一份 clone 放进 `conns`，线程里再有读端与写端两份（c98794f:startup.rs:457-468）；线程跑完，读写两份随线程释放，`conns` 那份一直留到停机（startup.rs:479-481——这就是事故里的连接泄漏；f696efe 之后的构建会一并删掉，规则同样成立）。
        **监听 socket 的认法（按实测修正 r3.4 复核的建议）**：「有绑定路径、没有 `->` 对端的 fd 就是监听 socket」在旧 daemon 上**不唯一**——daemon 端接受的 socket 继承监听地址的名字，lsof 对它们同样只显示绑定路径、不显示 `->`。实测（pid 29858，12:02 CDT，脱敏后存为 `apps/desktop/src-tauri/tests/fixtures/legacy/lsof-daemon-*.txt`）：idle 样本的 25 个 unix fd **全部**是 `n/Users/<user>/Library/Application Support/git-strata/daemon.sock`，没有一个带 `->`；监听 fd 9 与 21 个残留 clone、一个活连接的 3 份形状完全相同；`-T fqs` 对 unix socket 不给任何状态。事故样本（`lsof-91344-emfile.txt`）的 24 个 unix fd 也全是这个形状。所以「绑定路径 + 无 `->`」只用来认**旧 daemon 自己这一侧的 socket**，不用来挑出监听 socket；监听 socket 从不 clone，本来就只有 1 份，因此规则改为**不排除任何 fd：每个地址至多 1 份**。旧 pid 的 unix fd 里出现带 `->` 的（旧 daemon 自己发起的连接，样本里没有）→ 形状不认得，按 ③ 拒绝。健全性检查：至少一个 fd 的 `n` 是原 socket 路径或改名后的路径（rename 后 lsof 预期仍显示 bind 时的原路径，两种都接受；都没有 → 拒绝）。
        **实测的几种状态**（`legacy_lsof_copy_count` 的样本，各文件的 fd / 地址数见 fixture 的 README）：`idle`——25 个 fd、23 个地址：监听 + 21 个残留各 1 份，另有一个别的客户端连接活着（`0xe6cb5e1ba54a71a8` × 3：f50、f67、f69）→ 不通过；`one-conn`——GUI 再开一个连接（`0x8e11dba69afedd1` × 3：f83–f85；客户端一侧 `lsof-client-one-conn.txt` 是 `n->0x8e11dba69afedd1`），28 个 fd、24 个地址 → 不通过；`after-close`——GUI 关掉连接 1 s 后它只剩 f84 一份，别的连接仍 × 3，26 个 fd、24 个地址 → 不通过；`settled`——那个别的连接也结束、只剩 f67 一份，24 个 fd、24 个地址各 1 份（监听 + 21 个旧残留 + f67 + f84）→ 通过。（r3.5 写的「24 个 fd」只对 settled 成立；idle 是 25 个。）
        **GUI 自己的连接也算**：先经 socket 读完 `daemon_status` / `status` 并关掉连接，**再停 ≥ 500 ms**（让处理线程读到 EOF、释放读写两份；实测 1 s 内已释放），然后跑 lsof，所以采样时 GUI 没有连接开着、也没有 GUI 留下的活线程。仍有地址 ≥ 2 份 = 还有连接线程活着（无论客户端在不在、请求在哪个阶段，包括已过确认、未拿锁的 push）→ 不通过。
        **fd 预算**：c98794f 每个连接都永久留下 1 个 fd，GUI 每轮采样（`daemon_status` + `status{all}` 两个连接）也在消耗旧 daemon 的 fd。一次迁移最多 20 轮采样（≤ 40 个连接），到了就停下按 ③ 提示 `Retry`；每轮前用 `proc_pidinfo(PROC_PIDLISTFDS)` 数旧 daemon 的 fd 总数，离软上限（`launchctl limit maxfiles` 的软值，实测 256）不足 64 → 不再连，按 ③ 的 fd 用尽条处理。
      - **没有客户端连接**：同一次 `lsof -nP -U -F pfdn`（本 uid 所有进程）里，没有别的进程的 socket 对端（`->0x…`）指向旧 daemon 的任何地址；GUI 自己的 `daemon_status` 连接每次用完即关，核验时排除 GUI 自己的 pid。客户端一侧的对端写作 `n->0x<daemon 端地址>`（实测客户端 fd 3 `n->0x8e11dba69afedd1`，与 daemon 端 f83–f85 同址）。它与上一条互相印证；c98794f 没有连接数上限，没有新连接时接受循环每 20 ms 轮询一次（c98794f:startup.rs:470），所以改名前已进 backlog 的连接在 2 s 内一定会被接受、出现在副本计数里——唯一的例外是 fd 用尽时 accept 一直失败，此时 GUI 自己的 RPC 也读不到回答，已在 ⓪ / ③ 拒绝。
      - `daemon_status.holds` 为空、`repo_waiting` 全为 0；`status{all:true}` 每个会话的 `in_flight` 为空、`queued` 为 0（c98794f:handlers.rs:724-725；holds 只列 repo 锁，只拿会话队列的写，例如 `checkpoint`，要看这两项）。
      - 旧 daemon 没有子进程（`git push`、依赖安装等，按 ppid 查）。
      - **reconcile 余量**：reconcile 每 `RECONCILE_EVERY` = 3600 s 一轮（c98794f:crates/strata-daemon/src/lib.rs:44），下一轮的时刻从上一轮结束时算起（c98794f:handlers.rs:369-391：`next` 在 374 行，`d.reconciled(last)` 在 391 行），`daemon_status.reconcile.last.at` 就是上一轮结束的时间（`runs` 为 0 时用旧 pid 的启动时间，`ps -o lstart`）。要求最后一次采样时离下一轮 ≥ 300 s；不够就等这一轮做完（`runs` 加 1）再从头采样。采样通过之后到 bootout 之间还有人看对话框、勾选、写配置等步骤，时长不定，所以**第 4 条 disable 之前按时钟再算一次**（不再发 RPC）。这样 bootout 落在两轮之间，reconcile 的 `gc_repo` 不会在迁移窗口里开始。
      - 屏幕上没有 git-strata 的 Touch ID 框：对话框仍要求勾选 "No Touch ID prompt from git-strata is open"（副本计数已经覆盖等确认的线程，这一项只是多一道人眼）。
      通过之后，旧 daemon 里没有活着的连接线程、新连接进不来，接下来的 bootout 不会打断 RPC 写操作。
   ③ **核验不了就拒绝**：⓪ 不符、⓪ / ② 的任一 RPC 连不上 / 超时（`daemon_status` 5 s、`status{all:true}` 60 s）/ 读到 EOF / 回答不是一行 JSON、pid 取不到、lsof 不存在 / 退出非 0（stderr 的警告不算，实测有 smbfs 的 `can't stat()` 警告而退出码为 0）/ 输出里缺 `d` 或 `n` 字段、旧 pid 有带 `->` 的 unix fd、没有任何 fd 的 `n` 是 socket 路径、fd 预算用完、有 root 进程可能连着（同 uid 的 lsof 看不到 root 的 fd：lsof 报权限不足即算）→ 不迁移，把 socket 改回原名，提示 "Close agents using git-strata and retry"，并给出 README 的手动迁移步骤。核验不通过（有线程、有客户端、有持锁或排队、有子进程）→ 列出看得到的（客户端 pid 与进程名、holds、in_flight），同一条提示，人可以 `Retry`；不超时强迁，没有「强制」按钮。
      **旧 daemon fd 用尽（10-27 inter 事故，lsof 脱敏后存为 `apps/desktop/src-tauri/tests/fixtures/legacy/lsof-91344-emfile.txt`）**：pid 91344（09:27 起）在软上限 256 处卡死，lsof 列出 255 个编号 fd：194 个目录与 25 个 kqueue（每个工作区一组 watcher 的目录 fd / kqueue 泄漏：`/Volumes`、`/Volumes/GWD`、`/Volumes/GWD/inter`、`.strata`、`.strata/sessions` 各 25 份，另有会话目录）、24 个 unix（conns 泄漏）、10 个普通文件（5 个 `store.db` 等）、2 个字符设备。另有 41 行 `txt` 是内存映射（多为 `.strata/search/*/gen-*/index.bin`、`lookup.bin`），不占 fd（r3.5 把它们算进了 fd）。此时 `accept` 返回 EMFILE，接受循环只睡 20 ms 再试（c98794f:startup.rs:472），客户端的 connect 照样成功（进了 backlog）却永远等不到回答；只差一个 fd 时 accept 成功、`try_clone` 失败，线程直接返回并关掉连接（startup.rs:459-463），客户端读到 EOF（cli 报 `socket_closed` / `daemon_down`）。所以连不上、超时、EOF 一律是**核验不了**：不迁移，已改名的 socket 改回原名，给 `Retry` 与手动步骤，列出已做的核对；措辞按情形分开：
      - 连不上或读到 EOF："The old daemon closed the connection without answering — it may have run out of file descriptors." 手动步骤：确认没有 agent 在写之后，在终端重启旧 daemon 再 Retry，或照 README 手动迁移。
      - `daemon_status` 5 s 内没有回答："The old daemon accepted the connection but did not answer within 5 seconds — it may have run out of file descriptors or be stuck." 手动步骤同上。
      - `daemon_status` 答了、`status{all:true}` 60 s 内没有回答："The old daemon is answering, but listing session status took longer than 60 seconds — it is probably busy. Retry in a minute." 不提 fd，也不建议重启旧 daemon。
      GUI 自己不重启、不杀旧 daemon，也不在拿不到回答时退到「只看 lsof」。
   ④ **旧 daemon 在迁移中被拉起**：旧 plist 是无条件 KeepAlive，旧 daemon 若崩溃，launchd 会重启它，新进程在**原路径**重新 bind `daemon.sock`。GUI 在每次采样前、以及 bootout 前一刻检查：pid 变了或 `daemon.sock` 重新出现 → 不继续；删掉已死进程留下的 `daemon.sock.migrating-*`（先确认那个 pid 已不存在），把新的 `daemon.sock` 重新改名，从 ⓪ 重新开始。`daemon.sock.migrating-*` 连不上也按这一条处理，不当作「旧 daemon 已退出、可以继续」。
   ⑤ **残余风险（非 RPC 的后台写）**：静止核验只管 RPC。旧 daemon 还有两种后台写，bootout 时可能正在跑：reconcile 的 `gc_repo`（② 的余量已让它不在窗口里开始）与每 2 s 一次的种子刷新（c98794f:lib.rs:47 的 `SEED_REFRESH_EVERY`、c98794f:handlers.rs:398-409 的 `refresh_seeds_pass`，406 行 `try_session` 拿得到会话队列才做）。两者被中断都不丢已提交的数据：种子刷新先在布局根克隆到 `.strata-tmp-seed-<hex>`，再一次 rename 换进去（c98794f:crates/strata-session/src/seed.rs:379-388；暂存名前缀在 241 行），中断只会留下一个暂存文件或一份没刷新的种子（`status` 照旧报 `SeedStale`）；`gc_repo` 只把目录改名进 `store/trash/`（c98794f:crates/strata-store/src/gc.rs:615-618 的 `retire`，`RenameMode::Excl`），store.md §6.3 的崩溃表写明改名前后中断目录在原路径或 trash 里都合法（c98794f:docs/modules/store.md:1466、1658 的「`retire_dir`：改名之后、同步之前」行），SQLite 的改动按事务提交，没有正常关闭时下次 `open` 做 WAL 恢复并跑 `quick_check`（c98794f:docs/modules/store.md:1359-1363）。peilin 的旧 plist（2026-10-26 10:23 生成）没有 `ExitTimeOut`（fca23c1 = 原 6381f45 之后生成的才带 900），实测 `launchctl print` 显示 `exit timeout = 5`，即 SIGTERM 后约 5 s 强杀——文案按 `launchctl print` 读到的值写；SIGTERM 时后台 pass 会在锁关闭后尽快结束（c98794f:handlers.rs:364-368）。
   ⑥ 放弃迁移 → `daemon.sock` 不存在时把 socket 改回原名（存在说明旧 daemon 已重启并自己 bind 了，删掉改名的那个即可），一切照旧。
4. **停旧的**（顺序同 §5.9 第 4 条）：**先按时钟重算 reconcile 余量**（不发 RPC，不再连旧 daemon）：用 ② 最后一次采样读到的 `reconcile.last.at`（`runs` 为 0 时用旧 pid 的启动时间）算出下一轮时刻 = 该时刻 + 3600 s，要求离现在仍 ≥ 300 s（时间用墙钟；采样到此若经历了睡眠或时钟回拨——单调钟与墙钟的差变化超过 1 s——按不够处理）。不够 → 不 disable，回到 ② 等这一轮做完（`runs` 加 1）再从头采样，socket 保持改名、准入栅栏不撤。够 → `launchctl disable gui/<uid>/com.gwd.git-stratad`（先 disable，bootout 之后与下次登录都不会被拉起）→ `launchctl bootout gui/<uid>/com.gwd.git-stratad`（等退出，最多 `launchctl print` 读到的 exit timeout）→ **复查**：旧 pid 已不存在、`launchctl print` 没有这个服务的 pid、`daemon.sock` 没有重新出现；复查不过 → 停下，不移 plist、不删文件，显示看到的状态与手动步骤 → 旧 plist 移到 `~/Library/Application Support/git-strata/legacy/`（不删）→ 旧 pid 确认不存在后删掉 `daemon.sock.migrating-*`（旧 daemon 退出时只删原路径 `opts.socket`，c98794f:startup.rs:362-366，改名后的文件得 GUI 删）。
5. **起新的**（§5.6 第 5–7 步）。先安装匹配的新 CLI 与 daemon（Homebrew formula + desktop cask），在 daemon 仍停着时写好 `[repo.<name>.sync]`，再启动。要保留旧行为，先设 `deps = "confirm"`；也不跟随源码时再设 `follow_main = false`。已有 pin 缺少 `sync_deps` 且没有此表时会取默认 `apply`，第一次启动就可能自动应用已有 Pending 提议。新 daemon 使用同一配置目录和数据根；写者首次打开旧 store 时迁到当前 v5。迁移前先做 TRUNCATE 检查点、备份为 `store/backups/store-v<from>-<ns>.db` 并核对（例如 v3 → v5 对应 `store-v3-<ns>.db`）；备份失败则不迁移（`Busy` / `not_written`）。迁移单向，旧 daemon 拒绝它不支持的 schema；备份之后的数据不在备份里。TCC 授权要重新给一次。
6. **回滚**（Settings › `Restore previous daemon`）：按 §5.9 停稳新 daemon（封口 `then: stop` → 停稳 → disable → A：unregister；B：bootout）→ 将当前 `store/store.db` 及 `-wal`、`-shm`、`-tshm` 移到一旁保留 → 将兼容旧版本的 `store/backups/store-v<from>-<ns>.db` 复制成 `store/store.db` → 安装匹配的旧 CLI 与 daemon（formula + cask）→ 从 pins.json 每个 pin 移除 `sync_deps`、从 config.toml 移除 sync 表 → 旧 plist 移回并 enable/bootstrap。v4/v5 store 与含 `sync_deps` 的 pins 都不能直接交给旧版；未恢复兼容库或未修正配置时不允许启动旧版。找不到或核对不过备份则回滚不可用，提供 store.md「恢复到旧版本」的手动步骤。确认框须说明备份之后的会话和修改不在恢复库里，列出受影响会话；其目录仍保留，不把缺少的记录视为已恢复。

7. **label**：cli 的 `launch.rs` 一个版本周期内两个 label 都认；cli 与 daemon 版本不同时 cli 在 stderr 提醒（来自新 daemon 的 `daemon_status.version`；回答里没有 `version` 的旧 daemon 不提醒）。

### 5.8 菜单栏常驻（D6）

- **单实例**：`tauri-plugin-single-instance`；第二次启动只把已有实例的窗口带到前台。
- 关窗（⌘W、红点）→ 隐藏窗口并切 `ActivationPolicy::Accessory`；点 Dock / Finder 里的 app（`RunEvent::Reopen`）或托盘 `Open GIT STRATA` → 显示窗口并切回 `Regular`。⌘Q / 托盘 `Quit GIT STRATA` 才退出 GUI；退出 GUI 不影响 daemon。
- 图标（peilin 14:1x 选定 concept b「workspace fork」）：app 图标是青色渐变圆角方块上，一个白色 Y 形分叉连起三块等距视角的工作区平板。源文件在 `apps/desktop/src-tauri/icons/src/`（`app-icon.svg`），`render.sh` 用 rsvg-convert 与 `tauri icon` 生成全部尺寸与 icns。
- "Open at login"（默认关）。机制是用户 LaunchAgent `io.github.dickwu.git-strata.login`（`~/Library/LaunchAgents/io.github.dickwu.git-strata.login.plist`），不是 `SMAppService.mainApp`：本 app 使用本地自签名证书、没有 Apple Developer ID，该 API 不可靠。plist 含 `RunAtLoad` 与 `--launched-at-login`，不含 `KeepAlive`；写入后不在当前会话加载（以免立刻拉起第二个实例），关闭时只删 plist、不卸载正在运行的 app。登录启动据此参数隐藏窗口并切 Accessory；普通启动（以及第二次启动，除非参数仍是登录启动）把窗口带到前台。开关打开时读取真实 OS 状态：plist 是我们的，且 label 未被 `launchctl print-disabled` 禁用。未安装的 `.app`（例如 `tauri dev`）不能登记。该 label 与 `com.gwd.git-stratad`、bundle 内 `io.github.dickwu.git-strata.daemon` 均不同，也不与默认关闭的 socket activation / hot swap 共用路径。
- Owner-approved r9 replaces the earlier template-only, three-shape tray decision.
  The tray uses the same neutral workspace-fork glyph plus a colored state
  shape, 18×18 pt. Active session count never colors or widens the icon. No animation,
  pulse, count beside the icon, acknowledge, snooze, or tray write action.

First matching row wins:

| Priority | State | Shape | Light / dark badge | Meaning / tooltip (after `GIT STRATA: `) |
|---|---|---|---|---|
| 1 | Down | slash | `#B0141A` / `#FF7F75` | Daemon isn't running / Daemon isn't responding |
| 2 | Alert | triangle with knocked-out ! | `#B0141A` / `#FF7F75` | Daemon needs attention: N alerts; file-handle exhaustion/pressure has specific copy |
| 3 | Checking | dimmed glyph + ellipsis | neutral, 55% | Checking the daemon… / Not updated for N min (hours after 60 min) |
| 4 | Waiting | filled circle | `#8A4B00` / `#FFB340` | N waiting for you |
| 5 | Conflict | filled diamond | `#7A35A6` / `#C99BF2` | N repos need an agent (distinct repositories; singular: 1 repo needs an agent) |
| 5a | Checking (partial) | ellipsis | neutral, 55% | Some session details are unavailable |
| 6 | Syncing | ring | `#245A74` / `#6FB3D2` | Bringing in newer changes; naming the oldest P-b move, else the oldest catch-up hold: Bringing in newer changes: tool, 2 min |
| 7 | Normal | glyph only | neutral | All clear, N sessions |

Neutral is black at 85% on light bars, white at 88% on dark bars. Palette is independent of
app theme/accent. Color is supplementary: all states have distinct shapes. Contrast is at
least 3:1 against light `#FFFFFF/#E0E0E0/#B0B0B0` and dark `#000000/#262626/#505050`.
On the 36-unit grid badges center at (29,22): dot radius 5.5; ring radius 4.25/stroke 2.5;
diamond half-diagonal 6/stroke 1; triangle 12×11/stroke 1.2; ellipsis radius 1.6, spacing 4.6
at y=24. Slash is (4,4)→(32,32), stroke 3. Knockouts grow badges about 2.5 units; slash knockout
is 8. Painted geometry stays inside the canvas. The ! can close at 1x; the triangle remains.

**Freshness and liveness.** Each input has a value, unsupported flag, generation, last attempt
and `(Instant, SystemTime)` start stamp. Age is the larger monotonic/wall duration, clamping
negative wall durations to zero, so sleep counts and backwards clock steps do not rejuvenate
data. Fresh limits: health 60 s, deps 90 s, sessions 90 s (300 s without `api`). Missing/stale
inputs are Checking, above Waiting; oldest contributing age is reported. Only `unknown_method`
marks an input empty/unsupported. Other refusals retain the last good value and its old age.
A later Ok clears unsupported.

`daemon_down` from any read is fresh NotRunning evidence. NotResponding needs at least two
health caller timeouts, coalesced within 4 s, and at least 20 s since `last_status_ok` (the last
applied health Ok's **completion**, never start stamp), or no Ok. Joined attempts count again;
a single hung connection can sustain Down. Down evidence lasts 60 s and each observation
renews it. Health Ok clears Down/file-handle evidence and timeout counts. Other read timeouts
never set Down. A 17 s steady-state reply timeline does not flap with the 10 s poller grid;
this is not a guarantee for arbitrary visible-window phase/jitter.

Busy/too_many_open_files from any read is Alert evidence, supersedes Down, and suppresses
connection-closed Down evidence for 20 s. Repeated shed replies sustain it; it expires 60 s
after the last reply. Exhaustion may instead close connections without a shed reply, so the
signal is best effort. Fresh `fds.open >= 0.9 * limit` or increasing `accept_errors` also alerts;
null counters do not imply pressure. Only a health Ok clears this evidence. The client accepts
only the exact null-id Busy/too_many_open_files shed exception (cli.md §3.4).

**Warnings.** Error: StorePoisoned, VerifyFailed, UnknownPublish, UnknownPush, Quarantine,
AttachOutside. Waiting: ConfigRelaxPending. Notice: abnormal LongHold, PublishRunning,
AnchorNotAdvanced, FetchFailed, StaleRefLock, PublishStagingLeft (a publish that no longer runs
left its staging directory; gone once the directory is), and unknown variants. On a 0.2.2 daemon, a
LongHold whose own method is `catch_up`, `old_tree`, `periodic_fetch` or `daemon` is background
activity below 30 min and is excluded from notices; at 30 min it becomes a notice again.
Request methods such as `publish`, `push` and `sync` remain notices. A LongHold with a present,
non-null `origin` (absent/null uses the 0.2.2 fallback),
or any LongHold from a daemon advertising `daemon_status.activity`, is abnormal and remains
a notice. Notice count appears on the status line without changing the icon. Daemon shows
human-readable warning text, with raw variants behind Details. Many error warnings
persist until the cause is addressed and the daemon restarts; the tray has no clearing action.
Alert stays above Waiting; its tooltip adds `, M waiting` only with current contributing inputs,
otherwise `, waiting items not current`.

**Items.** Pending confirm proposals wait; apply proposals wait only when stuck. Deferred adds
one repo item after a non-conflict deferral exceeds 24 h, aggregating sessions not already
listed by stuck apply proposals. ConfigRelax adds one repo item. Conflicts stay agent work at
any age. Pending auto-rebases, waiting installing/waiting_install, and younger non-conflict
deferrals are Syncing; needs_push, publish_unfinished, proposal presence and lock holds are not.
Only after this existing rule selects Syncing may a P-b `activity[]` move add its repo and
monotonic elapsed time to the tooltip, choosing the oldest move when several exist. All move
causes qualify. Without a usable P-b move, the existing fallback uses a `catch_up` entry in
`daemon_status.holds[]` or a `LongHold` with method `catch_up`. Entries
must be at least 3 s old; ages from 3–59 s use seconds, then whole minutes/hours. With several,
use the oldest valid `since`; tickets never appear (G7). This is text only: the menu status line stays
`Daemon running, N sessions` (plus any notices), and no new poll, state, color or priority is added.
All upstream-derived states need `status.upstream` and session-level enrichment. Missing
session enrichment overrides Syncing/Normal with partial Checking but does not hide proposals
or direct workspace conflicts. A legitimate missing per-workspace enrichment does not trigger
Checking. A missing repo can keep partial Checking indefinitely; Home and Daemon list the affected sessions.

The menu shows status, any stale-input line **above** items, and a count-only
"Upstream detail unavailable" line that brings the main window forward without selecting a
session; Home and Daemon both list the affected sessions. At most five items are shown;
tooltip/overflow counts include all items.
Labels contain only fixed copy, proposal numbers, repo names and counts (G7). Retained stale entries carry
`(as of N min ago)` (hours after 60 min); proposals use the oldest sessions/deps contributor,
ConfigRelax uses health, other items use sessions. Deferred folds age into its session-count
parenthesis. Captions are part of the menu diff. Clicks refetch before selecting a target:
`waiting:deps:ID`, `waiting:conflict:REPO`, `waiting:deferred:REPO` (oldest eligible session,
then id), `waiting:relax:REPO` (Daemon), or Home if no current target exists. Open GIT STRATA
only brings the window forward; Quit exits GUI.

**Rendering and assets.** `TrayRenderer` separates policy from painting. One renderer mutex
(off the main thread) covers reading the newest snapshot, modeling, diffing, paint and saving
last state. Unchanged visuals/menus do not call AppKit. C uses a main-thread cache of handler-drawn
non-template NSImages, resolving currentDrawingAppearance for each drawing appearance and
tinting isolated glyph/badge transparency layers. Tooltip and image accessibilityDescription
track state text (description omits the app-name prefix). No subsequent template reflag or
set_visible call replaces the drawn image. Inactive-display dimming is intentionally relinquished.
E (template glyph + dynamic-color, click-through badge view) is the documented fallback;
a whole-glyph tint or one globally selected light/dark PNG does not meet the design.

`icons/src/tray.svg` is the glyph source. `render-tray.sh` generates separate black/alpha glyph
and badge masks at 18/36 px, independent of app-icon `render.sh`. Old template assets are removed.
`render-tray.sh --check` uses the png 0.18.1 example to compare alpha within ±2; masks and palette
also have unit tests. `preview-tray.py OUTPUT` renders every state, six backgrounds, 1x/2x,
color/grayscale using the production palette and creates contact sheets. Palette lives in
`tray_palette.rs`.

C then E passed isolated offscreen appearance probes. Live status-item replicas on two displays,
menu-open highlight, VoiceOver/tooltip overlay, Increase Contrast/Reduce Transparency, and the
30-minute hidden-window acceptance test still require a permitted dev-app manual run. No live
app or daemon was used for this implementation. These are validation gaps, not passed checks.

### 5.9 安全停机、重启与 drain（G9）

daemon 侧（P5）：

1. `drain{on: true, ttl_s}` 开启租约。`ttl_s` 默认 120 s，上限 600 s。未封口时重发 `drain{on:true, ttl_s}` 从当前时刻续期，总时长不设上限（依赖安装可达 60 分钟）。到期、daemon 重启或 `drain{on:false}` 都会解除未封口租约。新的写请求回 `Busy` / `draining`，已接受的请求照常完成，只读与 watch 照常服务。持有租约期间禁止开启新的后台 pass。准入检查、写请求登记和 drain 开启使用同一临界区。回答带 `lease_id`，`daemon_status.draining` 给出 `{lease_id, expires_at, sealed, then}`。

   已有租约时，不带 `lease_id` 的获取请求返回 `Busy draining`，回复不含租约 ID。续期须带获取时返回的 ID。未封口的租约到期、daemon 重启或解租后解除。租约生效时已有的后台轮次可以收尾，新的轮次等待解除。
1a. `drain{seal: true, lease_id, then: "restart" | "stop" | "hold"}` 原子检查租约有效且 `inflight` 与后台持锁者为空。失败回 `Busy` / `not_idle` 或 `lease_lost`，状态保持原样。封口成功后租约不再过期。`restart` / `stop` 封口后立即开始停机，`drain{on:false}` 回 `InvalidInput` / `sealed`。`hold` 保持 daemon 运行并拒绝写入，`expires_at` 为 null，续租不改变状态。匹配的 `drain{on:false, lease_id}` 可以解除 `hold`，缺少或传错 `lease_id` 时回 `Busy` / `lease_lost`。进程退出也会结束 `hold`。
1b. `then: restart` 以 **75**（EX_TEMPFAIL）退出，由 `KeepAlive = { SuccessfulExit = false }` 拉起新进程。`then: stop` 以 **0** 退出，job 保持已加载、未运行，直到下次登录（`RunAtLoad`）或手动 Start。收尾错误写到日志和 `~/Library/Application Support/git-strata/last_shutdown.json`，文件结构为 `{mode, epoch, close_error, at}`。退出码仍由封口模式决定。未封口或在 hold 封口时收到 SIGTERM（如登出、`bootout`、人工 `launchctl kill`）也以 0 退出并记录收尾错误。除主动重启的 75 外，panic、被信号杀死或启动失败才是非零退出。
2. `daemon_status.inflight[]`：每个已接受但未完成的写请求一项：`{method, session?, repo?, phase: queued / confirming / locked / running, started_at}`，覆盖今天 holds / waiters 看不到的阶段（确认框等待中、依赖构建中）。P-b `activity[]` 是用于展示的长任务（包括后台工作），不能替代准入栅栏的 `inflight[]`；drain UI 可展示正在等待的请求所对应的 activity。
3. 收到 SIGTERM：照 daemon.md §5.9 停止 accept、在跑的请求做完、**还在排队的以 `ReadOnly shutting_down` 失败**、订阅者收到 `bye`；plist 的 `ExitTimeOut 900` 给足时间。所以 GUI 必须等 inflight（含 queued）为空才发停机。

**App 监督（supervisor）**。app 进程活着时，只有一个监督者会自动启动停掉的 daemon：app 启动时、窗口被带回前台时（第二次启动、Dock 重新打开、托盘「Open」），以及原生轮询连续两次看到 daemon 不在时各跑一次，同一时间只跑一轮，两轮至少隔 15 s。生命周期操作持锁或安装待对账时跳过。它从不停止任何东西。判断表（`update/registration.rs` 的 `supervise`）：

| job | `last_shutdown.mode` | 登记戳与内置 daemon | 动作 |
|---|---|---|---|
| 任意（daemon 不在） | 有 `stop_intent.json`（读不了也算有） | 任意 | 保持停止：`git-strata daemon stop` 在启动闸门内、bootout 之前持久写下它（job 已卸载时也写；写不进去就不停，回 `stop_intent_unwritable`），`daemon start` 和 app 的 Start 删掉它 |
| 已卸载 | `sigterm` | 任意 | 保持停止（旧版 CLI 不写 `stop_intent.json`，这是它唯一的信号），等手动 Start；只有 `update.json` 的 `app_unload` 证据里记的收尾记录（`prior_shutdown` / `after_unload`）正是当前 `last_shutdown.json` 的 `epoch` 时不算（是 app 自己卸的）。没有 epoch 就当分不清，等手动 Start |
| 已卸载 | 其他 | 任意 | 重新登记（bootstrap 当前 plist） |
| 已加载、无进程、退出码 0 | 任意 | 相同 | kickstart |
| 已加载、无进程 | 任意 | 不同或缺失 | 重新登记，从不 kickstart 换过的二进制 |
| 已加载、无进程、非 0 退出或信号 | — | 相同 | 交给 launchd 节流重启 |
| label 被 disable、无 plist、daemon 有任何回复 | — | — | 不动 |

`git-stratad --version` 与 `codesign` 探测在拿生命周期锁之前跑，各有时限（20 s，`codesign --verify --deep` 120 s），超时就杀掉子进程，所以卡住的 `codesign` 不会让 Start、重启、更新报「正在进行」。拿锁后先看 `update.json`：有安装、回滚或 Move 记录就不动（`require_idle`）。kickstart 前核对已加载 job 的 `program` 和它的 plist `path` 是 app 的 plist（`agent_plist_mismatch`），重新登记前核对 plist 的 `Program` / `ProgramArguments[0]`，指向别的 daemon 就不启动（`agent_program_mismatch`）。登记戳只在 daemon 起来并证明自己就是内置构建后才原子写入：版本相同、声明 feature `daemon.cdhash_running`、且 `cdhash`（运行中映像的 CDHash）等于内置 daemon 的（`registration::serving_verdict` 判为 `Match`）。每次 `daemon_status` 应答都经 `apply_evidence` 处理：`Match` 写戳，版本不同或运行哈希不同（`Mismatch`）、证明不了（`Unconfirmed`，包括 0.3.4–0.3.6 daemon：0.3.6 只有 `daemon.cdhash`，那是路径上文件的哈希）都删戳；没有应答不算证据，戳不动。旧 daemon 照常可用，只是永远不被记为内置构建，下线时会被重新登记。两边都没有 cdhash 时登记戳不算相同。每个改变登记的流程（Setup、Start 的 bootstrap、监督者的重新登记与 bootstrap、重启的重新登记 / bootstrap / 补救、Move 的 bootout / bootstrap、安装的 bootout / bootstrap）都在派发前自己调用 `drop_stamp_before` 删戳，不是 `Launchctl::run` 的副作用；`stamp_drop_enumeration` 测试扫描 app 源码，有派发点上方没有删戳、或有 `RegistrationChange` 没用到就失败。重启的 `check_bundle` 只认 `daemon.cdhash_running`；同版本但运行哈希不同的新进程不算重启后的 daemon，继续等，到时回 `daemon_cdhash_mismatch`，带 `expected_cdhash` 与 `found_cdhash`（Codex r3 #6，mythos 计划第 8、9 片）。30 s 内没起来就留给下一轮记。 Start 遇到 bundle 里的 daemon 与登记不同、旧进程却还在跑时，不发 `kickstart`（旧进程随时可能退出，kickstart 会用旧登记拉起新二进制）：什么都不发，在启动预算内等它。它应答就算启动完成（`action: observed`）；`print` 显示进程没了，就经启动闸门（会遵守期间的 CLI stop）重新登记一次再等；预算用完仍没应答则按超时报错，同样什么都没发（Codex r3 #5，mythos 计划第 5 片）。 重启同样核对 plist 的 `Program` / `ProgramArguments[0]` 是 bundle 里的 daemon：决定重新登记时，拿租约前和封口前各查一次（同时有未结束的 label 变更就回 `Busy launch_in_flight`，不封口）；daemon 停下后、`disable` 前再查一次；bootout 之后、闸门里 `enable` + `bootstrap` 之前再查一次；两次看到已卸载后的补救 `bootstrap` 之前也查。卸载之后才不符时撤回（重新 enable label），回 `agent_program_mismatch`，job 保持停止（Codex r3 #5，mythos 计划第 6 片）。

**启动闸门**。`<config dir>/launch.lock` 上的跨进程 `flock`。CLI `daemon stop` 从写 `stop_intent.json` 一直持有到 launchd 卸掉 job；`daemon start` 在删意图时持有。app 自己发起的每次启动（监督者的 kickstart 和重新登记、重启的 bootstrap 和两次看到已卸载后的补救、安装的补救）都在闸门内先严格读意图、再发 `bootstrap` / `kickstart`；有意图就回 `Busy cli_stopped`，不发。Start 在闸门内删意图并一直持有到自己的启动发出。这样 CLI stop 要么整个在 app 启动之前（app 看到意图不启动），要么整个在之后（它的 bootout 卸掉刚加载的 job）。app 等闸门 15 s，拿不到就回 `Busy launch_in_flight`，什么都不改；CLI `stop` 等 30 s，拿不到也照常停（见下）。Move 的 bootstrap（正向和回滚）也走闸门：被 CLI stop 拦下时什么都不发，记录停在 Start / StartLegacy（不回滚、不算未完成），`git-strata daemon start` 之后再点 Move 就继续。Setup 在发布 config 和 plist 之前取闸门，一直持有到 bootstrap 发出：点击之前就有的 stop 意图由这次 Setup 删除（同 Start），Setup 期间新记录的则回 `cli_stopped`，什么都不发布，Setup 仍可再点（Codex l2r1 #1）。安装自己的启动（换完 bundle 后的 bootstrap/kickstart、补救、回滚、恢复）也走这道闸门；被 CLI stop 拦下时事务留着，等 Start（恢复界面的 Start 会先删意图）或 `daemon start`。每次启动发出前，若还有未结束的 label 变更就回 `launch_in_flight`；发出后一直持有闸门，直到 launchctl 子进程退出；每次启动从读意图起连同派发总共最多持有 20 s（派发前等之前的 label 变更最多 2 s），远低于 CLI stop 的 30 s（Codex l2r1 #2）。超过还没退出就留下 `launch_inflight.json`（下一次顺利的启动删掉它；标记在派发前写入，写不进就不派发，回 `launch_marker_unwritable`）。app 对改变登记的 launchctl 子进程有硬上限：派发后 60 s 发 SIGTERM，再过 10 s 发 SIGKILL。按 mtime 75 s（上限加余量）内标记有效；过了 75 s，只有仍能看到本登录的 label 变更 launchctl 进程（`pgrep -f` 固定模式，5 s 上限；失败不延长等待，但 stop 仍会复查）时才算还在。CLI `daemon stop` 最多等 75 s：标记在此期间失效就照常停；到时仍有效，或标记已过上限但子进程还在（app 已死，不再有人管它），就不再等，直接写意图、bootout，然后在闸门和意图都持有的情况下复查最多 15 s，期间 job 再被加载就再 bootout，回复带 `ahead_of_launch`、`rebootouts`，子进程到最后还在则带 `launch_child_running: true` 并在 stderr 提示再停一次（peilin 的决定，mythos 计划第 4 片）。pgrep 失败不再算“没有”：过上限的标记加失败的查询也照常复查（`launch_child_unknown`）；复查里每次 bootout 都等 launchd 确认卸载，结束时 job 仍在就回 `bootout_wait`，不报成功（Codex l2r2 #3）。复查每一轮先看子进程再看 job，所以子进程退出后总还有一次 job 观察；app 一直持有闸门时 stop 不经闸门照常进行（`launch_gate_held`），复查期间闸门仍被持有就算子进程还在（Codex l2r1 #2）。只做 bootstrap 的重新登记记录（`bootstrapping`，job 原本就已卸载）恢复时从不 `enable`：那个流程没禁用过 label，此时看到的禁用是别人的栅栏（Move 的或用户的），只等子进程结束就关记录（Codex l2r1 #4）。Move 每次信任栅栏前先确认之前的 label 变更都已结束，再读禁用状态（Codex l2r1 #4）。安装在被动等待后拿回锁失败（`update_owner_changed`，或事务已不是这次的）时不再发 `prepare:false`：它不带 owner，会清掉接手者的软阶段；自己的由 120 s TTL 兜底（Codex l2r1 #8）。

**卸载证据**。重新登记写 `reregister` 记录的同一次编辑里也写 `app_unload` `{prior_shutdown, after_unload, plist, at_ms}`：开始时和确认 bootout 之后 `last_shutdown.json` 的 `epoch`（没有就用 `at`）。它不是属主，`require_idle`、Move、安装都不看它。对账和成功都不删它（删掉记录后崩溃也还在），Start 删，下一次重新登记覆盖。app 自己的 bootstrap 成功后记 `bootstrapped: true`：此后 job 是 app 加载的，再次已卸载而没有新 epoch，说明是别人（旧版 CLI）把一个已加载、没在跑的 job bootout 了，保持停止。daemon 在启动等待（store、卷权限）中收到 SIGTERM 也写一条 `sigterm` 收尾记录，所以旧版 CLI 在那时的 stop 也有新 epoch。

**重新登记写日志**。每次重新登记（重启换 daemon、监督者、Start）在 `disable` 之前先往 `update.json` 写 `reregister` 记录 `{phase, was_enabled, plist, requested_ms}`，看到 launchd 卸掉 job 后 phase 改为 `booted_out`，`enable` + `bootstrap` 成功后删除；中途失败时重新 enable，enable 成功才删。记录还在时 `require_idle` 回 `Busy reregister_pending`。Start 和监督者拿到生命周期锁后先对账：原来是启用的就 enable 并复查，删记录；对账本身不 bootstrap（Start 自己加载，监督者按上表决定）。本进程或更早进程的 `launchctl disable`、`enable`、`bootout`、`bootstrap`（超时后仍在跑的也算；跨进程用固定的 `pgrep`，只匹配 `/bin/launchctl`、本登录的 `gui/<uid>` 和这个 label）还没结束时，记录一直留着。重新登记遇到事先就被 disable 的 label 直接拒绝（`agent_disabled`），什么都不改。job 本来就已卸载时只发 `bootstrap`（不发多余的 `enable`），同样先写 `phase: "bootstrapping"` 的记录；成功路径也只在没有未结束的 label 变更时才删记录。Move 每次核对栅栏（`confirm_disabled`）除了 label 是 disabled，还要求没有未结束的 label 变更，否则 `move_mutation_outstanding`，在 bootout 之前停下并恢复。这样「disabled」只表示用户自己或进行中的流程设的栅栏，不会是被打断的重新登记。Start 遇到已加载、无进程、而内置 daemon 与登记戳不同（或没有登记戳）时，走同一个带日志的重新登记，不再 kickstart 换过的二进制。


GUI 的 `daemon_restart`、升级与 Move 按以下顺序执行（支持 `config.reload` 的收紧仍走热加载）。

1. 运行中的 daemon 先核对 `daemon.drain` 与 job 身份，再 `drain{on:true}`。已加载但未提供服务的分支跳过 drain 与封口，走第 4 步的核验。
2. 等 `inflight` 与后台持锁者为空，封口前每 30 s 续租。等待时可以 `Cancel`，用 `drain{on:false}` 解除。确认中的请求显示 "Waiting for someone to answer a Touch ID prompt"。
3. 同一二进制的重启用 `then: "restart"`，然后等 launchd 拉起新进程。若 bundle 内的 daemon 版本或 cdhash 已变，改用 `then: "stop"` 并按 §5.7 重新 bootstrap，不要让 KeepAlive 或 `kickstart` 在旧 job 里拉起新二进制。`daemon_stop` 用 `then: "stop"`，由 daemon 自行退出并保留已加载的 job，GUI 无需调用 launchctl。界面写明 "The daemon will start again at your next login."。需要启动时走 §5.7 的幂等启动。升级封口用 `then: "stop"`，Move 用 `then: "hold"`，接着取得第 4 步的栅栏。封口回 `not_idle` / `lease_lost` 时回第 1 步。
4. **核验并取得栅栏**。
   - 升级等待 `print` 无 pid、最后退出码为 0、socket 拒绝连接且 `daemon.lock` 可拿。残留 socket 文件可以保留。记录先前启用状态，`disable`，再复查停稳后 `bootout`。发现未封口的新 pid 时恢复记录的启用状态，回第 1 步。
   - Move 的 `hold` 先持久化 pid、`started` 与 `lease_id`。`disable` 前、`bootout` 前和恢复时都核对 `daemon_status` 中的同一 pid、启动时间与 `hold` 封口，还要与 `print` 的 pid 一致。核验通过才 `bootout`，由其 SIGTERM 关闭已封口的 daemon；卸载前核验不通过则恢复记录的启用状态，重新 drain。
   - 已加载但未提供服务的 job 先记录启用状态再 `disable`，读 `print` 两次、间隔 5 s，均无 pid，同时确认 socket 拒绝连接且锁可拿，才 `bootout`。该分支允许任意最后退出码；Move 的程序缺失分支在 `disable` 前也做同样核验。发现 pid 则恢复记录的启用状态，按运行中处理。
   - **执行并确认卸载**。发出 `bootout` 前最后一次 `print` 必须仍指向登录 home 的 plist，并与已核验的 pid 或无 pid 状态相符。无 pid 时，仅在报告 `not running` 或 `spawn scheduled` 时确认当前无进程。无法识别的状态按探测不确定处理。若已明确未加载，跳过发命令。以 `print` 读到的 job 退出时限轮询，单次调用仍限 15 s。只有 §5.7 的明确未加载结果才允许继续。只有 `bootout` 子进程已非零退出，且退出时限过后相隔 5 s 的两次 `print` 均确认 job 已加载并指向预期的 plist，pid 相同或均无 pid，才判定为明确失败。此时可恢复先前启用状态；Move 还可以用匹配的 `lease_id` 解除 `hold`。其余结果均视为未确定，保留禁用状态与 `txn` 或 `move` 记录，并显示原因与手动步骤。
5. 确认卸载并验证安装或恢复的 bundle 后，先恢复记录的启用状态，再 `bootstrap`。重启和启动完成时核对 `daemon_status` 版本及应答 pid；有前任进程时还要核对 pid 已变、`started` 更新。`last_shutdown.json` 包含 `close_error` 时，显示 "The daemon reported an error while shutting down" 与日志位置。

## 6. 失败与恢复

| 情况 | 表现 | 恢复 |
|---|---|---|
| socket 不在 / 拒绝连接（`CallError::Down`） | 全局横幅 "Daemon isn't running"，数据冻结显示并标灰、标注时间；按 §5.7 的五种状态说明原因 | `Start daemon`（幂等启动） |
| watch 断开 / 45 s 无心跳 | 状态栏从 "Live" 变 "Reconnecting…"，切到轮询 | 自动重连；重连后按握手补发或快照 |
| `store_unavailable`（daemon 在退避重试） | Daemon 屏说明正在重试与原因，附 TCC 引导 | 授权后自动恢复 |
| `Busy draining` | "The daemon is finishing work before a restart." | drain 结束或到期后再试 |
| `Busy daemon_busy` / `move_daemon_busy` (pre-check) | The refusal text plus "Blocked by: …" from `detail.blockers` (for a move, `detail.drain.blockers` under `move_restored`): a request waiting for Touch ID, or, on a daemon without the soft phase, work 30 s old. No lease was taken. | Try again when the work finishes |
| `Busy drain_timeout` / `move_drain_timeout` (3 min) | The same list. The lease was released and writes are open again. | Try again when the work finishes |
| `Busy too_many_watchers` | 降级为轮询，状态栏写明 | 无需操作 |
| 写调用 `Unknown` | 不重试，标记结果未知 | 照 README "Error codes and what to do" |
| Touch ID 取消 / 超时 / `prompt_in_progress` | §5.4 第 6 条 | 可再点一次 |
| 计划过期（G2，含 `remote_changed`） | 对话框作废并重取 | 重新确认 |
| 部分成功 | 逐仓库结果（§5.4） | 按每行的 reason 处理 |
| 新 daemon 起不来（升级 / 迁移后） | 显示退出码、日志 `~/Library/Logs/git-strata/daemon.log` | §5.7 回滚 |
| 新 daemon 还在启动（一直回 `Busy starting`：打开、检查或迁移 store，或在恢复） | 显示当前阶段；这段时间不计入启动预算，不算失败，也不回滚。满 10 分钟仍未就绪时，Start 写明 daemon 仍在启动，重启、Move、Setup 以 `startup_pending` 结束，更新继续等 | 更新无需操作；其余稍后点 `Finish restart` / `Finish move` / `Finish setup` 复核 |
| 迁移时旧 daemon 不回答（fd 用尽 / EMFILE、连不上、`daemon_status` 5 s 超时、EOF；或 `status{all:true}` 60 s 超时） | 按情形分开措辞（§5.7 迁移第 3 条 ③）：连不上 / EOF → "…closed the connection without answering — it may have run out of file descriptors."；5 s 超时 → "…did not answer within 5 seconds — it may have run out of file descriptors or be stuck."；60 s 超时 → "…is answering, but listing session status took longer than 60 seconds — it is probably busy."；都列出已做的核对 | 不迁移、socket 改回原名；人重启旧 daemon 后 `Retry`，或手动迁移（§5.7 迁移第 3 条 ③） |
| GUI 崩溃 | 未封口的租约到期自动解除。已封口的 hold 持续拒绝新写入，直到应用用记录的租约解除或 daemon 收到 SIGTERM。 | 重开 GIT STRATA 继续或取消迁移。 |

**打包与签名**（D3）：

- **ad-hoc**（`codesign -s -`）：designated requirement 就是 cdhash，每次更新都变，TCC 授权每次更新都丢。只给从源码自己构建的开发者用。
- **稳定的自签名身份（选）**：项目生成一个长期自签名代码签名证书，私钥只放在 GitHub Actions secret，release.yml 用它签三个可执行文件。自签名证书就是它自己的根，codesign 写出的 DR 形如 `identifier "…" and certificate root = H"<证书 SHA-1>"`（本机用一次性钥匙串实测，r3.7；r3.6 写的 `certificate leaf` 不对），identifier 与证书不变时 TCC 授权预期跨更新保留——**这一条与「授权记在哪个名字下」都由 P-pack 实测**，不当作已知事实。代价：Gatekeeper 仍当它是身份不明开发者（§5.6 第 0 步）；证书泄露 = 别人能签出 TCC 认作同一程序的二进制，所以私钥只在 CI；轮换会让所有用户重新授权一次。从源码构建的用户用 `apps/desktop/scripts/make-signing-identity.sh` 生成自己的身份。
- **私钥只在 GitHub secret，本机不留备份（D16）**：`make-signing-identity.sh` 在 `$TMPDIR` 下的私有临时目录（700）里生成密钥、证书与 .p12，裸 `key.pem` 一打进 .p12 就覆写删除；再把 .p12 导入同一目录里的一次性钥匙串，确认它是代码签名身份且 SHA-1 对得上——这个钥匙串不加入搜索列表、不设为默认，脚本前后比对 `security list-keychains -d user` 与 `default-keychain -d user`，变了就报错退出；登录钥匙串从不碰。然后只打印三条命令（`gh secret set STRATA_CODESIGN_P12`、`gh secret set STRATA_CODESIGN_P12_PASSWORD`、`gh variable set STRATA_CODESIGN_CERT_SHA1`）与核对命令，不上传。peilin 确认上传后，脚本列出要删除的每个文件并问 y/N，答 y 才删一次性钥匙串（`security delete-keychain`）并覆写删除 .p12、其 base64、口令与证书；答 N 或直接回车就保留并打印位置与删除命令。中途出错也先列出、再问。APFS / SSD 上覆写不能保证旧块消失（写时复制），剩下的靠 FileVault。**后果**：secret 一旦丢失（仓库删除、误覆盖、账户问题），无法恢复，只能生成新身份；新身份 = 新 DR，所有用户重新授权一次（「可移除宗卷」等 TCC 框重弹），与轮换相同。测试：`apps/desktop/scripts/tests/test-make-signing-identity.sh` 用假的 `security` 跑完整流程（5 种情形：确认删除、拒绝删除、EOF 默认不删、身份导入失败、搜索列表被改），不碰任何真钥匙串，P-pack 工作流的构建任务里也跑。
- **为什么这是现在就要的**：10-27 下午每次重编 git-stratad（未签名 = 链接器的 ad-hoc 签名，DR 是 cdhash）都会重新弹出「可移除宗卷」的 TCC 框——TCC 看到的是一个新程序。稳定身份就是为了让 DR 只含 identifier 与证书，与构建内容无关。
- **签名标识**：app `io.github.dickwu.git-strata`；git-stratad `io.github.dickwu.git-strata.daemon`；git-strata `io.github.dickwu.git-strata.cli`；P-pack 用的探针 `strata-pack-probe` 是 `io.github.dickwu.git-strata.pack-probe`（只在 P-pack 构建里，P6 的正式 bundle 不带）。都用 `--options runtime --timestamp=none`，由内向外签，最后签 app，`codesign --verify --deep --strict` 收尾。不交给 tauri 签 sidecar：它对 externalBin 的 identifier 控制不可靠；P-pack 先构建无签名的 `--bundles app`，再由 `pack/assemble.sh` 放入二进制与 LaunchAgent plist、签名、核对 DR、做 DMG（hdiutil UDZO，内含 /Applications 链接，DMG 也签）。P7 再评估改用 tauri-action。
- **CI 里的身份**：`pack/import-identity.sh` 把 p12 导入 `$RUNNER_TEMP` 下的临时钥匙串，并把该钥匙串加进用户搜索列表（macOS 15 上仅 `codesign --keychain` 不可靠），默认钥匙串不变，也不写入登录钥匙串；核对证书 SHA-1 等于仓库变量后才签。签名步骤之后（含失败，`if: always()`）跑 `import-identity.sh --restore`，恢复原来的搜索列表并删除临时钥匙串。导入脚本若在改搜索列表之后失败，也由 EXIT trap 恢复并删除。测试：`apps/desktop/scripts/tests/test-import-identity.sh` 用假的 `security` 覆盖成功导入与 `--restore`、导入后无身份、SHA-1 不符、默认钥匙串被改、无备份时的回退，不碰任何真钥匙串；P-pack 工作流的构建任务里也跑。DR 核对：自签名时每个二进制的 DR 必须含 `certificate root = H"<SHA-1>"`（或 leaf）且不含 cdhash，否则构建失败。
- **updater**：tauri-plugin-updater 用 minisign 签**下载的更新包**（`.app.tar.gz`），app 内嵌公钥，下载后先验签再安装。`latest.json` 清单本身**不签名**，靠 HTTPS（GitHub Releases）取得；清单里的版本号、说明、下载地址可被能篡改清单的人改，但包的签名对不上就不会安装；updater 只接受比当前更高的版本，不会被引导降级。minisign 私钥只在 CI；丢失私钥 = 已安装的用户只能手动下载新版。minisign 与 codesign 互不相干。
- app 内下载的更新是否还带 quarantine、是否触发 Gatekeeper，由 P-pack 验证。
- **分发**：只走 GitHub Releases（`.dmg` + `latest.json`），照 R2 的 publish.sh / release.yml / ci.yml。R2 的做法（r3.7 读过其仓库）：
  - release.yml：`v*` tag 或手动触发；先建（或复用）草稿 release，再按矩阵（macOS aarch64 / x86_64、Windows、Ubuntu，max-parallel 1）用 setup-bun、rust-toolchain、rust-cache、`bun install --frozen-lockfile`，由 `tauri-apps/tauri-action@v0` 构建并上传到草稿，`includeUpdaterJson` 生成 `latest.json`。
  - ci.yml：推送 / PR 到 main 时跑 `bun run check`、`cargo fmt --check`、clippy `-D warnings`、`cargo test`、`bun tauri build`，上传 dmg 与 .app 作为 artifact。
  - homebrew.yml：release 发布后下载 DMG、算 sha256，写 dickwu/homebrew-tap 的 cask。
  - publish.sh：改四处版本号（package.json、tauri.conf.json、Cargo.toml、Cargo.lock），要求先有发布说明，提交、打 tag、推送；CI 完成后用脚本发布草稿。
  - **R2 在 macOS 上不做代码签名也不公证**（没有 APPLE_* 变量，只有链接器 ad-hoc 签名）；它只用 minisign 给 updater 包签名。git-strata 的 daemon 要 TCC 授权，所以这一点**不照搬**，改用上面的稳定自签名身份。
  - **secret 名**（只记名字）：R2 用 `TAURI_SIGNING_PRIVATE_KEY`、`TAURI_SIGNING_PRIVATE_KEY_PASSWORD`、`HOMEBREW_TAP_TOKEN`、`GITHUB_TOKEN`。git-strata 用 `STRATA_CODESIGN_P12`（p12 的 base64）、`STRATA_CODESIGN_P12_PASSWORD`、仓库变量（非 secret）`STRATA_CODESIGN_CERT_SHA1`；P7 再加与 R2 同名的 `TAURI_SIGNING_PRIVATE_KEY(_PASSWORD)`，Homebrew 若要做再加 `HOMEBREW_TAP_TOKEN`。值由 `make-signing-identity.sh` 在 peilin 本机的临时目录里生成，脚本只打印 `gh secret set` / `gh variable set` 命令，不上传；确认上传后删除本机副本（D16）。
- **GUI 自身不需要 TCC 授权**（G5）。
- **以后有了 Developer ID**：换证书 = DR 变 = 所有用户重新授权一次；公证后第 0 步可删。

### Desktop updates from 0.3.0

- **D-U1 (fixed `desktop-updater` tag) is superseded.** The stable feed is
  `https://github.com/dickwu/git-strata/releases/latest/download/latest.json`.
  The release workflow signs the assembled app archive with a version-bound
  signature and attaches the archive, signature and manifest to the draft
  release.
- **D-U3 (no opt-out toggle) is superseded.** **Check for updates automatically**
  in Settings defaults to on and can be turned off. **Check for updates** is
  available in the menu bar and the ⌘K command palette. A release app checks
  after 15 seconds, every six hours, and on wake when a check is due. GitHub
  receives an IP and updater User-Agent for the feed check and the archive
  download. Debug and translocated builds have checks disabled.
  The archive download installs a rustls CryptoProvider before the plugin
  client is built (the plugin otherwise only does this in `check()`), shows
  byte and percent progress, fails after about 30 seconds with no new bytes
  or after 15 minutes overall, and can be cancelled before anything is
  written. A timed-out, stalled, cancelled, or unexpectedly failed download
  leaves the installed app untouched.
- **By-hand updates.** When the installed app is below the feed's
  `git_strata.min_updatable_from`, the offer carries `manual_download_url`
  and the confirmation dialog says why: the installed version, the feed's
  optional plain-text `manual_reason` (control characters folded to spaces,
  at most 400 characters, rendered as text), the floor, and three steps (quit
  from the menu-bar icon; `brew upgrade --cask dickwu/tap/git-strata-desktop`
  with a Copy button, or the disk image; reopen and choose Restart daemon).
  `update_state` skips the install preflight (launchctl, codesign,
  `--version`) for such an offer, since it can never be installed from the
  app.
- **Agent skill.** Existing global copies refresh automatically by default.
  After an install I can also choose **Update git-strata skill**. The native
  runner invokes `/Applications/GIT STRATA.app/Contents/MacOS/git-strata`
  with the two arguments `skill update`, a verified login home and the fixed
  updater environment. The Terminal fallback copies `git-strata skill update`.
  The dialog distinguishes changed copies, a current installation and a
  missing skill. If a later step fails, I can still see completed updates
  and backup paths beside the CLI error.
  A first install remains an explicit `git-strata skill install`.

The app protects its `update.json` check, Move and transaction records with
one sibling `update.lock` across read, edit, rename and directory sync. A saved
transaction takes precedence over a ready offer. `update_state` returns the
transaction identifier, restart timing, eligible versions and recovery
actions when verified. `strata://update-state` signals a ready-state change,
and `strata://update-check-result` carries a manual tray check's result.
`strata://update-settings-get` and `strata://update-settings-set` request
preference reads and writes. `strata://update-settings` returns the result.
A pending schema decision is bound to its native request and target schema.

The journal records the `disabling` phase before submitting disable, the
exact kept app and candidate paths during bundle recovery, and the startup
anchor and elapsed budget during a permission pause. Unknown phases preserve
the journal for recovery. An uncertain unload retains the fence. A vanished
App before the swap can unwind only after rechecking the socket and instance
lock. An acknowledged schema rise may make rollback unavailable.

Permission waits and the lifecycle lock. Install releases the lifecycle
lock for every permission wait while a transaction is open, journal or
not; with no open transaction the wait keeps the lock and is bounded by
the 150 s start budget (`waiting_permission`). Recovery start and rollback
take the lock the same way as an update. Only the same transaction may take
the lock back: same id, same phase and the same rollback attempt (this
App's own Cancel moving to `cancel_after_stop` is the one allowed change);
anything else is `Busy update_owner_changed` (closed: `update_txn_unexpected`).
Restart suspends its 150 s budget only for a daemon that is still starting
(below), never for the prompt. When the budget ends on the
permission prompt and launchd's new process (a new pid, verified against
the plist and program) waits on it, the restart ends `permission_pending`:
no registration stamp, closable, with Finish restart. That click reads one
status: the same pid serving the expected version (and hash, from a daemon
that reports it) stamps and ends `done` with no launchctl change; the
prompt still open on the same verified job ends `permission_pending`
again; anything else forgets the pending restart and restarts normally.
The pending record lives in memory only. Restart's countdown runs through
the prompt as well: its progress and snapshot carry `permission_pauses:
false`, and neither the native timing nor the WebView pauses for
`waiting_permission` then (Install, which releases the lock while waiting,
keeps the pause).

Move and Setup verify the same way: the prompt spends the 150 s budget, so
the command's lifecycle lock is always bounded. When it ends on the prompt
while launchd runs the expected program with a pid, the operation ends
`permission_pending` (never a rollback, never "incomplete"). Move keeps its
record in `verify` (or `verify_legacy` during a rollback), so Finish move
resumes at that phase and only re-verifies; the open record still blocks
other lifecycle actions until then. Setup remembers the app version in
memory; Finish setup re-verifies while launchd still runs that job from this
login's plist, and otherwise runs a normal setup (a repeated bootstrap used
to fail with `setup_agent_loaded`).

A daemon that is still starting. While the daemon answers `Busy` /
`starting` it is opening, checking or migrating its store, or recovering,
and that can take minutes. Start (30 s), Restart, Move, Setup and an update
(150 s each) charge their budget only for the time without that answer
(`StartWait` in `src-tauri/src/service/start_wait.rs`), and the countdown
pauses with it. A wait still ends after 10 minutes in all
(`STARTING_CAP`), so no command holds the lifecycle lock without a limit.
That end is not a failure: Start returns `Busy still_starting`, and Restart,
Move and Setup end `startup_pending` with the daemon's stage. Finish
restart, Finish move and Finish setup then work as after
`permission_pending`. Move rolls back for silence or a real error, never for
a daemon that is starting. An open update does not end there, because only
this wait closes its transaction before the next launch of the app: it stays
in `waiting_startup`, and past the cap it releases the lifecycle lock
between polls, as on the permission prompt. Only silence for the rest of the
budget fails it. When the app is opened again during the wait, the daemon's
first answer judges the time in between, so a long migration is not a
timeout.

Between processes (Codex l2r2 #7). Right after access is allowed launchd
can show the job loaded from this app's plist and program without a pid
before it respawns. Restart and Setup read that as "awaiting its pid", not
as gone: Finish restart keeps the pending restart (no new drain) and Finish
setup keeps its token (no `setup_agent_loaded`); a wait that ends there, or
on a transient status error after the prompt, is still `permission_pending`.
Only an unloaded job or another registration forgets them. Finish move
(Codex l2r2 #8) re-reads the job when the answering daemon's pid differs
from launchd's first read (a respawn between the two reads); a mismatch
that is still only that race keeps verifying (and a pending verification
pending) until the budget ends, never a rollback of a healthy daemon.

Saved work outside the Versions probe (Codex l2r2 #9). `update_state`
publishes `move_pending` (a saved Move record) and `setup_active` /
`setup_pending` (native Setup) on the snapshot itself, so a failed launchctl
Versions probe, which drops `version_details`, never unmounts Resume move or
Finish setup.

Known limitation (mythos §3, item 7, deferred): a 0.3.4 to 0.3.6 CLI
`daemon stop` that runs while the app has unloaded the job but not yet
re-bootstrapped it (an app crash in between) writes nothing, so the next
launch starts the daemon once. A second `daemon stop` holds. The 0.3.7 CLI
records the stop intent before checking the job and closes the window. This
is the only frozen-CLI case left: a stop of a job the app loaded or verified
is recognised (Codex l2r3 #3, below), but a stop of a job that is already
unloaded changes nothing launchd or the daemon can show.

Launch evidence (Codex l2r2 #4). Every launch the app makes on its own
journals that it was dispatched before the launchctl call, with the
shutdown record's identity at that point: the supervisor's first bootstrap
of a job that was not loaded (`update.json.app_unload`, `kind: bootstrap`,
`launch: dispatched`), a re-register or Restart (`launch: dispatched` on the
app's own unload evidence), the forward Install start
(`txn.launch_dispatched`, `txn.launch_baseline`) and a rollback's bootstrap
(saved with its admission, `rollback.launch_dispatched`). A launch that
returns an error is cleared only when it cannot have landed (nothing was
dispatched, or its launchctl child exited with a failure status before its
deadline and launchd has no job; Codex l2r3 #2: a timed-out child stays
uncertain even when launchd shows no job, since it may have landed and been
booted out before the error was classified). So an
app that dies at any point after dispatch, or a child that outlives its
deadline, leaves an uncertain launch, and an unloaded job with no new
shutdown record is then someone's bootout (a 0.3.4 to 0.3.6 CLI records
nothing): the supervisor and Install recovery leave it down until Start,
and startup reconciliation leaves a rollback's stopped launch down until
Roll Back. The cost is the rare crash between the record and the call: that
launch also waits for Start.

Revalidation right before dispatch (Codex l2r2 #5). Start reads the build
check and the plist's program after it holds the lifecycle lock and the
launch gate, so a daemon replaced while it waited is re-registered, never
kickstarted, and its bootstrap refuses a plist that names another program.
Move compares the saved plist bytes, and Install validates the bundle and
plist, inside the gated dispatch.

The stop seen at the click (Codex l2r3 #1). Start, recovery Start and Setup
read the recorded CLI stop when the command begins and, under the launch
gate, remove only that observation. A stop recorded after the click (during
recovery Start's five-second gap, Start's journal reconciliation or the
Setup folder picker) holds: `cli_stopped`, nothing launched. Re-register and
Restart re-read the intent after `enable`, right before `bootstrap`, so a
stop that went ahead of a slow `enable` is honoured too.

Frozen-CLI stops of a job the app loaded (Codex l2r3 #3). Start's bootstrap
of an unloaded plist and first Setup's bootstrap are journaled like the
supervisor's first bootstrap, so a 0.3.4 to 0.3.6 CLI's bootout of the new
job before its daemon records anything holds. A changed-build Start that
watches the old process treats the whole job leaving launchd as a stop, not
a process exit. Install's rollback handoff, the rollback's own start and
`finish_old` know the job was verified running or loaded by them: an
unloaded job is a stop, never healed; the handoff and `finish_old` close the
transaction and record the stop for the supervisor (`app_unload` with
`bootstrapped`), so it stays down until Start. Move's verification treats
the job leaving launchd as a stop (`move_daemon_stopped`): no rollback, the
record goes back to its start phase, and Resume move starts it again (after
`git-strata daemon start` when a current CLI recorded the stop).

The stop sampled at the command boundary (Codex l3r1 #1). Recovery Start
reads the recorded CLI stop in the native command itself, before it
discovers the rollback scope or reads the update document, and passes that
sample to the coordinator. A stop that a 0.3.7 CLI records during that
preflight (it returns `already:true` for an unloaded job) is therefore after
the click: it holds, `cli_stopped`, nothing launched.

The final recheck before bootstrap (Codex l3r1 #2). A journaled bootstrap
checks the plist's program and the recorded CLI stop, commits its dispatch
evidence (which may wait on the update lock), and then checks both again
immediately before the launchctl call. A plist replaced, or a stop recorded,
during that wait is never bootstrapped. Dispatch is marked only after the
final check passes, so a refused final check is undispatched: no uncertain
launch is left behind (`agent_program_mismatch` or `cli_stopped`).

A shipped app on the other side of the rollback handoff (Codex l3r1 #4).
The restored app reads the handoff with its own code. A 0.3.6 app that finds
`Relaunching` bootstraps a job a frozen CLI unloaded, and 0.3.4 / 0.3.5 wait
it out and leave the transaction open. So when the previous version is older
than 0.3.7, the outgoing app closes the verified handoff itself: it writes
the previous bundle's registration stamp (`{version, cdhash}` in format 0,
which 0.3.6 matches and this version never reads as evidence) and removes
the transaction before relaunching. With no transaction, 0.3.6 leaves a down
daemon whose stamp matches its bundle stopped, and 0.3.4 / 0.3.5 do nothing.
If the stamp cannot be written for a 0.3.6 restore, the rollback fails with
`update_handoff_unrecorded` and nothing is relaunched (Codex l3r2 #2b); for
0.3.4 / 0.3.5, which never read the stamp, the transaction is closed without
it. A 0.3.7 or later restored app keeps the handoff and its own
stop-aware wait.

Absence is resolved on two reads (Codex l3r1 #6). A single read of Move's
verification that finds no job, whether a poll's first read or the PID
re-read after a respawn, is unresolved: it keeps a pending verification
pending and is never an identity failure. The next read confirms it; at the
deadline, verification takes that confirming read before it returns
`move_verify_timeout`, the identity error or `permission_pending`. Confirmed
absence is `move_daemon_stopped`, so a frozen stop on the final poll neither
rolls a forward Move back to the formula daemon nor fails a restore. Only a
re-read that observed a PID still different from the reply counts toward the
corroborated mismatch (`race_streak`); a failed re-read, or one that finds
the job loaded without a PID, does not. When
launchctl itself fails on the deadline's confirming read, the absence is
unconfirmed: verification returns `move_verify_inconclusive`, never a
timeout, identity error or `permission_pending`, so nothing rolls back or
fails, and the record stays in `Verify`/`VerifyLegacy` for Resume move to
check again.

A verification that saw launchd's job for its program and still fails
(timeout, identity or schema error) confirms the registration before the
caller acts on the failure (Codex l3r2 #4). A frozen stop can land inside
the final poll's status RPC, after that poll's job read saw the job, so the
deadline has no absent read to resolve. Two reads without the job then
return `move_daemon_stopped` (the forward Move goes back to `Start` and keeps
the bundled plist; the restore goes back to `StartLegacy`), and an absent
read whose confirming read fails returns `move_verify_inconclusive`. When
launchctl fails on the first of those reads, the original error stands and
the rollback's own fenced reads decide.

## 7. 测试清单

| 测试名 | 断言 | 来源（矩阵行 或 新增） |
| --- | --- | --- |
| `client::call_maps_errors_like_cli` | P0：strata-client 的 `call` 对 ok / StrataError / UnknownMethod / 断连 / id 不符的映射与原 cli rpc.rs 一致 | 新增（cli rpc.rs 今天没有单元测试，映射只在端到端里跑；测试写在 strata-client 里，cli 文件不动） |
| `cli_tests_unchanged_after_extract` | P0：git-strata 全部既有测试不改一行通过 | 新增（验收） |
| `client_builders_parse_as_daemon_params` | 每个参数构造函数的输出能被 daemon 的 `deny_unknown_fields` 参数结构解析 | 新增 |
| `client_replies_ignore_unknown_fields` | 回答类型对多出来的字段不报错，对缺少的必需字段报错 | 新增 |
| `daemon_md_method_table_matches_rpc` | 每期更新：方法表与 rpc 一致（21 → 26 → 27 → 28） | 既有，按期修改 |
| `status_summary_skips_drift` | `status{summary:true}` 不调用 drift / shadow_drift / open_files（test-seams 计数为 0） | 新增 |
| `changes_matches_cli_local_diff` | `changes` 与 cli 本地 session-vs-base 结果相同 | 新增 |
| `diff_text_limits_and_kinds` | 超过 `max_bytes` → too_large；二进制、缺失、符号链接各自的形态；非法路径 → InvalidInput | 新增 |
| `allocations_lists_refs` | 新建两个会话共用一个基线：allocations 显示一个 base_gen 被两个工作区引用 | 新增 |
| `push_plan_includes_dest_url` | push_plan 的 URL 与 shown 和 impl/v1 门内复核用的一致；改 pushurl 后 push → `remote_changed` | 新增（依赖 impl/v1） |
| `publish_plan_detail_lists_commits` | detail 里的提交与 publish 实际发布的一致；不同的 `plan` → `plan_changed` | 新增 |
| `pending_prompt_visible_during_require` | 脚本化 Confirmer 挂起时 daemon_status 显示 pending_prompt；第二个确认 → `prompt_in_progress` | 新增 |
| `deps_approve_planned_mismatch` | `planned` 与锁内重算不同 → `plan_changed`；`sessions: null` 与列表语义不变 | 新增 |
| `config_relax_revision_mismatch` | revision 不同 → `config_changed` | 新增 |
| `watch_first_request_only` | 同一连接先发 status 再发 watch → rpc Failed | 新增 |
| `watch_handshake_replay_contiguous` | since 在日志内：补发 N+1..H 再接实时，seq 无空洞无重复 | 新增 |
| `watch_resync_cases` | since 为 null / epoch 不同 / seq 超前 / 早于日志 → `resync: true` | 新增 |
| `watch_slow_reader_closed_not_blocking` | 不读的订阅者被关闭，写处理函数的耗时不受影响 | 新增 |
| `watch_write_timeout_closes` | 写超时后连接关闭，没有半行之后的数据 | 新增 |
| `watch_shutdown_joins_fast` | 有订阅者时 SIGTERM，daemon 在 1 s + 写超时内退出 | 新增 |
| `watch_stops_on_external_term` | 有订阅者时只置 `external`（模拟 SIGTERM，不调 request_stop），订阅者收到 `bye`，`serve` 在 1 s + 写超时内返回 | 新增 |
| `drain_lease_renew_and_expire` | 续租延长到期；不续则到期解除；`lease_id` 不符时 GUI 流程回到第 1 步 | 新增 |
| `drain_seal_atomic` | 并发：写请求与 `seal` 竞争，要么写被 `Busy draining` 拒、要么 seal 回 `not_idle`，不存在两者都通过；sealed 后 `drain{on:false}` 被拒、不过期；seal 成功后 daemon 立即退出，没有等待窗口 | 新增 |
| `plist_keepalive_successful_exit_false` | 生成与打包的 plist 的 `KeepAlive` 是 `{SuccessfulExit = false}` 字典 | 新增 |
| `seal_exit_code_by_mode` | `then: restart` → 75、`then: stop` → 0、未封口 SIGTERM → 0；用测试缝让 `close()` 出错，退出码不变，`last_shutdown.json` 记下 `close_error` | 新增 |
| `gui_stop_settled_before_launchctl` | 假 launchctl：升级流程只在「无 pid + last exit 0 + socket 消失」后 disable，复查后才 unregister / bootout；GUI 暂停后假 launchd 拉起了新 pid → 不调 bootout，回到第 1 步；restart / stop 不调 launchctl | 新增 |
| `legacy_migration_socket_fence` | 假旧 daemon：socket 改名后新连接失败、已有连接完成；放弃迁移改回原名后恢复 | 新增 |
| `legacy_lsof_copy_count` | 解析器单测，用已提交的脱敏样本 `apps/desktop/src-tauri/tests/fixtures/legacy/lsof-daemon-{idle,one-conn,after-close,settled}.txt`、`lsof-client-one-conn.txt` 与事故样本 `lsof-91344-emfile.txt`（来源与脱敏规则见同目录 README）：不排除任何 fd（监听 fd 9 与残留 clone 同形，都按 1 份计）；断言每个样本的 fd / 地址数（idle 25 / 23、one-conn 28 / 24、after-close 26 / 24、settled 24 / 24）；idle（`0xe6cb5e1ba54a71a8` × 3）、one-conn（再加 `0x8e11dba69afedd1` × 3）、after-close（`0xe6cb…` 仍 × 3）→ 不通过；settled（全部各 1 份）与 0 份 → 通过；旧 pid 有带 `->` 的 fd、没有 fd 的 `n` 是原路径或改名路径、缺 `d` 或 `n` 字段 → 拒绝；stderr 有警告而退出码 0 → 照常解析 | 新增 |
| `legacy_migration_refuses_with_open_client` | 用 c98794f 形状的 daemon（本分支的 startup.rs 与它相同）当旧 daemon：① 一个开着不发请求的客户端 → 列出其 pid，不 bootout；② 客户端发一个用测试缝卡在处理函数里的请求后自己退出（模拟「已断开、线程还在」）→ 副本计数不通过，不 bootout；③ 都结束后两次采样为空才继续；lsof 不可用 → 拒绝并改回 socket 名 | 新增 |
| `legacy_identity_gate` | 以已提交的脱敏实录 `apps/desktop/src-tauri/tests/fixtures/legacy/daemon_status-c98794f.json`（c98794f，pid 29858）与真实 `launchctl print` 片段为基准；`cli-daemon-status-924a3f3.json`（cli 重组的形状）喂给核对 → 不认得：原样 → 出现迁移入口；分别加 `api` 键、加任一多余键（如 `version`）、删任一键（`holds` / `repo_waiting` / `warnings` / `verify` / `reconcile`）、label 不同、program 不在 `~/.cargo/bin` → 都不出现、提示手动步骤；`git-strata --version` 的输出任意（`git-strata 0.1.0`、别的版本、空、命令失败）都不影响结果，只写进迁移日志 | 新增 |
| `legacy_migration_refuses_when_rpc_unreachable` | 假旧 daemon（临时目录里的 socket）四种：listen 但从不 accept（模拟 EMFILE：connect 成功、没有回答）→ `daemon_status` 5 s 超时；accept 后立即关闭 → EOF；socket 不存在 / 拒绝连接；`daemon_status` 正常回答、`status{all:true}` 卡住 → 60 s 超时（不在 5 s 时放弃）。都按「核验不了」拒绝，已改名的 socket 改回原名，给 `Retry`，不调 launchctl、不跑 lsof 兜底；断言四种的错误种类与文案各不相同：前三种提 fd 用尽，60 s 那种写 "probably busy"、不提 fd。超时用可注入的时长跑，不真等 60 s | 新增 |
| `legacy_reconcile_headroom_rechecked_before_bootout` | 假时钟：采样通过时离下一轮 400 s，人在对话框里停了 150 s → 第 4 条重算只剩 250 s，不 disable、不发 RPC、回到 ② 等 `runs` 加 1，socket 保持改名；停 50 s → 剩 350 s，照常 disable；`runs` 为 0 时用旧 pid 启动时间；单调钟与墙钟的差变化 > 1 s → 按不够处理 | 新增 |
| `legacy_sampling_fd_budget` | 假 fd 计数与假时钟：离软上限 < 64 时不再连；第 20 轮仍不通过就停下提示 `Retry`；每次关连接后停 ≥ 500 ms 才跑 lsof | 新增 |
| `store_open_accepts_search_dir` | （strata-store，bundle 前置）数据根下有 `search/`（含 `gen-*` 目录与 index.bin）时 `Store::open` 成功；其他陌生条目仍报 `NotEmpty` | 新增（impl/v1 / main） |
| `daemon_fd_steady_after_connections` | （strata-daemon，bundle 前置）连续 500 个短连接、建删 20 个工作区之后，daemon 的 fd 数回到基线 ± 2 | 新增（impl/v1 / main） |
| `legacy_reconcile_headroom` | 假时钟：离下一轮 < 300 s 时等 `runs` 加 1 再采样；≥ 300 s 时继续 | 新增 |
| `cli_daemon_start_kickstarts_stopped` | 假 launchctl：已加载未运行 → `kickstart`（无 `-k`）；在跑 → `already: true`；未加载 → `bootstrap` | 新增 |
| `legacy_migration_revived_daemon_rerename` | 迁移中杀掉假旧 daemon，假 launchd 拉起后在原路径 bind：GUI 发现 pid 变化 / `daemon.sock` 重现，重新改名并从头等待，不 bootout | 新增 |
| `deps_build_started_emitted_during_build` | 脚本化的慢依赖构建：`deps_build.started` 在处理函数返回前到达订阅者 | 新增 |
| `gui_publish_never_calls_assign_when_batching` | GUI 分批只组装 `batches`，不发 `assign`；`assign` 只出现在 Conflict 流程 | 新增 |
| `changes_reports_uncheckpointed_edits` | 检查点之后改一个文件，`changes` 看得到，`changes_at_checkpoint` 不变 | 新增 |
| `daemon_status_probe_only_when_api` | 对 api 0 的假 daemon，GUI 不发 `probe` | 新增 |
| `watch_coalesce_keeps_order` | 同 key 的 state 事件被合并；其后的 progress 事件 seq 更大 | 新增 |
| `watch_alloc_diff_emits_base_created` | `new` 建出新基线后收到 `base.created`，且此时 allocations 已能看到它 | 新增 |
| `watch_too_many_watchers` | 第 9 个订阅者 → `Busy too_many_watchers` | 新增 |
| `drain_refuses_new_writes` | draining 时写请求 → `Busy draining`，只读与 watch 照常；ttl 到期自动解除 | 新增 |
| `inflight_reports_confirming_phase` | 确认框挂起时 inflight 有一项 phase = confirming | 新增 |
| `plist_has_exit_timeout` | 生成与打包的 plist 都有 `ExitTimeOut 900`，打包的那份没有 StandardErrorPath / PATH | 新增 |
| `daemon_self_log_redirect` | `GIT_STRATA_SELF_LOG=1` 时 stderr 写进日志文件 | 新增 |
| `daemon_env_toml_optional` | 没有 daemon-env.toml 用默认 PATH；有就用它；config.toml 不含新表 | 新增 |
| `gui_restart_never_kickstart_k` | lifecycle 的假 launchctl 记录：没有 `-k`，没有 SIGKILL，停机前 inflight 为空 | 新增 |
| `gui_migration_materializes_root` | 没有 `[paths]` 的旧配置被改写为显式 root（值 = 旧默认），且备份存在 | 新增 |
| `gui_migration_disables_old_label` | 迁移序列为 disable → bootout → 复查 pid / `daemon.sock` → 移走 plist → 删 `daemon.sock.migrating-*`；复查不过（pid 还在或换了新 pid、`daemon.sock` 重现）→ 不移 plist、不删文件；回滚序列为移回 → enable → bootstrap | 新增 |
| `gui_onboarding_blocks_translocated` | 路径在 DMG / AppTranslocation 下时 register / link 被拒 | 新增 |
| `gui_login_path_capture_bounded` | 不退出的 shell 在 5 s 被杀；杂讯输出只取标记行；超 64 KiB 截断 | 新增 |
| `gui_deps_approve_never_sends_empty` | 无论怎么选，发出的 sessions 是 null 或非空列表 | 新增 |
| `gui_publish_sends_plan_and_shown` | publish 的 `plan` 与 `shown` 等于对话框展示的计划 | 新增 |
| `gui_dialog_invalidated_on_event` | 对话框打开期间收到相关事件 → 作废重取 | 新增 |
| `gui_partial_publish_rows` | 部分成功按仓库逐行显示，标题取最差一项 | 新增 |
| `gui_tray_no_agent_text` | 托盘菜单项不含 ticket、提交标题、提议理由 | 新增 |
| `tray_policy::every_priority_row_and_pair` | 七态单独成立；每对非 Normal 条件同时保留并分别断言，再检查优先级（包括 Conflict + Syncing） | tray-icon r9 |
| `tray_policy::lasting_outage_hung_daemon_and_expired_evidence` / `timeout_observations_coalesce_without_blocking_late_reply_generations` | 两次 health 超时、20 s completion 判活、4 s 合并与 60 s 证据有效期 | tray-icon r9 |
| `tray_policy::stale_generation_changes_neither_values_nor_freshness_nor_liveness` / `sleep_and_backwards_wall_clock_do_not_make_old_data_fresh` | 旧 generation 不覆盖；飞行开始计 freshness，睡眠与时钟回拨不会刷新旧值 | tray-icon r9 |
| `tray_policy::deferral_threshold_conflict_exclusion_dedup_and_capabilities` / `stale_captions_use_oldest_contributor_counts_ignore_truncation_and_conflicts_dedup` | Deferred 阈值、冲突排除、去重、feature gate；旧值 caption 与截断外计数 | tray-icon r9 |
| `daemon::tray_tests::held_open_connection_counts_joined_deadlines_for_ten_minutes` / `slow_wire_replies_keep_start_age_and_completion_liveness_separate` | 临时 socket：挂起请求、17 / 26 s reply、调用者 deadline 与迟到记录分开 | tray-icon r9 |
| `daemon::tray_tests::blocking_task_panic_frees_slot_before_waking_window` | 真实 blocking task panic：先释放 slot，再关闭 watch；窗口随后开始自己的新读 | impl-r1 |
| `refresh.test.ts` second refresh wave（成功 / daemon_timeout） | 第三次 query 调用等待 poller；有限 T 下旧值不 fresh，独立新读成功才允许 Approve，拒绝仍结束刷新 | impl-r1（bun test） |
| `gui_single_instance` | 第二次启动只聚焦已有窗口 | 新增 |
| `gui_release_has_no_connector` | 发布构建的 `cargo tree -e features` 没有 tauri-plugin-connector；CSP 非 null；无 URL scheme | 新增（CI） |
| `ui_accent_contrast` | 浅深两套主题里强调色文字对背景 ≥ 4.5:1，按钮白字对强调色 ≥ 4.5:1 | 新增（bun test） |

所有 launchctl、SMAppService、文件写入、系统设置跳转都在 trait 后面，测试用假实现；测试绝不碰真实 LaunchAgent、`/Volumes/GWD/inter` 或正在运行的 daemon。

## 8. 实现任务（TDD）

### 8.1 分期、依赖与工作量（D13、D14）

主线（一人，按顺序）：

| 期 | 内容 | 估计 | 依赖 | 改 daemon |
|---|---|---|---|---|
| P0 | 抽 `strata-client` 传输层（§3.1 P0）；types.md §8 加层；cli rpc.rs 变 re-export | 1 天 | — | 否 |
| P1 | 照 R2 搭 `apps/desktop`（壳、token、主题、⌘K、单实例、托盘）；Daemon 屏、会话列表 / 详情（**只用现有方法**：daemon_status、status 单会话、du、deps_list；会话列表先用低频 `status` 并标注「待 P2 换 summary」） | 4 天 | P0 | 否 |
| P2 | daemon 只读增补（§3.4 P2 行：status summary、changes、diff_text、allocations、push_plan、publish_plan detail、daemon_status 字段、`Confirmer::pending`、config_effective）＋ strata-client 回答类型与契约测试；GUI 接上 Allocations、Diff、Home | 6 天 | P0；push_plan / publish_plan 的 URL 字段依赖 impl/v1 的 URL 绑定已合并 | 是 |
| P3 | 确认类对话框：push、publish（checkpoint + 本地 batches + plan；assign 只用于 Conflict）、deps approve（planned）、rm --discard、config relax（revision）、chain resolve / restore、gc（普通确认）；部分成功与 reason 分支；prompt_in_progress 横幅 | 6 天 | P1、P2；impl/v1 的 `remote_changed` | 是（deps_approve、config_relax 两个参数） |
| P4 | `watch`：hub、连接专用模式、分配差分、FSEvents、失效表、GUI watch.rs 与轮询表 | 5 天 | P2；impl/v1 合并到本分支之后（改动面与 v1 的 handlers / startup 重叠最大） | 是 |
| P5 | drain 与 inflight、封口与退出码、SuccessfulExit plist、ExitTimeOut、自重定向日志、daemon-env.toml；GUI 的 lifecycle（重启 / 停止 / 需要重启的配置变更 / 停稳核验）；cli `daemon start` 对已加载未运行的服务 kickstart | 3 天 | P2 | 是 |
| P6 | bundle、注册（按 P-pack 结论选 A / B）、cli 链接、引导、迁移（只针对 peilin 本机的旧安装，含身份核对与 lsof 副本计数）与回滚、通知 | 3 天 | P5、P-pack 结论；bundle 的 daemon 含 §3.4 P6 的前置修复（search 目录、fd 泄漏、fd 余量） | label |
| P7 | release CI、自签名、updater（download → drain → install）、DMG 说明、README 改写 | 2 天 | P6、P-pack | 否 |

主线合计 30 天。

**P1 实现记录**（r3.8；后端 f81f714，前端 357fc19，均未推送）。照上表做，偏离与补充如下：

- **`chains` 按需（status-perf D2）**：daemon 只在 `status` 带 `chains: true` 时回 `chains` 键，否则回复里没有这个键（不是 `{}`）。P1 只在单会话读（`Read::Session`）上发 `chains: true`，会话列表（`status{all}`）不发、详情的链一栏从单会话回复取。比 status-perf 旧的 daemon（`deny_unknown_fields`）以 RPC `Failed`「unknown field `chains`」拒绝：后端在同一个阻塞任务、单飞与超时之内去掉 `chains` 重发一次（最多两次请求，别的错误不重试），旧 daemon 照旧算链。`status_all.json` 不再带 `chains`，`requests.json` 的单会话请求带 `chains: true`。核心侧的 `crates/git-strata/tests/gui_fixtures.rs` 同样在旧 daemon 拒绝时去掉 `chains` 重发，所以 impl/gui 合入 main 之前也能跑。
- **`OldTreeKept.changed` 可为 null（status-perf A1）**：`null`（同时 `unchecked: true`）表示后台还没判定，读作「未知」，不能当 `false`。P1 只数 warning 个数、不读这个字段；类型见 `types.ts` 的 `OldTreeKeptWarning`。
- **旧 daemon 护栏（我的决定）**：`daemon_status` 回答里没有 `api` 键就当旧 daemon（P2 之前的所有 daemon，包括 10-27 fd 泄漏的 c98794f 构建）。对它把 `status{all:true}`（每次都对每个会话做 drift 与打开文件检查）降到可见 30 s、隐藏 120 s，单会话 `status` 可见 30 s、隐藏不轮询，`daemon_status` 可见 5 s；有 `api` 的 daemon 用 §5.3.3 的轮询兜底数字（2 / 5 / 10 / 10 / 60 s，隐藏 10 / 30 / 停 / 30 / 停）。daemon 不在（`detail.reason == "daemon_down"`）时只轮询 `daemon_status`（可见 5 s、隐藏 30 s）。`Busy` 的 request_in_flight、超时都不算「不在」。前端不重试，单飞与超时由后端负责（§3.2）：poller 可 join，窗口等待 poller 后自行开始新读，窗口之间仍拒绝重叠；后台托盘的独立读与 gentle plan 见 §5.3.3。实现在 `src/lib/poll.ts`，测试在 `poll.test.ts`。
- **托盘**：当前七状态、每项时效、原生轮询、Deferred/ConfigRelax 与点击目标以 §5.8 为准；窗口刷新后才选择目标。没有通知暂停、acknowledge 或 snooze。
- **strata 柱推迟到 P2**：会话详情先用表格列出每个仓库的 head / base tree / deps 集短哈希、健康、pending、冲突与已发布链状态，checkpoint 按新到旧排；分层柱与 Home、Allocations、Diff 一起在 P2 做。
- **CSP 的例外**：antd 6 的 CSS-in-JS 在运行时插 `<style>`，所以 `style-src` 保留 `'unsafe-inline'`，并用 `dangerousDisableAssetCspModification: ["style-src"]` 阻止 Tauri 往 style-src 加 hash（加了 hash 后 `'unsafe-inline'` 会被浏览器忽略）。`script-src` 仍只有 `'self'`，Next 静态导出的内联脚本由 Tauri 构建时自动加 hash。
- **窗口拖动**：标题栏用 `data-tauri-drag-region`，需要 capability `core:window:allow-start-dragging`（已加进 `capabilities/default.json`）。
- **antd 主色固定**：antd 的暗色算法会把种子色 #6FB3D2 改成 #619bb6；`src/app/antdTheme.ts` 在算法之后再把 `colorPrimary` 钉回 §8.2 的 accent，并把全局的 `colorPrimaryHover` / `colorPrimaryActive` 钉成 light `#285f7a` / `#1c4e69`、dark `#8cc4de` / `#5d9fbf`（antd 自己算出的 light 悬停 `#4b859c` 和 dark 按下 `#4f7b90` 上，主按钮文字不到 4.5:1；light 按下就是 antd 自己的值，钉住只为和悬停拉开）。这两个 token 也决定默认按钮悬停 / 按下时的文字与边框、输入框悬停边框和已勾选复选框的悬停底色。主按钮文字用 `components.Button.primaryColor` 设成 on-accent：antd 在算法之后总会把 `colorTextLightSolid` 重置成 `colorWhite`，算法里设它不起作用，暗色主按钮原来是白字对 `#6FB3D2`，约 2.3:1；Tooltip 也用 `colorTextLightSolid`，所以全局仍保持白色。`antdTheme.test.tsx` 渲染一个主按钮，核对生成的 CSS 里按钮文字是 on-accent，以及它在常态、悬停、按下三种底色上都 ≥ 4.5:1，并钉住弹窗底色（`MODAL_BG`：`#ffffff` / `#1f1f1f`），`ui_accent_contrast` 的着色检查也覆盖这块底色。复选框的勾也由 antd 画成 `colorWhite`，`globals.css` 把已勾选（未禁用）的勾改成 `--on-accent`；按下的筛选标签上的计数底色用 20% 的 `--text`（原来 20% 的 `--on-accent` 在 light 里只有 3.7:1）。另有测试核对 `globals.css` 与 `src/lib/tokens.ts` 的取值一致。
- **字体**：Inter、Inter Tight、JetBrains Mono 的 woff2 与 OFL 文本从 R2 原样复制到 `public/fonts/`，不用 `next/font/google`（构建时要联网，CSP 也只放行 `'self'`）。
- **格式化**：`.prettierrc` 去掉了 `prettier-plugin-tailwindcss`（没装，本期不许安装）；需要时再加回并装依赖。
- **检查**：`bun run typecheck`、`bun test src`（31 个：对比度与 token 一致、P1 fixture 上的视图映射、轮询表、⌘K 过滤）、`bun run build`（静态导出到 `dist/`）、`src-tauri` 的 `cargo test` 全过。headless Chrome 打开静态导出（非 Tauri 环境）能渲染壳并显示「Open this inside the GIT STRATA app.」；真窗口里连 daemon 的界面还没人看过，要在 peilin 本机 `bun run tauri dev` 时确认。

**并行轨道 P-pack**（4–5 天，从 P0 完成起与 P1–P3 交替进行；D15：在 GitHub Actions 托管 macOS runner 上跑，每次都是没装过本 app 的干净机器）。产出一页实测记录，P6 之前必须有结论。要回答的问题：

1. 自签名（以及 ad-hoc）的 app 能否用 `SMAppService.agent` 注册并启动内嵌的 `git-stratad`；移动 app、重签后是否仍有效。
2. TCC「可移除宗卷」授权记在哪个名字下（git-stratad 还是 GIT STRATA），授权后更新（同一证书重签）是否保留。
3. LocalAuthentication 框显示的发起者名字（影响 §5.2 文案）。
4. Open Anyway 之后内部二进制是否仍被 quarantine / Gatekeeper 拦；app 自己去掉属性是否可行；app 内 updater 下载的包是否带 quarantine。
5. 登录项启动能否识别（§5.8）。
6. 若 1 失败：方案 B（plist.rs 生成的传统 plist，绝对路径指向 bundle 内 daemon）在同样条件下的 1–4。

**工作流** `.github/workflows/desktop-pack.yml`（照 R2 的 release.yml / ci.yml 结构）：

- 触发：`workflow_dispatch`（输入 `signing`：`self-signed` 默认，或 `adhoc` 作对照）或推送 `desktop-pack-v*` tag；**不随推送 main 运行**；`permissions: contents: read`，不建 release。
- `build`（macos-15，`MACOSX_DEPLOYMENT_TARGET=13.0`）：checkout → setup-bun → rust stable（aarch64-apple-darwin）+ rust-cache → 核心 workspace `cargo build --release --locked -p strata-daemon -p git-strata` → `bun install --frozen-lockfile`、`bun run typecheck`、`bun test src` → desktop crate `cargo test` → `bun run tauri build --bundles app` → 检查 CSP 不是 null → 导入身份（self-signed）→ `pack/assemble.sh`（放二进制、编译探针、放 plist 和 `Contents/Resources/config.toml`、写入 `GitStrataStoreSchema` 与 `GitStrataDowngradeFloor`、签名、核对 identifier 与 DR、做 DMG、记 sha256，`pack-record.md` 写进 job summary）→ 删临时钥匙串 → 上传 DMG 与 pack-record。
- `smoke`（矩阵 macos-15、macos-latest，fail-fast 关）：下载 DMG，跑 `pack/smoke.sh`（只在 `CI=true` 且 `GITHUB_ACTIONS=true` 时肯跑，本机拒绝），上传 `smoke-record.md`。步骤：
  0. 记环境：macOS 版本、架构、gui/<uid> 域是否存在、控制台用户。
  1. 安装：给 DMG 打 quarantine 后挂载，记 `spctl` / `syspolicy_check` 的拒绝结果，ditto 到 /Applications，记 app 与内部二进制的 quarantine；去掉属性（代替 Open Anyway），codesign 校验，记 DR。
  2. 写 config.toml（数据根在 runner 的 $HOME 下，绝不是 /Volumes/GWD/inter）。
  3. 首次启动：`open` app，10 s 后仍在运行、无崩溃报告。
  4. 注册：探针 `status` → `register`；状态为 enabled 且 30 s 内出现 socket 即方案 A 通过；否则 unregister 后走方案 B（plist 改成 Program 绝对路径放进 ~/Library/LaunchAgents，`launchctl bootstrap`），记录 A 失败的错误域与错误码。
  5. daemon 回答：记 pid、可执行路径与其签名；`git-strata daemon status` 必须含 `"ok":true` 与 `"running":true`（`ok:true` 单独不够，daemon 不在时也是 ok:true）；附 daemon.log 尾部。
  6. `sudo sfltool dumpbtm` 里与本 app 相关的登录项条目。
  7. 卸载：unregister（A）或 bootout（B），20 s 内 daemon 退出；退出 app（AppleEvent，失败再 pkill）；删 app；记残留的 label、socket、btm 条目。
  8. 列出本 runner 测不了的项（下段）。
  硬失败：安装、codesign、app 启动、daemon 起来、daemon status running、注销后 daemon 退出。其余只记录。
- 脚本：`apps/desktop/pack/`（`import-identity.sh`、`sign-app.sh`、`assemble.sh`、`smoke.sh`、LaunchAgent plist、探针 `probe/main.swift`）与 `apps/desktop/scripts/make-signing-identity.sh`。探针是一个 Swift 小程序，调用 `SMAppService.agent(plistName:)` 的 status / register / unregister，输出一行 JSON，只在 P-pack 构建里，P6 时这几个调用进 Rust（objc2）或保留为 helper 再定。
- 本机已做：`assemble.sh` 用假二进制分别以 ad-hoc 和一次性自签名身份（临时钥匙串，搜索列表前后一致，用完删除）跑通，四个 identifier 正确，自签名 DR 为 `certificate root = H"…"`、无 cdhash；没在本机注册、没跑 launchctl、没碰运行中的 daemon。

**runner 能回答的**：问题 1 的「注册与启动」部分（前提是托管 runner 有 Aqua 的 gui/<uid> 会话——未知，smoke 第 0 步会记录；没有的话 A 和 B 都会失败，结论只能在本机得出）；问题 4 的 quarantine 传播部分（DMG → app → 内部二进制）；问题 6 的方案 B 注册与启动；卸载是否干净；DR 是否稳定（两次构建对比 pack-record）。

**runner 回答不了的**（没有人点、没有可移除宗卷、没有 Touch ID）：问题 2（TCC 框与授权名字、重签后是否保留）、问题 3（LocalAuthentication 框名字）、问题 4 的 Gatekeeper 首次打开与 Open Anyway 交互（runner 上只能记 spctl 的判定）、updater 下载包的 quarantine（P7 才有 updater）、问题 5（登录项启动）。

**本机手动清单**（peilin 的 Mac；用 CI 产出的自签名 DMG；需要 peilin 自己动手，因为会安装、注册并让 daemon 访问外置盘；先把旧安装按 §5.7 处理或用另一个数据根）：

1. 下载 artifact 里的 DMG，打开，拖进 /Applications；首次打开记录 Gatekeeper 提示与「系统设置 → 隐私与安全性 → 仍要打开」的步骤（截图进记录）。
2. 让 daemon 访问 /Volumes 上的数据根：记录 TCC 框里显示的名字，以及「系统设置 → 隐私与安全性 → 文件与文件夹」里授权记在谁名下。
3. 触发一次 Touch ID 确认（如 push 计划）：记录框里的发起者名字。
4. 用同一证书重新跑一次工作流，装新 DMG 覆盖：TCC 框**不应**再出现；再装一次 ad-hoc 构建作对照：应当再出现。
5. 系统设置「登录项」里看本 app 的显示；注销重登，确认 daemon 自动起来、app 能识别是登录项启动。
6. 卸载：在 app 里注销（或探针 `unregister`），确认 daemon 退出、登录项消失。

合计 30 + 4–5 = **34–35 天，约 7 周**；若 P-pack 一次通过、P4 与 v1 冲突小，约 6 周。每期先写测试再实现，每期一个可审的提交序列；涉及 daemon 的期，daemon.md / types.md / confirm.md 增补与实现同一提交。

**与 impl/v1 的冲突面**：P0 只碰 workspace `Cargo.toml`、`Cargo.lock`、`crates/git-strata/Cargo.toml`、`crates/git-strata/src/rpc.rs`、新目录 `crates/strata-client/`、types.md §8。P2 起会碰 `strata-daemon/src/rpc.rs`（参数）、`handlers.rs`、`startup.rs`、`confirm_flow.rs`、`waiting.rs`、`crates/strata-confirm/src/confirmer.rs`（与 confirm.md）、`strata-publish`（无改动，只读其 batches 组装约定）、cli 的 `confirm.rs` / `show.rs`——这些 impl/v1 正在改（`new` 提速、P0/P1 修复、push URL 绑定），所以 P2 开始前先把 impl/v1 的最新提交 rebase 进来。

### 8.2 视觉方向（frontend-design skill，在 R2 的 AntD 体系内）

**先做 token 计划，再按 brief 复查，再动手**（skill 的两遍法）。

**题材**：git-strata 把每个会话做成叠在基线之上的一层（base → deps → session overlay → 已发布未推送的链 → origin）。辨识度来自**地层柱（strata column）**：会话详情左侧的竖向柱，自下而上画出这几层；Home 的「Active sessions」每行一条横向的小地层条（同样五段）。这是全应用唯一大胆的地方，其余是安静的 AntD 表格、列表与表单。

**层的高度不表示数量**：五层等高（分类图，不是条形图）；每层旁边用文字写量：base「tree 3f2a1c · shared by 3 sessions」、deps「set 12 · 4 dirs」、session「3 files changed」、chain「2 commits not pushed」、origin「main」。某层为空时画成虚线描边的空层并写 "none"，不把高度压成 0。这样颜色和高度都不承担信息，色弱用户与读屏都能读。

**交互与无障碍**：地层柱是一个纵向的 `radiogroup`，每层是一个 `radio`（↑↓ 切换，Enter 选中），`aria-label` 读出层名与量（"Session layer, 3 files changed"）；选中层用 2 px accent 外框 + 文字加粗，不只靠颜色。

**沿用 R2（不改）**：表面与文字 token（light `--bg-app #f6f5f2`、`--bg-panel #fff`、`--bg-sunken #efece6`、`--text #181613`、muted `#6b665e`；dark `#0e0d0c / #17171a / #0a0a0a / #ecebe7`）、`--danger #d4493a`、圆角、壳尺寸、ConfigProvider 算法、accent 多选机制、自托管字体、`App.useApp()`、⌘K、主题 store。

**skill 加上的（与 R2 的差异）**：

| token | light | dark | 用途与对比度 |
|---|---|---|---|
| `--accent` | `#2E6F8E` | `#6FB3D2` | 主按钮、焦点环、选中、链接。light 对 `#f6f5f2` 5.09:1；dark 对 `#0e0d0c` 8.37:1（原 `#2E6F8E` 在深色只有 3.5:1，不达标，r3 改） |
| `--on-accent` | `#FFFFFF` | `#0E0D0C` | 主按钮文字：白对 `#2E6F8E` 5.55:1；深字对 `#6FB3D2` 8.37:1 |
| `--layer-base` | `#B8AE9C` | 同 | 地层：基线 |
| `--layer-deps` | `#8C9A7A` | 同 | 地层：依赖层 |
| `--layer-session` | = accent | = accent | 地层：会话改动，唯一高饱和层 |
| `--layer-chain` | `#C98A3D` | 同 | 地层：已发布未推送 |
| `--mount-live` | `#1f9d55`（R2） | 同 | 会话活动中的小圆点 |

层色只作填充，层上的文字用 `--text`，不压在色块上。R2 的 accent 列表保留，用户可切回橙 `#F38020`。避开 skill 点名的默认套路：不用奶油底 + 衬线 + 赤陶；不用近黑底 + 荧光绿；不用整套同半径同阴影的 SaaS 卡片墙。

**字体角色**：沿用 R2 的三款。Inter Tight 只用于屏标题与会话 ticket（20 / 28 px）；Inter 正文 13 / 14 px；JetBrains Mono 只用于真正的代码内容（diff、oid、路径、URL）。字号阶梯 12 / 13 / 14 / 16 / 20 / 28。

**R2 偏差记录**：R2 的 `.tag` 是 uppercase + 字距；这里用句首大写、不加字距。不用 eyebrow 小标题、不用 `A · B · C` 式标题、按钮不加 `→`。

**动效**：只有一处编排——会话详情首次打开时地层柱自下而上逐层出现（< 400 ms）；其余只有响应动作的过渡。`prefers-reduced-motion` 时全部关闭。

**质量底线**：所有可点元素有可见键盘焦点；颜色之外另有文字或图形区分；浅深两套各自过对比度（`ui_accent_contrast`）；Touch ID 等待态有文字。

**复查（第二遍，对照 brief）**：首页是 "Waiting for you"——brief 的核心是人批准 agent 的动作；地层条放在首页下半，让「谁改了什么」也在首页能看到，而不是只在详情里。

## 9. 构建者决定记录

已定：技术栈照 R2；业务在 Rust；UI 用 frontend-design skill 并与 R2 一致；D1–D14（D10 撤销）。

我的决定（可推翻）：
- strata-client 只做纯传输层与数据类型；P0 是对 cli rpc.rs 的原样搬迁，daemon 的 client.rs 不动。参数结构留在 daemon，strata-client 只给构造函数加契约测试，避免改 types.md 对参数类型归属的规定。
- desktop 不进核心 workspace（`exclude`），自己的 Cargo.lock。
- 事件只用于失效，数据都从只读方法取（§5.3）；分配事件用 daemon 边界上的 store 差分 + FSEvents，不在领域 crate 里插钩子。
- 订阅者不设队列，只有游标；慢了就断开，靠重连的握手补发或快照。
- 配置收紧走「改文件 + config reload」；支持 `config.reload` 的 daemon 热应用收紧，放松仍走 `config_relax`。旧 daemon 与 restart-only 变更由 owner 安全重启。
- PATH 用旁路文件 `daemon-env.toml`，不在 config.toml 里加表。
- daemon 自己写日志到 `~/Library/Logs/git-strata/`。
- drain 带 ttl，同 uid 可调用。
- 错误类型用 `{code,message,detail}`；CSP 不跟 R2 的 null。
- P1 对没有 `api` 键的旧 daemon 降低 `status` 轮询频率（§8.1「P1 实现记录」）。

剩余问题（给 peilin）：
1. **Q-reload（已解决）**：`config.reload` 支持轮询、SIGHUP 与显式重载，安全配置原子发布；收紧会 fence 旧操作，放松保留旧 pins 直到 `config_relax` 确认，restart-only 变更整份拒绝（见 [config.md](../config.md#hot-reload-configreload)）。
2. **Q-cert**：持有方式已定（D16，peilin 14:1x）：只在 GitHub secret（`STRATA_CODESIGN_P12`、`STRATA_CODESIGN_P12_PASSWORD`，变量 `STRATA_CODESIGN_CERT_SHA1`），本机不留备份；secret 丢了就换新身份，所有用户重新授权一次。你在本机跑 `make-signing-identity.sh`、执行它打印的 `gh` 命令、确认后让它删掉本机副本。仍待定：有效期（脚本默认 10 年，到期也等于换身份）？minisign 私钥（P7）是否同样只放 secret（丢了 = 已安装的用户只能手动下载新版）？
3. **Q-macos**：最低 macOS 13 可以吗？
4. **Q-cli-link**：cli 链接到 `~/.local/bin`（免 sudo，选）还是 `/usr/local/bin`？
5. **Q-cli-plan**：daemon 有了 push_plan / publish_plan detail 之后，cli 是否也改用（去掉本地计划读取，两边文案同源）？不影响 GUI。
6. **Q-daemon-client**：`strata_daemon::client` 语义与 cli 不同，P2 时是否统一到 strata-client？
7. **Q-drain-agent**：drain 期间 agent 的写请求收到 `Busy draining`。cli 是否要等待重试（像 daemon_down 时那样提示），还是直接报错？
8. **Q-legacy**：迁移只针对你本机这一套（§5.7「范围」），身份核对按四项检查（label、program、无 `api`、`daemon_status` 键集合恰好等于 c98794f 的五个键），认不出就不迁移、给手动步骤；认得出时按 lsof 副本计数 + 静止核验自动迁移，核验不了（包括旧 daemon fd 用尽、不回答）就拒绝并提示。迁移前是否要先把旧 daemon 换成带 f696efe 与 watcher fd 修复的构建？不是必须：副本规则对泄漏前后都成立；但旧 daemon 的 fd 泄漏会让它在迁移前就卡死（10-27 的事故），那时迁移只会拒绝，需要你先手动重启它。

### 复核对照（gui-merged.md → 本版）

| 复核结论 | 本版处理 |
|---|---|
| P0-1 推送目标未绑定 | D12：impl/v1 实现 URL 绑定与 `remote_changed`；G2、§5.4、§3.4 push_plan |
| P0-2 重启 / 升级 / 迁移会杀写操作；`kickstart -k`；ExitTimeOut 默认 20 s | G9、§5.9 drain + inflight；`ExitTimeOut 900`；启动幂等无 `-k`；五种状态分开 |
| watch 无流式交接、停机阻塞 | §5.3.1 第 1–2 条：连接专用模式、recv_timeout + stopping()、bye |
| seq / 合并 / 重放 / 快照未定义；epoch 易撞 | §5.3.1 第 3–6 条、§5.3.3 快照协议；128 位随机 epoch |
| 写超时后同连接 resync 破坏分帧；1024 > 256 | 写失败即关连接；订阅者只有游标、无队列 |
| 先写后报对基线 / 依赖 / 克隆做不到 | §5.3.2 生产者表：store 差分 + FSEvents |
| 3 s 轮询 status --all 太贵 | `status{summary}`；§5.3.3 统一轮询表 |
| daemon.md 21 个方法冻结 | §3.4 逐期列出与文档增补；测试按期修改 |
| §5.4 用本地 plan::push_plan | 改为 daemon `push_plan`（§5.4 第 1 条），本地计划留在 cli |
| 对话框缺 API；publish 的 checkpoint + assign；发 `plan` | §3.4、§5.4 第 2–3 条 |
| 视图缺数据源（分配、改动计数、session-vs-base diff） | `allocations`、`status summary`、`changes`、`diff_text` |
| strata-client 拆分问题 | §3.1：纯传输层，P0 原样搬迁，daemon client.rs 不动 |
| prompt_in_progress 与 pending 访问器 | `Confirmer::pending()`；§5.4 第 6 条横幅 |
| gc 门 | D11：撤销 Action::Gc，§5.5 如实文案 |
| 「Require confirmation」并非立即生效 | §5.4 第 7 条：改文件 + 安全重启，界面显示两种值；Q-reload |
| 迁移：缺 `[paths]`；`[daemon]` 表破坏回滚 | §5.7 迁移第 2 条显式化 root；daemon-env.toml 旁路文件 |
| bundle plist 放不了 StandardErrorPath / PATH | §5.7：daemon 自重定向日志；PATH 旁路文件 |
| SMAppService + 自签名未验证；TCC 名字 | D13 P-pack 第 1–3、6 条；方案 B 回退 |
| 内部二进制 quarantine | §5.6 第 2 条；P-pack 第 4 条 |
| updater 声称签了 latest.json | §6：只签包，清单靠 HTTPS，只升不降 |
| 多仓库部分成功；按 detail.reason 分支 | §5.4 第 6 条结果表 |
| 引导：DMG / 转移位置；PATH 采集卡住 | §5.6 第 1、5 条 |
| 托盘：轮询不一致、判活、单实例 | §5.3.3 统一表、§5.8 Freshness and liveness、single-instance |
| G3 不是人手证明；限制引导命令 | G3 改写 |
| 分期依赖缺 API；工期偏乐观 | §8.1：依赖列明，34–35 天 |
| P2：deps_approve null vs [] | §5.4 第 3 条 |
| P2：UnknownMethod ≠ Unsupported | §3.1 |
| P2：probe 成本 | `daemon_status{probe:true}`，缓存 60 s |
| P2：深色强调色对比度 | §8.2：深色 `#6FB3D2`，`ui_accent_contrast` |
| P2：层高语义；首页地层视图 | §8.2：等高分类层 + 文字量；Home 小地层条 |
| P2：launchctl disable 旧 label；每次启动检测 | §5.7 迁移第 1、4 条 |
| P2：托盘不显示 agent 文本 | G7 |
| P2：钩子片段绝对路径 | §5.6 第 10 条 |
| P2：design.md「无 GUI」 | §1 末条，同一提交修改 design.md |
| P2：§7 应为具名测试表 | §7 |
| P2：src-tauri 移出 workspace | §2.1 `exclude` |
| P2：§8.2 悬空的「§9 Q3」 | 已删 |

### 复核对照（gui-r3-codex.md / gui-r3-claude.md → r3.1）

| 复核结论 | r3.1 处理 |
|---|---|
| 阻断（Codex B1，r3.1 再复核仍未解决：检查与停机之间有空档；旧 daemon 无准入栅栏） | §5.9：租约 + 准入与 inflight 同一临界区 + daemon 内原子封口（sealed 不过期、失败方向是退出）；r3.3：封口即退出、退出码由 `then` 决定、`SuccessfulExit = false`；§5.7 迁移第 3 条：socket 改名 + lsof 核验无客户端连接 + 等空 + 人确认无 Touch ID 框；§9 Q-legacy；`drain_seal_atomic`、`seal_exit_code_by_mode`、`legacy_migration_socket_fence`、`legacy_migration_refuses_with_open_client` |
| r3.2 再复核（Codex 阻断 1）：旧 daemon 已建立的连接在「查空」之后还能发请求 | §5.7 迁移第 3 条 ②③：socket 层核验无对端（不数 fd，conns 留着 clone），连续两次为空；核验不了就拒绝 "Close agents using git-strata and retry" |
| r3.2 再复核（Codex 阻断 2 / Claude 非阻断 1）：60 s 自退后无条件 KeepAlive 拉起未封口的进程，迟到的 bootout 误停它 | §5.9 第 1a、1b、4 条：删掉 60 s 兜底，封口即退出；`SuccessfulExit = false` + 退出码按模式（restart 75 / stop 0）；升级 / 迁移只在「停稳」后 disable → 复查 → unregister / bootout；`gui_stop_settled_before_launchctl` |
| r3.3 再复核（Codex 阻断）：客户端已断开、处理线程还在跑的请求（rpc.rs:502-506，push 过了确认未拿锁）核验不到 | §5.7 迁移第 3 条 ②：lsof `-F pfdn` 按地址数副本，每个已接受的连接至多 1 份才算没有活着的连接线程；⓪ 身份核对只认本仓库这条线；③ 认不出 / 核验不了就拒绝；⑤ reconcile 余量与后台写的崩溃容忍依据；`legacy_lsof_copy_count`、`legacy_identity_gate`、`legacy_reconcile_headroom` |
| r3.3 再复核（Codex / Claude 非阻断）：stop 后 cli `daemon start` 回 already 不起；lsof 缺 `d` 字段；holds 不含只拿会话队列的写；§5.7 升级第 3 条旧顺序 | §3.4 P5 cli `daemon start` 行与 `cli_daemon_start_kickstarts_stopped`；`-F pfdn`；`status{all:true}` 的 in_flight / queued；§5.7 升级第 3 条改按 §5.9 第 4 条 |
| peilin 11:32（t51u）：只迁本机 | §5.7「范围」：只认 `~/.cargo/bin` + `com.gwd.git-stratad` + 本仓库形状；开源用户全新安装 |
| r3.2 再复核（Claude 非阻断 2）：迁移中旧 daemon 崩溃被拉起 | §5.7 迁移第 3 条 ④：pid 变化 / `daemon.sock` 重现 → 重新改名、从头等；`legacy_migration_revived_daemon_rerename` |
| r3.2 再复核（Claude 非阻断 3）：close 出错时退出码非 0 | §5.9 第 1b 条：退出码按 `then`，close 错误记进 `last_shutdown.json`，GUI 启动后显示 |
| r3.1 再复核（Claude 非阻断 1–5）：KeepAlive 须无条件；§3.2 / §8.1 残留「assign」；deps 事件由谁发；准入原子性；inflight 不含 reconcile | §5.9 第 1b 条与 `plist_keepalive_successful_exit_false`（r3.3 由无条件改为 SuccessfulExit = false）；§3.2 publish 行、§8.1 P3 行；§5.3.2 由 daemon 处理函数在调用前后发；§5.9 第 1 条；§5.9 第 4 条说明 |
| 阻断（Codex B2 / Claude 1）：watch 停机谓词漏了生产 SIGTERM | §5.3.1 第 2 条：`serve` 因 external 退出时先 request_stop；waiting.rs 同样覆盖；`watch_stops_on_external_term` |
| 阻断（Codex B3 / Claude 2）：`assign` 不是分批调用 | §5.4 第 2 条：本地组装 batches，assign 只在 Conflict 对话框；`gui_publish_never_calls_assign_when_batching` |
| 阻断（Codex B4）：摘要计数是历史值 | §3.4：`changes_at_checkpoint` 标明历史；`changes` 读当前工作区并带 fresh；§5.4 第 4 条 rm 用 `changes` |
| Codex N1：deps planned moves 缺 API；字段名 `proposal` | §3.4 P3 `deps_list.planned_moves`；§5.4 第 3 条 `deps_approve{proposal,…}` |
| Codex N2 / Claude 10：分配差分看不到构建中；workspace.changed 不是实时 | §5.3.2：构建路径自己发 started；差分只作终态失效；workspace.changed 写明检查点 / reconcile 驱动 |
| Claude 3：全局 gc 文案不准 | §5.5：自动的只有 gc_repo，trash 只在手动全局 gc 清 |
| Claude 4：bootout 后 kickstart / register 起不来 | §5.7 幂等启动按 launchctl print 分支；§5.9 restart 用封口 `then: restart`（退出码 75）+ `SuccessfulExit = false`，不调 launchctl |
| Claude 5：Confirmer 在 strata-confirm，需要新的 pending 状态 | §3.4 `Confirmer::pending` 行；§8.1 冲突面 |
| Claude 6：revision 应绑定已读入的文本 | §3.4 config_effective / config_relax；§5.4 第 5 条 |
| Claude 7：回退 PATH 与 daemon 默认不同 | §5.6 第 5 条：不写旁路文件，用 daemon 默认 |
| Claude 8：probe 对旧 daemon 会失败 | §5.6 第 8 条：api ≥ 1 才发 probe；`daemon_status_probe_only_when_api` |
| Claude 9：「cli 既有测试整体搬来」不成立 | §7 第一行改写 |
| Claude 11：旧 plist 无 ExitTimeOut，20 s 强杀 | §5.7 迁移第 3 条 |

### 复核对照（gui-r3.4-codex.md / gui-r3.4-claude.md 与 10-27 事故 → r3.5）

| 复核结论 | r3.5 处理 |
|---|---|
| r3.4 再复核（Codex 阻断 / Claude 非阻断 1）：⓪ 要求 `version` 等于 `0.1.0`，旧 daemon 的 `daemon_status` 没有 `version` 字段 | §5.7 迁移第 3 条 ⓪：删版本条款，改为四项检查（label、program、无 `api`、键集合恰好等于 c98794f:startup.rs:515-523 的五个键）；实录回答存 review-notes/r3.5-samples/；`git-strata --version` 只进迁移日志；`legacy_identity_gate` 以实录回答为基准 |
| r3.4 再复核（Claude 非阻断 2）：监听 socket 按 `n` 认不出，建议「路径 + 无 `->`」 | 实测样本否定了这个认法的唯一性（daemon 端所有 socket 都是路径 + 无 `->`）；§5.7 ② 改为不排除任何 fd、每个地址至多 1 份，「路径 + 无 `->`」只用来认旧 daemon 这一侧；关连接后停 ≥ 500 ms 再采样；`legacy_lsof_copy_count` 用真实样本 |
| r3.4 再复核（Claude 非阻断 3）：停机顺序与 §5.9 不一致；`daemon.sock.migrating-*` 留在原地 | §5.7 迁移第 4 条：disable → bootout → 复查 pid → 移 plist → 旧 pid 不在后删 `migrating-*`；`gui_migration_disables_old_label` |
| 10-27 inter 事故：旧 daemon 在 256/256 fd 时卡死（conns 泄漏 + 每工作区目录 fd / kqueue 泄漏），RPC 连上却无回答或 EOF | §5.7 ⓪ 迁移 RPC 带 5 s 超时；③ 连不上 / 超时 / EOF = 核验不了 → 拒绝、改回 socket、Retry；② fd 预算；§6 新行；`legacy_migration_refuses_when_rpc_unreachable`、`legacy_sampling_fd_budget` |
| 10-27 inter 事故：`Store::open` 拒绝数据根下的 `search/` | §3.4 P6「bundle 的 daemon 必带的修复」行（LAYOUT_NAMES 加 `search`、两处 fd 泄漏修复、fd 余量）；§8.1 P6 依赖；`store_open_accepts_search_dir`、`daemon_fd_steady_after_connections` |

### 复核对照（gui-r3.5-codex.md / gui-r3.5-claude.md → r3.6）

两家都无阻断，以下是 Claude 的三条非阻断。

| 复核结论 | r3.6 处理 |
|---|---|
| Claude 非阻断 1：`status{all:true}` 对每个会话跑 drift 等，5 s 会把忙误判成 fd 用尽；超时与 EOF 的措辞应分开 | §5.7 迁移第 3 条 ⓪：超时按方法分开，`daemon_status` 5 s、`status{all:true}` 60 s，先发前者；③ 与 §6 的措辞分三种（连不上 / EOF、5 s 超时、60 s 超时），60 s 那种不提 fd；`legacy_migration_refuses_when_rpc_unreachable` 加第四种假 daemon、断言文案不同 |
| Claude 非阻断 2：reconcile 余量只在最后一次采样时算，人在对话框里停留后 bootout 可能落进下一轮 | §5.7 迁移第 4 条：disable 之前按时钟重算（不发 RPC），不够就回到 ② 等这一轮做完，socket 保持改名；② 注明这次重算；`legacy_reconcile_headroom_rechecked_before_bootout` |
| Claude 非阻断 3：样本在仓库外（review-notes、/tmp）；「25 个 fd」与「24 个 fd 各 1 份」对不上；`v1:` 行号指向 rebase 前的分支 | 样本脱敏后提交到 `apps/desktop/src-tauri/tests/fixtures/legacy/`（README 写来源、脱敏规则、每个样本的 fd / 地址数与预期结论），正文与 §7 改指这些文件；计数改正：idle 25 fd / 23 地址、one-conn 28 / 24、after-close 26 / 24、settled 24 / 24；事故样本是 255 个编号 fd，r3.5 算进去的 41 行 `txt` 是内存映射；迁移一节与 §3.4 P5 行的 `v1:` 行号全部按 c98794f 核对后改写（rpc.rs 505-520、handlers.rs 1157 / 369-391 / 398-409 / 364-368、lib.rs 44 / 47、seed.rs 379-388、gc.rs 615-618、store.md 1466 / 1658） |

## Status bar states

Step 1 (P-a) is GUI-only and works against the 0.2.2 daemon. Step 2 (P-b) consumes additive
daemon fields only when `features` contains `daemon_status.activity`. The in-window status bar (S1)
is the primary surface; the daemon modal (S3) and Daemon screen (S4) provide detail. The
menu-bar tray (S2) keeps the owner-approved r9 states, shapes, colors and priorities in §5.8.
Its only changes are background LongHold notice counting and the existing Syncing tooltip's
repo/elapsed text. Holds alone never select Syncing, and tickets never reach the tray (G7).

The bar shows at most three chips, followed by `+N` for the remaining chips; `+N` opens the
daemon modal. Chip targets open the relevant modal section, waiting list or session. Order is:

| Order | Color | Contents |
|---|---|---|
| 1 | Red (`--danger`) | Critically low volume space, unavailable store volume guidance, file-handle pressure, Error-class warnings (down/exhaustion are shown once in the daemon trigger) |
| 2 | Amber (Waiting palette) | Waiting for you |
| 3 | Purple (Conflict palette) | Repositories needing an agent for conflicts |
| 4 | Amber (Waiting palette) | Degraded states: Busy replies, abnormal holds (every P-b LongHold; on 0.2.2 a request hold or a background hold past 30 min), current long waits, actionable auto-rebase failures, config not applied or awaiting a restart, fetch failures, a panicked reconciliation pass (`reconcile.last.panicked`), a failed sessions audit-log write (`sessions_audit_error`), published but not pushed, unresolved measuring errors, low space, version mismatch |
| 5 | Blue (Syncing palette) | Normal background work |
| 6 | Muted | Size-scan counts and partial details |

Repository names, session labels and agent-supplied text render as plain text (G6). The right
side retains the savings upper bound, session count and theme control. Free space appears
only when the daemon reports it; it is absent with 0.2.2. Missing identity fields are not
inferred from the app version. Health distinguishes checking, not running, not responding
and stale reads. Local query-completion observations require at least two health timeouts
and 20 s since the last successful health completion (or no prior Ok) before showing
unresponsive; timeouts within 4 s coalesce. A successful reply or a `Busy/too_many_open_files`
shed resets the timeout count. After a counted timeout, `request_in_flight` counts under the
same 4 s rule until a successful reply or shed clears that evidence. Without a prior timeout,
`request_in_flight` adds no timeout evidence; `not_tauri` and ordinary Busy refusals do not
count either. Before the threshold the trigger stays neutral Checking. After escalation,
`request_in_flight` uses the detail "An earlier request is still waiting for the daemon."
Manual Refresh keeps reads already in flight, preserving their eventual timeout evidence.
S1 observes only the window's own `daemon_status` completions. A reply that arrives after the
window's 5 s deadline is recorded by the tray, which counts it as a good reply, but never reaches
S1. So while `daemon_status` takes 5–15 s, S1 can show not responding while the tray stays up.
This is a known gap: the window has no channel for late replies, and none is added here.
Retained replies keep their original 60-second health age. When Checking on an error and the
last good reply is older than 60 s, the detail is "Not updated for N min" (whole minutes; hours after 60 min)
instead of the error's Busy/retry detail. A rising `fds.accept_errors` counter across successful
replies also signals file-handle pressure, even below 90% occupancy; an initial nonzero value or a reset
does not. When the daemon is healthy (reachable and fresh), the trigger is only the status
dot; the running label and freshness (`Daemon running · Live · updated just now`)
are not drawn in the bar; they appear on hover and in the accessible name.
Checking, stale, down, starting, volume-wait and other non-healthy states keep
their short label in the bar so they are not missed; freshness or error detail
is not drawn in the bar in any state, and appears on hover and in the
accessible name. Health text is shown once on the trigger, so muted states do not take
priority over actionable chips. `store_unavailable` uses a volume-wait trigger and separate guidance
for permission/TCC versus an unavailable volume; `starting` means the daemon is opening its store or
recovering, and the bar shows how far it is (see Startup under Progress bar).

Only chips backed by `warnings[]` target the Warnings section, except activity chips. Activity
chips (0.2.2 background LongHolds and transient deferrals, P-b work) and Busy chips open
Activity, scan chips open Size scan, and low-space chips open Trash (available even while
waiting for du). Other chips open the daemon section; all chips are also listed under Now.
Retained warning and activity chips use the daemon section while a query error hides those lists.
FetchFailed and AnchorNotAdvanced share one fetching-failed chip per repo. A
`sessions_audit_error` chip means writing the sessions audit log failed. The published-but-not-pushed
chip requires an explicit `needs_push` reason; 0.2.2 never emits it, so that chip cannot
appear against 0.2.2. Other pending/published states are not treated as proof of a needed push.

### P-a LongHold fallback

Warnings use serde's externally tagged shape, for example
`{"LongHold":{"repo":"tool","method":"catch_up","since":{"secs_since_epoch":1800000000,"nanos_since_epoch":0}}}`.
Classify the LongHold's own method and start time, without requiring a matching `holds[]`
entry: warnings, holds and queues are sampled independently.

- `catch_up`: blue `Auto-rebase work · tool · 2 min`. A session may be named only when exactly
  one `queues[]` entry has holder `catch_up` and a `since` no later than the LongHold's
  (compare seconds and nanoseconds); otherwise use repo-only copy.
- `old_tree` and `periodic_fetch`: blue `Cleaning old tree` and `Fetching` respectively.
- `daemon`: neutral blue daemon-work copy; it may be session/base creation or reconcile gc,
  so it is never labelled auto-rebase.
- These background methods turn amber at 30 min (`BACKGROUND_HOLD_MAX`). Other methods,
  including request-held `publish`, `push` and `sync`, are amber notices even at 40 s.
  Missing or unusable start times stay notices. A background start later than the App's clock
  (the wall clock stepped back) proves no age under 30 min, so, as in the tray, it is never
  blue work: it is a muted modal notice saying the start time is ahead of this Mac's clock.
  No LongHold alone is red.

A present, non-null LongHold `origin` or the `daemon_status.activity` feature means the daemon
already reports only abnormal LongHolds: every one remains an amber notice, regardless of
method or age. Error and Waiting variant lists continue to match the tray classifier.
`AutoRebaseStuck` with `open_files` is amber; `recent_writes` and `changed_during_move` remain
blue until the existing 24-hour deferral rule, then amber. Blue transient deferrals say
`Auto-rebase waiting`, reserving `stuck` for amber cases. For a repo with several activities,
choose a catch-up LongHold first, then another LongHold, then a transient deferral; age breaks
ties only within a kind. Waiting/pending counts and the lock-wait tooltip belong only to
the LongHold chip. Transient deferrals beside that hold appear as `N deferred`; pending counts
require fresh session data. A deferral chip names one session; the repo's other transient
deferrals appear on it as `N more deferred`, and its tooltip names each
(`Also waiting: s-… (changed during move).`). These chips name a session by its ticket when
the sessions reply knows it, else by its short id. A LongWait chip says the current
attempt is waiting and is shown only below ten minutes; older entries remain in the modal.

### Storage and size scans

The status-bar storage headline is volume free space only, once available. Details show
private bytes as `git-strata alone holds at least X`, with the caveat that usage may be much
higher: blocks shared between bases and sessions are not counted. `exact:false` means
unavailable, not zero; show `as_of` and `(measuring)` when pending or stale. Trash copy gives
entry counts, eligibility and an estimated size, with no promise of freed bytes. `allocated` and raw
logical totals appear only behind Details, labelled as counted once per file and therefore
overcounting APFS clones. They are not an "on disk" total. Savings are `up to X saved`;
incomplete savings carry `(measuring)` and their observation time. `savings.live` sums the
same units as `sessions.all`, so S1 and the modal share one rule: when the session aggregate
or any live session explicitly reports `exact:false`, S1 hides savings and the modal withholds
the live lower/upper bounds (and that session's own), rather than treating allocated fallback
bytes as private measurements. An inexact total, base, dependency or store figure is not part
of that sum and hides no savings.

The volume free-space item opens its own Storage panel, not the daemon modal: the volume
facts first, then Projects, then `git-strata data` (the private bounds above, with the trash
note) and the scan line. The savings chip and size-scan chip still open the daemon modal,
where the `Compared with git worktree` text lives; there is no refresh button, so opening the
panel reads the cached `du` reply the bar already polls. Projects lists one row per
configured repo, biggest first, each with its checkout path under the name; rows with no
final figure (never measured, still measuring, `exact:false`) sit at the bottom by name and
say `Measuring…` or `unavailable` instead of a zero. The rows come from `du.projects.repos`
when `daemon_status.features` contains `du.checkouts` (the app tests the feature string, not
the field, so a partial reply is "nothing reported yet", not "old daemon"); `projects` is
never added into `total` or the `git-strata alone holds` headline. A daemon without the
feature gets the same list built from each repo's bases + dependencies in the existing reply,
with a note that project-folder sizes are not reported. With the feature, bases +
dependencies by project move into a disclosure. The panel carries a note that project and
git-strata sizes can share blocks, so they are not added together. The GUI never measures a
checkout itself (G5).

A scan chip appears only while running and either `full` or older than 60 s. With 0.2.2 it
reads `Measuring storage · 412 done, 140 queued`, using `du.scan` counts. No percentage, ETA
or invented active count is shown. `failed[]` is historical attempt data (duplicates and
resolved failures may remain); show it as `Recent measuring errors` in the modal, without
an amber failure chip.

### Trash and garbage collection

The Trash section of the daemon modal and the Storage window both show `TrashBlock`
(`components/storage/TrashBlock.tsx`, model in `src/lib/gc.ts`). With a daemon that lists
`gc.purge` it gives:

- what a gc would take: the eligible, young and refused entries of the daemon's dry run
  (`gc_preview` = `gc{store:true, dry_run:true}`), with the refused paths behind a disclosure.
  Until that answers, `du` gives the count by age, refused entries included, and the text says
  so. The size is du's `reclaim_min` to `reclaim_max`, called an estimate. It is of all old
  entries, so the text says when some of them stay; entries without a size are counted apart;
- how far the background deletion is, from `daemon_status.purge`, so it moves with the status
  poll: entries to go, what was deleted since the daemon started (`files_removed` counts
  directories too), what could not be deleted and the last error. `du` adds the size of the
  queue once all of it has been measured;
- **Run garbage collection…**, which opens the dialog of §5.5 (`GcDialog.tsx`). The `gc` command
  sends `gc{repo:null, store:false, guarded:true}` without a deadline and one at a time. The daemon
  answers once the entries are queued and deletes them afterwards. The dialog and the run belong to
  the status bar (`src/hooks/useGc.ts`), so one status that fails does not close the dialog, and the
  result is there after the window was closed: how many entries were queued, a line for each repo
  with news, and the repos that were skipped as busy.

The button is off, with the reason next to it, in these cases (`gcOff`):

- the daemon lacks `gc.guarded`. A daemon with only `gc.purge` still supplies previews and progress.
- a gc runs, whoever started it. `inflight` lists such a gc and no dry run; `seal_check.blockers`
  stops after 20 entries, so it is not used;
- `warnings` has an `UnknownPublish` or `UnknownPush`;
- a publish or push runs (`publish`, `publish_execute`, `push` or `chain_resolve` in `inflight`).
  Its outcome is still to come, and a gc that waits for the lock of its repo would go on right after
  it broke off;
- the status does not say all this: `warnings` or `inflight` is missing, or `catch_up` is null,
  because the daemon could not read its store, which has the unknown publishes.

All that is from the last poll. Right before the gc, in its slot, the back end asks for a new
status (`daemon.rs` `outcomes_known`). It checks the same conditions again, including a gc from
another client. It refuses if the status cannot be read or either feature is missing and
marks that local refusal with `detail.not_sent`. The daemon excludes competing writes at
admission and checks for unknown outcomes again before sweeping orphans. This covers a
publish that started or ended after the status reply. A guard refusal is final. The app
never retries with an unguarded request, even if the daemon restarted between calls.

What was refused reads as the last *try* and says in the past tense why the gc did not run, because
the text stays when the reason is gone. An answer that never came reads as unknown, not as failed.
Any other error is shown in the daemon's words and says nothing about how far the gc came, because
it can fail after some repos are done.

The dry run goes over the store's blob rows, the files of those that nothing uses, the trash and
every session's git links. So nothing polls it: it is read while one of the windows is open, when
the polled `du` counts the trash differently, and once after a run, when `du` has counted again.
Until then the block says that it counts again, and shows no count from before the run.
A daemon without `gc.purge` deletes before it answers, which can take an hour, so there the block
keeps du's counts and the command for a terminal.

### Progress bar

Long work shows as a progress bar between the trigger and the chips (`StatusBar.tsx`
`ProgressItem`, model in `src/lib/progressRows.ts`). It shows one row, then `+N` for the rest
(their names are in the tooltip). The app's own work comes first, because the person started
it: an update download (bytes, or percent when the size is unknown) and a drain wait (time
waited). Work with a figure comes next, then work without one.

The rows come from `daemon_status.progress` (feature `daemon_status.progress`, daemon.md
"Progress rows"). For a daemon without it (0.3.6 and older) the app builds the size-scan row
from `daemon_status.scan` (`done` of `done + queued + active`) and takes its age from the
`du_scan` blocker in `seal_check`. The size scan shows once it has run 10 s, or at once for a
full pass, so the short passes the 60 s `du` read starts do not flash the bar. Other passes
have no figure: they show a moving stripe and their age, and only after a minute. The size-scan row also shows the private bytes measured so far in this progress
interval ("3.2 TB private"), only when the daemon lists `du.measured_private` (a 0.3.8 daemon
sends the allocated size as `measured_bytes`), and not while that total is zero. While a row
with a figure shows (and the window is visible and the daemon up), `daemon_status` is polled
every second (`pollPlan` `progress`); otherwise the usual plan applies. While the bar shows
the scan, the scan chip is dropped so the two do not repeat each other.

**Cancel.** The size-scan row has a Cancel button when the row says `cancel: "cancel"` and
`features` lists `du.cancel`. It calls the `du_cancel` command, which sends
`du{refresh:false, cancel:true}` as `Kind::Read` (`du` is a read-only method; the GUI's only
writes are `deps_approve` and the plain `gc`). The daemon drops the queue, gives up the units in
progress and keeps the figures it has; plain reads do not start a scan again for 10 minutes,
while an explicit refresh does. Older daemons refuse the field, so the button is hidden for
them. A failed cancel shows its error in the bar's tooltip.

**Startup.** A starting daemon answers every request with `Busy` / `starting`. Its
`detail.startup_progress` (fields and stages in daemon.md §5.1a, read by
`src/lib/startupProgress.ts`) is then the row, unless the app's own work has one: the stage's
label with its count and percent, or a moving stripe, the detail and the elapsed time when the
stage has no count. The `Daemon starting` card shows the same figures wherever the window
reports a `daemon_status` error, and the Start button's row shows them inline. `daemon_status`
is polled every second meanwhile. A daemon without the field (0.3.14 and older) gets no row, and
a card without figures. `src-tauri/tests/fixtures/startup_progress.json` holds two such answers
as the daemon sends them; `crates/strata-daemon/tests/startup.rs` and
`src/lib/startupProgressContract.test.ts` both check it.

When `daemon_status` succeeds after a `starting` answer, the session list, the open session
and the proposals are read again at once. A `starting` answer that one of these reads still
holds is no longer shown. In the card and in the Start button's row only the stage label is a
live region, so a screen reader is not told the figures on every poll.

### Daemon modal and Daemon screen (S3/S4)

The daemon modal opens from the trigger or a chip. Its title tag follows the S1 trigger's
state, so the two never disagree: green `Running`, neutral `Checking`, and red `Unreachable`
only while S1 shows the daemon down; the daemon section's State row repeats the trigger's
label and, unless running, its detail. Its Now list includes all S1 chips,
including overflow. Classified warnings use human-readable text and severity markers;
each raw entry is behind a neutral Details disclosure. LongHold activity stays blue until
its fallback time cap, abnormal holds are amber, and only Error-class warnings are red.
The Activity section lists repo locks, session queue holders, elapsed times, queued method
counts and per-repo waiting counts. A known session uses its ticket as plain text, with
the id in its tooltip. Independently sampled holds/queues can be absent even when a
LongHold warning exists. While the query is in error the modal hides cached warning/activity
lists instead of aging an old hold as current work.

Storage shows private bounds, their accuracy/measuring state and observation time; group
figures cover sessions, bases, dependencies and store/trash. Affected bounds are unavailable
for inexact measurements. Allocated/raw logical counts remain behind Details. Savings retain
live context, per-session figures and creation/copy timing where reported; accuracy is
preserved when deciding which bounds are available. No daemon (0.2.2 or P-b) reports the
accuracy of the cumulative sum (`savings.cumulative`), so the modal never shows a numeric
cumulative savings bound, even when current figures are exact; it keeps recorded-session
counts, removed/unmeasured counts and creation/copy timing. Trash gives its entry counts
and eligibility, `No trash entries reported.` when du reports zero entries (not "empty":
du also reports zero for a trash directory it could not read), and
`Trash measurements are not available yet.` only while du has given no trash counts. Trash that
has no size (`unmeasured`, feature `du.trash_on_request`) reads `not measured` instead of a zero
and never `(measuring)`, since no scan is coming; a note gives the number of such entries and
the command that measures them, `git-strata du --refresh`, which the app does not run. The
scan section shows
done/queued counts and historical measuring errors on 0.2.2, or active/done/queued counts and
current unresolved units/errors/timestamps on P-b. The daemon section provides health,
socket, session/hold/waiting/warning counts, `Leftover directories` (the sessions reply's
`leftovers`: directories that belong to no session), reconciliation, file handles/accept
errors and configuration facts. A file-handle limit the daemon could not read (`fds.limit`
null) shows as `N open, limit unknown`. Optional version, pid, started and uptime are marked
unreported when missing; none is inferred for 0.2.2.

The full-page Daemon screen, reached through the command palette, reuses the classified
warning list and private-storage headline. It also shows socket, reconciliation/hold counts,
per-repo waiting counts, and links to sessions with unavailable upstream detail. Raw warnings
remain behind Details and allocated clone totals are not used as its storage headline. Its
warnings name a session by its ticket when the sessions reply knows it. A failed poll does
not blank it: by S1's freshness rule it keeps the last good reply while that reply is at most
60 s old and the error is not a stopped, starting, shedding or volume-waiting daemon, says
`Showing the daemon's last answer (N s ago).` under the error, and drops the `Running` tag.
Past that it shows nothing from the cached reply. S1's not-responding escalation counts
timeouts in the status bar and is not applied here: from that escalation (20 s at the
earliest) until the 60 s limit, the screen can still show the labelled last answer while S1
says not responding.
S3/S4 reuse the existing query data; they add no daemon command or poll.

### P-b sources and compatibility

The App accepts optional `activity[]`, `busy`, `volume`, `scan`, `version`, `pid`, `started`,
holder `origin`/`elapsed_ms`, LongHold `origin`/`session`, and `du.scan.active`/`unresolved`.
New display sources are gated by `daemon_status.activity`. `volume.path`, `volume.mount` and
`volume.name` (feature `daemon_status.volume_name`) name the measured volume. No request field, RPC method,
Tauri command, poll or `api` is added. The existing legacy cadence continues to depend on
the presence of `api`, not this reply feature. The 0.2.2 incident fixture and fallback remain unchanged.

Activity entries younger than 3 s are omitted. The oldest outer activity covers its repo
(session creation covers its `repos`, suppressing child work chips); there is at most one
activity chip per repo. A dependency install holds no repo lock, and neither does an old-tree
check (`old_tree_check`, new-lock §3) while it walks, so no request waits on them:
lock-holding work in the same repo (a move, publish or push, for example) covers the repo
first, however much younger, and an install or an old-tree check is shown only for a repo no
such work covers. Examples: `Moving gwd-9492 to new main · tool · 2 min`, `Rebasing
after publish · tool`, `Sync moving s-… · tool`, `Rolling out deps 2/5 · tool`, `Building
base · tool`, `Creating session gwd-9500 · 3 repos`, `Installing dependencies · tool`,
`Checking old tree · tool`, `Publishing tool`, and `Pushing tool`. S1 uses the session ticket
when the sessions reply knows it, else a short id. Elapsed time comes from the daemon's
monotonic milliseconds; the existing five-second UI clock advances it between health replies.
Repo waiting counts (never on a dependency install's or an old-tree check's chip) and fresh
session pending counts append `N waiting` / `N pending`. The tooltip gives the
move phase or creation step and explains the 30-second Busy refusal/retry rule, except for a
dependency install or an old-tree check, which hold no repo lock. The Daemon modal names an
old-tree check `Checking an old tree`.

Activity chips stay blue however long the work runs. The daemon judges what is abnormal (a
move or rollout step past 30 min, a background hold past 30 min, a request hold past 30 s,
publish/push included) and reports it as a LongHold, so every LongHold from P-b is amber:
`tool locked for 31 min by auto-rebase (gwd-9492)`, naming the session by ticket when the
sessions reply knows it, else by short id, and never by origin. No LongHold is red. A plain
`origin: background` hold over 10 s with no registry activity or LongHold
gets neutral blue `tool busy with daemon work`. These states do not select a tray icon.
The modal lists registry work, locks and queues, as well as Busy totals/recent replies.

Busy chips use `busy.recent` within ten minutes, grouped by scope, independently of any
remaining hold. Known scopes say `3 requests got Busy · tool (auto-rebase of gwd-9492)`;
unknown scopes use `Some requests got Busy`. A truncated ring uses one aggregate
`50+ requests got Busy` chip, because evicted events cannot be attributed to a repo.
`busy.total` is since daemon start and appears only in the modal, alongside recent methods,
scope, reason, holder/session and times.

The right side shows sampled volume free space. Amber is below `min(15% of size, 100 GB)`;
red is below `min(5% of size, 20 GB)` (decimal GB thresholds). A level clears only above
110% of its threshold. The component retains the previous level outside the pure model,
including across a stale/missing sample. `volume.as_of` over 60 s old shows `—` without a
low-space chip. Ages are measured from the later of the five-second UI clock and the reply's
arrival, so a sample, Busy reply or daemon start newer than the last tick is current, never stale. Missing/null volume has no numeric free-space fact. The modal shows free,
size and sample time with the APFS caveat: this space is shared, excludes purgeable space,
and can differ from Finder; size minus free is not git-strata usage. Low-space chips land
on Trash: its counts and the garbage collection button (the CLI command for a daemon without
`gc.purge`), with no promise of freed bytes.

The volume is always the one holding the daemon's data root (store, sessions, dependency
trees; every checkout must share it), never the startup disk as such. A reply with
`volume.name` labels everything by that name: the right side reads `GWD · 30 GB free`, the
chip `GWD is low on space · 30 GB free`, the modal `GWD: 30 GB free of 2.0 TB` with
`Mounted at /Volumes/GWD; holds the git-strata data root …`. A 0.2.3 reply has no name; it
measured the same data root, so the thresholds still apply and the label is `Store volume`
(`Store volume is low on space · …`), never the ambiguous "Data volume" (on macOS that also
names the startup disk's APFS Data volume). A blank name counts as none. The bar and chip cut
a name longer than 20 characters to 19 and `…` so the figure stays visible; the modal shows it
whole.

P-b scan chips use the lightweight `daemon_status.scan` counters, so they do not need du:
`Measuring storage · 412 done · 4 in progress · 136 queued`. They appear only while running
and for a full pass or a pass older than 60 s. From 0.3.7 `running` means a pass runs or a
full sweep is owed; while a drain holds the owed sweep back, `scan.paused` is true and the
chip reads `Measuring storage · paused · 412 done · 136 queued` (the Daemon modal: "paused
while the daemon finishes other work"). The progress row stays with its Cancel and the detail
starts with `Paused`, but a paused row does not ask for the 1 s poll. A missing `paused`
(0.3.6 and older) reads as false (Codex r3 #7, mythos plan slice 11). The status contract has no start time, and
`du.scan.started` may be an earlier pass's, so the App times a pass from the first reply it saw
running, until a reply shows none running (never before the daemon's `started`). Unresolved count
comes from `scan.unresolved_n`, falling back to `du.scan.unresolved.length` if not reported.
Only current unresolved failures create amber `Couldn't measure N items` chips; the modal
shows unresolved unit/error/time rows. `Recent measuring errors` remains an old-daemon
history view and is hidden on P-b, whose failed history may contain resolved attempts.

The footer shows `App X · daemon Y` and keeps the App version visible at the
narrowest width. An available update appears beside the version pair. Clicking the
version pair, the `Restart daemon` chip or `Update to X` opens the Versions modal and
nothing else (it is not a section of the daemon modal). It shows App, Daemon (with api),
PID, uptime, the verified launchd program, the CLI link labels and the store schema, and
one update status: checking (with a disabled, spinning `Check for updates`), up to date
(the app version and last check time, and `Check for updates`), update available (release notes
link, the store schema upgrade it would run, an `Update to X` button that starts the existing
confirm dialog, and `Check for updates`), skipped (with `Check for updates`), not checked yet
with `Check now`, check failed with the error and `Check again`, or an update already in
progress (no check button; its window shows the steps). The check is the same command as the
menu bar and Settings. Opening Versions also runs that check when the last result is from a
previous launch or is older than an hour. Automatic checks (after 15 seconds, every six hours,
and on wake when a check is due) still run in the background; a cached “Up to date” from an
earlier session is not treated as a check in this one.
The facts sit in titled groups (Components, Running daemon, Install, then Update) on one
label/value grid with no colons; versions, schema, PID and paths are monospace. The PID and
each path have a `Copy` button, and a path wraps only after a slash. `Restart daemon`,
the check button and `Update to X` share one bottom row with `Settings`.
`Restart daemon` appears only when App and daemon versions differ. `Settings` is a
link at the bottom left; it holds **Open at login** (off by default) and **Check for updates automatically**. Move / Set up / Install CLI are a `Setup` section of the daemon modal,
present only when one applies; the confirm dialog's `Open Daemon panel` opens it there.
Version drift offers a safe daemon restart. The expected restart
window suppresses disconnect notices while independent errors stay visible.
Muted `Daemon restarted 2 min ago` appears only for a restart the App saw: a reply whose pid
or `started` differs from an earlier reply's, while that start is less than ten minutes old.
The first daemon the App sees, such as one started at login just before it, is no restart.
Display `activity[]` remains distinct from the admitted-write `inflight[]` list used for
safe drain (§5.9); display activity is not an admission or quiescence proof.

### Copy feedback, selection and wording (UI polish)

- **Sessions.** With rows visible and no session open, I see how many sessions match
  the filters, how many items need my attention and the shortcuts below the table. I can click a
  row, press Enter or Space on a focused row, or search with ⌘K. An empty list offers
  `git-strata new --repo REPO` to copy and edit. An empty filter result offers Clear.
- **Copy buttons.** `Copyable`, `CopyIdentifier` and `CopyCommand` share the 20 px icon
  button (`CopyButton` in `components/Facts.tsx`). Its
  `aria-label` names what it copies (`Copy PID`, `Copy /opt/homebrew/bin/git-strata`). A click
  writes the exact text to the clipboard. A check and **Copied** indicate success.
  A red cross and **Couldn't copy** indicate failure. Both answers go to the tooltip and a
  visually hidden live region and reset 1.6 s after the clipboard settles. The value
  beside the button stays selectable, so a refused write never blocks a manual copy.
- **Identifiers.** I can click a ticket, session ID, repo, branch, hash, checkpoint ID
  or path in session details. The value labels its native button, so I can also tab to it
  and press Enter or Space. A short hash copies in full. A branch copies without its
  state. In conflict review, the relative path copies as a full path when the root is known.
  A session without a ticket shows its ID once.
- **A labelled button that copies** (`Copy diagnostics` in the update progress dialog) keeps its
  text and answers with a toast (`Diagnostics copied`); it is the only place that does.
- **Selection.** Chrome, buttons and clickable session rows ignore drag selection.
  I can select form fields, code, paths, alerts, logs, update output and webhook details.
  `lib/selection.ts` follows computed CSS, including `.selectable` and the scoped fact
  styles. ⌘A and Ctrl+A stay native in editors and select only the active text block
  elsewhere. Keep `.mono` on a span inside an antd `Button` so the button keeps its cursor.
  `src/components/selection.test.ts` checks the guards and every stylesheet.
- **Wording.**
  - An action that goes on to open something further ends with an ellipsis; a button that
    acts at once does not (**Check for updates** has none, in Settings, the menu bar and ⌘K). A bare
    in-progress label ends with an ellipsis (`Waiting for the daemon to answer…`); one that also
    gives an instruction is a sentence and ends with a period. Status-bar labels take no period,
    and no ellipsis except `Checking the daemon…` and the planned restart (`Daemon restarting…`).
    The macOS Files and Folders wait is one string
    (`PERMISSION_WAIT` in `lib/updateCopy.ts`) in the update, Move and Setup dialogs.
  - Full sentences end with a period; status labels do not.
  - A store upgrade reads **from schema 7 to schema 8** (never `v7`, which reads like an app
    version) in every dialog, including Versions.
  - A Settings location is written with arrows: `System Settings → Privacy & Security → Files and Folders`.
  - App copy has no em dash joining two sentences (the quoted migration messages in §5.7 and §6
    predate this rule). A planned restart says `Daemon restarting…`
    (`copy.daemon.restarting`) in the status bar, the Daemon modal and the Daemon screen.
  - The free-space figure in the status bar opens the Storage panel (**Show storage**); the
    saved-space chip opens the Storage section of the Daemon modal.

## Webhooks in the session detail

The last panel of a session's detail lists the daemon's webhooks (`components/WebhooksPanel.tsx`,
model in `src/lib/webhooks.ts`). The title of that window is the ticket, so it is where somebody
looks up one task. The `[webhooks.<name>]` tables are not a session's, though: an event goes to each
hook that subscribes to it, whosever it is, unless a `webhook emit` names the hooks it is for. The
panel says so, and lists them all in every session.

| Column | Source (`daemon_status.webhooks.hooks[]`) |
|---|---|
| Webhook | `name` |
| Endpoint | scheme and host of `url`, the port when it is not the scheme's own, then `/…` |
| Events | `events`, one per line; an empty list says that the hook gets nothing |
| State | On or Off, from `enabled` |
| Last delivery | how it ended with the HTTP status or the reason, when, which event, and whether it was about this session or another; `Not sent` when nothing could sign it or no request could be built; below it the deliveries that wait |

- **Secrets.** The daemon leaves out the URL after its host, the header values, the key, the token
  and where they are read from (daemon.md "Webhook status"). The app gets none of them, and the
  panel says that they are not shown.
- **Read.** The `webhooks` command sends `daemon_status{verify:false, webhooks:true}` in a flight of
  its own, every 10 s while a detail is open, however often the detail itself is read. The status
  poll does not carry it. The daemon keeps the end of a delivery for 24 hours, so an older one reads
  as none in that time. When it could not read its record (`unavailable`), a hook without a delivery
  says `Not known`. After a failed read the panel keeps what it had and says that this may be out of
  date; an error stays until the next answer.
- **Older daemon.** Without the feature `daemon_status.webhooks` there is no panel and no request:
  that daemon refuses the field.
- **No action.** The panel sends nothing. A test message stays `git-strata webhook test`.

## Run output

What the daemon's long work goes through, live (`components/RunOutput.tsx`, model in
`src/lib/runs.ts`, strings in `src/lib/runsCopy.ts`). The source is `daemon_status.runs`
(daemon.md "Runs"). A **run** is one request that writes, such as a publish, a sync or a strict
plan, or one background pass. Its **parts** are what it does per repo and per session.

| Place | Runs |
|---|---|
| Session detail, under the facts | the ones that did something for this session; without one there is no panel |
| Daemon status window, after Activity | all of them; without one a line says what will be there |

The view is as high whatever it shows, so a new run, a new line or an error does not move what is
below it.

- **The whole run or one part.** The tabs on the left are `Whole run` and one per part, such as
  `Check plan · tool`, `Publish · tool` or `Move · T-101 · tool`, each with the time it took. The
  same work once more has a number, `Build base · tool (2)`. Beside the tabs are the lines of all
  parts in the order they began, with the name of the part before each, or those of the chosen part
  alone. A line is a step of a move or of a new session, or a stage that took long: a check with its
  command, a git command, a scan, a wait for a lock. What goes on has a dot, and its time counts on.
- **What a run is called.** `Publish · T-101 · tool`: what the request named, and where it named
  nothing, what its parts are for. So a new session for `tool` has `tool` in its title, and its part
  has the siblings that it got workspaces of. More than two sessions or repos are counted. In the
  detail of a session its own name goes without saying, but two sessions are counted there too: the
  other one's name alone would read as if the run were only for that one. A session goes by its
  ticket, with its id where several sessions have the same one. The part of a rollout says how many
  sessions it has moved; each of its moves is a part with the session's name.
- **It follows by itself.** The log stays at its end until the reader scrolls up; then the lines in
  view stay where they are, also when the daemon lets go of older ones. The view shows the first run
  of the daemon's list: one that goes on, else the newest. But it stays with the run that it shows
  until that has ended, and for 10 s more, so that its end is seen. A run stays for as long as the
  reader is busy with it, which is once they picked it or a part of it, or scrolled up in it.
- **The way to the first run.** While the view shows another one, `Show the latest run` goes there,
  or `Show the run in progress` when that is an older one that still goes on.
- **What is no longer kept.** The daemon keeps the last 300 lines of a run. The whole run says how
  many it let go of, and a part whether its first lines are missing or all of them.
- **How it ended.** `Done after 9.3 s`, or `Failed` with the daemon's message. A request answered
  with the code `Unknown` says `Outcome unknown` and never reads as a failure, except for the
  reasons that say for certain that an install failed (`install_failed`, `inputs_modified`,
  `staging_failed`, `previous_attempt`, and `timeout` of an install by itself). A failed auto-rebase
  says for which session and repo first: `T-102 · tool: …`. `Done` means that the request was
  answered without an error; what it did is in the views of its result.
- **What it does not have.** What a check or an install prints, because that can hold secrets
  (daemon.md "Runs"). A `git-strata flow` run: the CLI runs it, and the app opens none of its files
  (G5).
- **Read.** The `runs` command sends `daemon_status{verify:false, runs:true}` in a flight of its
  own, only while one of the two views is open: every second while something goes on, else every
  5 s. The checks of old trees do not count as that: they are in no run and go on for minutes. The
  status poll does not carry it. A name that only a newer daemon has is shown as it is.
- **Without an answer.** While the daemon is down or starting there is no panel, because its runs
  ended with it. From a daemon that is only slow the panel keeps what it has, and after a failed
  read it says that this may be out of date. An error stays until the next answer.
- **Older daemon.** Without the feature `daemon_status.runs` there is no panel and no request:
  that daemon refuses the field.
- **No action.** The panel sends nothing, and all it shows is plain text (G6).

## Sessions that could not move

The result of an approved dependency proposal (`components/ReviewModal.tsx`, model in
`src/lib/approve.ts`) has one row per session. A session that stayed where it was says why there
(`components/MoveAnyway.tsx`, `src/lib/inUse.ts`). All of it is plain text (G6):

- **Why**, in one sentence, such as
  `Programs have their current folder in this workspace, so it was not moved.` Where the app has no
  sentence of its own, it is the error code with the daemon's `message`. A daemon up to 0.3.18 sends
  one only with an error that has no `detail`, so for the others it is the `reason`.
- **Fix:** the daemon's `fix`, word for word. A refusal for open dependency files comes without one,
  so there the app says to quit those programs.
- **The programs in the way**, by command, the one with the most processes first. A line has the
  pid, how the program holds the workspace (`current folder`, `open file` or `loaded file`) and
  where, from the top of the workspace. The heading counts them: `3 processes: zsh (2), node`. A
  list of more than five lines starts closed. `And 4 more.` is for those that the daemon counted but
  did not name.
- **What the daemon sent**, closed: the JSON, when the lines above leave some of it out.

A session that did move lists the programs that are still in the folder the move replaced
(`MoveReport.warnings`) in the same way.

**Move anyway…** is there for a session that only programs with their current folder in its
workspace kept from moving (`OpenFiles`, `cwd_holders`). It does for that session what
`git-strata deps approve N --sessions S --allow-cwd-holders` does:

- **A step of its own comes first.** It says that these programs stay in the old folder, names them
  and gives the command for a terminal. Its button sends
  `deps_approve{proposal, sessions: [S], allow_cwd_holders: true}`; Enter is not bound to it (G3).
- **The same prompt.** The daemon asks as it does for **Approve**, so nothing gets around the
  confirmation (G1). The field only says who may be left behind. The app's back end refuses it
  unless the request names exactly one session, because the dialog shows the programs of no other.
- **What it does not get past.** Open or loaded dependency files still stop the move, and their row
  has no such button. After an unknown outcome no row has one.
- **Afterwards** the answer replaces that session's row and leaves the others as they were, also
  when the dialog was closed before it came. A refusal before the move, such as a cancelled prompt,
  names that session and explains why it stayed. The daemon can also fail reading the proposal after
  moving the workspace. If the error leaves the result uncertain, the row says `Unknown` and the
  reader must reopen the review for fresh data before trying again. The proposal stays Pending
  until the daemon marks it Applied once no session is left to move.
- **Older daemon.** No check is needed: a daemon that answers `cwd_holders` also takes the field.
  Both came with 0.2.0 (`deps.cwd_guard`).

## Release worker check

Before copying or signing the app, `pack/assemble.sh` checks the CLI, daemon
and desktop executable for the production build marker. The source app is also
checked for a test worker or a renamed test-seams helper. The release workflow
runs the same check on the build inputs, and the standalone CLI packager checks
its two binaries before staging them. The release smoke test repeats the check
on the extracted CLI archive and assembled app before upload.

## Shared transport and the CLI version field

A `strata_client::Request` can serialize the optional `client` release.
The CLI negotiates that field per RPC. The existing desktop transport calls
send the original envelope, including the identity check on a drain stream.
The reply parser preserves the exact legacy unknown-`client` rejection so a
CLI can distinguish it from a handler error before considering a resend.

`strata_client::drain_idle(&status)` is the one idle test for a drain, shared by
the app's restart and move flows. With `daemon.seal_check` it returns the
daemon's own `seal_check` (`authoritative: true`: idle means a seal would pass).
For an older daemon it builds the legacy view from `inflight`, `holds` with
`origin == "background"` and every `queues[]` entry that has a holder, and marks
it `authoritative: false`; the seal reply stays the final answer.
`strata_client::not_idle_blockers(&error)` reads `detail.blockers` from a
`not_idle` refusal and is empty for a daemon without the feature.

The app's drain wait (`update/drain_wait.rs`, used by the restart and move
flows) pauses first. Before anything else it checks one status: a request
waiting on a confirmation prompt refuses with `Busy daemon_busy` and the
blockers in `detail.blockers`. A daemon with the soft phase
(`daemon.drain_prepare`, every daemon since 0.3.4, which needs no newer
method) is then asked to pause: background passes (size scan, old-tree,
catch-up, reconcile, seed refresh, purge) stop within a directory or a claim,
whatever their age, and a user's request (a push, say) is waited for with no
ceiling, shown with its age, until it ends or the user cancels. Nothing is
fenced during that wait. An older daemon without the soft phase keeps the age
pre-check: any blocker that has run for 30 s or more (`PRECHECK_LONG`) refuses
up front, without a lease. After the first lease it waits at most
3 min (`DRAIN_WAIT`, monotonic, from the lease, not reset by a lease re-acquire); on timeout it
releases the lease and returns `Busy drain_timeout` with `blockers` and
`waited_s`. `UpdateState::Draining` carries `blockers`, `waited_s` (in 5 s
steps) and `hidden`: true when an older daemon's status showed nothing but its
seal said `not_idle`, i.e. work this version cannot list.
The dialogs name each blocker through one map in `src/lib/drainBlockers.ts`
(`du_scan` is "size scan"; an unknown pass shows its raw name) and show its age
in minutes. While waiting they also show the time waited ("Waited 4 min 10 s")
and name a request waiting for Touch ID. A refusal or timeout says why, that
nothing was changed, how long it waited and what still runs
(`drainErrorCopy`); a refused or timed-out restart offers **Try again**.

The move flow (`move_daemon.rs`) uses the same module. The pre-check runs
before `acquire` and before any journal hold, and only for the forward move; a
refusal restores the formula daemon with `move_restored` and puts the cause
(`move_daemon_busy`, or `move_drain_timeout` after 3 min) with its `blockers`
in `detail.drain`. A rollback has already swapped, so it never releases: it
keeps waiting and keeps showing `Draining` with `waited_s` and the blockers. A
resumed move starts its 3 minutes again (the timer is not journaled).

**Soft phase first** (slice 10d). When the daemon advertises
`daemon.drain_prepare`, the drained restart (`restart.rs`) and the update
install (`install.rs`) first send `drain{prepare:true, ttl_s:120}`, renew it
every 30 s and poll `daemon_status` once a second, showing the same `Draining`
blockers, until the daemon's seal check is idle. No lease exists yet, so
writes still run; background passes yield. Then the lease and seal run as
before and normally seal at once. The soft phase has no ceiling (it fences
nothing; Cancel ends it); the restart's 3-minute ceiling counts from the lease. The install's soft phase has no ceiling
either: a push or a Touch ID prompt is waited for as long as it takes, and
the dialog lists it with the time waited (counted from the start of the drain,
in 5 s steps). If work admitted just before the lease keeps the daemon busy
for 10 s (`LEASE_PATIENCE`), the install releases the lease and goes back to
the soft phase, so new writes are not fenced behind long work; it takes the
lease again once the daemon is quiet. Cancel ends either wait. Tests:
`soft_phase_has_no_time_limit_and_shows_how_long_it_has_waited`,
`work_admitted_just_before_the_lease_does_not_keep_writes_fenced`. On cancel or error the app sends
`drain{prepare:false}`; after an accepted seal it does not (the daemon ends
it). A crashed app leaves only the 120 s TTL. Older daemons: unchanged lease
flow. The forward move (`move_daemon.rs`) does the same before its lease and journal hold, with no ceiling until the lease (the 3-minute `move_drain_timeout` counts from the lease); a rollback keeps the lease flow.

The no-bootout swap (`hot_swap.rs`) is the ordering and the failure policy for
a daemon that advertises `daemon.hold_exit`: hold the drained daemon (`seal`
with `then: hold`), replace the bundle with one atomic rename (the held process
keeps its old inode), then seal the same lease with `then: restart`. The daemon
exits 75 and launchd's `KeepAlive` starts the new binary at the same path; the
job is never booted out. A refused swap releases the hold; a refused restart
after the swap puts the old bundle back and releases, or, if it cannot,
releases and reports `bundle_newer_than_daemon` (the drained restart flow takes
it from there). `hot_swap.rs` is the
standalone ordering, tested against fakes; the install coordinator
(`install.rs`) runs the same sequence as journaled steps. The hold is its own
phase (`holding`, with `details.hot`); a held lease has no TTL, so a crash
leaves writes refused until the next launch, and `reconcile` reads the daemon
and releases an orphaned hold (or finishes the restart if the swap had already
happened). The coordinator takes this path only when the daemon advertises
`daemon.hold_exit`, the host says `hot_swap_ready` (plist needs no migration)
and the setting is on; otherwise it runs the cold path unchanged. The setting is
**off by default** (`GIT_STRATA_HOT_SWAP=1` turns it on in a developer's
environment) until the swap has been verified under real launchd.

The app asks the bundled daemon for a plist **without** `Sockets` unless
`exec::socket_activation_enabled()` (off by default; `GIT_STRATA_SOCKET_ACTIVATION=1`
adds `--sockets`), so with the default no plist is migrated and
`allows_hot_swap` is always true. When it is on, the cold update path adds the
launchd `Sockets` entry to an existing plist
(`plist_migrate.rs`): right before `bootstrap`, with the job unloaded, a plist
that is exactly the bundled template minus `Sockets` is replaced by the
template (atomic write, 0644). A plist that differs in any other way is left
alone and the daemon keeps binding its own socket. A plist that still needs the
entry must take the cold path once, so `plist_migrate::allows_hot_swap` is
false for it. A rollback bootstraps whatever plist is on disk; an older daemon
does not know launchd's socket and binds its own over it.

A worker advertising `daemon.handover` supplies the optional `handover`
field on the desktop's status reply. If its identity-checked drain stream
receives `Busy upgrading` with `generation_changed: true`, the caller needs
a fresh connection and identity check before issuing a control request.
