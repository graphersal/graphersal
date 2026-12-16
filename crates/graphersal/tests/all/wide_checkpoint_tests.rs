//! The checkpoint's choice between a merge and an encode of the loaded graph by what the WAL
//! touches (`persist::store::merge::WIDE_PERCENT`): a mass edit that touches more than a tenth
//! of a large graph is encoded (the merge's delta graph would be a large part of the graph),
//! a small edit of the same graph is merged. Either way the snapshot holds the edited graph.
#![cfg(all(feature = "persist", feature = "script"))]

use std::sync::Arc;

use graphersal::persist::{MemDir, Store, StoreDir, StoreOptions};
use graphersal::prelude::*;

/// More elements than the smallest graph the rule applies to (100 000).
const VERTICES: usize = 110_000;

fn big_store(name: &str) -> (Arc<dyn StoreDir>, Store) {
    let dir: Arc<dyn StoreDir> = Arc::new(MemDir::named(name));
    let mut graph = TraversalGraph::new();
    for i in 0..VERTICES {
        let mut properties = PropertyMap::new();
        properties.insert("n", ElementProperty::from(i as i64));
        graph
            .add_vertex(None, vec!["person".into()], properties)
            .unwrap();
    }
    let store = Store::create_with(
        &dir,
        graph,
        StoreOptions::new().with_checkpoint_after_bytes(0),
    )
    .unwrap();
    (dir, store)
}

#[test]
fn a_mass_edit_is_encoded_and_a_small_edit_is_merged() {
    let options = StoreOptions::new().with_checkpoint_after_bytes(0);
    let (dir, store) = big_store("wide-checkpoint");
    // A small edit: one of 110 000 vertices, merged.
    store
        .graph()
        .write()
        .traversal_mut()
        .v(None::<()>)
        .has("n", 5i64)
        .property("small", 1i64)
        .to_list()
        .unwrap();
    store.close().unwrap();
    let small = Store::checkpoint_dir(&dir, options.clone(), Some("small")).unwrap();
    assert!(small.written && small.merged, "{small:?}");

    // A mass edit: every vertex, encoded from the loaded graph.
    let store = Store::open(&dir, options.clone()).unwrap();
    store
        .graph()
        .write()
        .traversal_mut()
        .v(None::<()>)
        .property("touched", 1i64)
        .to_list()
        .unwrap();
    store.close().unwrap();
    let wide = Store::checkpoint_dir(&dir, options.clone(), Some("wide")).unwrap();
    assert!(wide.written && !wide.merged, "{wide:?}");

    // The encoded snapshot holds the edit.
    let store = Store::open(&dir, options).unwrap();
    let touched = store
        .graph()
        .write()
        .traversal_mut()
        .v(None::<()>)
        .has("touched", 1i64)
        .count()
        .next()
        .unwrap();
    assert_eq!(format!("{touched:?}"), format!("Some({VERTICES})"));
    store.close().unwrap();
}
