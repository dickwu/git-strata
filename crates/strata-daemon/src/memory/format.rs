//! The fixed OKF v0.3 projection. Only the private manifest carries digests
//! of source evidence. No reader needs the original run or a YAML parser.

use std::collections::BTreeMap;
use std::fmt::Write;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use serde_json::json;
use strata_session::catalog::content_hash;
use strata_types::{BlobId, Code, CommitOid, PlanId, PlanRepo, RunId, StrataError, serde_rfc3339};

use super::{Binding, framed_hash, retention};
use crate::Result;

const SCHEMA: u64 = 1;
const INDEXES: [&str; 3] = ["index.md", "wiki/index.md", "wiki/sources/index.md"];
const DESCRIPTION: &str = "Required tests passed and review was approved.";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Committed,
    Pushed,
}

impl Outcome {
    fn label(self) -> &'static str {
        match self {
            Self::Committed => "committed",
            Self::Pushed => "pushed",
        }
    }
}

/// Identifiers from the final strict round and this repo's settled delivery.
/// The caller verifies them before projection. No review text belongs here.
pub struct Evidence<'a> {
    pub run: &'a RunId,
    pub plan: &'a PlanId,
    pub round: u8,
    pub scope: &'a str,
    pub inputs: &'a BlobId,
    pub commit: &'a CommitOid,
    pub outcome: Outcome,
    pub completed_at: SystemTime,
}

/// The frozen projection can wait for the other participants without
/// holding any references to the source data.
#[derive(Clone, Debug)]
pub struct Projection {
    pub(super) binding: Binding,
    pub(super) entry: Entry,
}

// Field order is the retention order. Fractional UTC strings can sort before
// the whole second they follow.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Order {
    pub(super) completed_at: SystemTime,
    pub(super) id: BlobId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Entry {
    pub(super) order: Order,
    outcome: Outcome,
    changed_paths: u64,
    facts: BlobId,
}

fn digest(fields: &[&[u8]]) -> BlobId {
    BlobId::try_from(framed_hash(fields)).expect("content_hash returns 64 lowercase hex digits")
}

/// Use the complete pinned diff. A truncated status reply cannot supply it.
pub fn project(binding: &Binding, repo: &PlanRepo, evidence: &Evidence<'_>) -> Result<Projection> {
    let plan = evidence.plan.as_str().as_bytes();
    let order = Order {
        completed_at: evidence.completed_at,
        id: digest(&[b"memory.entry.v1", binding.key().as_bytes(), plan]),
    };
    let changed_paths = repo.diff.len() as u64;
    let outcome = evidence.outcome;
    let note = render_note(&order, outcome, changed_paths)?;
    let facts = digest(&[
        b"memory.facts.v1",
        evidence.run.as_str().as_bytes(),
        plan,
        &[evidence.round],
        evidence.scope.as_bytes(),
        evidence.inputs.as_str().as_bytes(),
        repo.target.base_tree.as_str().as_bytes(),
        repo.tree.as_str().as_bytes(),
        evidence.commit.as_str().as_bytes(),
        outcome.label().as_bytes(),
        note.as_bytes(),
    ]);
    Ok(Projection {
        binding: binding.clone(),
        entry: Entry {
            order,
            outcome,
            changed_paths,
            facts,
        },
    })
}

fn utc(time: SystemTime) -> Result<String> {
    // The formatter expects a post-epoch instant with a four-digit year.
    let elapsed = time
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(|_| corrupt())?;
    if elapsed.as_secs() >= 253_402_300_800 {
        return Err(corrupt());
    }
    serde_rfc3339::format(&time).map_err(|_| corrupt())
}

fn render_note(order: &Order, outcome: Outcome, changed_paths: u64) -> Result<String> {
    let at = utc(order.completed_at)?;
    let id = &order.id;
    let result = outcome.label();
    let delivery = match outcome {
        Outcome::Committed => "I recorded a local commit.",
        Outcome::Pushed => "I recorded that the change reached origin.",
    };
    let noun = if changed_paths == 1 { "path" } else { "paths" };
    Ok(format!(
        r#"---
type: "Publish record"
title: "Strict flow result {result}"
description: "{DESCRIPTION}"
status: "stable"
tags: ["publish", "{result}"]
generated: {{ by: "process:git-strata", at: "{at}" }}
sources:
  - id: "entry"
    resource: "urn:git-strata:memory:{id}"
x-strata-schema: 1
x-strata-changed-paths: {changed_paths}
---

# Outcome

{delivery} It affected {changed_paths} {noun}.
Deployment is unknown.
"#
    ))
}

