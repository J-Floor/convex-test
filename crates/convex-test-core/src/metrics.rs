use serde::{Deserialize, Serialize};

use crate::error::{ConvexError, Result};

const MIB: i64 = 1 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransactionMetrics {
    pub bytes_read: i64,
    pub bytes_written: i64,
    pub database_queries: i64,
    pub documents_read: i64,
    pub documents_written: i64,
    pub functions_scheduled: i64,
    pub scheduled_function_args_bytes: i64,
    pub files_written: i64,
    pub file_write_bytes: i64,
    pub files_read: i64,
    pub file_read_bytes: i64,
}

impl TransactionMetrics {
    pub const fn zero() -> Self {
        Self {
            bytes_read: 0,
            bytes_written: 0,
            database_queries: 0,
            documents_read: 0,
            documents_written: 0,
            functions_scheduled: 0,
            scheduled_function_args_bytes: 0,
            files_written: 0,
            file_write_bytes: 0,
            files_read: 0,
            file_read_bytes: 0,
        }
    }

    pub const fn default_limits() -> Self {
        Self {
            bytes_read: 16 * MIB,
            bytes_written: 16 * MIB,
            documents_read: 32_000,
            database_queries: 4_096,
            documents_written: 16_000,
            functions_scheduled: 1_000,
            scheduled_function_args_bytes: 16 * MIB,
            files_written: 10,
            file_write_bytes: 16 * MIB,
            files_read: 10,
            file_read_bytes: 16 * MIB,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PartialTransactionMetrics {
    pub bytes_read: Option<i64>,
    pub bytes_written: Option<i64>,
    pub database_queries: Option<i64>,
    pub documents_read: Option<i64>,
    pub documents_written: Option<i64>,
    pub functions_scheduled: Option<i64>,
    pub scheduled_function_args_bytes: Option<i64>,
    pub files_written: Option<i64>,
    pub file_write_bytes: Option<i64>,
    pub files_read: Option<i64>,
    pub file_read_bytes: Option<i64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(untagged)]
pub enum LimitsConfig {
    Bool(bool),
    Custom(PartialTransactionMetrics),
    #[default]
    Disabled,
}

impl LimitsConfig {
    pub fn from_option(opt: Option<LimitsConfig>) -> Self {
        opt.unwrap_or(LimitsConfig::Bool(false))
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MetricReportEntry {
    pub used: i64,
    pub remaining: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TransactionMetricsReport {
    pub bytes_read: MetricReportEntry,
    pub bytes_written: MetricReportEntry,
    pub database_queries: MetricReportEntry,
    pub documents_read: MetricReportEntry,
    pub documents_written: MetricReportEntry,
    pub functions_scheduled: MetricReportEntry,
    pub scheduled_function_args_bytes: MetricReportEntry,
    pub files_written: MetricReportEntry,
    pub file_write_bytes: MetricReportEntry,
    pub files_read: MetricReportEntry,
    pub file_read_bytes: MetricReportEntry,
}

#[derive(Debug, Clone)]
struct MetricsLayer {
    metrics: TransactionMetrics,
    limits: TransactionMetrics,
    enforce: bool,
}

/// Exact Rust port of `TransactionMetricsTracker` from `transactionMetrics.ts`.
#[derive(Debug, Clone)]
pub struct TransactionMetricsTracker {
    config: LimitsConfig,
    layers: Vec<MetricsLayer>,
}

impl TransactionMetricsTracker {
    pub fn new(config: LimitsConfig) -> Self {
        Self {
            config,
            layers: Vec::new(),
        }
    }

    pub fn is_active(&self) -> bool {
        !self.layers.is_empty()
    }

    pub fn start_transaction(&mut self, transaction_limits: Option<&PartialTransactionMetrics>) {
        let layer = match self.layers.last() {
            None => self.root_layer(),
            Some(parent) => Self::child_layer(parent, transaction_limits),
        };
        self.layers.push(layer);
    }

    pub fn commit(&mut self) -> Result<()> {
        let child = self.pop_layer()?;
        if let Some(parent) = self.layers.last_mut() {
            parent.metrics = child.metrics;
        }
        Ok(())
    }

    pub fn rollback(&mut self) -> Result<()> {
        let child = self.pop_layer()?;
        if let Some(parent) = self.layers.last_mut() {
            // Reads still fold into the parent; writes were undone.
            parent.metrics.bytes_read = child.metrics.bytes_read;
            parent.metrics.documents_read = child.metrics.documents_read;
            parent.metrics.database_queries = child.metrics.database_queries;
            parent.metrics.files_read = child.metrics.files_read;
            parent.metrics.file_read_bytes = child.metrics.file_read_bytes;
        }
        Ok(())
    }

    pub fn track_read(&mut self, doc_size_bytes: usize) -> Result<()> {
        let Some(layer) = self.layers.last_mut() else {
            return Ok(());
        };
        layer.metrics.bytes_read += doc_size_bytes as i64;
        layer.metrics.documents_read += 1;
        if layer.enforce {
            if layer.metrics.bytes_read > layer.limits.bytes_read {
                return Err(ConvexError::new(format!(
                    "Read too much data in a single function execution (limit: {} bytes). This is a Convex limit: https://docs.convex.dev/production/state/limits",
                    layer.limits.bytes_read
                )));
            }
            if layer.metrics.documents_read > layer.limits.documents_read {
                return Err(ConvexError::new(format!(
                    "Scanned too many documents in a single function execution (limit: {}). This is a Convex limit: https://docs.convex.dev/production/state/limits",
                    layer.limits.documents_read
                )));
            }
        }
        Ok(())
    }

    pub fn track_write(&mut self, doc_size_bytes: usize) -> Result<()> {
        let Some(layer) = self.layers.last_mut() else {
            return Ok(());
        };
        layer.metrics.bytes_written += doc_size_bytes as i64;
        layer.metrics.documents_written += 1;
        if layer.enforce {
            if layer.metrics.bytes_written > layer.limits.bytes_written {
                return Err(ConvexError::new(format!(
                    "Wrote too much data in a single function execution (limit: {} bytes). This is a Convex limit: https://docs.convex.dev/production/state/limits",
                    layer.limits.bytes_written
                )));
            }
            if layer.metrics.documents_written > layer.limits.documents_written {
                return Err(ConvexError::new(format!(
                    "Wrote too many documents in a single function execution (limit: {}). This is a Convex limit: https://docs.convex.dev/production/state/limits",
                    layer.limits.documents_written
                )));
            }
        }
        Ok(())
    }

    pub fn track_index_range(&mut self) -> Result<()> {
        let Some(layer) = self.layers.last_mut() else {
            return Ok(());
        };
        layer.metrics.database_queries += 1;
        if layer.enforce && layer.metrics.database_queries > layer.limits.database_queries {
            return Err(ConvexError::new(format!(
                "Too many index ranges read in a single function execution (limit: {}). This is a Convex limit: https://docs.convex.dev/production/state/limits",
                layer.limits.database_queries
            )));
        }
        Ok(())
    }

    pub fn track_scheduled_function(&mut self, args_size_bytes: usize) -> Result<()> {
        let Some(layer) = self.layers.last_mut() else {
            return Ok(());
        };
        layer.metrics.functions_scheduled += 1;
        layer.metrics.scheduled_function_args_bytes += args_size_bytes as i64;
        if layer.enforce {
            if layer.metrics.functions_scheduled > layer.limits.functions_scheduled {
                return Err(ConvexError::new(format!(
                    "Scheduled too many functions in a single function execution (limit: {}). This is a Convex limit: https://docs.convex.dev/production/state/limits",
                    layer.limits.functions_scheduled
                )));
            }
            if layer.metrics.scheduled_function_args_bytes
                > layer.limits.scheduled_function_args_bytes
            {
                return Err(ConvexError::new(format!(
                    "Scheduled function arguments too large in a single function execution (limit: {} bytes). This is a Convex limit: https://docs.convex.dev/production/state/limits",
                    layer.limits.scheduled_function_args_bytes
                )));
            }
        }
        Ok(())
    }

    pub fn track_file_write(&mut self, size_bytes: usize) -> Result<()> {
        let Some(layer) = self.layers.last_mut() else {
            return Ok(());
        };
        let size = size_bytes as i64;
        if layer.enforce {
            if layer.metrics.files_written >= layer.limits.files_written {
                return Err(ConvexError::new(format!(
                    "Too many files stored by this mutation (limit: {}). This is a Convex limit: https://docs.convex.dev/production/state/limits",
                    layer.limits.files_written
                )));
            }
            if layer.metrics.file_write_bytes + size > layer.limits.file_write_bytes {
                return Err(ConvexError::new(format!(
                    "Too large total size of the files stored by this mutation (limit: {} bytes). This is a Convex limit: https://docs.convex.dev/production/state/limits",
                    layer.limits.file_write_bytes
                )));
            }
        }
        layer.metrics.files_written += 1;
        layer.metrics.file_write_bytes += size;
        Ok(())
    }

    pub fn untrack_file_write(&mut self, size_bytes: usize) {
        if let Some(layer) = self.layers.last_mut() {
            layer.metrics.files_written -= 1;
            layer.metrics.file_write_bytes -= size_bytes as i64;
        }
    }

    pub fn track_file_read(&mut self, size_bytes: usize) -> Result<()> {
        let Some(layer) = self.layers.last_mut() else {
            return Ok(());
        };
        let size = size_bytes as i64;
        if layer.enforce {
            if layer.metrics.files_read >= layer.limits.files_read {
                return Err(ConvexError::new(format!(
                    "Too many files read by this mutation (limit: {}). This is a Convex limit: https://docs.convex.dev/production/state/limits",
                    layer.limits.files_read
                )));
            }
            if layer.metrics.file_read_bytes + size > layer.limits.file_read_bytes {
                return Err(ConvexError::new(format!(
                    "Too large total size of the files read by this mutation (limit: {} bytes). This is a Convex limit: https://docs.convex.dev/production/state/limits",
                    layer.limits.file_read_bytes
                )));
            }
        }
        layer.metrics.files_read += 1;
        layer.metrics.file_read_bytes += size;
        Ok(())
    }

    pub fn get_transaction_metrics(&self) -> Result<TransactionMetricsReport> {
        let layer = self
            .layers
            .last()
            .ok_or_else(|| ConvexError::new("Transaction not started"))?;
        let m = &layer.metrics;
        let l = &layer.limits;
        let entry = |used: i64, limit: i64| MetricReportEntry {
            used,
            remaining: limit - used,
        };
        Ok(TransactionMetricsReport {
            bytes_read: entry(m.bytes_read, l.bytes_read),
            bytes_written: entry(m.bytes_written, l.bytes_written),
            database_queries: entry(m.database_queries, l.database_queries),
            documents_read: entry(m.documents_read, l.documents_read),
            documents_written: entry(m.documents_written, l.documents_written),
            functions_scheduled: entry(m.functions_scheduled, l.functions_scheduled),
            scheduled_function_args_bytes: entry(
                m.scheduled_function_args_bytes,
                l.scheduled_function_args_bytes,
            ),
            files_written: entry(m.files_written, l.files_written),
            file_write_bytes: entry(m.file_write_bytes, l.file_write_bytes),
            files_read: entry(m.files_read, l.files_read),
            file_read_bytes: entry(m.file_read_bytes, l.file_read_bytes),
        })
    }

    fn pop_layer(&mut self) -> Result<MetricsLayer> {
        self.layers
            .pop()
            .ok_or_else(|| ConvexError::new("Transaction not started"))
    }

    fn root_layer(&self) -> MetricsLayer {
        let mut limits = TransactionMetrics::default_limits();
        match &self.config {
            LimitsConfig::Disabled | LimitsConfig::Bool(false) => MetricsLayer {
                metrics: TransactionMetrics::zero(),
                limits,
                enforce: false,
            },
            LimitsConfig::Bool(true) => MetricsLayer {
                metrics: TransactionMetrics::zero(),
                limits,
                enforce: true,
            },
            LimitsConfig::Custom(overrides) => {
                apply_overrides(&mut limits, overrides);
                MetricsLayer {
                    metrics: TransactionMetrics::zero(),
                    limits,
                    enforce: true,
                }
            }
        }
    }

    fn child_layer(
        parent: &MetricsLayer,
        transaction_limits: Option<&PartialTransactionMetrics>,
    ) -> MetricsLayer {
        let mut limits = parent.limits;
        if let Some(req) = transaction_limits {
            let cap = |limit: &mut i64, p_limit: i64, p_used: i64, r: Option<i64>| {
                if let Some(val) = r {
                    *limit = p_limit.min(p_used.saturating_add(val));
                }
            };
            cap(
                &mut limits.bytes_read,
                parent.limits.bytes_read,
                parent.metrics.bytes_read,
                req.bytes_read,
            );
            cap(
                &mut limits.bytes_written,
                parent.limits.bytes_written,
                parent.metrics.bytes_written,
                req.bytes_written,
            );
            cap(
                &mut limits.database_queries,
                parent.limits.database_queries,
                parent.metrics.database_queries,
                req.database_queries,
            );
            cap(
                &mut limits.documents_read,
                parent.limits.documents_read,
                parent.metrics.documents_read,
                req.documents_read,
            );
            cap(
                &mut limits.documents_written,
                parent.limits.documents_written,
                parent.metrics.documents_written,
                req.documents_written,
            );
            cap(
                &mut limits.functions_scheduled,
                parent.limits.functions_scheduled,
                parent.metrics.functions_scheduled,
                req.functions_scheduled,
            );
            cap(
                &mut limits.scheduled_function_args_bytes,
                parent.limits.scheduled_function_args_bytes,
                parent.metrics.scheduled_function_args_bytes,
                req.scheduled_function_args_bytes,
            );
            cap(
                &mut limits.files_written,
                parent.limits.files_written,
                parent.metrics.files_written,
                req.files_written,
            );
            cap(
                &mut limits.file_write_bytes,
                parent.limits.file_write_bytes,
                parent.metrics.file_write_bytes,
                req.file_write_bytes,
            );
            cap(
                &mut limits.files_read,
                parent.limits.files_read,
                parent.metrics.files_read,
                req.files_read,
            );
            cap(
                &mut limits.file_read_bytes,
                parent.limits.file_read_bytes,
                parent.metrics.file_read_bytes,
                req.file_read_bytes,
            );
        }
        MetricsLayer {
            metrics: parent.metrics,
            limits,
            enforce: parent.enforce || transaction_limits.is_some(),
        }
    }
}

fn apply_overrides(limits: &mut TransactionMetrics, o: &PartialTransactionMetrics) {
    if let Some(v) = o.bytes_read {
        limits.bytes_read = v;
    }
    if let Some(v) = o.bytes_written {
        limits.bytes_written = v;
    }
    if let Some(v) = o.database_queries {
        limits.database_queries = v;
    }
    if let Some(v) = o.documents_read {
        limits.documents_read = v;
    }
    if let Some(v) = o.documents_written {
        limits.documents_written = v;
    }
    if let Some(v) = o.functions_scheduled {
        limits.functions_scheduled = v;
    }
    if let Some(v) = o.scheduled_function_args_bytes {
        limits.scheduled_function_args_bytes = v;
    }
    if let Some(v) = o.files_written {
        limits.files_written = v;
    }
    if let Some(v) = o.file_write_bytes {
        limits.file_write_bytes = v;
    }
    if let Some(v) = o.files_read {
        limits.files_read = v;
    }
    if let Some(v) = o.file_read_bytes {
        limits.file_read_bytes = v;
    }
}
