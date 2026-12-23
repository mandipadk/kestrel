//! Which stream ids are over and done with, so that a late copy of one of
//! their frames can't bring them back.

use std::collections::BTreeMap;

/// The ids one end has handed out (every second one, so all odd or all even)
/// that are closed, kept as ranges. They mostly close in the order they were
/// opened, so it stays tiny however many streams a long session has had.
#[derive(Default, Debug)]
pub struct ClosedIds {
    ranges: BTreeMap<u32, u32>,
}

impl ClosedIds {
    pub fn contains(&self, id: u32) -> bool {
        let id = id / 2;
        self.ranges
            .range(..=id)
            .next_back()
            .is_some_and(|(_, end)| id <= *end)
    }

    pub fn insert(&mut self, id: u32) {
        if self.contains(id) {
            return;
        }
        let id = id / 2;
        let mut start = id;
        let mut end = id;
        if let Some((&s, &e)) = self.ranges.range(..id).next_back()
            && e.checked_add(1) == Some(id)
        {
            start = s;
        }
        if let Some(next) = id.checked_add(1)
            && let Some(e) = self.ranges.remove(&next)
        {
            end = e;
        }
        self.ranges.insert(start, end);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.ranges.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_join_up() {
        let mut c = ClosedIds::default();
        for id in [11, 7, 9, 1, 3, 19] {
            assert!(!c.contains(id));
            c.insert(id);
            assert!(c.contains(id));
        }
        assert!(!c.contains(5));
        assert_eq!(c.len(), 3);
        c.insert(5);
        assert_eq!(c.len(), 2);
        c.insert(u32::MAX);
        assert!(c.contains(u32::MAX) && !c.contains(u32::MAX - 2));
    }
}
