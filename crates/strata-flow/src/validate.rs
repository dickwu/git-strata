//! Load-time checks F1–F17 (§4.5) over the assembled flow, after `--var` and
//! `--skip`. The caller supplies the configured repo and hook names and
//! whether the run has a session; nothing here reads files or runs commands.
//!
//! Messages name steps, fields and identifiers. They never quote variable or
//! environment values, command text, or a name that failed its syntax check.
//! The one exception is an F5 pattern, which §4.5 requires in the report.

use std::{
    collections::{BTreeMap, BTreeSet},
    ops::RangeInclusive,
    sync::LazyLock,
};

use regex::Regex;
use serde_json::json;
use strata_handoff::layout::{valid_scope, valid_step_name};
use strata_types::{Code, Config, RepoName, StrataError, WebhookName};

use crate::{
    AfterHuman, AssembledFlow, ErrorPolicy, Flow, Gate, GateScope, Result, ReviewCommand,
    SCHEMA_VERSION, Step, StepCutoff, VariableRef, WebhookOverride, When, is_builtin, render_shell,
    scan_template,
};

/// Facts from outside the flow document.
#[derive(Clone, Debug, Default)]
pub struct ValidationContext {
    /// The keys of `Config.repos`.
    pub repos: BTreeSet<RepoName>,
    /// The keys of `Config.webhooks`, enabled or not.
    pub webhooks: BTreeSet<WebhookName>,
    /// Whether the run has a session.
    pub session: bool,
}

impl ValidationContext {
    pub fn new(config: &Config, session: bool) -> Self {
        Self {
            repos: config.repos.keys().cloned().collect(),
            webhooks: config.webhooks.keys().cloned().collect(),
            session,
        }
    }
}

/// Run F1–F17 and return the first violation as `InvalidInput`. The detail is
/// `{reason, rule, step, field, message}`. `reason` is `flow_invalid`, except
/// `skipped_capture` (F11) and `flow_needs_session` (F12). `step` is null
/// for a flow-level field, and `field` is relative to the step otherwise.
pub fn validate(assembled: &AssembledFlow, context: &ValidationContext) -> Result<()> {
    let mut validator = Validator {
        flow: &assembled.flow,
        context,
        skip: &assembled.skip,
        preset: &assembled.preset_vars,
        captures: BTreeMap::new(),
        uses: BTreeMap::new(),
    };
    validator.structure()?;
    strict_flow(&assembled.flow, &assembled.skip)?;
    validator.names()?;
    validator.flow_fields()?;
    for (index, step) in assembled.flow.steps.iter().enumerate() {
        validator.step(index, step)?;
    }
    validator.skipped_captures()
}

const FLOW_FAILED: &str = "flow_invalid";
const MAX_STEPS: usize = 99;
const MAX_TIMEOUT_SECS: u64 = 86400;
const MAX_RETRIES: u8 = 5;
const MAX_RETRY_DELAY_SECS: u64 = 3600;
const MAX_LOCK_WAIT_SECS: u64 = 86400;
const MAX_LOCK_HOLD_SECS: u64 = 86400;
const MAX_WAIT_UNTIL_SECS: u64 = 86400;
const MAX_ROUNDS: RangeInclusive<u8> = 1..=5;
const PATTERN_CHARS: usize = 200;
const RESERVED_ENV_PREFIXES: &[&str] = &["STRATA_FLOW_", "STRATA_HANDOFF_"];
/// Also set by the runner for every child (§4.4), but outside both prefixes.
const RESERVED_ENV_NAMES: &[&str] = &["STRATA_STEP_DIR", "STRATA_SESSION", "STRATA_REPO"];

/// §3.3: the top-level keys of a step verdict and a review verdict.
const VERDICT_FIELDS: &[&str] = &[
    "schema_version",
    "run_id",
    "kind",
    "step",
    "round",
    "scope",
    "status",
    "blocking",
    "non_blocking",
    "summary",
    "output",
    "artifacts",
    "findings",
    "next",
    "created",
    "version",
];
/// §4.4: the `review` variable inside `review_loop`.
const REVIEW_FIELDS: &[&str] = &[
    "round",
    "scope",
    "dir",
    "request",
    "findings",
    "verdict_path",
    "status",
    "blocking",
    "evidence",
    "version",
    "diff",
    "base",
];

fn valid_var(name: &str) -> bool {
    static VAR: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[a-zA-Z_][a-zA-Z0-9_]*$").unwrap());
    VAR.is_match(name)
}

fn valid_lock(name: &str) -> bool {
    static LOCK: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9._-]{0,63}$").unwrap());
    LOCK.is_match(name)
}

// `\d` would admit any Unicode digit.
fn valid_cutoff(time: &str) -> bool {
    static CUTOFF: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(?:[01][0-9]|2[0-3]):[0-5][0-9]$").unwrap());
    CUTOFF.is_match(time)
}

/// Where a field sits: flow level, or a step by index and name.
#[derive(Clone, Copy)]
struct At<'a> {
    step: Option<(usize, &'a str)>,
}