fn render_indexes(entries: &[Entry]) -> Result<[String; 3]> {
    let mut indexes = [
        String::from(
            r#"---
okf_version: "0.3"
title: "Strict flow results"
description: "I record verified local commits and pushes for this repository."
---

# Strict flow results

"#,
        ),
        String::from("# Publish records\n\n"),
        String::from("# Sources\n\n"),
    ];
    for entry in entries {
        let at = utc(entry.order.completed_at)?;
        let id = &entry.order.id;
        let result = entry.outcome.label();
        for (index, prefix) in indexes.iter_mut().zip(["wiki/sources/", "sources/", ""]) {
            writeln!(
                index,
                "* [{at} · Strict flow result {result}]({prefix}{id}.md) - {DESCRIPTION}"
            )
            .expect("writing to a String");
        }
    }
    Ok(indexes)
}

/// A closed, byte-exact edition. Keys are relative to bundle/. The revision
/// is also the complete CURRENT payload, with no line terminator.
#[derive(Debug)]
pub struct Edition {
    pub(super) binding: Binding,
    pub(super) entries: Vec<Entry>,
    pub(super) evicted_through: Option<Order>,
    bundle: BTreeMap<String, Vec<u8>>,
    manifest: Vec<u8>,
    revision: String,
    bytes: u64,
}

impl Edition {
    pub fn bundle(&self) -> &BTreeMap<String, Vec<u8>> {
        &self.bundle
    }

    pub fn manifest(&self) -> &[u8] {
        &self.manifest
    }

    pub fn revision(&self) -> &str {
        &self.revision
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }
}

#[derive(Serialize)]
struct FileInfo {
    bytes: u64,
    hash: String,
}

#[derive(Serialize, Deserialize)]
struct Manifest {
    schema: u64,
    repo_key: String,
    guard: BlobId,
    evicted_through: Option<Order>,
    entries: Vec<Entry>,
    // Never use a supplied file name, size or hash. Regenerate the entire
    // map and compare canonical bytes, including any extra or duplicate keys.
    #[serde(skip_deserializing)]
    files: BTreeMap<String, FileInfo>,
}

fn guard(binding: &Binding) -> Result<BlobId> {
    let dir = &binding.guard;
    let birth = dir
        .birth
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(|_| identity())?;
    Ok(digest(&[
        b"memory.guard.v1",
        &dir.volume,
        &dir.file_id.to_be_bytes(),
        &birth.as_secs().to_be_bytes(),
        &birth.subsec_nanos().to_be_bytes(),
    ]))
}

pub(super) fn render(
    binding: &Binding,
    entries: Vec<Entry>,
    evicted_through: Option<Order>,
) -> Result<Edition> {
    let indexes = render_indexes(&entries)?;
    let mut bundle = BTreeMap::new();
    let mut note_bytes = Vec::with_capacity(entries.len());
    for entry in &entries {
        let path = format!("wiki/sources/{}.md", entry.order.id);
        let note = render_note(&entry.order, entry.outcome, entry.changed_paths)?;
        note_bytes.push(note.len() as u64);
        bundle.insert(path, note.into_bytes());
    }
    let index_bytes = indexes.each_ref().map(|index| index.len() as u64);
    bundle.extend(
        INDEXES
            .into_iter()
            .zip(indexes)
            .map(|(path, index)| (path.to_owned(), index.into_bytes())),
    );
    let files = bundle
        .iter()
        .map(|(path, bytes)| {
            (
                path.clone(),
                FileInfo {
                    bytes: bytes.len() as u64,
                    hash: content_hash(bytes),
                },
            )
        })
        .collect();
    let data = Manifest {
        schema: SCHEMA,
        repo_key: binding.key().to_owned(),
        guard: guard(binding)?,
        evicted_through,
        entries,
        files,
    };
    let manifest = serde_json::to_vec(&data).map_err(|_| corrupt())?;
    let revision = content_hash(&manifest);
    let bytes = retention::measure(
        note_bytes,
        index_bytes,
        manifest.len() as u64,
        revision.len() as u64,
    )?;
    Ok(Edition {
        binding: binding.clone(),
        entries: data.entries,
        evicted_through: data.evicted_through,
        bundle,
        manifest,
        revision,
        bytes,
    })
}

