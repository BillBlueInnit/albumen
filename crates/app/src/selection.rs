//! The set of selected tiles.
#![forbid(unsafe_code)]

/// Coalesced sorted inclusive ranges (`[start, end]`) for O(1)-memory selection
/// even across 100,000 items (`Shift+End`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SelectionSet {
    ranges: Vec<(usize, usize)>,
    count: usize,
}

impl SelectionSet {
    pub(crate) fn len(&self) -> usize {
        self.count
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub(crate) fn clear(&mut self) {
        self.ranges.clear();
        self.count = 0;
    }

    pub(crate) fn contains(&self, idx: usize) -> bool {
        let pos = self.ranges.partition_point(|&(start, _)| start <= idx);
        pos.checked_sub(1).is_some_and(|i| idx <= self.ranges[i].1)
    }

    pub(crate) fn set_range(&mut self, a: usize, b: usize) {
        let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
        self.ranges.clear();
        self.ranges.push((lo, hi));
        self.count = hi.saturating_sub(lo).saturating_add(1);
    }

    pub(crate) fn insert(&mut self, idx: usize) -> bool {
        if self.contains(idx) {
            return false;
        }
        let pos = self.ranges.partition_point(|&(start, _)| start <= idx);
        let merge_left = pos
            .checked_sub(1)
            .is_some_and(|i| self.ranges[i].1.saturating_add(1) >= idx);
        let merge_right = pos < self.ranges.len() && idx.saturating_add(1) >= self.ranges[pos].0;

        match (merge_left, merge_right) {
            (true, true) => {
                let right_end = self.ranges.remove(pos).1;
                self.ranges[pos - 1].1 = right_end;
            }
            (true, false) => {
                self.ranges[pos - 1].1 = idx;
            }
            (false, true) => {
                self.ranges[pos].0 = idx;
            }
            (false, false) => {
                self.ranges.insert(pos, (idx, idx));
            }
        }
        self.count = self.count.saturating_add(1);
        true
    }

    pub(crate) fn remove(&mut self, idx: usize) -> bool {
        let pos = self.ranges.partition_point(|&(start, _)| start <= idx);
        let Some(i) = pos.checked_sub(1) else {
            return false;
        };
        let (lo, hi) = self.ranges[i];
        if idx > hi {
            return false;
        }
        if lo == hi {
            self.ranges.remove(i);
        } else if idx == lo {
            self.ranges[i].0 = lo + 1;
        } else if idx == hi {
            self.ranges[i].1 = hi - 1;
        } else {
            self.ranges[i] = (lo, idx - 1);
            self.ranges.insert(i + 1, (idx + 1, hi));
        }
        self.count = self.count.saturating_sub(1);
        true
    }

    /// Selected positions in ascending order.
    pub(crate) fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        self.ranges.iter().flat_map(|&(start, end)| start..=end)
    }

    pub(crate) fn toggle(&mut self, idx: usize) {
        if !self.remove(idx) {
            self.insert(idx);
        }
    }
}

impl FromIterator<usize> for SelectionSet {
    fn from_iter<I: IntoIterator<Item = usize>>(positions: I) -> Self {
        let mut positions: Vec<usize> = positions.into_iter().collect();
        positions.sort_unstable();
        positions.dedup();
        let mut set = Self {
            ranges: Vec::new(),
            count: positions.len(),
        };
        for position in positions {
            match set.ranges.last_mut() {
                Some((_, end)) if *end + 1 == position => *end = position,
                _ => set.ranges.push((position, position)),
            }
        }
        set
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_set_handles_full_backward_range_without_truncating() {
        let mut sel = SelectionSet::default();
        sel.set_range(99_999, 0);
        assert_eq!(sel.len(), 100_000);
        assert_eq!(sel.ranges.len(), 1);
        assert!(sel.contains(0));
        assert!(sel.contains(50_000));
        assert!(sel.contains(99_999));
        assert!(!sel.contains(100_000));
    }

    #[test]
    fn selection_set_merge_split_and_toggle() {
        let mut sel = SelectionSet::default();
        assert!(sel.insert(5));
        assert!(!sel.insert(5));
        assert!(sel.insert(7));
        assert_eq!(sel.ranges, vec![(5, 5), (7, 7)]);
        assert!(sel.insert(6));
        assert_eq!(sel.ranges, vec![(5, 7)]);
        assert_eq!(sel.len(), 3);

        sel.toggle(6);
        assert_eq!(sel.ranges, vec![(5, 5), (7, 7)]);
        assert_eq!(sel.len(), 2);

        sel.toggle(5);
        assert_eq!(sel.ranges, vec![(7, 7)]);
        sel.clear();
        assert!(sel.is_empty());
        assert!(!sel.contains(7));
    }

    #[test]
    fn collecting_positions_joins_neighbours() {
        let set: SelectionSet = [7, 3, 4, 9, 5, 4].into_iter().collect();
        assert_eq!(set.ranges, [(3, 5), (7, 7), (9, 9)]);
        assert_eq!(set.len(), 5);
        assert_eq!(set.iter().collect::<Vec<_>>(), [3, 4, 5, 7, 9]);
    }
}
