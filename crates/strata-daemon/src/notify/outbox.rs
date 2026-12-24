//! The journal and its in-memory index. The notifier mutex serializes both.
//! Each live key needs just one record: the latest put, or the end alone
//! (dedup history need not retain the payload). A replacement put keeps the
//! original enqueue time; optional retry fields also survive a restart.

use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use strata_notify::{Outcome, PostResult};
use strata_types::{WebhookName, is_subscribable_webhook_event, serde_rfc3339};

use super::{Source, TTL};

pub(super) const FILE: &str = "webhook-outbox.jsonl";
pub(super) const CAPACITY: usize = 256;
const MAX_ENTRIES: usize = 4096;
const HOUR: Duration = Duration::from_secs(3600);
const PER_HOUR: usize = 60;
const FLAGS: i32 = libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;

// The shared UTC parser assumes post-epoch calendar dates. Malformed
// sidecar input (notably day 00 and pre-epoch years) must never underflow
// its unsigned date arithmetic during daemon startup.
fn timestamp<'de, D: serde::Deserializer<'de>>(d: D) -> Result<SystemTime, D::Error> {
    use serde::de::Error;
    let text = String::deserialize(d)?;
    let year = text.get(..4).and_then(|s| s.parse::<u32>().ok());
    let day = text.get(8..10).and_then(|s| s.parse::<u32>().ok());
    if !matches!(year, Some(1970..=9999))
        || !matches!(day, Some(1..=31))
        || text.get(4..5) != Some("-")
        || text.get(7..8) != Some("-")
        || text.get(10..11) != Some("T")
    {
        return Err(D::Error::custom("invalid outbox timestamp"));
    }
    serde_rfc3339::parse(&text).map_err(D::Error::custom)
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Job {
    #[serde(
        serialize_with = "serde_rfc3339::serialize",
        deserialize_with = "timestamp"
    )]
    pub at: SystemTime,
    pub hook: WebhookName,
    pub event_id: String,
    pub event: String,
    pub body: String,
    #[serde(default)]
    pub source: Source,
    #[serde(default)]
    pub attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_at_ms: Option<u64>,
    // A live sync caller only. Never journal a waiter, or carry it into a retry.
    #[serde(skip)]
    pub first: Option<super::FirstAttempt>,
}

impl Job {
    pub fn expired(&self, now: SystemTime) -> bool {
        age(now, self.at) >= TTL
    }

    /// The session the event is about.
    fn session(&self) -> Option<String> {
        let body: serde_json::Value = serde_json::from_str(&self.body).ok()?;
        Some(body["session"].as_str()?.to_owned())
    }

    fn valid(&self) -> bool {
        self.body.len() <= 4095
            && self.body.starts_with('{')
            && is_subscribable_webhook_event(&self.event)
            && valid_id(&self.event_id)
            && serde_json::from_str::<serde_json::Value>(&self.body)
                .is_ok_and(|body| body["event"] == self.event && body["event_id"] == self.event_id)
    }
}

fn valid_id(id: &str) -> bool {
    (8..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// What came back for a delivery, as far as anybody may see it: the
/// `http_status` and the `error` of its [`End`].
fn answer(outcome: &str, response: Option<Outcome>) -> (Option<u16>, Option<String>) {
    let http_status = match response.map(|r| r.result) {
        Some(PostResult::Http(code)) => Some(code),
        _ => None,
    };
    let error = match response.map(|r| serde_json::to_value(r.error())) {
        Some(Ok(serde_json::Value::String(kind))) => Some(kind),
        None if outcome == "rejected" => Some("credentials".to_owned()),
        _ => None,
    };
    (http_status, error)
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct End {
    #[serde(
        serialize_with = "serde_rfc3339::serialize",
        deserialize_with = "timestamp"
    )]
    pub at: SystemTime,
    hook: WebhookName,
    event_id: String,
    pub outcome: String,
    // Rate limiting is by admission, not by attempt or completion.
    #[serde(default)]
    queued_at_ms: Option<u64>,
    // For the status only; a journal of 0.3.18 or older has none of these.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    /// The audit's `error`, or `credentials`: a key or token could not be
    /// read, so nothing was sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Cursor {
    #[serde(
        serialize_with = "serde_rfc3339::serialize",
        deserialize_with = "timestamp"
    )]
    at: SystemTime,
    key: String,
    value: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Entry {
    Put(Job),
    End(End),
    Cursor(Cursor),
}

