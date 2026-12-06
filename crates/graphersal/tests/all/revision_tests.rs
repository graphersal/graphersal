//! `GraphSchema::revision` and `Definition::revision`: a token of the canonical document.

use graphersal::catalog::{Definition, QueryDefinition};
use graphersal::prelude::*;

const SCHEMA: &str = r#"{"mode":"open","vertices":{"person":{"schema":{"type":"object","properties":{"name":{"type":"string"}}}}}}"#;

#[test]
fn a_schema_revision_is_32_hex_characters_and_follows_the_document() {
    let schema = GraphSchema::from_json(SCHEMA).unwrap();
    let revision = schema.revision();
    assert_eq!(revision.len(), 32);
    assert!(
        revision
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    );
    // The same document, read again or written and read back, has the same revision.
    assert_eq!(GraphSchema::from_json(SCHEMA).unwrap().revision(), revision);
    let again = GraphSchema::from_json(&schema.to_json()).unwrap();
    assert_eq!(again.revision(), revision);
    // Another document has another one.
    let changed = schema.with_mode(SchemaMode::Closed);
    assert_ne!(changed.revision(), revision);
    assert_ne!(GraphSchema::new().revision(), revision);
}

#[test]
fn a_definition_revision_follows_its_content() {
    let one = Definition::query("q", QueryDefinition::new("fn q() { 1 }"));
    let same = Definition::query("q", QueryDefinition::new("fn q() { 1 }"));
    let other = Definition::query("q", QueryDefinition::new("fn q() { 2 }"));
    assert_eq!(one.revision().len(), 32);
    assert_eq!(one.revision(), same.revision());
    assert_ne!(one.revision(), other.revision());
    assert_ne!(
        one.revision(),
        Definition::query("r", QueryDefinition::new("fn q() { 1 }")).revision()
    );
}
