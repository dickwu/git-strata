//! Shared reference syntax and lookup for templates and `when`. The caller
//! supplies the variable snapshot, including any built-ins, for this step.

use std::{borrow::Cow, collections::BTreeMap, sync::LazyLock};

use regex::Regex;
use serde_json::Value;
use strata_types::{Code, StrataError};

use crate::Result;

/// A reference as written. In both templates and conditions, a dotted
/// reference first checks for an exact key before navigating the root JSON.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VariableRef<'a> {
    Name(&'a str),
    /// `path` excludes the root and the first dot, e.g. `0.name`.
    Path {
        root: &'a str,
        path: &'a str,
    },
    /// Only templates admit extraction. Keep the pattern verbatim for validation.
    Regex {
        root: &'a str,
        pattern: &'a str,
    },
}

impl<'a> VariableRef<'a> {
    pub fn root(self) -> &'a str {
        match self {
            Self::Name(name) => name,
            Self::Path { root, .. } | Self::Regex { root, .. } => root,
        }
    }

    /// Consume just a name or dotted reference, leaving delimiters to the caller.
    pub(crate) fn prefix(input: &'a str) -> Option<(Self, &'a str)> {
        static REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*(?:\.(?:[A-Za-z_][A-Za-z0-9_]*|[0-9]+))*").unwrap()
        });
        let name = REFERENCE.find(input)?.as_str();
        let reference = match name.split_once('.') {
            Some((root, path)) => Self::Path { root, path },
            None => Self::Name(name),
        };
        Some((reference, &input[name.len()..]))
    }

    pub(crate) fn resolve(self, vars: &BTreeMap<String, String>) -> Result<Cow<'_, str>> {
        let root = self.root();
        // A missing binding at runtime is a step failure, never a partial
        // substitution. Don't include variable contents in diagnostics.
        let lookup = || {
            vars.get(root).ok_or_else(|| {
                StrataError::new(
                    Code::CheckFailed,
                    format!("unresolved flow variable: {root}"),
                )
            })
        };
        match self {
            Self::Regex { pattern, .. } => {
                let re = Regex::new(pattern)
                    .map_err(|_| StrataError::new(Code::InvalidInput, "invalid template regex"))?;
                let group = usize::from(re.captures_len() > 1);
                let value = re
                    .captures(lookup()?)
                    .and_then(|captures| captures.get(group))
                    .map_or("", |m| m.as_str());
                Ok(Cow::Borrowed(value))
            }
            Self::Name(_) => Ok(Cow::Borrowed(lookup()?)),
            Self::Path { path, .. } => {
                // Even a dotted key takes precedence over JSON navigation.
                if let Some(value) = vars.get(&format!("{root}.{path}")) {
                    return Ok(Cow::Borrowed(value));
                }
                json_path(lookup()?, path).map(Cow::Owned).ok_or_else(|| {
                    StrataError::new(
                        Code::CheckFailed,
                        format!("unresolved flow path: {root}.{path}"),
                    )
                })
            }
        }
    }
}

fn json_path(raw: &str, path: &str) -> Option<String> {
    let json: Value = serde_json::from_str(raw).ok()?;
    let mut value = &json;
    let mut segments = path.split('.');
    while let Some(segment) = segments.next() {
        if segment == "length" {
            let array = value.as_array()?;
            return segments.next().is_none().then(|| array.len().to_string());
        }
        value = if let Ok(index) = segment.parse::<usize>() {
            value.get(index)?
        } else {
            value.get(segment)?
        };
    }
    Some(match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    })
}
