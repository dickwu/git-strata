//! What a check found: its object, name, status, reason, evidence and next
//! step. Evidence is structured fields; every string in it goes through
//! [`Redactor`] on the way out.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Map, Value, json};
use strata_types::StrataError;

use super::step::{Next, Step, Target, shell_word};

/// The most characters of one evidence string.
const TEXT_MAX: usize = 300;
/// The most entries of a list in evidence; its `count` has the full number.
pub(super) const LIST_MAX: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Status {
    /// Looked at, nothing to do.
    Pass,
    /// Something is waiting for someone.
    Warn,
    /// Something is broken.
    Fail,
    /// Not looked at: it was blocked or ran out of time. Never a pass.
    Unchecked,
}

impl Status {
    pub(super) const ALL: [Status; 4] =
        [Status::Pass, Status::Warn, Status::Fail, Status::Unchecked];

    pub(super) fn name(self) -> &'static str {
        match self {
            Status::Pass => "pass",
            Status::Warn => "warn",
            Status::Fail => "fail",
            Status::Unchecked => "unchecked",
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct Check {
    pub object: String,
    pub name: &'static str,
    pub status: Status,
    pub reason: String,
    pub evidence: Map<String, Value>,
    /// Unchecked because of this check (`<object>/<check>`).
    pub blocked_by: Option<String>,
    /// Unchecked because the probe ran out of this much time.
    pub timeout: Option<Duration>,
    pub next: Option<Next>,
}

impl Check {
    fn new(object: &str, name: &'static str, status: Status, reason: &str) -> Check {
        Check {
            object: object.to_owned(),
            name,
            status,
            reason: reason.to_owned(),
            evidence: Map::new(),
            blocked_by: None,
            timeout: None,
            next: None,
        }
    }

    pub(super) fn pass(object: &str, name: &'static str) -> Check {
        Check::new(object, name, Status::Pass, "ok")
    }

    pub(super) fn warn(object: &str, name: &'static str, reason: &str, next: Next) -> Check {
        Check {
            next: Some(next),
            ..Check::new(object, name, Status::Warn, reason)
        }
    }

    pub(super) fn fail(object: &str, name: &'static str, reason: &str, next: Next) -> Check {
        Check {
            next: Some(next),
            ..Check::new(object, name, Status::Fail, reason)
        }
    }

    /// A read this check needs failed: the check fails with the error's own
    /// reason. `next` is for every error but a refused permission.
    pub(super) fn error(object: &str, name: &'static str, e: &StrataError, next: Next) -> Check {
        let next = if refused(e) {
            Step::AllowRead.next(&Target::default())
        } else {
            next
        };
        Check::fail(object, name, &reason_of(e), next).with(error_evidence(e))
    }

    /// Not looked at because the check `by` did not pass.
    pub(super) fn blocked(object: &str, name: &'static str, by: &str) -> Check {
        Check {
            blocked_by: Some(by.to_owned()),
            ..Check::new(object, name, Status::Unchecked, "blocked")
        }
    }

    /// Not finished within `limit`.
    pub(super) fn timed_out(
        object: &str,
        name: &'static str,
        limit: Duration,
        next: Next,
    ) -> Check {
        Check {
            timeout: Some(limit),
            next: Some(next),
            ..Check::new(object, name, Status::Unchecked, "timeout")
        }
    }

    /// The reason of a pass that has something to say.
    pub(super) fn because(self, reason: &str) -> Check {
        Check {
            reason: reason.to_owned(),
            ..self
        }
    }

    /// Add the fields of the object `evidence`.
    pub(super) fn with(self, evidence: Value) -> Check {
        let mut all = self.evidence;
        if let Value::Object(more) = evidence {
            all.extend(more);
        }
        Check {
            evidence: all,
            ..self
        }
    }

    /// How other checks name this one.
    pub(super) fn id(&self) -> String {
        check_id(&self.object, self.name)
    }

    pub(super) fn json(&self, redactor: &Redactor) -> Value {
        let mut v = json!({
            "object": self.object,
            "check": self.name,
            "status": self.status.name(),
            "reason": self.reason,
            "evidence": redactor.value(&Value::Object(self.evidence.clone())),
            "next": self.next.as_ref().map(|n| n.json(redactor)),
        });
        if let Some(by) = &self.blocked_by {
            v["blocked_by"] = json!(by);
        }
        if let Some(limit) = self.timeout {
            v["timeout_ms"] = json!(limit.as_millis() as u64);
        }
        v
    }
}

pub(super) fn check_id(object: &str, name: &str) -> String {
    format!("{object}/{name}")
}

/// Whether the user may not read what `e` is about.
fn refused(e: &StrataError) -> bool {
    let errno = e.detail.as_ref().and_then(|d| d["errno"].as_i64());
    errno.is_some_and(|n| [libc::EACCES, libc::EPERM].map(i64::from).contains(&n))
}

/// `unreadable` for a refused permission, whatever was read; else
/// `detail.reason`, else the code in snake_case.
pub(super) fn reason_of(e: &StrataError) -> String {
    if refused(e) {
        return "unreadable".into();
    }
    if let Some(reason) = e.detail.as_ref().and_then(|d| d["reason"].as_str()) {
        return reason.replace('-', "_");
    }
    let mut out = String::new();
    for c in e.code.as_str().chars() {
        if c.is_ascii_uppercase() && !out.is_empty() {
            out.push('_');
        }
        out.push(c.to_ascii_lowercase());
    }
    out
}

/// The code and the first line of the message. Never the detail: it may
/// quote what was read.
fn error_evidence(e: &StrataError) -> Value {
    json!({
        "code": e.code.as_str(),
        "error": first_line(&e.message),
    })
}

pub(super) fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or("")
}

/// Takes private text out of evidence: the home directory becomes `~`, a URL
/// keeps only its scheme and host (its path, query and userinfo can each be a
/// credential) and an ssh remote only its host, and long text is cut.
pub(super) struct Redactor {
    /// The home's spellings, the longest first.
    homes: Vec<String>,
}

impl Redactor {
    pub(super) fn new(home: &Path) -> Redactor {
        let mut homes: Vec<PathBuf> = vec![home.to_path_buf()];
        homes.extend(std::fs::canonicalize(home));
        let homes = homes
            .iter()
            .map(|h| h.to_string_lossy().trim_end_matches('/').to_owned());
        Redactor::of(homes.filter(|h| !h.is_empty()).collect())
    }

