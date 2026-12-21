//! Store archive inspection and on-demand archiving (`git-strata archive ...`).

use serde_json::{Map, Value, json};

use crate::Result;
use crate::args::ArchiveCmd;
use crate::ctx::Ctx;
use crate::envelope::Envelope;
use crate::rpc::Kind;

pub(crate) fn run(ctx: &Ctx, cmd: ArchiveCmd) -> Result<Envelope> {
    crate::agent::require_feature(&ctx.paths.socket, "store.archive")?;
    match cmd {
        ArchiveCmd::Stats { json: _ } => {
            let data = ctx.call("archive.stats", json!({}), Kind::Read)?;
            Ok(Envelope::ok(data))
        }
        ArchiveCmd::List {
            limit,
            offset,
            repo,
            json: _,
        } => {
            let mut params = Map::new();
            if let Some(limit) = limit {
                params.insert("limit".into(), json!(limit));
            }
            if offset > 0 {
                params.insert("offset".into(), json!(offset));
            }
            if let Some(repo) = repo {
                params.insert("repo".into(), json!(repo));
            }
            let data = ctx.call("archive.list", Value::Object(params), Kind::Read)?;
            Ok(Envelope::ok(data))
        }
        ArchiveCmd::Show { session, json: _ } => {
            let data = ctx.call("archive.session", json!({ "session": session }), Kind::Read)?;
            Ok(Envelope::ok(data))
        }
        ArchiveCmd::Run {
            retention_secs,
            max_sessions,
            no_compact,
            json: _,
        } => {
            let mut params = Map::new();
            if let Some(retention_secs) = retention_secs {
                params.insert("retention_secs".into(), json!(retention_secs));
            }
            if let Some(max_sessions) = max_sessions {
                params.insert("max_sessions".into(), json!(max_sessions));
            }
            if no_compact {
                params.insert("compact".into(), json!(false));
            }
            let data = ctx.call("archive.run", Value::Object(params), Kind::Write)?;
            Ok(Envelope::ok(data))
        }
    }
}
