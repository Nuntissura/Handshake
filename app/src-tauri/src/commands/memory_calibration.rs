//! MT-162 FEMS calibration snapshot IPC.
//!
//! The command is read-only. Production binds to the shared embedded SurrealDB
//! FEMS metrics authority; otherwise the command returns a typed unavailable
//! error rather than a placeholder healthy snapshot.

use std::sync::Arc;

use handshake_core::{
    memory::{
        bitemporal::SurrealBitemporalMemoryIndex,
        calibration::{
            CalibrationCollector, CalibrationError, CalibrationMetrics, CalibrationSnapshot,
            CalibrationThresholds, FemsCalibrationSource, MEMORY_CALIBRATION_SNAPSHOT_COMMAND,
        },
    },
    storage::Database,
};
use tauri::State;

enum MemoryCalibrationBackend {
    Unavailable {
        reason: String,
    },
    Source {
        source: Arc<dyn FemsCalibrationSource>,
        thresholds: CalibrationThresholds,
    },
}

pub struct MemoryCalibrationIpcState {
    backend: MemoryCalibrationBackend,
}

impl Default for MemoryCalibrationIpcState {
    fn default() -> Self {
        Self {
            backend: MemoryCalibrationBackend::Unavailable {
                reason: "embedded SurrealDB calibration authority has not initialized".to_string(),
            },
        }
    }
}

impl MemoryCalibrationIpcState {
    pub fn with_surreal(db: Arc<dyn Database>) -> Self {
        Self::with_source(
            Arc::new(SurrealBitemporalMemoryIndex::with_db(db)),
            CalibrationThresholds::default(),
        )
    }

    pub fn with_metrics(metrics: CalibrationMetrics) -> Self {
        Self::with_source(
            Arc::new(StaticCalibrationSource { metrics }),
            CalibrationThresholds::default(),
        )
    }

    pub fn with_source(
        source: Arc<dyn FemsCalibrationSource>,
        thresholds: CalibrationThresholds,
    ) -> Self {
        Self {
            backend: MemoryCalibrationBackend::Source { source, thresholds },
        }
    }

    pub fn snapshot(&self) -> Result<CalibrationSnapshot, CalibrationError> {
        match &self.backend {
            MemoryCalibrationBackend::Unavailable { reason } => Err(CalibrationError::Io {
                message: reason.clone(),
            }),
            MemoryCalibrationBackend::Source { source, thresholds } => {
                CalibrationCollector::collect_snapshot(source.as_ref(), *thresholds)
            }
        }
    }
}

struct StaticCalibrationSource {
    metrics: CalibrationMetrics,
}

impl FemsCalibrationSource for StaticCalibrationSource {
    fn calibration_metrics(&self) -> Result<CalibrationMetrics, CalibrationError> {
        Ok(self.metrics.clone())
    }
}

#[tauri::command]
pub async fn kernel_memory_calibration_snapshot(
    state: State<'_, MemoryCalibrationIpcState>,
) -> Result<CalibrationSnapshot, String> {
    let _ = MEMORY_CALIBRATION_SNAPSHOT_COMMAND;
    state.snapshot().map_err(|error| error.to_string())
}
