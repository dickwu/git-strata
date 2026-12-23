//! `git-strata fork` (cli.md, "Forks"). The daemon does all of it. `data` is
//! its reply unchanged; stderr repeats what a human must not overlook.

use serde_json::json;

use crate::args::ForkArgs;
use crate::cmds::sid;
use crate::ctx::Ctx;
use crate::envelope::Envelope;
use crate::rpc::Kind;
use crate::snapshot::{send, snapshot_id, supported, warn};
use crate::{Result, hint};

pub(crate) fn run(ctx: &Ctx, args: &ForkArgs) -> Result<Envelope> {
    let snapshot = snapshot_id(&args.snapshot)?;
    let agent = crate::agent::detect(None, |k| std::env::var_os(k))?;
    let call = supported(ctx.begin_gated("fork", Kind::Write, None), "session.fork")?;
    let ask = json!({
        "snapshot": snapshot,
        "ticket": args.ticket,
        "agent": agent,
        "no_seed_caches": args.no_seed_caches,
    });
    let data = send(call, &ask)?;
    warn(&data);
    if let Some(id) = sid(&data["manifest"]["id"]) {
        hint(id);
    }
    Ok(Envelope::ok(data))
}
