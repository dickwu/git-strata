//! git-strata, the command-line client (cli.md). By default calls print
//! one compact JSON envelope on stdout (§4); config reload also uses exit
//! codes 2/3/4 alongside the usual 0/1. Human text
//! goes to stderr only. The binary never runs `git` itself and never
//! calls strata-confirm (§1): confirmations happen in the daemon.

pub mod agent;
mod archive;
pub mod args;
pub mod cmds;
mod compare;
pub mod confirm;
pub mod ctx;
mod cwd_guard;
pub mod devports;
mod doctor;
pub mod env;
pub mod envelope;
mod flow;
mod fork;
mod handoff;
mod help;
mod history;
pub mod interrupt;
pub mod launch;
pub mod local;
mod memory;
mod merge;
mod publish_plan;
mod reload;
pub mod ro;
pub mod rpc;
pub mod show;
mod skill;
mod snapshot;
pub mod sync;
pub mod tty;
mod wait;
mod webhook;

use std::ffi::OsString;

use clap::Parser;
use clap::error::ErrorKind;
use serde_json::json;
use strata_types::{Code, StrataError};

use crate::args::{Cli, Cmd, ConfigCmd, DaemonCmd, DepsCmd, HandoffCmd, SessionCmd};
use crate::ctx::Ctx;
use crate::envelope::{Envelope, emit_stdout};

pub type Result<T> = std::result::Result<T, StrataError>;

/// Parse `std::env::args_os()`, run, print the envelope, return the exit code.
pub fn run() -> i32 {
    let argv: Vec<_> = std::env::args_os().collect();
    if strata_daemon::skill::auto::cli_worker(&argv, env!("CARGO_PKG_VERSION")) {
        return 0;
    }
    run_args(argv)
}

/// Skip global options before the command, including the value of --timeout.
fn command_words(argv: &[OsString]) -> &[OsString] {
    let mut words = argv.get(1..).unwrap_or_default();
    while let Some((flag, rest)) = words.split_first() {
        words = match flag.to_str() {
            Some("--timeout") => rest.get(1..).unwrap_or_default(),
            Some("--wait" | "--progress") => rest,
            Some(flag) if flag.starts_with("--timeout=") => rest,
            _ => break,
        };
    }
    words
}

pub fn run_args(argv: Vec<OsString>) -> i32 {
    // Arm before parsing or reading stdin/environment. Hook failures are
    // deliberately silent, including invalid flags and a blocked stdin.
    let words = command_words(&argv);
    let hook = words.first().is_some_and(|s| s == "sync") && words.iter().any(|s| s == "--hook");
    let started = std::time::Instant::now();
    let _timer = if hook {
        match sync::Deadline::start(started) {
            Some(t) => Some(t),
            None => return 0,
        }
    } else {
        None
    };
    let cli = match Cli::try_parse_from(&argv) {
        Ok(c) => c,
        Err(_) if hook => return 0,
        Err(e) => match e.kind() {
            // D19: help and version are clap text, exit 0, no envelope.
            ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => {
                let _ = e.print();
                return 0;
            }
            _ => return emit_stdout(&Envelope::err(parse_error(&argv, &e))),
        },
    };
    if let Cmd::Help { ref topic } = cli.cmd {
        return match help::render(topic) {
            Ok(text) => {
                use std::io::Write;
                let _ = std::io::stdout().lock().write_all(text.as_bytes());
                0
            }
            Err(e) => emit_stdout(&Envelope::err(e)),
        };
    }
    if let Cmd::Sync(ref args) = cli.cmd
        && args.hook
    {
        return sync::hook(args, started);
    }
    if let Cmd::Skill(cmd) = cli.cmd {
        return skill::run(cmd);
    }
    skill::fallback(&cli.cmd);
    // These output modes replace only a successful envelope.
    let table = matches!(cli.cmd, Cmd::Ls { table: true });
    let plain = matches!(cli.cmd, Cmd::Handoff(HandoffCmd::Path { plain: true, .. }));
    let (mut env, reload_code) = dispatch(cli.cmd, cli.wait);
    if table && env.ok {
        return cmds::emit_table(&env);
    }
    // D20: on success, the proposals still Pending for the session the
    // command resolved go into `data.pending_proposals` (before the
    // envelope is written); a failed read changes nothing.
    let hinted = HINT.lock().ok().and_then(|mut h| h.take());
    if plain && env.ok {
        return handoff::emit_plain(&env);
    }
    if env.ok
        && let Some(s) = hinted
        && let Ok(config) = env::Paths::from_env().and_then(|p| p.config())
    {
        let pending = ro::pending_proposals(&config, &s);
        if !pending.is_empty()
            && let Some(m) = env.data.as_object_mut()
        {
            if tty::stderr_is_tty() {
                for p in &pending {
                    eprintln!(
                        "pending proposal {} for {}",
                        p["id"],
                        p["repo"].as_str().unwrap_or("")
                    );
                }
            }
            m.insert(
                "pending_proposals".into(),
                serde_json::Value::Array(pending),
            );
        }
    }
    let code = match reload_code {
        Some(code) => reload::emit(&env, code),
        None => emit_stdout(&env),
    };
    interrupt::exit_override().unwrap_or(code)
}

