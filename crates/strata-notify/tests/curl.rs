//! Exercise the real system curl over loopback, not a mock Transport.

use std::collections::BTreeMap;
use std::fs::{self, Permissions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use serde_json::json;
use strata_notify::{
    CurlTransport, Disposition, ErrorKind, EventFields, Outcome, PostResult, Request, Secret,
    SecretSource, Transport, build, classify, load_secret, sign, test_seams,
};
use strata_types::{WebhookConfig, WebhookName};

const KEY: &str = "synthetic-signing-canary";
const TOKEN: &str = "synthetic-bearer-canary";
const PATH: &str = "/path-canary?token=query-canary";
const CUSTOM: &str = r#"header-canary "quoted" \tail"#;
const EVENT: &str = "flow.waiting_human";
const ID: &str = "r-k3q7xm2abc.4";
const LIMIT: Duration = Duration::from_secs(8);

fn hook_name() -> WebhookName {
    WebhookName::try_from("test".to_owned()).unwrap()
}

fn config(listener: &TcpListener) -> WebhookConfig {
    serde_json::from_value(json!({
        "url": format!("http://{}{PATH}", listener.local_addr().unwrap()),
        "secret_env": "TEST_KEY",
        "headers": {"X-Routine": CUSTOM, "X-Empty": ""},
    }))
    .unwrap()
}

fn key(config: &WebhookConfig) -> Secret {
    load_secret(&SecretSource::from_config(&hook_name(), config), &|name| {
        assert_eq!(name, "TEST_KEY");
        Some(KEY.into())
    })
    .unwrap()
}

fn request<'a>(config: &'a WebhookConfig, secret: &'a Secret) -> Request<'a> {
    Request {
        config,
        secret,
        bearer: None,
        event: EVENT,
        event_id: ID,
        attempt: 1,
        body: "{}",
    }
}

fn listen() -> TcpListener {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    listener
}

fn accept(listener: &TcpListener) -> TcpStream {
    let start = Instant::now();
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(LIMIT)).unwrap();
                stream.set_write_timeout(Some(LIMIT)).unwrap();
                return stream;
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock && start.elapsed() < LIMIT => {
                thread::sleep(Duration::from_millis(5));
            }
            _ => panic!("no loopback connection"),
        }
    }
}

