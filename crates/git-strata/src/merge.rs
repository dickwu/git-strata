//! `git-strata merge` (cli.md, "Merging a fork"). The daemon does all of it.
//! `data` is its reply unchanged; stderr says in short what changes, and what
//! a human must not overlook.

use serde_json::{Value, json};
use strata_types::{Code, StrataError};

use crate::args::MergeArgs;
use crate::ctx::Ctx;
use crate::envelope::Envelope;
use crate::rpc::Kind;
use crate::snapshot::{rows, send, supported, text, warn};
use crate::{Result, cwd_guard, ro};

pub(crate) fn run(ctx: &Ctx, args: &MergeArgs) -> Result<Envelope> {
    let cwd = std::env::current_dir()
        .map_err(|e| StrataError::new(Code::NoSuchPath, format!("cannot read cwd: {e}")))?;
    let call = supported(ctx.begin_gated("merge", Kind::Write, None), "session.merge")?;
    let store = ro::open_store(&ctx.config()?)?;
    let mut ask = json!({
        "from": ro::select(&store, &args.from)?,
        "into": ro::select(&store, &args.into)?,
        "dry_run": args.dry_run,
        "cwd": cwd,
    });
    cwd_guard::add(&mut ask, &args.cwd);
    let merged = send(call, &ask);
    // A merge with conflicts fails with the same report in its detail.
    let report = match &merged {
        Ok(data) => Some(data),
        Err(e) => e.detail.as_ref(),
    };
    if let Some(report) = report {
        say(report);
        warn(report);
    }
    Ok(Envelope::ok(merged?))
}

fn say(report: &Value) {
    let done = if report["merge"].is_null() {
        "would change"
    } else {
        "changed"
    };
    for (repo, r) in report["repos"].as_object().into_iter().flatten() {
        let more = r["omitted"]["files"].as_u64().unwrap_or(0);
        let files = rows(r, "files").count() as u64 + more;
        if files > 0 {
            eprintln!("{repo}: {files} files {done}");
        }
        for conflict in rows(r, "conflicts") {
            let (path, kind) = (text(conflict, "path"), text(conflict, "kind"));
            eprintln!("{repo}: conflict in {path} ({kind})");
        }
    }
}
