//! Prometheus metrics.

use prometheus::{IntCounter, IntCounterVec, IntGauge, Opts, Registry, TextEncoder};

use crate::db::Db;
use crate::error::Result;

/// Process-wide registry; scale with replicas and aggregate in `PromQL`.
#[derive(Debug)]
pub(crate) struct Metrics {
    registry: Registry,
    hits: IntCounter,
    misses: IntCounter,
    uploads: IntCounter,
    storage_bytes: IntGauge,
}

/// Outcome of a download-URL lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LookupResult {
    Hit,
    Miss,
}

impl Metrics {
    pub(crate) fn new() -> Result<Self, prometheus::Error> {
        let registry = Registry::new();
        // prometheus only ships the process collector on Linux.
        #[cfg(target_os = "linux")]
        registry.register(Box::new(
            prometheus::process_collector::ProcessCollector::for_self(),
        ))?;
        let requests = IntCounterVec::new(
            Opts::new(
                "cache_requests_total",
                "Cache download-URL lookups by result. A restore-key prefix match counts as a hit.",
            ),
            &["result"],
        )?;
        // Resolved once, which also materialises both series at 0 for dashboards.
        let hits = requests.with_label_values(&["hit"]);
        let misses = requests.with_label_values(&["miss"]);
        let uploads = IntCounter::new(
            "cache_uploads_total",
            "Cache uploads finalized into cache entries.",
        )?;
        let storage_bytes = IntGauge::new(
            "cache_storage_bytes",
            "Total bytes of finalized cache payloads tracked across storage locations.",
        )?;
        registry.register(Box::new(requests))?;
        registry.register(Box::new(uploads.clone()))?;
        registry.register(Box::new(storage_bytes.clone()))?;
        Ok(Self {
            registry,
            hits,
            misses,
            uploads,
            storage_bytes,
        })
    }

    pub(crate) fn record_lookup(&self, result: LookupResult) {
        match result {
            LookupResult::Hit => self.hits.inc(),
            LookupResult::Miss => self.misses.inc(),
        }
    }

    pub(crate) fn record_upload(&self) {
        self.uploads.inc();
    }

    /// Renders the text exposition, computing storage bytes from the recorded payload sizes;
    /// rows predating size tracking read as 0 until reconciled on the next startup.
    pub(crate) async fn render(&self, db: &Db) -> Result<String> {
        self.storage_bytes.set(db.stored_bytes().await?);
        Ok(TextEncoder::new().encode_to_string(&self.registry.gather())?)
    }
}
