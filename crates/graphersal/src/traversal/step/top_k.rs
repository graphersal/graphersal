//! The bounded selection behind a sorting step that the `top_k` optimizer rule bounded
//! (`order().limit(k)`, `order().range(low, high)`, GQL `ORDER BY .. [SKIP n] LIMIT k`).
//!
//! The sorting step keeps only the rows the slice after it can take, instead of sorting the whole
//! stream: a max-heap of the best rows seen so far, the worst on top, so a row that does not beat
//! the worst kept one is dropped as soon as its key is known (no key vector kept, no traverser
//! held). The answer is exactly what the full stable sort followed by the slice gives:
//! - rows are ordered by their keys, then by their input position, so equal keys keep their input
//!   order (the sort is stable) and a later row never displaces an earlier row with an equal key;
//! - the heap counts units of bulk, not traversers (rule 4): it keeps the shortest sorted prefix
//!   holding at least `keep` units, and the slice step after it cuts inside the last traverser
//!   as it always does.

use std::cmp::Ordering;

use crate::graph::GraphStorage;
use crate::traversal::Traverser;

/// One kept row: its sort key, its input position (the tiebreaker) and the traverser.
struct Entry<K, S: GraphStorage> {
    key: K,
    position: u64,
    traverser: Traverser<S>,
}

/// The best rows of a stream by a key order, at least `keep` units of them (fewer only when the
/// stream has fewer). See the module docs.
pub(crate) struct TopK<K, S: GraphStorage> {
    /// The units the slice after the sorting step can take (`skip + take`).
    keep: u64,
    /// The units the heap holds.
    units: u64,
    /// The input position of the next row offered.
    next: u64,
    /// A max-heap by [`Self::order`]: the worst kept row at index 0.
    heap: Vec<Entry<K, S>>,
}

impl<K, S: GraphStorage> TopK<K, S> {
    /// An empty selection of `keep` units.
    pub(crate) fn new(keep: u64) -> Self {
        Self {
            keep,
            units: 0,
            next: 0,
            heap: Vec::new(),
        }
    }

    /// The rows held.
    pub(crate) fn len(&self) -> usize {
        self.heap.len()
    }

    /// The order of two entries: by key, then by input position (stable).
    fn order(a: &Entry<K, S>, b: &Entry<K, S>, compare: &impl Fn(&K, &K) -> Ordering) -> Ordering {
        compare(&a.key, &b.key).then(a.position.cmp(&b.position))
    }

    /// Whether the next row, with key `key`, belongs to the selection so far. Every row offered
    /// counts as one input position, whether it is admitted or not: call it once per row with a
    /// key, then [`Self::push`] the row when it answers `true`.
    pub(crate) fn admits(&mut self, key: &K, compare: &impl Fn(&K, &K) -> Ordering) -> bool {
        self.next = self.next.saturating_add(1);
        if self.units < self.keep {
            return true;
        }
        // The row comes after every kept one: it enters only with a strictly better key.
        match self.heap.first() {
            Some(worst) => compare(key, &worst.key) == Ordering::Less,
            None => false,
        }
    }

    /// Adds the row [`Self::admits`] just admitted, then drops the worst rows the selection no
    /// longer needs to hold `keep` units.
    pub(crate) fn push(
        &mut self,
        key: K,
        traverser: Traverser<S>,
        compare: &impl Fn(&K, &K) -> Ordering,
    ) {
        self.units = self.units.saturating_add(traverser.bulk);
        self.heap.push(Entry {
            key,
            position: self.next.saturating_sub(1),
            traverser,
        });
        self.sift_up(self.heap.len() - 1, compare);
        while let Some(worst) = self.heap.first() {
            let rest = self.units.saturating_sub(worst.traverser.bulk);
            if rest < self.keep {
                break;
            }
            self.units = rest;
            let last = self.heap.len() - 1;
            self.heap.swap(0, last);
            self.heap.pop();
            self.sift_down(0, compare);
        }
    }

