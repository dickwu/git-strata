//! Client request ids (feature `envelope.request_id`, slice 10).
//!
//! A write request may carry an envelope `request_id`. The daemon records
//! the reply of every admitted write that ran, before the reply is written to
//! the socket, in memory and in `request-ids.jsonl` next to the config. When
//! the connection drops after the request was sent, the CLI sends the same
//! request again with the same id, possibly to the next daemon after an
//! upgrade: a recorded id gets the recorded reply and nothing runs twice.
//!
//! Not recorded: refusals marked `retry_safe` (nothing started, so a retry
//! must run) and requests that were never admitted. A daemon that crashes
//! between a commit and the record can still run a retry again; that window
//! is the handler's own duration, not the upgrade.

use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use strata_types::{Code, StrataError};

/// How long an outcome is kept.
pub(crate) const TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// At most this many outcomes are kept; the oldest go first.
const MAX_ENTRIES: usize = 4096;
/// A larger reply is kept in memory only (a retry to the same daemon still
/// replays it; a retry to the next daemon runs again).
const MAX_PERSISTED_REPLY: usize = 64 * 1024;
/// The id: 8 to 64 of `[A-Za-z0-9_-]`.
const MIN_LEN: usize = 8;
const MAX_LEN: usize = 64;

pub(crate) const FILE_NAME: &str = "request-ids.jsonl";