/// Verify a snapshot without following links, parsing Markdown or consulting
/// live evidence. The caller supplies the complete set of bundle files.
pub fn validate(
    binding: &Binding,
    current: &[u8],
    manifest: &[u8],
    bundle: &BTreeMap<String, Vec<u8>>,
) -> Result<Edition> {
    if manifest.len() as u64 > retention::MAX_METADATA_BYTES
        || current != content_hash(manifest).as_bytes()
    {
        return Err(corrupt());
    }
    #[derive(Deserialize)]
    struct Version {
        schema: u64,
    }
    let version: Version = serde_json::from_slice(manifest).map_err(|_| corrupt())?;
    if version.schema != SCHEMA {
        return Err(
            StrataError::new(Code::Unsupported, "unsupported project memory format")
                .with_detail(json!({"reason":"memory_schema"})),
        );
    }
    let data: Manifest = serde_json::from_slice(manifest).map_err(|_| corrupt())?;
    if data.repo_key != binding.key() || data.guard != guard(binding)? {
        return Err(identity());
    }
    if let Some(boundary) = &data.evicted_through {
        utc(boundary.completed_at)?;
    }
    retention::check_order(&data.entries, data.evicted_through.as_ref())?;
    let expected = render(binding, data.entries, data.evicted_through)?;
    if expected.bytes > retention::MAX_BYTES
        || expected.manifest != manifest
        || &expected.bundle != bundle
    {
        return Err(corrupt());
    }
    Ok(expected)
}

pub(super) fn corrupt() -> StrataError {
    StrataError::new(Code::Corrupt, "invalid project memory edition")
        .with_detail(json!({"reason":"memory_manifest"}))
}

pub(super) fn identity() -> StrataError {
    StrataError::new(Code::Drift, "project memory binding changed")
        .with_detail(json!({"reason":"memory_identity"}))
}

#[cfg(test)]
pub(super) mod fixtures {
    use std::time::Duration;

    use super::*;
    use crate::memory::DirectoryGuard;

    pub fn binding() -> Binding {
        Binding {
            key: "a".repeat(64),
            guard: DirectoryGuard {
                volume: [3; 16],
                file_id: 42,
                birth: SystemTime::UNIX_EPOCH + Duration::new(123, 456),
            },
        }
    }

    pub fn repo() -> PlanRepo {
        serde_json::from_value(json!({
            "repo": "api", "batches": [],
            "target": {"branch":"main", "base":"1".repeat(40), "base_tree":"d".repeat(40), "origin":"2".repeat(40)},
            "tree":"c".repeat(40),
            "diff":[{"path":"a"}, {"path":"b"}, {"path":"c"}],
            "message":{"source":"flag","text":"example"}, "rules":{}
        })).unwrap()
    }

    pub struct Source {
        run: RunId,
        plan: PlanId,
        inputs: BlobId,
        commit: CommitOid,
    }

    impl Source {
        pub fn example() -> Self {
            Self {
                run: "r-abcdefghij".to_owned().try_into().unwrap(),
                plan: "plan-abcdefgh".to_owned().try_into().unwrap(),
                inputs: "b".repeat(64).try_into().unwrap(),
                commit: "e".repeat(40).try_into().unwrap(),
            }
        }