    fn of(homes: Vec<String>) -> Redactor {
        // The same directory by its volume's own name.
        let on_data = homes.iter().map(|h| format!("/System/Volumes/Data{h}"));
        let mut homes: Vec<String> = on_data.chain(homes.iter().cloned()).collect();
        homes.sort_by_key(|h| std::cmp::Reverse(h.len()));
        homes.dedup();
        Redactor { homes }
    }

    pub(super) fn value(&self, v: &Value) -> Value {
        match v {
            Value::String(s) => Value::String(self.text(s)),
            Value::Array(items) => Value::Array(items.iter().map(|i| self.value(i)).collect()),
            Value::Object(m) => {
                Value::Object(m.iter().map(|(k, v)| (k.clone(), self.value(v))).collect())
            }
            other => other.clone(),
        }
    }

    pub(super) fn text(&self, s: &str) -> String {
        // Another volume's `/Volumes/Backup/Users/an` is not the home.
        let begins = |before: &str| {
            let ends_word = |c: char| c.is_whitespace() || "\"'`=:,;([{<".contains(c);
            let word = before.rsplit(ends_word).next();
            !word.is_some_and(|w| w.contains('/'))
        };
        let homes = self.homes.iter();
        let shown = hide_remotes(&hide_urls(s));
        let out = homes.fold(shown, |out, home| replace_home(&out, home, begins));
        if out.chars().count() > TEXT_MAX {
            return out.chars().take(TEXT_MAX).chain(['…']).collect();
        }
        out
    }

