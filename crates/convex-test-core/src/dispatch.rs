use std::cell::RefCell;
use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value as JsonValue};

use crate::auth::{synthesize_identity, synthesize_identity_ordered};
use crate::db::{ExportedSchema, PaginateOptions};
use crate::engine::ConvexInstance;
use crate::error::{ConvexError, Result};
use crate::metrics::{LimitsConfig, PartialTransactionMetrics};
use crate::query::SerializedQuery;
use crate::validator::{validate_validator, validate_validator_definition, ValidatorJson};
use crate::value::{
    from_convex_json, from_validation_json, has_pending_values, resolve_committed_values,
    resolve_pending_values, table_name_from_id, to_convex_json, ConvexValue,
};

thread_local! {
    static TLS_REGISTRY: RefCell<ConvexRegistry> = RefCell::new(ConvexRegistry::new());
}

/// Thread-local convenience entrypoint for V8 isolate host bindings (e.g. `turbo-test`).
pub fn dispatch_tls(op: &str, payload_json: &str) -> String {
    TLS_REGISTRY.with(|reg| reg.borrow_mut().dispatch(op, payload_json))
}

/// Destroys a handle in the thread-local registry.
pub fn destroy_tls(handle_id: u64) {
    TLS_REGISTRY.with(|reg| reg.borrow_mut().destroy(handle_id));
}

#[derive(Serialize)]
struct OkEnvelope {
    ok: bool,
    value: JsonValue,
}

#[derive(Serialize)]
struct ErrEnvelope {
    ok: bool,
    error: ConvexError,
}

/// Handle-keyed registry of isolated `ConvexInstance` mock backends.
#[derive(Debug, Default)]
pub struct ConvexRegistry {
    next_handle_id: u64,
    instances: HashMap<u64, ConvexInstance>,
}

impl ConvexRegistry {
    pub fn new() -> Self {
        Self {
            next_handle_id: 1,
            instances: HashMap::new(),
        }
    }

    pub fn instance_count(&self) -> usize {
        self.instances.len()
    }

    pub fn destroy(&mut self, handle_id: u64) {
        self.instances.remove(&handle_id);
    }