    /// The rows held, sorted.
    pub(crate) fn into_sorted(self, compare: &impl Fn(&K, &K) -> Ordering) -> Vec<Traverser<S>> {
        let mut entries = self.heap;
        // Positions are distinct, so the order is total and an unstable sort is exact.
        entries.sort_unstable_by(|a, b| Self::order(a, b, compare));
        entries.into_iter().map(|entry| entry.traverser).collect()
    }

    fn sift_up(&mut self, mut index: usize, compare: &impl Fn(&K, &K) -> Ordering) {
        while index > 0 {
            let parent = (index - 1) / 2;
            if Self::order(&self.heap[index], &self.heap[parent], compare) != Ordering::Greater {
                break;
            }
            self.heap.swap(index, parent);
            index = parent;
        }
    }

    fn sift_down(&mut self, mut index: usize, compare: &impl Fn(&K, &K) -> Ordering) {
        let len = self.heap.len();
        loop {
            let left = 2 * index + 1;
            if left >= len {
                break;
            }
            let right = left + 1;
            let larger = if right < len
                && Self::order(&self.heap[right], &self.heap[left], compare) == Ordering::Greater
            {
                right
            } else {
                left
            };
            if Self::order(&self.heap[larger], &self.heap[index], compare) != Ordering::Greater {
                break;
            }
            self.heap.swap(index, larger);
            index = larger;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::TraversalGraph;
    use crate::{ElementProperty, TraverserValue};

    fn traverser(position: usize, bulk: u64) -> Traverser<TraversalGraph> {
        let value = ElementProperty::String(position.to_string().into());
        let mut traverser = Traverser::from_value(TraverserValue::Computed(value, None));
        traverser.bulk = bulk;
        traverser
    }

    fn select(rows: &[(i64, u64)], keep: u64) -> Vec<(usize, u64)> {
        let compare = |a: &i64, b: &i64| a.cmp(b);
        let mut top = TopK::new(keep);
        for (index, &(key, bulk)) in rows.iter().enumerate() {
            if top.admits(&key, &compare) {
                // The value is the input position, so the test sees which row was kept.
                top.push(key, traverser(index, bulk), &compare);
            }
        }
        top.into_sorted(&compare)
            .into_iter()
            .map(|t| match t.value {
                TraverserValue::Computed(ElementProperty::String(v), _) => {
                    (v.parse().unwrap_or(usize::MAX), t.bulk)
                }
                _ => (usize::MAX, t.bulk),
            })
            .collect()
    }

    #[test]
    fn keeps_the_first_rows_of_a_stable_sort() {
        let rows = [(3, 1), (1, 1), (3, 1), (1, 1), (2, 1), (1, 1)];
        // Sorted stably: positions 1, 3, 5 (key 1), 4 (key 2), 0, 2 (key 3).
        assert_eq!(select(&rows, 2), vec![(1, 1), (3, 1)]);
        assert_eq!(select(&rows, 4), vec![(1, 1), (3, 1), (5, 1), (4, 1)]);
        assert_eq!(
            select(&rows, 5),
            vec![(1, 1), (3, 1), (5, 1), (4, 1), (0, 1)]
        );
        assert_eq!(select(&rows, 10).len(), 6);
        assert!(select(&rows, 0).is_empty());
    }

    #[test]
    fn counts_bulk_units() {
        // Key 1 at position 1 holds 3 units: it alone covers keep = 2 and 3.
        let rows = [(2, 1), (1, 3), (3, 2)];
        assert_eq!(select(&rows, 2), vec![(1, 3)]);
        assert_eq!(select(&rows, 3), vec![(1, 3)]);
        assert_eq!(select(&rows, 4), vec![(1, 3), (0, 1)]);
        assert_eq!(select(&rows, 5), vec![(1, 3), (0, 1), (2, 2)]);
    }
}
