use std::collections::{HashMap, HashSet};

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use serde_json::{Map, Value as JsonValue};
use sha2::{Digest, Sha256};

use crate::db::{ComponentDb, ExportedSchema, PaginateOptions, StoredBlob};
use crate::error::{ConvexError, Result};
use crate::metrics::{
    LimitsConfig, PartialTransactionMetrics, TransactionMetricsReport, TransactionMetricsTracker,
};
use crate::query::{PaginateResult, SerializedQuery, VectorSearchHit};
use crate::value::{
    from_convex_json, get_convex_size, get_document_size, has_pending_values,
    object_to_convex_json, to_convex_json, ConvexObject, ConvexValue,
};

pub const ROOT_COMPONENT_PATH: &str = "";

#[derive(Debug, Default)]
pub struct SchedulerState {
    pub pending_timer_count: u64,
}

#[derive(Debug)]
pub struct ConvexInstance {
    components: HashMap<String, ComponentDb>,
    limits_config: LimitsConfig,
    metrics_tracker: Option<TransactionMetricsTracker>,
    last_commit_ts: i64,
    udf_time: Option<f64>,
    files_read: Option<HashSet<String>>,
    tx_depth: usize,
    upload_token_counter: u64,
    scheduler: SchedulerState,
}

impl ConvexInstance {
    pub fn new(schema: Option<ExportedSchema>, limits_config: LimitsConfig) -> Result<Self> {
        let root_db = ComponentDb::new(schema, ROOT_COMPONENT_PATH.to_string())?;
        let mut components = HashMap::new();
        components.insert(ROOT_COMPONENT_PATH.to_string(), root_db);
        Ok(Self {
            components,
            limits_config,
            metrics_tracker: None,
            last_commit_ts: 0,
            udf_time: None,
            files_read: None,
            tx_depth: 0,
            upload_token_counter: 1,
            scheduler: SchedulerState::default(),
        })
    }

    pub fn register_component(
        &mut self,
        component_path: String,
        schema: Option<ExportedSchema>,
    ) -> Result<()> {
        let db = ComponentDb::new(schema, component_path.clone())?;
        self.components.insert(component_path, db);
        Ok(())
    }

    pub fn get_component(&self, component_path: &str) -> Result<&ComponentDb> {
        self.components.get(component_path).ok_or_else(|| {
            ConvexError::new(format!("Component \"{component_path}\" is not registered"))
        })
    }

    pub fn get_component_mut(&mut self, component_path: &str) -> Result<&mut ComponentDb> {
        self.components.get_mut(component_path).ok_or_else(|| {
            ConvexError::new(format!("Component \"{component_path}\" is not registered"))
        })
    }

    pub fn begin_transaction(
        &mut self,
        is_nested: bool,
        now_ms: f64,
        transaction_limits: Option<&PartialTransactionMetrics>,
    ) -> f64 {
        if !is_nested {
            // Round up in i128 arithmetic so a one-nanosecond commit clock tick
            // cannot disappear when converted to milliseconds.
            let min_ms = ((self.last_commit_ts as i128 + 999_999) / 1_000_000) as f64;
            let udf_time = if now_ms >= min_ms { now_ms } else { min_ms };
            self.udf_time = Some(udf_time);
            self.metrics_tracker = Some(TransactionMetricsTracker::new(self.limits_config.clone()));
            self.files_read = Some(HashSet::new());
        }
        for db in self.components.values_mut() {
            db.start_transaction();
        }
        if let Some(ref mut tracker) = self.metrics_tracker {
            tracker.start_transaction(transaction_limits);
        }
        self.tx_depth += 1;
        self.udf_time.unwrap_or(now_ms)
    }

    pub fn commit_transaction(&mut self, is_nested: bool, now_ms: f64) -> Result<Option<i64>> {
        if self.tx_depth == 0 {
            return Err(ConvexError::new("Transaction not started"));
        }
        let commit_ts = if !is_nested {
            let now_nanos = (now_ms as i64).saturating_mul(1_000_000);
            let ts = if now_nanos > self.last_commit_ts {
                now_nanos
            } else {
                self.last_commit_ts.saturating_add(1)
            };
            self.last_commit_ts = ts;
            Some(ts)
        } else {
            None
        };

        for db in self.components.values_mut() {
            db.commit(commit_ts)?;
        }
        if let Some(ref mut tracker) = self.metrics_tracker {
            tracker.commit()?;
        }
        self.end_transaction(is_nested)?;
        Ok(commit_ts)
    }

