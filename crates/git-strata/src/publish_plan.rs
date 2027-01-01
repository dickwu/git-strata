//! Strict publish plans (cli.md, "Publish plans"): `publish --prepare` makes
//! one, `publish --plan ID` runs it and `publish status ID` shows it. The
//! daemon does all of it, and it refuses a run that differs from the plan.
//! This module asks for the terminal that a confirmation needs and says there
//! what is about to be approved. An id approves nothing.

use serde_json::{Value, json};
use strata_publish::message::{self, Messages};
use strata_publish::strict::DROPPED;
use strata_types::{
    CheckpointReason, Code, Config, PlanId, ReleaseGroup, RepoConfig, RepoName, RunId, StrataError,
};

use crate::args::PublishCmd;
use crate::cmds::invalid;
use crate::ctx::Ctx;
use crate::envelope::Envelope;
use crate::rpc::{CallError, Kind, Request};
use crate::tty::{Pins, require_tty_for, stderr_is_tty};
use crate::{Result, confirm, ro, show};

pub(crate) const FEATURE: &str = "publish.strict_plan";
const GROUP_FEATURE: &str = "publish.validate_group";

/// `execution.steps`, in the order a run takes them.
const STEPS: [&str; 5] = ["commit", "ref", "push", "rebase", "auto_close"];

pub(crate) fn run(ctx: &Ctx, cmd: PublishCmd) -> Result<Envelope> {
    let PublishCmd::Status { plan } = cmd;
    let plan = read(ctx, &plan_id(&plan)?)?;
    if stderr_is_tty() {
        say(&ctx.config()?, &plan);
    }
    Ok(Envelope::ok(plan))
}

/// `publish --prepare`. The daemon is asked for the feature before the first
/// checkpoint: an old one must not be left with half a request.
pub(crate) fn prepare(
    ctx: &Ctx,
    from: &[String],
    message: &[String],
    message_for: &[String],
    validate_group: bool,
) -> Result<Envelope> {
    let messages = confirm::parse_messages(message, message_for)?;
    let config = ctx.config()?;
    let batch = if from.is_empty() {
        confirm::interactive_batch(&config)?
    } else {
        confirm::build_batch(&config, &confirm::parse_from(from)?)?
    };
    let plan = capture(ctx, &batch, messages, validate_group, None)?;
    if stderr_is_tty() {
        say(&config, &plan);
        if let Some(id) = plan["plan_id"].as_str() {
            eprintln!("to publish it: git-strata publish --plan {id}");
        }
    }
    // That nothing is left to plan is no success while a commit of it is not at
    // origin: the answer is the one of `publish`.
    let missing = || rows(&plan, "landed").find_map(confirm::unpushed);
    match plan["plan_id"].is_null().then(missing).flatten() {
        Some(e) => Ok(Envelope::err_with(e, plan)),
        None => Ok(Envelope::ok(plan)),
    }
}

pub(crate) fn capture(
    ctx: &Ctx,
    batch: &confirm::Batch,
    mut messages: Messages,
    validate_group: bool,
    flow: Option<(&RunId, &Config)>,
) -> Result<Value> {
    let status = ctx.probe(None)?;
    strata_client::require_feature(&status, FEATURE)?;
    if validate_group {
        strata_client::require_feature(&status, GROUP_FEATURE)?;
    }
    let group = confirm::checkpoint_batch(ctx, batch)?;
    if let Some((_, config)) = flow {
        fill_flow_subjects(config, &group, &mut messages)?;
    }
    let mut ask = json!({
        "group": group,
        "message": messages.message,
        "message_for": messages.message_for,
    });
    if !validate_group && flow.is_none() {
        return ctx.call("publish_prepare", ask, Kind::Write);
    }
    // A restart between the checkpoint and prepare can change the daemon.
    let mut call = ctx.begin_gated("publish_prepare", Kind::Write, None)?;
    strata_client::require_feature(&call.status, FEATURE)?;
    if validate_group {
        strata_client::require_feature(&call.status, GROUP_FEATURE)?;
        ask["validate_group"] = json!(true);
    }
    if let Some((run, _)) = flow
        && strata_client::has_feature(&call.status, "memory.strict.v1")
    {
        add_hint(&mut ask, run);
    }
    let plan = match call.send(&ask) {
        Err(CallError::UnknownMemoryRun(_)) if ask.get("memory_run").is_some() => {
            // Change only the optional field. A new send on this same call
            // keeps the budget and gives the changed params a fresh ID.
            ask.as_object_mut().unwrap().remove("memory_run");
            call.send(&ask)?
        }
        other => other?,
    };
    if validate_group && !plan["group_validation"]["repos"].is_array() {
        return Err(invalid(
            "rpc_failed",
            "the daemon omitted the group validation report",
        ));
    }
    Ok(plan)
}

