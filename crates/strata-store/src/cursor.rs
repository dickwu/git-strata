//! Page cursors (store.md "Session history"): where a listing's page ended,
//! bound to the listing that made it.

use strata_types::StrataError;

use crate::Result;
use crate::errors::invalid;

const VERSION: &str = "1";
/// Hex digits of the binding: enough that another listing's cursor is not
/// taken by accident. It is no secret and guards nothing.
const DIGEST_LEN: usize = 16;

/// One listing: its kind, subject, filters and order. A cursor made in one
/// scope is refused in every other.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CursorScope(String);

impl CursorScope {
    /// `identity` must hold everything that decides which rows the listing
    /// has and their order.
    pub fn new(identity: &serde_json::Value) -> CursorScope {
        CursorScope(identity.to_string())
    }

    /// The cursor of a page that ended at `key`.
    pub fn encode(&self, key: u64) -> String {
        format!("{VERSION}-{key}-{}", self.digest(key))
    }

    /// The key a cursor of this scope holds.
    pub fn decode(&self, cursor: &str) -> Result<u64> {
        let parts: Vec<&str> = cursor.split('-').collect();
        let [VERSION, key, digest] = parts[..] else {
            return Err(malformed(cursor));
        };
        let key: u64 = key.parse().map_err(|_| malformed(cursor))?;
        if digest != self.digest(key) {
            return Err(invalid(
                "cursor_mismatch",
                "the cursor belongs to another listing: repeat the session and filters it came with, or leave it out to start over",
            ));
        }
        Ok(key)
    }

    fn digest(&self, key: u64) -> String {
        let bound = format!("{key}\n{}", self.0);
        blake3::hash(bound.as_bytes()).to_hex()[..DIGEST_LEN].to_owned()
    }
}

fn malformed(cursor: &str) -> StrataError {
    invalid(
        "cursor_malformed",
        format!("{cursor:?} is not a cursor; pass the reply's `next_cursor` unchanged"),
    )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn reason(e: StrataError) -> String {
        e.detail.unwrap()["reason"].as_str().unwrap().to_owned()
    }

    #[test]
    fn a_cursor_returns_its_key_only_in_its_own_scope() {
        let a = CursorScope::new(&json!(["checkpoints", "s-aaaaaaaa", null]));
        let b = CursorScope::new(&json!(["checkpoints", "s-bbbbbbbb", null]));
        for key in [0, 41, u64::MAX] {
            assert_eq!(a.decode(&a.encode(key)).unwrap(), key);
            assert_eq!(
                reason(b.decode(&a.encode(key)).unwrap_err()),
                "cursor_mismatch"
            );
        }
    }

    #[test]
    fn an_edited_key_does_not_pass_for_the_original() {
        let scope = CursorScope::new(&json!(["checkpoints"]));
        let forged = scope.encode(41).replacen("41", "42", 1);
        assert_eq!(
            reason(scope.decode(&forged).unwrap_err()),
            "cursor_mismatch"
        );
    }

    #[test]
    fn anything_else_is_malformed() {
        let scope = CursorScope::new(&json!(["checkpoints"]));
        let good = scope.encode(41);
        for bad in [
            "",
            "41",
            "1-x-0123456789abcdef",
            "2-41-0123456789abcdef",
            &format!("{good}-"),
            "1--5-0",
        ] {
            assert_eq!(
                reason(scope.decode(bad).unwrap_err()),
                "cursor_malformed",
                "{bad:?}"
            );
        }
    }
}
