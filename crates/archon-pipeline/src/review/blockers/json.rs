use std::fmt;

use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};

/// A summary value whose keys must be unambiguous before it can support a pass.
pub(super) struct SummaryValue {
    pub(super) data: Value,
    pub(super) duplicate_keys: bool,
}

impl SummaryValue {
    fn scalar(data: impl Into<Value>) -> Self {
        Self {
            data: data.into(),
            duplicate_keys: false,
        }
    }
}

impl<'de> Deserialize<'de> for SummaryValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(SummaryVisitor)
    }
}

struct SummaryVisitor;

impl<'de> Visitor<'de> for SummaryVisitor {
    type Value = SummaryValue;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<SummaryValue, A::Error> {
        let mut fields = Map::new();
        let mut duplicate_keys = false;
        while let Some((key, value)) = map.next_entry::<String, SummaryValue>()? {
            let replaced = fields.insert(key, value.data).is_some();
            duplicate_keys |= replaced || value.duplicate_keys;
        }
        Ok(SummaryValue {
            data: Value::Object(fields),
            duplicate_keys,
        })
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<SummaryValue, A::Error> {
        let mut items = Vec::new();
        let mut duplicate_keys = false;
        while let Some(value) = seq.next_element::<SummaryValue>()? {
            items.push(value.data);
            duplicate_keys |= value.duplicate_keys;
        }
        Ok(SummaryValue {
            data: Value::Array(items),
            duplicate_keys,
        })
    }

    fn visit_bool<E>(self, value: bool) -> Result<SummaryValue, E> {
        Ok(SummaryValue::scalar(value))
    }

    fn visit_i64<E>(self, value: i64) -> Result<SummaryValue, E> {
        Ok(SummaryValue::scalar(value))
    }

    fn visit_u64<E>(self, value: u64) -> Result<SummaryValue, E> {
        Ok(SummaryValue::scalar(value))
    }

    fn visit_f64<E>(self, value: f64) -> Result<SummaryValue, E> {
        Ok(SummaryValue::scalar(value))
    }

    fn visit_str<E>(self, value: &str) -> Result<SummaryValue, E> {
        Ok(SummaryValue::scalar(value))
    }

    fn visit_unit<E>(self) -> Result<SummaryValue, E> {
        Ok(SummaryValue::scalar(Value::Null))
    }
}
