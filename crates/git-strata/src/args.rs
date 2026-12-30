//! The one command tree (cli.md §3, §3.1). `git-strata` and `git strata`
//! parse the same tree (D1). No flag skips a TTY check or a confirmation.
//! The local skill updater's --force only refreshes already-current files.

use clap::{Args, Parser, Subcommand, ValueEnum};

#[derive(Debug, Parser)]
#[command(
    name = "git-strata",
    version,
    about = "Per-session workspaces over shared base snapshots",
    subcommand_required = true,
    arg_required_else_help = false,
    disable_help_subcommand = true,
    after_long_help = crate::help::TOP
)]
pub struct Cli {
    #[command(flatten)]
    pub wait: WaitArgs,
    #[command(subcommand)]
    pub cmd: Cmd,
}

/// `--session` / `--all` (both together is `both_selectors`).
#[derive(Debug, Args, Clone, Default)]
pub struct Select {
    /// Session id or ticket (an ambiguous ticket is AmbiguousMatch)
    #[arg(long)]
    pub session: Option<String>,
    /// Every live session
    #[arg(long)]
    pub all: bool,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// Read a help topic or a command's installed help
    Help {
        #[arg(value_name = "TOPIC|COMMAND")]
        topic: Vec<String>,
    },
    /// Merge main into the current session, or inspect local upstream state
    #[command(after_long_help = crate::help::SYNC_AFTER)]
    Sync(SyncArgs),
    /// Create a session of workspaces (--repo: only those repos)
    #[command(long_about = crate::help::NEW, after_long_help = crate::help::NEW_AFTER)]
    New {
        /// Ticket name (also accepted positionally)
        #[arg(long = "ticket", value_name = "T")]
        ticket_flag: Option<String>,
        /// Ticket name
        #[arg(value_name = "TICKET")]
        ticket: Option<String>,
        /// A repo the session gets, tracked (repeatable or comma separated); only these get a workspace
        #[arg(long = "repo", value_delimiter = ',', value_name = "R")]
        repo: Vec<String>,
        /// Repos to track, comma separated; every configured repo still gets a workspace (the full sibling layout)
        #[arg(long, value_delimiter = ',', value_name = "A,B")]
        repos: Vec<String>,
        /// The AI agent creating the session (default: STRATA_AGENT, else detected: claude-code, codex, cursor-agent)
        #[arg(long, value_name = "NAME")]
        agent: Option<String>,
        /// Local revision at or ahead of main (REV for one repo, or R=REV)
        #[arg(long, value_name = "[R=]REV", allow_hyphen_values = true)]
        base: Vec<String>,
        /// Skip the seed_caches (build caches such as target/): the first build is cold
        #[arg(long)]
        no_seed_caches: bool,
    },
    /// Add workspaces of more repos to an existing session
    #[command(after_long_help = crate::help::ADD_AFTER)]
    Add {
        /// Session id or ticket (default: the session of the current directory)
        #[arg(long)]
        session: Option<String>,
        /// A repo to add, tracked (repeatable or comma separated)
        #[arg(long = "repo", value_delimiter = ',', value_name = "R")]
        repo: Vec<String>,
    },
    /// Session status (cwd's session, --session, or --all)
    #[command(after_long_help = crate::help::STATUS_AFTER)]
    Status {
        #[command(flatten)]
        sel: Select,
        /// From the store alone: the session fields and each workspace's
        /// recorded health, path and checkpoint (no drift, seeds, mirrors,
        /// old trees)
        #[arg(long)]
        brief: bool,
    },
    /// List live sessions from the store
    #[command(after_long_help = crate::help::LS_AFTER)]
    Ls {
        /// A table for people instead of the envelope (errors stay envelopes)
        #[arg(long)]
        table: bool,
    },
    /// Record a checkpoint (exactly one of --tool-call / -m)
    #[command(after_long_help = crate::help::CHECKPOINT_AFTER)]
    Checkpoint {
        /// Tool call id (hook mode; reads the hook JSON on a non-TTY stdin).
        /// Without a value, the id is the hook JSON's `tool_use_id`
        #[arg(long, value_name = "ID", num_args = 0..=1, default_missing_value = "")]
        tool_call: Option<String>,
        /// Manual checkpoint message
        #[arg(short = 'm', long = "message", value_name = "MSG")]
        message: Option<String>,
        /// Session id or ticket (default: cwd's session)
        #[arg(long)]
        session: Option<String>,
        /// A changed path (repeatable)
        #[arg(long = "path", value_name = "P")]
        paths: Vec<String>,
    },
    /// Restore a checkpoint (whole workspace, or only the given paths)
    #[command(after_long_help = crate::help::RESTORE_AFTER)]
    Restore {
        /// Checkpoint id
        checkpoint: String,
        /// Paths to restore
        paths: Vec<String>,
        /// Session id or ticket (default: cwd's session)
        #[arg(long)]
        session: Option<String>,
    },
    /// Search session workspaces (cwd's session, --session, or --all)
    #[command(after_long_help = crate::help::GREP_AFTER)]
    Grep {
        /// Regular expression
        pattern: String,
        #[command(flatten)]
        sel: Select,
    },
    /// List workspace files matching a glob (default: every file)
    #[command(after_long_help = crate::help::FILES_AFTER)]
    Files {
        /// Glob over repo paths
        glob: Option<String>,
        #[command(flatten)]
        sel: Select,
    },
    /// Show changes: against the base (default), or between two sessions
    #[command(after_long_help = crate::help::DIFF_AFTER)]
    Diff {
        /// Against the pinned base (default)
        #[arg(long)]
        base: bool,
        /// Session id or ticket (default: cwd's session)
        #[arg(long)]
        session: Option<String>,
        /// Two sessions to compare (needs --repo)
        #[arg(long, num_args = 2, value_names = ["A", "B"])]
        between: Option<Vec<String>>,
        /// Repo to compare (default: cwd's repo, or the session's only repo)
        #[arg(long)]
        repo: Option<String>,
    },
    /// Dependency proposals
    #[command(subcommand, subcommand_required = true, after_long_help = crate::help::DEPS_AFTER)]
    Deps(DepsCmd),
    /// Publish session changes to the publish branch
    #[command(
        long_about = crate::help::PUBLISH,
        after_long_help = crate::help::PUBLISH_AFTER,
        args_conflicts_with_subcommands = true
    )]
    Publish {
        #[command(subcommand)]
        cmd: Option<PublishCmd>,
        /// SESSION:PATH or SESSION:REPO:PATH to include (repeatable)
        #[arg(long = "from", value_name = "S:[REPO:]PATH")]
        from: Vec<String>,
        /// Checkpoint and preview without publishing
        #[arg(long, conflicts_with = "assign")]
        dry_run: bool,
        /// Pin a plan for review without publishing
        #[arg(long, conflicts_with_all = ["assign", "dry_run"])]
        prepare: bool,
        /// Check all candidates together during --prepare
        #[arg(long, requires = "prepare", conflicts_with_all = ["assign", "dry_run", "plan"])]
        validate_group: bool,
        /// Publish exactly what this plan pinned, or nothing
        #[arg(
            long,
            value_name = "PLAN_ID",
            conflicts_with_all = ["from", "assign", "dry_run", "prepare", "message", "message_for"]
        )]
        plan: Option<String>,
        /// Same as `git-strata assign --file FILE --session SESSION`
        #[arg(long, num_args = 2, value_names = ["FILE", "SESSION"])]
        assign: Option<Vec<String>>,
        /// Commit message paragraphs (repeatable)
        #[arg(
            short = 'm',
            long = "message",
            value_name = "TEXT",
            conflicts_with = "assign"
        )]
        message: Vec<String>,
        /// Override a repo's message (repeatable; paragraphs joined)
        #[arg(long, value_name = "REPO=TEXT", conflicts_with = "assign")]
        message_for: Vec<String>,
    },
    /// Push a repo's publish branch (asks for confirmation when configured)
    #[command(long_about = crate::help::PUSH, after_long_help = crate::help::PUSH_AFTER)]
    Push {
        /// Repo name
        repo: String,
    },
    /// Assign a conflicted file to a session
    #[command(after_long_help = crate::help::ASSIGN_AFTER)]
    Assign {
        /// Repo path of the file
        #[arg(long, value_name = "PATH")]
        file: String,
        /// Session id or ticket
        #[arg(long)]
        session: String,
    },
    /// Mark work done or active; leaves the workspace and checkpoints intact
    #[command(after_long_help = crate::help::MARK_AFTER)]
    Mark {
        /// Session id or ticket
        #[arg(long)]
        session: String,
        #[arg(value_parser = ["done", "active"])]
        state: String,
        /// Completion note (1–2000 UTF-8 bytes; tabs and newlines allowed)
        #[arg(long)]
        note: Option<String>,
        /// Setter agent (default: STRATA_AGENT, else detected like `new`)
        #[arg(long, value_name = "NAME")]
        agent: Option<String>,
    },
    /// Remove a session (a full publish closes its session by itself)
    #[command(after_long_help = crate::help::RM_AFTER)]
    Rm {
        /// Session id or ticket
        #[arg(long)]
        session: String,
        /// Discard unpublished changes (needs a TTY and confirmation)
        #[arg(long)]
        discard: bool,
        /// With --discard: delete the session's directories right away instead
        /// of keeping them in the trash for 1 h (needs a TTY; not recoverable)
        #[arg(long, requires = "discard")]
        no_trash: bool,
    },
    /// Collect garbage (old bases, removed sessions, old store/trash)
    #[command(after_long_help = crate::help::GC_AFTER)]
    Gc {
        /// Also run the store-wide gc: removed sessions past 30 days, their
        /// checkpoints and blobs, decided proposals, store/tmp, blob scrub
        #[arg(long)]
        store: bool,
        /// With --store: report what it would reclaim, change nothing
        #[arg(long, requires = "store")]
        dry_run: bool,
        /// Empty the trash now: skip the 1 h age floor (entries a session,
        /// workspace or git link still names stay). The daemon deletes in the
        /// background; see `daemon status` (purge)
        #[arg(long, conflicts_with_all = ["store", "dry_run"])]
        purge_now: bool,
    },
    /// Disk usage of the data root (cached; CoW-aware)
    #[command(after_long_help = crate::help::DU_AFTER)]
    Du {
        /// Re-size every unit in the background (returns at once)
        #[arg(long)]
        refresh: bool,
    },
    /// Daemon control
    #[command(subcommand, subcommand_required = true, after_long_help = crate::help::DAEMON_AFTER)]
    Daemon(DaemonCmd),
    /// Resolve an interrupted workspace move (needs a TTY)
    #[command(after_long_help = crate::help::RESOLVE_AFTER)]
    Resolve {
        /// Session id or ticket
        #[arg(long)]
        session: String,
        /// Repo name
        #[arg(long)]
        repo: String,
        /// Abandon the move
        #[arg(long)]
        abandon: bool,
        /// Accept the move
        #[arg(long)]
        accept: bool,
    },
    /// Resolve a diverged publish chain (needs a TTY)
    #[command(after_long_help = crate::help::CHAIN_AFTER)]
    Chain {
        /// Repo name
        #[arg(long)]
        repo: String,
        /// Accept origin and replay or drop the local chain
        #[arg(long, value_enum, value_name = "replay|drop")]
        accept_origin: Option<AcceptOrigin>,
        /// Restore the local chain onto origin (pushes)
        #[arg(long)]
        restore: bool,
    },
    /// Configuration
    #[command(subcommand, subcommand_required = true, after_long_help = crate::help::CONFIG_AFTER)]
    Config(ConfigCmd),
    /// Per-workspace dev ports; run with them
    #[command(subcommand, subcommand_required = true, after_long_help = crate::help::SESSION_AFTER)]
    Session(SessionCmd),
    /// Local step and review handoffs
    #[command(subcommand, subcommand_required = true, after_long_help = crate::help::HANDOFF_AFTER)]
    Handoff(HandoffCmd),
    /// Send signed webhook events or test a destination
    #[command(subcommand, subcommand_required = true, after_long_help = crate::help::WEBHOOK_AFTER)]
    Webhook(WebhookCmd),
    /// Run flows (run, status, resume, cancel)
    #[command(subcommand, subcommand_required = true, after_long_help = crate::help::FLOW_AFTER)]
    Flow(FlowCmd),
    /// Archived records of removed sessions
    #[command(subcommand, subcommand_required = true, after_long_help = crate::help::ARCHIVE_AFTER)]
    Archive(ArchiveCmd),
    /// A session's checkpoint history
    #[command(subcommand, subcommand_required = true, after_long_help = crate::help::HISTORY_AFTER)]
    History(HistoryCmd),
    /// Read project memory
    #[command(subcommand, subcommand_required = true, after_long_help = crate::help::MEMORY_AFTER)]
    Memory(MemoryCmd),
    /// Manage the bundled agent skill
    #[command(subcommand, subcommand_required = true, after_long_help = crate::help::SKILL_AFTER)]
    Skill(SkillCmd),
    /// Read-only health check
    #[command(after_long_help = crate::help::DOCTOR_AFTER)]
    Doctor(DoctorArgs),
    /// Keep a version
    ///
    /// Verified versions of all repos of a session, kept from gc
    #[command(subcommand, subcommand_required = true, after_long_help = crate::help::SNAPSHOT_AFTER)]
    Snapshot(SnapshotCmd),
    /// Fork a snapshot
    ///
    /// A new session that starts where a snapshot has another one
    #[command(after_long_help = crate::help::FORK_AFTER)]
    Fork(ForkArgs),
    /// Compare forks
    ///
    /// What each fork of a session changed, and how its checks come out
    #[command(after_long_help = crate::help::COMPARE_AFTER)]
    Compare(CompareArgs),
    /// Merge a fork back
    ///
    /// Bring what a fork did into the session it was made from
    #[command(after_long_help = crate::help::MERGE_AFTER)]
    Merge(MergeArgs),
}

