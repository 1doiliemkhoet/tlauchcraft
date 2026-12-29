//! Low-overhead import instrumentation. Metrics are observational only and
//! never participate in trust, checksum, READY, or publication decisions.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessorProvenance {
    FreshProcessorExecution,
    VerifiedCacheRestore,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportPhase {
    Resolve,
    Download,
    Hash,
    Stage,
    Publish,
    ForgeProcessor,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhaseMetrics {
    /// Accumulated wall time, except Hash which is accumulated worker CPU time.
    pub elapsed_ms: u128,
    pub bytes: u64,
    pub files: u64,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub cache_invalidated: u64,
    pub processor_provenance: Option<ProcessorProvenance>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportMetrics {
    pub phases: BTreeMap<ImportPhase, PhaseMetrics>,
    pub total_bytes: u64,
    pub total_files: u64,
}

impl ImportMetrics {
    pub fn record_phase(&mut self, phase: ImportPhase, elapsed: Duration, bytes: u64, files: u64) {
        let entry = self.phases.entry(phase).or_default();
        entry.elapsed_ms = entry.elapsed_ms.saturating_add(elapsed.as_millis());
        entry.bytes = entry.bytes.saturating_add(bytes);
        entry.files = entry.files.saturating_add(files);
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.total_files = self.total_files.saturating_add(files);
    }

    pub fn record_cache(&mut self, phase: ImportPhase, hit: bool) {
        let entry = self.phases.entry(phase).or_default();
        if hit {
            entry.cache_hits = entry.cache_hits.saturating_add(1);
        } else {
            entry.cache_misses = entry.cache_misses.saturating_add(1);
        }
    }

    pub fn record_processor_cache(
        &mut self,
        hit: bool,
        invalidated: bool,
        provenance: ProcessorProvenance,
    ) {
        let entry = self.phases.entry(ImportPhase::ForgeProcessor).or_default();
        if hit {
            entry.cache_hits = entry.cache_hits.saturating_add(1);
        } else {
            entry.cache_misses = entry.cache_misses.saturating_add(1);
        }
        if invalidated {
            entry.cache_invalidated = entry.cache_invalidated.saturating_add(1);
        }
        entry.processor_provenance = Some(provenance);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_accumulate_phase_bytes_files_and_cache_outcomes() {
        let mut metrics = ImportMetrics::default();
        metrics.record_phase(ImportPhase::Download, Duration::from_millis(12), 100, 2);
        metrics.record_phase(ImportPhase::Download, Duration::from_millis(8), 50, 1);
        metrics.record_cache(ImportPhase::ForgeProcessor, true);
        metrics.record_cache(ImportPhase::ForgeProcessor, false);
        let download = &metrics.phases[&ImportPhase::Download];
        assert_eq!(download.elapsed_ms, 20);
        assert_eq!(download.bytes, 150);
        assert_eq!(download.files, 3);
        let cache = &metrics.phases[&ImportPhase::ForgeProcessor];
        assert_eq!(cache.cache_hits, 1);
        assert_eq!(cache.cache_misses, 1);
        assert_eq!(metrics.total_bytes, 150);
        assert_eq!(metrics.total_files, 3);
        metrics.record_processor_cache(
            false,
            true,
            ProcessorProvenance::FreshProcessorExecution,
        );
        let processor = &metrics.phases[&ImportPhase::ForgeProcessor];
        assert_eq!(processor.cache_misses, 2);
        assert_eq!(processor.cache_invalidated, 1);
        assert_eq!(
            processor.processor_provenance,
            Some(ProcessorProvenance::FreshProcessorExecution)
        );
        metrics.record_processor_cache(
            true,
            false,
            ProcessorProvenance::VerifiedCacheRestore,
        );
        assert_eq!(
            metrics.phases[&ImportPhase::ForgeProcessor].processor_provenance,
            Some(ProcessorProvenance::VerifiedCacheRestore)
        );
    }
}
