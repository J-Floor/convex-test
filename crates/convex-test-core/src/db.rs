use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};

use serde::Deserialize;
use serde_json::Value as JsonValue;

use crate::error::{ConvexError, Result};
use crate::metrics::TransactionMetricsTracker;
use crate::query::{
    check_search_candidate_limit, cosine_similarity, decode_cursor, doc_cmp_cursor, encode_cursor,
    evaluate_all_filters, evaluate_filter, evaluate_range_filter, evaluate_search_filter,
    is_truthy, validate_index_range_expression, PaginateResult, QueryOperator, QuerySource,
    QueryStream, SerializedQuery, SortOrder, VectorSearchHit, END_CURSOR,
};
use crate::validator::{
    validate_field_names, validate_validator, validate_validator_definition, ValidatorJson,
};
use crate::value::{
    check_document_size, compare_values, evaluate_field_path, from_convex_json, get_document_size,
    is_valid_identifier, object_to_convex_json, resolve_committed_object, resolve_pending_object,
    table_name_from_id, ConvexObject, ConvexValue,
};

const TYPICAL_CONVEX_ID_LENGTH: usize = 32;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexDef {
    pub index_descriptor: String,
    pub fields: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VectorIndexDef {
    pub index_descriptor: String,
    pub vector_field: String,
    #[allow(dead_code)]
    pub dimensions: usize,
    #[allow(dead_code)]
    #[serde(default)]
    pub filter_fields: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TableSchema {
    #[serde(default)]
    pub indexes: Vec<IndexDef>,
    #[serde(default)]
    pub vector_indexes: Vec<VectorIndexDef>,
    pub document_type: ValidatorJson,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportedSchema {
    pub schema_validation: bool,
    pub tables: HashMap<String, TableSchema>,
}

#[derive(Debug, Clone)]
pub struct StoredBlob {
    pub bytes: Vec<u8>,
    pub content_type: Option<String>,
}

pub struct PaginateOptions<'a> {
    pub query: &'a SerializedQuery,
    pub cursor: Option<&'a str>,
    pub end_cursor: Option<&'a str>,
    pub page_size: usize,
    pub maximum_rows_read: Option<usize>,
    pub maximum_bytes_read: Option<usize>,
}

/// In-memory database state for a single Convex component (root or registered component).
#[derive(Debug)]
pub struct ComponentDb {
    component_path: String,
    documents: HashMap<String, ConvexObject>,
    /// Committed document IDs per table, keyed by monotonic numeric ID prefix for insertion order.
    table_ids: HashMap<String, BTreeMap<u64, String>>,
    storage: HashMap<String, StoredBlob>,
    next_query_id: u64,
    next_doc_id: u64,
    last_creation_time: f64,
    query_results: HashMap<u64, QueryStream>,
    /// Nested transaction staged writes. `None` value represents a deleted document.
    writes: Vec<HashMap<String, Option<ConvexObject>>>,
    /// Stash stack for `snapshotQuery` (`stashWrites` / `restoreWrites`).
    stashed_writes: Vec<Vec<HashMap<String, Option<ConvexObject>>>>,
    /// Nested transaction staged storage files.
    pending_files: Vec<HashMap<String, StoredBlob>>,
    schema: Option<ExportedSchema>,
}

struct ResolvedQuerySource {
    sorted_docs: Vec<ConvexObject>,
    filters: Vec<JsonValue>,
    limit: Option<usize>,
    field_paths_to_sort_by: Vec<String>,
    order: SortOrder,
}

impl ComponentDb {
    pub fn new(schema: Option<ExportedSchema>, component_path: String) -> Result<Self> {
        let db = Self {
            component_path,
            documents: HashMap::new(),
            table_ids: HashMap::new(),
            storage: HashMap::new(),
            next_query_id: 1,
            next_doc_id: 10_000,
            last_creation_time: 0.0,
            query_results: HashMap::new(),
            writes: Vec::new(),
            stashed_writes: Vec::new(),
            pending_files: Vec::new(),
            schema,
        };
        db.validate_schema()?;
        Ok(db)
    }

    pub fn component_path(&self) -> &str {
        &self.component_path
    }

    fn validate_schema(&self) -> Result<()> {
        let Some(schema) = &self.schema else {
            return Ok(());
        };
        for (table_name, table) in &schema.tables {
            if !is_valid_identifier(table_name) {
                return Err(ConvexError::new(format!(
                    "Table names must be valid identifiers, got \"{table_name}\""
                )));
            }
            validate_field_names(&table.document_type)?;
            validate_validator_definition(&table.document_type)?;
            for index in &table.indexes {
                if !is_valid_identifier(&index.index_descriptor) {
                    return Err(ConvexError::new(format!(
                        "Index names must be valid identifiers, got \"{}\"",
                        index.index_descriptor
                    )));
                }
            }
        }
        Ok(())
    }

    pub fn start_transaction(&mut self) {
        self.writes.push(HashMap::new());
        self.pending_files.push(HashMap::new());
    }

    pub fn get(
        &self,
        table_name: Option<&JsonValue>,
        id_val: &JsonValue,
    ) -> Result<Option<ConvexObject>> {
        let id = validate_id(table_name, id_val)?;
        Ok(self.get_by_id(id).cloned())
    }

    pub fn get_by_id(&self, id: &str) -> Option<&ConvexObject> {
        for layer in self.writes.iter().rev() {
            if let Some(write) = layer.get(id) {
                return write.as_ref();
            }
        }
        self.documents.get(id)
    }

    fn generate_id(&mut self, table: &str) -> String {
        let counter_str = self.next_doc_id.to_string();
        let pad_len = TYPICAL_CONVEX_ID_LENGTH.saturating_sub(table.len());
        let id = if counter_str.len() < pad_len {
            let zeros = "0".repeat(pad_len - counter_str.len());
            format!("{zeros}{counter_str}{table}")
        } else {
            format!("{counter_str}{table}")
        };
        self.next_doc_id += 1;
        id
    }

    pub fn store_file(&mut self, storage_id: &str, blob: StoredBlob) -> Result<()> {
        let Some(top) = self.pending_files.last_mut() else {
            return Err(ConvexError::new(format!(
                "File stored outside of transaction {storage_id}"
            )));
        };
        top.insert(storage_id.to_string(), blob);
        Ok(())
    }

    pub fn get_file(&self, storage_id: &str) -> Result<Option<&StoredBlob>> {
        let id_json = JsonValue::String(storage_id.to_string());
        let table_json = JsonValue::String("_storage".to_string());
        let doc = self.get(Some(&table_json), &id_json)?;
        if doc.is_none() {
            return Ok(None);
        }
        if let Some(pending) = self.pending_file(storage_id) {
            return Ok(Some(pending));
        }
        Ok(self.storage.get(storage_id))
    }

    pub fn is_pending_file(&self, storage_id: &str) -> bool {
        self.pending_file(storage_id).is_some()
    }

    fn pending_file(&self, storage_id: &str) -> Option<&StoredBlob> {
        for layer in self.pending_files.iter().rev() {
            if let Some(blob) = layer.get(storage_id) {
                return Some(blob);
            }
        }
        None
    }

    fn add_write(&mut self, id: String, new_value: Option<ConvexObject>) -> Result<()> {
        let Some(top) = self.writes.last_mut() else {
            return Err(ConvexError::new(format!(
                "Write outside of transaction {id}"
            )));
        };
        top.insert(id, new_value);
        Ok(())
    }

    pub fn insert(&mut self, table: &str, value_json: &JsonValue, now_ms: f64) -> Result<String> {
        let parsed = from_convex_json(value_json, false)?;
        let ConvexValue::Object(mut fields) = parsed else {
            return Err(ConvexError::new(format!(
                "Invalid argument `value` in `db.insert`, expected object but got {}",
                parsed.format_js_string()
            )));
        };
        self.validate_doc(table, &fields)?;
        let id = self.generate_id(table);
        let creation_time = if now_ms <= self.last_creation_time {
            self.last_creation_time + 0.001
        } else {
            now_ms
        };
        fields.insert("_id".to_string(), ConvexValue::String(id.clone()));
        fields.insert(
            "_creationTime".to_string(),
            ConvexValue::Float64(creation_time),
        );
        check_document_size(table, &fields)?;
        self.last_creation_time = creation_time;
        self.add_write(id.clone(), Some(fields))?;
        Ok(id)
    }

    pub fn patch(
        &mut self,
        table_name: Option<&JsonValue>,
        id_val: &JsonValue,
        value_json: &JsonValue,
    ) -> Result<()> {
        let id = validate_id(table_name, id_val)?.to_string();
        let Some(value_map) = value_json.as_object() else {
            return Err(ConvexError::new(format!(
                "Invalid argument `value` in `db.patch`, expected object but got '{}': {}",
                json_typeof(value_json),
                json_js_string(value_json)
            )));
        };

        let document = self.get_by_id(&id).cloned().ok_or_else(|| {
            ConvexError::new(format!("Patch on non-existent document with ID \"{id}\""))
        })?;

        let doc_id = document
            .get("_id")
            .and_then(ConvexValue::as_str)
            .unwrap_or(&id)
            .to_string();
        let doc_creation_time = document
            .get("_creationTime")
            .and_then(ConvexValue::as_f64)
            .unwrap_or(0.0);

        check_system_field_matches(value_map, &doc_id, doc_creation_time)?;

        let mut merged = document;
        merged.remove("_id");
        merged.remove("_creationTime");

        for (k, v) in value_map {
            if k == "_id" || k == "_creationTime" {
                continue;
            }
            let evaluated = from_convex_json(v, true)?;
            if matches!(evaluated, ConvexValue::Undefined) {
                merged.remove(k);
            } else {
                merged.insert(k.clone(), evaluated);
            }
        }

        let table = table_name_from_id(&doc_id)
            .ok_or_else(|| ConvexError::new(format!("Invalid document ID \"{doc_id}\"")))?
            .to_string();
        self.validate_doc(&table, &merged)?;

        merged.insert("_id".to_string(), ConvexValue::String(doc_id));
        merged.insert(
            "_creationTime".to_string(),
            ConvexValue::Float64(doc_creation_time),
        );
        check_document_size(&table, &merged)?;
        self.add_write(id, Some(merged))
    }

    pub fn replace(
        &mut self,
        table_name: Option<&JsonValue>,
        id_val: &JsonValue,
        value_json: &JsonValue,
    ) -> Result<()> {
        let id = validate_id(table_name, id_val)?.to_string();
        let Some(value_map) = value_json.as_object() else {
            return Err(ConvexError::new(format!(
                "Invalid argument `value` in `db.replace`, expected object but got '{}': {}",
                json_typeof(value_json),
                json_js_string(value_json)
            )));
        };

        let document = self.get_by_id(&id).cloned().ok_or_else(|| {
            ConvexError::new(format!("Replace on non-existent document with ID \"{id}\""))
        })?;

        let doc_id = document
            .get("_id")
            .and_then(ConvexValue::as_str)
            .unwrap_or(&id)
            .to_string();
        let doc_creation_time = document
            .get("_creationTime")
            .and_then(ConvexValue::as_f64)
            .unwrap_or(0.0);

        check_system_field_matches(value_map, &doc_id, doc_creation_time)?;

        let mut replacement = ConvexObject::new();
        for (k, v) in value_map {
            if k == "_id" || k == "_creationTime" {
                continue;
            }
            let evaluated = from_convex_json(v, true)?;
            if !matches!(evaluated, ConvexValue::Undefined) {
                replacement.insert(k.clone(), evaluated);
            }
        }

        let table = table_name_from_id(&doc_id)
            .ok_or_else(|| ConvexError::new(format!("Invalid document ID \"{doc_id}\"")))?
            .to_string();
        self.validate_doc(&table, &replacement)?;

        replacement.insert("_id".to_string(), ConvexValue::String(doc_id));
        replacement.insert(
            "_creationTime".to_string(),
            ConvexValue::Float64(doc_creation_time),
        );
        check_document_size(&table, &replacement)?;
        self.add_write(id, Some(replacement))
    }

    pub fn delete(&mut self, table_name: Option<&JsonValue>, id_val: &JsonValue) -> Result<()> {
        let id = validate_id(table_name, id_val)?.to_string();
        if self.get_by_id(&id).is_none() {
            return Err(ConvexError::new("Delete on non-existent doc"));
        }
        self.add_write(id, None)
    }

    pub fn commit(&mut self, commit_ts: Option<i64>) -> Result<()> {
        let last_writes = self
            .writes
            .pop()
            .ok_or_else(|| ConvexError::new("Transaction already committed or rolled back"))?;

        for (id, write) in last_writes {
            if self.writes.is_empty() {
                let table_name = table_name_from_id(&id).unwrap_or("").to_string();
                let seq = doc_seq_from_id(&id);
                match write {
                    None => {
                        self.documents.remove(&id);
                        self.storage.remove(&id);
                        if let Some(ids) = self.table_ids.get_mut(&table_name) {
                            ids.remove(&seq);
                        }
                    }
                    Some(doc) => {
                        let resolved = match commit_ts {
                            None => doc,
                            Some(ts) => resolve_committed_object(&doc, ts),
                        };
                        self.documents.insert(id.clone(), resolved);
                        self.table_ids
                            .entry(table_name)
                            .or_default()
                            .insert(seq, id);
                    }
                }
            } else {
                self.add_write(id, write)?;
            }
        }

        let last_files = self
            .pending_files
            .pop()
            .ok_or_else(|| ConvexError::new("Transaction already committed or rolled back"))?;
        for (id, file) in last_files {
            // Drop files whose `_storage` document was deleted before commit.
            if self.get_by_id(&id).is_none() {
                continue;
            }
            if self.pending_files.is_empty() {
                self.storage.insert(id, file);
            } else {
                self.store_file(&id, file)?;
            }
        }

        Ok(())
    }

    pub fn rollback_writes(&mut self) -> Result<()> {
        if self.writes.is_empty() {
            return Err(ConvexError::new(
                "Transaction already committed or rolled back",
            ));
        }
        self.writes.pop();
        self.pending_files.pop();
        Ok(())
    }

    pub fn stash_writes(&mut self) {
        let current = std::mem::take(&mut self.writes);
        self.stashed_writes.push(current);
    }

    pub fn restore_writes(&mut self) {
        if let Some(stashed) = self.stashed_writes.pop() {
            self.writes = stashed;
        }
    }

    fn validate_doc(&self, table_name: &str, doc: &ConvexObject) -> Result<()> {
        let Some(schema) = &self.schema else {
            return Ok(());
        };
        if !schema.schema_validation {
            return Ok(());
        }
        let Some(table) = schema.tables.get(table_name) else {
            return Ok(());
        };
        let resolved = resolve_pending_object(doc);
        validate_validator(&table.document_type, &ConvexValue::Object(resolved))
    }

    fn iterate_table_docs(&self, table_name: &str) -> Vec<ConvexObject> {
        let mut ids: BTreeMap<u64, String> =
            self.table_ids.get(table_name).cloned().unwrap_or_default();

        for layer in &self.writes {
            for id in layer.keys() {
                if table_name_from_id(id) == Some(table_name) {
                    ids.insert(doc_seq_from_id(id), id.clone());
                }
            }
        }

        let mut docs = Vec::with_capacity(ids.len());
        for id in ids.values() {
            if let Some(doc) = self.get_by_id(id) {
                docs.push(doc.clone());
            }
        }
        docs
    }

    fn resolve_query_source(&self, query: &SerializedQuery) -> Result<ResolvedQuerySource> {
        let mut results: Vec<ConvexObject> = Vec::new();
        let field_paths_to_sort_by: Vec<String>;
        let order: SortOrder;

        match &query.source {
            QuerySource::FullTableScan {
                table_name,
                order: src_order,
            } => {
                results = self.iterate_table_docs(table_name);
                order = src_order.unwrap_or(SortOrder::Asc);
                field_paths_to_sort_by = vec!["_creationTime".to_string()];
            }
            QuerySource::IndexRange {
                index_name: full_index_name,
                range,
                order: src_order,
            } => {
                let (table_name, index_name) = split_table_and_index(full_index_name)?;
                order = src_order.unwrap_or(SortOrder::Asc);
                let fields: Vec<String> = if index_name == "by_creation_time" {
                    vec!["_creationTime".to_string(), "_id".to_string()]
                } else if index_name == "by_id" {
                    vec!["_id".to_string()]
                } else {
                    let index = self
                        .schema
                        .as_ref()
                        .and_then(|s| s.tables.get(table_name))
                        .and_then(|t| {
                            t.indexes
                                .iter()
                                .find(|idx| idx.index_descriptor == index_name)
                        })
                        .ok_or_else(|| {
                            ConvexError::new(format!(
                                "Cannot use index \"{index_name}\" for table \"{table_name}\" because it is not declared in the schema."
                            ))
                        })?;
                    let mut f = index.fields.clone();
                    f.push("_creationTime".to_string());
                    f.push("_id".to_string());
                    f
                };

                validate_index_range_expression(range, &fields)?;

                for doc in self.iterate_table_docs(table_name) {
                    let mut matched = true;
                    for expr in range {
                        if !evaluate_range_filter(&doc, expr)? {
                            matched = false;
                            break;
                        }
                    }
                    if matched {
                        results.push(doc);
                    }
                }
                field_paths_to_sort_by = fields;
            }
            QuerySource::Search {
                index_name: full_index_name,
                filters,
            } => {
                let (table_name, _) = split_table_and_index(full_index_name)?;
                for doc in self.iterate_table_docs(table_name) {
                    let mut matched = true;
                    for filter in filters {
                        if !evaluate_search_filter(&doc, filter)? {
                            matched = false;
                            break;
                        }
                    }
                    if matched {
                        results.push(doc);
                    }
                }
                field_paths_to_sort_by = Vec::new();
                order = SortOrder::Asc;
            }
        }

        let mut filters = Vec::new();
        let mut limit = None;
        for op in &query.operators {
            match op {
                QueryOperator::Filter { filter } => filters.push(filter.clone()),
                QueryOperator::Limit { limit: lim } => {
                    if limit.is_none() {
                        limit = Some(*lim);
                    }
                }
            }
        }

        if !field_paths_to_sort_by.is_empty() {
            results.sort_by(|a, b| {
                for fp in &field_paths_to_sort_by {
                    let va = evaluate_field_path(fp, a);
                    let vb = evaluate_field_path(fp, b);
                    let cmp = compare_values(&va, &vb);
                    if cmp != Ordering::Equal {
                        return match order {
                            SortOrder::Asc => cmp,
                            SortOrder::Desc => cmp.reverse(),
                        };
                    }
                }
                Ordering::Equal
            });
        }

        Ok(ResolvedQuerySource {
            sorted_docs: results,
            filters,
            limit,
            field_paths_to_sort_by,
            order,
        })
    }

    pub fn start_query(&mut self, query: &SerializedQuery) -> Result<u64> {
        let resolved = self.resolve_query_source(query)?;
        let id = self.next_query_id;
        self.next_query_id += 1;
        let is_search = matches!(query.source, QuerySource::Search { .. });
        self.query_results.insert(
            id,
            QueryStream {
                sorted_docs: resolved.sorted_docs,
                filters: resolved.filters,
                limit: resolved.limit,
                is_search,
                scanned: 0,
                returned: 0,
            },
        );
        Ok(id)
    }

    pub fn query_next(&mut self, query_id: u64) -> Result<Option<ConvexObject>> {
        let stream = self
            .query_results
            .get_mut(&query_id)
            .ok_or_else(|| ConvexError::new("Bad queryId"))?;
        stream.next_doc()
    }

    pub fn query_cleanup(&mut self, query_id: Option<u64>) {
        if let Some(id) = query_id {
            self.query_results.remove(&id);
        }
    }

    pub fn paginate(
        &self,
        opts: PaginateOptions<'_>,
        mut tracker: Option<&mut TransactionMetricsTracker>,
    ) -> Result<PaginateResult> {
        let resolved = self.resolve_query_source(opts.query)?;
        let sorted_docs = resolved.sorted_docs;
        let filters = resolved.filters;
        let order = resolved.order;
        let is_search = matches!(opts.query.source, QuerySource::Search { .. });

        let mut cursor_fields = resolved.field_paths_to_sort_by;
        if !cursor_fields.iter().any(|f| f == "_id") {
            cursor_fields.push("_id".to_string());
        }

        let cursor_keys = match opts.cursor {
            Some(c) if !c.is_empty() && c != END_CURSOR => Some(decode_cursor(c)?),
            _ => None,
        };
        let has_end_boundary =
            matches!(opts.end_cursor, Some(ec) if !ec.is_empty() && ec != END_CURSOR);
        let end_cursor_keys = if has_end_boundary {
            opts.end_cursor.map(decode_cursor).transpose()?
        } else {
            None
        };
        let has_any_end_cursor = matches!(opts.end_cursor, Some(ec) if !ec.is_empty());

        let mut page: Vec<JsonValue> = Vec::new();
        let mut is_in_page = opts.cursor.is_none();
        let mut continue_cursor = END_CURSOR.to_string();
        let mut split_cursor: Option<String> = None;
        let mut page_status: Option<String> = None;
        let mut rows_read: usize = 0;
        let mut bytes_read: usize = 0;
        let mut stopped_at_limit = false;
        let mut read_doc_cursors: Vec<String> = Vec::new();

        for (i, doc) in sorted_docs.iter().enumerate() {
            let is_last_doc = i == sorted_docs.len() - 1;

            if !is_in_page {
                if opts.cursor == Some(END_CURSOR) {
                    continue;
                } else if let Some(ref ckeys) = cursor_keys {
                    if doc_cmp_cursor(doc, ckeys, &cursor_fields, order) == Ordering::Greater {
                        is_in_page = true;
                    } else {
                        continue;
                    }
                }
            }

            check_search_candidate_limit(is_search, rows_read)?;

            if has_end_boundary {
                if let Some(ref ekeys) = end_cursor_keys {
                    let cmp = doc_cmp_cursor(doc, ekeys, &cursor_fields, order);
                    if cmp != Ordering::Less {
                        if cmp == Ordering::Equal {
                            let doc_size = get_document_size(doc);
                            if let Some(ref mut t) = tracker {
                                t.track_read(doc_size)?;
                            }
                            rows_read += 1;
                            let encoded = encode_cursor(doc, &cursor_fields);
                            read_doc_cursors.push(encoded.clone());
                            if evaluate_all_filters(doc, &filters)? {
                                page.push(object_to_convex_json(doc));
                            }
                            continue_cursor = encoded;
                        }
                        break;
                    }
                }
            }

            let doc_size = get_document_size(doc);
            if let Some(ref mut t) = tracker {
                t.track_read(doc_size)?;
            }
            rows_read += 1;
            bytes_read += doc_size;
            let encoded = encode_cursor(doc, &cursor_fields);
            read_doc_cursors.push(encoded.clone());

            let mut hit_limit = false;
            if !has_any_end_cursor {
                if let Some(max_rows) = opts.maximum_rows_read {
                    if max_rows > 0 && rows_read >= max_rows {
                        hit_limit = true;
                    }
                }
                if let Some(max_bytes) = opts.maximum_bytes_read {
                    if max_bytes > 0 && bytes_read >= max_bytes {
                        hit_limit = true;
                    }
                }
            }

            if evaluate_all_filters(doc, &filters)? {
                page.push(object_to_convex_json(doc));
            }

            if hit_limit {
                page_status = Some("SplitRequired".to_string());
                continue_cursor = encoded;
                stopped_at_limit = true;
                break;
            }

            if !has_any_end_cursor && page.len() >= opts.page_size {
                stopped_at_limit = true;
                if !is_last_doc {
                    continue_cursor = encoded;
                }
                break;
            }
        }

        if !stopped_at_limit {
            check_search_candidate_limit(is_search, rows_read)?;
        }

        let is_done = continue_cursor == END_CURSOR;

        if page_status.as_deref() == Some("SplitRequired") && read_doc_cursors.len() >= 2 {
            let mid_idx = (read_doc_cursors.len() - 1) / 2;
            split_cursor = Some(read_doc_cursors[mid_idx].clone());
        } else if page_status.is_none()
            && rows_read > opts.page_size + 1
            && read_doc_cursors.len() >= 2
        {
            page_status = Some("SplitRecommended".to_string());
            let mid_idx = (read_doc_cursors.len() - 1) / 2;
            split_cursor = Some(read_doc_cursors[mid_idx].clone());
        }

        Ok(PaginateResult {
            page,
            is_done,
            continue_cursor,
            split_cursor,
            page_status,
        })
    }

    pub fn count(&self, table: &str) -> usize {
        self.iterate_table_docs(table).len()
    }

    pub fn vector_search(
        &self,
        table_and_index_name: &str,
        vector: &[f64],
        expressions: &[JsonValue],
        limit: usize,
    ) -> Result<Vec<VectorSearchHit>> {
        let (table_name, index_name) = split_table_and_index(table_and_index_name)?;
        let mut results = Vec::new();
        for doc in self.iterate_table_docs(table_name) {
            let mut matched = true;
            for expr in expressions {
                let val = evaluate_filter(&doc, expr)?;
                if !is_truthy(&val) {
                    matched = false;
                    break;
                }
            }
            if matched {
                results.push(doc);
            }
        }

        let vector_index = self
            .schema
            .as_ref()
            .and_then(|s| s.tables.get(table_name))
            .and_then(|t| {
                t.vector_indexes
                    .iter()
                    .find(|idx| idx.index_descriptor == index_name)
            })
            .ok_or_else(|| {
                ConvexError::new(format!(
                    "Cannot use vector index \"{index_name}\" for table \"{table_name}\" because it is not declared in the schema."
                ))
            })?;

        let vector_field = &vector_index.vector_field;
        let mut hits: Vec<VectorSearchHit> = Vec::with_capacity(results.len());
        for doc in results {
            let id = doc
                .get("_id")
                .and_then(ConvexValue::as_str)
                .unwrap_or("")
                .to_string();
            let doc_vec: Vec<f64> = match doc.get(vector_field) {
                Some(ConvexValue::Array(arr)) => arr
                    .iter()
                    .map(|v| match v {
                        ConvexValue::Float64(n) => *n,
                        ConvexValue::Int64(n) => *n as f64,
                        _ => 0.0,
                    })
                    .collect(),
                _ => Vec::new(),
            };
            let score = cosine_similarity(vector, &doc_vec);
            hits.push(VectorSearchHit {
                _id: id,
                _score: score,
            });
        }

        hits.sort_by(|a, b| b._score.total_cmp(&a._score));
        hits.truncate(limit);
        Ok(hits)
    }
}

fn split_table_and_index(full: &str) -> Result<(&str, &str)> {
    full.split_once('.')
        .ok_or_else(|| ConvexError::new(format!("Invalid index name \"{full}\"")))
}

fn doc_seq_from_id(id: &str) -> u64 {
    let digits_len = id.bytes().take_while(u8::is_ascii_digit).count();
    id[..digits_len].parse::<u64>().unwrap_or(0)
}

fn validate_id<'a>(expected_table: Option<&JsonValue>, id: &'a JsonValue) -> Result<&'a str> {
    let Some(id_str) = id.as_str() else {
        return Err(ConvexError::new(format!(
            "Invalid argument `id`, expected string but got '{}': {}",
            json_typeof(id),
            json_js_string(id)
        )));
    };

    let Some(table_val) = expected_table else {
        return Ok(id_str);
    };
    if table_val.is_null() {
        return Ok(id_str);
    }

    let Some(expected_table_name) = table_val.as_str() else {
        return Err(ConvexError::new(format!(
            "Invalid argument `tableName`, expected string but got '{}': {}",
            json_typeof(table_val),
            json_js_string(table_val)
        )));
    };

    let Some(actual_table_name) = table_name_from_id(id_str) else {
        return Err(ConvexError::new(format!(
            "Invalid argument `id`, expected ID value but got '{id_str}'"
        )));
    };

    if actual_table_name != expected_table_name {
        return Err(ConvexError::new(format!(
            "Invalid argument `id`, expected ID in table '{expected_table_name}' but got ID in table '{actual_table_name}'"
        )));
    }

    Ok(id_str)
}

