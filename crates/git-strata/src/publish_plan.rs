//! Strict publish plans (cli.md, "Publish plans"): `publish --prepare` makes
//! one, `publish --plan ID` runs it and `publish status ID` shows it. The
//! daemon does all of it, and it refuses a run that differs from the plan.
//! This module asks for the terminal that a confirmation needs and says there
//! what is about to be approved. An id approves nothing.

use serde_json::{Value, json};
use strata_types::{Config, PlanId, RepoConfig, RepoName, StrataError};

use crate::args::PublishCmd;
use crate::cmds::invalid;
use crate::ctx::Ctx;
use crate::envelope::Envelope;
use crate::rpc::Kind;
use crate::tty::{Pins, require_tty_for, stderr_is_tty};
use crate::{Result, confirm, show};

const FEATURE: &str = "publish.strict_plan";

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
) -> Result<Envelope> {
    let messages = confirm::parse_messages(message, message_for)?;
    let config = ctx.config()?;
    let batch = if from.is_empty() {
        confirm::interactive_batch(&config)?
    } else {
        confirm::build_batch(&config, &confirm::parse_from(from)?)?
    };
    strata_client::require_feature(&ctx.probe(None)?, FEATURE)?;
    let group = confirm::checkpoint_batch(ctx, &batch)?;
    let ask = json!({
        "group": group,
        "message": messages.message,
        "message_for": messages.message_for,
    });
    let plan = ctx.call("publish_prepare", ask, Kind::Write)?;
    if stderr_is_tty() {
        say(&config, &plan);
        if let Some(id) = plan["plan_id"].as_str() {
            eprintln!("to publish it: git-strata publish --plan {id}");
        }
    }
    Ok(Envelope::ok(plan))
}

/// `publish --plan ID`. A repo that still gets a push which a human confirms
/// needs the terminal, exactly as for `publish --from`.
pub(crate) fn execute(ctx: &Ctx, id: &str) -> Result<Envelope> {
    let id = plan_id(id)?;
    let plan = read(ctx, &id)?;
    let config = ctx.config()?;
    let pins = ctx.pins();
    let front: Vec<&Value> = rows(&plan, "repos")
        .filter(|r| r["execution"]["state"] == "not_started" && asks(&config, &pins, r))
        .collect();
    if !front.is_empty() {
        need_terminal(&plan, &id)?;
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

fn read(ctx: &Ctx, id: &PlanId) -> Result<Value> {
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
    if plan["plan_id"].is_string() {
        eprintln!(
            "plan {}: {}, can be run until {}",
            text(plan, "plan_id"),
            text(plan, "state"),
            text(plan, "expires"),
        );
    } else {
        eprintln!("nothing to publish: all of it has landed");
    }
    for row in rows(plan, "repos") {
        say_repo(config, row);
    }
    for l in rows(plan, "landed") {
        let (repo, path) = (text(l, "repo"), text(l, "path"));
        eprintln!("{repo}: {path} landed before, in {}", text(l, "commit"));
    }
    for p in rows(&plan["validity"], "problems") {
        eprintln!("cannot run: {}: {}", text(p, "repo"), text(p, "message"));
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
