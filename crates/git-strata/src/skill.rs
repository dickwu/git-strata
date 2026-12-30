//! Local skill commands. Even an unconfigured client can inspect the bundle.

use std::io::{self, Write};

use serde_json::{Value, json};
use strata_daemon::skill;
use strata_types::{Code, StrataError};

use crate::Result;
use crate::args::{Cmd, DaemonCmd, SkillCmd, Toggle};
use crate::env::Paths;
use crate::envelope::{Envelope, emit_stdout};

/// SessionStart uses daemon status. PostToolUse uses checkpoint --tool-call.
/// Stop hooks and help already returned before this point.
fn can_trigger(cmd: &Cmd) -> bool {
    !matches!(
        cmd,
        Cmd::Doctor(_)
            | Cmd::Memory(_)
            | Cmd::Skill(_)
            | Cmd::Help { .. }
            | Cmd::Daemon(DaemonCmd::Status)
            | Cmd::Checkpoint {
                tool_call: Some(_),
                ..
            }
            | Cmd::Sync(crate::args::SyncArgs { hook: true, .. })
    )
}

pub(crate) fn fallback(cmd: &Cmd) {
    if can_trigger(cmd)
        && let Ok(paths) = Paths::from_env()
    {
        let defer_probe = matches!(
            cmd,
            Cmd::Publish { .. } | Cmd::Push { .. } | Cmd::Chain { .. } | Cmd::Daemon(_)
        );
        skill::auto::cli(&paths.home, env!("CARGO_PKG_VERSION"), defer_probe);
    }
}

pub(crate) fn run(cmd: SkillCmd) -> i32 {
    if let SkillCmd::Show { file } = cmd {
        let Some((_, text)) = skill::FILES.iter().find(|(name, _)| *name == file) else {
            let files: Vec<_> = skill::FILES.iter().map(|f| f.0).collect();
            let error = StrataError::new(Code::InvalidInput, "Unknown embedded skill file.")
                .with_detail(json!({"reason": "skill_file", "files": files}));
            return emit_stdout(&Envelope::err(error));
        };
        let mut out = io::stdout().lock();
        if let Err(e) = out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
            let _ = writeln!(io::stderr(), "git-strata: stdout_write_failed: {e}");
            return 1;
        }
        return 0;
    }
    emit_stdout(&Envelope::from_result(data(cmd)))
}

fn data(cmd: SkillCmd) -> Result<Value> {
    let home = Paths::from_env()?.home;
    Ok(match cmd {
        SkillCmd::Status { .. } => json!(skill::status(&home)?),
        SkillCmd::Update { force } => json!(skill::update(&home, force)?),
        SkillCmd::Install { agent } => json!(skill::install(&home, &agent)?),
        SkillCmd::AutoUpdate { setting } => {
            let enabled = matches!(setting, Toggle::On);
            skill::set_auto_update(&home, enabled)?;
            json!({"auto_update": enabled})
        }
        SkillCmd::Show { .. } => unreachable!("show runs without HOME"),
    })
}

#[cfg(test)]
mod tests {
    use super::can_trigger;
    use crate::args::Cli;
    use clap::Parser;

    #[test]
    fn doctor_skill_and_every_documented_hook_are_excluded_before_release_checks() {
        // Only parse argv. No hooks, daemon control or publish commands run.
        let schedules = |words: &str| {
            let cli =
                Cli::try_parse_from(std::iter::once("git-strata").chain(words.split_whitespace()))
                    .unwrap();
            can_trigger(&cli.cmd)
        };
        for words in [
            "help",
            "doctor --json",
            "memory path",
            "memory status --session s-abcdefgh --repo tool",
            "skill status",
            "skill show",
            "skill update",
            "skill install",
            "skill auto-update off",
            "daemon status",
            "checkpoint --tool-call",
            "checkpoint --tool-call id",
            "sync --check --hook",
        ] {
            assert!(!schedules(words), "{words}");
        }
        for words in ["ls", "status", "checkpoint -m note"] {
            assert!(schedules(words), "{words}");
        }
    }
}
