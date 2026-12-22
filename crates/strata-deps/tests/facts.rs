//! `facts_of` (deps.md, "Facts for a snapshot"): `key_of` that also has an
//! answer when nobody can name the toolchain.

mod common;

use std::fs;

use common::*;
use strata_deps::{ensure, facts_of, key_of};
use strata_types::DepsFacts;

/// Right after a seal nothing has drifted: the facts of the tree are the
/// facts of the set, with deps and without any.
#[test]
fn the_facts_of_a_sealed_tree_are_those_of_its_set() {
    let mut fx = Fx::new();
    let tree = fx.tree("a");
    for deps_dirs in [rps(&["node_modules"]), vec![]] {
        fx.cfg.deps_dirs = deps_dirs;
        let ctx = fx.ctx();
        let (inputs_hash, id) = key_of(&ctx, &tree).unwrap();
        let facts = facts_of(&ctx, &tree).unwrap();
        assert_eq!(
            (facts.set.as_ref(), &facts.inputs_hash),
            (Some(&id), &inputs_hash)
        );
        assert_eq!(facts, DepsFacts::from(&ensure(&ctx, &tree).unwrap()));
    }
}

#[test]
fn a_toolchain_nobody_can_name_is_a_fact_and_not_an_error() {
    let fx = Fx::new();
    let tree = fx.tree("a");
    let before = facts_of(&fx.ctx(), &tree).unwrap();
    assert_eq!(before.toolchain.as_deref(), Some("bun 1.3.3"));
    fs::remove_file(fx.sb.bin.join("bun")).unwrap();
    key_of(&fx.ctx(), &tree).unwrap_err();
    let unknown = DepsFacts {
        set: None,
        toolchain: None,
        ..before
    };
    assert_eq!(facts_of(&fx.ctx(), &tree).unwrap(), unknown);
}

#[test]
fn changed_inputs_and_settings_name_another_set() {
    let mut fx = Fx::new();
    let tree = fx.tree("a");
    let before = facts_of(&fx.ctx(), &tree).unwrap();
    fs::write(tree.join("bun.lock"), b"lock v2\n").unwrap();
    let edited = facts_of(&fx.ctx(), &tree).unwrap();
    assert!(edited.inputs_hash != before.inputs_hash && edited.set != before.set);

    fx.cfg.deps_dirs = rps(&["node_modules", "public/pdfium"]);
    let configured = facts_of(&fx.ctx(), &tree).unwrap();
    assert_eq!(configured.inputs_hash, edited.inputs_hash);
    assert_ne!(configured.set, edited.set);
}
