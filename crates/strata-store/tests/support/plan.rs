//! Publish plans for the store tests, over the sessions of `support::snap`.
use std::collections::BTreeMap;

use serde_json::json;
use strata_store::{SessionRecord, Store};
use strata_types::*;

use super::snap::{checkpoint, name, oid};
use super::world::{rp, t};

pub fn plan_id(s: &str) -> PlanId {
    PlanId::try_from(format!("plan-{s}")).unwrap()
}

pub fn tree(c: char) -> TreeOid {
    TreeOid::try_from(c.to_string().repeat(40)).unwrap()
}

/// `app`'s part of a plan: `f`, edited in `seen`'s workspace.
pub fn app_repo(s: &Store, seen: &SessionRecord) -> PlanRepo {
    let app = name("app");
    let ws = &seen.manifest.repos[&app];
    let cp = checkpoint(s, seen, b"reviewed");
    PlanRepo {
        repo: app,
        batches: vec![PlanBatch {
            session: seen.manifest.id.clone(),
            checkpoint: cp,
            paths: vec![rp("f")],
            head: ws.head.clone(),
            base: ws.base.clone(),
            files: vec![PlanFile {
                path: rp("f"),
                kind: PlanFileKind::Modified,
                from: None,
                content: Some(PlanContent {
                    mode: 0o100644,
                    blob: BlobId::try_from("b".repeat(64)).unwrap(),
                }),
            }],
        }],
        target: PlanTarget {
            branch: "main".into(),
            base: oid('1'),
            base_tree: tree('2'),
            origin: oid('3'),
        },
        tree: tree('4'),
        diff: vec![PlanChange {
            path: "f".into(),
            old: Some(PlanObject {
                mode: 0o100644,
                oid: "5".repeat(40),
            }),
            new: Some(PlanObject {
                mode: 0o100755,
                oid: "6".repeat(40),
            }),
        }],
        message: PlanMessage {
            text: Some("ship it".into()),
            source: "flag".into(),
        },
        rules: BTreeMap::from([("publish.push".to_owned(), json!(true))]),
        validation: None,
        siblings: vec![PlanSibling {
            repo: name("lib"),
            session: Some(seen.manifest.id.clone()),
            base: seen.manifest.repos[&name("lib")].base.clone(),
        }],
    }
}

/// A plan of `repos` made at 100 s that may run until 200 s.
pub fn plan(id: &str, repos: Vec<PlanRepo>) -> PublishPlan {
    let PlanBatch {
        session,
        checkpoint,
        ..
    } = repos[0].batches[0].clone();
    PublishPlan {
        id: plan_id(id),
        created: t(100),
        expires: t(200),
        repos,
        landed: vec![PlanLanded {
            repo: name("app"),
            session,
            checkpoint,
            path: rp("g"),
            files: Vec::new(),
            publish: 7,
            commit: oid('8'),
            push: json!({ "kind": "Pushed" }),
        }],
    }
}