    /// Single-entrypoint JSON dispatch API for V8 / JS bindings.
    pub fn dispatch(&mut self, op: &str, payload_json: &str) -> String {
        match self.dispatch_inner(op, payload_json) {
            Ok(value) => serde_json::to_string(&OkEnvelope { ok: true, value })
                .unwrap_or_else(|e| format!(r#"{{"ok":false,"error":{{"name":"Error","message":"Serialization error: {e}"}}}}"#)),
            Err(error) => serde_json::to_string(&ErrEnvelope { ok: false, error })
                .unwrap_or_else(|e| format!(r#"{{"ok":false,"error":{{"name":"Error","message":"Serialization error: {e}"}}}}"#)),
        }
    }

    fn get_instance(&self, handle_id: u64) -> Result<&ConvexInstance> {
        self.instances
            .get(&handle_id)
            .ok_or_else(|| ConvexError::new(format!("Invalid convexTest handleId: {handle_id}")))
    }

    fn get_instance_mut(&mut self, handle_id: u64) -> Result<&mut ConvexInstance> {
        self.instances
            .get_mut(&handle_id)
            .ok_or_else(|| ConvexError::new(format!("Invalid convexTest handleId: {handle_id}")))
    }

    fn dispatch_inner(&mut self, op: &str, payload_json: &str) -> Result<JsonValue> {
        match op {
            "createInstance" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Req {
                    schema: Option<ExportedSchema>,
                    limits_config: Option<LimitsConfig>,
                }
                let req: Req = parse_payload(payload_json)?;
                let inst =
                    ConvexInstance::new(req.schema, LimitsConfig::from_option(req.limits_config))?;
                let handle_id = self.next_handle_id;
                self.next_handle_id += 1;
                self.instances.insert(handle_id, inst);
                Ok(json!({ "handleId": handle_id }))
            }
            "destroyInstance" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Req {
                    handle_id: u64,
                }
                let req: Req = parse_payload(payload_json)?;
                self.destroy(req.handle_id);
                Ok(JsonValue::Null)
            }
            "registerComponent" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Req {
                    handle_id: u64,
                    component_path: String,
                    schema: Option<ExportedSchema>,
                }
                let req: Req = parse_payload(payload_json)?;
                self.get_instance_mut(req.handle_id)?
                    .register_component(req.component_path, req.schema)?;
                Ok(JsonValue::Null)
            }
            "beginTransaction" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Req {
                    handle_id: u64,
                    is_nested: bool,
                    now_ms: f64,
                    transaction_limits: Option<PartialTransactionMetrics>,
                }
                let req: Req = parse_payload(payload_json)?;
                let udf_time = self.get_instance_mut(req.handle_id)?.begin_transaction(
                    req.is_nested,
                    req.now_ms,
                    req.transaction_limits.as_ref(),
                );
                Ok(json!({ "udfTime": udf_time }))
            }
            "commitTransaction" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Req {
                    handle_id: u64,
                    is_nested: bool,
                    now_ms: f64,
                }
                let req: Req = parse_payload(payload_json)?;
                let commit_ts = self
                    .get_instance_mut(req.handle_id)?
                    .commit_transaction(req.is_nested, req.now_ms)?;
                let commit_ts_json = match commit_ts {
                    Some(ts) => to_convex_json(&ConvexValue::Int64(ts)),
                    None => JsonValue::Null,
                };
                Ok(json!({ "commitTs": commit_ts_json }))
            }
            "rollbackTransaction" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Req {
                    handle_id: u64,
                    is_nested: bool,
                }
                let req: Req = parse_payload(payload_json)?;
                self.get_instance_mut(req.handle_id)?
                    .rollback_transaction(req.is_nested)?;
                Ok(JsonValue::Null)
            }
            "stashWrites" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Req {
                    handle_id: u64,
                }
                let req: Req = parse_payload(payload_json)?;
                self.get_instance_mut(req.handle_id)?.stash_writes();
                Ok(JsonValue::Null)
            }
            "restoreWrites" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Req {
                    handle_id: u64,
                }
                let req: Req = parse_payload(payload_json)?;
                self.get_instance_mut(req.handle_id)?.restore_writes();
                Ok(JsonValue::Null)
            }
            "getSnapshotTs" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Req {
                    handle_id: u64,
                }
                let req: Req = parse_payload(payload_json)?;
                let ts = self.get_instance(req.handle_id)?.get_snapshot_ts()?;
                Ok(to_convex_json(&ConvexValue::Int64(ts)))
            }
            "getTransactionMetrics" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Req {
                    handle_id: u64,
                }
                let req: Req = parse_payload(payload_json)?;
                let report = self
                    .get_instance(req.handle_id)?
                    .get_transaction_metrics()?;
                serde_json::to_value(report).map_err(|e| ConvexError::new(e.to_string()))
            }
            "dbGet" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Req {
                    handle_id: u64,
                    component_path: String,
                    #[serde(default)]
                    table: Option<JsonValue>,
                    id: JsonValue,
                    #[serde(default)]
                    track_metrics: bool,
                }
                let req: Req = parse_payload(payload_json)?;
                let doc = self.get_instance_mut(req.handle_id)?.db_get(
                    &req.component_path,
                    req.table.as_ref(),
                    &req.id,
                    req.track_metrics,
                )?;
                Ok(ConvexInstance::doc_to_json(doc))
            }
            "dbInsert" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Req {
                    handle_id: u64,
                    component_path: String,
                    table: String,
                    value: JsonValue,
                    now_ms: f64,
                    #[serde(default)]
                    track_metrics: bool,
                }
                let req: Req = parse_payload(payload_json)?;
                let id = self.get_instance_mut(req.handle_id)?.db_insert(
                    &req.component_path,
                    &req.table,
                    &req.value,
                    req.now_ms,
                    req.track_metrics,
                )?;
                Ok(json!({ "_id": id }))
            }
            "dbPatch" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Req {
                    handle_id: u64,
                    component_path: String,
                    #[serde(default)]
                    table: Option<JsonValue>,
                    id: JsonValue,
                    value: JsonValue,
                    #[serde(default)]
                    track_metrics: bool,
                }
                let req: Req = parse_payload(payload_json)?;
                self.get_instance_mut(req.handle_id)?.db_patch(
                    &req.component_path,
                    req.table.as_ref(),
                    &req.id,
                    &req.value,
                    req.track_metrics,
                )?;
                Ok(JsonValue::Null)
            }
            "dbReplace" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Req {
                    handle_id: u64,
                    component_path: String,
                    #[serde(default)]
                    table: Option<JsonValue>,
                    id: JsonValue,
                    value: JsonValue,
                    #[serde(default)]
                    track_metrics: bool,
                }
                let req: Req = parse_payload(payload_json)?;
                self.get_instance_mut(req.handle_id)?.db_replace(
                    &req.component_path,
                    req.table.as_ref(),
                    &req.id,
                    &req.value,
                    req.track_metrics,
                )?;
                Ok(JsonValue::Null)
            }
            "dbDelete" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Req {
                    handle_id: u64,
                    component_path: String,
                    #[serde(default)]
                    table: Option<JsonValue>,
                    id: JsonValue,
                    #[serde(default)]
                    track_metrics: bool,
                }
                let req: Req = parse_payload(payload_json)?;
                self.get_instance_mut(req.handle_id)?.db_delete(
                    &req.component_path,
                    req.table.as_ref(),
                    &req.id,
                    req.track_metrics,
                )?;
                Ok(JsonValue::Null)
            }
            "dbNormalizeId" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Req {
                    table: String,
                    id_string: String,
                }
                let req: Req = parse_payload(payload_json)?;
                let id = if table_name_from_id(&req.id_string) == Some(req.table.as_str()) {
                    JsonValue::String(req.id_string)
                } else {
                    JsonValue::Null
                };
                Ok(json!({ "id": id }))
            }
            "queryStart" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Req {
                    handle_id: u64,
                    component_path: String,
                    query: SerializedQuery,
                    #[serde(default)]
                    track_metrics: bool,
                }
                let req: Req = parse_payload(payload_json)?;
                let query_id = self.get_instance_mut(req.handle_id)?.query_start(
                    &req.component_path,
                    &req.query,
                    req.track_metrics,
                )?;
                Ok(json!({ "queryId": query_id }))
            }
            "queryNext" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Req {
                    handle_id: u64,
                    component_path: String,
                    query_id: u64,
                    #[serde(default)]
                    track_metrics: bool,
                }
                let req: Req = parse_payload(payload_json)?;
                let next = self.get_instance_mut(req.handle_id)?.query_next(
                    &req.component_path,
                    req.query_id,
                    req.track_metrics,
                )?;
                match next {
                    Some(doc) => Ok(json!({
                        "value": ConvexInstance::doc_to_json(Some(doc)),
                        "done": false
                    })),
                    None => Ok(json!({ "value": null, "done": true })),
                }
            }
            "queryCleanup" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Req {
                    handle_id: u64,
                    component_path: String,
                    query_id: Option<u64>,
                }
                let req: Req = parse_payload(payload_json)?;
                self.get_instance_mut(req.handle_id)?
                    .query_cleanup(&req.component_path, req.query_id)?;
                Ok(json!({}))
            }
            "queryPaginate" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Req {
                    handle_id: u64,
                    component_path: String,
                    query: SerializedQuery,
                    cursor: Option<String>,
                    end_cursor: Option<String>,
                    page_size: usize,
                    maximum_rows_read: Option<usize>,
                    maximum_bytes_read: Option<usize>,
                    #[serde(default)]
                    track_metrics: bool,
                }
                let req: Req = parse_payload(payload_json)?;
                let res = self.get_instance_mut(req.handle_id)?.query_paginate(
                    &req.component_path,
                    PaginateOptions {
                        query: &req.query,
                        cursor: req.cursor.as_deref(),
                        end_cursor: req.end_cursor.as_deref(),
                        page_size: req.page_size,
                        maximum_rows_read: req.maximum_rows_read,
                        maximum_bytes_read: req.maximum_bytes_read,
                    },
                    req.track_metrics,
                )?;
                serde_json::to_value(res).map_err(|e| ConvexError::new(e.to_string()))
            }
            "dbCount" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Req {
                    handle_id: u64,
                    component_path: String,
                    table: String,
                }
                let req: Req = parse_payload(payload_json)?;
                let count = self
                    .get_instance(req.handle_id)?
                    .db_count(&req.component_path, &req.table)?;
                Ok(json!(count))
            }
            "vectorSearch" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Req {
                    handle_id: u64,
                    component_path: String,
                    index_name: String,
                    vector: Vec<f64>,
                    #[serde(default)]
                    expressions: Vec<JsonValue>,
                    limit: usize,
                }
                let req: Req = parse_payload(payload_json)?;
                let results = self.get_instance(req.handle_id)?.vector_search(
                    &req.component_path,
                    &req.index_name,
                    &req.vector,
                    &req.expressions,
                    req.limit,
                )?;
                Ok(json!({ "results": results }))
            }
            "storageStore" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Req {
                    handle_id: u64,
                    component_path: String,
                    blob_base64: String,
                    content_type: Option<String>,
                    expected_sha256: Option<String>,
                    now_ms: f64,
                    #[serde(default)]
                    track_metrics: bool,
                }
                let req: Req = parse_payload(payload_json)?;
                let storage_id = self.get_instance_mut(req.handle_id)?.storage_store(
                    &req.component_path,
                    &req.blob_base64,
                    req.content_type.as_deref(),
                    req.expected_sha256.as_deref(),
                    req.now_ms,
                    req.track_metrics,
                )?;
                Ok(json!({ "storageId": storage_id }))
            }
            "storageGet" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Req {
                    handle_id: u64,
                    component_path: String,
                    storage_id: String,
                    #[serde(default)]
                    track_metrics: bool,
                }
                let req: Req = parse_payload(payload_json)?;
                let res = self.get_instance_mut(req.handle_id)?.storage_get(
                    &req.component_path,
                    &req.storage_id,
                    req.track_metrics,
                )?;
                match res {
                    Some((blob, content_type)) => {
                        Ok(json!({ "blob": blob, "contentType": content_type }))
                    }
                    None => Ok(JsonValue::Null),
                }
            }
            "storageGetUrl" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Req {
                    handle_id: u64,
                    component_path: String,
                    storage_id: String,
                }
                let req: Req = parse_payload(payload_json)?;
                let url = self
                    .get_instance(req.handle_id)?
                    .storage_get_url(&req.component_path, &req.storage_id)?;
                Ok(match url {
                    Some(u) => JsonValue::String(u),
                    None => JsonValue::Null,
                })
            }
            "storageDelete" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Req {
                    handle_id: u64,
                    component_path: String,
                    storage_id: String,
                    #[serde(default)]
                    track_metrics: bool,
                }
                let req: Req = parse_payload(payload_json)?;
                self.get_instance_mut(req.handle_id)?.storage_delete(
                    &req.component_path,
                    &req.storage_id,
                    req.track_metrics,
                )?;
                Ok(JsonValue::Null)
            }
            "storageGenerateUploadUrl" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Req {
                    handle_id: u64,
                }
                let req: Req = parse_payload(payload_json)?;
                let url = self
                    .get_instance_mut(req.handle_id)?
                    .storage_generate_upload_url();
                Ok(JsonValue::String(url))
            }
            "scheduleJob" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Req {
                    handle_id: u64,
                    component_path: String,
                    udf_path: String,
                    args: JsonValue,
                    ts_in_secs: f64,
                    now_ms: f64,
                    #[serde(default)]
                    track_metrics: bool,
                }
                let req: Req = parse_payload(payload_json)?;
                let job_id = self.get_instance_mut(req.handle_id)?.schedule_job(
                    &req.component_path,
                    &req.udf_path,
                    &req.args,
                    req.ts_in_secs,
                    req.now_ms,
                    req.track_metrics,
                )?;
                Ok(json!({ "jobId": job_id }))
            }
            "schedulerTimerFired" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Req {
                    handle_id: u64,
                }
                let req: Req = parse_payload(payload_json)?;
                self.get_instance_mut(req.handle_id)?
                    .scheduler_timer_fired();
                Ok(JsonValue::Null)
            }
            "schedulerStatus" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Req {
                    handle_id: u64,
                }
                let req: Req = parse_payload(payload_json)?;
                let pending = self.get_instance(req.handle_id)?.scheduler_pending_timers();
                Ok(json!({ "pendingTimers": pending }))
            }
            "schedulerJobStart" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Req {
                    handle_id: u64,
                    component_path: String,
                    job_id: String,
                }
                let req: Req = parse_payload(payload_json)?;
                let canceled = self
                    .get_instance_mut(req.handle_id)?
                    .scheduler_job_start(&req.component_path, &req.job_id)?;
                Ok(json!({ "canceled": canceled }))
            }
            "schedulerJobComplete" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Req {
                    handle_id: u64,
                    component_path: String,
                    job_id: String,
                    succeeded: bool,
                    now_ms: f64,
                }
                let req: Req = parse_payload(payload_json)?;
                self.get_instance_mut(req.handle_id)?
                    .scheduler_job_complete(
                        &req.component_path,
                        &req.job_id,
                        req.succeeded,
                        req.now_ms,
                    )?;
                Ok(JsonValue::Null)
            }
            "schedulerCancelJob" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Req {
                    handle_id: u64,
                    component_path: String,
                    job_id: String,
                }
                let req: Req = parse_payload(payload_json)?;
                self.get_instance_mut(req.handle_id)?
                    .scheduler_cancel_job(&req.component_path, &req.job_id)?;
                Ok(JsonValue::Null)
            }
            "validateValidatorDefinition" => {
                #[derive(Deserialize)]
                struct Req {
                    validator: ValidatorJson,
                }
                let req: Req = parse_payload(payload_json)?;
                validate_validator_definition(&req.validator)?;
                Ok(JsonValue::Null)
            }
            "validateValue" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Req {
                    validator: ValidatorJson,
                    value: JsonValue,
                    #[serde(default)]
                    resolve_pending: bool,
                }
                let req: Req = parse_payload(payload_json)?;
                let parsed = from_validation_json(&req.value)?;
                let to_check = if req.resolve_pending {
                    resolve_pending_values(&parsed)
                } else {
                    parsed
                };
                validate_validator(&req.validator, &to_check)?;
                Ok(JsonValue::Null)
            }
            "synthesizeIdentity" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Req {
                    #[serde(default)]
                    identity: Option<Map<String, JsonValue>>,
                    #[serde(default)]
                    entries: Option<Vec<(String, JsonValue)>>,
                    #[serde(default)]
                    raw_identity_json: Option<String>,
                }
                let req: Req = parse_payload(payload_json)?;
                let synth = if let Some(entries) = req.entries {
                    synthesize_identity_ordered(&entries, req.raw_identity_json.as_deref())
                } else {
                    synthesize_identity(&req.identity.unwrap_or_default())
                };
                serde_json::to_value(synth).map_err(|e| ConvexError::new(e.to_string()))
            }
            "resolveCommittedValue" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Req {
                    value: JsonValue,
                    commit_ts: JsonValue,
                }
                let req: Req = parse_payload(payload_json)?;
                let parsed_val = from_convex_json(&req.value, true)?;
                let parsed_ts = from_convex_json(&req.commit_ts, false)?;
                let ConvexValue::Int64(ts) = parsed_ts else {
                    return Err(ConvexError::new("commitTs must be an int64"));
                };
                let resolved = resolve_committed_values(&parsed_val, ts);
                Ok(to_convex_json(&resolved))
            }
            "hasPendingValues" => {
                #[derive(Deserialize)]
                struct Req {
                    value: JsonValue,
                }
                let req: Req = parse_payload(payload_json)?;
                let parsed = from_validation_json(&req.value)?;
                Ok(JsonValue::Bool(has_pending_values(&parsed)))
            }
            _ => Err(ConvexError::new(format!(
                "Unknown convex-test-core op: \"{op}\""
            ))),
        }
    }
}

fn parse_payload<T: for<'de> Deserialize<'de>>(payload_json: &str) -> Result<T> {
    serde_json::from_str(payload_json)
        .map_err(|e| ConvexError::new(format!("Invalid payload JSON: {e}")))
}