impl At<'_> {
    const FLOW: Self = At { step: None };

    fn fail(self, rule: &str, field: &str, text: impl AsRef<str>) -> StrataError {
        self.fail_with(FLOW_FAILED, rule, field, text)
    }

    fn fail_with(
        self,
        reason: &str,
        rule: &str,
        field: &str,
        text: impl AsRef<str>,
    ) -> StrataError {
        let text = text.as_ref();
        let step = self.step.map(|(_, name)| name);
        let message = match step {
            Some(name) => format!("step `{name}`, {field}: {text}"),
            None => format!("{field}: {text}"),
        };
        StrataError::new(Code::InvalidInput, message.clone()).with_detail(json!({
            "reason": reason, "rule": rule, "step": step,
            "field": field, "message": message
        }))
    }
}

/// The variables that exist at a template field, beyond built-ins and `vars`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Flow-level `env` is rendered for every step, so no capture exists yet.
    Flow,
    /// Before this step's own captures: command, `cwd`, `env`, `when`,
    /// `on_error` and `verify`.
    Before,
    /// `capture_after[j].run`: after `capture` and `capture_after[..j]`.
    After(usize),
    /// Inside `review_loop.review` or `.fix`, where `review` exists.
    Review,
}

#[derive(Clone, Copy)]
struct Capture {
    step: usize,
    /// None for `capture`, else the `capture_after` index.
    after: Option<usize>,
}

struct Validator<'a> {
    flow: &'a Flow,
    context: &'a ValidationContext,
    skip: &'a BTreeSet<String>,
    preset: &'a BTreeSet<String>,
    captures: BTreeMap<&'a str, Capture>,
    /// For F11: each capture name and the first later step that refers to it.
    uses: BTreeMap<&'a str, usize>,
}

