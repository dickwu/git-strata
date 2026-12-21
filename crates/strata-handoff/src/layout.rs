//! Paths below `Config.paths.root`. No filesystem access or ID allocation.

use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

use serde_json::json;
use strata_types::{Code, RunId, StrataError};

use crate::Result;

/// For the caller's non-recursive `DirBuilder` (including the run directory).
pub const DIR_MODE: u32 = 0o700;
pub const RUN_LOG_MAX_BYTES: usize = 16 * 1024 * 1024;
pub const OUTPUT: &str = "output.md";
pub const FINDINGS: &str = "findings.md";
pub const VERDICT: &str = "verdict.json";

pub fn handoff_dir(root: &Path) -> PathBuf {
    root.join("handoff")
}

fn valid_name(name: &str, max: usize) -> bool {
    (1..=max).contains(&name.len())
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

pub fn valid_step_name(name: &str) -> bool {
    valid_name(name, 48)
}

pub fn valid_scope(scope: &str) -> bool {
    valid_name(scope, 32)
}

pub fn step_dir_name(index: u8, name: &str) -> Result<String> {
    if !(1..=99).contains(&index) || !valid_step_name(name) {
        return Err(
            StrataError::new(Code::InvalidInput, "invalid handoff step index or name")
                .with_detail(json!({"reason": "handoff_step"})),
        );
    }
    Ok(format!("{index:02}-{name}"))
}

pub fn review_dir_name(round: u8, scope: &str) -> Result<String> {
    if !(1..=99).contains(&round) || !valid_scope(scope) {
        return Err(
            StrataError::new(Code::InvalidInput, "invalid handoff review round or scope")
                .with_detail(json!({"reason": "handoff_review"})),
        );
    }
    Ok(format!("r{round}-{scope}"))
}

#[derive(Clone, Debug)]
pub struct Layout {
    run_dir: PathBuf,
    run_id: RunId,
}

impl Layout {
    pub fn new(root: &Path, run_id: RunId) -> Self {
        Self {
            run_dir: handoff_dir(root).join(run_id.as_str()),
            run_id,
        }
    }

    pub fn run_id(&self) -> &RunId {
        &self.run_id
    }

    pub fn run_dir(&self) -> &Path {
        &self.run_dir
    }

    pub fn manifest(&self) -> PathBuf {
        self.run_dir.join("manifest.json")
    }

    pub fn lock(&self) -> PathBuf {
        self.run_dir.join(".lock")
    }

    pub fn steps(&self) -> PathBuf {
        self.run_dir.join("steps")
    }

    pub fn reviews(&self) -> PathBuf {
        self.run_dir.join("reviews")
    }

    pub fn flow(&self) -> PathBuf {
        self.run_dir.join("flow")
    }

    pub fn run_json(&self) -> PathBuf {
        self.flow().join("run.json")
    }

    pub fn run_lock(&self) -> PathBuf {
        self.flow().join("run.lock")
    }

    pub fn runner_log(&self) -> PathBuf {
        self.run_dir.join("runner.log")
    }

    pub fn cancel_marker(&self) -> PathBuf {
        self.flow().join("cancel")
    }

    pub fn step(&self, index: u8, name: &str) -> Result<StepPaths> {
        Ok(StepPaths(self.steps().join(step_dir_name(index, name)?)))
    }

    pub fn review(&self, round: u8, scope: &str) -> Result<ReviewPaths> {
        Ok(ReviewPaths(
            self.reviews().join(review_dir_name(round, scope)?),
        ))
    }
}

#[derive(Clone, Debug)]
pub struct StepPaths(PathBuf);

impl StepPaths {
    pub fn dir(&self) -> &Path {
        &self.0
    }
    pub fn input(&self) -> PathBuf {
        self.0.join("input.json")
    }
    pub fn output(&self) -> PathBuf {
        self.0.join(OUTPUT)
    }
    pub fn verdict(&self) -> PathBuf {
        self.0.join(VERDICT)
    }
    pub fn log(&self) -> PathBuf {
        self.0.join("run.log")
    }
    pub fn archived_output(&self, attempt: NonZeroU32) -> PathBuf {
        self.0.join(format!("output.a{attempt}.md"))
    }
    pub fn archived_verdict(&self, attempt: NonZeroU32) -> PathBuf {
        self.0.join(format!("verdict.a{attempt}.json"))
    }
}

#[derive(Clone, Debug)]
pub struct ReviewPaths(PathBuf);

impl ReviewPaths {
    pub fn dir(&self) -> &Path {
        &self.0
    }
    pub fn request(&self) -> PathBuf {
        self.0.join("request.json")
    }
    pub fn findings(&self) -> PathBuf {
        self.0.join(FINDINGS)
    }
    pub fn verdict(&self) -> PathBuf {
        self.0.join(VERDICT)
    }
}
