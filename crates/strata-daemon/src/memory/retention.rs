//! Pure, per-repository window selection. A failed calculation leaves the
//! caller's verified edition intact.

use std::collections::BTreeSet;

use serde_json::json;
use strata_types::{Code, StrataError};

use super::format::{Edition, Entry, Order, Projection, corrupt, identity, render};
use crate::Result;

pub const MAX_ENTRIES: usize = 256;
pub const MAX_BYTES: u64 = 256 * 1024 * 1024;
pub const MAX_NOTE_BYTES: u64 = 4 * 1024;
pub const MAX_METADATA_BYTES: u64 = 1024 * 1024;

fn too_large() -> StrataError {
    StrataError::new(Code::TooLarge, "project memory size limit exceeded")
        .with_detail(json!({"reason":"memory_read_limit"}))
}

fn conflict() -> StrataError {
    StrataError::new(Code::Corrupt, "conflicting project memory facts")
        .with_detail(json!({"reason":"memory_duplicate"}))
}

/// Count serialized bytes only. In particular the manifest does not need
/// to describe its own size, and no filesystem allocation units enter here.
pub(super) fn measure(
    notes: impl IntoIterator<Item = u64>,
    indexes: [u64; 3],
    manifest: u64,
    pointer: u64,
) -> Result<u64> {
    let metadata = indexes
        .into_iter()
        .try_fold(manifest, u64::checked_add)
        .ok_or_else(too_large)?;
    if metadata > MAX_METADATA_BYTES {
        return Err(too_large());
    }
    let start = metadata.checked_add(pointer).ok_or_else(too_large)?;
    notes.into_iter().try_fold(start, |total, size| {
        if size > MAX_NOTE_BYTES {
            return Err(too_large());
        }
        total.checked_add(size).ok_or_else(too_large)
    })
}

pub(super) fn check_order(entries: &[Entry], boundary: Option<&Order>) -> Result<()> {
    if entries.is_empty() || entries.len() > MAX_ENTRIES {
        return Err(corrupt());
    }
    let mut ids = BTreeSet::new();
    let mut previous = boundary;
    for entry in entries.iter().rev() {
        if previous.is_some_and(|order| entry.order <= *order)
            || boundary.is_some_and(|order| order.id == entry.order.id)
            || !ids.insert(&entry.order.id)
        {
            return Err(corrupt());
        }
        previous = Some(&entry.order);
    }
    Ok(())
}

/// None means that an exact duplicate or an observation outside the
/// retained window needs no publication. Never refresh a retained entry.
pub fn insert(current: Option<&Edition>, next: Projection) -> Result<Option<Edition>> {
    insert_with_limit(current, next, MAX_BYTES)
}