#[derive(Debug, Subcommand)]
pub enum MemoryCmd {
    /// Locate verified read-only bundles
    #[command(after_long_help = crate::help::MEMORY_PATH_AFTER)]
    Path(MemoryArgs),
    /// Inspect retained counts and limits without paths or text
    #[command(after_long_help = crate::help::MEMORY_STATUS_AFTER)]
    Status(MemoryArgs),
    /// Search verified titles and bodies locally
    #[command(after_long_help = crate::help::MEMORY_QUERY_AFTER)]
    Query {
        #[command(flatten)]
        args: MemoryArgs,
        /// Literal terms, 1–512 UTF-8 bytes (use -- before leading dashes)
        #[arg(value_name = "TEXT")]
        text: std::ffi::OsString,
        /// Maximum hits across all selected repos (1–20)
        #[arg(
            long,
            value_name = "N",
            allow_negative_numbers = true,
            default_value = "5"
        )]
        limit: String,
    },
    /// Audit the current editions without repairing them
    #[command(after_long_help = crate::help::MEMORY_LINT_AFTER)]
    Lint(MemoryArgs),
}

#[derive(Debug, Args)]
pub struct MemoryArgs {
    /// Active session ID or unambiguous ticket (required outside a workspace)
    #[arg(long, value_name = "S")]
    pub session: Option<String>,
    /// Narrow the result to one tracked repo in this session
    #[arg(long, value_name = "R")]
    pub repo: Option<String>,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum Toggle {
    On,
    Off,
}

#[derive(Debug, Subcommand)]
pub enum SkillCmd {
    /// Show the embedded version, auto-update setting and each global location
    Status {
        /// Print the JSON envelope (default)
        #[arg(long)]
        json: bool,
    },
    /// Refresh existing copies from this binary, backing up local edits first
    Update {
        /// Rewrite current copies too. Missing locations and symlinks stay untouched
        #[arg(long)]
        force: bool,
    },
    /// Install in the shared agents directory or at selected locations
    #[command(after_long_help = crate::help::SKILL_INSTALL_AFTER)]
    Install {
        /// Location id from skill status. Repeat or separate with commas
        #[arg(long, value_delimiter = ',', value_name = "AGENT")]
        agent: Vec<String>,
    },
    /// Print an embedded Markdown file directly on stdout
    Show {
        #[arg(value_name = "FILE", default_value = "SKILL.md")]
        file: String,
    },
    /// Enable or disable automatic refresh. Explicit updates still work
    AutoUpdate {
        #[arg(value_enum)]
        setting: Toggle,
    },
}

#[derive(Debug, Args)]
pub struct DoctorArgs {
    /// Look at this session only: id or ticket
    #[arg(long, value_name = "S")]
    pub session: Option<String>,
    /// Look at this repo only
    #[arg(long, value_name = "R")]
    pub repo: Option<String>,
    /// List every check, also the passed ones, and the whole timing record
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args, Clone, Default)]
pub struct CwdArgs {
    /// Allow your own cwd/PID chain to stay in the old tree; cd back afterward
    #[arg(long)]
    pub allow_cwd: bool,
    /// Allow other shells to stay in the old tree; reports their stale cwd
    #[arg(long)]
    pub allow_cwd_holders: bool,
}