    pub fn rollback_transaction(&mut self, is_nested: bool) -> Result<()> {
        if self.tx_depth == 0 {
            return Err(ConvexError::new("Transaction not started"));
        }
        for db in self.components.values_mut() {
            db.rollback_writes()?;
        }
        if let Some(ref mut tracker) = self.metrics_tracker {
            tracker.rollback()?;
        }
        self.end_transaction(is_nested)
    }

    fn end_transaction(&mut self, is_nested: bool) -> Result<()> {
        if self.tx_depth == 0 {
            return Err(ConvexError::new("Transaction not started"));
        }
        self.tx_depth -= 1;
        if !is_nested {
            self.udf_time = None;
            self.metrics_tracker = None;
            self.files_read = None;
        }
        Ok(())
    }

    pub fn stash_writes(&mut self) {
        for db in self.components.values_mut() {
            db.stash_writes();
        }
    }

    pub fn restore_writes(&mut self) {
        for db in self.components.values_mut() {
            db.restore_writes();
        }
    }

    pub fn get_snapshot_ts(&self) -> Result<i64> {
        if self.tx_depth == 0 {
            return Err(ConvexError::new(
                "getSnapshotTs() can only be called from a query or mutation.",
            ));
        }
        Ok(self.last_commit_ts)
    }

    pub fn get_transaction_metrics(&self) -> Result<TransactionMetricsReport> {
        let Some(ref tracker) = self.metrics_tracker else {
            return Err(ConvexError::new(
                "getTransactionMetrics() can only be called from a query or mutation. It is not available in actions or outside of a Convex function.",
            ));
        };
        tracker.get_transaction_metrics()
    }

    pub fn db_get(
        &mut self,
        component_path: &str,
        table: Option<&JsonValue>,
        id: &JsonValue,
        track_metrics: bool,
    ) -> Result<Option<ConvexObject>> {
        if track_metrics {
            if let Some(ref mut tracker) = self.metrics_tracker {
                tracker.track_index_range()?;
            }
        }
        let doc = self.get_component(component_path)?.get(table, id)?;
        if track_metrics {
            if let Some(ref d) = doc {
                let size = get_document_size(d);
                if let Some(ref mut tracker) = self.metrics_tracker {
                    tracker.track_read(size)?;
                }
            }
        }
        Ok(doc)
    }

    pub fn db_insert(
        &mut self,
        component_path: &str,
        table: &str,
        value: &JsonValue,
        now_ms: f64,
        track_metrics: bool,
    ) -> Result<String> {
        let id = self
            .get_component_mut(component_path)?
            .insert(table, value, now_ms)?;
        if track_metrics {
            let size = self
                .get_component(component_path)?
                .get_by_id(&id)
                .map(|d| get_convex_size(&ConvexValue::Object(d.clone())))
                .unwrap_or(0);
            if let Some(ref mut tracker) = self.metrics_tracker {
                tracker.track_write(size)?;
            }
        }
        Ok(id)
    }

    pub fn db_patch(
        &mut self,
        component_path: &str,
        table: Option<&JsonValue>,
        id: &JsonValue,
        value: &JsonValue,
        track_metrics: bool,
    ) -> Result<()> {
        if track_metrics {
            let existing = self.get_component(component_path)?.get(table, id)?;
            if let Some(ref d) = existing {
                let size = get_document_size(d);
                if let Some(ref mut tracker) = self.metrics_tracker {
                    tracker.track_read(size)?;
                }
            }
        }
        self.get_component_mut(component_path)?
            .patch(table, id, value)?;
        if track_metrics {
            let id_str = id.as_str().unwrap_or("");
            let size = self
                .get_component(component_path)?
                .get_by_id(id_str)
                .map(|d| get_convex_size(&ConvexValue::Object(d.clone())))
                .unwrap_or(0);
            if let Some(ref mut tracker) = self.metrics_tracker {
                tracker.track_write(size)?;
            }
        }
        Ok(())
    }

