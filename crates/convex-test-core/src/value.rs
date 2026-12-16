use std::cmp::Ordering;
use std::collections::BTreeMap;

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use serde_json::{Map, Number, Value as JsonValue};

use crate::error::{ConvexError, Result};

/// Maximum length of a Convex object field name.
const MAX_IDENTIFIER_LEN: usize = 1024;

/// System field size estimates matching `convex/values/size.js`.
pub const SYSTEM_FIELD_ID_ESTIMATE: usize = 38;
pub const SYSTEM_FIELD_CREATION_TIME_SIZE: usize = 23;

/// Maximum document size (1 MiB), matching `MAX_USER_SIZE` in the Convex backend.
pub const MAX_DOCUMENT_SIZE: usize = 1 << 20;

/// Pre-commit value for `CommitTsPlaceholder` (`i64::MAX`).
pub const MAX_COMMIT_TS: i64 = i64::MAX;

/// A Convex object represented as a sorted map of field names to values.
pub type ConvexObject = BTreeMap<String, ConvexValue>;

/// Exact representation of Convex runtime values (plus `Undefined` for transient
/// field-path lookups, filter expressions, cursors, and patch field deletion).
#[derive(Debug, Clone)]
pub enum ConvexValue {
    Undefined,
    Null,
    Int64(i64),
    CommitTsPlaceholder,
    Float64(f64),
    Boolean(bool),
    String(String),
    Bytes(Vec<u8>),
    Array(Vec<ConvexValue>),
    Object(ConvexObject),
    /// Sentinel for non-plain JS objects passed to validators (e.g. class instances).
    NonSimpleObject(String),
}

impl PartialEq for ConvexValue {
    fn eq(&self, other: &Self) -> bool {
        compare_values(self, other) == Ordering::Equal
    }
}

impl Eq for ConvexValue {}

impl PartialOrd for ConvexValue {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ConvexValue {
    fn cmp(&self, other: &Self) -> Ordering {
        compare_values(self, other)
    }
}

impl ConvexValue {
    /// Returns the Convex comparison type tag matching `convex/values/compare.js`.
    fn sort_tag(&self) -> u8 {
        match self {
            ConvexValue::Undefined => 0,
            ConvexValue::Null => 1,
            ConvexValue::Int64(_) | ConvexValue::CommitTsPlaceholder => 2,
            ConvexValue::Float64(_) => 3,
            ConvexValue::Boolean(_) => 4,
            ConvexValue::String(_) => 5,
            ConvexValue::Bytes(_) => 6,
            ConvexValue::Array(_) => 7,
            ConvexValue::Object(_) | ConvexValue::NonSimpleObject(_) => 9,
        }
    }

    pub fn as_object(&self) -> Option<&ConvexObject> {
        match self {
            ConvexValue::Object(map) => Some(map),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            ConvexValue::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            ConvexValue::Float64(n) => Some(*n),
            _ => None,
        }
    }

    /// Formats a value the same way JS template literal `${value}` does in validator errors.
    pub fn format_js_string(&self) -> String {
        match self {
            ConvexValue::Undefined => "undefined".to_string(),
            ConvexValue::Null => "null".to_string(),
            ConvexValue::Int64(n) => n.to_string(),
            ConvexValue::CommitTsPlaceholder => "[unresolved commit timestamp]".to_string(),
            ConvexValue::Float64(n) => format_js_number(*n),
            ConvexValue::Boolean(b) => b.to_string(),
            ConvexValue::String(s) => s.clone(),
            ConvexValue::Bytes(_) => "[object ArrayBuffer]".to_string(),
            ConvexValue::Array(items) => items
                .iter()
                .map(|v| match v {
                    ConvexValue::Null | ConvexValue::Undefined => String::new(),
                    other => other.format_js_string(),
                })
                .collect::<Vec<_>>()
                .join(","),
            ConvexValue::Object(_) => "[object Object]".to_string(),
            ConvexValue::NonSimpleObject(s) => s.clone(),
        }
    }

    /// Formats a literal value like `formatLiteral` in `convex-test/index.ts`
    /// (`Object.is(value, -0) ? "-0" : `${value}``).
    pub fn format_literal(&self) -> String {
        match self {
            ConvexValue::Float64(n) if n.to_bits() == (-0.0_f64).to_bits() => "-0".to_string(),
            other => other.format_js_string(),
        }
    }

