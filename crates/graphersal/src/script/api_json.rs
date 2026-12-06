//! The value encodings of a host's JSON answers: [`ValueEncoding`] (plain value JSON or the typed
//! API encoding), [`write_value_json`] for one value and [`TypedValue`], the reader of the typed
//! encoding for request parameters (feature `serde`). The codec itself is `value/physical.rs`
//! (`write_api_json`, `deserialize_api_value`), the only place values cross the I/O boundary.

use crate::TraverserError;
use crate::value::ElementProperty;

/// How a host writes the values of an answer as JSON.
///
/// `Plain` is value JSON (the `results` of [`crate::script::ScriptExecution::to_json`], the
/// views, MCP and the REPL): JSON-native types as they are, a vertex as untyped GraphSON, a uuid
/// or temporal value as its text, a path as the list of its objects; a reader cannot tell a uuid
/// from a string. `Typed` is the typed API encoding of the public query endpoints
/// (`/api/v1/gql`, `/api/v1/gremlin`, `/api/v1/query`): JSON-native values stay native (null,
/// booleans, strings, finite floats, integers within `±(2^53 - 1)`, string-keyed maps, lists),
/// and a tag `{"@type": .., "@value": ..}` stands only where JSON loses information:
///
/// | Value | Typed JSON |
/// |---|---|
/// | integer beyond `±(2^53 - 1)` | `{"@type": "g:Int64", "@value": "9007199254740993"}` |
/// | NaN, ±Infinity | `{"@type": "g:Double", "@value": "NaN"}` (`"Infinity"`, `"-Infinity"`) |
/// | uuid | `{"@type": "g:UUID", "@value": "<canonical>"}` |
/// | temporal | `gx:LocalDate`, `gx:LocalDateTime`, `gx:OffsetDateTime`, `gx:ZonedDateTime`, `gx:LocalTime`, `gx:OffsetTime`, `gx:Duration`, `gx:Period`, `graphersal:Interval` with the canonical text |
/// | vector | `{"@type": "graphersal:Vector", "@value": {"element": .., ..}}` (exact) |
/// | vertex | `{"@type": "g:Vertex", "@value": {"id", "label", "labels", "properties"}}` |
/// | edge | `{"@type": "g:Edge", "@value": {"id", "label", "out_v", "out_v_label", "in_v", "in_v_label", "properties"}}` |
/// | path | `{"@type": "g:Path", "@value": {"labels": [[..], ..], "objects": [..]}}` |
/// | map with keys that are not all strings | `{"@type": "g:Map", "@value": [k1, v1, k2, v2, ..]}` |
/// | map with an `"@type"` key of its own | `{"@type": "graphersal:Object", "@value": {..}}` |
/// | graph value (subgraph) | `{"@type": "graphersal:Graph", "@value": {"vertices": [..], "edges": [..]}}` |
///
/// `g:Set` is reserved (no result is a set today). [`TypedValue`] reads the same tags back.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ValueEncoding {
    /// Plain value JSON (untyped).
    #[default]
    Plain,
    /// The typed API encoding.
    Typed,
}

/// The error of a value that cannot be written as JSON.
pub(crate) fn write_failed(err: crate::value::physical::PhysicalError) -> TraverserError {
    TraverserError::QueryExecution {
        query: String::new(),
        reason: format!("the results cannot be written as JSON: {err}"),
    }
}

/// Writes one value as JSON in `encoding` to the end of `out` ([`ValueEncoding`]): `Plain` is
/// exactly the value JSON of a result, `Typed` the typed API encoding.
///
/// Fails when the value cannot be written (`Plain` never fails for a value of a result).
pub fn write_value_json(
    value: &ElementProperty,
    encoding: ValueEncoding,
    out: &mut String,
) -> Result<(), TraverserError> {
    use crate::value::physical::{lower, write_api_json, write_json_typed};
    match encoding {
        ValueEncoding::Plain => write_json_typed(&lower(value), out),
        ValueEncoding::Typed => write_api_json(value, out),
    }
    .map_err(write_failed)
}

/// A value read from the typed API encoding ([`ValueEncoding::Typed`]): the parameters of a
/// request to a public query endpoint.
///
/// Every JSON type is the logical type of the same name (a string stays a string, whatever it
/// looks like; an integer stays an integer and one beyond the `i64` range is an error, never a
/// float), and a tagged object `{"@type": .., "@value": ..}` must be exactly one of the data
/// tags of the encoding: `g:Int64` (its decimal text or an integer), `g:Double` (a number or
/// `"NaN"`, `"Infinity"`, `"-Infinity"`), `g:UUID`, the temporal tags, `graphersal:Vector`,
/// `g:Map`, `graphersal:Object` (a map whose own keys include `"@type"`). A vertex, an edge, a
/// path, a graph value or a blob reference is not a data value and is refused, as are the
/// reserved `g:Set`, an unknown tag and an object with keys beside `@type` and `@value`.
///
/// ```
/// use graphersal::prelude::*;
/// use graphersal::script::TypedValue;
/// use serde::Deserialize;
///
/// let text = r#"{"@type": "g:Int64", "@value": "9007199254740993"}"#;
/// let mut reader = serde_json::Deserializer::from_str(text);
/// let value = TypedValue::deserialize(&mut reader).unwrap().into_value();
/// assert_eq!(value, ElementProperty::from(9_007_199_254_740_993_i64));
/// ```
#[cfg(feature = "serde")]
#[derive(Clone, Debug, PartialEq)]
pub struct TypedValue(ElementProperty);

#[cfg(feature = "serde")]
impl TypedValue {
    /// The value read.
    pub fn value(&self) -> &ElementProperty {
        &self.0
    }

    /// The value read, taken.
    pub fn into_value(self) -> ElementProperty {
        self.0
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for TypedValue {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        crate::value::physical::deserialize_api_value(deserializer).map(TypedValue)
    }
}