        pub fn evidence(&self) -> Evidence<'_> {
            Evidence {
                run: &self.run,
                plan: &self.plan,
                round: 2,
                scope: "delivery",
                inputs: &self.inputs,
                commit: &self.commit,
                outcome: Outcome::Pushed,
                completed_at: serde_rfc3339::parse("2026-12-29T12:00:00Z").unwrap(),
            }
        }
    }

    pub fn sample(n: u16, seconds: u64) -> Projection {
        let letter = |i| char::from(b'a' + (i % 26u16) as u8);
        let plan = format!("plan-aaaaaa{}{}", letter(n / 26), letter(n));
        let source = Source::example();
        let evidence = Evidence {
            plan: &PlanId::try_from(plan).unwrap(),
            completed_at: SystemTime::UNIX_EPOCH + Duration::from_secs(seconds),
            ..source.evidence()
        };
        project(&binding(), &repo(), &evidence).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::{Source, binding, repo, sample};
    use super::*;
    use strata_types::{PlanSibling, RepoName, SessionId};

    const NOTE: &str =
        "wiki/sources/ddc9923f986675c6a2bb61614b01d72d9830497063901130ad276a2fdcaf1b75.md";
    const MANIFEST: &[u8] = include_bytes!("../../tests/fixtures/memory/manifest.json");
    const CURRENT: &[u8] = include_bytes!("../../tests/fixtures/memory/CURRENT");

    fn edition(projection: Projection) -> Edition {
        retention::insert(None, projection).unwrap().unwrap()
    }

    fn golden() -> Edition {
        edition(project(&binding(), &repo(), &Source::example().evidence()).unwrap())
    }

    #[test]
    fn one_note_three_indexes_manifest_and_pointer_are_byte_exact() {
        let expected = BTreeMap::from([
            (INDEXES[0].to_owned(), include_bytes!("../../tests/fixtures/memory/bundle/index.md").to_vec()),
            (INDEXES[1].to_owned(), include_bytes!("../../tests/fixtures/memory/bundle/wiki/index.md").to_vec()),
            (INDEXES[2].to_owned(), include_bytes!("../../tests/fixtures/memory/bundle/wiki/sources/index.md").to_vec()),
            (NOTE.to_owned(), include_bytes!("../../tests/fixtures/memory/bundle/wiki/sources/ddc9923f986675c6a2bb61614b01d72d9830497063901130ad276a2fdcaf1b75.md").to_vec()),
        ]);
        let result = golden();
        assert_eq!(result.bundle(), &expected);
        assert_eq!(result.manifest(), MANIFEST);
        assert_eq!(result.revision().as_bytes(), CURRENT);
        assert_eq!(result.bytes(), 2264);
        let verified = validate(&binding(), CURRENT, MANIFEST, &expected).unwrap();
        assert_eq!(verified.bytes(), result.bytes());
    }

    #[test]
    fn excluded_fields_cannot_change_even_the_private_manifest() {
        let mut repo = repo();
        repo.repo = RepoName::try_from("private-name".to_owned()).unwrap();
        repo.target.branch = "branch\n---\nextra: \"injected\"".into();
        repo.target.base = CommitOid::try_from("3".repeat(40)).unwrap();
        repo.target.origin = CommitOid::try_from("4".repeat(40)).unwrap();
        repo.message.text = Some("message\n# Replace this note\n[link](../outside)".into());
        repo.message.source = "checkpoint-summary".into();
        repo.diff[0].path = "file\n---\nstatus: obsolete".into();
        repo.diff[1].path = "../../secret".into();
        repo.diff[2].path = "private-code-🦀".into();
        repo.siblings.push(PlanSibling {
            repo: RepoName::try_from("hidden-sibling".to_owned()).unwrap(),
            session: Some(SessionId::try_from("s-zzzzzzzz".to_owned()).unwrap()),
            base: strata_types::BaseGen {
                repo: RepoName::try_from("hidden-sibling".to_owned()).unwrap(),
                tree: "5".repeat(40).try_into().unwrap(),
                deps: "6".repeat(64).try_into().unwrap(),
            },
        });
        for key in [
            "agent",
            "ticket",
            "person",
            "summary",
            "prompt",
            "finding",
            "test",
            "rounds",
            "seed",
            "credential",
            "webhook",
            "token",
            "output",
            "artifact",
            "log",
            "code",
            "environment",
            "remote",
            "totals",
        ] {
            repo.rules.insert(
                key.to_owned(),
                json!(format!("marker-{key}\n---\n[bad](file:///outside)")),
            );
        }
        let result = edition(project(&binding(), &repo, &Source::example().evidence()).unwrap());
        assert_eq!(result.bundle(), golden().bundle());
        assert_eq!(result.manifest(), MANIFEST);
        assert_eq!(result.revision().as_bytes(), CURRENT);
    }

    #[test]
    fn repo_specific_ids_and_a_local_commit_do_not_claim_a_push() {
        let mut repo = repo();
        repo.diff.truncate(1);
        let source = Source::example();
        let evidence = Evidence {
            outcome: Outcome::Committed,
            ..source.evidence()
        };
        let first = project(&binding(), &repo, &evidence).unwrap();
        let mut other = binding();
        other.key = "f".repeat(64);
        let second = project(&other, &repo, &evidence).unwrap();
        assert_ne!(first.entry.order.id, second.entry.order.id);
        assert_ne!(first.entry.facts, second.entry.facts);
        let path = format!("wiki/sources/{}.md", first.entry.order.id);
        let local = edition(first);
        let text = std::str::from_utf8(&local.bundle()[&path]).unwrap();
        assert!(text.contains("I recorded a local commit. It affected 1 path."));
        assert!(text.contains("Deployment is unknown."));
        for file in local.bundle().values() {
            let text = std::str::from_utf8(file).unwrap();
            assert!(text.contains("Strict flow result committed"));
            assert!(!text.contains("reached origin"));
        }
    }

    #[test]
    fn a_second_run_or_changed_private_fact_conflicts_even_for_identical_notes() {
        let source = Source::example();
        let evidence = source.evidence();
        let original = golden();
        let candidate = repo();
        let conflict = |repo: &PlanRepo, facts: &Evidence<'_>| {
            let other = project(&binding(), repo, facts).unwrap();
            assert_eq!(other.entry.order, original.entries[0].order);
            assert_ne!(other.entry.facts, original.entries[0].facts);
            assert_eq!(edition(other.clone()).bundle(), original.bundle());
            let error = retention::insert(Some(&original), other).unwrap_err();
            assert_eq!(error.detail.unwrap()["reason"], "memory_duplicate");
            assert_eq!(original.manifest(), MANIFEST);
        };
        conflict(
            &candidate,
            &Evidence {
                run: &"r-zzzzzzzzzz".to_owned().try_into().unwrap(),
                ..evidence
            },
        );
        conflict(
            &candidate,
            &Evidence {
                round: 3,
                ..evidence
            },
        );
        conflict(
            &candidate,
            &Evidence {
                scope: "other",
                ..evidence
            },
        );
        conflict(
            &candidate,
            &Evidence {
                inputs: &"4".repeat(64).try_into().unwrap(),
                ..evidence
            },
        );
        conflict(
            &candidate,
            &Evidence {
                commit: &"6".repeat(40).try_into().unwrap(),
                ..evidence
            },
        );
        let mut changed = repo();
        changed.target.base_tree = "7".repeat(40).try_into().unwrap();
        conflict(&changed, &evidence);
        let mut changed = repo();
        changed.tree = "8".repeat(40).try_into().unwrap();
        conflict(&changed, &evidence);
    }

    #[test]
    fn fractional_completion_is_ordered_by_instant_and_kept_through_validation() {
        let source = Source::example();
        let later = Evidence {
            plan: &"plan-zyxwvuts".to_owned().try_into().unwrap(),
            completed_at: serde_rfc3339::parse("2026-12-29T12:00:00.000000001Z").unwrap(),
            ..source.evidence()
        };
        let result = retention::insert(
            Some(&golden()),
            project(&binding(), &repo(), &later).unwrap(),
        )
        .unwrap()
        .unwrap();
        let checked = validate(
            &binding(),
            result.revision().as_bytes(),
            result.manifest(),
            result.bundle(),
        )
        .unwrap();
        assert_eq!(checked.entries[0].order.completed_at, later.completed_at);
        assert_eq!(
            checked.entries[1].order.completed_at,
            source.evidence().completed_at
        );
    }

    #[test]
    fn every_index_links_every_note_directly_and_in_order() {
        let older = edition(sample(1, 2));
        let both = retention::insert(Some(&older), sample(2, 3))
            .unwrap()
            .unwrap();
        for (name, prefix) in INDEXES.into_iter().zip(["wiki/sources/", "sources/", ""]) {
            let index = std::str::from_utf8(&both.bundle()[name]).unwrap();
            assert_eq!(index.starts_with("---\n"), name == "index.md");
            let links: Vec<_> = index
                .lines()
                .filter_map(|line| line.split_once("]("))
                .map(|(_, tail)| tail.split_once(')').unwrap().0)
                .collect();
            assert_eq!(
                links,
                both.entries
                    .iter()
                    .map(|e| format!("{prefix}{}.md", e.order.id))
                    .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn validate_rejects_any_missing_extra_or_changed_file_including_forged_hashes() {
        let result = golden();
        let check = |files: &BTreeMap<String, Vec<u8>>| {
            validate(&binding(), CURRENT, MANIFEST, files).unwrap_err()
        };
        for name in result.bundle().keys() {
            let mut files = result.bundle().clone();
            files.remove(name);
            assert_eq!(check(&files), corrupt());
            let mut files = result.bundle().clone();
            let original = &result.bundle()[name];
            let changed = files.get_mut(name).unwrap();
            changed[0] = b'!';
            let forged = std::str::from_utf8(MANIFEST)
                .unwrap()
                .replace(&content_hash(original), &content_hash(changed));
            assert_eq!(check(&files), corrupt());
            assert_eq!(
                validate(
                    &binding(),
                    content_hash(forged.as_bytes()).as_bytes(),
                    forged.as_bytes(),
                    &files
                )
                .unwrap_err(),
                corrupt()
            );
        }
        let mut files = result.bundle().clone();
        files.insert("../extra.md".into(), vec![0xff]);
        assert_eq!(check(&files), corrupt());
    }

    #[test]
    fn validate_checks_each_binding_component_and_pointer() {
        let result = golden();
        let mut changed = [binding(), binding(), binding(), binding()];
        changed[0].key = "b".repeat(64);
        changed[1].guard.volume[0] += 1;
        changed[2].guard.file_id += 1;
        changed[3].guard.birth += std::time::Duration::from_nanos(1);
        for other in changed {
            assert_eq!(
                validate(&other, CURRENT, MANIFEST, result.bundle()).unwrap_err(),
                identity()
            );
        }
        let extra = [CURRENT, b"\n"].concat();
        assert_eq!(
            validate(&binding(), &extra, MANIFEST, result.bundle()).unwrap_err(),
            corrupt()
        );
        assert_eq!(
            validate(&binding(), &[b'0'; 64], MANIFEST, result.bundle()).unwrap_err(),
            corrupt()
        );
    }

    #[test]
    fn validate_rejects_noncanonical_and_unsafe_metadata_without_echoing_it() {
        let result = golden();
        let raw = std::str::from_utf8(MANIFEST).unwrap();
        let check = |text: &str| {
            validate(
                &binding(),
                content_hash(text.as_bytes()).as_bytes(),
                text.as_bytes(),
                result.bundle(),
            )
            .unwrap_err()
        };
        let unknown = check(r#"{"schema":2,"future":"sensitive"}"#);
        assert_eq!(unknown.code, Code::Unsupported);
        assert_eq!(unknown.detail.unwrap()["reason"], "memory_schema");
        for altered in [
            format!("{raw}\n"),
            raw.replacen('{', r#"{"other":"sensitive","#, 1),
            raw.replacen('{', r#"{"schema":1,"#, 1),
            raw.replace(r#""id":"dd"#, r#""id":"DD"#),
            raw.replace(r#""id":"dd"#, r#""id":"../"#),
            raw.replace("1798545600", "18446744073709551615"),
            raw.replace("1798545600", "253402300800"),
            raw.replace("pushed", "sensitive"),
            raw.replace(r#""bytes":513"#, r#""bytes":514"#),
            raw.replace(r#""bytes":513"#, r#""bytes":513,"bytes":513"#),
        ] {
            assert_ne!(altered, raw);
            assert_eq!(check(&altered), corrupt());
        }
    }
}
