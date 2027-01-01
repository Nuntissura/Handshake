//! Product-side schema for `hsk.surreal_swarm_load_report@1` (MT-142 Lane A1,
//! AC-142-5 / AC-142-6): the machine-readable load report the swarm tests
//! fill and the user manual documents.
//!
//! Research basis:
//! `Handshake_Artifacts/WP-KERNEL-012-Native-Editors-Obsidian-VSCode-Parity-v1/MT-142/kb01/research/research_basis.json`
//! (`selected_design.retry_policy.observability` for the counters,
//! `numeric_budgets.ci_profile.required_nonzero_classes` for
//! [`REQUIRED_OPERATION_CLASSES`], `validation_plan.remote_seam` for
//! [`RemoteProofStatus`], `numeric_budgets.machine_context` for
//! [`MachineContext`]).
//!
//! Rules encoded by [`SwarmLoadReport::validate`]:
//! * a class with zero samples is [`PercentileReport::NotRun`], never zeros;
//! * every [`Rate`] carries its numerator and a non-zero denominator;
//! * every required operation class is present in `operation_mix` and either
//!   has `attempted > 0` or is explicitly [`OperationRunStatus::NotRun`];
//! * no string carries a user-profile path or a credential-looking token.
//!
//! Visibility: `pub` because the MT-142 `tests/` swarm target builds and
//! emits this report and `user_manual` documents its field vocabulary.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

/// Schema identifier carried in `schema_id`.
pub const SWARM_LOAD_REPORT_SCHEMA_ID: &str = "hsk.surreal_swarm_load_report@1";

/// Operation classes every CI run must exercise (research basis
/// `numeric_budgets.ci_profile.required_nonzero_classes`).
pub const REQUIRED_OPERATION_CLASSES: [OperationClass; 7] = [
    OperationClass::PointRead,
    OperationClass::RangeOrSearchQuery,
    OperationClass::Create,
    OperationClass::IdempotentUpsert,
    OperationClass::OptimisticVersionedUpdate,
    OperationClass::Delete,
    OperationClass::MultiRecordProjectionOrLedgerTransaction,
];

const FORBIDDEN_PATH_FRAGMENTS: [&str; 4] = ["C:\\Users", "C:/Users", "/home/", "/Users/"];
const FORBIDDEN_SECRET_FRAGMENTS: [&str; 2] = ["password", "token="];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationClass {
    PointRead,
    RangeOrSearchQuery,
    Create,
    IdempotentUpsert,
    OptimisticVersionedUpdate,
    Delete,
    MultiRecordProjectionOrLedgerTransaction,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureClass {
    /// Unclassified error: a genuine correctness or infrastructure failure.
    Terminal,
    RetryExhausted,
    Timeout,
    Cancelled,
    LockWaitTimeout,
    /// Expected loser of a typed compare-and-set race, idempotency divergence
    /// or title race (review R2-1-8): contention, not a correctness failure.
    ExpectedStaleOrConflict,
}

/// Anti-serialization metric (review R2-1-3): summed per-operation latency over
/// the run's wall clock. A ratio near 1 means the workers were globally
/// serialized regardless of any call-boundary gauge; a ratio approaching the
/// worker count means the engine overlapped them.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct EffectiveParallelism {
    pub sum_operation_latency_ms: f64,
    pub wall_clock_ms: u64,
    pub ratio: f64,
}

impl EffectiveParallelism {
    /// `None` when `wall_clock_ms` is zero or the sum is not finite.
    pub fn new(sum_operation_latency_ms: f64, wall_clock_ms: u64) -> Option<Self> {
        if wall_clock_ms == 0 || !sum_operation_latency_ms.is_finite() {
            return None;
        }
        Some(Self {
            sum_operation_latency_ms,
            wall_clock_ms,
            ratio: sum_operation_latency_ms / wall_clock_ms as f64,
        })
    }
}

/// Provenance label of a recorded budget (research basis labels).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetLabel {
    Assumption,
    Measured,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct LatencyBudget {
    pub p99_max_ms: f64,
    pub label: BudgetLabel,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConflictRateBudget {
    pub max_rate: f64,
    pub label: BudgetLabel,
}

/// Recorded (non-gating) numeric budgets (review R2-1-7) so a load-budget
/// regression is readable from the JSON.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LoadBudgets {
    pub per_operation_timeout_ms: u64,
    pub per_worker_timeout_ms: u64,
    pub whole_test_timeout_ms: u64,
    pub latency_p99_budget_ms_by_operation: Option<BTreeMap<OperationClass, LatencyBudget>>,
    pub conflict_rate_budget: Option<ConflictRateBudget>,
}