impl<'a> Validator<'a> {
    fn step_name(&self, index: usize) -> &'a str {
        &self.flow.steps[index].name
    }

    /// F1. Unknown keys, types, `schema_version` and the requested name are
    /// already enforced by `assemble`.
    fn structure(&self) -> Result<()> {
        let flow = self.flow;
        let at = At::FLOW;
        if flow.schema_version != SCHEMA_VERSION {
            return Err(at.fail("F1", "schema_version", "expected 1"));
        }
        if !valid_step_name(&flow.name) {
            return Err(at.fail("F1", "name", "must match [a-z0-9][a-z0-9_-]{0,47}"));
        }
        if !(1..=MAX_STEPS).contains(&flow.steps.len()) {
            return Err(at.fail("F1", "steps", "a flow has 1-99 steps"));
        }
        let mut seen = BTreeSet::new();
        for (index, step) in flow.steps.iter().enumerate() {
            if !valid_step_name(&step.name) {
                return Err(at.fail(
                    "F1",
                    &format!("steps[{index}].name"),
                    "must match [a-z0-9][a-z0-9_-]{0,47}",
                ));
            }
            let at = At {
                step: Some((index, &step.name)),
            };
            if !seen.insert(step.name.as_str()) {
                return Err(at.fail("F1", "name", "step names must be unique in a flow"));
            }
            literal_command(at, "command", step.command.as_deref())?;
            if let Some(review) = &step.review_loop {
                if !valid_scope(&review.scope) {
                    return Err(at.fail(
                        "F1",
                        "review_loop.scope",
                        "must match [a-z0-9][a-z0-9_-]{0,31}",
                    ));
                }
                for (field, inner) in inner_commands(step) {
                    literal_command(at, &format!("{field}.command"), inner.command.as_deref())?;
                }
            }
        }
        Ok(())
    }

    /// F2. Built-ins, `vars`, `capture` and `capture_after[].name` are one
    /// namespace. A `--var` preset may name a capture; see §4.5 and F11.
    fn names(&mut self) -> Result<()> {
        let flow = self.flow;
        for name in flow.vars.keys() {
            if !valid_var(name) {
                return Err(At::FLOW.fail(
                    "F2",
                    "vars",
                    "variable names must match [a-zA-Z_][a-zA-Z0-9_]*",
                ));
            }
            if is_builtin(name) {
                return Err(At::FLOW.fail(
                    "F2",
                    &format!("vars.{name}"),
                    format!("`{name}` is a built-in variable"),
                ));
            }
        }
        for (index, step) in flow.steps.iter().enumerate() {
            let at = At {
                step: Some((index, &step.name)),
            };
            let named = step.capture.iter().map(|name| (None, name)).chain(
                step.capture_after
                    .iter()
                    .enumerate()
                    .map(|(i, c)| (Some(i), &c.name)),
            );
            for (after, name) in named {
                let field = capture_field(after);
                if !valid_var(name) {
                    return Err(at.fail(
                        "F2",
                        &field,
                        "variable names must match [a-zA-Z_][a-zA-Z0-9_]*",
                    ));
                }
                if is_builtin(name) {
                    return Err(at.fail("F2", &field, format!("`{name}` is a built-in variable")));
                }
                if flow.vars.contains_key(name) && !self.preset.contains(name) {
                    return Err(at.fail("F2", &field, format!("`{name}` is also defined in vars")));
                }
                let capture = Capture { step: index, after };
                if let Some(previous) = self.captures.insert(name.as_str(), capture) {
                    let owner = self.step_name(previous.step);
                    return Err(at.fail(
                        "F2",
                        &field,
                        format!("`{name}` is already captured by step `{owner}`"),
                    ));
                }
            }
        }
        Ok(())
    }

    /// Flow-level keys, plus the F11 check that every `--skip` name exists.
    fn flow_fields(&mut self) -> Result<()> {
        let flow = self.flow;
        let at = At::FLOW;
        for name in self.skip {
            if !flow.steps.iter().any(|step| &step.name == name) {
                let text = if valid_step_name(name) {
                    format!("no step named `{name}` to skip")
                } else {
                    "a --skip name is not a step name".to_owned()
                };
                return Err(at.fail("F11", "skip", text));
            }
        }
        let defaults = &flow.defaults;
        in_range(
            at,
            "defaults.timeout_secs",
            defaults.timeout_secs,
            1..=MAX_TIMEOUT_SECS,
        )?;
        in_range(
            at,
            "defaults.max_retries",
            defaults.max_retries.into(),
            0..=MAX_RETRIES.into(),
        )?;
        in_range(
            at,
            "defaults.retry_delay_secs",
            defaults.retry_delay_secs,
            0..=MAX_RETRY_DELAY_SECS,
        )?;
        retry_policy(
            at,
            "defaults.max_retries",
            defaults.max_retries,
            defaults.error_policy,
        )?;
        in_range(
            at,
            "lock_hold_secs",
            flow.lock_hold_secs,
            0..=MAX_LOCK_HOLD_SECS,
        )?;
        if let Some(cutoff) = &flow.cutoff {
            cutoff_time(at, cutoff)?;
        }
        if let Some(lock) = &flow.lock {
            lock_name(at, lock)?;
        }
        if let Some(wait_until) = &flow.wait_until {
            if flow.strict_publish.is_some()
                && let Some(label) = shell_refusal(&wait_until.command, true)
            {
                return Err(at.fail(
                    "F15",
                    "wait_until.command",
                    format!("cannot run git-strata {label} during a strict pre-wait"),
                ));
            }
            if wait_until.command.trim().is_empty() {
                return Err(at.fail("F8", "wait_until.command", "must not be empty"));
            }
            in_range(
                at,
                "wait_until.interval_secs",
                wait_until.interval_secs,
                1..=MAX_WAIT_UNTIL_SECS,
            )?;
            in_range(
                at,
                "wait_until.settle_secs",
                wait_until.settle_secs,
                0..=MAX_WAIT_UNTIL_SECS,
            )?;
            if let Some(timeout) = wait_until.timeout_secs {
                in_range(
                    at,
                    "wait_until.timeout_secs",
                    timeout,
                    1..=MAX_WAIT_UNTIL_SECS,
                )?;
            }
            self.template(
                at,
                Phase::Flow,
                "wait_until.command",
                &wait_until.command,
                true,
            )?;
        }
        if let Some(repo) = &flow.repo {
            self.known_repo(at, "repo", repo)?;
        }
        if let Some(strict) = &flow.strict_publish {
            for repo in strict.paths.keys() {
                self.step_repo(at, "strict_publish.paths", repo)?;
            }
            if let Some(message) = &strict.message {
                self.template(at, Phase::Flow, "strict_publish.message", message, false)?;
            }
            for (repo, message) in &strict.message_for {
                let field = format!("strict_publish.message_for.{repo}");
                self.template(at, Phase::Flow, &field, message, false)?;
            }
        }
        self.env(at, Phase::Flow, "env", &flow.env)?;
        self.webhooks()
    }

    /// F16. A flow can only narrow configured hooks to the closed list.
    fn webhooks(&self) -> Result<()> {
        let at = At::FLOW;
        for (hook, narrowing) in &self.flow.webhooks {
            if !self.context.webhooks.contains(hook) {
                return Err(at.fail(
                    "F16",
                    &format!("webhooks.{hook}"),
                    format!("no configured webhook named `{hook}`"),
                ));
            }
            let WebhookOverride::Events { events } = narrowing else {
                continue;
            };
            let mut seen = BTreeSet::new();
            for (index, event) in events.iter().enumerate() {
                let field = format!("webhooks.{hook}.events[{index}]");
                if !strata_types::is_subscribable_webhook_event(event) {
                    return Err(at.fail("F16", &field, "not a subscribable webhook event"));
                }
                if !seen.insert(event) {
                    return Err(at.fail("F16", &field, "duplicate webhook event"));
                }
            }
        }
        Ok(())
    }

    fn step(&mut self, index: usize, step: &'a Step) -> Result<()> {
        let at = At {
            step: Some((index, &step.name)),
        };
        command_form(at, step)?;
        self.policy(at, step)?;
        if let Some(StepCutoff::At(cutoff)) = &step.cutoff {
            cutoff_time(at, cutoff)?;
        }
        if let Some(lock) = &step.lock {
            lock_name(at, lock)?;
            if self.flow.lock.as_ref() == Some(lock) {
                return Err(at.fail(
                    "F10",
                    "lock",
                    "matches the flow lock, which is not reentrant",
                ));
            }
        }
        if let Some(repo) = &step.repo {
            self.step_repo(at, "repo", repo)?;
        }
        for (field, inner) in inner_commands(step) {
            if let Some(repo) = &inner.repo {
                self.step_repo(at, &format!("{field}.repo"), repo)?;
            }
        }
        self.session_needs(at, step)?;
        self.env(at, Phase::Before, "env", &step.env)?;
        self.templates(at, step)?;
        if let Some(when) = &step.when {
            self.condition(at, when)?;
        }
        self.guards(at, step)
    }

    /// F8 and F14 for one step and its inner review commands.
    fn policy(&self, at: At, step: &Step) -> Result<()> {
        let defaults = &self.flow.defaults;
        if let Some(timeout) = step.timeout_secs {
            in_range(at, "timeout_secs", timeout, 1..=MAX_TIMEOUT_SECS)?;
        }
        if let Some(retries) = step.max_retries {
            in_range(at, "max_retries", retries.into(), 0..=MAX_RETRIES.into())?;
        }
        if let Some(delay) = step.retry_delay_secs {
            in_range(at, "retry_delay_secs", delay, 0..=MAX_RETRY_DELAY_SECS)?;
        }
        in_range(
            at,
            "lock_wait_secs",
            step.lock_wait_secs,
            0..=MAX_LOCK_WAIT_SECS,
        )?;
        // The effective policy, so an inherited value counts as well.
        retry_policy(
            at,
            "max_retries",
            step.max_retries.unwrap_or(defaults.max_retries),
            step.error_policy.unwrap_or(defaults.error_policy),
        )?;
        if let Some(review) = &step.review_loop {
            if !MAX_ROUNDS.contains(&review.max_rounds) {
                return Err(at.fail("F8", "review_loop.max_rounds", "must be 1-5"));
            }
            for (field, inner) in inner_commands(step) {
                if let Some(timeout) = inner.timeout_secs {
                    in_range(
                        at,
                        &format!("{field}.timeout_secs"),
                        timeout,
                        1..=MAX_TIMEOUT_SECS,
                    )?;
                }
            }
        }
        if step.after_human == AfterHuman::Verify && step.verify.is_none() {
            return Err(at.fail("F14", "verify", "after_human verify requires verify"));
        }
        if step.capture.is_some() && (step.gate.is_some() || step.review_loop.is_some()) {
            return Err(at.fail(
                "F14",
                "capture",
                "gate and review_loop steps cannot capture",
            ));
        }
        Ok(())
    }

    /// F12: membership, then the session that any repo step needs.
    fn step_repo(&self, at: At, field: &str, repo: &RepoName) -> Result<()> {
        self.known_repo(at, field, repo)?;
        if !self.context.session {
            return Err(at.fail_with(
                "flow_needs_session",
                "F12",
                field,
                format!("runs in repo `{repo}` and needs a session; pass --session"),
            ));
        }
        Ok(())
    }

    /// F12 for the step forms that need a session: a review loop (its
    /// `request.json` names the session) and a deps gate scoped to the
    /// session. A gate's `repos` must be configured.
    fn session_needs(&self, at: At, step: &Step) -> Result<()> {
        if step.repos.as_ref().is_some_and(Vec::is_empty) {
            return Err(at.fail("F12", "repos", "names at least one repo"));
        }
        let mut seen = BTreeSet::new();
        for repo in step.repos.iter().flatten() {
            self.known_repo(at, "repos", repo)?;
            if !seen.insert(repo) {
                return Err(at.fail("F12", "repos", format!("`{repo}` is listed twice")));
            }
        }
        if step.gate == Some(Gate::Deps)
            && step.repos.is_none()
            && self.flow.named_repos().is_empty()
        {
            return Err(at.fail(
                "F12",
                "repos",
                "the deps gate has no repo to check; set repos, or a flow or step repo",
            ));
        }
        let field = if step.review_loop.is_some() {
            "review_loop"
        } else if step.gate.is_some() && step.scope.unwrap_or_default() == GateScope::Session {
            "gate"
        } else {
            return Ok(());
        };
        if !self.context.session {
            return Err(at.fail_with(
                "flow_needs_session",
                "F12",
                field,
                "needs a session; pass --session",
            ));
        }
        Ok(())
    }

    fn known_repo(&self, at: At, field: &str, repo: &RepoName) -> Result<()> {
        if !self.context.repos.contains(repo) {
            return Err(at.fail("F12", field, format!("no configured repo named `{repo}`")));
        }
        Ok(())
    }

    /// F13 for the keys, then F3, F5 and F6 for each value.
    fn env(
        &mut self,
        at: At<'a>,
        phase: Phase,
        field: &str,
        env: &'a BTreeMap<String, String>,
    ) -> Result<()> {
        for key in env.keys() {
            if !valid_var(key) {
                return Err(at.fail(
                    "F13",
                    field,
                    "environment names must match [A-Za-z_][A-Za-z0-9_]*",
                ));
            }
            if RESERVED_ENV_PREFIXES
                .iter()
                .any(|prefix| key.starts_with(prefix))
                || RESERVED_ENV_NAMES.contains(&key.as_str())
            {
                return Err(at.fail(
                    "F13",
                    &format!("{field}.{key}"),
                    "the runner reserves this environment name",
                ));
            }
        }
        for (key, value) in env {
            self.template(at, phase, &format!("{field}.{key}"), value, false)?;
        }
        Ok(())
    }

    /// Every template field of a step except `env`, in schema order.
    fn templates(&mut self, at: At<'a>, step: &'a Step) -> Result<()> {
        if let Some(run) = &step.run {
            self.template(at, Phase::Before, "run", run, true)?;
        }
        for (i, arg) in step.args.iter().flatten().enumerate() {
            self.template(at, Phase::Before, &format!("args[{i}]"), arg, false)?;
        }
        for (field, inner) in inner_commands(step) {
            self.env(at, Phase::Review, &format!("{field}.env"), &inner.env)?;
            if let Some(run) = &inner.run {
                self.template(at, Phase::Review, &format!("{field}.run"), run, true)?;
            }
            for (i, arg) in inner.args.iter().flatten().enumerate() {
                self.template(at, Phase::Review, &format!("{field}.args[{i}]"), arg, false)?;
            }
            if let Some(cwd) = &inner.cwd {
                self.template(at, Phase::Review, &format!("{field}.cwd"), cwd, false)?;
            }
        }
        if let Some(cwd) = &step.cwd {
            self.template(at, Phase::Before, "cwd", cwd, false)?;
        }
        for (j, after) in step.capture_after.iter().enumerate() {
            self.template(
                at,
                Phase::After(j),
                &format!("capture_after[{j}].run"),
                &after.run,
                true,
            )?;
        }
        if let Some(on_error) = &step.on_error {
            self.template(at, Phase::Before, "on_error", on_error, true)?;
        }
        if let Some(verify) = &step.verify {
            self.template(at, Phase::Before, "verify", verify, true)?;
        }
        Ok(())
    }

    /// F3, F5 and F6 for one field. A shell template must also render: an
    /// active backslash before `{{` is refused whatever the values are.
    fn template(
        &mut self,
        at: At<'a>,
        phase: Phase,
        field: &str,
        source: &'a str,
        shell: bool,
    ) -> Result<()> {
        let expressions = scan_template(source).map_err(|e| at.fail("F3", field, &e.message))?;
        let mut placeholders = BTreeMap::new();
        for expression in &expressions {
            let reference = expression.reference;
            self.reference(at, phase, "F3", field, reference)?;
            let key = match reference {
                VariableRef::Name(root) | VariableRef::Regex { root, .. } => root.to_owned(),
                VariableRef::Path { root, path } => format!("{root}.{path}"),
            };
            if let VariableRef::Regex { pattern, .. } = reference
                && Regex::new(pattern).is_err()
            {
                return Err(at.fail("F5", field, format!("invalid regex /{}/", clip(pattern))));
            }
            placeholders.insert(key, "x".to_owned());
        }
        if shell && let Err(error) = render_shell(source, &placeholders) {
            return Err(at.fail("F3", field, &error.message));
        }
        Ok(())
    }

    /// F7, with F3's position rule (reported as F7) and F6 for its references.
    fn condition(&mut self, at: At<'a>, source: &'a str) -> Result<()> {
        let when = When::parse(source).map_err(|e| at.fail("F7", "when", &e.message))?;
        for &reference in when.references() {
            self.reference(at, Phase::Before, "F7", "when", reference)?;
        }
        Ok(())
    }

    /// The position rule for the reference's root, then F6 for its first segment.
    fn reference(
        &mut self,
        at: At,
        phase: Phase,
        rule: &str,
        field: &str,
        reference: VariableRef<'a>,
    ) -> Result<()> {
        let root = reference.root();
        if root == "review" {
            if phase != Phase::Review {
                return Err(at.fail(
                    rule,
                    field,
                    "`review` exists only in review_loop.review and review_loop.fix",
                ));
            }
        } else if !is_builtin(root) && !self.flow.vars.contains_key(root) {
            let Some(&capture) = self.captures.get(root) else {
                return Err(at.fail(rule, field, format!("undefined variable `{root}`")));
            };
            let owner = self.step_name(capture.step);
            let current = at.step.map(|(index, _)| index);
            let defined = match (current, phase) {
                (None, _) => false,
                (Some(index), _) if capture.step < index => true,
                (Some(index), Phase::After(j)) if capture.step == index => {
                    capture.after.is_none_or(|after| after < j)
                }
                _ => false,
            };
            if !defined {
                let text = match current {
                    None => format!(
                        "flow env applies to every step, but `{root}` is captured by step `{owner}`"
                    ),
                    Some(index) if index == capture.step => {
                        format!("`{root}` is captured by this step (`{owner}`) only afterwards")
                    }
                    Some(_) => format!("`{root}` is captured by a later step, `{owner}`"),
                };
                return Err(at.fail(rule, field, text));
            }
            if let Some(index) = current
                && capture.step < index
            {
                self.uses.entry(root).or_insert(index);
            }
        }
        if let VariableRef::Path { root, path } = reference {
            let fields = match root {
                "verdict" => VERDICT_FIELDS,
                "review" => REVIEW_FIELDS,
                _ => return Ok(()),
            };
            let first = path.split('.').next().unwrap_or_default();
            if !fields.contains(&first)
                || (root == "review"
                    && self.flow.strict_publish.is_none()
                    && matches!(first, "evidence" | "version" | "diff" | "base"))
            {
                return Err(at.fail("F6", field, format!("`{root}` has no field `{first}`")));
            }
        }
        Ok(())
    }

    /// F15 over every command a step can run.
    fn guards(&self, at: At, step: &Step) -> Result<()> {
        let strict = self.flow.strict_publish.is_some();
        let refuse = |field: &str, label: &str| {
            at.fail(
                "F15",
                field,
                format!("`git-strata {label}` is not allowed in a flow"),
            )
        };
        if let Some(label) = argv_refusal(step.command.as_deref(), step.args.as_deref(), strict) {
            return Err(refuse("args", label));
        }
        for (field, inner) in inner_commands(step) {
            if let Some(label) =
                argv_refusal(inner.command.as_deref(), inner.args.as_deref(), strict)
            {
                return Err(refuse(&format!("{field}.args"), label));
            }
            if let Some(label) = inner.run.as_deref().and_then(|s| shell_refusal(s, strict)) {
                return Err(refuse(&format!("{field}.run"), label));
            }
        }
        let shells =
            [("run".to_owned(), step.run.as_deref())]
                .into_iter()
                .chain(step.capture_after.iter().enumerate().map(|(j, after)| {
                    (format!("capture_after[{j}].run"), Some(after.run.as_str()))
                }))
                .chain([
                    ("on_error".to_owned(), step.on_error.as_deref()),
                    ("verify".to_owned(), step.verify.as_deref()),
                ]);
        for (field, source) in shells {
            if let Some(label) = source.and_then(|s| shell_refusal(s, strict)) {
                return Err(refuse(&field, label));
            }
        }
        Ok(())
    }

    /// F11: a skipped step's captures that a later step refers to must be
    /// preset. Steps whose `capture` is preset are skipped as `var_preset`.
    fn skipped_captures(&self) -> Result<()> {
        for (name, capture) in &self.captures {
            let step = &self.flow.steps[capture.step];
            let skipped = self.skip.contains(&step.name)
                || step
                    .capture
                    .as_ref()
                    .is_some_and(|c| self.preset.contains(c));
            if !skipped || self.preset.contains(*name) {
                continue;
            }
            if let Some(&user) = self.uses.get(name) {
                let at = At {
                    step: Some((capture.step, &step.name)),
                };
                let user = self.step_name(user);
                return Err(at.fail_with(
                    "skipped_capture",
                    "F11",
                    &capture_field(capture.after),
                    format!(
                        "the step is skipped, but step `{user}` uses `{name}`; preset it with --var {name}=…"
                    ),
                ));
            }
        }
        Ok(())
    }
}