/// A strict flow takes one subject per repo, even if an earlier publish
/// consumed the normal message window. A later checkpoint cannot rename
/// this round. The chosen subject travels as a plain per-repo override.
fn fill_flow_subjects(
    config: &Config,
    group: &ReleaseGroup,
    messages: &mut Messages,
) -> Result<()> {
    if messages.message.is_some()
        || group
            .batches
            .iter()
            .all(|b| messages.message_for.contains_key(&b.repo))
    {
        return Ok(());
    }
    let store = ro::open_store(config)?;
    for batch in &group.batches {
        if messages.message_for.contains_key(&batch.repo) {
            continue;
        }
        let checkpoints = store.checkpoints(&batch.session, Some(&batch.repo))?;
        let subject = checkpoints
            .iter()
            .rev()
            .filter(|cp| cp.id <= batch.checkpoint && !cp.reason.is_own())
            .find_map(|cp| {
                let CheckpointReason::Manual { message } = &cp.reason else {
                    return None;
                };
                let subject = message.lines().next()?.trim();
                message::validate(subject).ok().map(|_| subject)
            });
        if let Some(subject) = subject {
            messages
                .message_for
                .insert(batch.repo.clone(), subject.into());
        }
    }
    Ok(())
}

/// Reserve the largest decimal transport ID and both negotiated envelope
/// fields. A hint must never push an otherwise valid frame over the limit.
fn add_hint(ask: &mut Value, run: &RunId) {
    ask["memory_run"] = json!(run);
    let request = Request {
        method: "publish_prepare",
        params: ask,
        client: Some(env!("CARGO_PKG_VERSION")),
        request_id: Some("00000000000000000000000000000000"),
    };
    if request.body(&u64::MAX.to_string()).len() > strata_daemon::MAX_FRAME {
        ask.as_object_mut().unwrap().remove("memory_run");
    }
}

/// `publish --plan ID`. A repo that still gets a push which a human confirms
/// needs the terminal, exactly as for `publish --from`.
pub(crate) fn execute(ctx: &Ctx, id: &str) -> Result<Envelope> {
    deliver(ctx, &plan_id(id)?, true)
}

/// A flow pauses for a guarded push, even when launched interactively.
/// A terminal resume goes through the same TTY and daemon checks as --plan.
pub(crate) fn deliver(ctx: &Ctx, id: &PlanId, interactive: bool) -> Result<Envelope> {
    let plan = read(ctx, id)?;
    let config = ctx.config()?;
    let pins = ctx.pins();
    let front: Vec<&Value> = rows(&plan, "repos")
        .filter(|r| r["execution"]["state"] == "not_started" && asks(&config, &pins, r))
        .collect();
    if !front.is_empty() {
        if !interactive {
            return Err(StrataError::new(
                Code::NotTty,
                "resume the flow in a terminal to confirm this plan",
            )
            .with_detail(json!({"reason":"not_tty","plan":id})));
        }
        need_terminal(&plan, id)?;
        say_group(&plan);
    }
    for row in front {
        say_repo(&config, row);
        if let Some((repo, rc)) = configured(&config, row) {
            show::push_plan(repo, rc, "publish --plan will ask to confirm");
        }
    }
    let reply = ctx.call("publish_execute", json!({ "plan": id }), Kind::Write);
    let state = match &reply {
        Ok(data) => data["state"].clone(),
        Err(e) => e
            .detail
            .as_ref()
            .map_or(Value::Null, |d| d["plan_state"].clone()),
    };
    let mut envelope = confirm::publish_reply(&config, reply)?;
    envelope.data["plan_id"] = json!(id);
    envelope.data["state"] = state;
    Ok(envelope)
}

/// Whether the push of `row`'s repo asks a human. The daemon says so; and the
/// pin or config.toml may, before the daemon has read it, as for
/// `publish --from`.
fn asks(config: &Config, pins: &Pins, row: &Value) -> bool {
    let guarded = |(repo, _): (&RepoName, &RepoConfig)| {
        pins.pushes(Some(config), repo) && pins.needs_confirm(Some(config), repo)
    };
    row["confirm"] == true || configured(config, row).is_none_or(guarded)
}

