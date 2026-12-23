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
    let groups = rows(data, "groups");
    let forks = groups.flat_map(|group| rows(group, "forks").map(|fork| (&group["start"], fork)));
    for (start, fork) in forks {
        eprintln!("{}", line(start, fork));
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

/// What came of the checks of one repo, which came out as `was` at the start.
fn outcome(was: &Value, now: &Value) -> Option<&'static str> {
    match now["passed"].as_bool() {
        Some(true) => return Some("passed"),
        Some(false) => {}
        None => return (now["state"] == "skipped").then_some("skipped"),
    }
    let failed = rows(now, "runs").enumerate();
    let failed = failed.filter(|(_, run)| run["passed"] == false);
    // The fork is not to blame for what the start fails too.
    let broken = failed.filter(|(at, _)| was["runs"][at]["passed"] != false);
    let broken: Vec<&Value> = broken.map(|(_, run)| run).collect();
    Some(if broken.is_empty() {
        "still fail"
    } else if broken.iter().all(|run| run["timed_out"] == true) {
        "timed out"
    } else {
        "failed"
    })
}

/// `s-k3q7xm2a (fix-a): 3 files, +10 -2; checks passed in tool`.
fn line(start: &Value, fork: &Value) -> String {
    let repos: Vec<_> = fork["repos"].as_object().into_iter().flatten().collect();
    let sum = |key: &str| -> u64 {
        let of = |(_, repo): &(_, &Value)| repo["totals"][key].as_u64();
        repos.iter().filter_map(of).sum()
    };
    let (files, added, removed) = (sum("files"), sum("added"), sum("removed"));
    let mut said = vec![format!("{files} files, +{added} -{removed}")];
    let came_out = |name: &str, repo: &Value| {
        let was = &start["repos"][name]["checks"];
        outcome(was, &repo["checks"])
    };
    for what in ["passed", "failed", "timed out", "still fail", "skipped"] {
        let there = repos
            .iter()
            .filter(|(name, repo)| came_out(name, repo) == Some(what));
        let there: Vec<&str> = there.map(|(name, _)| name.as_str()).collect();
        if !there.is_empty() {
            said.push(format!("checks {what} in {}", there.join(", ")));
        }
    }
    let ticket = fork["ticket"].as_str().map(|t| format!(" ({t})"));
    let ticket = ticket.unwrap_or_default();
    format!("{}{ticket}: {}", text(fork, "session"), said.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fork_is_blamed_for_what_it_broke() {
        let run = |how: &str| json!({ "passed": how == "ok", "timed_out": how == "late" });
        let ran = |runs: &[&str]| {
            let passed = runs.iter().all(|how| *how == "ok");
            let runs: Vec<Value> = runs.iter().map(|how| run(how)).collect();
            json!({ "state": "ran", "passed": passed, "runs": runs })
        };
        let skipped = json!({ "state": "skipped", "reason": "deps_not_sealed" });
        let unasked = json!({ "state": "not_asked" });
        let cases = [
            (ran(&["ok", "bad"]), ran(&["ok", "ok"]), Some("passed")),
            (ran(&["ok", "bad"]), ran(&["ok", "bad"]), Some("still fail")),
            (ran(&["ok", "bad"]), ran(&["bad", "bad"]), Some("failed")),
            (ran(&["ok", "ok"]), ran(&["ok", "late"]), Some("timed out")),
            (ran(&["ok", "ok"]), ran(&["bad", "late"]), Some("failed")),
            (skipped.clone(), ran(&["ok", "bad"]), Some("failed")),
            (ran(&["ok", "ok"]), skipped, Some("skipped")),
            (unasked.clone(), unasked, None),
        ];
        for (was, now, said) in cases {
            assert_eq!(outcome(&was, &now), said, "{was} then {now}");
        }
    }
}