#[derive(Debug, Args, Clone, Default)]
pub struct WaitArgs {
    /// Retry budget in seconds (default 600, 0 unlimited); also sets status/sync deadlines
    #[arg(long, global = true, value_name = "SECS")]
    pub timeout: Option<f64>,
    /// Print waiting notes on stderr
    #[arg(long, global = true)]
    pub progress: bool,
    /// Wait through daemon startup or an unavailable store
    #[arg(long = "wait", global = true)]
    pub startup: bool,
}

#[derive(Debug, Args)]
pub struct SyncArgs {
    #[command(flatten)]
    pub cwd: CwdArgs,
    #[arg(long)]
    pub session: Option<String>,
    #[arg(long = "repo", value_delimiter = ',', value_name = "R", value_parser = sync_repo)]
    pub repos: Vec<strata_types::RepoName>,
    /// Read local refs and store only; never fetch or move
    #[arg(long)]
    pub check: bool,
    #[arg(long)]
    pub no_fetch: bool,
    #[arg(long, value_name = "PATH", num_args = 1.., value_parser = sync_path)]
    pub resolved: Vec<strata_types::RepoPath>,
    #[arg(long, value_name = "PATH", num_args = 1.., value_parser = sync_path)]
    pub keep: Vec<strata_types::RepoPath>,
    #[arg(long, value_name = "HEAD", requires = "generation", value_parser = sync_head)]
    pub target: Option<strata_types::CommitOid>,
    #[arg(long, requires = "target")]
    pub generation: Option<u64>,
    #[arg(long)]
    pub accept_diverged: bool,
    /// Optional Stop hook: cache only, silent on errors, five second deadline
    #[arg(long, requires = "check")]
    pub hook: bool,
}

