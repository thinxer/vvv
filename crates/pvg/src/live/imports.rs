//! Distinct host imports can map the same guest page. The runtime tracks
//! ranges within one block, but can't see physical aliases across blocks.
use super::ram::PAGE;
use std::{
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};

type Runs = Rc<[(u64, u64)]>;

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
        self.0.insert(id, runs.into());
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
            let i = runs.partition_point(|&(_, end)| end < page);
            runs.get(i).is_some_and(|&(start, _)| start <= page)
        })
    }
}

#[derive(Default)]
pub(super) struct Accesses(Vec<Runs>);

impl Accesses {
    pub fn add(&mut self, imports: &Imports, id: u32) -> Option<()> {
        let Some(runs) = imports.0.get(&id) else {
            return Some(());
        };
        for previous in &self.0 {
            if Rc::ptr_eq(previous, runs) {
                return Some(());
            }
            let mut earlier = &previous[..];
            for &(start, end) in runs.iter() {
                while let Some(&(a, b)) = earlier.first() {
                    if a > end {
                        break;
                    }
                    if b >= start {
                        return None;
                    }
                    earlier = &earlier[1..];
                }
            }
        }
        self.0.push(runs.clone());
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
