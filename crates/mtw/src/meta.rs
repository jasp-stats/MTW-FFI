//! A tiny self-contained JSON-ish value tree used for metadata.
//!
//! Per-column/per-worksheet metadata (hex dumps, deviation strings, cached
//! format values, ...) is modeled as a [`Meta`] tree so the library can emit
//! it as JSON without pulling in serde. Only what the record layer actually
//! produces is representable.

use std::collections::BTreeMap;
use std::fmt::Write as _;

/// Metadata value (JSON-compatible).
#[derive(Debug, Clone, PartialEq)]
pub enum Meta {
    Null,
    Bool(bool),
    /// Unsigned integer (u32/u64 record fields, sizes).
    Int(i64),
    /// Unsigned integer that does not fit i64 (rare).
    UInt(u64),
    /// Float (f64 record fields, versions).
    Float(f64),
    /// String (names, hex dumps, deviation messages).
    Str(String),
    /// Array of values.
    Array(Vec<Meta>),
    /// Object with string keys (ordered).
    Object(BTreeMap<String, Meta>),
}

impl Meta {
    pub fn obj() -> Meta {
        Meta::Object(BTreeMap::new())
    }

    pub fn as_obj_mut(&mut self) -> Option<&mut BTreeMap<String, Meta>> {
        match self {
            Meta::Object(m) => Some(m),
            _ => None,
        }
    }

    /// Insert `key -> value` into an object (no-op on non-objects).
    pub fn set(&mut self, key: &str, value: Meta) {
        if let Some(m) = self.as_obj_mut() {
            m.insert(key.to_string(), value);
        }
    }

    pub fn get(&self, key: &str) -> Option<&Meta> {
        match self {
            Meta::Object(m) => m.get(key),
            _ => None,
        }
    }

    pub fn str(s: impl Into<String>) -> Meta {
        Meta::Str(s.into())
    }

    pub fn int(v: impl Into<i64>) -> Meta {
        Meta::Int(v.into())
    }

    /// Append to an array value (creates the array if absent).
    pub fn push(&mut self, key: &str, value: Meta) {
        if let Some(m) = self.as_obj_mut() {
            let e = m.entry(key.to_string()).or_insert_with(|| Meta::Array(vec![]));
            if let Meta::Array(a) = e {
                a.push(value);
            }
        }
    }

    /// JSON text (numbers formatted with Python-repr float rules).
    pub fn to_json(&self) -> String {
        let mut out = String::new();
        self.write_json(&mut out);
        out
    }

    fn write_json(&self, out: &mut String) {
        match self {
            Meta::Null => out.push_str("null"),
            Meta::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Meta::Int(v) => {
                let _ = write!(out, "{v}");
            }
            Meta::UInt(v) => {
                let _ = write!(out, "{v}");
            }
            Meta::Float(v) => out.push_str(&crate::csvw::python_repr(*v)),
            Meta::Str(s) => write_json_string(s, out),
            Meta::Array(a) => {
                out.push('[');
                for (i, v) in a.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    v.write_json(out);
                }
                out.push(']');
            }
            Meta::Object(m) => {
                out.push('{');
                for (i, (k, v)) in m.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_json_string(k, out);
                    out.push(':');
                    v.write_json(out);
                }
                out.push('}');
            }
        }
    }
}

fn write_json_string(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Convenience macro-free builders used by the record layer.
pub fn meta_list_str<I: IntoIterator<Item = String>>(items: I) -> Meta {
    Meta::Array(items.into_iter().map(Meta::Str).collect())
}

pub fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}
