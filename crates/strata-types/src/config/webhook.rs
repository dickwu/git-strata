//! Outbound webhook configuration. Parsing never resolves a host or reads credentials.

use std::collections::BTreeMap;
use std::fmt;
use std::net::Ipv6Addr;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::violation;
use crate::{Code, StrataError, WebhookName};

/// Closed subscription list. The four flow events come first, in default order.
pub const WEBHOOK_EVENTS: &[&str] = &[
    "flow.waiting_human",
    "flow.failed",
    "flow.parked",
    "flow.completed",
    "review.blocked",
    "deps.proposal_created",
    "step.completed",
    "deps.proposal_approved",
    "deps.proposal_rejected",
    "deps.proposal_applied",
];
pub const DEFAULT_WEBHOOK_EVENTS: &[&str] = WEBHOOK_EVENTS.split_at(4).0;
/// Reserved for `webhook test`, not a subscription.
pub const WEBHOOK_EVENT_TEST: &str = "webhook.test";

pub fn is_subscribable_webhook_event(event: &str) -> bool {
    WEBHOOK_EVENTS.contains(&event)
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebhookConfig {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_file: Option<PathBuf>,
    #[serde(default = "default_signature_header")]
    pub signature_header: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bearer_env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bearer_file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(default = "default_events")]
    pub events: Vec<String>,
    #[serde(default = "enabled_default")]
    pub enabled: bool,
}

fn default_signature_header() -> String {
    "X-Strata-Signature".to_owned()
}

fn default_events() -> Vec<String> {
    DEFAULT_WEBHOOK_EVENTS
        .iter()
        .map(|&s| s.to_owned())
        .collect()
}

fn enabled_default() -> bool {
    true
}

impl fmt::Debug for WebhookConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let headers: BTreeMap<_, _> = self.headers.keys().map(|key| (key, "***")).collect();
        f.debug_struct("WebhookConfig")
            .field("url", &scheme_and_host(&self.url).unwrap_or("<redacted>"))
            .field("secret_env", &self.secret_env)
            .field("secret_file", &self.secret_file)
            .field("signature_header", &self.signature_header)
            .field("bearer_env", &self.bearer_env)
            .field("bearer_file", &self.bearer_file)
            .field("headers", &headers)
            .field("events", &self.events)
            .field("enabled", &self.enabled)
            .finish()
    }
}

/// Like `repo_order`, report an illegal key before typed deserialization
/// would turn the newtype error into a generic TOML error.
pub(super) fn validate_names(value: &toml::Value) -> Result<(), StrataError> {
    if let Some(table) = value.get("webhooks").and_then(toml::Value::as_table) {
        for key in table.keys() {
            WebhookName::try_from(key.clone()).map_err(|err| {
                violation(
                    Code::InvalidInput,
                    None,
                    &format!("webhooks.{key}"),
                    None,
                    "W1",
                    &err.message,
                )
            })?;
        }
    }
    Ok(())
}

pub(super) fn validate(hooks: &BTreeMap<WebhookName, WebhookConfig>) -> Result<(), StrataError> {
    if hooks.len() > 8 {
        return Err(violation(
            Code::InvalidInput,
            None,
            "webhooks",
            None,
            "W1",
            "at most 8 webhooks are allowed",
        ));
    }
    for (name, hook) in hooks {
        hook.validate(name)?;
    }
    Ok(())
}

