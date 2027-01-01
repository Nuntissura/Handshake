use serde_json::{Map, Value};

pub(crate) fn canonical_json_bytes(value: &Value) -> Result<Vec<u8>, serde_json::Error> {
    serde_json::to_vec(&ordered(value))
}

fn ordered(value: &Value) -> Value {
    match value {
        Value::Object(object) => {
            let mut entries: Vec<_> = object.iter().collect();
            entries.sort_unstable_by(|left, right| left.0.cmp(right.0));
            let mut sorted = Map::new();
            for (key, value) in entries {
                sorted.insert(key.clone(), ordered(value));
            }
            Value::Object(sorted)
        }
        Value::Array(array) => Value::Array(array.iter().map(ordered).collect()),
        other => other.clone(),
    }
}
