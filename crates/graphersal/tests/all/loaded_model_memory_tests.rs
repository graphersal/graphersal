//! `storage::loaded_model_memory`: the embedding models loaded in the process with their
//! memory, read from the process-wide model cache only (no Store, no graph walk, no graph lock),
//! so it answers while every graph is write-locked.
#![cfg(feature = "persist")]

use graphersal::persist::{MemDir, Store, StoreOptions};
use graphersal::prelude::*;

#[test]
fn loaded_model_memory_answers_while_a_graph_is_write_locked() {
    let store = Store::create(MemDir::new(), StoreOptions::new()).unwrap();
    let other = Graph::new(TraversalGraph::tinkerpop_modern());
    let _writing = store.graph().write();
    let _also = other.write();
    // Same thread, both graphs write-locked: a graph lock taken or waited for would deadlock.
    let models = graphersal::storage::loaded_model_memory().unwrap();
    for model in &models {
        let part = model.to_component();
        assert_eq!(part.name, "embedding_model");
        assert_eq!(part.detail.as_deref(), Some(model.identity.as_str()));
        assert_eq!(part.bytes, model.bytes);
    }
}

/// With a loaded model (feature `model2vec`): listed with its repository and the bytes
/// `process_memory_components` lists, while the store's graph is write-locked.
#[cfg(all(feature = "model2vec", not(target_arch = "wasm32")))]
#[test]
fn loaded_model_memory_lists_a_loaded_model() {
    use crate::model_fixture::{Temp, import, options as model_options, set_schema};
    let temp = Temp::new("verify-loaded-model-memory");
    let path = temp.join("s");
    let identity = {
        let store = Store::create(&path, model_options()).unwrap();
        let model = import(&store, 3, "acme/memory-tiny").model;
        set_schema(&store, &model.identity);
        store.close().unwrap();
        model.identity
    };
    let store = Store::open(&path, model_options()).unwrap();
    let component = graphersal::storage::AnyGraph::process_memory_components(&**store.graph())
        .unwrap()
        .into_iter()
        .find(|part| part.detail.as_deref() == Some(identity.as_str()))
        .unwrap();
    let _writing = store.graph().write();
    let model = graphersal::storage::loaded_model_memory()
        .unwrap()
        .into_iter()
        .find(|model| model.identity == identity)
        .unwrap();
    assert_eq!(model.repo, "acme/memory-tiny");
    assert_eq!(model.to_component(), component);
}