    /// Mirrors `Object.is(a, b)` for Convex literal matching:
    /// distinguishes `-0.0` from `+0.0`, matches `NaN` with `NaN`, and requires identical runtime type.
    pub fn same_value(&self, other: &Self) -> bool {
        match (self, other) {
            (ConvexValue::Undefined, ConvexValue::Undefined) => true,
            (ConvexValue::Null, ConvexValue::Null) => true,
            (ConvexValue::Int64(a), ConvexValue::Int64(b)) => a == b,
            (ConvexValue::CommitTsPlaceholder, ConvexValue::CommitTsPlaceholder) => true,
            (ConvexValue::Float64(a), ConvexValue::Float64(b)) => {
                if a.is_nan() && b.is_nan() {
                    true
                } else {
                    a.to_bits() == b.to_bits()
                }
            }
            (ConvexValue::Boolean(a), ConvexValue::Boolean(b)) => a == b,
            (ConvexValue::String(a), ConvexValue::String(b)) => a == b,
            (ConvexValue::Bytes(a), ConvexValue::Bytes(b)) => a == b,
            _ => false,
        }
    }
}

fn format_js_number(n: f64) -> String {
    if n.is_nan() {
        return "NaN".to_string();
    }
    if n.is_infinite() {
        return if n.is_sign_negative() {
            "-Infinity".to_string()
        } else {
            "Infinity".to_string()
        };
    }
    if n == 0.0 {
        return "0".to_string();
    }
    // For integer-valued floats within safe precision, avoid trailing `.0`.
    if n.fract() == 0.0 && n.abs() < 1e21 {
        return format!("{n:.0}");
    }
    n.to_string()
}

/// Exact Convex total ordering matching `convex/values/compare.js`.
pub fn compare_values(a: &ConvexValue, b: &ConvexValue) -> Ordering {
    let ta = a.sort_tag();
    let tb = b.sort_tag();
    if ta != tb {
        return ta.cmp(&tb);
    }

    match (a, b) {
        (ConvexValue::Undefined, ConvexValue::Undefined) => Ordering::Equal,
        (ConvexValue::Null, ConvexValue::Null) => Ordering::Equal,
        (ConvexValue::Int64(x), ConvexValue::Int64(y)) => x.cmp(y),
        (ConvexValue::Int64(x), ConvexValue::CommitTsPlaceholder) => x.cmp(&MAX_COMMIT_TS),
        (ConvexValue::CommitTsPlaceholder, ConvexValue::Int64(y)) => MAX_COMMIT_TS.cmp(y),
        (ConvexValue::CommitTsPlaceholder, ConvexValue::CommitTsPlaceholder) => Ordering::Equal,
        (ConvexValue::Float64(x), ConvexValue::Float64(y)) => compare_numbers(*x, *y),
        (ConvexValue::Boolean(x), ConvexValue::Boolean(y)) => x.cmp(y),
        (ConvexValue::String(x), ConvexValue::String(y)) => x.as_bytes().cmp(y.as_bytes()),
        (ConvexValue::Bytes(x), ConvexValue::Bytes(y)) => x.cmp(y),
        (ConvexValue::Array(x), ConvexValue::Array(y)) => {
            for (el_a, el_b) in x.iter().zip(y.iter()) {
                let cmp = compare_values(el_a, el_b);
                if cmp != Ordering::Equal {
                    return cmp;
                }
            }
            x.len().cmp(&y.len())
        }
        (ConvexValue::Object(x), ConvexValue::Object(y)) => {
            for ((ka, va), (kb, vb)) in x.iter().zip(y.iter()) {
                let kcmp = ka.as_bytes().cmp(kb.as_bytes());
                if kcmp != Ordering::Equal {
                    return kcmp;
                }
                let vcmp = compare_values(va, vb);
                if vcmp != Ordering::Equal {
                    return vcmp;
                }
            }
            x.len().cmp(&y.len())
        }
        _ => Ordering::Equal,
    }
}

/// Exact IEEE-754 float64 total ordering matching `compareNumbers` in `convex/values/compare.js`.
pub fn compare_numbers(v1: f64, v2: f64) -> Ordering {
    if v1.is_nan() || v2.is_nan() {
        let v1_bits = v1.to_bits() as i64;
        let v2_bits = v2.to_bits() as i64;
        let v1_sign = v1_bits < 0;
        let v2_sign = v2_bits < 0;
        if v1.is_nan() != v2.is_nan() {
            if v1.is_nan() {
                return if v1_sign {
                    Ordering::Less
                } else {
                    Ordering::Greater
                };
            }
            return if v2_sign {
                Ordering::Greater
            } else {
                Ordering::Less
            };
        }
        if v1_sign != v2_sign {
            return if v1_sign {
                Ordering::Less
            } else {
                Ordering::Greater
            };
        }
        return v1_bits.cmp(&v2_bits);
    }

    if v1.to_bits() == v2.to_bits() {
        return Ordering::Equal;
    }

    let neg_zero_bits = (-0.0_f64).to_bits();
    let pos_zero_bits = (0.0_f64).to_bits();

    if v1.to_bits() == neg_zero_bits {
        return if v2.to_bits() == pos_zero_bits || v2 > 0.0 {
            Ordering::Less
        } else {
            Ordering::Greater
        };
    }
    if v2.to_bits() == neg_zero_bits {
        return if v1.to_bits() == pos_zero_bits || v1 > 0.0 {
            Ordering::Greater
        } else {
            Ordering::Less
        };
    }

    if v1 < v2 {
        Ordering::Less
    } else {
        Ordering::Greater
    }
}

fn is_special_float(n: f64) -> bool {
    n.is_nan() || !n.is_finite() || n.to_bits() == (-0.0_f64).to_bits()
}

/// Validates Convex object field name rules matching `validateObjectField` in `convex/values/value.js`.
pub fn validate_object_field(k: &str) -> Result<()> {
    if k.len() > MAX_IDENTIFIER_LEN {
        return Err(ConvexError::new(format!(
            "Field name {k} exceeds maximum field name length {MAX_IDENTIFIER_LEN}."
        )));
    }
    if k.starts_with('$') {
        return Err(ConvexError::new(format!(
            "Field name {k} starts with a '$', which is reserved."
        )));
    }
    for ch in k.chars() {
        let code = ch as u32;
        if !(32..127).contains(&code) {
            return Err(ConvexError::new(format!(
                "Field name {k} has invalid character '{ch}': Field names can only contain non-control ASCII characters"
            )));
        }
    }
    Ok(())
}

/// Parses a Convex wire JSON value into a `ConvexValue`.
/// If `allow_undefined` is true, `{"$undefined": null}` is decoded as `ConvexValue::Undefined`.
pub fn from_convex_json(value: &JsonValue, allow_undefined: bool) -> Result<ConvexValue> {
    match value {
        JsonValue::Null => Ok(ConvexValue::Null),
        JsonValue::Bool(b) => Ok(ConvexValue::Boolean(*b)),
        JsonValue::Number(n) => {
            let f = n
                .as_f64()
                .ok_or_else(|| ConvexError::new(format!("Invalid JSON number: {n}")))?;
            Ok(ConvexValue::Float64(f))
        }
        JsonValue::String(s) => Ok(ConvexValue::String(s.clone())),
        JsonValue::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                out.push(from_convex_json(item, false)?);
            }
            Ok(ConvexValue::Array(out))
        }
        JsonValue::Object(map) => {
            if map.len() == 1 {
                if let Some((key, val)) = map.iter().next() {
                    match key.as_str() {
                        "$undefined" if allow_undefined => {
                            return Ok(ConvexValue::Undefined);
                        }
                        "$nonSimpleObject" => {
                            let desc = val
                                .as_str()
                                .map(ToOwned::to_owned)
                                .unwrap_or_else(|| val.to_string());
                            return Ok(ConvexValue::NonSimpleObject(desc));
                        }
                        "$bytes" => {
                            let encoded = val.as_str().ok_or_else(|| {
                                ConvexError::new(format!("Malformed $bytes field on {value}"))
                            })?;
                            let bytes = BASE64_STANDARD.decode(encoded).map_err(|e| {
                                ConvexError::new(format!("Malformed $bytes base64: {e}"))
                            })?;
                            return Ok(ConvexValue::Bytes(bytes));
                        }
                        "$integer" => {
                            let encoded = val.as_str().ok_or_else(|| {
                                ConvexError::new(format!("Malformed $integer field on {value}"))
                            })?;
                            let bytes = BASE64_STANDARD.decode(encoded).map_err(|e| {
                                ConvexError::new(format!("Malformed $integer base64: {e}"))
                            })?;
                            if bytes.len() != 8 {
                                return Err(ConvexError::new(format!(
                                    "Received {} bytes, expected 8 for $integer",
                                    bytes.len()
                                )));
                            }
                            let arr: [u8; 8] = bytes
                                .try_into()
                                .map_err(|_| ConvexError::new("Expected 8 bytes for $integer"))?;
                            return Ok(ConvexValue::Int64(i64::from_le_bytes(arr)));
                        }
                        "$float" => {
                            let encoded = val.as_str().ok_or_else(|| {
                                ConvexError::new(format!("Malformed $float field on {value}"))
                            })?;
                            let bytes = BASE64_STANDARD.decode(encoded).map_err(|e| {
                                ConvexError::new(format!("Malformed $float base64: {e}"))
                            })?;
                            if bytes.len() != 8 {
                                return Err(ConvexError::new(format!(
                                    "Received {} bytes, expected 8 for $float",
                                    bytes.len()
                                )));
                            }
                            let arr: [u8; 8] = bytes
                                .try_into()
                                .map_err(|_| ConvexError::new("Expected 8 bytes for $float"))?;
                            let f = f64::from_le_bytes(arr);
                            if !is_special_float(f) {
                                return Err(ConvexError::new(format!(
                                    "Float {f} should be encoded as a number"
                                )));
                            }
                            return Ok(ConvexValue::Float64(f));
                        }
                        "$commitTs" => {
                            if !val.is_null() {
                                return Err(ConvexError::new(format!(
                                    "Malformed $commitTs field on {value}"
                                )));
                            }
                            return Ok(ConvexValue::CommitTsPlaceholder);
                        }
                        "$set" => {
                            return Err(ConvexError::new(
                                "Received a Set which is no longer supported as a Convex type.",
                            ));
                        }
                        "$map" => {
                            return Err(ConvexError::new(
                                "Received a Map which is no longer supported as a Convex type.",
                            ));
                        }
                        _ => {}
                    }
                }
            }
            let mut out = BTreeMap::new();
            for (k, v) in map {
                validate_object_field(k)?;
                let parsed = from_convex_json(v, false)?;
                if !matches!(parsed, ConvexValue::Undefined) {
                    out.insert(k.clone(), parsed);
                }
            }
            Ok(ConvexValue::Object(out))
        }
    }
}