#[derive(Deserialize, Serialize)]
struct Record {
    v: u8,
    #[serde(flatten)]
    entry: Entry,
}

fn line(entry: Entry) -> io::Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(&Record { v: 1, entry })?;
    bytes.push(b'\n');
    Ok(bytes)
}

pub(super) fn millis(t: SystemTime) -> u64 {
    age(t, SystemTime::UNIX_EPOCH).as_millis() as u64
}

fn age(now: SystemTime, at: SystemTime) -> Duration {
    now.duration_since(at).unwrap_or_default()
}

#[derive(Default)]
pub(super) struct Outbox {
    path: PathBuf,
    pub pending: VecDeque<Job>,
    history: VecDeque<End>,
    // Probes count towards the same hourly limit but are never journaled.
    probes: VecDeque<(WebhookName, SystemTime)>,
    cursors: BTreeMap<String, Cursor>,
    lines: usize,
    // Never replace an outbox we couldn't read with an empty snapshot.
    pub unavailable: bool,
    // If a result couldn't be appended, flush the snapshot before doing
    // more work. In particular, don't turn a failed end write into a POST.
    dirty: bool,
    next_expiry: Option<SystemTime>,
    /// Test only: appends so far, each with its own fsync.
    #[cfg(test)]
    pub syncs: usize,
}

impl Outbox {
    pub fn open(dir: &Path, now: SystemTime) -> Self {
        let mut out = Self {
            path: dir.join(FILE),
            ..Self::default()
        };
        if out.replay(now).is_err() {
            tracing::warn!(result = "webhook_outbox_unavailable");
            out.unavailable = true;
        } else if out.maintain(now).is_err() {
            tracing::warn!(result = "webhook_compaction_failed");
        }
        out
    }

    fn file(&self, create: bool) -> io::Result<File> {
        let f = OpenOptions::new()
            .read(true)
            .append(true)
            .create(create)
            .mode(0o600)
            .custom_flags(FLAGS)
            .open(&self.path)?;
        let meta = f.metadata()?;
        // SAFETY: geteuid takes no arguments and has no failure mode.
        let owner = unsafe { libc::geteuid() };
        if !meta.is_file() || meta.nlink() != 1 || meta.uid() != owner {
            return Err(io::Error::other("unsafe webhook outbox"));
        }
        if meta.mode() & 0o7777 != 0o600 {
            f.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        Ok(f)
    }

    fn replay(&mut self, now: SystemTime) -> io::Result<()> {
        let file = match self.file(false) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            file => file?,
        };
        let mut reader = BufReader::new(file);
        let mut buf = Vec::new();
        // More than the maximum escaped body plus framing. Don't allocate
        // an unbounded line even when the sidecar has been damaged.
        const LIMIT: u64 = 32 * 1024;
        loop {
            buf.clear();
            let n = reader.by_ref().take(LIMIT).read_until(b'\n', &mut buf)?;
            if n == 0 {
                break;
            }
            self.lines += 1;
            if n as u64 == LIMIT && !buf.ends_with(b"\n") {
                reader.skip_until(b'\n')?;
                continue;
            }
            let Ok(Record { v: 1, entry }) = serde_json::from_slice(&buf) else {
                continue;
            };
            match entry {
                Entry::Put(job) if job.valid() => {
                    self.remove(&job.hook, &job.event_id);
                    if self.pending.len() >= CAPACITY {
                        return Err(io::Error::other("overfull webhook outbox"));
                    }
                    self.pending.push_back(job);
                }
                Entry::End(mut end) if valid_id(&end.event_id) => {
                    let put = self.remove(&end.hook, &end.event_id);
                    if age(now, end.at) < TTL {
                        if let Some(job) = put {
                            end.queued_at_ms = Some(millis(job.at));
                        }
                        self.history.push_back(end);
                    }
                }
                Entry::Cursor(cursor) => {
                    self.cursors.insert(cursor.key.clone(), cursor);
                }
                _ => continue,
            }
            self.cap();
        }
        Ok(())
    }

