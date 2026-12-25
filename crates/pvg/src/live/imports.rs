//! Distinct host imports can map the same guest page. The runtime tracks
//! ranges within one block, but can't see physical aliases across blocks.
use super::ram::PAGE;
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    rc::{Rc, Weak},
};

type Runs = Rc<Mapping>;

// A Retina scroll revisits dozens of scattered surfaces per packet.
// Grow on demand, up to 1 KiB of weak references per fragmented mapping.
const MAX_DISJOINT: usize = 128;

struct Mapping {
    runs: Box<[(u64, u64)]>,
    disjoint: RefCell<Vec<Weak<Mapping>>>,
}

// Scattered surfaces can bring the same thousands of alternating runs to
// every packet. Remember only proven, non-overlapping pairs. The page lists
// are immutable. A weak reference preserves identity without retaining the
// pages or mistaking a new object under the same guest ID for the old one.
fn aliases(left: &Runs, right: &Runs) -> bool {
    let (a, b) = if left.runs.len() <= right.runs.len() {
        (left, right)
    } else {
        (right, left)
    };
    if a.runs.len() < 16 {
        return overlaps(&a.runs, &b.runs);
    }
    let other = Rc::downgrade(b);
    let mut known = a.disjoint.borrow_mut();
    if known.iter().any(|old| old.ptr_eq(&other)) {
        return false;
    }
    if overlaps(&a.runs, &b.runs) {
        return true;
    }
    if known.len() == MAX_DISJOINT {
        known.retain(|old| old.strong_count() != 0);
        if known.len() == MAX_DISJOINT {
            known.remove(0);
        }
    }
    known.push(other);
    false
}

#[derive(Default)]
pub(super) struct Imports(BTreeMap<u32, Runs>);

impl Imports {
    pub fn insert(&mut self, id: u32, pages: &[u64]) {
        let mut sorted = pages.to_vec();
        sorted.sort_unstable();
        let mut runs: Vec<(u64, u64)> = Vec::new();
        for page in sorted {
            if let Some((_, end)) = runs.last_mut()
                && page == *end + PAGE
            {
                *end = page;
            } else {
                runs.push((page, page));
            }
        }
        self.0.insert(
            id,
            Rc::new(Mapping {
                runs: runs.into(),
                disjoint: RefCell::default(),
            }),
        );
    }

    pub fn inherit(&mut self, id: u32, source: u32) {
        if let Some(runs) = self.0.get(&source) {
            self.0.insert(id, runs.clone());
        }
    }

    pub fn remove(&mut self, id: u32) {
        self.0.remove(&id);
    }

    // Check the actual page about to be accessed on the CPU. A bundle
    // need not have a Vulkan import, and a view can outlive its parent.
    pub fn writer(&self, written: &BTreeSet<u32>, address: u64) -> Option<u32> {
        let page = address / PAGE * PAGE;
        written.iter().copied().find(|id| {
            let Some(runs) = self.0.get(id) else {
                return false;
            };
            let runs = &runs.runs;
            let i = runs.partition_point(|&(_, end)| end < page);
            runs.get(i).is_some_and(|&(start, _)| start <= page)
        })
    }
}

#[derive(Default)]
pub(super) struct Accesses(Vec<Runs>);

// Both lists contain sorted, inclusive physical page ranges. A scanout
// can have thousands of runs while an argument buffer has only one.
fn overlaps(a: &[(u64, u64)], b: &[(u64, u64)]) -> bool {
    let (a, mut b) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    if a.is_empty() || a.last().unwrap().1 < b[0].0 || b.last().unwrap().1 < a[0].0 {
        return false;
    }
    let sparse = a.len() * 8 < b.len();
    for &(start, end) in a {
        if sparse {
            b = &b[b.partition_point(|&(_, hi)| hi < start)..];
        } else {
            while b.first().is_some_and(|&(_, hi)| hi < start) {
                b = &b[1..];
            }
        }
        let Some(&(lo, _)) = b.first() else {
            return false;
        };
        if lo <= end {
            return true;
        }
    }
    false
}

impl Accesses {
    pub fn add(&mut self, imports: &Imports, id: u32) -> Option<()> {
        self.track(imports, id).map(drop)
    }

