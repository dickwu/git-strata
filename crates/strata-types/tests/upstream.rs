use serde_json::json;
use strata_types::*;

#[test]
fn upstream_optional_fields_omit_and_round_trip() {
    let head = "a".repeat(40);
    let row: RepoUpstream = serde_json::from_value(json!({
        "following": true, "capped": false, "unchecked": true,
        "diverged": false, "base_head": head
    }))
    .unwrap();
    let value = serde_json::to_value(&row).unwrap();
    assert!(value.get("behind").is_none());
    for key in [
        "held_by_forks",
        "main",
        "deps",
        "auto",
        "unpublished",
        "fix",
        "commits",
        "base_only",
        "conflicts",
        "retained_generated",
        "conflicts_since",
        "conflicts_regenerable",
        "conflicts_escalation_new",
        "shared_paths",
        "shared_count",
        "overlap_paths",
        "overlap_count",
        "overlap_escalation_new",
    ] {
        assert!(value.get(key).is_none(), "{key}");
    }
    let mut row = row;
    row.held_by_forks = true;
    row.behind = Some(0);
    row.unpublished = Some(false);
    row.conflicts = vec![RepoPath::try_from("generated.json".to_string()).unwrap()];
    row.retained_generated = vec![RetainedGenerated {
        path: row.conflicts[0].clone(),
        pattern: "*.json".into(),
        target: row.base_head.clone(),
        retained_at: serde_rfc3339::parse("2026-12-14T16:15:22Z").unwrap(),
    }];
    row.conflicts_since = Some("2026-12-14T16:15:23Z".into());
    row.conflicts_regenerable = Some(true);
    row.conflicts_escalation_new = Some(false);
    row.shared_paths = ["a", "b"]
        .map(|p| RepoPath::try_from(p.to_string()).unwrap())
        .into();
    row.shared_count = Some(2);
    row.overlap_paths = vec![row.shared_paths[1].clone()];
    row.overlap_count = Some(1);
    row.overlap_escalation_new = Some(false);
    row.deps = Some(UpstreamDeps {
        proposal: ProposalId::try_from(75u64).unwrap(),
        mode: SyncDeps::Apply,
        state: "ready".into(),
        from: DepsSetId::try_from("a".repeat(64)).unwrap(),
        to: DepsSetId::try_from("b".repeat(64)).unwrap(),
        summary: None,
        error: None,
    });
    let upstream = Upstream {
        as_of_rm: None,
        as_of: None,
        clean: false,
        repos: [(RepoName::try_from("tool".to_string()).unwrap(), row)]
            .into_iter()
            .collect(),
    };
    let value = serde_json::to_value(&upstream).unwrap();
    assert!(value.get("as_of").is_none());
    assert_eq!(value["repos"]["tool"]["behind"], 0);
    assert_eq!(value["repos"]["tool"]["unpublished"], false);
    let kept = &value["repos"]["tool"]["retained_generated"][0];
    assert_eq!(kept["pattern"], "*.json");
    assert_eq!(kept["retained_at"], "2026-12-14T16:15:22Z");
    assert_eq!(
        value["repos"]["tool"]["conflicts"],
        json!(["generated.json"])
    );
    assert_eq!(value["repos"]["tool"]["conflicts_escalation_new"], false);
    assert_eq!(value["repos"]["tool"]["overlap_escalation_new"], false);
    assert_eq!(value["repos"]["tool"]["shared_paths"], json!(["a", "b"]));
    assert_eq!(value["repos"]["tool"]["overlap_paths"], json!(["b"]));
    assert_eq!(value["repos"]["tool"]["deps"]["mode"], "apply");
    assert_eq!(value["repos"]["tool"]["deps"]["proposal"], 75);
    assert!(value["repos"]["tool"]["deps"].get("summary").is_none());
    assert_eq!(serde_json::from_value::<Upstream>(value).unwrap(), upstream);
}