    fn remove(&mut self, hook: &WebhookName, id: &str) -> Option<Job> {
        if let Some(i) = self
            .pending
            .iter()
            .position(|p| p.hook == *hook && p.event_id == id)
        {
            return self.pending.remove(i);
        }
        if let Some(i) = self
            .history
            .iter()
            .position(|p| p.hook == *hook && p.event_id == id)
        {
            self.history.remove(i);
        }
        None
    }

    fn cap(&mut self) {
        let excess = (self.pending.len() + self.history.len()).saturating_sub(MAX_ENTRIES);
        self.history.drain(..excess);
    }

    pub fn seen(&self, hook: &WebhookName, id: &str, now: SystemTime) -> bool {
        self.pending
            .iter()
            .any(|p| p.hook == *hook && p.event_id == id)
            || self
                .history
                .iter()
                .any(|p| p.hook == *hook && p.event_id == id && age(now, p.at) < TTL)
    }

    pub fn limited(&self, hook: &WebhookName, now: SystemTime) -> bool {
        let now_ms = millis(now);
        let recent = |ms| now_ms.saturating_sub(ms) < HOUR.as_millis() as u64;
        let queued = self
            .pending
            .iter()
            .filter(|p| p.hook == *hook && recent(millis(p.at)))
            .count();
        let probes = self
            .probes
            .iter()
            .filter(|(name, at)| name == hook && recent(millis(*at)))
            .count();
        queued
            + probes
            + self
                .history
                .iter()
                .filter(|e| {
                    e.hook == *hook && recent(e.queued_at_ms.unwrap_or_else(|| millis(e.at)))
                })
                .count()
            >= PER_HOUR
    }

    /// Deliveries of `hook` that are not settled, those to be tried again
    /// included.
    pub fn waiting(&self, hook: &WebhookName) -> usize {
        self.pending.iter().filter(|p| p.hook == *hook).count()
    }

    /// How the last delivery of `hook` ended, within the last [`TTL`]. An
    /// event the hook did not want any more was not one.
    pub fn last(&self, hook: &WebhookName, now: SystemTime) -> Option<&End> {
        self.history
            .iter()
            .rev()
            .find(|e| e.hook == *hook && e.outcome != "skipped" && age(now, e.at) < TTL)
    }

    // Called under the same mutex as emit's preflight, never across a POST.
    pub fn admit_probe(&mut self, hook: &WebhookName, now: SystemTime) -> bool {
        self.probes.retain(|(_, at)| age(now, *at) < HOUR);
        if self.limited(hook, now) {
            return false;
        }
        self.probes.push_back((hook.clone(), now));
        true
    }

    pub fn due(&self, now: SystemTime) -> Option<usize> {
        let ms = millis(now);
        self.pending
            .iter()
            .position(|p| p.expired(now) || p.retry_at_ms.is_none_or(|due| due <= ms))
    }

    fn append(&mut self, entry: Entry) -> io::Result<()> {
        self.append_all([entry])
    }

    /// One write and one sync, however many entries.
    fn append_all(&mut self, entries: impl IntoIterator<Item = Entry>) -> io::Result<()> {
        let lines = entries
            .into_iter()
            .map(line)
            .collect::<io::Result<Vec<_>>>()?;
        let mut bytes = lines.concat();
        let mut file = self.file(true)?;
        let len = file.metadata()?.len();
        if len != 0 {
            file.seek(SeekFrom::End(-1))?;
            let mut last = [0];
            file.read_exact(&mut last)?;
            if last[0] != b'\n' {
                bytes.insert(0, b'\n');
            }
        }
        file.write_all(&bytes)?;
        file.sync_all()?;
        #[cfg(test)]
        {
            self.syncs += 1;
        }
        if len == 0 {
            self.sync_dir()?;
        }
        self.lines += lines.len();
        Ok(())
    }

    pub fn has_cursors(&self) -> bool {
        !self.cursors.is_empty()
    }

    pub fn cursor(&self, key: &str) -> Option<u64> {
        self.cursors.get(key).map(|c| c.value)
    }

