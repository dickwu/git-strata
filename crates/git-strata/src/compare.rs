//! `git-strata compare` (cli.md, "Comparing forks"). The daemon does all of
//! it. `data` is its reply unchanged; stderr has a line for each fork, and what
//! a human must not overlook.

use serde_json::{Value, json};

use crate::Result;
use crate::args::CompareArgs;
use crate::ctx::Ctx;
use crate::envelope::Envelope;
use crate::rpc::Kind;
use crate::snapshot::{rows, send, session_id, supported, text};

pub(crate) fn run(ctx: &Ctx, args: &CompareArgs) -> Result<Envelope> {
    let call = supported(
        ctx.begin_gated("compare", Kind::Write, None),
        "session.compare",
    )?;
    let parent = session_id(ctx, &args.parent)?;
    if !args.no_checks {
        eprintln!("running the checks of the forks of {parent}, one fork after the other");
    }
    let ask = json!({ "parent": parent, "no_checks": args.no_checks });
    let data = send(call, &ask)?;
    say(&data);
    Ok(Envelope::ok(data))
}

fn say(data: &Value) {
    for fork in rows(data, "groups").flat_map(|group| rows(group, "forks")) {
        eprintln!("{}", line(fork));
        for why in rows(fork, "differs") {
            eprintln!(
                "warning: {}: {}",
                text(fork, "session"),
                text(why, "message")
            );
        }
    }
    for left in rows(data, "not_compared") {
        let (session, why) = (text(left, "session"), text(&left["error"], "message"));
        eprintln!("warning: {session}: not compared: {why}");
    }
}

/// `s-k3q7xm2a (fix-a): 3 files, +10 -2; checks passed in tool`.
fn line(fork: &Value) -> String {
    let repos: Vec<_> = fork["repos"].as_object().into_iter().flatten().collect();
    let sum = |key: &str| -> u64 {
        let of = |(_, repo): &(_, &Value)| repo["totals"][key].as_u64();
        repos.iter().filter_map(of).sum()
    };
    let (files, added, removed) = (sum("files"), sum("added"), sum("removed"));
    let mut said = vec![format!("{files} files, +{added} -{removed}")];
    let came_out = |checks: &Value| match checks["passed"].as_bool() {
        Some(true) => Some("passed"),
        Some(false) => Some("failed"),
        None => (checks["state"] == "skipped").then_some("skipped"),
    };
    for what in ["passed", "failed", "skipped"] {
        let there = repos
            .iter()
            .filter(|(_, repo)| came_out(&repo["checks"]) == Some(what));
        let there: Vec<&str> = there.map(|(name, _)| name.as_str()).collect();
        if !there.is_empty() {
            said.push(format!("checks {what} in {}", there.join(", ")));
        }
    }
    let ticket = fork["ticket"].as_str().map(|t| format!(" ({t})"));
    let ticket = ticket.unwrap_or_default();
    format!("{}{ticket}: {}", text(fork, "session"), said.join("; "))
}
