//! Retire exactly one global skills CLI entry. See skills 1.13.1
//! dist/_chunks/{global,file}.mjs for the XDG rule, mutex and JSON format.

use std::ops::Range;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use serde::de::IgnoredAny;
use serde_json::{Deserializer, Value};
use strata_apfs::{FileKind, remove_rooted_checked};
use strata_session::catalog::content_hash;
use strata_types::{Code, RepoPath, StrataError};

use super::files::{attrs, path, read, sibling, write_json, write_new};
use super::{Result, error};

const LIMIT: u64 = 16 * 1024 * 1024;

pub(super) struct Lock {
    root: PathBuf,
    name: RepoPath,
    pub key: String,
}

impl Lock {
    pub fn locate(home: &Path, xdg: Option<&Path>) -> Result<Self> {
        let file = match xdg.filter(|x| !x.as_os_str().is_empty()) {
            None => home.join(".agents/.skill-lock.json"),
            Some(dir) => dir.join("skills/.skill-lock.json"),
        };
        let root = if file.starts_with(home) {
            home
        } else {
            Path::new("/")
        };
        let Some(name) = file.strip_prefix(root).ok().and_then(Path::to_str) else {
            return Err(error(
                Code::InvalidInput,
                "skill_xdg",
                "XDG_STATE_HOME must be an absolute UTF-8 path.",
            ));
        };
        Ok(Self {
            root: root.to_owned(),
            name: RepoPath::try_from(name.to_owned())?,
            key: content_hash(file.as_os_str().as_bytes()),
        })
    }

    /// May run once in the launchd environment and again with a different
    /// XDG_STATE_HOME in a shell. Remember the active path, never its contents.
    pub fn migrate(&self, guard: &dyn Fn() -> Result<()>, backups: &mut Vec<String>) -> Result<()> {
        let root = &self.root;
        let name = &self.name;
        let mutex = path(format!("{name}.lock"));
        let busy = || {
            error(
                Code::Busy,
                "skill_busy",
                "The skills CLI is updating its lock. Retry shortly.",
            )
        };
        // An absent entry is conclusive only if the file stayed put and
        // the external writer isn't in the middle of creating it.
        let unchanged = |before| {
            if attrs(root, &mutex)?.is_some() || attrs(root, name)? != before {
                return Err(busy());
            }
            Ok(())
        };
        let Some(before) = attrs(root, name)? else {
            return unchanged(None);
        };
        if before.kind != FileKind::File {
            return Err(error(
                Code::NotFile,
                "skill_lock_file",
                "The skills CLI lock must be a regular file.",
            ));
        }
        let original = read(root, name, LIMIT)?;
        let Some(updated) = without_entry(&original)? else {
            return unchanged(Some(before));
        };

        // Coordinate with the external CLI as well as the git-strata writer.
        // Acquire only for an actual removal. Never break an existing mutex.
        let token = format!("{}:git-strata", std::process::id());
        guard()?;
        let held = write_new(root, &mutex, token.as_bytes(), 0o600)
            .map_err(|e| if e.code == Code::Exists { busy() } else { e })?;
        let result = (|| {
            guard()?;
            if read(root, name, LIMIT)? != original {
                return Err(error(
                    Code::Busy,
                    "skill_changed",
                    "The skills CLI lock changed. Retry the update.",
                ));
            }
            let backup = sibling(name, "git-strata-backup");
            let saved = write_new(root, &backup, &original, 0o600)?;
            let result = write_json(
                root,
                name,
                Some(&before),
                &updated,
                Some(&original),
                &|| {
                    if attrs(root, &mutex)?.as_ref() != Some(&held)
                        || attrs(root, &backup)?.as_ref() != Some(&saved)
                        || read(root, &backup, LIMIT)? != original
                    {
                        return Err(error(
                            Code::Busy,
                            "skill_changed",
                            "The skills CLI mutex or backup changed. Retry the update.",
                        ));
                    }
                    guard()
                },
            );
            if attrs(root, &backup)?.as_ref() == Some(&saved) {
                backups.push(root.join(backup.as_str()).display().to_string());
            }
            result
        })();
        if attrs(root, &mutex)?.as_ref() == Some(&held)
            && read(root, &mutex, 128).as_deref() == Ok(token.as_bytes())
        {
            remove_rooted_checked(root, &mutex, &held)?;
        }
        result
    }
}