fn insert_with_limit(
    current: Option<&Edition>,
    next: Projection,
    max_bytes: u64,
) -> Result<Option<Edition>> {
    let Projection { binding, entry } = next;
    let Some(current) = current else {
        let first = render(&binding, vec![entry], None)?;
        if first.bytes() > max_bytes {
            return Err(too_large());
        }
        return Ok(Some(first));
    };
    if current.binding != binding {
        return Err(identity());
    }
    if let Some(old) = current
        .entries
        .iter()
        .find(|old| old.order.id == entry.order.id)
    {
        return if old == &entry {
            Ok(None)
        } else {
            Err(conflict())
        };
    }
    let mut boundary = current.evicted_through.clone();
    if let Some(through) = &boundary {
        if entry.order <= *through {
            return Ok(None);
        }
        if entry.order.id == through.id {
            return Err(conflict());
        }
    }
    // Check the new record in isolation before evicting anything.
    if render(&binding, vec![entry.clone()], boundary.clone())?.bytes() > max_bytes {
        return Err(too_large());
    }
    let mut entries = current.entries.clone();
    let position = entries.partition_point(|old| old.order > entry.order);
    entries.insert(position, entry);
    if entries.len() > MAX_ENTRIES {
        boundary = entries.pop().map(|old| old.order);
    }
    loop {
        // The last evicted tuple changes the size of the manifest. Rebuild
        // all three indexes and measure again after each eviction.
        let candidate = render(&binding, entries, boundary)?;
        if candidate.bytes() <= max_bytes {
            return Ok(Some(candidate));
        }
        entries = candidate.entries;
        if entries.len() == 1 {
            return Err(too_large());
        }
        boundary = entries.pop().map(|old| old.order);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::format::{
        fixtures::{binding, sample},
        validate,
    };

    fn append(current: Option<&Edition>, n: u16, at: u64) -> Edition {
        insert(current, sample(n, at)).unwrap().unwrap()
    }

    fn reopen(edition: &Edition) -> Edition {
        validate(
            &binding(),
            edition.revision().as_bytes(),
            edition.manifest(),
            edition.bundle(),
        )
        .unwrap()
    }

    fn actual_bytes(edition: &Edition) -> u64 {
        (edition.bundle().values().map(Vec::len).sum::<usize>()
            + edition.manifest().len()
            + edition.revision().len()) as u64
    }

    #[test]
    fn counts_255_256_and_257_replace_only_the_oldest_and_persist_the_boundary() {
        let mut current = append(None, 1, 1);
        for n in 2..=255 {
            current = append(Some(&current), n, n.into());
        }
        assert_eq!(current.entries.len(), 255);
        let full = append(Some(&current), 256, 256);
        assert_eq!(full.entries.len(), MAX_ENTRIES);
        assert!(full.evicted_through.is_none());
        assert_eq!(full.bytes(), actual_bytes(&full));
        let rotated = reopen(&append(Some(&full), 257, 257));
        assert_eq!(rotated.entries.len(), MAX_ENTRIES);
        assert_eq!(rotated.entries[0], sample(257, 257).entry);
        assert_eq!(rotated.entries[1..], full.entries[..255]);
        let first = sample(1, 1);
        assert_eq!(rotated.evicted_through.as_ref(), Some(&first.entry.order));
        assert_eq!(rotated.bundle().len(), 259);
        assert_eq!(rotated.bytes(), actual_bytes(&rotated));
        for bytes in rotated.bundle().values() {
            assert!(
                !std::str::from_utf8(bytes)
                    .unwrap()
                    .contains(first.entry.order.id.as_str())
            );
        }
        assert!(insert(Some(&rotated), first).unwrap().is_none());
        assert!(insert(Some(&rotated), sample(0, 0)).unwrap().is_none());
        assert_eq!(
            insert(Some(&rotated), sample(1, 999)).unwrap_err(),
            conflict()
        );
        let late = append(Some(&full), 0, 0);
        assert_eq!(late.bundle(), full.bundle());
        assert_eq!(late.evicted_through, Some(sample(0, 0).entry.order));
        assert_ne!(late.revision(), full.revision());
    }

    #[test]
    fn exact_bytes_fit_one_more_byte_evicts_and_the_boundary_is_counted() {
        let first = append(None, 1, 10);
        let both = append(Some(&first), 2, 20);
        let bytes = actual_bytes(&both);
        let at_limit = insert_with_limit(Some(&first), sample(2, 20), bytes)
            .unwrap()
            .unwrap();
        assert_eq!(at_limit.revision(), both.revision());
        let one_over = insert_with_limit(Some(&first), sample(2, 20), bytes - 1)
            .unwrap()
            .unwrap();
        assert_eq!(one_over.entries, [sample(2, 20).entry]);
        assert_eq!(one_over.evicted_through, Some(sample(1, 10).entry.order));
        assert_eq!(one_over.bytes(), actual_bytes(&one_over));
        assert!(one_over.bytes() > append(None, 2, 20).bytes());
        assert!(one_over.bytes() < bytes);
        assert_eq!(reopen(&one_over).bytes(), one_over.bytes());
    }

    #[test]
    fn several_evictions_remeasure_every_file_and_only_retain_the_greatest_evicted_tuple() {
        let mut current = append(None, 1, 1);
        for n in 2..=6 {
            current = append(Some(&current), n, n.into());
        }
        // Leave exactly enough bytes for the newest two plus the watermark.
        let expected = render(
            &binding(),
            vec![sample(7, 7).entry, sample(6, 6).entry],
            Some(sample(5, 5).entry.order),
        )
        .unwrap();
        let limit = actual_bytes(&expected);
        let reduced = insert_with_limit(Some(&current), sample(7, 7), limit)
            .unwrap()
            .unwrap();
        assert_eq!(reduced.bytes(), limit);
        assert_eq!(reduced.revision(), expected.revision());
        let after_restart = reopen(&reduced);
        for n in 1..=5 {
            assert!(
                insert(Some(&after_restart), sample(n, n.into()))
                    .unwrap()
                    .is_none()
            );
        }
        let smaller = insert_with_limit(Some(&current), sample(7, 7), limit - 1)
            .unwrap()
            .unwrap();
        assert_eq!(smaller.entries, [sample(7, 7).entry]);
        assert_eq!(smaller.evicted_through, Some(sample(6, 6).entry.order));
    }

    #[test]
    fn late_and_tied_observations_have_one_order_independent_of_arrival() {
        let a = append(None, 1, 40);
        let b = append(Some(&a), 2, 10);
        let c = append(Some(&b), 3, 40);
        let d = append(Some(&c), 4, 20);
        let first = append(None, 3, 40);
        let second = append(Some(&first), 4, 20);
        let third = append(Some(&second), 2, 10);
        let last = append(Some(&third), 1, 40);
        assert_eq!(last.revision(), d.revision());
        assert!(last.entries[0].order.id > last.entries[1].order.id);
        assert_eq!(last.entries[2], sample(4, 20).entry);
        assert_eq!(last.entries[3], sample(2, 10).entry);
    }

    #[test]
    fn equal_time_boundary_compares_the_full_id_even_after_restart() {
        let mut tied = [sample(1, 8), sample(2, 8), sample(3, 8), sample(4, 8)];
        tied.sort_by_key(|p| p.entry.order.clone());
        let [lowest, boundary, above, highest] = tied;
        let current = reopen(
            &render(
                &binding(),
                vec![highest.entry.clone()],
                Some(boundary.entry.order.clone()),
            )
            .unwrap(),
        );
        assert!(insert(Some(&current), lowest).unwrap().is_none());
        assert!(insert(Some(&current), boundary).unwrap().is_none());
        let new = insert(Some(&current), above.clone()).unwrap().unwrap();
        assert_eq!(new.entries, [highest.entry, above.entry]);
        assert_eq!(new.evicted_through, current.evicted_through);
    }

    #[test]
    fn duplicate_is_a_no_op_and_conflicts_or_wrong_bindings_leave_history_unchanged() {
        let first = append(None, 1, 10);
        let snapshot = first.manifest().to_vec();
        assert!(insert(Some(&first), sample(1, 10)).unwrap().is_none());
        assert_eq!(insert(Some(&first), sample(1, 11)).unwrap_err(), conflict());
        let mut replacement = sample(1, 10);
        replacement.binding.guard.file_id += 1;
        assert_eq!(insert(Some(&first), replacement).unwrap_err(), identity());
        let mut unrelated = sample(2, 20);
        unrelated.binding.key = "f".repeat(64);
        assert_eq!(insert(Some(&first), unrelated).unwrap_err(), identity());
        assert_eq!(first.manifest(), snapshot);
        assert_eq!(reopen(&first).entries, [sample(1, 10).entry]);
    }

    #[test]
    fn impossible_projection_cannot_displace_existing_notes() {
        let first = append(None, 1, 1);
        let limit = first.bytes() - 1;
        assert_eq!(
            insert_with_limit(None, sample(2, 2), limit).unwrap_err(),
            too_large()
        );
        assert_eq!(
            insert_with_limit(Some(&first), sample(2, 2), limit).unwrap_err(),
            too_large()
        );
        assert_eq!(reopen(&first).entries, [sample(1, 1).entry]);
    }

    #[test]
    fn checked_size_arithmetic_and_per_file_limits_are_inclusive() {
        assert_eq!(MAX_BYTES, 268_435_456);
        assert_eq!(
            measure([4096], [1, 2, 3], 1_048_570, 64).unwrap(),
            1_048_576 + 4096 + 64
        );
        assert_eq!(measure([4097], [0; 3], 0, 64).unwrap_err(), too_large());
        assert_eq!(
            measure([], [1, 2, 3], 1_048_571, 64).unwrap_err(),
            too_large()
        );
        assert_eq!(
            measure([], [1, 0, 0], u64::MAX, 64).unwrap_err(),
            too_large()
        );
        assert_eq!(measure([], [0; 3], 1, u64::MAX).unwrap_err(), too_large());
        assert_eq!(measure([1], [0; 3], 0, u64::MAX).unwrap_err(), too_large());
    }

    #[test]
    fn even_matching_bytes_cannot_admit_an_invalid_window() {
        let older = sample(1, 10).entry;
        let newer = sample(2, 20).entry;
        let reject = |entries, boundary| {
            let bad = render(&binding(), entries, boundary).unwrap();
            let error = validate(
                &binding(),
                bad.revision().as_bytes(),
                bad.manifest(),
                bad.bundle(),
            )
            .unwrap_err();
            assert_eq!(error, corrupt());
        };
        reject(vec![], None);
        reject(vec![older.clone(), newer.clone()], None);
        reject(vec![newer.clone(), newer.clone()], None);
        reject(vec![newer.clone(), sample(2, 10).entry], None);
        reject(vec![older.clone()], Some(newer.order.clone()));
        reject(vec![older.clone()], Some(older.order));
        reject(vec![newer], Some(sample(2, 10).entry.order));
        reject(
            (0..=256).rev().map(|n| sample(n, n.into()).entry).collect(),
            None,
        );
    }
}