fn capture_field(after: Option<usize>) -> String {
    match after {
        None => "capture".to_owned(),
        Some(i) => format!("capture_after[{i}].name"),
    }
}

fn inner_commands(step: &Step) -> impl Iterator<Item = (&'static str, &ReviewCommand)> {
    step.review_loop.iter().flat_map(|review| {
        [
            ("review_loop.review", &review.review),
            ("review_loop.fix", &review.fix),
        ]
    })
}

fn in_range(at: At, field: &str, value: u64, range: RangeInclusive<u64>) -> Result<()> {
    if !range.contains(&value) {
        let (low, high) = range.into_inner();
        return Err(at.fail("F8", field, format!("must be {low}-{high}")));
    }
    Ok(())
}

fn retry_policy(at: At, field: &str, retries: u8, policy: ErrorPolicy) -> Result<()> {
    if retries > 0 && policy != ErrorPolicy::Retry {
        return Err(at.fail(
            "F8",
            field,
            "max_retries above 0 requires error_policy retry",
        ));
    }
    Ok(())
}

fn cutoff_time(at: At, cutoff: &str) -> Result<()> {
    if !valid_cutoff(cutoff) {
        return Err(at.fail("F9", "cutoff", "must be HH:MM (00:00-23:59) or false"));
    }
    Ok(())
}

