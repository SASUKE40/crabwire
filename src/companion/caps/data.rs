//! JSON parsing that refuses repeated keys, and path lookups for manifests.

use serde::de::{Deserialize, Deserializer, Error, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};
use std::{fmt, path::Path};

struct Strict(Value);

impl<'de> Deserialize<'de> for Strict {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(StrictVisitor).map(Strict)
    }
}

struct StrictVisitor;

impl<'de> Visitor<'de> for StrictVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a JSON value")
    }
    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_f64<E>(self, v: f64) -> Result<Value, E> {
        Ok(Number::from_f64(v).map_or(Value::Null, Value::Number))
    }
    fn visit_str<E>(self, v: &str) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut out = vec![];
        while let Some(Strict(v)) = seq.next_element()? {
            out.push(v);
        }
        Ok(out.into())
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut out = Map::new();
        while let Some((key, Strict(v))) = map.next_entry::<String, Strict>()? {
            if out.insert(key, v).is_some() {
                return Err(A::Error::custom("repeated key"));
            }
        }
        Ok(out.into())
    }
}

/// Parses `data`; a key that appears twice in one object is an error.
pub fn strict(data: &[u8]) -> Option<Value> {
    serde_json::from_slice::<Strict>(data).ok().map(|v| v.0)
}

/// Reads a regular file of at most `max` bytes.
pub fn read_small(path: &Path, max: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut out = vec![];
    file.take(max + 1).read_to_end(&mut out).ok()?;
    (out.len() as u64 <= max).then_some(out)
}

/// Looks up a JSON pointer (starting with `/`) or a dotted path; an empty path is the whole value.
pub fn at<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    if path.is_empty() || path.starts_with('/') {
        return value.pointer(path);
    }
    path.split('.').try_fold(value, |v, part| match v {
        Value::Array(items) => items.get(part.parse::<usize>().ok()?),
        _ => v.get(part),
    })
}

/// A string or number at `path`, as text.
pub fn text_at(value: &Value, path: &str) -> Option<String> {
    match at(value, path)? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn repeated_keys_are_refused() {
        assert_eq!(strict(br#"{"a":[1,-2,1.5,null,true,"x"]}"#), Some(json!({"a": [1, -2, 1.5, null, true, "x"]})));
        assert_eq!(strict(br#"{"a":{"b":1,"b":1}}"#), None);
        assert_eq!(strict(br#"{"a":1} x"#), None);
    }

    #[test]
    fn paths() {
        let v = json!({"a": {"b": [{"c": 1}]}, "x.y": 2});
        assert_eq!(at(&v, "a.b.0.c"), Some(&json!(1)));
        assert_eq!(at(&v, "/x.y"), Some(&json!(2)));
        assert_eq!(at(&v, ""), Some(&v));
        assert_eq!(text_at(&v, "a.b.0.c").as_deref(), Some("1"));
        assert_eq!(at(&v, "a.z"), None);
    }
}
