//! `line_diff`: hunks that rebuild the new text, git's numbering and body
//! format, and the bound on the work.

use std::process::Command;

use strata_gitio::{DIFF_CONTEXT, DIFF_MAX_LINES, LineDiff, line_diff};

const PLENTY: u64 = 1_000_000;

fn diff(old: &str, new: &str) -> LineDiff {
    line_diff(old.as_bytes(), new.as_bytes(), &mut { PLENTY }).expect("within the budget")
}

fn numbered(n: usize) -> Vec<String> {
    (1..=n).map(|i| format!("line {i}\n")).collect()
}

/// `old` with every hunk applied by its own numbers.
fn applied(old: &[u8], d: &LineDiff) -> Vec<u8> {
    let lines: Vec<&[u8]> = old.split_inclusive(|&c| c == b'\n').collect();
    let mut out = Vec::new();
    let mut at = 0;
    for h in &d.hunks {
        let start = if h.old_lines == 0 {
            h.old_start
        } else {
            h.old_start - 1
        };
        out.extend(lines[at..start].concat());
        let (mut seen_old, mut seen_new) = (0, 0);
        for l in h.text.split_inclusive(|&c| c == b'\n') {
            match l[0] {
                b' ' => {
                    assert_eq!(&l[1..], lines[start + seen_old]);
                    out.extend_from_slice(&l[1..]);
                    (seen_old, seen_new) = (seen_old + 1, seen_new + 1);
                }
                b'-' => seen_old += 1,
                b'+' => {
                    out.extend_from_slice(&l[1..]);
                    seen_new += 1;
                }
                other => panic!("unexpected sign {other}"),
            }
        }
        assert_eq!((seen_old, seen_new), (h.old_lines, h.new_lines));
        at = start + h.old_lines;
    }
    out.extend(lines[at..].concat());
    out
}

#[test]
fn hunks_rebuild_the_new_text() {
    let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
    let mut rnd = |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    for _ in 0..500 {
        let old: Vec<String> = (0..rnd(60)).map(|_| format!("{}\n", rnd(20))).collect();
        let mut new = old.clone();
        for _ in 0..rnd(6) {
            let at = rnd(new.len() as u64 + 1) as usize;
            if rnd(2) == 0 || at == new.len() {
                new.insert(at, format!("new {}\n", rnd(5)));
            } else {
                new.remove(at);
            }
        }
        let (old, new) = (old.concat(), new.concat());
        let d = diff(&old, &new);
        assert_eq!(
            applied(old.as_bytes(), &d),
            new.as_bytes(),
            "{old:?} -> {new:?}"
        );
        assert_eq!(d.hunks.is_empty(), old == new);
    }
}

#[test]
fn an_edit_shows_its_context_and_gits_numbers() {
    let old = numbered(20);
    let mut new = old.clone();
    new[9] = "changed\n".into();
    let d = diff(&old.concat(), &new.concat());
    assert_eq!((d.added, d.removed), (1, 1));
    let h = &d.hunks[0];
    assert_eq!(
        (h.old_start, h.old_lines, h.new_start, h.new_lines),
        (7, 7, 7, 7)
    );
    assert_eq!(
        String::from_utf8_lossy(&h.text),
        " line 7\n line 8\n line 9\n-line 10\n+changed\n line 11\n line 12\n line 13\n"
    );
}

#[test]
fn changes_share_a_hunk_while_their_context_touches() {
    let old = numbered(40);
    let edited = |second: usize| {
        let mut new = old.clone();
        new[9] = "first\n".into();
        new[second] = "second\n".into();
        diff(&old.concat(), &new.concat()).hunks.len()
    };
    assert_eq!(edited(9 + 1 + 2 * DIFF_CONTEXT), 1);
    assert_eq!(edited(9 + 2 + 2 * DIFF_CONTEXT), 2);
}

#[test]
fn a_whole_file_added_or_removed_uses_the_empty_side_numbering() {
    let d = diff("", "a\nb\n");
    let h = &d.hunks[0];
    assert_eq!(
        (h.old_start, h.old_lines, h.new_start, h.new_lines),
        (0, 0, 1, 2)
    );
    assert_eq!(h.text, b"+a\n+b\n");
    let d = diff("a\nb\n", "");
    let h = &d.hunks[0];
    assert_eq!(
        (h.old_start, h.old_lines, h.new_start, h.new_lines),
        (1, 2, 0, 0)
    );
    assert_eq!(diff("same\n", "same\n"), LineDiff::default());
}

#[test]
fn a_missing_last_newline_is_marked() {
    let d = diff("a\nb\n", "a\nb");
    assert_eq!(
        String::from_utf8_lossy(&d.hunks[0].text),
        " a\n-b\n+b\n\\ No newline at end of file\n"
    );
}

/// The numbers and bodies together are a patch git takes.
#[test]
fn git_applies_the_hunks() {
    let dir = tempfile::tempdir().unwrap();
    let old = numbered(60);
    let mut new = old.clone();
    new.remove(50);
    new[30] = "changed\n".into();
    new.insert(3, "inserted\n".into());
    new.push("tail without newline".into());
    let (old, new) = (old.concat(), new.concat());
    let mut patch = b"--- a/f\n+++ b/f\n".to_vec();
    for h in diff(&old, &new).hunks {
        patch.extend(
            format!(
                "@@ -{},{} +{},{} @@\n",
                h.old_start, h.old_lines, h.new_start, h.new_lines
            )
            .into_bytes(),
        );
        patch.extend(h.text);
    }
    std::fs::write(dir.path().join("f"), &old).unwrap();
    std::fs::write(dir.path().join("p.patch"), &patch).unwrap();
    let out = Command::new("git")
        .args(["apply", "p.patch"])
        .current_dir(dir.path())
        .env("GIT_CEILING_DIRECTORIES", dir.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(std::fs::read_to_string(dir.path().join("f")).unwrap(), new);
}

#[test]
fn the_work_is_bounded_and_the_budget_is_shared() {
    let old: String = (0..2000).map(|i| format!("old {i}\n")).collect();
    let new: String = (0..2000).map(|i| format!("new {i}\n")).collect();
    let mut steps = 10_000;
    assert_eq!(line_diff(old.as_bytes(), new.as_bytes(), &mut steps), None);
    assert!(
        steps < 10_000,
        "a refused diff still costs what it searched"
    );

    let mut steps = PLENTY * 100;
    let d = line_diff(old.as_bytes(), new.as_bytes(), &mut steps).unwrap();
    assert_eq!((d.added, d.removed), (2000, 2000));
    assert!(steps < PLENTY * 100);

    // Adding or removing a whole file needs no search.
    assert!(line_diff(b"", new.as_bytes(), &mut 0).is_some());
}

#[test]
fn too_many_lines_are_refused_before_any_table_is_built() {
    let many = "\n".repeat(DIFF_MAX_LINES);
    assert!(line_diff(many.as_bytes(), b"", &mut { PLENTY }).is_some());
    assert_eq!(line_diff(many.as_bytes(), b"\n", &mut { PLENTY }), None);
}