fn lock_name(at: At, lock: &str) -> Result<()> {
    if lock.contains("{{") {
        return Err(at.fail("F10", "lock", "a lock name is a literal, not a template"));
    }
    if !valid_lock(lock) {
        return Err(at.fail("F10", "lock", "must match [a-z0-9][a-z0-9._-]{0,63}"));
    }
    Ok(())
}

/// `command` names a program; only `args` are templates.
fn literal_command(at: At, field: &str, command: Option<&str>) -> Result<()> {
    match command {
        Some("") => Err(at.fail("F1", field, "command is empty")),
        Some(command) if command.contains("{{") => Err(at.fail(
            "F1",
            field,
            "command is a literal, not a template; use args or run",
        )),
        _ => Ok(()),
    }
}

/// F4 for the step and its inner review commands. The field is the second
/// form present, or `run` when there is none.
fn command_form(at: At, step: &Step) -> Result<()> {
    let forms = [
        ("run", step.run.is_some()),
        ("command", step.command.is_some()),
        ("gate", step.gate.is_some()),
        ("review_loop", step.review_loop.is_some()),
    ];
    let mut present = forms
        .iter()
        .filter(|(_, present)| *present)
        .map(|(field, _)| *field);
    match (present.next(), present.next()) {
        (Some(_), None) => {}
        (first, second) => {
            let field = second.or(first).unwrap_or("run");
            return Err(at.fail(
                "F4",
                field,
                "exactly one of run, command, gate and review_loop",
            ));
        }
    }
    if step.args.is_some() && step.command.is_none() {
        return Err(at.fail("F4", "args", "args requires command"));
    }
    if step.gate != Some(Gate::Deps) {
        for (field, present) in [
            ("scope", step.scope.is_some()),
            ("repos", step.repos.is_some()),
        ] {
            if present {
                return Err(at.fail("F4", field, format!("{field} requires gate")));
            }
        }
    }
    for (field, inner) in inner_commands(step) {
        if inner.run.is_some() == inner.command.is_some() {
            return Err(at.fail("F4", field, "exactly one of run and command"));
        }
        if inner.args.is_some() && inner.command.is_none() {
            return Err(at.fail("F4", &format!("{field}.args"), "args requires command"));
        }
    }
    Ok(())
}