/// Derived by [`SwarmLoadReport::evaluate_budgets`]; independent of
/// `integrity_verdict`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetVerdict {
    Pass,
    Regression,
    NotConfigured,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineMode {
    /// `Surreal::new::<RocksDb>` in-process (the only shipped mode).
    EmbeddedRocksDb,
    /// A configured remote endpoint (never the default).
    Remote,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationRunStatus {
    Run,
    NotRun,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntegrityVerdict {
    Pass,
    LostWrite,
    DuplicateEffect,
    PartialCommit,
    DirtyRead,
    RetryExhausted,
    Timeout,
    Cancelled,
    NotRun,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteProofStatus {
    NotRunUnconfigured,
    Pass,
    Fail,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoreDriveKind {
    Hdd,
    Ssd,
    Unknown,
}

/// Nearest-rank percentiles over a non-empty sample set.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Percentiles {
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub sample_count: u64,
}

/// Percentiles or an explicit "no samples" marker.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PercentileReport {
    Measured(Percentiles),
    NotRun,
}

/// A ratio that keeps its numerator and denominator.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Rate {
    pub numerator: u64,
    pub denominator: u64,
    pub rate: f64,
}

impl Rate {
    /// `None` when `denominator` is zero.
    pub fn new(numerator: u64, denominator: u64) -> Option<Self> {
        if denominator == 0 {
            return None;
        }
        Some(Self {
            numerator,
            denominator,
            rate: numerator as f64 / denominator as f64,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatasetCardinality {
    pub records: u64,
    pub workspaces: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct OperationMixEntry {
    /// Share of the workload assigned to the class.
    pub share: f64,
    pub status: OperationRunStatus,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntegrityEntry {
    pub row_count: u64,
    pub content_hash: String,
}

/// Measured host facts; never paths or credentials.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineContext {
    pub cpu_model: String,
    pub logical_cpus: u32,
    pub total_memory_bytes: u64,
    pub store_drive_kind: StoreDriveKind,
    pub os: String,
}

/// `hsk.surreal_swarm_load_report@1`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SwarmLoadReport {
    pub schema_id: String,
    pub run_id: String,
    pub source_commit: String,
    pub surrealdb_version: String,
    pub sdk_version: String,
    pub engine_mode: EngineMode,
    pub workload_seed: u64,
    pub worker_count: u32,
    pub operation_count: u64,
    pub dataset_cardinality: DatasetCardinality,
    pub operation_mix: BTreeMap<OperationClass, OperationMixEntry>,
    pub contention_ratio: f64,
    pub attempted_by_operation: BTreeMap<OperationClass, u64>,
    pub succeeded_by_operation: BTreeMap<OperationClass, u64>,
    pub failed_by_operation_and_class: BTreeMap<OperationClass, BTreeMap<FailureClass, u64>>,
    pub conflict_count: u64,
    pub conflict_rate: Rate,
    pub retry_count: u64,
    pub retry_rate: Rate,
    pub retry_exhaustion_count: u64,
    pub lock_wait_ms_p50_p95_p99: PercentileReport,
    pub latency_ms_p50_p95_p99_by_operation: BTreeMap<OperationClass, PercentileReport>,
    pub throughput_operations_per_second: f64,
    pub maximum_concurrent_operations: u32,
    pub timeout_count: u64,
    pub cancellation_count: u64,
    pub shutdown_elapsed_ms: u64,
    /// Keyed by table name.
    pub reopen_integrity_counts_and_hashes: BTreeMap<String, IntegrityEntry>,
    pub integrity_verdict: IntegrityVerdict,
    pub remote_proof_status: RemoteProofStatus,
    pub machine_context: MachineContext,
    pub effective_parallelism: EffectiveParallelism,
    pub budgets: LoadBudgets,
    pub budget_verdict: BudgetVerdict,
}

impl SwarmLoadReport {
    /// Compares measured p99 latencies and the conflict rate against the
    /// recorded budgets. `NotConfigured` when no budget is recorded.
    pub fn evaluate_budgets(&self) -> BudgetVerdict {
        let latency = self.budgets.latency_p99_budget_ms_by_operation.as_ref();
        let conflict = self.budgets.conflict_rate_budget.as_ref();
        if latency.is_none() && conflict.is_none() {
            return BudgetVerdict::NotConfigured;
        }
        let latency_regression = latency.is_some_and(|budgets| {
            budgets.iter().any(|(class, budget)| {
                matches!(
                    self.latency_ms_p50_p95_p99_by_operation.get(class),
                    Some(PercentileReport::Measured(measured)) if measured.p99_ms > budget.p99_max_ms
                )
            })
        });
        let conflict_regression =
            conflict.is_some_and(|budget| self.conflict_rate.rate > budget.max_rate);
        if latency_regression || conflict_regression {
            BudgetVerdict::Regression
        } else {
            BudgetVerdict::Pass
        }
    }

    /// Every problem found, or `Ok` when the report is well-formed.
    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut problems = Vec::new();
        self.check_parallelism_and_budgets(&mut problems);
        if self.schema_id != SWARM_LOAD_REPORT_SCHEMA_ID {
            problems.push(format!(
                "schema_id must be {SWARM_LOAD_REPORT_SCHEMA_ID}, found {}",
                self.schema_id
            ));
        }
        if self.worker_count == 0 {
            problems.push("worker_count must be > 0".to_string());
        }
        if self.operation_count == 0 {
            problems.push("operation_count must be > 0".to_string());
        }
        if !(0.0..=1.0).contains(&self.contention_ratio) {
            problems.push(format!(
                "contention_ratio must be within [0, 1], found {}",
                self.contention_ratio
            ));
        }
        check_percentiles(
            "lock_wait_ms_p50_p95_p99",
            &self.lock_wait_ms_p50_p95_p99,
            &mut problems,
        );
        for (class, report) in &self.latency_ms_p50_p95_p99_by_operation {
            check_percentiles(
                &format!("latency_ms_p50_p95_p99_by_operation[{class:?}]"),
                report,
                &mut problems,
            );
        }
        check_rate("conflict_rate", &self.conflict_rate, &mut problems);
        check_rate("retry_rate", &self.retry_rate, &mut problems);
        self.check_operation_classes(&mut problems);
        self.check_verdicts(&mut problems);
        self.check_strings(&mut problems);
        if problems.is_empty() {
            Ok(())
        } else {
            Err(problems)
        }
    }

    fn check_operation_classes(&self, problems: &mut Vec<String>) {
        for class in REQUIRED_OPERATION_CLASSES {
            match self.operation_mix.get(&class) {
                None => problems.push(format!("operation_mix is missing required class {class:?}")),
                Some(entry) if entry.status == OperationRunStatus::Run => {
                    let attempted = self
                        .attempted_by_operation
                        .get(&class)
                        .copied()
                        .unwrap_or(0);
                    if attempted == 0 {
                        problems.push(format!(
                            "operation class {class:?} is marked run but attempted 0 operations"
                        ));
                    }
                }
                Some(_) => {}
            }
        }
        for (class, succeeded) in &self.succeeded_by_operation {
            let attempted = self.attempted_by_operation.get(class).copied().unwrap_or(0);
            if *succeeded > attempted {
                problems.push(format!(
                    "operation class {class:?} succeeded {succeeded} > attempted {attempted}"
                ));
            }
        }
    }

    fn check_parallelism_and_budgets(&self, problems: &mut Vec<String>) {
        let parallelism = &self.effective_parallelism;
        if parallelism.wall_clock_ms == 0 {
            problems.push("effective_parallelism wall_clock_ms must be > 0".to_string());
        } else {
            let expected = parallelism.sum_operation_latency_ms / parallelism.wall_clock_ms as f64;
            if !parallelism.sum_operation_latency_ms.is_finite()
                || parallelism.sum_operation_latency_ms < 0.0
                || !parallelism.ratio.is_finite()
                || (parallelism.ratio - expected).abs() > 1e-9
            {
                problems.push(format!(
                    "effective_parallelism ratio {} does not equal sum/wall {expected}",
                    parallelism.ratio
                ));
            }
        }
        for (name, value) in [
            (
                "per_operation_timeout_ms",
                self.budgets.per_operation_timeout_ms,
            ),
            ("per_worker_timeout_ms", self.budgets.per_worker_timeout_ms),
            ("whole_test_timeout_ms", self.budgets.whole_test_timeout_ms),
        ] {
            if value == 0 {
                problems.push(format!("budgets.{name} must be > 0"));
            }
        }
        let derived = self.evaluate_budgets();
        if self.budget_verdict != derived {
            problems.push(format!(
                "budget_verdict {:?} does not match the recorded budgets ({derived:?})",
                self.budget_verdict
            ));
        }
    }

    fn check_verdicts(&self, problems: &mut Vec<String>) {
        if self.integrity_verdict == IntegrityVerdict::Pass
            && self.reopen_integrity_counts_and_hashes.is_empty()
        {
            problems.push(
                "integrity_verdict pass requires reopen_integrity_counts_and_hashes entries"
                    .to_string(),
            );
        }
        if self.remote_proof_status == RemoteProofStatus::Pass
            && self.engine_mode != EngineMode::Remote
        {
            problems.push("remote_proof_status pass requires engine_mode remote".to_string());
        }
    }

    fn check_strings(&self, problems: &mut Vec<String>) {
        match serde_json::to_value(self) {
            Ok(value) => {
                let mut offending = BTreeSet::new();
                collect_forbidden_strings(&value, "$", &mut offending);
                problems.extend(offending);
            }
            Err(error) => problems.push(format!("report is not serializable: {error}")),
        }
    }
}

fn check_percentiles(field: &str, report: &PercentileReport, problems: &mut Vec<String>) {
    if let PercentileReport::Measured(percentiles) = report {
        if percentiles.sample_count == 0 {
            problems.push(format!(
                "{field} is measured with sample_count 0; use not_run"
            ));
        }
        let finite = [percentiles.p50_ms, percentiles.p95_ms, percentiles.p99_ms]
            .iter()
            .all(|value| value.is_finite() && *value >= 0.0);
        if !finite {
            problems.push(format!(
                "{field} percentiles must be finite and non-negative"
            ));
        }
    }
}

fn check_rate(field: &str, rate: &Rate, problems: &mut Vec<String>) {
    if rate.denominator == 0 {
        problems.push(format!("{field} denominator must be > 0"));
        return;
    }
    let expected = rate.numerator as f64 / rate.denominator as f64;
    if !rate.rate.is_finite() || (rate.rate - expected).abs() > 1e-9 {
        problems.push(format!(
            "{field} rate {} does not equal numerator/denominator {expected}",
            rate.rate
        ));
    }
}

fn collect_forbidden_strings(
    value: &serde_json::Value,
    path: &str,
    offending: &mut BTreeSet<String>,
) {
    match value {
        serde_json::Value::String(text) => {
            if let Some(fragment) = forbidden_fragment(text) {
                offending.insert(format!("{path} contains forbidden fragment {fragment:?}"));
            }
        }
        serde_json::Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                collect_forbidden_strings(item, &format!("{path}[{index}]"), offending);
            }
        }
        serde_json::Value::Object(fields) => {
            for (key, item) in fields {
                if let Some(fragment) = forbidden_fragment(key) {
                    offending.insert(format!(
                        "{path}.{key} key contains forbidden fragment {fragment:?}"
                    ));
                }
                collect_forbidden_strings(item, &format!("{path}.{key}"), offending);
            }
        }
        _ => {}
    }
}

fn forbidden_fragment(text: &str) -> Option<&'static str> {
    if let Some(fragment) = FORBIDDEN_PATH_FRAGMENTS
        .iter()
        .find(|fragment| text.contains(*fragment))
    {
        return Some(fragment);
    }
    let lowered = text.to_ascii_lowercase();
    FORBIDDEN_SECRET_FRAGMENTS
        .iter()
        .find(|fragment| lowered.contains(*fragment))
        .copied()
}

/// Nearest-rank percentiles (`rank = ceil(p / 100 * n)`, 1-based). Sorts
/// `samples` in place; returns `None` for an empty slice so callers emit
/// [`PercentileReport::NotRun`] instead of zeros. Samples must be finite.
pub fn percentiles_from_samples(samples: &mut [f64]) -> Option<Percentiles> {
    if samples.is_empty() {
        return None;
    }
    samples.sort_by(f64::total_cmp);
    let count = samples.len();
    let pick = |percentile: f64| -> f64 {
        let rank = ((percentile / 100.0) * count as f64).ceil() as usize;
        let index = rank.clamp(1, count) - 1;
        samples.get(index).copied().unwrap_or(0.0)
    };
    Some(Percentiles {
        p50_ms: pick(50.0),
        p95_ms: pick(95.0),
        p99_ms: pick(99.0),
        sample_count: count as u64,
    })
}

/// [`PercentileReport`] from raw samples: `NotRun` when there are none.
pub fn percentile_report_from_samples(samples: &mut [f64]) -> PercentileReport {
    match percentiles_from_samples(samples) {
        Some(percentiles) => PercentileReport::Measured(percentiles),
        None => PercentileReport::NotRun,
    }
}