fn malformed() -> StrataError {
    error(
        Code::Corrupt,
        "skill_lock_json",
        "Cannot safely edit the skills CLI lock JSON.",
    )
}

fn skip_space(data: &[u8], mut at: usize) -> usize {
    while data.get(at).is_some_and(u8::is_ascii_whitespace) {
        at += 1;
    }
    at
}

struct Member {
    value: Range<usize>,
    remove: Range<usize>,
}

/// Find one immediate member of a validated object. Let serde consume each
/// string and value (including escaped keys and nested objects). Splice the
/// original bytes so key order, number spelling, indentation and CRLF survive.
fn member(data: &[u8], wanted: &str) -> Result<Option<Member>> {
    let brace = skip_space(data, 0);
    if data.get(brace) != Some(&b'{') {
        return Err(malformed());
    }
    let mut start = skip_space(data, brace + 1);
    let mut previous = None;
    let mut found = None;
    while data.get(start) != Some(&b'}') {
        let mut key = Deserializer::from_slice(&data[start..]).into_iter::<String>();
        let name = key.next().and_then(|r| r.ok()).ok_or_else(malformed)?;
        let colon = skip_space(data, start + key.byte_offset());
        if data.get(colon) != Some(&b':') {
            return Err(malformed());
        }
        let value = skip_space(data, colon + 1);
        let mut stream = Deserializer::from_slice(&data[value..]).into_iter::<IgnoredAny>();
        stream.next().and_then(|r| r.ok()).ok_or_else(malformed)?;
        let end = value + stream.byte_offset();
        let sep = skip_space(data, end);
        let more = data.get(sep) == Some(&b',');
        let next = if more { skip_space(data, sep + 1) } else { sep };
        if name == wanted {
            if found.is_some() {
                return Err(malformed());
            }
            let remove = match previous {
                Some(comma) => comma..end,
                None if more => start..next,
                None => brace + 1..sep,
            };
            found = Some(Member {
                value: value..end,
                remove,
            });
        }
        if !more {
            break;
        }
        previous = Some(sep);
        start = next;
    }
    Ok(found)
}

fn without_entry(data: &[u8]) -> Result<Option<Vec<u8>>> {
    let mut expected: Value = serde_json::from_slice(data).map_err(|_| malformed())?;
    let Some(skills) = member(data, "skills")? else {
        return Ok(None);
    };
    let Some(entry) = member(&data[skills.value.clone()], "git-strata")? else {
        return Ok(None);
    };
    let offset = skills.value.start;
    let mut edited = data.to_vec();
    edited.drain(offset + entry.remove.start..offset + entry.remove.end);
    expected["skills"]
        .as_object_mut()
        .ok_or_else(malformed)?
        .remove("git-strata");
    if serde_json::from_slice::<Value>(&edited).map_err(|_| malformed())? != expected {
        return Err(malformed());
    }
    Ok(Some(edited))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remove_only_the_direct_member_in_any_position() {
        for (original, expected) in [
            (
                r#"{"skills":{"git-strata":{},"z":{}}}"#,
                r#"{"skills":{"z":{}}}"#,
            ),
            (
                r#"{"skills":{"z":{}, "git-strata":{} }}"#,
                r#"{"skills":{"z":{} }}"#,
            ),
            (
                r#"{"skills":{"git\u002dstrata":{"k":"}"}}}"#,
                r#"{"skills":{}}"#,
            ),
        ] {
            assert_eq!(
                without_entry(original.as_bytes()).unwrap().unwrap(),
                expected.as_bytes()
            );
        }
        assert!(
            without_entry(br#"{"skills":{"x":{"git-strata":{}}}}"#)
                .unwrap()
                .is_none()
        );
        assert!(without_entry(br#"{"skills":{"git-strata":0,"git-strata":1}}"#).is_err());
        assert!(without_entry(br#"{"skills":{},"skills":{}}"#).is_err());
    }
}
