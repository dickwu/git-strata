use std::time::Duration;

use strata_notify::{Disposition, ErrorKind, Outcome, PostResult, backoff, classify};

fn check(result: PostResult, disposition: Disposition, error: Option<ErrorKind>) {
    let outcome = Outcome {
        result,
        duration: Duration::ZERO,
        signed_at: 0,
    };
    assert_eq!(classify(&outcome), disposition, "{result:?}");
    assert_eq!(outcome.error(), error, "{result:?}");
}

#[test]
fn http_status_policy() {
    use Disposition::{Delivered, Rejected, Retry};
    use PostResult::Http;

    for status in [200, 201, 202, 204, 299] {
        check(Http(status), Delivered, None);
    }
    for status in [408, 425, 429, 500, 502, 503, 504, 599] {
        check(Http(status), Retry, Some(ErrorKind::HttpStatus));
    }
    for status in [
        100, 199, 300, 301, 302, 307, 308, 400, 401, 403, 404, 409, 422, 499, 600,
    ] {
        check(Http(status), Rejected, Some(ErrorKind::HttpStatus));
    }
}

#[test]
fn curl_exit_policy_and_audit_categories() {
    use Disposition::{Rejected, Retry};
    use PostResult::CurlExit;

    for code in [51, 60, 77] {
        check(CurlExit(code), Rejected, Some(ErrorKind::Tls));
    }
    for (code, kind) in [
        (28, ErrorKind::Timeout),
        (6, ErrorKind::Dns),
        (7, ErrorKind::Connect),
        (35, ErrorKind::Tls),
        (52, ErrorKind::Other),
        (99, ErrorKind::Other),
    ] {
        check(CurlExit(code), Retry, Some(kind));
    }
    check(PostResult::Spawn, Retry, Some(ErrorKind::Spawn));
    check(PostResult::Timeout, Retry, Some(ErrorKind::Timeout));
    check(PostResult::Other, Retry, Some(ErrorKind::Other));
    check(PostResult::InvalidRequest, Rejected, Some(ErrorKind::Other));
    assert_eq!(
        serde_json::to_value(ErrorKind::HttpStatus).unwrap(),
        "http_status"
    );
}

#[test]
fn three_backoffs_with_inclusive_twenty_percent_jitter() {
    for (attempt, base_ms) in [(1, 2000), (2, 8000), (3, 32000)] {
        let low = Duration::from_millis(base_ms * 8 / 10);
        let high = Duration::from_millis(base_ms * 12 / 10);
        assert_eq!(backoff(attempt, 1000), Duration::from_millis(base_ms));
        assert_eq!(backoff(attempt, 0), low);
        assert_eq!(backoff(attempt, 800), low);
        for jitter in 801..=1200 {
            let delay = backoff(attempt, jitter);
            assert!((low..=high).contains(&delay));
            assert_eq!(
                delay - backoff(attempt, jitter - 1),
                Duration::from_millis(base_ms / 1000)
            );
        }
        assert_eq!(backoff(attempt, 1200), high);
        assert_eq!(backoff(attempt, u32::MAX), high);
    }
    for attempt in [0, 4, 5, u32::MAX] {
        assert_eq!(backoff(attempt, 1000), Duration::ZERO);
    }
}