/// Parses a JSON value sent from JS for validator checking (preserves nested `$undefined`
/// and `$nonSimpleObject` sentinels so validator errors match JS identically).
pub fn from_validation_json(value: &JsonValue) -> Result<ConvexValue> {
    match value {
        JsonValue::Null => Ok(ConvexValue::Null),
        JsonValue::Bool(b) => Ok(ConvexValue::Boolean(*b)),
        JsonValue::Number(n) => {
            let f = n
                .as_f64()
                .ok_or_else(|| ConvexError::new(format!("Invalid JSON number: {n}")))?;
            Ok(ConvexValue::Float64(f))
        }
        JsonValue::String(s) => Ok(ConvexValue::String(s.clone())),
        JsonValue::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                out.push(from_validation_json(item)?);
            }
            Ok(ConvexValue::Array(out))
        }
        JsonValue::Object(map) => {
            if map.len() == 1 {
                if let Some((key, val)) = map.iter().next() {
                    match key.as_str() {
                        "$undefined" => return Ok(ConvexValue::Undefined),
                        "$nonSimpleObject" => {
                            let desc = val
                                .as_str()
                                .map(ToOwned::to_owned)
                                .unwrap_or_else(|| val.to_string());
                            return Ok(ConvexValue::NonSimpleObject(desc));
                        }
                        "$bytes" | "$integer" | "$float" | "$commitTs" | "$set" | "$map" => {
                            return from_convex_json(value, true);
                        }
                        _ => {}
                    }
                }
            }
            let mut out = BTreeMap::new();
            for (k, v) in map {
                out.insert(k.clone(), from_validation_json(v)?);
            }
            Ok(ConvexValue::Object(out))
        }
    }
}

