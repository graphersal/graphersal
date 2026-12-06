//! [`PathValue`]: a path returned as a value (a terminal's result of `path()` or a GQL path),
//! with its objects and, per position, the step labels attached there.

use compact_str::CompactString;

use crate::value::{ElementProperty, compact_string_heap_bytes};

/// A path returned as a value: its objects, first position first, and per position the step
/// labels (`as("a")`) attached there, as TinkerPop's `Path` carries them.
///
/// A position without a label has an empty label list, so [`PathValue::objects`] and
/// [`PathValue::labels`] always have the same length. A GQL path has no step labels: every list
/// is empty.
///
/// **A path is the list of its objects for comparison.** Equality, hashing and ordering of
/// [`ElementProperty::Path`] look only at the objects and ignore the labels, so a path equals
/// the plain [`ElementProperty::Array`] of the same objects, as it did before paths kept their
/// labels (the labels were dropped when a path was materialized). The untyped value JSON, the
/// tables and the script value of a path are that list too; only the Rust value (and the typed
/// API encoding) carries the labels. `PathValue`'s own `==` compares the objects AND the labels.
/// A path is never stored: a property write flattens it to the plain list of its objects.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PathValue {
    objects: Vec<ElementProperty>,
    labels: Vec<Vec<CompactString>>,
}

impl PathValue {
    /// A path of `steps`, first position first: each step is the object and the labels
    /// attached at that position (empty for none).
    pub fn from_steps(
        steps: impl IntoIterator<Item = (ElementProperty, Vec<CompactString>)>,
    ) -> Self {
        let (objects, labels) = steps.into_iter().unzip();
        Self { objects, labels }
    }

    /// A path of `objects` without step labels (every label list empty).
    pub fn from_objects(objects: Vec<ElementProperty>) -> Self {
        let labels = vec![Vec::new(); objects.len()];
        Self { objects, labels }
    }

    /// The number of positions.
    pub fn len(&self) -> usize {
        self.objects.len()
    }

    /// Whether the path has no position.
    pub fn is_empty(&self) -> bool {
        self.objects.is_empty()
    }

    /// The objects, first position first.
    pub fn objects(&self) -> &[ElementProperty] {
        &self.objects
    }

    /// The objects as the `Vec` they are kept in (for [`ElementProperty::as_array`]).
    pub(crate) fn objects_vec(&self) -> &Vec<ElementProperty> {
        &self.objects
    }

    /// The step labels per position, as long as [`Self::objects`] (an empty list for a
    /// position without a label).
    pub fn labels(&self) -> &[Vec<CompactString>] {
        &self.labels
    }

    /// The objects, mutable (crate-internal: the labels stay as they are).
    pub(crate) fn objects_mut(&mut self) -> &mut [ElementProperty] {
        &mut self.objects
    }

    /// The objects, consuming the path (the plain list a path renders as).
    pub fn into_objects(self) -> Vec<ElementProperty> {
        self.objects
    }

    /// The objects and the labels per position, consuming the path.
    pub fn into_parts(self) -> (Vec<ElementProperty>, Vec<Vec<CompactString>>) {
        (self.objects, self.labels)
    }

    /// The heap bytes this value owns outside its own struct, without the objects' own heap
    /// (the caller adds those): the two `Vec`s and the labels that spilled to the heap.
    pub(crate) fn own_heap_bytes(&self) -> u64 {
        (self.objects.capacity() * std::mem::size_of::<ElementProperty>()) as u64
            + (self.labels.capacity() * std::mem::size_of::<Vec<CompactString>>()) as u64
            + self
                .labels
                .iter()
                .map(|labels| {
                    (labels.capacity() * std::mem::size_of::<CompactString>()) as u64
                        + labels.iter().map(compact_string_heap_bytes).sum::<u64>()
                })
                .sum::<u64>()
    }
}
