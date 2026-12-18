//! The command line and child environment are constant. Only the config pipe
//! carries request data, and only curl's three-digit write-out comes back.

use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crate::{Outcome, PostResult, Request, Transport, secret::wipe, sign};

const GRACE: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_millis(20);

pub struct CurlTransport {
    path: PathBuf,
    connect_timeout: Duration,
    total_timeout: Duration,
}

impl Default for CurlTransport {
    fn default() -> Self {
        Self {
            path: "/usr/bin/curl".into(),
            connect_timeout: Duration::from_secs(5),
            total_timeout: Duration::from_secs(10),
        }
    }
}

impl Transport for CurlTransport {
    fn post(&self, req: &Request<'_>) -> Outcome {
        let start = Instant::now();
        let signed_at = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let result = match self.config(req, signed_at) {
            Some(config) => self.run(&config, start),
            None => PostResult::InvalidRequest,
        };
        Outcome {
            result,
            duration: start.elapsed(),
            signed_at,
        }
    }
}

impl CurlTransport {
    fn config(&self, req: &Request<'_>, t: u64) -> Option<CurlConfig> {
        let hook = req.config;
        let proto = protocols(&hook.url)?;
        // Never let data-binary interpret an outbox entry as an @filename,
        // or silently omit authentication on a configured destination.
        if !req.body.starts_with('{')
            || (hook.bearer_env.is_some() || hook.bearer_file.is_some()) != req.bearer.is_some()
        {
            return None;
        }

        let mut config = CurlConfig::for_request(req);
        writeln!(
            config.0,
            r#"silent
show-error
globoff
proto = "{proto}"
max-redirs = 0
connect-timeout = {}
max-time = {}
request = "POST""#,
            self.connect_timeout.as_secs_f64(),
            self.total_timeout.as_secs_f64(),
        )
        .ok()?;
        config.quoted(b"url", &[hook.url.as_bytes()])?;
        config.header("Content-Type", "application/json")?;
        config.header(
            "User-Agent",
            concat!("git-strata/", env!("CARGO_PKG_VERSION")),
        )?;
        config.header("X-Strata-Event", req.event)?;
        config.header("X-Strata-Event-Id", req.event_id)?;
        config.header("X-Strata-Delivery-Attempt", &req.attempt.to_string())?;
        let signature = sign(req.secret, t, req.body.as_bytes());
        config.header(&hook.signature_header, &signature)?;
        if let Some(bearer) = req.bearer {
            config.quoted(
                b"header",
                &[b"Authorization: Bearer ", bearer.bearer_bytes()],
            )?;
        }
        for (name, value) in &hook.headers {
            config.header(name, value)?;
        }
        config.quoted(b"data-binary", &[req.body.as_bytes()])?;
        config
            .0
            .extend_from_slice(b"output = \"/dev/null\"\nwrite-out = \"%{http_code}\"\n");
        Some(config)
    }

    fn run(&self, config: &CurlConfig, start: Instant) -> PostResult {
        let Ok(mut child) = Command::new(&self.path)
            .args(["-q", "-K", "-"])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        else {
            return PostResult::Spawn;
        };
        #[cfg(feature = "test-seams")]
        test_seams::PGID.set(Some(child.id() as i32));

        exchange(&mut child, &config.0, start, self.total_timeout + GRACE)
    }
}

// Config validation enforces W2. Recheck the authority before widening curl's
// protocol allowlist even if the caller constructed a WebhookConfig by hand.
fn protocols(url: &str) -> Option<&'static str> {
    if url.starts_with("https://") {
        return Some("=https");
    }
    let authority = url.strip_prefix("http://")?.split(['/', '?']).next()?;
    let host = match authority.rsplit_once(':') {
        Some((host, port)) if !authority.ends_with(']') => {
            if !port.bytes().all(|b| b.is_ascii_digit()) || port.parse::<u16>().is_err() {
                return None;
            }
            host
        }
        _ => authority,
    };
    (matches!(host, "127.0.0.1" | "[::1]") || host.eq_ignore_ascii_case("localhost"))
        .then_some("=https,http")
}

// No Debug, no files. Escape directly into the pipe buffer, including for
// non-UTF8 credentials. The signing key itself never enters this buffer.
struct CurlConfig(Vec<u8>);

impl Drop for CurlConfig {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}

impl CurlConfig {
    fn for_request(req: &Request<'_>) -> Self {
        // Reserve before copying credentials so growth can't leave unwiped
        // allocations behind. Quoting at most doubles the variable bytes;
        // allow 1 KiB for the fixed options, headers and signature.
        let hook = req.config;
        let variable = hook.url.len()
            + hook.signature_header.len()
            + req.event.len()
            + req.event_id.len()
            + req.body.len()
            + req.bearer.map_or(0, |b| b.bearer_bytes().len());
        let mut capacity = 1024 + 2 * variable;
        for (name, value) in &hook.headers {
            capacity += 16 + 2 * (name.len() + value.len());
        }
        Self(Vec::with_capacity(capacity))
    }