    // None denotes an alias. Only a first use of a known import returns
    // true. A view inherits its parent's run list and counts as the same use.
    pub fn track(&mut self, imports: &Imports, id: u32) -> Option<bool> {
        let Some(runs) = imports.0.get(&id) else {
            return Some(false);
        };
        // Each list was checked against every other list at insertion.
        // Rebinding it needs no further page comparisons.
        if self.0.iter().any(|old| Rc::ptr_eq(old, runs)) {
            return Some(false);
        }
        if self.0.iter().any(|old| aliases(old, runs)) {
            return None;
        }
        self.0.push(runs.clone());
        Some(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_remapped_id_cannot_reuse_an_old_disjoint_result() {
        let mut imports = Imports::default();
        // Interleave disjoint page lists so their bounding ranges overlap.
        let extra = MAX_DISJOINT as u32 + 3;
        let pages = |start| {
            (0..32u64)
                .map(|i| (start + u64::from(extra) * i) * PAGE)
                .collect::<Vec<_>>()
        };
        let together = |imports: &Imports, a, b| {
            let mut used = Accesses::default();
            used.add(imports, a).unwrap();
            used.add(imports, b).is_some()
        };
        imports.insert(1, &pages(1));
        imports.insert(2, &pages(2));
        imports.inherit(3, 2);
        assert!(together(&imports, 1, 2));
        assert!(together(&imports, 1, 3));
        assert_eq!(imports.0[&1].disjoint.borrow().len(), 1);
        let first = Rc::downgrade(&imports.0[&2]);
        for id in 4..extra {
            imports.insert(id, &pages(u64::from(id)));
            assert!(together(&imports, 1, id));
        }
        let root = &imports.0[&1];
        assert_eq!(root.disjoint.borrow().len(), MAX_DISJOINT);
        assert!(root.disjoint.borrow()[0].ptr_eq(&first));
        assert!(together(&imports, 1, 2));
        for id in [2, 3] {
            imports.remove(id);
            imports.insert(id, &pages(1));
            assert!(!together(&imports, 1, id));
            assert!(!together(&imports, id, 1));
        }
        assert!(first.upgrade().is_none());
        imports.insert(extra, &pages(u64::from(extra)));
        assert!(together(&imports, 1, extra));
        let known = imports.0[&1].disjoint.borrow();
        assert_eq!(known.len(), MAX_DISJOINT);
        assert!(known.iter().all(|peer| peer.strong_count() > 0));
    }

    #[test]
    fn physical_alias_checks_match_page_membership() {
        let mut imports = Imports::default();
        imports.insert(
            1,
            &(0..1024).map(|i| (i * 4 + 1) * PAGE).collect::<Vec<_>>(),
        );
        imports.inherit(2, 1);
        for (id, pages, alias) in [
            (3, vec![], false),
            (4, vec![PAGE], true),
            (5, vec![4093 * PAGE], true),
            (6, vec![4094 * PAGE], false),
            (7, vec![4092 * PAGE, 4093 * PAGE], true),
            (8, vec![1022 * PAGE, 1022 * PAGE, 1023 * PAGE], false),
            (9, (0..1024).map(|i| (i * 4 + 2) * PAGE).collect(), false),
            (
                10,
                (0..1024)
                    .map(|i| (i * 4 + 2) * PAGE)
                    .chain([4093 * PAGE])
                    .collect(),
                true,
            ),
        ] {
            imports.insert(id, &pages);
            for order in [[1, id], [id, 1]] {
                let mut used = Accesses::default();
                assert_eq!(used.track(&imports, order[0]), Some(true));
                assert_eq!(used.track(&imports, order[1]).is_none(), alias);
            }
        }
        let mut used = Accesses::default();
        assert_eq!(used.track(&imports, 11), Some(false));
        assert_eq!(used.track(&imports, 1), Some(true));
        assert_eq!(used.track(&imports, 2), Some(false));
    }

    #[test]
    fn view_follows_original_import_across_object_reuse() {
        let mut imports = Imports::default();
        imports.insert(1, &[5 * PAGE, PAGE, 4 * PAGE]);
        imports.inherit(2, 1);
        imports.inherit(3, 2);
        imports.remove(1);
        imports.insert(1, &[2 * PAGE, 3 * PAGE]);
        imports.insert(4, &[6 * PAGE, 4 * PAGE]);
        for order in [[1, 2, 3, 4], [4, 1, 4, 2]] {
            let mut used = Accesses::default();
            for id in &order[..3] {
                assert!(used.add(&imports, *id).is_some());
            }
            assert!(used.add(&imports, order[3]).is_none());
        }
    }
}