fn check_system_field_matches(
    value_map: &serde_json::Map<String, JsonValue>,
    doc_id: &str,
    doc_creation_time: f64,
) -> Result<()> {
    if let Some(provided_id) = value_map.get("_id") {
        let is_undefined = provided_id
            .as_object()
            .is_some_and(|m| m.len() == 1 && m.contains_key("$undefined"));
        if !is_undefined && provided_id.as_str() != Some(doc_id) {
            return Err(ConvexError::new(format!(
                "Provided `_id` field value \"{}\" does not match the document ID \"{doc_id}\"",
                json_js_string(provided_id)
            )));
        }
    }
    if let Some(provided_ct) = value_map.get("_creationTime") {
        let is_undefined = provided_ct
            .as_object()
            .is_some_and(|m| m.len() == 1 && m.contains_key("$undefined"));
        if !is_undefined {
            let matches = provided_ct.as_f64().is_some_and(|n| n == doc_creation_time);
            if !matches {
                return Err(ConvexError::new(format!(
                    "Provided `_creationTime` field value {} does not match the document's creation time {}",
                    json_js_string(provided_ct),
                    ConvexValue::Float64(doc_creation_time).format_js_string()
                )));
            }
        }
    }
    Ok(())
}

fn json_typeof(v: &JsonValue) -> &'static str {
    match v {
        JsonValue::Null => "object",
        JsonValue::Bool(_) => "boolean",
        JsonValue::Number(_) => "number",
        JsonValue::String(_) => "string",
        JsonValue::Array(_) | JsonValue::Object(_) => "object",
    }
}

fn json_js_string(v: &JsonValue) -> String {
    match v {
        JsonValue::Null => "null".to_string(),
        JsonValue::Bool(b) => b.to_string(),
        JsonValue::Number(n) => n.to_string(),
        JsonValue::String(s) => s.clone(),
        JsonValue::Array(_) => v.to_string(),
        JsonValue::Object(_) => "[object Object]".to_string(),
    }
}