    pub fn db_replace(
        &mut self,
        component_path: &str,
        table: Option<&JsonValue>,
        id: &JsonValue,
        value: &JsonValue,
        track_metrics: bool,
    ) -> Result<()> {
        if track_metrics {
            let existing = self.get_component(component_path)?.get(table, id)?;
            if let Some(ref d) = existing {
                let size = get_document_size(d);
                if let Some(ref mut tracker) = self.metrics_tracker {
                    tracker.track_read(size)?;
                }
            }
        }
        self.get_component_mut(component_path)?
            .replace(table, id, value)?;
        if track_metrics {
            let id_str = id.as_str().unwrap_or("");
            let size = self
                .get_component(component_path)?
                .get_by_id(id_str)
                .map(|d| get_convex_size(&ConvexValue::Object(d.clone())))
                .unwrap_or(0);
            if let Some(ref mut tracker) = self.metrics_tracker {
                tracker.track_write(size)?;
            }
        }
        Ok(())
    }

    pub fn db_delete(
        &mut self,
        component_path: &str,
        table: Option<&JsonValue>,
        id: &JsonValue,
        track_metrics: bool,
    ) -> Result<()> {
        if track_metrics {
            let existing = self.get_component(component_path)?.get(table, id)?;
            if let Some(ref d) = existing {
                let size = get_document_size(d);
                if let Some(ref mut tracker) = self.metrics_tracker {
                    tracker.track_read(size)?;
                }
            }
        }
        self.get_component_mut(component_path)?.delete(table, id)?;
        if track_metrics {
            if let Some(ref mut tracker) = self.metrics_tracker {
                tracker.track_write(0)?;
            }
        }
        Ok(())
    }

    pub fn query_start(
        &mut self,
        component_path: &str,
        query: &SerializedQuery,
        track_metrics: bool,
    ) -> Result<u64> {
        if track_metrics {
            if let Some(ref mut tracker) = self.metrics_tracker {
                tracker.track_index_range()?;
            }
        }
        self.get_component_mut(component_path)?.start_query(query)
    }

    pub fn query_next(
        &mut self,
        component_path: &str,
        query_id: u64,
        track_metrics: bool,
    ) -> Result<Option<ConvexObject>> {
        let next = self
            .get_component_mut(component_path)?
            .query_next(query_id)?;
        if track_metrics {
            if let Some(ref doc) = next {
                let size = get_document_size(doc);
                if let Some(ref mut tracker) = self.metrics_tracker {
                    tracker.track_read(size)?;
                }
            }
        }
        Ok(next)
    }

    pub fn query_cleanup(&mut self, component_path: &str, query_id: Option<u64>) -> Result<()> {
        self.get_component_mut(component_path)?
            .query_cleanup(query_id);
        Ok(())
    }

    pub fn query_paginate(
        &mut self,
        component_path: &str,
        opts: PaginateOptions<'_>,
        track_metrics: bool,
    ) -> Result<PaginateResult> {
        if track_metrics {
            if let Some(ref mut tracker) = self.metrics_tracker {
                tracker.track_index_range()?;
            }
        }
        let db = self.components.get(component_path).ok_or_else(|| {
            ConvexError::new(format!("Component \"{component_path}\" is not registered"))
        })?;
        let tracker = if track_metrics {
            self.metrics_tracker.as_mut()
        } else {
            None
        };
        db.paginate(opts, tracker)
    }

    pub fn db_count(&self, component_path: &str, table: &str) -> Result<usize> {
        Ok(self.get_component(component_path)?.count(table))
    }

    pub fn vector_search(
        &self,
        component_path: &str,
        index_name: &str,
        vector: &[f64],
        expressions: &[JsonValue],
        limit: usize,
    ) -> Result<Vec<VectorSearchHit>> {
        self.get_component(component_path)?
            .vector_search(index_name, vector, expressions, limit)
    }

    pub fn storage_store(
        &mut self,
        component_path: &str,
        blob_base64: &str,
        content_type: Option<&str>,
        expected_sha256: Option<&str>,
        now_ms: f64,
        track_metrics: bool,
    ) -> Result<String> {
        let bytes = BASE64_STANDARD
            .decode(blob_base64)
            .map_err(|e| ConvexError::new(format!("Invalid base64 blob: {e}")))?;
        let mut hasher = Sha256::new();
        hasher.update(&bytes);
        let digest = hasher.finalize();
        let sha256 = BASE64_STANDARD.encode(digest);

        if let Some(expected) = expected_sha256 {
            if expected != sha256 {
                return Err(ConvexError::new(format!(
                    "Sha256 mismatch. Expected: {expected} Actual: {sha256}"
                )));
            }
        }

        if track_metrics {
            if let Some(ref mut tracker) = self.metrics_tracker {
                tracker.track_file_write(bytes.len())?;
            }
        }

        let normalized_ct = content_type
            .filter(|ct| !ct.is_empty())
            .map(ToOwned::to_owned);

        let mut meta = Map::new();
        meta.insert("size".to_string(), JsonValue::from(bytes.len() as u64));
        meta.insert("sha256".to_string(), JsonValue::String(sha256));
        if let Some(ref ct) = normalized_ct {
            meta.insert("contentType".to_string(), JsonValue::String(ct.clone()));
        }

        let db = self.get_component_mut(component_path)?;
        let storage_id = db.insert("_storage", &JsonValue::Object(meta), now_ms)?;
        db.store_file(
            &storage_id,
            StoredBlob {
                bytes,
                content_type: normalized_ct,
            },
        )?;
        Ok(storage_id)
    }