/// `NotTty` without a terminal. A plan that cannot run any more says so
/// instead: nobody should be sent to a terminal for that.
fn need_terminal(plan: &Value, id: &PlanId) -> Result<()> {
    require_tty_for(&format!("publish --plan {id}")).map_err(|not_tty| {
        rows(&plan["validity"], "problems")
            .next()
            .and_then(|p| serde_json::from_value::<StrataError>(p.clone()).ok())
            .unwrap_or(not_tty)
    })
}

pub(crate) fn read(ctx: &Ctx, id: &PlanId) -> Result<Value> {
    let mut call = ctx.begin_gated("publish_status", Kind::Read, None)?;
    strata_client::require_feature(&call.status, FEATURE)?;
    Ok(call.send(&json!({ "plan": id }))?)
}

fn plan_id(text: &str) -> Result<PlanId> {
    PlanId::try_from(text.to_owned()).map_err(|_| {
        let message = format!("{text:?} is not a plan id (plan-xxxxxxxx)");
        invalid("plan_id", message)
    })
}

// ---- for a human --------------------------------------------------------------

fn rows<'v>(data: &'v Value, key: &str) -> impl Iterator<Item = &'v Value> {
    data[key].as_array().into_iter().flatten()
}

fn text(row: &Value, key: &str) -> String {
    escaped(row[key].as_str().unwrap_or("?"))
}

/// `raw` with every character spelled out that could rewrite, hide or reorder
/// what a human reads before approving it: a file name can hold them.
fn escaped(raw: &str) -> String {
    let mut out = String::new();
    for c in raw.chars() {
        if c.is_control() || unseen(c) {
            out.extend(c.escape_unicode());
        } else {
            out.push(c);
        }
    }
    out
}

/// Whether `c` draws nothing of its own: Unicode's default-ignorable code
/// points (zero-width characters, bidi controls, variation selectors, tags),
/// the line separators and the annotation marks.
fn unseen(c: char) -> bool {
    matches!(
        c,
        '\u{AD}'
            | '\u{34F}'
            | '\u{61C}'
            | '\u{115F}'..='\u{1160}'
            | '\u{17B4}'..='\u{17B5}'
            | '\u{180B}'..='\u{180F}'
            | '\u{200B}'..='\u{200F}'
            | '\u{2028}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{3164}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FEFF}'
            | '\u{FFA0}'
            | '\u{FFF0}'..='\u{FFFB}'
            | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}'
            | '\u{E0000}'..='\u{E0FFF}'
    )
}

fn configured<'c>(config: &'c Config, row: &Value) -> Option<(&'c RepoName, &'c RepoConfig)> {
    let name = row["repo"].as_str()?;
    config.repos.iter().find(|(repo, _)| repo.as_str() == name)
}

fn say(config: &Config, plan: &Value) {
    eprintln!("{}", headline(plan));
    say_group(plan);
    for row in rows(plan, "repos") {
        say_repo(config, row);
    }
    for l in rows(plan, "landed") {
        eprintln!("{}", landed_line(l));
    }
    for p in rows(&plan["validity"], "problems") {
        eprintln!("cannot run: {}: {}", text(p, "repo"), text(p, "message"));
    }
}

fn say_group(plan: &Value) {
    let Some(group) = plan.get("group_validation") else {
        return;
    };
    for row in rows(group, "repos") {
        eprintln!(
            "  {} ({}): {}, {} checks, {} group checks",
            text(row, "repo"),
            text(row, "source"),
            text(row, "status"),
            row["checks_ran"],
            row["group_checks_ran"]
        );
    }
    if group["rollout_order"] == "unverified" {
        eprintln!(
            "  Group checks cover only the final combination. Sequential rollout compatibility is unverified."
        );
    }
}

fn headline(plan: &Value) -> String {
    if plan["plan_id"].is_string() {
        let [id, state, until] = ["plan_id", "state", "expires"].map(|key| text(plan, key));
        return format!("plan {id}: {state}, can be run until {until}");
    }
    let missing = rows(plan, "landed").any(|l| confirm::unpushed(l).is_some());
    let all = if missing {
        "has a commit"
    } else {
        "has landed"
    };
    format!("nothing to publish: all of it {all}")
}

fn landed_line(l: &Value) -> String {
    let [repo, path, commit] = ["repo", "path", "commit"].map(|key| text(l, key));
    if l["stopped"] == DROPPED {
        return format!(
            "{repo}: {path} was in {commit}, which was taken off the chain before origin had it: publish it with a new plan"
        );
    }
    match confirm::unpushed(l) {
        Some(_) => {
            format!("{repo}: {path} is in {commit}, which is not at origin: git-strata push {repo}")
        }
        None => format!("{repo}: {path} landed before, in {commit}"),
    }
}