fn sync_repo(s: &str) -> Result<strata_types::RepoName, strata_types::StrataError> {
    s.to_owned().try_into()
}
fn sync_path(s: &str) -> Result<strata_types::RepoPath, strata_types::StrataError> {
    s.to_owned().try_into()
}
fn sync_head(s: &str) -> Result<strata_types::CommitOid, strata_types::StrataError> {
    s.to_owned().try_into()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum AcceptOrigin {
    Replay,
    Drop,
}

#[derive(Debug, Subcommand)]
pub enum DepsCmd {
    /// Propose new dependencies from a session's workspace
    #[command(after_long_help = crate::help::DEPS_AFTER)]
    Propose {
        /// Session id or ticket (default: cwd's session)
        #[arg(long)]
        session: Option<String>,
        /// Repo name (default: cwd's repo)
        #[arg(long)]
        repo: Option<String>,
        /// Also move this session (only the proposer) onto the proposed
        /// set now, without confirmation; other sessions stay pinned
        #[arg(long)]
        switch: bool,
        #[command(flatten)]
        cwd: CwdArgs,
    },
    /// Approve a proposal (needs a TTY and confirmation)
    #[command(after_long_help = crate::help::DEPS_AFTER)]
    Approve {
        /// Proposal id
        id: String,
        /// Only these sessions, comma separated
        #[arg(long, value_delimiter = ',', value_name = "S,S")]
        sessions: Vec<String>,
        #[command(flatten)]
        cwd: CwdArgs,
    },
    /// List open proposals
    #[command(after_long_help = crate::help::DEPS_AFTER)]
    List {
        /// Only this repo
        #[arg(long)]
        repo: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum SessionCmd {
    /// A workspace's leased dev ports and the env that hands them out
    #[command(long_about = crate::help::SESSION_PORTS, after_long_help = crate::help::SESSION_PORTS_AFTER)]
    Ports {
        /// Session id or ticket (default: cwd's session)
        #[arg(long)]
        session: Option<String>,
        /// Repo name (default: cwd's repo, else every repo of the session)
        #[arg(long)]
        repo: Option<String>,
        /// Every live session's workspaces; read-only (unleased ones show ports null)
        #[arg(long)]
        all: bool,
        /// Also report who listens on each port
        #[arg(long)]
        check: bool,
        /// Move this workspace's lease to a free block (exactly one session and repo)
        #[arg(long)]
        reassign: bool,
    },
    /// Run a command in a workspace with its dev-port env
    #[command(long_about = crate::help::SESSION_EXEC, after_long_help = crate::help::SESSION_EXEC_AFTER)]
    Exec {
        /// Session id or ticket (default: cwd's session)
        #[arg(long)]
        session: Option<String>,
        /// Repo name (default: cwd's repo, or the session's only repo)
        #[arg(long)]
        repo: Option<String>,
        /// Point tauri dev's devUrl at the web port (adds --config to the command)
        #[arg(long)]
        tauri: bool,
        /// Skip the port availability check
        #[arg(long)]
        no_check: bool,
        /// The command and its arguments, after --
        #[arg(last = true, required = true, value_name = "CMD")]
        cmd: Vec<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum HandoffCmd {
    /// Create a private run directory and its manifest
    #[command(after_long_help = crate::help::HANDOFF_INIT_AFTER)]
    Init {
        /// Session ID or ticket (default: cwd's session, if any)
        #[arg(long, value_name = "ID")]
        session: Option<String>,
        #[arg(long, value_name = "NAME")]
        flow: Option<String>,
        /// Run ticket (default: the session's ticket)
        #[arg(long, value_name = "TEXT")]
        ticket: Option<String>,
        /// Retention in days (default: 14)
        #[arg(long, value_name = "N")]
        keep_days: Option<u32>,
        /// Print the JSON envelope (default)
        #[arg(long)]
        json: bool,
    },
    /// Resolve a run, step, review or file path
    #[command(after_long_help = crate::help::HANDOFF_PATH_AFTER)]
    Path {
        #[command(flatten)]
        target: HandoffTarget,
        /// Session ID or ticket (default: cwd's session when --run is absent)
        #[arg(long, value_name = "ID")]
        session: Option<String>,
        #[arg(long, value_enum)]
        file: Option<HandoffFileName>,
        /// Allocate a missing step or review directory, not the file
        #[arg(long)]
        create: bool,
        /// On success print just the path and a newline, instead of JSON
        #[arg(long)]
        plain: bool,
    },
    /// Read or publish a step or review verdict
    #[command(after_long_help = crate::help::HANDOFF_VERDICT_AFTER)]
    Verdict {
        #[command(flatten)]
        target: HandoffTarget,
        #[command(flatten)]
        flags: VerdictArgs,
    },
    /// Delete eligible handoff directories directly (no trash)
    #[command(after_long_help = crate::help::HANDOFF_PRUNE_AFTER)]
    Prune {
        /// Limit to one run and bypass the age and count thresholds only
        #[arg(long, value_name = "RUN_ID")]
        run: Option<String>,
        /// Override each run's retention in days for this pass
        #[arg(long, value_name = "DAYS")]
        older_than: Option<u32>,
        /// Override the closed-run count for this pass (default: 50)
        #[arg(long, value_name = "N")]
        keep: Option<usize>,
        /// Preview without deleting directories or updating manifests
        #[arg(long)]
        dry_run: bool,
        /// Print the JSON envelope (default)
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Args)]
pub struct HandoffTarget {
    /// Run ID (default: the session's only open run)
    #[arg(long, value_name = "RUN_ID")]
    pub run: Option<String>,
    /// Step name, without its numeric prefix
    #[arg(long, value_name = "NAME", conflicts_with = "review")]
    pub step: Option<String>,
    /// Review round (1-99) and scope
    #[arg(long, value_name = "ROUND:SCOPE")]
    pub review: Option<String>,
    /// Print the JSON envelope (default)
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum HandoffFileName {
    Manifest,
    Input,
    Output,
    Verdict,
    Log,
    Request,
    Findings,
}

#[derive(Debug, Args)]
pub struct VerdictArgs {
    #[arg(long)]
    pub status: Option<String>,
    #[arg(long, value_name = "TEXT")]
    pub summary: Option<String>,
    /// Review only (default: 0)
    #[arg(long, value_name = "N", allow_negative_numbers = true)]
    pub blocking: Option<String>,
    /// Review only (default: 0)
    #[arg(long, value_name = "N", allow_negative_numbers = true)]
    pub non_blocking: Option<String>,
    /// Step only (repeatable)
    #[arg(long = "artifact", value_name = "NAME=PATH")]
    pub artifacts: Vec<String>,
    /// Strict review only. Copy review.evidence from the reviewing command
    #[arg(long, value_name = "TOKEN")]
    pub evidence: Option<String>,
    /// Publish a complete verdict draft instead of using status flags
    #[arg(long, value_name = "PATH")]
    pub from_file: Option<std::path::PathBuf>,
}

#[derive(Debug, Subcommand)]
pub enum WebhookCmd {
    /// Send one signed webhook.test and report redacted diagnostics
    #[command(after_long_help = crate::help::WEBHOOK_TEST_AFTER)]
    Test {
        /// Enabled hook name from config.toml
        name: String,
    },
    /// Queue an event for subscribed hooks
    #[command(after_long_help = crate::help::WEBHOOK_EMIT_AFTER)]
    Emit(Box<WebhookEmitArgs>),
}

#[derive(Debug, Args)]
pub struct WebhookEmitArgs {
    /// Event name (see list below)
    #[arg(long)]
    pub event: String,
    /// Only these hooks (repeatable; still subject to subscriptions)
    #[arg(long = "hook", value_name = "NAME")]
    pub hooks: Vec<String>,
    /// Idempotency key per hook (8-64 letters, digits, dots, underscores or hyphens; default: random)
    #[arg(long, value_name = "ID")]
    pub event_id: Option<String>,
    /// Include this handoff's manifest path and fill omitted --flow, --session and --ticket
    #[arg(long = "run")]
    pub run_id: Option<String>,
    #[arg(long, value_name = "NAME")]
    pub flow: Option<String>,
    /// Session ID, not a ticket or cwd selector
    #[arg(long, value_name = "ID")]
    pub session: Option<String>,
    #[arg(long, value_name = "TEXT")]
    pub ticket: Option<String>,
    /// Step directory name, e.g. 06-deps-gate
    #[arg(long, value_name = "NAME")]
    pub step: Option<String>,
    #[arg(long, value_name = "TEXT")]
    pub status: Option<String>,
    #[arg(long, value_name = "TEXT")]
    pub reason: Option<String>,
    /// Gate requiring human action
    #[arg(long, value_name = "NAME")]
    pub gate: Option<String>,
    /// Command for the human (not executed)
    #[arg(long, value_name = "COMMAND")]
    pub action: Option<String>,
    /// Follow-up command (not executed)
    #[arg(long, value_name = "COMMAND")]
    pub resume: Option<String>,
    /// Project verdict.json (at most 2048 bytes). Its run_id must agree with --run
    #[arg(long, value_name = "PATH")]
    pub verdict_file: Option<String>,
    #[arg(long, value_name = "TEXT", conflicts_with = "summary_file")]
    pub summary: Option<String>,
    /// UTF-8 summary (at most 64 KiB; the daemon clips it to fit)
    #[arg(long, value_name = "PATH")]
    pub summary_file: Option<String>,
    /// Wait up to about 11 seconds for first attempts, not retries
    #[arg(long)]
    pub sync: bool,
    /// Return the clipped body without queueing or sending (overrides --sync)
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, Subcommand)]
pub enum FlowCmd {
    /// Load, validate and run a flow (progress on stderr)
    #[command(after_long_help = crate::help::FLOW_RUN_AFTER)]
    Run(Box<FlowRunArgs>),
    /// Show runs from their run.json files (no daemon required)
    #[command(after_long_help = crate::help::FLOW_STATUS_AFTER)]
    Status {
        /// One run (default: the session's runs)
        #[arg(value_name = "RUN_ID")]
        run: Option<String>,
        /// Session ID or ticket (default: cwd's session, if any)
        #[arg(long, value_name = "ID", conflicts_with = "all")]
        session: Option<String>,
        /// Every run under <root>/handoff
        #[arg(long)]
        all: bool,
    },
    /// Resume a waiting, parked or stale run
    #[command(after_long_help = crate::help::FLOW_RESUME_AFTER)]
    Resume {
        #[arg(value_name = "RUN_ID")]
        run: String,
        /// Run the step the run stopped at again
        #[arg(long, value_name = "STEP", conflicts_with_all = ["skip", "abort"])]
        rerun: Option<String>,
        /// Mark the step the run stopped at as skipped
        #[arg(long, value_name = "STEP", conflicts_with = "abort")]
        skip: Option<String>,
        /// End the run as failed (reason aborted)
        #[arg(long)]
        abort: bool,
    },
    /// Cancel a queued, running, waiting or parked flow run
    #[command(after_long_help = crate::help::FLOW_CANCEL_AFTER)]
    Cancel {
        #[arg(value_name = "RUN_ID")]
        run: String,
    },
    /// Internal detached runner entrypoint spawned by `flow run --detach`
    #[command(name = "_run", hide = true)]
    DetachedRun {
        #[arg(long, value_name = "RUN_ID")]
        run: String,
    },
}

#[derive(Debug, Args)]
pub struct FlowRunArgs {
    /// Flow name: <config dir>/flows/NAME.json and <repo>/.git-strata/flows/NAME.json
    #[arg(value_name = "NAME")]
    pub name: String,
    /// Session ID or ticket (default: cwd's session, if any)
    #[arg(long, value_name = "ID")]
    pub session: Option<String>,
    /// The flow's main repo (selects the checkout layer)
    #[arg(long, value_name = "NAME")]
    pub repo: Option<String>,
    /// Publish branch for branches.<glob> overrides
    #[arg(long, value_name = "NAME")]
    pub branch: Option<String>,
    /// Set a user variable (repeatable; not a built-in)
    #[arg(long = "var", value_name = "K=V")]
    pub vars: Vec<String>,
    /// Skip a step (repeatable; with --resume: the stopped step)
    #[arg(long = "skip", value_name = "STEP")]
    pub skip: Vec<String>,
    /// Same as flow resume RUN_ID; NAME must match the run's flow
    #[arg(long, value_name = "RUN_ID", conflicts_with_all = ["session", "repo", "branch", "vars", "dry_run"])]
    pub resume: Option<String>,
    /// Print layers, merged flow and command previews; create and run nothing
    #[arg(long)]
    pub dry_run: bool,
    /// Run in a detached background process (<run_dir>/runner.log) and return once it has begun
    #[arg(long, conflicts_with_all = ["dry_run", "resume"])]
    pub detach: bool,
    /// Wait in the daemon's FIFO queue for the flow's lock (needs a flow with `lock`)
    #[arg(long, conflicts_with_all = ["dry_run", "resume"])]
    pub queue: bool,
    /// Seconds to wait after the lock is released (implies --queue); with --wait-pid, after that process exits
    #[arg(long, value_name = "SECS", conflicts_with_all = ["dry_run", "resume"])]
    pub settle_secs: Option<u32>,
    /// Before step 1 (after winning the lock queue), wait until this process exits
    #[arg(long, value_name = "PID", conflicts_with_all = ["dry_run", "resume"])]
    pub wait_pid: Option<u32>,
}

#[derive(Debug, Subcommand)]
pub enum DaemonCmd {
    /// HUMAN ONLY: launchctl bootstrap the per-user agent (login HOME only)
    #[command(after_long_help = crate::help::DAEMON_AFTER)]
    Start,
    /// HUMAN ONLY: launchctl bootout the per-user agent (login HOME only)
    #[command(after_long_help = crate::help::DAEMON_AFTER)]
    Stop,
    /// Whether the daemon runs, its locks and alerts
    #[command(after_long_help = crate::help::DAEMON_AFTER)]
    Status,
}

#[derive(Debug, Subcommand)]
pub enum ConfigCmd {
    /// Apply safe config changes without restarting the daemon (no TTY needed)
    #[command(after_long_help = crate::help::CONFIG_RELOAD_AFTER)]
    Reload,
    /// Accept a relaxed safety setting of a repo (needs a TTY and confirmation)
    #[command(after_long_help = crate::help::CONFIG_AFTER)]
    Relax {
        /// Repo name
        repo: String,
    },
}

/// The top-level command names, sorted.
pub fn top_commands() -> Vec<String> {
    use clap::CommandFactory;
    let mut v: Vec<String> = Cli::command()
        .get_subcommands()
        .map(|c| c.get_name().to_string())
        .collect();
    v.sort();
    v
}

/// The commands of a group, sorted.
pub fn group_commands(group: &str) -> Option<Vec<String>> {
    use clap::CommandFactory;
    let cmd = Cli::command();
    let g = cmd.get_subcommands().find(|c| c.get_name() == group)?;
    if !g.has_subcommands() {
        return None;
    }
    let mut v: Vec<String> = g
        .get_subcommands()
        .map(|c| c.get_name().to_string())
        .collect();
    v.sort();
    Some(v)
}

#[derive(Debug, Subcommand)]
pub enum ArchiveCmd {
    /// Show the archive files, their sizes and session counts
    Stats {
        /// Print the JSON envelope (default)
        #[arg(long)]
        json: bool,
    },
    /// List archived sessions, the latest removal first
    List {
        /// Maximum number of archived sessions to return
        #[arg(long, value_name = "N")]
        limit: Option<usize>,
        /// Number of archived sessions to skip
        #[arg(long, default_value_t = 0, value_name = "N")]
        offset: usize,
        /// Only sessions that had a workspace of this repo
        #[arg(long, value_name = "R")]
        repo: Option<String>,
        /// Print the JSON envelope (default)
        #[arg(long)]
        json: bool,
    },
    /// Show one archived session with its checkpoints and publishes
    Show {
        /// Archived session ID (s-xxxxxxxx)
        #[arg(value_name = "SESSION_ID")]
        session: String,
        /// Print the JSON envelope (default)
        #[arg(long)]
        json: bool,
    },
    /// Archive removed sessions now instead of at the next interval
    Run {
        /// Archive sessions removed at least SECS ago (default: store.archive.retention_secs)
        #[arg(long, value_name = "SECS")]
        retention_secs: Option<u64>,
        /// Archive at most N sessions (default: store.archive.max_sessions_per_batch); 0 only compacts
        #[arg(long, value_name = "N")]
        max_sessions: Option<usize>,
        /// Do not compact the store afterwards
        #[arg(long)]
        no_compact: bool,
        /// Print the JSON envelope (default)
        #[arg(long)]
        json: bool,
    },
}

fn reason_names() -> clap::builder::PossibleValuesParser {
    strata_store::ReasonKind::ALL.map(|r| r.as_str()).into()
}

#[derive(Debug, Subcommand)]
pub enum HistoryCmd {
    /// A session's checkpoints, newest first, a page at a time
    #[command(after_long_help = crate::help::HISTORY_LIST_AFTER)]
    List {
        /// Session id (also of a closed or archived session), or a live session's ticket (default: cwd's session)
        #[arg(long)]
        session: Option<String>,
        /// Only checkpoints of this repo
        #[arg(long, value_name = "R")]
        repo: Option<String>,
        /// Only checkpoints made for one of these (repeatable or comma separated)
        #[arg(long = "reason", value_delimiter = ',', value_name = "REASON", value_parser = reason_names())]
        reasons: Vec<String>,
        /// Only checkpoints with a change at P or under it (P from the repo's root)
        #[arg(long, value_name = "P")]
        path: Option<String>,
        /// Checkpoints in a page
        #[arg(long, value_name = "N")]
        limit: Option<u64>,
        /// data.next_cursor of the page before, with the same session and filters
        #[arg(long)]
        cursor: Option<String>,
    },
    /// One checkpoint: its reason, its base and the paths it changed
    #[command(after_long_help = crate::help::HISTORY_SHOW_AFTER)]
    Show {
        /// Checkpoint id
        checkpoint: String,
        /// Session id (also of a closed or archived session), or a live session's ticket (default: cwd's session)
        #[arg(long)]
        session: Option<String>,
        /// Changed paths in a page
        #[arg(long, value_name = "N")]
        limit: Option<u64>,
        /// data.next_cursor of the page before
        #[arg(long)]
        cursor: Option<String>,
    },
    /// What changed from one checkpoint to another, or since a checkpoint's base
    #[command(after_long_help = crate::help::HISTORY_DIFF_AFTER)]
    Diff {
        /// Checkpoint to compare from (with --base: the only one)
        from: String,
        /// Checkpoint to compare to, of the same repo
        #[arg(required_unless_present = "base", conflicts_with = "base")]
        to: Option<String>,
        /// Compare one checkpoint with the base it was taken on
        #[arg(long)]
        base: bool,
        /// Session id (also of a closed or archived session), or a live session's ticket (default: cwd's session)
        #[arg(long)]
        session: Option<String>,
        /// Only changes at P or under it (from the repo's root; repeatable)
        #[arg(long = "path", value_name = "P")]
        paths: Vec<String>,
        /// Changed files in a page
        #[arg(long, value_name = "N")]
        max_files: Option<u64>,
        /// Compare no lines of a file larger than this
        #[arg(long, value_name = "BYTES")]
        max_file_bytes: Option<u64>,
        /// Diff text in the whole reply (0: only what changed, no text)
        #[arg(long, value_name = "BYTES")]
        max_text_bytes: Option<u64>,
        /// data.next_cursor of the page before, with the same checkpoints and paths
        #[arg(long)]
        cursor: Option<String>,
    },
    /// Copy files of a checkpoint into a new directory
    #[command(after_long_help = crate::help::HISTORY_EXPORT_AFTER)]
    Export {
        /// Checkpoint id
        checkpoint: String,
        /// The directory to create; its parent must exist
        #[arg(long, value_name = "DIR")]
        to: String,
        /// A file, or a directory with everything under it (from the repo's root; repeatable)
        #[arg(long = "path", value_name = "P", required = true)]
        paths: Vec<String>,
        /// Session id (also of a closed or archived session), or a live session's ticket (default: cwd's session)
        #[arg(long)]
        session: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum PublishCmd {
    /// Show a plan and how far it got
    #[command(after_long_help = crate::help::PUBLISH_STATUS_AFTER)]
    Status {
        /// Plan id (plan-xxxxxxxx)
        #[arg(value_name = "PLAN_ID")]
        plan: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum SnapshotCmd {
    /// Record one verified version of every repo of a session
    Create {
        /// Session id or ticket (default: the session of the current directory)
        #[arg(long)]
        session: Option<String>,
        /// Refuse if a workspace holds anything the snapshot would leave out,
        /// such as local changes in an untracked sibling
        #[arg(long)]
        strict: bool,
        /// Days until the daemon may give it up, 1 to 90 (default 7)
        #[arg(long, value_name = "N", value_parser = clap::value_parser!(u64).range(1..=90))]
        keep_days: Option<u64>,
        /// What it is for (1–2000 UTF-8 bytes; tabs and newlines allowed)
        #[arg(long, value_name = "TEXT")]
        note: Option<String>,
    },
    /// Show one snapshot: its repos, what it leaves out and what keeps it
    Show {
        /// Snapshot id (snap-xxxxxxxx)
        #[arg(value_name = "SNAPSHOT_ID")]
        id: String,
    },
    /// List snapshots, newest first
    List {
        /// Session id (also of a removed session) or ticket (default: all)
        #[arg(long)]
        session: Option<String>,
        /// Also the released ones whose record is still there
        #[arg(long)]
        all: bool,
    },
    /// Give a snapshot up; gc may then take what only it kept
    Drop {
        /// Snapshot id (snap-xxxxxxxx)
        #[arg(value_name = "SNAPSHOT_ID")]
        id: String,
    },
}

#[derive(Debug, Args)]
pub struct CompareArgs {
    /// Session the forks were made from: its id, or its ticket while it is live
    #[arg(long, value_name = "PARENT")]
    pub parent: String,
    /// Compare the changes only, and run no checks
    #[arg(long)]
    pub no_checks: bool,
}

#[derive(Debug, Args)]
pub struct MergeArgs {
    /// Session id or ticket of the fork
    #[arg(long, value_name = "WINNER")]
    pub from: String,
    /// Session id or ticket of the session it was made from
    #[arg(long, value_name = "PARENT")]
    pub into: String,
    /// Say what would change and what conflicts; write nothing
    #[arg(long)]
    pub dry_run: bool,
    #[command(flatten)]
    pub cwd: CwdArgs,
}

#[derive(Debug, Args)]
pub struct ForkArgs {
    /// What it starts from; `git-strata snapshot create` prints the id
    #[arg(long, value_name = "SNAPSHOT_ID")]
    pub snapshot: String,
    /// Ticket name of the new session
    #[arg(long, value_name = "NAME")]
    pub ticket: String,
    /// Skip cloning configured rebuildable seed_caches into the new workspaces
    #[arg(long)]
    pub no_seed_caches: bool,
}

#[cfg(test)]
mod removal_hint_tests {
    use super::*;

    const TICK: char = '`';

    /// Backticked rm/status commands, and the unquoted "see git-strata status ..."
    /// hints, must parse with clap.
    #[test]
    fn removal_hint_commands_parse() {
        let sources = [
            (
                "strata-session/src/remove.rs",
                include_str!("../../strata-session/src/remove.rs"),
            ),
            (
                "strata-session/src/rm_note.rs",
                include_str!("../../strata-session/src/rm_note.rs"),
            ),
            (
                "strata-session/src/move_workspace.rs",
                include_str!("../../strata-session/src/move_workspace.rs"),
            ),
            (
                "strata-session/src/scene.rs",
                include_str!("../../strata-session/src/scene.rs"),
            ),
            (
                "strata-session/src/snapshot/capture.rs",
                include_str!("../../strata-session/src/snapshot/capture.rs"),
            ),
            (
                "strata-session/src/snapshot/mod.rs",
                include_str!("../../strata-session/src/snapshot/mod.rs"),
            ),
            ("git-strata/src/confirm.rs", include_str!("confirm.rs")),
            ("git-strata/src/help.rs", include_str!("help.rs")),
        ];
        let id = "s-abcdefgh";
        let mut discards = 0;
        let mut statuses = 0;
        for (file, source) in sources {
            // The tests of remove.rs spell out expected messages of their own.
            let source = if file == "strata-session/src/remove.rs" {
                source
                    .split("#[cfg(test)]\nmod landed_tests")
                    .next()
                    .unwrap()
            } else {
                source
            };
            for (n, line) in source.lines().enumerate() {
                if line.trim_start().starts_with("//") {
                    continue;
                }
                for (start, _) in line.match_indices("git-strata ") {
                    let rest = &line[start..];
                    let command = if line[..start].ends_with(TICK) {
                        rest.split(TICK).next().unwrap()
                    } else if rest.starts_with("git-strata status ")
                        && line[..start].ends_with("see ")
                    {
                        rest.split('"').next().unwrap()
                    } else {
                        continue;
                    };
                    let discard =
                        command.starts_with("git-strata rm ") && command.contains("--discard");
                    let status = command.starts_with("git-strata status ")
                        && (command.contains("{")
                            || command.contains("<")
                            || command.contains("--session"));
                    if !discard && !status {
                        continue;
                    }
                    // Generic mentions in docs of help are not full commands.
                    if command == "git-strata rm --discard"
                        || command == "git-strata rm --discard --no-trash"
                    {
                        continue;
                    }
                    let filled = command
                        .replace("{id}", id)
                        .replace("{session}", id)
                        .replace("<sid>", id);
                    let filled = filled
                        .split_whitespace()
                        .map(|w| if w == "S" { id } else { w })
                        .collect::<Vec<_>>();
                    let cli = Cli::try_parse_from(&filled)
                        .unwrap_or_else(|e| panic!("{file}:{}: {command}: {e}", n + 1));
                    if discard {
                        discards += 1;
                        match cli.cmd {
                            Cmd::Rm {
                                session,
                                discard: true,
                                no_trash: false,
                            } => assert_eq!(session, id, "{file}:{}: {command}", n + 1),
                            other => panic!("{file}:{}: {command}: {other:?}", n + 1),
                        }
                    } else if !file.ends_with("help.rs") {
                        statuses += 1;
                        match cli.cmd {
                            Cmd::Status { sel, .. } => {
                                assert_eq!(sel.session.as_deref(), Some(id), "{command}")
                            }
                            other => panic!("{file}:{}: {command}: {other:?}", n + 1),
                        }
                    }
                }
            }
        }
        assert!(discards >= 4, "only {discards} discard hints");
        assert!(statuses >= 8, "only {statuses} status hints");
    }
}