    /// A shell command: only the home is replaced, so that it still runs.
    pub(super) fn command(&self, s: &str) -> String {
        let begins = |before: &str| before.is_empty() || before.ends_with(' ');
        self.homes.iter().fold(s.to_owned(), |out, home| {
            replace_home(&out, &shell_word(home), begins)
        })
    }
}

/// `~` for `home` wherever a path starts with it: `begins` gets the text
/// before a match and says whether a path can start there.
fn replace_home(text: &str, home: &str, begins: impl Fn(&str) -> bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut done = 0;
    for (at, _) in text.match_indices(home) {
        let end = at + home.len();
        if begins(&text[..at]) && !goes_on(&text[end..]) {
            out.push_str(&text[done..at]);
            out.push('~');
            done = end;
        }
    }
    out.push_str(&text[done..]);
    out
}

/// Whether the name before `after` is longer: `/Users/anna` is not in
/// `/Users/an`, and neither is `/Users/an.old`.
fn goes_on(after: &str) -> bool {
    let mut next = after.chars();
    match next.next() {
        // Else the end of a sentence.
        Some('.') => next.next().is_some_and(char::is_alphanumeric),
        Some(c) => c.is_alphanumeric() || "_-@+".contains(c),
        None => false,
    }
}

/// Quotes and punctuation around a URL or remote stay in the text.
const PUNCTUATION: &str = "\"'`<>()[]{},;:.!";

/// The host `text` begins with: a name of letters, digits and `signs`, or an
/// IPv6 address in brackets.
fn host_of<'a>(text: &'a str, signs: &str) -> &'a str {
    let in_name = |c: char| c.is_alphanumeric() || signs.contains(c);
    let in_address = |c: char| c.is_ascii_hexdigit() || ":.".contains(c);
    let bracketed = text.strip_prefix('[').and_then(|t| t.split_once(']'));
    let end = match bracketed {
        Some((address, _)) if address.chars().all(in_address) => address.len() + 2,
        _ => text.find(|c| !in_name(c)).unwrap_or(text.len()),
    };
    &text[..end]
}

/// Every `scheme://…` in `text` cut to its scheme and host. All up to the next
/// space is taken as the URL, as a password may hold any punctuation.
fn hide_urls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let (before, after) = rest.split_at(at + 3);
        let word = after.split(char::is_whitespace).next().unwrap_or_default();
        let url = word.trim_end_matches(|c: char| PUNCTUATION.contains(c));
        let authority = url.split(['/', '?', '#']).next().unwrap_or_default();
        let host = host_of(authority.rsplit('@').next().unwrap_or_default(), ".-");
        out.push_str(before);
        out.push_str(host);
        if host.len() < url.len() {
            out.push_str("/***");
        }
        rest = &after[url.len()..];
    }
    out.push_str(rest);
    out
}

/// Every ssh remote in `text`, `user@host:path` or `host:path`, cut to its
/// host. The path is taken to end at the next space.
fn hide_remotes(text: &str) -> String {
    let words = text.split_inclusive(char::is_whitespace);
    words
        .map(|word| hide_remote(word).unwrap_or_else(|| word.to_owned()))
        .collect()
}