pub(crate) fn valid(id: &str) -> bool {
    (MIN_LEN..=MAX_LEN).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

struct Done {
    method: String,
    at_ms: u64,
    reply: Value,
}

#[derive(Default)]
struct Table {
    done: BTreeMap<String, Done>,
    /// Insertion order for the cap and the TTL.
    order: VecDeque<String>,
    running: BTreeMap<String, String>,
    /// Lines in the file, live or not, to decide when to compact.
    lines: usize,
}

impl Table {
    fn insert(&mut self, id: String, done: Done) {
        if self.done.insert(id.clone(), done).is_none() {
            self.order.push_back(id);
        }
        while self.order.len() > MAX_ENTRIES {
            if let Some(old) = self.order.pop_front() {
                self.done.remove(&old);
            }
        }
    }

    /// Drops expired outcomes. Lines loaded from the file need not be in
    /// time order, so this looks at every entry (at most `MAX_ENTRIES`).
    fn prune(&mut self, now_ms: u64) {
        let ttl = TTL.as_millis() as u64;
        let done = &mut self.done;
        self.order.retain(|id| {
            let live = done
                .get(id)
                .is_some_and(|d| now_ms.saturating_sub(d.at_ms) < ttl);
            if !live {
                done.remove(id);
            }
            live
        });
    }
}

pub(crate) struct RequestIds {
    path: Option<PathBuf>,
    table: Mutex<Table>,
}

/// What `begin` decided for one request.
pub(crate) enum Begin<'a> {
    /// Run it; `Running::finish` records the reply.
    Run(Running<'a>),
    /// It ran before: send this reply (the caller sets the new `id`).
    Replay(Value),
    /// Refuse with this error and run nothing.
    Refuse(StrataError),
}

pub(crate) struct Running<'a> {
    ids: &'a RequestIds,
    id: String,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

impl RequestIds {
    /// Loads `<config_dir>/request-ids.jsonl`, drops expired or unreadable
    /// lines and rewrites it compacted. A file that cannot be read starts
    /// an empty table; a file that cannot be written keeps memory only.
    pub(crate) fn open(config_dir: &Path) -> Self {
        let path = config_dir.join(FILE_NAME);
        let mut table = Table::default();
        let existed = path.exists();
        if let Ok(file) = File::open(&path) {
            for line in BufReader::new(file).lines() {
                let Ok(line) = line else { break };
                let Ok(v) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                let (Some(id), Some(method), Some(at_ms)) = (
                    v["request_id"].as_str(),
                    v["method"].as_str(),
                    v["at_ms"].as_u64(),
                ) else {
                    continue;
                };
                if !valid(id) || !v["reply"].is_object() {
                    continue;
                }
                table.insert(
                    id.to_string(),
                    Done {
                        method: method.to_string(),
                        at_ms,
                        reply: v["reply"].clone(),
                    },
                );
            }
        }
        table.prune(now_ms());
        let ids = Self {
            path: Some(path),
            table: Mutex::new(table),
        };
        // No file until the first recorded write.
        if existed {
            ids.compact(&mut ids.lock());
        }
        ids
    }

    /// A table without a file (tests and direct handler calls).
    #[cfg(test)]
    pub(crate) fn in_memory() -> Self {
        Self {
            path: None,
            table: Mutex::default(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Table> {
        self.table.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn compact(&self, table: &mut Table) {
        let Some(path) = &self.path else { return };
        let tmp = path.with_extension("jsonl.tmp");
        let written = (|| -> std::io::Result<()> {
            let mut f = File::create(&tmp)?;
            for id in &table.order {
                if let Some(d) = table.done.get(id)
                    && let Some(line) = persisted_line(id, d)
                {
                    f.write_all(line.as_bytes())?;
                }
            }
            f.sync_all()?;
            fs::rename(&tmp, path)
        })();
        match written {
            Ok(()) => table.lines = table.done.len(),
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                tracing::warn!(error = %e, "request ids: compaction failed");
            }
        }
    }

    pub(crate) fn begin(&self, id: &str, method: &str) -> Begin<'_> {
        let mut table = self.lock();
        table.prune(now_ms());
        if let Some(done) = table.done.get(id) {
            if done.method != method {
                return Begin::Refuse(reused(id, &done.method, method));
            }
            return Begin::Replay(done.reply.clone());
        }
        if let Some(running) = table.running.get(id) {
            if running != method {
                return Begin::Refuse(reused(id, running, method));
            }
            return Begin::Refuse(
                StrataError::new(
                    Code::Busy,
                    "a request with this request_id is still running; retry for its reply",
                )
                .with_detail(json!({
                    "reason": "request_in_flight",
                    "retry_safe": true,
                    "retry_after_ms": 500,
                    "request_id": id,
                })),
            );
        }
        table.running.insert(id.to_string(), method.to_string());
        Begin::Run(Running {
            ids: self,
            id: id.to_string(),
        })
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.lock().done.len()
    }
}

fn reused(id: &str, was: &str, now: &str) -> StrataError {
    StrataError::new(
        Code::InvalidInput,
        format!("request_id {id} was used for {was}, not {now}"),
    )
    .with_detail(json!({ "reason": "request_id_reused", "request_id": id, "method": was }))
}

fn persisted_line(id: &str, d: &Done) -> Option<String> {
    let line = json!({ "request_id": id, "method": d.method, "at_ms": d.at_ms, "reply": d.reply })
        .to_string();
    (line.len() <= MAX_PERSISTED_REPLY).then(|| line + "\n")
}

/// Refusals that started nothing: a retry must run, so they are not kept.
fn retry_safe(reply: &Value) -> bool {
    reply["ok"] == false && reply["error"]["detail"]["retry_safe"] == true
}

impl Running<'_> {
    /// Records `reply` (unless it is a `retry_safe` refusal) before the
    /// caller writes it to the socket.
    pub(crate) fn finish(self, reply: &Value) {
        if retry_safe(reply) {
            return;
        }
        let mut table = self.ids.lock();
        let Some(method) = table.running.remove(&self.id) else {
            return;
        };
        let done = Done {
            method,
            at_ms: now_ms(),
            reply: reply.clone(),
        };
        if let Some(path) = &self.ids.path
            && let Some(line) = persisted_line(&self.id, &done)
        {
            let appended = OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .and_then(|mut f| f.write_all(line.as_bytes()));
            match appended {
                Ok(()) => table.lines += 1,
                Err(e) => tracing::warn!(error = %e, "request ids: append failed"),
            }
        }
        table.insert(self.id.clone(), done);
        if table.lines > 2 * table.done.len() + 1024 {
            self.ids.compact(&mut table);
        }
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.ids.lock().running.remove(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(n: u64) -> Value {
        json!({ "id": 1, "ok": true, "data": { "n": n } })
    }

    #[test]
    fn ids_are_short_safe_tokens() {
        assert!(valid("abcdefgh"));
        assert!(valid(&"a".repeat(64)));
        assert!(valid("0123-abcd_EF"));
        assert!(!valid("short"));
        assert!(!valid(&"a".repeat(65)));
        assert!(!valid("has space"));
        assert!(!valid("slash/slash"));
    }

    #[test]
    fn a_finished_request_replays_and_an_in_flight_one_is_refused() {
        let ids = RequestIds::in_memory();
        let Begin::Run(run) = ids.begin("req-00000001", "mark") else {
            panic!("first run")
        };
        let Begin::Refuse(e) = ids.begin("req-00000001", "mark") else {
            panic!("in flight")
        };
        assert_eq!(e.detail.unwrap()["reason"], "request_in_flight");
        run.finish(&ok(7));
        let Begin::Replay(reply) = ids.begin("req-00000001", "mark") else {
            panic!("replay")
        };
        assert_eq!(reply, ok(7));
        let Begin::Refuse(e) = ids.begin("req-00000001", "rm") else {
            panic!("reused")
        };
        assert_eq!(e.detail.unwrap()["reason"], "request_id_reused");
    }

    #[test]
    fn retry_safe_refusals_and_dropped_runs_leave_no_record() {
        let ids = RequestIds::in_memory();
        let Begin::Run(run) = ids.begin("req-00000002", "new") else {
            panic!()
        };
        run.finish(&json!({ "id": 1, "ok": false, "error": { "code": "Busy",
            "detail": { "reason": "lock_wait", "retry_safe": true } } }));
        assert_eq!(ids.len(), 0);
        let Begin::Run(run) = ids.begin("req-00000002", "new") else {
            panic!("runs again")
        };
        drop(run);
        assert!(matches!(ids.begin("req-00000002", "new"), Begin::Run(_)));
        // A failure that may have changed something is kept.
        let Begin::Run(run) = ids.begin("req-00000003", "rm") else {
            panic!()
        };
        let failed = json!({ "id": 1, "ok": false, "error": { "code": "Io", "message": "x" } });
        run.finish(&failed);
        assert!(matches!(ids.begin("req-00000003", "rm"), Begin::Replay(r) if r == failed));
    }

    #[test]
    fn outcomes_survive_a_restart_and_expire_after_the_ttl() {
        let dir = tempfile::tempdir().unwrap();
        let ids = RequestIds::open(dir.path());
        let Begin::Run(run) = ids.begin("req-00000004", "mark") else {
            panic!()
        };
        run.finish(&ok(4));
        drop(ids);
        let path = dir.path().join(FILE_NAME);
        let mut text = fs::read_to_string(&path).unwrap();
        // An expired line and a torn last line are dropped on open.
        let old = now_ms() - TTL.as_millis() as u64 - 1;
        text.push_str(&format!(
            "{}\n{{\"request_id\":\"torn",
            json!({ "request_id": "req-expired1", "method": "mark", "at_ms": old, "reply": ok(1) })
        ));
        fs::write(&path, text).unwrap();
        let again = RequestIds::open(dir.path());
        assert!(matches!(again.begin("req-00000004", "mark"), Begin::Replay(r) if r == ok(4)));
        assert!(matches!(again.begin("req-expired1", "mark"), Begin::Run(_)));
        assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 1, "compacted");
    }

    #[test]
    fn opening_creates_no_file_until_a_write_is_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let ids = RequestIds::open(dir.path());
        assert!(!dir.path().join(FILE_NAME).exists());
        let Begin::Run(run) = ids.begin("req-00000005", "mark") else {
            panic!()
        };
        run.finish(&ok(5));
        assert!(dir.path().join(FILE_NAME).exists());
    }
}