/// Converts a `ConvexValue` to its Convex wire JSON representation matching `convexToJson`.
pub fn to_convex_json(value: &ConvexValue) -> JsonValue {
    match value {
        ConvexValue::Undefined => {
            let mut m = Map::new();
            m.insert("$undefined".to_string(), JsonValue::Null);
            JsonValue::Object(m)
        }
        ConvexValue::Null => JsonValue::Null,
        ConvexValue::Int64(n) => {
            let mut m = Map::new();
            m.insert(
                "$integer".to_string(),
                JsonValue::String(BASE64_STANDARD.encode(n.to_le_bytes())),
            );
            JsonValue::Object(m)
        }
        ConvexValue::CommitTsPlaceholder => {
            let mut m = Map::new();
            m.insert("$commitTs".to_string(), JsonValue::Null);
            JsonValue::Object(m)
        }
        ConvexValue::Float64(f) => {
            if is_special_float(*f) {
                let mut m = Map::new();
                m.insert(
                    "$float".to_string(),
                    JsonValue::String(BASE64_STANDARD.encode(f.to_le_bytes())),
                );
                JsonValue::Object(m)
            } else if f.fract() == 0.0 && *f >= (i64::MIN as f64) && *f <= (i64::MAX as f64) {
                // Keep exact integer JSON numbers (e.g., 42 instead of 42.0) when safe, matching JS.
                let as_i64 = *f as i64;
                if (as_i64 as f64) == *f {
                    JsonValue::Number(Number::from(as_i64))
                } else {
                    Number::from_f64(*f)
                        .map(JsonValue::Number)
                        .unwrap_or(JsonValue::Null)
                }
            } else {
                Number::from_f64(*f)
                    .map(JsonValue::Number)
                    .unwrap_or(JsonValue::Null)
            }
        }
        ConvexValue::Boolean(b) => JsonValue::Bool(*b),
        ConvexValue::String(s) => JsonValue::String(s.clone()),
        ConvexValue::Bytes(bytes) => {
            let mut m = Map::new();
            m.insert(
                "$bytes".to_string(),
                JsonValue::String(BASE64_STANDARD.encode(bytes)),
            );
            JsonValue::Object(m)
        }
        ConvexValue::Array(items) => JsonValue::Array(items.iter().map(to_convex_json).collect()),
        ConvexValue::Object(obj) => object_to_convex_json(obj),
        ConvexValue::NonSimpleObject(s) => JsonValue::String(s.clone()),
    }
}

