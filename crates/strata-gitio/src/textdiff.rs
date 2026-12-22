//! Two-way line diff for showing a change: unified hunks over the Myers
//! search `merge3` uses. The work is bounded, so one hostile pair of files
//! cannot hold the caller's thread.

use std::collections::HashMap;

use crate::merge::{Change, diff_within, intern, split_lines};

/// Unchanged lines shown on each side of a change.
pub const DIFF_CONTEXT: usize = 3;
/// The most lines, both sides together, [`line_diff`] takes on. Its tables
/// grow with the number of lines, however short they are.
pub const DIFF_MAX_LINES: usize = 400_000;

/// One hunk of a unified diff. The numbers are those of its `@@` header:
/// 1-based, and an empty side names the line before it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineHunk {
    pub old_start: usize,
    pub old_lines: usize,
    pub new_start: usize,
    pub new_lines: usize,
    /// The body: each line behind ` `, `-` or `+`, as `git diff` prints it.
    pub text: Vec<u8>,
}

/// The whole change between two texts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LineDiff {
    pub hunks: Vec<LineHunk>,
    pub added: usize,
    pub removed: usize,
}

/// The change from `old` to `new`. `None`: together they have more than
/// [`DIFF_MAX_LINES`] lines, or the search needs more than `steps` steps.
/// The steps used are taken off `steps`, so several diffs can share a budget.
pub fn line_diff(old: &[u8], new: &[u8], steps: &mut u64) -> Option<LineDiff> {
    let newlines = |b: &[u8]| b.iter().filter(|&&c| c == b'\n').count();
    if newlines(old) + newlines(new) > DIFF_MAX_LINES {
        return None;
    }
    let (a, b) = (split_lines(old), split_lines(new));
    let mut ids = HashMap::new();
    let (ai, bi) = (intern(&mut ids, &a), intern(&mut ids, &b));
    let script = diff_within(&ai, &bi, steps)?;
    let near = |x: &Change, y: &Change| y.i1 - (x.i1 + x.chg1) <= 2 * DIFF_CONTEXT;
    Some(LineDiff {
        hunks: script
            .chunk_by(near)
            .map(|group| hunk(group, &a, &b))
            .collect(),
        added: script.iter().map(|c| c.chg2).sum(),
        removed: script.iter().map(|c| c.chg1).sum(),
    })
}

/// The hunk around `group`, a non-empty run of changes close enough that
/// their context lines touch.
fn hunk(group: &[Change], a: &[&[u8]], b: &[&[u8]]) -> LineHunk {
    let (first, last) = (group[0], group[group.len() - 1]);
    let lead = first.i1.min(DIFF_CONTEXT);
    let (a0, b0) = (first.i1 - lead, first.i2 - lead);
    let a_end = last.i1 + last.chg1;
    let a1 = (a_end + DIFF_CONTEXT).min(a.len());
    let b1 = last.i2 + last.chg2 + (a1 - a_end);

    let mut text = Vec::new();
    let mut at = a0;
    for c in group {
        put(&mut text, b' ', &a[at..c.i1]);
        put(&mut text, b'-', &a[c.i1..c.i1 + c.chg1]);
        put(&mut text, b'+', &b[c.i2..c.i2 + c.chg2]);
        at = c.i1 + c.chg1;
    }
    put(&mut text, b' ', &a[at..a1]);

    let start = |at: usize, lines: usize| if lines == 0 { at } else { at + 1 };
    LineHunk {
        old_start: start(a0, a1 - a0),
        old_lines: a1 - a0,
        new_start: start(b0, b1 - b0),
        new_lines: b1 - b0,
        text,
    }
}

fn put(text: &mut Vec<u8>, sign: u8, lines: &[&[u8]]) {
    for line in lines {
        text.push(sign);
        text.extend_from_slice(line);
        if !line.ends_with(b"\n") {
            text.extend_from_slice(b"\n\\ No newline at end of file\n");
        }
    }
}
