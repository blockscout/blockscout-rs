// SPDX-License-Identifier: LicenseRef-Blockscout

//! JSON output of a `google.protobuf.Struct` with its keys in alphabetical
//! order at every level. `prost_wkt_types::Struct` keeps its fields in a
//! `HashMap` and serializes them in that map's order, which changes from one
//! process to the next. Wired to fields with `serialize_with` in `build.rs`;
//! deserialization is unchanged.

use prost_wkt_types::{Struct, Value, value::Kind};
use serde::{Serialize, Serializer, ser::SerializeMap};

/// `serialize_with` for an `Option<Struct>` field: `null` when absent, as the
/// derived serializer writes it.
pub(crate) fn serialize_option<S: Serializer>(
    value: &Option<Struct>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match value {
        Some(fields) => Sorted(fields).serialize(serializer),
        None => serializer.serialize_none(),
    }
}

/// Sorts references to the keys, so nothing is copied.
struct Sorted<'a>(&'a Struct);

struct SortedValue<'a>(&'a Value);

impl Serialize for Sorted<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut keys: Vec<&String> = self.0.fields.keys().collect();
        keys.sort_unstable();
        let mut map = serializer.serialize_map(Some(keys.len()))?;
        for key in keys {
            map.serialize_entry(key, &SortedValue(&self.0.fields[key]))?;
        }
        map.end()
    }
}

impl Serialize for SortedValue<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match &self.0.kind {
            Some(Kind::StructValue(fields)) => Sorted(fields).serialize(serializer),
            Some(Kind::ListValue(list)) => {
                serializer.collect_seq(list.values.iter().map(SortedValue))
            }
            _ => self.0.serialize(serializer),
        }
    }
}