static HINT: std::sync::Mutex<Option<strata_types::SessionId>> = std::sync::Mutex::new(None);

/// The session a command resolved (for D20's `data.pending_proposals`).
pub fn hint(s: strata_types::SessionId) {
    if let Ok(mut h) = HINT.lock() {
        *h = Some(s);
    }
}

/// A clap rejection as `InvalidInput` (§3.1): an unknown or missing
/// subcommand carries the sorted command list of its level.
fn parse_error(argv: &[OsString], e: &clap::Error) -> StrataError {
    let group = command_words(argv)
        .first()
        .and_then(|g| g.to_str())
        .and_then(|name| args::group_commands(name).map(|commands| (name, commands)));
    let msg = if matches!(group, Some(("memory", _))) {
        // clap can quote a rejected selector or a supplied path.
        "invalid project memory arguments".to_owned()
    } else {
        e.to_string()
            .lines()
            .next()
            .unwrap_or("invalid arguments")
            .trim_start_matches("error: ")
            .to_string()
    };
    match e.kind() {
        ErrorKind::InvalidSubcommand
        | ErrorKind::MissingSubcommand
        | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand => {
            let (level, commands) = match group {
                Some((g, c)) => (Some(g), c),
                None => (None, args::top_commands()),
            };
            let mut d = json!({ "reason": "unknown_command", "commands": commands });
            if let Some(g) = level {
                d["group"] = json!(g);
            }
            StrataError::new(Code::InvalidInput, msg).with_detail(d)
        }
        _ => StrataError::new(Code::InvalidInput, msg).with_detail(json!({ "reason": "args" })),
    }
}

fn dispatch(cmd: Cmd, wait: args::WaitArgs) -> (Envelope, Option<i32>) {
    let mut reload_code = None;
    let env = run_cmd(cmd, wait, &mut reload_code).unwrap_or_else(Envelope::err);
    (env, reload_code)
}

