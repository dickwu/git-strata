//! Seed files a scan passes over although `git status` would show them
//! (§5.1 X3).

mod common;

use common::*;
use strata_overlay::{reconcile_full, unignored_seeds};

fn passed_over(w: &World) -> Vec<String> {
    let found = unignored_seeds(&w.ws_ref(), &w.base).unwrap();
    found.iter().map(|p| p.as_str().to_owned()).collect()
}

fn in_overlay(w: &World) -> Vec<String> {
    let o = reconcile_full(&w.ws_ref(), &w.base).unwrap();
    o.entries
        .iter()
        .map(|e| e.path.as_str().to_owned())
        .collect()
}

#[test]
fn an_unignored_seed_file_is_in_no_overlay_and_is_named_here() {
    let w = World::with(|m| {
        default_tree(m);
        put(m, ".gitignore", b"/.env.local\n/.claude\n");
    });
    assert!(passed_over(&w).is_empty(), "there is none");
    for p in [".env", ".env.local", ".claude/settings.local.json"] {
        w.write(p, b"A=1\n");
    }
    assert_eq!(in_overlay(&w), Vec::<String>::new());
    assert_eq!(passed_over(&w), [".env"], "git ignores the other two");
}

/// Tracked in the base, in the base under another spelling, or in the index:
/// the overlay lists all three, so none is passed over.
#[test]
fn a_tracked_seed_file_is_left_to_the_overlay() {
    let w = World::with(|m| {
        default_tree(m);
        put(m, "CLAUDE.md", b"old\n");
        put(m, ".ENV", b"A=1\n");
    });
    w.write("CLAUDE.md", b"new\n");
    w.write(".ENV", b"A=2\n");
    w.write(".env.local", b"B=1\n");
    assert_eq!(passed_over(&w), [".env.local"]);
    w.git_ok(&w.ws, &["add", ".env.local"]);
    assert_eq!(in_overlay(&w), [".ENV", ".env.local", "CLAUDE.md"]);
    assert_eq!(passed_over(&w), Vec::<String>::new());
}