    pub fn set_cursor(&mut self, key: &str, value: u64, at: SystemTime) -> io::Result<()> {
        self.set_cursors([(key.to_owned(), value)], at)
    }

    /// Several cursors in one append. After a crash, replay may have only some
    /// of them, so a cursor that vouches for others goes in a later append.
    pub fn set_cursors(
        &mut self,
        values: impl IntoIterator<Item = (String, u64)>,
        at: SystemTime,
    ) -> io::Result<()> {
        let changed: Vec<_> = values
            .into_iter()
            .filter(|(key, value)| self.cursor(key) != Some(*value))
            .map(|(key, value)| Cursor { at, key, value })
            .collect();
        if changed.is_empty() {
            return Ok(());
        }
        self.append_all(changed.iter().cloned().map(Entry::Cursor))?;
        self.cursors
            .extend(changed.into_iter().map(|c| (c.key.clone(), c)));
        Ok(())
    }

    /// Only the next compaction takes the dropped ones out of the journal; a
    /// restart before it reads them back.
    pub fn retain_cursors(&mut self, keep: impl Fn(&str) -> bool) {
        self.cursors.retain(|key, _| keep(key));
    }

    pub fn put(&mut self, job: &Job) -> io::Result<()> {
        self.append(Entry::Put(job.clone()))?;
        self.pending.push_back(job.clone());
        self.cap();
        Ok(())
    }

    // The single consumer leaves its job in the queue while posting. Emit
    // only pushes at the back, so the selected index is stable throughout.
    pub fn reserve(&mut self, index: usize, job: &Job) -> io::Result<()> {
        self.append(Entry::Put(job.clone()))?;
        self.pending[index] = job.clone();
        Ok(())
    }

    pub fn finish(
        &mut self,
        index: usize,
        job: &Job,
        outcome: &'static str,
        response: Option<Outcome>,
        now: SystemTime,
    ) {
        let entry = if outcome == "retry" {
            self.pending[index] = job.clone();
            Entry::Put(job.clone())
        } else {
            self.pending.remove(index);
            let (http_status, error) = answer(outcome, response);
            let end = End {
                at: now,
                hook: job.hook.clone(),
                event_id: job.event_id.clone(),
                outcome: outcome.into(),
                queued_at_ms: Some(millis(job.at)),
                event: Some(job.event.clone()),
                session: job.session(),
                http_status,
                error,
            };
            self.history.push_back(end.clone());
            self.next_expiry = Some(self.next_expiry.unwrap_or(now + TTL).min(now + TTL));
            Entry::End(end)
        };
        if self.append(entry).is_err() {
            self.dirty = true;
            tracing::warn!(result = "webhook_outbox_write_failed");
        }
    }

    fn sync_dir(&self) -> io::Result<()> {
        File::open(self.path.parent().unwrap_or(Path::new(".")))?.sync_all()
    }

    pub fn maintain(&mut self, now: SystemTime) -> io::Result<()> {
        // The worker also calls this when idle. Avoid scanning up to 4096
        // records every 20 ms, but compact even if no new event ever arrives.
        if !self.history.is_empty() && self.next_expiry.is_none_or(|at| now >= at) {
            self.history.retain(|e| age(now, e.at) < TTL);
            self.next_expiry = self.history.iter().map(|e| e.at + TTL).min();
        }
        let live = self.pending.len() + self.history.len() + self.cursors.len();
        if !self.dirty && self.lines <= 2 * live + 1024 {
            return Ok(());
        }
        let tmp = self
            .path
            .with_file_name(format!(".webhook-outbox.{}.tmp", crate::drain::random_id()));
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(FLAGS)
            .open(&tmp)?;
        let result = (|| {
            let mut writer = BufWriter::new(file);
            for entry in self
                .history
                .iter()
                .cloned()
                .map(Entry::End)
                .chain(self.pending.iter().cloned().map(Entry::Put))
                .chain(self.cursors.values().cloned().map(Entry::Cursor))
            {
                writer.write_all(&line(entry)?)?;
            }
            writer.flush()?;
            writer.get_ref().sync_all()?;
            fs::rename(&tmp, &self.path)?;
            self.sync_dir()?;
            self.lines = live;
            self.dirty = false;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result
    }
}