/// The same for one word; `None` when it holds no remote.
fn hide_remote(word: &str) -> Option<String> {
    let user = word.find('@');
    let colon = user.unwrap_or(0) + word[user.unwrap_or(0)..].find(':')?;
    // Where the last name in `text` begins.
    let name = |text: &str| {
        let sign = text.rfind(|c: char| "\"'`<([{=,;".contains(c));
        sign.map_or(0, |at| at + 1)
    };
    // The user's own name can be a mail address.
    let (before, rest) = match word[..colon].rfind('@') {
        Some(at) => (&word[..name(&word[..at])], &word[at + 1..]),
        None => word.split_at(name(&word[..colon])),
    };
    // It can be any name in `~/.ssh/config`.
    let host = host_of(rest, ".-_");
    let after = rest[host.len()..].strip_prefix(':')?;
    let path = after.trim_end_matches(|c: char| c.is_whitespace() || PUNCTUATION.contains(c));
    // Without a path it is a mail address, or git's own `git@host: denied`;
    // without a user, other text with a colon looks the same, or a URL.
    let is_path = match user {
        Some(_) => !path.is_empty(),
        None => path.contains('/') && !path.starts_with("//"),
    };
    let after = &after[path.len()..];
    (is_path && !host.is_empty()).then(|| format!("{before}{host}:***{after}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use strata_types::Code;

    fn redactor(homes: &[&str]) -> Redactor {
        Redactor::of(homes.iter().map(|h| (*h).to_owned()).collect())
    }

    #[test]
    fn the_home_is_replaced_only_where_a_path_starts_with_it() {
        let r = redactor(&["/private/tmp/h", "/tmp/h"]);
        for (text, shown) in [
            ("/tmp/h/work/tool", "~/work/tool"),
            ("open /private/tmp/h: denied", "open ~: denied"),
            (
                "cannot read '/tmp/h/a', nor /tmp/h.",
                "cannot read '~/a', nor ~.",
            ),
            ("-I/tmp/h/include root=/tmp/h", "-I~/include root=~"),
            (
                "/tmp/h/a,/tmp/h/b;/tmp/h/c [/tmp/h/d] </tmp/h/e>",
                "~/a,~/b;~/c [~/d] <~/e>",
            ),
            ("at /System/Volumes/Data/tmp/h/x", "at ~/x"),
            // Other directories: longer names, and the same names elsewhere.
            ("/tmp/hat/x and /tmp/h", "/tmp/hat/x and ~"),
            (
                "/tmp/h.old /tmp/h-2 /tmp/h@x",
                "/tmp/h.old /tmp/h-2 /tmp/h@x",
            ),
            ("/Volumes/Backup/tmp/h/x", "/Volumes/Backup/tmp/h/x"),
        ] {
            assert_eq!(r.text(text), shown, "{text}");
        }
        let cut = r.text(&"é".repeat(TEXT_MAX + 1));
        assert_eq!(cut.chars().count(), TEXT_MAX + 1);
        assert!(cut.ends_with('…'));
    }

    /// The home is quoted in a command, and `~` works only unquoted at the
    /// start of a word.
    #[test]
    fn a_command_without_the_home_still_runs() {
        let r = redactor(&["/Users/an a", "/Users/bo"]);
        for (path, shown) in [
            ("/Users/an a/my tool", "git -C ~/'my tool' fetch"),
            ("/Users/an a", "git -C ~ fetch"),
            ("/Users/bo/tool", "git -C ~/tool fetch"),
            ("/Users/bob/tool", "git -C /Users/bob/tool fetch"),
            (
                "/V/x y/Users/bo/tool",
                "git -C /V/'x y'/Users/bo/tool fetch",
            ),
        ] {
            let run = format!("git -C {} fetch", shell_word(path));
            assert_eq!(r.command(&run), shown, "{run}");
        }
    }

    #[test]
    fn of_a_url_only_the_scheme_and_host_are_shown() {
        for (text, shown) in [
            (
                "fatal: unable to access 'https://me:ghp_secret@github.com/o/r.git/': 403",
                "fatal: unable to access 'https://github.com/***': 403",
            ),
            (
                "url = \"https://hooks.example.com/services/T0/B0/secret\"",
                "url = \"https://hooks.example.com/***\"",
            ),
            ("https://h.example?token=secret", "https://h.example/***"),
            (
                "https://h.example/a,secret;b=secret",
                "https://h.example/***",
            ),
            ("ssh://git@h.example", "ssh://h.example/***"),
            // A password may hold the characters that end a URL in a text.
            (
                "(https://me:se,cr'e)t@h.example/x)",
                "(https://h.example/***)",
            ),
            ("https://me:se@cret@h.example", "https://h.example/***"),
            // Not valid, and git repeats it in its message.
            ("https://me:sec/ret@h.example/x", "https://me/***"),
            ("https://h.example:8443", "https://h.example/***"),
            (
                "see https://h.example, or ask",
                "see https://h.example, or ask",
            ),
            ("file:///tmp/h/x", "file:///***"),
            (
                "ssh://git@[2001:db8::1]:22/secret",
                "ssh://[2001:db8::1]/***",
            ),
            ("a://b://c/d", "a://b/***"),
            ("no url here", "no url here"),
        ] {
            assert_eq!(redactor(&[]).text(text), shown, "{text}");
        }
    }

    #[test]
    fn of_an_ssh_remote_only_the_host_is_shown() {
        for (text, shown) in [
            (
                "fatal: 'git@github.com:org/secret.git' does not appear to be a git repository",
                "fatal: 'github.com:***' does not appear to be a git repository",
            ),
            ("url=me@h.example:~me/r.git\n", "url=h.example:***\n"),
            ("(from me@10.0.0.1:/srv/r)", "(from 10.0.0.1:***)"),
            ("url:me@corp.com@h.example:r@v1/x", "h.example:***"),
            // A host of `~/.ssh/config`: no user, any name.
            ("From work:org/secret", "From work:***"),
            (
                "fatal: 'gh-work:org/secret.git' denied",
                "fatal: 'gh-work:***' denied",
            ),
            ("origin (h.example:/srv/secret)", "origin (h.example:***)"),
            ("git@gh_work:org/secret.git", "gh_work:***"),
            ("git@[2001:db8::1]:org/secret", "[2001:db8::1]:***"),
            // Nothing private follows the host.
            (
                "git@github.com: Permission denied (publickey).",
                "git@github.com: Permission denied (publickey).",
            ),
            ("write to me@h.example.", "write to me@h.example."),
            ("a@{1}: b:c", "a@{1}: b:c"),
            // No remotes.
            ("src/main.rs:12:5: a/b", "src/main.rs:12:5: a/b"),
            ("at 12:30:05 in a/b", "at 12:30:05 in a/b"),
            ("[a]:b/c :x/y", "[a]:b/c :x/y"),
        ] {
            assert_eq!(redactor(&[]).text(text), shown, "{text}");
        }
    }

    #[test]
    fn redaction_reaches_every_string_of_the_evidence() {
        let r = redactor(&["/Users/an"]);
        let c = Check::pass("x", "y").with(json!({
            "paths": ["/Users/an/a", "/Users/anna/b"],
            "deep": { "error": "at https://u:p@h/x" },
            "count": 2,
        }));
        let v = c.json(&r);
        assert_eq!(
            v["evidence"],
            json!({
                "paths": ["~/a", "/Users/anna/b"],
                "deep": { "error": "at https://h/***" },
                "count": 2,
            })
        );
    }

    #[test]
    fn an_unchecked_item_says_what_stopped_it_and_is_no_pass() {
        let r = redactor(&[]);
        let v = Check::blocked("repo:tool", "chain", "repo:tool/checkout").json(&r);
        assert_eq!(v["status"], "unchecked");
        assert_eq!(v["blocked_by"], "repo:tool/checkout");
        assert!(v.get("timeout_ms").is_none());
        let next = Step::DaemonStatus.next(&Target::default());
        let v = Check::timed_out("store", "integrity", Duration::from_secs(10), next).json(&r);
        assert_eq!(v["status"], "unchecked");
        assert_eq!(v["reason"], "timeout");
        assert_eq!(v["timeout_ms"], 10_000);
        assert!(v.get("blocked_by").is_none());
    }

    #[test]
    fn an_error_gives_its_reason_and_only_the_first_line() {
        let next = Step::EditConfig.next(&Target::default());
        let e = StrataError::new(Code::InvalidInput, "bad line 3\nurl = \"https://h/secret\"")
            .with_detail(json!({ "reason": "url-rewritten", "quoted": "secret" }));
        let c = Check::error("config", "readable", &e, next.clone());
        assert_eq!(c.reason, "url_rewritten");
        assert_eq!(c.evidence["error"], "bad line 3");
        assert!(!format!("{:?}", c.evidence).contains("secret"));
        let plain = StrataError::new(Code::NoSuchPath, "gone");
        let c = Check::error("a", "b", &plain, next.clone());
        assert_eq!(
            (c.reason.as_str(), &c.next),
            ("no_such_path", &Some(next.clone()))
        );

        // Neither the config nor the store is broken when one may not read it.
        for detail in [
            json!({ "errno": libc::EACCES }),
            json!({ "reason": "config_unreadable", "errno": libc::EPERM }),
        ] {
            let refused = StrataError::new(Code::Unknown, "Permission denied").with_detail(detail);
            let c = Check::error("a", "b", &refused, next.clone());
            let allow = Step::AllowRead.next(&Target::default());
            assert_eq!((c.reason.as_str(), c.next), ("unreadable", Some(allow)));
        }
    }
}