/// A protected step cannot disappear through a skipped capture, a condition,
/// or an after-human shortcut. Check the frozen shape again on resume.
pub(crate) fn strict_flow(flow: &Flow, skip: &BTreeSet<String>) -> Result<()> {
    let bad = |why: &str| At::FLOW.fail("F17", "strict_publish", why);
    let Some(strict) = &flow.strict_publish else {
        if flow.steps.iter().any(|s| s.gate == Some(Gate::Publish)) {
            return Err(bad("gate publish requires strict_publish"));
        }
        return Ok(());
    };
    let review = strict.review_index();
    if strict
        .message_for
        .keys()
        .any(|r| !strict.paths.contains_key(r))
    {
        return Err(At::FLOW.fail(
            "F17",
            "strict_publish.message_for",
            "give messages only for repos in strict_publish.paths",
        ));
    }
    let selected = |repo: Option<&RepoName>| {
        repo.or(flow.repo.as_ref())
            .is_some_and(|r| strict.paths.contains_key(r))
    };
    if strict.paths.is_empty()
        || strict.paths.values().any(|paths| {
            paths.is_empty()
                || paths.iter().collect::<BTreeSet<_>>().len() != paths.len()
                || paths.iter().any(|p| p.as_str().contains('\0'))
        })
    {
        return Err(bad(
            "give each repo a nonempty list of distinct relative paths",
        ));
    }
    if review == 0 || flow.steps.len() < review + 2 {
        return Err(bad(
            "expected required tests, one review loop and a publish gate",
        ));
    }
    for (i, step) in flow.steps.iter().enumerate() {
        if (i == review) != step.review_loop.is_some()
            || (i == review + 1) != (step.gate == Some(Gate::Publish))
        {
            return Err(bad(
                "place one review loop and gate publish directly after the required tests",
            ));
        }
        if i > review + 1 {
            continue;
        }
        command_form(
            At {
                step: Some((i, &step.name)),
            },
            step,
        )?;
        if skip.contains(&step.name)
            || step.when.is_some()
            || step.after_human != AfterHuman::Rerun
            || step.capture.is_some()
            || !step.capture_after.is_empty()
            || step.verify.is_some()
        {
            return Err(bad(
                "required tests, review and publish cannot be skipped, conditional, captured or assumed done",
            ));
        }
        if i < review
            && (step.name != strict.tests[i]
                || step.gate.is_some()
                || !selected(step.repo.as_ref()))
        {
            return Err(bad(
                "start with the named test commands in order, each in a selected repo",
            ));
        }
        if step.cwd.is_some()
            || inner_commands(step).any(|(_, cmd)| {
                cmd.cwd.is_some() || !selected(cmd.repo.as_ref().or(step.repo.as_ref()))
            })
        {
            return Err(bad(
                "use a selected repo for tests, review and fix, with no cwd override",
            ));
        }
        if step.gate == Some(Gate::Publish) && (step.lock.is_some() || step.idempotent) {
            return Err(bad(
                "use a flow lock for publishing and leave the publish gate non-idempotent",
            ));
        }
    }
    Ok(())
}