struct Received {
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

impl Received {
    fn read(stream: &TcpStream) -> Self {
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert!(line == format!("POST {PATH} HTTP/1.1\r\n"));
        let mut headers = BTreeMap::new();
        loop {
            line.clear();
            assert!(reader.read_line(&mut line).unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            let (name, value) = line.split_once(':').unwrap();
            assert!(
                headers
                    .insert(name.to_ascii_lowercase(), value.trim().to_owned())
                    .is_none()
            );
        }
        let len = headers["content-length"].parse::<usize>().unwrap();
        assert!(len <= 4095);
        let mut body = vec![0; len];
        reader.read_exact(&mut body).unwrap();
        Self { headers, body }
    }

    fn verify(&self, header: &str, secret: &Secret) -> u64 {
        let signature = &self.headers[header];
        let t = signature
            .strip_prefix("t=")
            .unwrap()
            .split_once(",v1=")
            .unwrap()
            .0
            .parse::<u64>()
            .unwrap();
        assert!(sign(secret, t, &self.body) == *signature);
        t
    }
}

fn reply(mut stream: TcpStream, code: u16, extra: &str) {
    // Neither the body nor the reason phrase belongs in the Outcome.
    let body = "response-canary";
    write!(
        stream,
        "HTTP/1.1 {code} test\r\n{extra}Connection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn redacted(req: &Request<'_>, outcome: &Outcome) {
    let signature = sign(req.secret, outcome.signed_at, req.body.as_bytes());
    let hex = signature.split_once(",v1=").unwrap().1;
    let text = format!("{req:#?} {outcome:?} {:?}", outcome.error());
    for canary in [
        KEY,
        TOKEN,
        "path-canary",
        "query-canary",
        "header-canary",
        "summary-canary",
        "response-canary",
        "stderr-canary",
        hex,
    ] {
        assert!(!text.contains(canary));
    }
}

#[test]
fn signs_the_built_bytes_and_sends_all_headers_with_no_debug_leaks() {
    let listener = listen();
    let mut config = config(&listener);
    config.signature_header = "X-Routine-Signature".into();
    config.bearer_env = Some("TEST_TOKEN".into());
    let secret = key(&config);
    let hook = hook_name();
    let source = SecretSource::bearer_from_config(&hook, &config).unwrap();
    let bearer = load_secret(&source, &|name| {
        assert_eq!(name, "TEST_TOKEN");
        Some(TOKEN.into())
    })
    .unwrap();
    let body = build(&EventFields {
        event: EVENT.into(),
        event_id: ID.into(),
        timestamp: SystemTime::UNIX_EPOCH,
        run_id: None,
        flow: None,
        session: None,
        ticket: Some("\n\r\t\0".into()),
        step: None,
        status: None,
        reason: None,
        action_required: None,
        verdict: None,
        handoff_manifest: None,
        summary: Some(r#"summary-canary: "café" \n \t \\ 你好 🦀"#.into()),
        diagnostics: None,
        proposal: None,
    })
    .unwrap();
    let req = Request {
        body: &body.json,
        attempt: 2,
        bearer: Some(&bearer),
        ..request(&config, &secret)
    };
    let before = now();
    let (outcome, t) = thread::scope(|scope| {
        let server = scope.spawn(|| {
            let stream = accept(&listener);
            let got = Received::read(&stream);
            assert!(got.body == body.json.as_bytes());
            let h = &got.headers;
            assert_eq!(h["content-type"], "application/json");
            assert_eq!(
                h["user-agent"],
                concat!("git-strata/", env!("CARGO_PKG_VERSION"))
            );
            assert_eq!(h["x-strata-event"], EVENT);
            assert_eq!(h["x-strata-event-id"], ID);
            assert_eq!(h["x-strata-delivery-attempt"], "2");
            assert!(h["x-routine"] == CUSTOM);
            assert!(h["x-empty"].is_empty());
            assert!(h["authorization"] == format!("Bearer {TOKEN}"));
            assert!(!h.contains_key("x-strata-signature"));
            let t = got.verify("x-routine-signature", &secret);
            reply(stream, 201, "");
            t
        });
        (CurlTransport::default().post(&req), server.join().unwrap())
    });
    assert!((before..=now()).contains(&t));
    assert_eq!(outcome.signed_at, t);
    assert_eq!(outcome.result, PostResult::Http(201));
    assert_eq!(classify(&outcome), Disposition::Delivered);
    redacted(&req, &outcome);
}

#[test]
fn scripted_responses_use_fresh_signatures_and_no_implicit_retries_or_redirects() {
    use Disposition::{Delivered, Rejected, Retry};
    let script = [
        (1, 503, Retry),
        (2, 503, Retry),
        (3, 200, Delivered),
        (1, 408, Retry),
        (1, 425, Retry),
        (1, 429, Retry),
        (1, 404, Rejected),
        (1, 307, Rejected),
    ];
    let listener = listen();
    let redirect = listen();
    let config = config(&listener);
    let secret = key(&config);
    let curl = CurlTransport::default();
    thread::scope(|scope| {
        let server = scope.spawn(|| {
            let mut last = 0;
            for (attempt, code, _) in script {
                let stream = accept(&listener);
                let got = Received::read(&stream);
                let t = got.verify("x-strata-signature", &secret);
                if attempt > 1 {
                    assert!(t > last);
                }
                last = t;
                assert_eq!(
                    got.headers["x-strata-delivery-attempt"],
                    attempt.to_string()
                );
                assert!(!got.headers.contains_key("authorization"));
                let location = if code == 307 {
                    format!(
                        "Location: http://{}/followed\r\n",
                        redirect.local_addr().unwrap()
                    )
                } else {
                    String::new()
                };
                reply(stream, code, &location);
            }
        });
        for (attempt, status, expected) in script {
            if attempt > 1 {
                // The wire timestamp only has second resolution.
                thread::sleep(Duration::from_secs(1));
            }
            let req = Request {
                attempt,
                ..request(&config, &secret)
            };
            let outcome = curl.post(&req);
            assert_eq!(outcome.result, PostResult::Http(status));
            assert_eq!(classify(&outcome), expected);
            redacted(&req, &outcome);
        }
        server.join().unwrap();
    });
    for socket in [listener, redirect] {
        assert_eq!(
            socket.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }
}

fn assert_group_gone() {
    let pgid = test_seams::last_pgid().unwrap();
    assert!(pgid > 1);
    // SAFETY: signal 0 checks existence only, for the child we just ran.
    assert_eq!(unsafe { libc::killpg(pgid, 0) }, -1);
    assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
}

#[test]
fn no_response_times_out_and_reaps_curl() {
    let listener = listen();
    let config = config(&listener);
    let secret = key(&config);
    let req = request(&config, &secret);
    let timeout = Duration::from_millis(500);
    let curl = test_seams::curl("/usr/bin/curl", timeout, timeout);
    let outcome = thread::scope(|scope| {
        scope.spawn(|| {
            let mut stream = accept(&listener);
            Received::read(&stream).verify("x-strata-signature", &secret);
            // No response. Wait for curl to close its end.
            assert_eq!(stream.read(&mut [0]).unwrap(), 0);
        });
        curl.post(&req)
    });
    assert_eq!(outcome.result, PostResult::CurlExit(28));
    assert_eq!(outcome.error(), Some(ErrorKind::Timeout));
    assert_eq!(classify(&outcome), Disposition::Retry);
    assert!(
        outcome.duration >= Duration::from_millis(400) && outcome.duration < Duration::from_secs(3)
    );
    assert_group_gone();
    redacted(&req, &outcome);
}

#[test]
fn watchdog_kills_a_stuck_child_even_when_the_config_exceeds_pipe_capacity() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stalled");
    fs::write(&path, "#!/bin/sh\ntrap '' TERM\nexec /bin/sleep 20\n").unwrap();
    fs::set_permissions(&path, Permissions::from_mode(0o700)).unwrap();
    let mut config = config(&listen());
    for i in 0..512 {
        config
            .headers
            .insert(format!("X-Pad-{i}"), "x".repeat(1024));
    }
    let secret = key(&config);
    let timeout = Duration::from_millis(100);
    let curl = test_seams::curl(path, timeout, timeout);
    let outcome = curl.post(&request(&config, &secret));
    assert_eq!(outcome.result, PostResult::Timeout);
    assert_eq!(outcome.error(), Some(ErrorKind::Timeout));
    assert!(outcome.duration >= Duration::from_secs(4) && outcome.duration < LIMIT);
    assert_group_gone();
}

#[test]
fn spawn_failure_and_curl_errors_have_no_child_diagnostics() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stand-in");
    let config = config(&listen());
    let secret = key(&config);
    let req = request(&config, &secret);
    let curl = test_seams::curl(&path, LIMIT, LIMIT);
    let missing = curl.post(&req);
    assert_eq!(missing.result, PostResult::Spawn);
    assert_eq!(missing.error(), Some(ErrorKind::Spawn));
    assert_eq!(classify(&missing), Disposition::Retry);
    redacted(&req, &missing);

    // Check the exact argv and sanitized environment, and return a misleading
    // partial status. Nothing from stdin, stderr or the URL should be echoed.
    fs::write(
        &path,
        r#"#!/bin/sh
[ "$#" = 3 ] && [ "$1" = -q ] && [ "$2" = -K ] && [ "$3" = - ] || exit 1
[ "$PATH" = /usr/bin:/bin ] && [ -z "${HOME+x}" ] || exit 2
cat > /dev/null
printf stderr-canary >&2
printf 200
exit 60
"#,
    )
    .unwrap();
    fs::set_permissions(&path, Permissions::from_mode(0o700)).unwrap();
    let failed = curl.post(&req);
    assert_eq!(failed.result, PostResult::CurlExit(60));
    assert_eq!(failed.error(), Some(ErrorKind::Tls));
    assert_eq!(classify(&failed), Disposition::Rejected);
    redacted(&req, &failed);
}

#[test]
fn bearer_file_uses_the_same_private_file_checks_and_redaction() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("token");
    let hook = hook_name();
    let mut config = config(&listen());
    config.bearer_file = Some(path.clone());
    let source = SecretSource::bearer_from_config(&hook, &config).unwrap();
    let load = || load_secret(&source, &|_| panic!("unexpected environment lookup"));
    fs::write(&path, format!("{TOKEN}\r\n")).unwrap();
    fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
    let err = load().err().unwrap();
    assert!(!format!("{err} {err:?}").contains(TOKEN));
    assert_eq!(err.detail.unwrap()["reason"], "webhook_secret_mode");
    fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
    load().unwrap();
    fs::write(&path, format!("{TOKEN}\nmore")).unwrap();
    let err = load().err().unwrap();
    assert!(!format!("{err} {err:?}").contains(TOKEN));
    assert_eq!(err.detail.unwrap()["reason"], "webhook_secret_empty");
}

#[test]
fn malformed_pipe_inputs_are_refused_without_starting_a_child() {
    let dir = tempfile::tempdir().unwrap();
    let curl = test_seams::curl(dir.path().join("not-present"), LIMIT, LIMIT);
    let mut config = config(&listen());
    let secret = key(&config);
    let hook = hook_name();
    assert!(SecretSource::bearer_from_config(&hook, &config).is_none());
    let reject = |req: Request<'_>| {
        let outcome = curl.post(&req);
        assert_eq!(outcome.result, PostResult::InvalidRequest);
        assert_eq!(classify(&outcome), Disposition::Rejected);
        redacted(&req, &outcome);
    };
    reject(Request {
        body: "@not-a-body",
        ..request(&config, &secret)
    });
    reject(Request {
        event: "event\r\nX-Other: value",
        ..request(&config, &secret)
    });
    reject(Request {
        body: "{}\nurl = \"extra\"",
        ..request(&config, &secret)
    });
    config.bearer_env = Some("TEST_TOKEN".into());
    reject(request(&config, &secret));
    let src = SecretSource::bearer_from_config(&hook, &config).unwrap();
    for bad in ['\0', '\r', '\n'] {
        let bearer = load_secret(&src, &|_| Some(format!("{TOKEN}{bad}extra").into())).unwrap();
        reject(Request {
            bearer: Some(&bearer),
            ..request(&config, &secret)
        });
    }
}