    pub fn storage_get(
        &mut self,
        component_path: &str,
        storage_id: &str,
        track_metrics: bool,
    ) -> Result<Option<(String, Option<String>)>> {
        let db = self.get_component(component_path)?;
        let Some(blob) = db.get_file(storage_id)?.cloned() else {
            return Ok(None);
        };
        let is_pending = db.is_pending_file(storage_id);
        let id_json = JsonValue::String(storage_id.to_string());
        let table_json = JsonValue::String("_storage".to_string());
        let metadata = db.get(Some(&table_json), &id_json)?;
        let meta_size = metadata
            .as_ref()
            .and_then(|m| m.get("size"))
            .and_then(ConvexValue::as_f64)
            .map(|n| n as usize)
            .unwrap_or(blob.bytes.len());
        let meta_ct = metadata
            .as_ref()
            .and_then(|m| m.get("contentType"))
            .and_then(ConvexValue::as_str)
            .map(ToOwned::to_owned)
            .or(blob.content_type);

        if track_metrics && !is_pending {
            let file_key = format!("{component_path}:{storage_id}");
            let should_track = self
                .files_read
                .as_ref()
                .is_none_or(|set| !set.contains(&file_key));
            if should_track {
                if let Some(ref mut tracker) = self.metrics_tracker {
                    tracker.track_file_read(meta_size)?;
                }
                if let Some(ref mut set) = self.files_read {
                    set.insert(file_key);
                }
            }
        }

        Ok(Some((BASE64_STANDARD.encode(&blob.bytes), meta_ct)))
    }

    pub fn storage_get_url(
        &self,
        component_path: &str,
        storage_id: &str,
    ) -> Result<Option<String>> {
        let id_json = JsonValue::String(storage_id.to_string());
        let table_json = JsonValue::String("_storage".to_string());
        let Some(metadata) = self
            .get_component(component_path)?
            .get(Some(&table_json), &id_json)?
        else {
            return Ok(None);
        };
        let sha256 = metadata
            .get("sha256")
            .and_then(ConvexValue::as_str)
            .unwrap_or("");
        Ok(Some(format!(
            "https://some-deployment.convex.cloud/api/storage/{sha256}"
        )))
    }

    pub fn storage_delete(
        &mut self,
        component_path: &str,
        storage_id: &str,
        track_metrics: bool,
    ) -> Result<()> {
        let id_json = JsonValue::String(storage_id.to_string());
        let table_json = JsonValue::String("_storage".to_string());
        let (metadata, is_pending) = {
            let db = self.get_component(component_path)?;
            (
                db.get(Some(&table_json), &id_json)?,
                db.is_pending_file(storage_id),
            )
        };
        if track_metrics && is_pending {
            if let Some(ref meta) = metadata {
                let size = meta
                    .get("size")
                    .and_then(ConvexValue::as_f64)
                    .map(|n| n as usize)
                    .unwrap_or(0);
                if let Some(ref mut tracker) = self.metrics_tracker {
                    tracker.untrack_file_write(size);
                }
            }
        }
        self.get_component_mut(component_path)?
            .delete(Some(&table_json), &id_json)
    }

    pub fn storage_generate_upload_url(&mut self) -> String {
        let token = self.upload_token_counter;
        self.upload_token_counter += 1;
        format!("https://some-deployment.convex.cloud/api/storage/upload?token=0.{token:016}")
    }