fn clip(text: &str) -> String {
    match text.char_indices().nth(PATTERN_CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

// F15 is a guard against mistakes, not the gate (§4.5). The gate stays the
// CLI's TTY check and the daemon's Touch ID.

/// The refused combinations in a git-strata argv after the program name.
/// Global flags may precede the subcommand; only `--timeout` takes a value.
fn refused(args: &[&str], strict: bool) -> Option<&'static str> {
    let mut positional = Vec::new();
    let mut discard = false;
    let mut words = args.iter();
    while let Some(&word) = words.next() {
        if word == "--timeout" {
            words.next();
        } else if word.starts_with('-') {
            discard |= word == "--discard" || word.starts_with("--discard=");
        } else {
            positional.push(word);
        }
    }
    match positional.as_slice() {
        ["publish", "status", ..] => None,
        ["publish", ..] if strict => Some("publish"),
        ["push", ..] if strict => Some("push"),
        ["rm", ..] if discard => Some("rm --discard"),
        ["daemon", "start", ..] => Some("daemon start"),
        ["daemon", "stop", ..] => Some("daemon stop"),
        ["gc", ..] => Some("gc"),
        ["config", "relax", ..] => Some("config relax"),
        ["resolve", ..] => Some("resolve"),
        ["chain", ..] => Some("chain"),
        _ => None,
    }
}

fn is_strata(word: &str) -> bool {
    word.rsplit('/').next() == Some("git-strata")
}

/// Argv mode. Each element is one word, so a prompt that merely mentions a
/// command is not refused. A shell's `-c` script is scanned as shell text.
fn argv_refusal(
    command: Option<&str>,
    args: Option<&[String]>,
    strict: bool,
) -> Option<&'static str> {
    let command = command?;
    let args = args.unwrap_or_default();
    let shell = matches!(
        command.rsplit('/').next(),
        Some("sh" | "bash" | "zsh" | "dash" | "ksh")
    );
    if shell
        && args
            .iter()
            .any(|arg| arg.starts_with('-') && !arg.starts_with("--") && arg.contains('c'))
    {
        let scripts = args.iter().filter(|arg| !arg.starts_with('-'));
        if let Some(label) = scripts
            .map(String::as_str)
            .find_map(|s| shell_refusal(s, strict))
        {
            return Some(label);
        }
    }
    let words: Vec<String> = std::iter::once(command)
        .chain(args.iter().map(String::as_str))
        .map(substitute_strata_bin)
        .collect();
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    invocation_refusal(&words, strict)
}