pub fn object_to_convex_json(obj: &ConvexObject) -> JsonValue {
    let mut m = Map::new();
    for (k, v) in obj {
        if !matches!(v, ConvexValue::Undefined) {
            m.insert(k.clone(), to_convex_json(v));
        }
    }
    JsonValue::Object(m)
}

/// Computes `getConvexSize(value)` matching `convex/values/size.js`.
pub fn get_convex_size(value: &ConvexValue) -> usize {
    match value {
        ConvexValue::Undefined => 0,
        ConvexValue::Null | ConvexValue::Boolean(_) => 1,
        ConvexValue::Int64(_) | ConvexValue::CommitTsPlaceholder | ConvexValue::Float64(_) => 9,
        ConvexValue::String(s) => 2 + s.len(),
        ConvexValue::Bytes(b) => 2 + b.len(),
        ConvexValue::Array(arr) => 2 + arr.iter().map(get_convex_size).sum::<usize>(),
        ConvexValue::Object(obj) => {
            let mut size = 2;
            for (k, v) in obj {
                if !matches!(v, ConvexValue::Undefined) {
                    size += k.len() + 1 + get_convex_size(v);
                }
            }
            size
        }
        ConvexValue::NonSimpleObject(_) => 0,
    }
}

/// Computes `getDocumentSize(doc)` matching `convex/values/size.js`.
pub fn get_document_size(doc: &ConvexObject) -> usize {
    let mut size = 2;
    for (k, v) in doc {
        if !matches!(v, ConvexValue::Undefined) {
            size += k.len() + 1 + get_convex_size(v);
        }
    }
    let has_id = matches!(doc.get("_id"), Some(v) if !matches!(v, ConvexValue::Undefined));
    let has_creation_time =
        matches!(doc.get("_creationTime"), Some(v) if !matches!(v, ConvexValue::Undefined));
    if !has_id {
        size += SYSTEM_FIELD_ID_ESTIMATE;
    }
    if !has_creation_time {
        size += SYSTEM_FIELD_CREATION_TIME_SIZE;
    }
    size
}