    pub fn schedule_job(
        &mut self,
        component_path: &str,
        udf_path: &str,
        args_json: &JsonValue,
        ts_in_secs: f64,
        now_ms: f64,
        track_metrics: bool,
    ) -> Result<String> {
        let parsed_args = from_convex_json(args_json, false)?;
        if has_pending_values(&parsed_args) {
            return Err(ConvexError::new(format!(
                "Invalid arguments for \"{udf_path}\": a scheduled function cannot take an unresolved placeholder value."
            )));
        }
        if track_metrics {
            let args_size = get_convex_size(&parsed_args);
            if let Some(ref mut tracker) = self.metrics_tracker {
                tracker.track_scheduled_function(args_size)?;
            }
        }

        let mut job_doc = Map::new();
        job_doc.insert(
            "args".to_string(),
            JsonValue::Array(vec![to_convex_json(&parsed_args)]),
        );
        job_doc.insert("name".to_string(), JsonValue::String(udf_path.to_string()));
        job_doc.insert(
            "scheduledTime".to_string(),
            JsonValue::from(ts_in_secs * 1000.0),
        );
        let mut state = Map::new();
        state.insert("kind".to_string(), JsonValue::String("pending".to_string()));
        job_doc.insert("state".to_string(), JsonValue::Object(state));

        let job_id = self.get_component_mut(component_path)?.insert(
            "_scheduled_functions",
            &JsonValue::Object(job_doc),
            now_ms,
        )?;
        self.scheduler.pending_timer_count += 1;
        Ok(job_id)
    }

    pub fn scheduler_timer_fired(&mut self) {
        self.scheduler.pending_timer_count = self.scheduler.pending_timer_count.saturating_sub(1);
    }

    pub fn scheduler_pending_timers(&self) -> u64 {
        self.scheduler.pending_timer_count
    }

    pub fn scheduler_job_start(&mut self, component_path: &str, job_id: &str) -> Result<bool> {
        let table_json = JsonValue::String("_scheduled_functions".to_string());
        let id_json = JsonValue::String(job_id.to_string());
        let Some(job) = self
            .get_component(component_path)?
            .get(Some(&table_json), &id_json)?
        else {
            return Ok(true);
        };
        let state_kind = job
            .get("state")
            .and_then(ConvexValue::as_object)
            .and_then(|s| s.get("kind"))
            .and_then(ConvexValue::as_str)
            .unwrap_or("");
        if state_kind == "canceled" {
            return Ok(true);
        }
        if state_kind != "pending" {
            return Err(ConvexError::new(format!(
                "`convexTest` invariant error: Unexpected scheduled function state when starting it: {state_kind}"
            )));
        }
        let patch = serde_json::json!({ "state": { "kind": "inProgress" } });
        self.get_component_mut(component_path)?
            .patch(Some(&table_json), &id_json, &patch)?;
        Ok(false)
    }

    pub fn scheduler_job_complete(
        &mut self,
        component_path: &str,
        job_id: &str,
        succeeded: bool,
        now_ms: f64,
    ) -> Result<()> {
        let table_json = JsonValue::String("_scheduled_functions".to_string());
        let id_json = JsonValue::String(job_id.to_string());
        if !succeeded {
            let patch = serde_json::json!({
                "state": { "kind": "failed" },
                "completedTime": now_ms
            });
            return self.get_component_mut(component_path)?.patch(
                Some(&table_json),
                &id_json,
                &patch,
            );
        }
        let job = self
            .get_component(component_path)?
            .get(Some(&table_json), &id_json)?
            .ok_or_else(|| ConvexError::new("Scheduled job not found"))?;
        let state_kind = job
            .get("state")
            .and_then(ConvexValue::as_object)
            .and_then(|s| s.get("kind"))
            .and_then(ConvexValue::as_str)
            .unwrap_or("");
        if state_kind == "canceled" {
            return Ok(());
        }
        if state_kind != "inProgress" {
            return Err(ConvexError::new(format!(
                "`convexTest` invariant error: Unexpected scheduled function state after it finished running: {state_kind}"
            )));
        }
        let patch = serde_json::json!({ "state": { "kind": "success" } });
        self.get_component_mut(component_path)?
            .patch(Some(&table_json), &id_json, &patch)
    }

    pub fn scheduler_cancel_job(&mut self, component_path: &str, job_id: &str) -> Result<()> {
        let table_json = JsonValue::String("_scheduled_functions".to_string());
        let id_json = JsonValue::String(job_id.to_string());
        let patch = serde_json::json!({ "state": { "kind": "canceled" } });
        self.get_component_mut(component_path)?
            .patch(Some(&table_json), &id_json, &patch)
    }

    pub fn doc_to_json(doc: Option<ConvexObject>) -> JsonValue {
        match doc {
            Some(d) => object_to_convex_json(&d),
            None => JsonValue::Null,
        }
    }
}