    fn header(&mut self, name: &str, value: &str) -> Option<()> {
        // Curl treats @ as a file reference and "Name:" as a removal.
        if name.is_empty() || name.starts_with('@') {
            return None;
        }
        if value.is_empty() {
            return self.quoted(b"header", &[name.as_bytes(), b";"]);
        }
        self.quoted(b"header", &[name.as_bytes(), b": ", value.as_bytes()])
    }

    fn quoted(&mut self, option: &[u8], parts: &[&[u8]]) -> Option<()> {
        self.0.extend_from_slice(option);
        self.0.extend_from_slice(b" = \"");
        for &part in parts {
            for &byte in part {
                match byte {
                    b'\r' | b'\n' | 0 => return None,
                    b'"' | b'\\' => self.0.push(b'\\'),
                    _ => {}
                }
                self.0.push(byte);
            }
        }
        self.0.extend_from_slice(b"\"\n");
        Some(())
    }
}

/// Use a nonblocking pipe: even a child stuck before parsing a large header
/// list must not defeat the watchdog by blocking a write.
fn exchange(child: &mut Child, mut config: &[u8], start: Instant, limit: Duration) -> PostResult {
    let fd = child.stdin.as_ref().expect("piped stdin").as_raw_fd();
    // SAFETY: fd is the live private write end of our child's stdin pipe.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) } == -1 {
        terminate(child);
        return PostResult::Other;
    }
    let failure = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return match status.code() {
                    Some(0) if config.is_empty() => read_status(child),
                    Some(0) | None => PostResult::Other,
                    Some(code) => PostResult::CurlExit(code),
                };
            }
            Err(_) => break PostResult::Other,
            Ok(None) if start.elapsed() >= limit => break PostResult::Timeout,
            Ok(None) => {}
        }
        if let Some(pipe) = &mut child.stdin {
            match pipe.write(config) {
                Ok(0) => break PostResult::Other,
                Ok(n) => {
                    config = &config[n..];
                    if config.is_empty() {
                        child.stdin.take(); // EOF finishes -K -
                    }
                    continue;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => break PostResult::Other,
            }
        }
        thread::sleep(POLL);
    };
    terminate(child);
    failure
}

fn read_status(child: &mut Child) -> PostResult {
    let mut buf = [0; 4];
    let stdout = child.stdout.as_mut().expect("piped stdout");
    if let Ok(3) = stdout.read(&mut buf)
        && buf[..3].iter().all(u8::is_ascii_digit)
        && buf[0] != b'0'
    {
        let code = buf[..3].iter().fold(0, |n, b| n * 10 + u16::from(b - b'0'));
        return PostResult::Http(code);
    }
    PostResult::Other
}

fn terminate(child: &mut Child) {
    let pgid = child.id() as i32;
    'group: for signal in [libc::SIGTERM, libc::SIGKILL] {
        // SAFETY: process_group(0) made the child the leader of its own group.
        unsafe { libc::killpg(pgid, signal) };
        let start = Instant::now();
        while start.elapsed() < GRACE {
            let _ = child.try_wait(); // reap the leader even if descendants remain
            // SAFETY: signal zero tests for the existence of this group only.
            if unsafe { libc::killpg(pgid, 0) } == -1
                && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            {
                break 'group;
            }
            thread::sleep(POLL);
        }
    }
    let _ = child.wait();
}

#[cfg(test)]
#[test]
fn http_is_only_enabled_for_an_exact_loopback_host() {
    assert_eq!(protocols("https://localhost"), Some("=https"));
    assert_eq!(protocols("https://example.invalid/hook"), Some("=https"));
    for url in [
        "http://localhost",
        "http://LOCALHOST:80/",
        "http://127.0.0.1?x",
        "http://[::1]",
        "http://[::1]:8080/",
    ] {
        assert_eq!(protocols(url), Some("=https,http"));
    }
    for url in [
        "http://localhost.invalid",
        "http://127.0.0.1@other.invalid",
        "http://127.0.0.1:80@other.invalid",
        "http://[::2]",
        "http://127.0.0.2",
    ] {
        assert!(protocols(url).is_none());
    }
}

#[cfg(feature = "test-seams")]
pub mod test_seams {
    use super::*;

    thread_local! {
        pub(super) static PGID: std::cell::Cell<Option<i32>> = const { std::cell::Cell::new(None) };
    }

    /// Process group most recently started by this thread.
    pub fn last_pgid() -> Option<i32> {
        PGID.get()
    }

    pub fn curl(
        path: impl Into<PathBuf>,
        connect_timeout: Duration,
        total_timeout: Duration,
    ) -> CurlTransport {
        CurlTransport {
            path: path.into(),
            connect_timeout,
            total_timeout,
        }
    }
}