/// Checks if a document exceeds `MAX_DOCUMENT_SIZE` (for non-system tables).
pub fn check_document_size(table_name: &str, doc: &ConvexObject) -> Result<()> {
    if table_name.starts_with('_') {
        return Ok(());
    }
    let size = get_document_size(doc);
    if size > MAX_DOCUMENT_SIZE {
        return Err(ConvexError::new(format!(
            "Value is too large ({size} bytes > maximum size {MAX_DOCUMENT_SIZE} bytes)"
        )));
    }
    Ok(())
}

/// Returns true if `value` contains any `CommitTsPlaceholder`.
pub fn has_pending_values(value: &ConvexValue) -> bool {
    match value {
        ConvexValue::CommitTsPlaceholder => true,
        ConvexValue::Array(arr) => arr.iter().any(has_pending_values),
        ConvexValue::Object(obj) => obj.values().any(has_pending_values),
        _ => false,
    }
}

pub fn object_has_pending_values(obj: &ConvexObject) -> bool {
    obj.values().any(has_pending_values)
}

/// Resolves all `CommitTsPlaceholder` values to `MAX_COMMIT_TS` (pre-commit view).
pub fn resolve_pending_values(value: &ConvexValue) -> ConvexValue {
    substitute_commit_ts(value, MAX_COMMIT_TS)
}

/// Resolves all `CommitTsPlaceholder` values in an object to `MAX_COMMIT_TS`.
pub fn resolve_pending_object(obj: &ConvexObject) -> ConvexObject {
    substitute_commit_ts_object(obj, MAX_COMMIT_TS)
}

/// Resolves all `CommitTsPlaceholder` values to `commit_ts` (committed view).
pub fn resolve_committed_values(value: &ConvexValue, commit_ts: i64) -> ConvexValue {
    substitute_commit_ts(value, commit_ts)
}

/// Resolves all `CommitTsPlaceholder` values in an object to `commit_ts`.
pub fn resolve_committed_object(obj: &ConvexObject, commit_ts: i64) -> ConvexObject {
    substitute_commit_ts_object(obj, commit_ts)
}

fn substitute_commit_ts(value: &ConvexValue, commit_ts: i64) -> ConvexValue {
    if !has_pending_values(value) {
        return value.clone();
    }
    match value {
        ConvexValue::CommitTsPlaceholder => ConvexValue::Int64(commit_ts),
        ConvexValue::Array(arr) => ConvexValue::Array(
            arr.iter()
                .map(|v| substitute_commit_ts(v, commit_ts))
                .collect(),
        ),
        ConvexValue::Object(obj) => {
            ConvexValue::Object(substitute_commit_ts_object(obj, commit_ts))
        }
        other => other.clone(),
    }
}

fn substitute_commit_ts_object(obj: &ConvexObject, commit_ts: i64) -> ConvexObject {
    if !object_has_pending_values(obj) {
        return obj.clone();
    }
    obj.iter()
        .map(|(k, v)| (k.clone(), substitute_commit_ts(v, commit_ts)))
        .collect()
}

/// Evaluates a dotted field path against a document, resolving pending values
/// identically to `evaluateFieldPath` in `convex-test/index.ts`.
pub fn evaluate_field_path(field_path: &str, doc: &ConvexObject) -> ConvexValue {
    let mut parts = field_path.split('.');
    let Some(first) = parts.next() else {
        return ConvexValue::Undefined;
    };
    let Some(mut current) = doc.get(first) else {
        return ConvexValue::Undefined;
    };
    for part in parts {
        match current {
            ConvexValue::Object(map) => match map.get(part) {
                Some(next) => current = next,
                None => return ConvexValue::Undefined,
            },
            _ => return ConvexValue::Undefined,
        }
    }
    match current {
        ConvexValue::Undefined => ConvexValue::Undefined,
        other => resolve_pending_values(other),
    }
}

/// Extracts table name from a `convex-test` ID (digits prefix followed by table name).
pub fn table_name_from_id(id: &str) -> Option<&str> {
    let bytes = id.as_bytes();
    let mut digit_count = 0usize;
    while digit_count < bytes.len() && bytes[digit_count].is_ascii_digit() {
        digit_count += 1;
    }
    if digit_count == 0 || digit_count == bytes.len() {
        return None;
    }
    Some(&id[digit_count..])
}

/// Validates an identifier name matching `/(^_(id|creationTime)$)|^[a-zA-Z][a-zA-Z0-9_]*$/`.
pub fn is_valid_identifier(name: &str) -> bool {
    if name == "_id" || name == "_creationTime" {
        return true;
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphabetic() {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}
