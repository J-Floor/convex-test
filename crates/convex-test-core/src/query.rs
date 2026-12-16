use std::cmp::Ordering;

use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use crate::error::{ConvexError, Result};
use crate::value::{
    compare_values, evaluate_field_path, from_convex_json, resolve_pending_values, to_convex_json,
    ConvexObject, ConvexValue,
};

pub const MAX_SEARCH_CANDIDATE_REVISIONS: usize = 1024;
pub const END_CURSOR: &str = "_end_cursor";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SortOrder {
    Asc,
    Desc,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type")]
pub enum QuerySource {
    FullTableScan {
        #[serde(rename = "tableName")]
        table_name: String,
        #[serde(default)]
        order: Option<SortOrder>,
    },
    IndexRange {
        #[serde(rename = "indexName")]
        index_name: String,
        #[serde(default)]
        range: Vec<SerializedRangeExpression>,
        #[serde(default)]
        order: Option<SortOrder>,
    },
    Search {
        #[serde(rename = "indexName")]
        index_name: String,
        #[serde(default)]
        filters: Vec<SerializedSearchFilter>,
    },
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SerializedRangeExpression {
    #[serde(rename = "type")]
    pub kind: RangeOpKind,
    pub field_path: String,
    pub value: JsonValue,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum RangeOpKind {
    Eq,
    Gt,
    Gte,
    Lt,
    Lte,
}

impl RangeOpKind {
    pub fn as_lower_str(self) -> &'static str {
        match self {
            RangeOpKind::Eq => "eq",
            RangeOpKind::Gt => "gt",
            RangeOpKind::Gte => "gte",
            RangeOpKind::Lt => "lt",
            RangeOpKind::Lte => "lte",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type")]
pub enum SerializedSearchFilter {
    Search {
        #[serde(rename = "fieldPath")]
        field_path: String,
        value: String,
    },
    Eq {
        #[serde(rename = "fieldPath")]
        field_path: String,
        value: JsonValue,
    },
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum QueryOperator {
    Filter { filter: JsonValue },
    Limit { limit: usize },
}

#[derive(Debug, Clone, Deserialize)]
pub struct SerializedQuery {
    pub source: QuerySource,
    #[serde(default)]
    pub operators: Vec<QueryOperator>,
}

/// Lazy query stream matching `_evaluateQuery` in `convex-test/index.ts`.
#[derive(Debug, Clone)]
pub struct QueryStream {
    pub sorted_docs: Vec<ConvexObject>,
    pub filters: Vec<JsonValue>,
    pub limit: Option<usize>,
    pub is_search: bool,
    pub scanned: usize,
    pub returned: usize,
}

impl QueryStream {
    pub fn next_doc(&mut self) -> Result<Option<ConvexObject>> {
        while self.limit.is_none_or(|lim| self.returned < lim) {
            check_search_candidate_limit(self.is_search, self.scanned)?;
            if self.scanned == self.sorted_docs.len() {
                return Ok(None);
            }
            let doc = &self.sorted_docs[self.scanned];
            self.scanned += 1;
            if evaluate_all_filters(doc, &self.filters)? {
                self.returned += 1;
                return Ok(Some(doc.clone()));
            }
        }
        Ok(None)
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PaginateResult {
    pub page: Vec<JsonValue>,
    pub is_done: bool,
    pub continue_cursor: String,
    pub split_cursor: Option<String>,
    pub page_status: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct VectorSearchHit {
    pub _id: String,
    pub _score: f64,
}

pub fn check_search_candidate_limit(is_search: bool, scanned: usize) -> Result<()> {
    if is_search && scanned >= MAX_SEARCH_CANDIDATE_REVISIONS {
        return Err(ConvexError::new(format!(
            "Search query scanned too many documents (fetched {MAX_SEARCH_CANDIDATE_REVISIONS}). Consider using a smaller limit, paginating the query, or using a filter field to limit the number of documents pulled from the search index."
        )));
    }
    Ok(())
}

/// Evaluates a Convex query bound or literal value (resolving `CommitTsPlaceholder` to `i64::MAX`).
pub fn evaluate_query_value(value: &JsonValue) -> Result<ConvexValue> {
    let parsed = from_convex_json(value, true)?;
    Ok(match parsed {
        ConvexValue::Undefined => ConvexValue::Undefined,
        other => resolve_pending_values(&other),
    })
}

pub fn evaluate_range_filter(doc: &ConvexObject, expr: &SerializedRangeExpression) -> Result<bool> {
    let field_val = evaluate_field_path(&expr.field_path, doc);
    let target_val = evaluate_query_value(&expr.value)?;
    let cmp = compare_values(&field_val, &target_val);
    Ok(match expr.kind {
        RangeOpKind::Eq => cmp == Ordering::Equal,
        RangeOpKind::Gt => cmp == Ordering::Greater,
        RangeOpKind::Gte => cmp != Ordering::Less,
        RangeOpKind::Lt => cmp == Ordering::Less,
        RangeOpKind::Lte => cmp != Ordering::Greater,
    })
}

pub fn evaluate_search_filter(doc: &ConvexObject, filter: &SerializedSearchFilter) -> Result<bool> {
    match filter {
        SerializedSearchFilter::Eq { field_path, value } => {
            let field_val = evaluate_field_path(field_path, doc);
            let target_val = evaluate_query_value(value)?;
            Ok(compare_values(&field_val, &target_val) == Ordering::Equal)
        }
        SerializedSearchFilter::Search { field_path, value } => {
            let field_val = evaluate_field_path(field_path, doc);
            let ConvexValue::String(doc_str) = field_val else {
                return Ok(false);
            };
            let lower_query = value.to_lowercase();
            let query_terms: Vec<&str> = lower_query.split_whitespace().collect();
            if query_terms.is_empty() {
                return Ok(false);
            }
            let lower_doc = doc_str.to_lowercase();
            let doc_words: Vec<&str> = lower_doc.split_whitespace().collect();
            Ok(query_terms
                .iter()
                .any(|qt| doc_words.iter().any(|word| word.starts_with(qt))))
        }
    }
}

pub fn evaluate_all_filters(doc: &ConvexObject, filters: &[JsonValue]) -> Result<bool> {
    for filter in filters {
        let val = evaluate_filter(doc, filter)?;
        if !is_truthy(&val) {
            return Ok(false);
        }
    }
    Ok(true)
}

pub fn is_truthy(value: &ConvexValue) -> bool {
    match value {
        ConvexValue::Undefined | ConvexValue::Null => false,
        ConvexValue::Boolean(b) => *b,
        ConvexValue::Int64(n) => *n != 0,
        ConvexValue::CommitTsPlaceholder => true,
        ConvexValue::Float64(f) => *f != 0.0 && !f.is_nan(),
        ConvexValue::String(s) => !s.is_empty(),
        ConvexValue::Bytes(_)
        | ConvexValue::Array(_)
        | ConvexValue::Object(_)
        | ConvexValue::NonSimpleObject(_) => true,
    }
}

/// Evaluates a Convex `.filter()` AST expression against a document.
pub fn evaluate_filter(doc: &ConvexObject, filter: &JsonValue) -> Result<ConvexValue> {
    let Some(map) = filter.as_object() else {
        return Err(ConvexError::new(format!("not implemented: {filter}")));
    };

    if let Some(pair) = map.get("$eq") {
        let (l, r) = extract_binary(pair, filter)?;
        let lv = evaluate_filter(doc, l)?;
        let rv = evaluate_filter(doc, r)?;
        return Ok(ConvexValue::Boolean(
            compare_values(&lv, &rv) == Ordering::Equal,
        ));
    }
    if let Some(pair) = map.get("$neq") {
        let (l, r) = extract_binary(pair, filter)?;
        let lv = evaluate_filter(doc, l)?;
        let rv = evaluate_filter(doc, r)?;
        return Ok(ConvexValue::Boolean(
            compare_values(&lv, &rv) != Ordering::Equal,
        ));
    }
    if let Some(children) = map.get("$and") {
        let arr = children
            .as_array()
            .ok_or_else(|| ConvexError::new(format!("not implemented: {filter}")))?;
        for child in arr {
            if !is_truthy(&evaluate_filter(doc, child)?) {
                return Ok(ConvexValue::Boolean(false));
            }
        }
        return Ok(ConvexValue::Boolean(true));
    }
    if let Some(children) = map.get("$or") {
        let arr = children
            .as_array()
            .ok_or_else(|| ConvexError::new(format!("not implemented: {filter}")))?;
        for child in arr {
            if is_truthy(&evaluate_filter(doc, child)?) {
                return Ok(ConvexValue::Boolean(true));
            }
        }
        return Ok(ConvexValue::Boolean(false));
    }
    if let Some(child) = map.get("$not") {
        let val = evaluate_filter(doc, child)?;
        return Ok(ConvexValue::Boolean(!is_truthy(&val)));
    }
    if let Some(pair) = map.get("$gt") {
        let (l, r) = extract_binary(pair, filter)?;
        let lv = evaluate_filter(doc, l)?;
        let rv = evaluate_filter(doc, r)?;
        return Ok(ConvexValue::Boolean(js_relational_cmp(&lv, &rv, |o| {
            o == Ordering::Greater
        })));
    }
    if let Some(pair) = map.get("$gte") {
        let (l, r) = extract_binary(pair, filter)?;
        let lv = evaluate_filter(doc, l)?;
        let rv = evaluate_filter(doc, r)?;
        return Ok(ConvexValue::Boolean(js_relational_cmp(&lv, &rv, |o| {
            o != Ordering::Less
        })));
    }
    if let Some(pair) = map.get("$lt") {
        let (l, r) = extract_binary(pair, filter)?;
        let lv = evaluate_filter(doc, l)?;
        let rv = evaluate_filter(doc, r)?;
        return Ok(ConvexValue::Boolean(js_relational_cmp(&lv, &rv, |o| {
            o == Ordering::Less
        })));
    }
    if let Some(pair) = map.get("$lte") {
        let (l, r) = extract_binary(pair, filter)?;
        let lv = evaluate_filter(doc, l)?;
        let rv = evaluate_filter(doc, r)?;
        return Ok(ConvexValue::Boolean(js_relational_cmp(&lv, &rv, |o| {
            o != Ordering::Greater
        })));
    }
    if let Some(pair) = map.get("$add") {
        let (l, r) = extract_binary(pair, filter)?;
        let lv = evaluate_filter(doc, l)?;
        let rv = evaluate_filter(doc, r)?;
        return Ok(numeric_binary(&lv, &rv, ArithOp::Add));
    }
    if let Some(pair) = map.get("$sub") {
        let (l, r) = extract_binary(pair, filter)?;
        let lv = evaluate_filter(doc, l)?;
        let rv = evaluate_filter(doc, r)?;
        return Ok(numeric_binary(&lv, &rv, ArithOp::Sub));
    }
    if let Some(pair) = map.get("$mul") {
        let (l, r) = extract_binary(pair, filter)?;
        let lv = evaluate_filter(doc, l)?;
        let rv = evaluate_filter(doc, r)?;
        return Ok(numeric_binary(&lv, &rv, ArithOp::Mul));
    }
    if let Some(pair) = map.get("$div") {
        let (l, r) = extract_binary(pair, filter)?;
        let lv = evaluate_filter(doc, l)?;
        let rv = evaluate_filter(doc, r)?;
        return Ok(numeric_binary(&lv, &rv, ArithOp::Div));
    }
    if let Some(pair) = map.get("$mod") {
        let (l, r) = extract_binary(pair, filter)?;
        let lv = evaluate_filter(doc, l)?;
        let rv = evaluate_filter(doc, r)?;
        return Ok(numeric_binary(&lv, &rv, ArithOp::Mod));
    }
    if let Some(child) = map.get("$neg") {
        let val = evaluate_filter(doc, child)?;
        return Ok(match val {
            ConvexValue::Float64(n) => ConvexValue::Float64(-n),
            ConvexValue::Int64(n) => ConvexValue::Int64(n.wrapping_neg()),
            _ => ConvexValue::Float64(f64::NAN),
        });
    }
    if let Some(field) = map.get("$field") {
        let path = field
            .as_str()
            .ok_or_else(|| ConvexError::new(format!("not implemented: {filter}")))?;
        return Ok(evaluate_field_path(path, doc));
    }
    if let Some(lit) = map.get("$literal") {
        return evaluate_query_value(lit);
    }

    Err(ConvexError::new(format!("not implemented: {filter}")))
}

fn extract_binary<'a>(
    pair: &'a JsonValue,
    filter: &JsonValue,
) -> Result<(&'a JsonValue, &'a JsonValue)> {
    let arr = pair
        .as_array()
        .filter(|a| a.len() == 2)
        .ok_or_else(|| ConvexError::new(format!("not implemented: {filter}")))?;
    Ok((&arr[0], &arr[1]))
}

#[derive(Clone, Copy)]
enum ArithOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
}

fn numeric_binary(l: &ConvexValue, r: &ConvexValue, op: ArithOp) -> ConvexValue {
    match (l, r) {
        (ConvexValue::Int64(a), ConvexValue::Int64(b)) => match op {
            ArithOp::Add => ConvexValue::Int64(a.wrapping_add(*b)),
            ArithOp::Sub => ConvexValue::Int64(a.wrapping_sub(*b)),
            ArithOp::Mul => ConvexValue::Int64(a.wrapping_mul(*b)),
            ArithOp::Div => {
                if *b == 0 {
                    ConvexValue::Float64(f64::NAN)
                } else {
                    ConvexValue::Int64(a.wrapping_div(*b))
                }
            }
            ArithOp::Mod => {
                if *b == 0 {
                    ConvexValue::Float64(f64::NAN)
                } else {
                    ConvexValue::Int64(a.wrapping_rem(*b))
                }
            }
        },
        (ConvexValue::String(a), ConvexValue::String(b)) if matches!(op, ArithOp::Add) => {
            ConvexValue::String(format!("{a}{b}"))
        }
        _ => {
            let a = to_js_number(l);
            let b = to_js_number(r);
            let res = match op {
                ArithOp::Add => a + b,
                ArithOp::Sub => a - b,
                ArithOp::Mul => a * b,
                ArithOp::Div => a / b,
                ArithOp::Mod => a % b,
            };
            ConvexValue::Float64(res)
        }
    }
}

fn to_js_number(v: &ConvexValue) -> f64 {
    match v {
        ConvexValue::Float64(n) => *n,
        ConvexValue::Int64(n) => *n as f64,
        ConvexValue::Boolean(b) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        ConvexValue::Null => 0.0,
        _ => f64::NAN,
    }
}

/// JS-compatible relational comparison (`>`, `>=`, `<`, `<=`) as used by `evaluateFilter`.
fn js_relational_cmp(
    l: &ConvexValue,
    r: &ConvexValue,
    pred: impl FnOnce(Ordering) -> bool,
) -> bool {
    let ord = match (l, r) {
        (ConvexValue::Undefined, _) | (_, ConvexValue::Undefined) => return false,
        (ConvexValue::Float64(a), ConvexValue::Float64(b)) => a.partial_cmp(b),
        (ConvexValue::Int64(a), ConvexValue::Int64(b)) => Some(a.cmp(b)),
        (ConvexValue::Int64(a), ConvexValue::Float64(b)) => cmp_i64_f64(*a, *b),
        (ConvexValue::Float64(a), ConvexValue::Int64(b)) => {
            cmp_i64_f64(*b, *a).map(Ordering::reverse)
        }
        (ConvexValue::String(a), ConvexValue::String(b)) => {
            Some(a.encode_utf16().cmp(b.encode_utf16()))
        }
        (ConvexValue::Boolean(a), ConvexValue::Boolean(b)) => Some(a.cmp(b)),
        (ConvexValue::Null, ConvexValue::Float64(b)) => (0.0_f64).partial_cmp(b),
        (ConvexValue::Float64(a), ConvexValue::Null) => a.partial_cmp(&0.0_f64),
        (ConvexValue::Null, ConvexValue::Int64(b)) => Some(0_i64.cmp(b)),
        (ConvexValue::Int64(a), ConvexValue::Null) => Some(a.cmp(&0_i64)),
        (ConvexValue::Null, ConvexValue::Null) => Some(Ordering::Equal),
        _ => return false,
    };
    ord.is_some_and(pred)
}

fn cmp_i64_f64(a: i64, b: f64) -> Option<Ordering> {
    if b.is_nan() {
        return None;
    }
    if b.is_infinite() {
        return Some(if b.is_sign_positive() {
            Ordering::Less
        } else {
            Ordering::Greater
        });
    }
    // 2^63 is exactly representable as f64 (9223372036854775808.0).
    const TWO_POW_63: f64 = 9_223_372_036_854_775_808.0;
    if b >= TWO_POW_63 {
        return Some(Ordering::Less);
    }
    if b < -TWO_POW_63 {
        return Some(Ordering::Greater);
    }
    let b_trunc = b.trunc();
    let b_int = b_trunc as i64;
    match a.cmp(&b_int) {
        Ordering::Equal => {
            let frac = b - b_trunc;
            if frac > 0.0 {
                Some(Ordering::Less)
            } else if frac < 0.0 {
                Some(Ordering::Greater)
            } else {
                Some(Ordering::Equal)
            }
        }
        other => Some(other),
    }
}

/// Validates index range expression order and field names, matching `validateIndexRangeExpression`.
pub fn validate_index_range_expression(
    range: &[SerializedRangeExpression],
    fields: &[String],
) -> Result<()> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum State {
        Eq,
        Gt,
        Lt,
        Done,
    }

    let mut field_index: usize = 0;
    let mut state = State::Eq;

    for (filter_index, filter) in range.iter().enumerate() {
        if state == State::Done {
            return Err(ConvexError::new(format!(
                "Incorrect operator used in `withIndex`, cannot chain more operators after both `.gt` and `.lt` were already used, got `{}`.",
                print_index_operator(filter)
            )));
        }

        let filter_type = match filter.kind {
            RangeOpKind::Gt | RangeOpKind::Gte => State::Gt,
            RangeOpKind::Lt | RangeOpKind::Lte => State::Lt,
            RangeOpKind::Eq => State::Eq,
        };

        match (state, filter_type) {
            (State::Eq, State::Eq | State::Gt | State::Lt) => {
                let expected = fields.get(field_index).map(String::as_str);
                if expected == Some(filter.field_path.as_str()) {
                    field_index += 1;
                    state = filter_type;
                    continue;
                }
                let expected_str = expected.unwrap_or("undefined");
                return Err(ConvexError::new(format!(
                    "Incorrect field used in `withIndex`, expected \"{expected_str}\", got \"{}\"",
                    filter.field_path
                )));
            }
            (State::Lt, State::Gt) | (State::Gt, State::Lt) => {
                if field_index > 0
                    && fields.get(field_index - 1).map(String::as_str)
                        == Some(filter.field_path.as_str())
                {
                    state = State::Done;
                    continue;
                }
                let expected_str = field_index
                    .checked_sub(1)
                    .and_then(|idx| fields.get(idx))
                    .map(String::as_str)
                    .unwrap_or("undefined");
                return Err(ConvexError::new(format!(
                    "Incorrect field used in `withIndex`, `.gt` and `.lt` must operate on the same field, expected \"{expected_str}\", got \"{}\"",
                    filter.field_path
                )));
            }
            _ => {
                let prev = range[filter_index - 1].kind.as_lower_str();
                let curr = filter.kind.as_lower_str();
                return Err(ConvexError::new(format!(
                    "Incorrect operator used in `withIndex`, cannot chain `.{curr}()` after `.{prev}()`"
                )));
            }
        }
    }

    Ok(())
}

fn print_index_operator(filter: &SerializedRangeExpression) -> String {
    let val = serde_json::to_string(&filter.value).unwrap_or_else(|_| "null".to_string());
    format!(
        ".{}({}, {})",
        filter.kind.as_lower_str(),
        filter.field_path,
        val
    )
}

/// Encodes a pagination cursor identically to `DatabaseFake._encodeCursor`.
pub fn encode_cursor(doc: &ConvexObject, field_paths: &[String]) -> String {
    let encoded_keys: Vec<JsonValue> = field_paths
        .iter()
        .map(|fp| {
            let val = evaluate_field_path(fp, doc);
            match val {
                ConvexValue::Undefined => JsonValue::Null,
                other => {
                    let wire = to_convex_json(&other);
                    JsonValue::String(serde_json::to_string(&wire).unwrap_or_default())
                }
            }
        })
        .collect();
    serde_json::to_string(&encoded_keys).unwrap_or_else(|_| "[]".to_string())
}

/// Decodes a pagination cursor identically to `parseCursor` in `DatabaseFake.paginate`.
pub fn decode_cursor(cursor: &str) -> Result<Vec<ConvexValue>> {
    let arr: Vec<JsonValue> = serde_json::from_str(cursor)
        .map_err(|e| ConvexError::new(format!("Invalid pagination cursor: {e}")))?;
    let mut keys = Vec::with_capacity(arr.len());
    for item in arr {
        if item.is_null() {
            keys.push(ConvexValue::Undefined);
        } else {
            let s = item
                .as_str()
                .ok_or_else(|| ConvexError::new("Invalid pagination cursor entry"))?;
            let inner: JsonValue = serde_json::from_str(s)
                .map_err(|e| ConvexError::new(format!("Invalid pagination cursor value: {e}")))?;
            keys.push(from_convex_json(&inner, false)?);
        }
    }
    Ok(keys)
}

pub fn doc_cmp_cursor(
    doc: &ConvexObject,
    cursor_keys: &[ConvexValue],
    field_paths: &[String],
    order: SortOrder,
) -> Ordering {
    for (fp, cursor_val) in field_paths.iter().zip(cursor_keys.iter()) {
        let doc_val = evaluate_field_path(fp, doc);
        let cmp = compare_values(&doc_val, cursor_val);
        if cmp != Ordering::Equal {
            return match order {
                SortOrder::Asc => cmp,
                SortOrder::Desc => cmp.reverse(),
            };
        }
    }
    Ordering::Equal
}

pub fn cosine_similarity(vec_a: &[f64], vec_b: &[f64]) -> f64 {
    let mut dot_product = 0.0_f64;
    let mut norm_a = 0.0_f64;
    let mut norm_b = 0.0_f64;
    for (a, b) in vec_a.iter().zip(vec_b.iter()) {
        dot_product += a * b;
        norm_a += a * a;
        norm_b += b * b;
    }
    if norm_a == 0.0 || norm_b == 0.0 {
        0.0
    } else {
        dot_product / (norm_a.sqrt() * norm_b.sqrt())
    }
}