/// What a run commits in one repo, and how to read all of it.
fn say_repo(config: &Config, row: &Value) {
    let target = &row["target"];
    let (base, tree) = (text(target, "base"), text(row, "tree"));
    eprintln!(
        "{} ({}): {} changed paths for {}, on {base}",
        text(row, "repo"),
        text(&row["execution"], "state"),
        row["diff_total"],
        text(target, "branch"),
    );
    let execution = &row["execution"];
    if execution["state"] != "not_started" {
        let steps = STEPS.map(|step| format!("{step} {}", text(&execution["steps"], step)));
        eprintln!("  steps: {}", steps.join(", "));
    }
    let message = row["message"]["text"].as_str().unwrap_or_default();
    if let Some(subject) = message.lines().next() {
        eprintln!("  commit: {}", escaped(subject));
    }
    for change in rows(row, "diff") {
        let kind = match (change["old"].is_null(), change["new"].is_null()) {
            (true, _) => 'A',
            (_, true) => 'D',
            _ => 'M',
        };
        eprintln!("  {kind} {}", text(change, "path"));
    }
    let total = row["diff_total"].as_u64().unwrap_or(0);
    let left = total.saturating_sub(rows(row, "diff").count() as u64);
    if left > 0 {
        eprintln!("  … and {left} more");
    }
    if let Some((_, rc)) = configured(config, row) {
        let main = rc.path.display();
        eprintln!("  whole change: git -C {main} diff {base} {tree}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hint_fits_at_the_frame_limit_and_is_omitted_one_byte_over() {
        let run = RunId::try_from("r-abcdefghij".to_owned()).unwrap();
        let params = |padding| json!({"group":{"id":0,"batches":[]},"message":"x".repeat(padding)});
        let size = |ask: &Value| {
            let mut request = Request::new("publish_prepare", ask);
            request.client = Some(env!("CARGO_PKG_VERSION"));
            request.request_id = Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
            request.body(&u64::MAX.to_string()).len()
        };
        let mut base = params(0);
        base["memory_run"] = json!(run);
        let space = strata_daemon::MAX_FRAME - size(&base);
        let mut exact = params(space);
        add_hint(&mut exact, &run);
        assert_eq!(exact["memory_run"], json!(run));
        assert_eq!(size(&exact), strata_daemon::MAX_FRAME);
        let mut over = params(space + 1);
        add_hint(&mut over, &run);
        assert_eq!(over, params(space + 1));
    }

    #[test]
    fn what_landed_says_what_origin_lacks() {
        let told = |more: Value| {
            let mut l = json!({ "repo": "app", "path": "a.txt", "commit": "abc", "push": null });
            let more = more.as_object().unwrap().clone();
            l.as_object_mut().unwrap().extend(more);
            let line = landed_line(&l);
            (headline(&json!({ "plan_id": null, "landed": [l] })), line)
        };
        let there = (
            "nothing to publish: all of it has landed".to_owned(),
            "app: a.txt landed before, in abc".to_owned(),
        );
        assert_eq!(told(json!({})), there, "a repo that does not push");
        assert_eq!(told(json!({ "push": { "kind": "Pushed" } })), there);
        let missing = (
            "nothing to publish: all of it has a commit".to_owned(),
            "app: a.txt is in abc, which is not at origin: git-strata push app".to_owned(),
        );
        assert_eq!(told(json!({ "stopped": "Interrupted" })), missing);
        let refused = json!({ "kind": "Refused", "message": "denied" });
        assert_eq!(told(json!({ "push": refused })), missing);
        let (_, dropped) = told(json!({ "push": refused, "stopped": "Dropped" }));
        let want = "app: a.txt was in abc, which was taken off the chain before origin had it: publish it with a new plan";
        assert_eq!(dropped, want);
    }

    #[test]
    fn a_name_cannot_rewrite_what_is_approved() {
        let row = json!({
            "erase": "a\r\u{1b}[2Kb.txt",
            "reorder": "a\u{202e}\u{61c}txt.sh",
            "hide": "a\u{200b}b\u{feff}\u{ad}\u{e0041}",
            "plain": "docs/résumé 简历.md",
        });
        assert_eq!(text(&row, "erase"), r"a\u{d}\u{1b}[2Kb.txt");
        assert_eq!(text(&row, "reorder"), r"a\u{202e}\u{61c}txt.sh");
        assert_eq!(text(&row, "hide"), r"a\u{200b}b\u{feff}\u{ad}\u{e0041}");
        assert_eq!(text(&row, "plain"), "docs/résumé 简历.md");
        assert_eq!(text(&row, "absent"), "?");
    }
}
