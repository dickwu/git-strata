//! What changed from one text to another, line by line (gitio.md, "Line
//! changes").

use std::collections::HashMap;

use crate::merge::{diff, intern, is_binary, split_lines};

/// Two texts further apart than this many added and removed lines are not
/// compared: the diff takes time in proportion to the square of it.
const MAX_DISTANCE: usize = 20_000;

/// One run of lines that differs. Starts are 1-based line numbers; for an
/// empty side the start is the line after the insertion point.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineChange {
    pub old_start: usize,
    pub new_start: usize,
    pub old: Vec<u8>,
    pub new: Vec<u8>,
}

/// How many lines a change added and removed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LineCount {
    pub added: usize,
    pub removed: usize,
}

/// The runs of lines in which `new` differs from `old`, in file order.
/// `None`: one of them is not text, or they are too far apart.
pub fn line_changes(old: &[u8], new: &[u8]) -> Option<Vec<LineChange>> {
    let (a, b) = (split_lines(old), split_lines(new));
    let (ai, bi) = ids(old, new, &a, &b)?;
    distance(&ai, &bi, MAX_DISTANCE)?;
    let changes = diff(&ai, &bi).into_iter().map(|c| LineChange {
        old_start: c.i1 + 1,
        new_start: c.i2 + 1,
        old: a[c.i1..c.i1 + c.chg1].concat(),
        new: b[c.i2..c.i2 + c.chg2].concat(),
    });
    Some(changes.collect())
}

/// The lines [`line_changes`] adds and removes, without the lines. `None` for
/// the same reasons.
pub fn line_count(old: &[u8], new: &[u8]) -> Option<LineCount> {
    let (a, b) = (split_lines(old), split_lines(new));
    let (ai, bi) = ids(old, new, &a, &b)?;
    let d = distance(&ai, &bi, MAX_DISTANCE)?;
    // `d` is added + removed, and the lengths differ by added - removed.
    Some(LineCount {
        added: (d + b.len() - a.len()) / 2,
        removed: (d + a.len() - b.len()) / 2,
    })
}

/// Each line as a number, equal for equal lines. `None` when one is not text.
fn ids<'a>(old: &[u8], new: &[u8], a: &[&'a [u8]], b: &[&'a [u8]]) -> Option<(Vec<u32>, Vec<u32>)> {
    if is_binary(old) || is_binary(new) {
        return None;
    }
    let mut ids: HashMap<&[u8], u32> = HashMap::new();
    Some((intern(&mut ids, a), intern(&mut ids, b)))
}

/// The fewest lines to remove and add on the way from `a` to `b` (Myers,
/// forward only). `None`: more than `max`.
fn distance(a: &[u32], b: &[u32], max: usize) -> Option<usize> {
    let same = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let (a, b) = (&a[same..], &b[same..]);
    let same = a.iter().rev().zip(b.iter().rev());
    let same = same.take_while(|(x, y)| x == y).count();
    let (a, b) = (&a[..a.len() - same], &b[..b.len() - same]);
    let max = max.min(a.len() + b.len());
    if a.len().abs_diff(b.len()) > max {
        return None;
    }
    // far[mid + k]: how much of `a` the edits so far get through at most, when
    // they end with `k` more lines of `a` used than of `b`.
    let mid = max as isize + 1;
    let mut far = vec![0usize; 2 * max + 3];
    for d in 0..=max as isize {
        for k in (-d..=d).step_by(2) {
            let at = (mid + k) as usize;
            let mut x = if k == -d || (k != d && far[at - 1] < far[at + 1]) {
                far[at + 1]
            } else {
                far[at - 1] + 1
            };
            let mut y = (x as isize - k) as usize;
            while x < a.len() && y < b.len() && a[x] == b[y] {
                x += 1;
                y += 1;
            }
            far[at] = x;
            if x >= a.len() && y >= b.len() {
                return Some(d as usize);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(lines: &[u32]) -> Vec<u8> {
        lines
            .iter()
            .flat_map(|l| format!("{l}\n").into_bytes())
            .collect()
    }

    /// The count, the changes and the diff behind them say the same, and the
    /// changes make the one text into the other.
    #[test]
    fn count_and_changes_agree_on_random_texts() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for round in 0..400 {
            let kinds = 2 + round % 7;
            let old: Vec<u32> = (0..next(24)).map(|_| next(kinds) as u32).collect();
            let new: Vec<u32> = (0..next(24)).map(|_| next(kinds) as u32).collect();
            let (a, b) = (text(&old), text(&new));
            let changes = line_changes(&a, &b).unwrap();
            let lines = |t: &[u8]| split_lines(t).len();
            let count = LineCount {
                added: changes.iter().map(|c| lines(&c.new)).sum(),
                removed: changes.iter().map(|c| lines(&c.old)).sum(),
            };
            assert_eq!(line_count(&a, &b), Some(count), "{old:?} {new:?}");

            let mut made: Vec<u8> = Vec::new();
            let was = split_lines(&a);
            let mut at = 0;
            for c in &changes {
                made.extend(was[at..c.old_start - 1].concat());
                assert_eq!(split_lines(&made).len(), c.new_start - 1);
                made.extend(&c.new);
                at = c.old_start - 1 + lines(&c.old);
            }
            made.extend(was[at..].concat());
            assert_eq!(made, b, "{old:?} {new:?}");
        }
    }

    #[test]
    fn a_distance_above_the_limit_is_not_searched() {
        let (a, b) = ([1, 2, 3, 4], [1, 5, 6, 4]);
        assert_eq!(distance(&a, &b, 4), Some(4));
        assert_eq!(distance(&a, &b, 3), None);
        assert_eq!(distance(&[], &[1, 2, 3], 2), None);
        assert_eq!(distance(&a, &a, 0), Some(0));
        assert_eq!(distance(&[], &[], 0), Some(0));
    }
}