impl WebhookConfig {
    fn validate(&self, name: &WebhookName) -> Result<(), StrataError> {
        let bad = |field: &str, index, rule: &str, message: &str| {
            violation(
                Code::InvalidInput,
                None,
                &format!("webhooks.{name}.{field}"),
                index,
                rule,
                message,
            )
        };
        if scheme_and_host(&self.url).is_none() {
            return Err(bad(
                "url",
                None,
                "W2",
                "expected an HTTPS URL (HTTP only for loopback) without credentials or fragment, at most 2048 bytes",
            ));
        }
        if self.secret_env.is_some() == self.secret_file.is_some() {
            return Err(bad(
                "secret_env",
                None,
                "W3",
                "specify exactly one of secret_env and secret_file",
            ));
        }
        if self.bearer_env.is_some() && self.bearer_file.is_some() {
            return Err(bad(
                "bearer_env",
                None,
                "W3",
                "specify at most one of bearer_env and bearer_file",
            ));
        }
        for (field, env) in [
            ("secret_env", &self.secret_env),
            ("bearer_env", &self.bearer_env),
        ] {
            if let Some(env) = env
                && !valid_env(env)
            {
                return Err(bad(
                    field,
                    None,
                    "W4",
                    "expected an environment variable name matching [A-Za-z_][A-Za-z0-9_]*",
                ));
            }
        }
        for (field, file) in [
            ("secret_file", &self.secret_file),
            ("bearer_file", &self.bearer_file),
        ] {
            if let Some(path) = file
                && !path.is_absolute()
            {
                return Err(bad(
                    field,
                    None,
                    "W5",
                    "expected an absolute credential file path",
                ));
            }
        }
        if !valid_header(&self.signature_header) {
            return Err(bad(
                "signature_header",
                None,
                "W6",
                "expected a non-reserved HTTP header name",
            ));
        }
        for (key, value) in &self.headers {
            if !valid_header(key) || key.eq_ignore_ascii_case(&self.signature_header) {
                return Err(bad(
                    &format!("headers.{key}"),
                    None,
                    "W6",
                    "expected a non-reserved HTTP header name distinct from signature_header",
                ));
            }
            if value.len() > 1024 || value.contains(['\r', '\n', '\0']) {
                return Err(bad(
                    &format!("headers.{key}"),
                    None,
                    "W7",
                    "header values must be at most 1024 bytes without CR, LF or NUL",
                ));
            }
        }
        for (i, event) in self.events.iter().enumerate() {
            if !is_subscribable_webhook_event(event) {
                return Err(bad("events", Some(i), "W8", "event is not subscribable"));
            }
            if self.events[..i].contains(event) {
                return Err(bad("events", Some(i), "W8", "duplicate webhook event"));
            }
        }
        Ok(())
    }
}

/// W2. Return only the portion safe to log, even for a not-yet-validated config.
fn scheme_and_host(url: &str) -> Option<&str> {
    if url.len() > 2048
        || url.contains('#')
        || url.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?']).next()?;
    if authority.contains(['@', '\\']) {
        return None;
    }
    // A final colon inside a bracketed IPv6 literal does not introduce a port.
    let host = if let Some((host, port)) = authority.rsplit_once(':')
        && !authority.ends_with(']')
    {
        if !port.bytes().all(|b| b.is_ascii_digit()) || port.parse::<u16>().is_err() {
            return None;
        }
        host
    } else {
        authority
    };
    if let Some(ip) = host.strip_prefix('[') {
        ip.strip_suffix(']')?.parse::<Ipv6Addr>().ok()?;
    } else if host.is_empty() || host.contains([':', '[', ']']) {
        return None;
    }
    let local = matches!(host, "127.0.0.1" | "[::1]") || host.eq_ignore_ascii_case("localhost");
    if scheme != "https" && !(scheme == "http" && local) {
        return None;
    }
    Some(&url[..scheme.len() + "://".len() + host.len()])
}

fn valid_env(name: &str) -> bool {
    let mut bytes = name.bytes();
    matches!(bytes.next(), Some(b'A'..=b'Z' | b'a'..=b'z' | b'_'))
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

const RESERVED_HEADERS: &[&str] = &[
    "Host",
    "Content-Length",
    "Content-Type",
    "Transfer-Encoding",
    "Connection",
    "User-Agent",
    "Authorization",
    "X-Strata-Event",
    "X-Strata-Event-Id",
    "X-Strata-Delivery-Attempt",
];

fn valid_header(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
        && !RESERVED_HEADERS
            .iter()
            .any(|reserved| name.eq_ignore_ascii_case(reserved))
}
