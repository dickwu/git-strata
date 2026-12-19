//! Test-only wall time, credentials and scripted POSTs. No URL, headers or
//! credentials are copied into the recording.

use std::cell::Cell;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use strata_notify::{Outcome, PostResult, Request, Transport};

#[derive(Clone)]
pub struct WebhookClock(Arc<Mutex<SystemTime>>);

impl WebhookClock {
    pub fn new(now: SystemTime) -> Self {
        Self(Arc::new(Mutex::new(now)))
    }

    pub fn now(&self) -> SystemTime {
        *self.0.lock().unwrap()
    }

    pub fn advance(&self, delay: Duration) {
        *self.0.lock().unwrap() += delay;
    }
}

type Environment = dyn Fn(&str) -> Option<OsString> + Send + Sync;

#[derive(Clone)]
pub struct WebhookSeams {
    pub clock: WebhookClock,
    pub jitter_permille: u32,
    pub env: Arc<Environment>,
}

#[derive(Clone)]
pub struct RecordedRequest {
    pub hook: String,
    pub event: String,
    pub event_id: String,
    pub attempt: u32,
    pub body: String,
    pub signed_at: u64,
    pub has_bearer: bool,
}

pub struct RecordingTransport {
    clock: WebhookClock,
    script: Mutex<VecDeque<PostResult>>,
    requests: Mutex<Vec<RecordedRequest>>,
}

impl RecordingTransport {
    pub fn new(clock: WebhookClock, script: impl IntoIterator<Item = PostResult>) -> Self {
        Self {
            clock,
            script: Mutex::new(script.into_iter().collect()),
            requests: Mutex::default(),
        }
    }

    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }
}

// The lower layer knows only the destination, not the config key. Carry
// the latter on this thread for the duration of post, even for identical URLs.
thread_local! {
    static HOOK: Cell<Option<String>> = const { Cell::new(None) };
}

pub(super) fn post(hook: &str, transport: &dyn Transport, request: &Request<'_>) -> Outcome {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            HOOK.take();
        }
    }
    HOOK.set(Some(hook.to_owned()));
    let _reset = Reset;
    transport.post(request)
}

impl Transport for RecordingTransport {
    fn post(&self, req: &Request<'_>) -> Outcome {
        let signed_at = self
            .clock
            .now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        self.requests.lock().unwrap().push(RecordedRequest {
            hook: HOOK.take().unwrap_or_default(),
            event: req.event.to_owned(),
            event_id: req.event_id.to_owned(),
            attempt: req.attempt,
            body: req.body.to_owned(),
            signed_at,
            has_bearer: req.bearer.is_some(),
        });
        Outcome {
            result: self
                .script
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(PostResult::Http(200)),
            duration: Duration::from_millis(1),
            signed_at,
        }
    }
}
