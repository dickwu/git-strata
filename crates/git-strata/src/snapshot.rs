//! `git-strata snapshot create|show|list|drop` (cli.md, "Snapshots"). The
//! daemon does all of it. `data` is its reply unchanged; stderr repeats what a
//! human must not overlook.

use serde_json::{Value, json};
use strata_types::{SessionId, SnapshotId};

use crate::args::SnapshotCmd;
use crate::cmds::invalid;
use crate::ctx::{Ctx, NegotiatedCall};
use crate::envelope::Envelope;
use crate::rpc::{CallError, Kind};
use crate::{Result, ro};

const DAY_S: u64 = 24 * 3600;

pub(crate) fn run(ctx: &Ctx, cmd: SnapshotCmd) -> Result<Envelope> {
    match cmd {
        SnapshotCmd::Create {
            session,
            strict,
            keep_days,
            note,
        } => {
            strata_types::validate_mark_note(note.as_deref())?;
            let call = supported(
                ctx.begin_gated("snapshot_create", Kind::Write, None),
                "snapshot",
            )?;
            let store = ro::open_store(&ctx.config()?)?;
            let (session, _) = ro::session_or_cwd(&store, session.as_deref())?;
            let ttl_s = keep_days.map(|days| days * DAY_S);
            let ask = json!({ "session": session, "strict": strict, "ttl_s": ttl_s, "note": note });
            let data = send(call, &ask)?;
            warn(&data);
            Ok(Envelope::ok(data))
        }
        SnapshotCmd::Show { id } => {
            let id = snapshot_id(&id)?;
            let call = supported(
                ctx.begin_gated("snapshot_show", Kind::Read, None),
                "snapshot",
            )?;
            let data = send(call, &json!({ "snapshot": id }))?;
            warn(&data);
            Ok(Envelope::ok(data))
        }
        SnapshotCmd::List { session, all } => {
            let call = supported(
                ctx.begin_gated("snapshot_list", Kind::Read, None),
                "snapshot",
            )?;
            let session = session.map(|s| session_id(ctx, &s)).transpose()?;
            let data = send(call, &json!({ "session": session, "all": all }))?;
            Ok(Envelope::ok(data))
        }
        SnapshotCmd::Drop { id } => {
            let id = snapshot_id(&id)?;
            let call = supported(
                ctx.begin_gated("snapshot_drop", Kind::Write, None),
                "snapshot",
            )?;
            let data = send(call, &json!({ "snapshot": id }))?;
            say_what_is_left(&data);
            Ok(Envelope::ok(data))
        }
    }
}

/// The call, once the daemon said that it has `feature`. That question and
/// the request share `--wait` and one retry budget.
pub(crate) fn supported<'c>(
    call: std::result::Result<NegotiatedCall<'c>, CallError>,
    feature: &str,
) -> Result<NegotiatedCall<'c>> {
    let call = call.map_err(CallError::into_error)?;
    strata_client::require_feature(&call.status, feature)?;
    Ok(call)
}

pub(crate) fn send(mut call: NegotiatedCall<'_>, params: &Value) -> Result<Value> {
    call.send(params).map_err(CallError::into_error)
}

pub(crate) fn snapshot_id(text: &str) -> Result<SnapshotId> {
    SnapshotId::try_from(text.to_owned()).map_err(|_| {
        invalid(
            "snapshot_id",
            format!("{text:?} is not a snapshot id (snap-xxxxxxxx)"),
        )
    })
}

/// A snapshot or a fork can outlive its session, so an id is taken as it is;
/// only a ticket needs a live session.
pub(crate) fn session_id(ctx: &Ctx, selector: &str) -> Result<SessionId> {
    match SessionId::try_from(selector.to_owned()) {
        Ok(id) => Ok(id),
        Err(_) => ro::select(&ro::open_store(&ctx.config()?)?, selector),
    }
}

pub(crate) fn rows<'v>(data: &'v Value, key: &str) -> impl Iterator<Item = &'v Value> {
    data[key].as_array().into_iter().flatten()
}

pub(crate) fn text<'v>(row: &'v Value, key: &str) -> &'v str {
    row[key].as_str().unwrap_or("?")
}

pub(crate) fn warn(data: &Value) {
    for w in rows(data, "warnings") {
        eprintln!("warning: {}", text(w, "message"));
    }
}

fn say_what_is_left(data: &Value) {
    for p in rows(data, "pending") {
        eprintln!(
            "warning: {} is not released yet: {}: {}; the daemon tries again within the hour",
            text(data, "snapshot"),
            text(p, "repo"),
            text(&p["error"], "message"),
        );
    }
    for m in rows(data, "moved") {
        eprintln!(
            "note: {}: the ref of {} was moved to {} by something else and stays",
            text(m, "repo"),
            text(data, "snapshot"),
            text(m, "oid"),
        );
    }
    for lost in rows(data, "base_rev_unreferenced") {
        let (repo, oid) = (text(lost, "repo"), text(lost, "oid"));
        eprintln!(
            "warning: {repo}: no ref contains {oid} any more; to keep it: git branch NAME {oid}"
        );
    }
}