fn run_cmd(cmd: Cmd, wait: args::WaitArgs, reload_code: &mut Option<i32>) -> Result<Envelope> {
    use crate::confirm as c;
    // Argument checks that need no environment come first.
    match &cmd {
        Cmd::Handoff(HandoffCmd::Path {
            plain: true,
            target,
            ..
        }) if target.json => {
            return Err(cmds::invalid(
                "output_mode",
                "choose --plain or --json, not both",
            ));
        }
        Cmd::Resolve {
            abandon, accept, ..
        } if *abandon == *accept => {
            return c::resolve_choice_error(*abandon as usize + *accept as usize);
        }
        Cmd::Chain {
            accept_origin,
            restore,
            ..
        } if accept_origin.is_some() == *restore => {
            return c::resolve_choice_error(accept_origin.is_some() as usize + *restore as usize);
        }
        _ => {}
    }
    let ctx = Ctx::with_wait(wait)?;
    match cmd {
        Cmd::Help { .. } | Cmd::Skill(_) => unreachable!("local command already dispatched"),
        Cmd::Sync(args) => sync::run(&ctx, &args),
        Cmd::Handoff(cmd) => handoff::run(&ctx, cmd),
        Cmd::Webhook(cmd) => webhook::run(&ctx, cmd),
        Cmd::Flow(cmd) => flow::run(&ctx, cmd),
        Cmd::Archive(cmd) => archive::run(&ctx, cmd),
        Cmd::History(cmd) => history::run(&ctx, cmd),
        Cmd::Memory(cmd) => memory::run(&ctx, cmd),
        Cmd::Doctor(args) => doctor::run(&ctx, &args),
        Cmd::Snapshot(cmd) => snapshot::run(&ctx, cmd),
        Cmd::Fork(args) => fork::run(&ctx, &args),
        Cmd::Compare(args) => compare::run(&ctx, &args),
        Cmd::Merge(args) => merge::run(&ctx, &args),
        Cmd::Deps(DepsCmd::Approve { id, sessions, cwd }) => {
            c::deps_approve_with_cwd(&ctx, &id, &sessions, &cwd)
        }
        Cmd::Push { repo } => c::push(&ctx, &repo),
        Cmd::Publish { cmd: Some(cmd), .. } => publish_plan::run(&ctx, cmd),
        Cmd::Publish { plan: Some(id), .. } => publish_plan::execute(&ctx, &id),
        Cmd::Publish {
            prepare: true,
            validate_group,
            from,
            message,
            message_for,
            ..
        } => publish_plan::prepare(&ctx, &from, &message, &message_for, validate_group),
        Cmd::Publish {
            from,
            dry_run,
            assign,
            message,
            message_for,
            ..
        } => c::publish(
            &ctx,
            &from,
            assign.as_deref(),
            &message,
            &message_for,
            dry_run,
        ),
        Cmd::Assign { file, session } => c::assign(&ctx, &file, &session),
        Cmd::Rm {
            session,
            discard,
            no_trash,
        } => c::rm(&ctx, &session, discard, no_trash),
        Cmd::Mark {
            session,
            state,
            note,
            agent,
        } => cmds::mark(&ctx, &session, &state, note.as_deref(), agent.as_deref()),
        Cmd::Resolve {
            session,
            repo,
            abandon,
            accept,
        } => c::resolve(&ctx, &session, &repo, abandon, accept),
        Cmd::Chain {
            repo,
            accept_origin,
            restore,
        } => c::chain(&ctx, &repo, accept_origin, restore),
        Cmd::Config(ConfigCmd::Reload) => reload::request(&ctx).map(|(env, code)| {
            *reload_code = Some(code);
            env
        }),
        Cmd::Config(ConfigCmd::Relax { repo }) => c::config_relax(&ctx, &repo),
        Cmd::New {
            ticket_flag,
            ticket,
            repo,
            repos,
            agent,
            base,
            no_seed_caches,
        } => cmds::new(
            &ctx,
            ticket_flag,
            ticket,
            &repo,
            &repos,
            agent.as_deref(),
            &base,
            no_seed_caches,
            &ctx.wait,
        ),
        Cmd::Add { session, repo } => cmds::add(&ctx, session, &repo, &ctx.wait),
        Cmd::Status { sel, brief: true } => cmds::status_brief_with_wait(&ctx, &sel, &ctx.wait),
        Cmd::Status { sel, brief: false } => cmds::status_with_wait(&ctx, &sel, &ctx.wait),
        Cmd::Ls { .. } => cmds::ls(&ctx),
        Cmd::Checkpoint {
            tool_call,
            message,
            session,
            paths,
        } => cmds::checkpoint(&ctx, tool_call, message, session, &paths),
        Cmd::Restore {
            checkpoint,
            paths,
            session,
        } => cmds::restore(&ctx, &checkpoint, &paths, session),
        Cmd::Grep { pattern, sel } => cmds::grep(&ctx, &pattern, &sel),
        Cmd::Files { glob, sel } => cmds::files(&ctx, glob.as_deref(), &sel),
        Cmd::Diff {
            base,
            session,
            between,
            repo,
        } => cmds::diff(&ctx, base, session, between, repo),
        Cmd::Deps(DepsCmd::Propose {
            session,
            repo,
            switch,
            cwd,
        }) => cmds::deps_propose_with_cwd(&ctx, session, repo, switch, &cwd),
        Cmd::Deps(DepsCmd::List { repo }) => cmds::deps_list(&ctx, repo),
        Cmd::Gc {
            store,
            dry_run,
            purge_now,
        } => cmds::gc(&ctx, store, dry_run, purge_now),
        Cmd::Du { refresh } => cmds::du(&ctx, refresh),
        Cmd::Daemon(DaemonCmd::Start) => launch::start(&ctx.paths.home),
        Cmd::Daemon(DaemonCmd::Stop) => launch::stop(&ctx.paths.home),
        Cmd::Daemon(DaemonCmd::Status) => cmds::daemon_status_with_ctx(ctx),
        Cmd::Session(SessionCmd::Ports {
            session,
            repo,
            all,
            check,
            reassign,
        }) => devports::ports(
            &ctx,
            &devports::PortsArgs {
                session: session.as_deref(),
                repo: repo.as_deref(),
                all,
                check,
                reassign,
            },
        ),
        Cmd::Session(SessionCmd::Exec {
            session,
            repo,
            tauri,
            no_check,
            cmd,
        }) => devports::exec(
            &ctx,
            &devports::ExecArgs {
                session: session.as_deref(),
                repo: repo.as_deref(),
                tauri,
                no_check,
                cmd: &cmd,
            },
        ),
    }
}