/// Scan shell text by words. Each simple command (split at `;`, `&`, `|`,
/// newlines, parentheses and backquotes) is searched as in argv mode.
/// Quotes are dropped rather than parsed, so a quoted nested command is
/// scanned too; so is a comment or an `echo`, which errs on the safe side.
fn shell_refusal(source: &str, strict: bool) -> Option<&'static str> {
    let text = substitute_strata_bin(source);
    let separators = |c: char| matches!(c, ';' | '&' | '|' | '\n' | '(' | ')' | '`');
    text.split(separators).find_map(|segment| {
        let words: Vec<String> = segment
            .split(|c: char| c.is_whitespace() || matches!(c, '<' | '>'))
            .map(|word| word.replace(['\'', '"', '\\'], ""))
            .filter(|word| !word.is_empty())
            .collect();
        let words: Vec<&str> = words.iter().map(String::as_str).collect();
        invocation_refusal(&words, strict)
    })
}

/// Find a git-strata invocation (`git-strata`, a path ending in it,
/// `{{ strata_bin }}` or `git strata`) followed by a refused combination.
fn invocation_refusal(words: &[&str], strict: bool) -> Option<&'static str> {
    words.iter().enumerate().find_map(|(i, &word)| {
        let rest = if is_strata(word) {
            Some(&words[i + 1..])
        } else if word == "git" {
            after_git(&words[i + 1..])
        } else {
            None
        };
        rest.and_then(|args| refused(args, strict))
    })
}

/// The words after `strata` in `git [-C dir] [-c k=v] [--flag] strata …`.
fn after_git<'w, 's>(words: &'w [&'s str]) -> Option<&'w [&'s str]> {
    let mut i = 0;
    while let Some(&word) = words.get(i) {
        match word {
            "strata" => return Some(&words[i + 1..]),
            "-C" | "-c" => i += 2,
            _ if word.starts_with('-') => i += 1,
            _ => return None,
        }
    }
    None
}

/// `{{ strata_bin }}` becomes `git-strata`; any other expression becomes an
/// opaque word, since its value is unknown until run time.
fn substitute_strata_bin(source: &str) -> String {
    let Ok(expressions) = scan_template(source) else {
        return source.to_owned();
    };
    let mut out = String::with_capacity(source.len());
    let mut offset = 0;
    for expression in expressions {
        out.push_str(&source[offset..expression.span.start]);
        out.push_str(match expression.reference {
            VariableRef::Name("strata_bin") => "git-strata",
            _ => "{{}}",
        });
        offset = expression.span.end;
    }
    out.push_str(&source[offset..]);
    out
}
