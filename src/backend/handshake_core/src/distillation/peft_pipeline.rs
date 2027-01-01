//! MT-122: Teacher/student PEFT distillation pipeline.
//!
//! Per Master Spec §4.8 + refinement INF-1 (LoRA-as-distillation-output).
//! PEFT training is not available in Rust at production maturity as of
//! the WP-KERNEL-004 window; the practical path is to spawn a Python
//! subprocess that runs PEFT/Transformers training and writes a LoRA
//! artifact directory. This module is the Rust orchestrator: it gates
//! corpus turns through `ContentReview` (MT-120), writes the filtered
//! corpus to a JSONL file (governed artifact), spawns the configured
//! trainer subprocess, awaits completion, and assembles the
//! `DistilledLoraArtifact` provenance.
//!
//! Subprocess launch is abstracted behind the [`PeftTrainerExecutor`]
//! trait. The production [`PythonPeftTrainerExecutor`] env-isolates the
//! trainer fork (clears the environment, re-injects only an OS-essential
//! allowlist + `HANDSHAKE_DISTILL_*`) and, when a process ledger is
//! attached, registers an attributable `ProcessOwnershipLedger` row on
//! spawn (MT-122). The `ContentReview` gate runs in-process and is fully
//! unit-testable.
//!
//! Adult-production discipline: per GLOBAL-PRODUCTION-002..009 the
//! pipeline never moralises or rewords operator content. The gates
//! are (a) opt-in (MT-121), (b) license + PII review (MT-120), (c)
//! operator-driven hyperparams. No automatic content judgement
//! beyond those.

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use super::content_review::{
    ContentReview, ContentReviewConfig, ContentReviewOutcome, ReviewVerdict,
};
use super::corpus_extractor::{TrainingCorpus, TrainingTurn};
use crate::flight_recorder::{FlightRecorder, RecorderError};
use crate::process_ledger::{
    LedgerBatcher, ProcessEngineKind, ProcessOwnershipRecordId, ProcessStart, ProcessStop,
    SpawnMeta,
};

/// Default owner role recorded on the distillation trainer's
/// ProcessOwnershipLedger row when the caller does not override it.
const DEFAULT_DISTILL_OWNER_ROLE: &str = "DISTILLATION_PIPELINE";

/// OS-essential environment variables the Python trainer subprocess needs to
/// launch. SECURITY (MT-122): the trainer MUST NOT inherit the parent's full
/// environment — a bare fork would leak operator secrets (API keys, tokens,
/// session credentials) into an out-of-process Python process. We clear the
/// environment and re-inject only this allowlist plus `HANDSHAKE_DISTILL_*`
/// configuration. Secret-bearing variables (e.g. `OPENAI_API_KEY`,
/// `ANTHROPIC_API_KEY`) are intentionally excluded.
const TRAINER_ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "PATHEXT",
    "SYSTEMROOT",
    "WINDIR",
    "TEMP",
    "TMP",
    "TMPDIR",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "HOME",
    "USERPROFILE",
    "PYTHONHOME",
];

/// Build the isolated environment for the trainer subprocess from a parent
/// environment iterator: keep only the OS-essential allowlist and
/// `HANDSHAKE_DISTILL_*` configuration; drop everything else (secrets).
fn sandboxed_trainer_env<I>(parent: I) -> Vec<(String, String)>
where
    I: IntoIterator<Item = (String, String)>,
{
    parent
        .into_iter()
        .filter(|(key, _)| {
            TRAINER_ENV_ALLOWLIST
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(key))
                || key.starts_with("HANDSHAKE_DISTILL_")
        })
        .collect()
}

/// Build the ProcessOwnershipLedger row metadata for a distillation trainer
/// subprocess so the fork is attributable (MT-122 red_team control:
/// "Subprocess registered + sandboxed; no unguarded fork"). The dedicated
/// `DistillationJob` engine kind is not yet in `ProcessEngineKind`
/// (process-ledger / MT-069 schema); the row is recorded as
/// `HelperSubprocess` with an explicit distillation marker in metadata.
fn distillation_spawn_meta(pid: u32, owner_role: &str, config: &DistillJobConfig) -> SpawnMeta {
    let mut meta = SpawnMeta::new(pid, ProcessEngineKind::HelperSubprocess, owner_role);
    meta.sandbox_adapter = Some("env_clear_allowlist".to_string());
    meta.mt_id = Some("MT-122".to_string());
    meta.metadata_blob = serde_json::json!({
        "subprocess_kind": "distillation_peft_trainer",
        "mt": "MT-122",
        "teacher_source": config.teacher_source.cli_arg_value(),
        "output_lora_dir": config.output_lora_dir.display().to_string(),
        "env_isolation": "env_clear_allowlist",
    });
    meta
}

/// Build the `ProcessStart` row for a distillation trainer spawn from its
/// `SpawnMeta`. This mirrors `process_ledger::record_spawn` but returns the
/// fully-built `ProcessStart` so the caller can record the matching
/// `ProcessStop` on completion (MT-122 requires both START and STOP rows so
/// the trainer subprocess is attributable AND reclaimable across its full
/// lifecycle).
fn distillation_process_start(
    record_id: ProcessOwnershipRecordId,
    meta: SpawnMeta,
) -> ProcessStart {
    let mut start = ProcessStart::new(meta.engine_kind, meta.owner_role.clone(), meta.owner_wp)
        .with_process_uuid(record_id.as_uuid())
        .with_os_pid(meta.pid)
        .with_metadata_jsonb(meta.metadata_blob)
        .with_sandbox_capabilities_snapshot(meta.sandbox_capabilities_snapshot);
    start.started_at = meta.started_at_utc;
    if let Some(sandbox_adapter) = meta.sandbox_adapter {
        start = start.with_sandbox_adapter_id(sandbox_adapter);
    }
    if let Some(mt_id) = meta.mt_id {
        start = start.with_mt_id(mt_id);
    }
    start
}

/// Operator-tunable hyperparameters. Defaults track common PEFT/LoRA
/// recipes for ~7B instruct models; operators override per run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PeftHyperparams {
    pub rank: u32,
    pub alpha: f32,
    pub dropout: f32,
    pub epochs: u32,
    pub learning_rate: f32,
    pub batch_size: u32,
}

impl Default for PeftHyperparams {
    fn default() -> Self {
        Self {
            rank: 16,
            alpha: 32.0,
            dropout: 0.05,
            epochs: 1,
            learning_rate: 2e-4,
            batch_size: 4,
        }
    }
}

/// Teacher routing per MT-122 operator clarification 2026-05-20.
/// Distillation defaults to CLOUD-TEACHER -> LOCAL-STUDENT; BYOK
/// teachers route through MT-127 CLI bridge by default.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum TeacherSource {
    /// MT-127 governed CLI bridge to a cloud-official CLI (anthropic, openai).
    CliBridge,
    /// MT-125/MT-126 BYOK lanes.
    Byok,
    /// Local-larger-teacher model loaded via transformers (rare default).
    LocalLarger,
}

impl Default for TeacherSource {
    fn default() -> Self {
        TeacherSource::CliBridge
    }
}

impl TeacherSource {
    pub fn cli_arg_value(&self) -> &'static str {
        match self {
            TeacherSource::CliBridge => "CLI_BRIDGE",
            TeacherSource::Byok => "BYOK",
            TeacherSource::LocalLarger => "LOCAL_LARGER",
        }
    }

    pub fn from_cli_arg(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_uppercase().as_str() {
            "CLI_BRIDGE" => Ok(TeacherSource::CliBridge),
            "BYOK" => Ok(TeacherSource::Byok),
            "LOCAL_LARGER" => Ok(TeacherSource::LocalLarger),
            other => Err(format!(
                "unknown teacher_source {other:?}; expected CLI_BRIDGE | BYOK | LOCAL_LARGER"
            )),
        }
    }
}

/// Inputs to a distillation run.
#[derive(Clone, Debug, PartialEq)]
pub struct DistillJobConfig {
    pub teacher_model_path: PathBuf,
    pub student_base_model_path: PathBuf,
    pub output_lora_dir: PathBuf,
    pub corpus_jsonl_path: PathBuf,
    pub hyperparams: PeftHyperparams,
    pub license_tag: String,
    pub operator_signature: String,
    /// Teacher routing (CLI_BRIDGE default per operator clarification).
    pub teacher_source: TeacherSource,
    /// Optional max-steps override. None falls back to the trainer's
    /// per-script default (1 for integration tests).
    pub max_steps: Option<u32>,
}

impl DistillJobConfig {
    /// Returns the Python script path bundled at the repo root. Used by
    /// `PythonPeftTrainerExecutor` and the CLI binary.
    pub fn default_python_script_relative_path() -> PathBuf {
        PathBuf::from("scripts")
            .join("distill")
            .join("train_lora.py")
    }
}

/// On-disk LoRA artifact provenance written alongside the LoRA weights.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DistilledLoraArtifact {
    pub lora_dir: PathBuf,
    pub teacher_model_path: PathBuf,
    pub student_base_model_path: PathBuf,
    pub corpus_path: PathBuf,
    pub corpus_turn_count: u32,
    pub corpus_quarantined_count: u32,
    pub corpus_rejected_count: u32,
    pub hyperparams: PeftHyperparams,
    pub license_tag: String,
    pub operator_signature: String,
    pub finished_at_utc: String,
}

#[derive(Debug, Error)]
pub enum DistillError {
    #[error("distillation config invalid: {0}")]
    InvalidConfig(String),
    #[error("content review fully rejected the corpus: {pass_count} of {turn_count} turns passed")]
    NoPassingTurns {
        turn_count: usize,
        pass_count: usize,
    },
    #[error("corpus jsonl write failed: {0}")]
    CorpusWrite(String),
    #[error("corpus jsonl read failed: {0}")]
    CorpusRead(String),
    #[error("flight recorder write failed: {0}")]
    FlightRecorder(#[from] RecorderError),
    #[error("PEFT trainer subprocess failed: {0}")]
    TrainerExec(String),
    #[error(
        "PEFT trainer environment not attached: {0}; install PEFT/Transformers + wire the \
         subprocess executor (cluster-B sandbox + MT-069 process ledger) before running live \
         distillation"
    )]
    TrainerUnavailable(String),
}

/// Summary of the corpus pass through `ContentReview`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CorpusReviewSummary {
    pub turn_count: usize,
    pub pass_count: usize,
    pub quarantine_count: usize,
    pub reject_count: usize,
}

/// Event-aware corpus review output for callers that need to persist
/// content-review telemetry through Flight Recorder before training.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CorpusReviewWithEvents {
    pub verdicts: Vec<ReviewVerdict>,
    pub outcomes: Vec<ContentReviewOutcome>,
    pub summary: CorpusReviewSummary,
}

/// Abstraction over the actual subprocess launch + sandbox + process
/// ledger registration. The mock impl backs unit tests; the
/// production impl spawns `python scripts/distill/train_lora.py ...`
/// under a SandboxAdapter and registers a ProcessOwnershipLedger row
/// with engine_kind=DistillationJob (MT-069).
pub trait PeftTrainerExecutor {
    fn run(&self, config: &DistillJobConfig) -> Result<(), DistillError>;
}

/// Provenance sidecar written by `scripts/distill/train_lora.py` next
/// to the LoRA artifact directory as `provenance.json`. The Rust
/// orchestrator reads this back after subprocess success to assemble
/// the `DistilledLoraArtifact` returned to the caller.
///
/// Schema: `hsk.distill.lora_provenance@v1`. Field stability is
/// guaranteed; new fields are appended (semver-minor).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PeftProvenanceSidecar {
    pub teacher_model_id: String,
    pub teacher_source: String,
    pub student_base_id: String,
    pub corpus_path: String,
    pub corpus_sha256: Option<String>,
    pub license_tag: String,
    pub operator_signature: String,
    pub trained_at_utc: String,
    pub training_loss: f64,
    pub num_steps: u32,
    pub hyperparams: serde_json::Value,
    #[serde(default)]
    pub format: String,
    #[serde(default)]
    pub schema: String,
}

impl PeftProvenanceSidecar {
    pub fn read_from(path: &Path) -> Result<Self, DistillError> {
        let raw = std::fs::read_to_string(path).map_err(|err| {
            DistillError::TrainerExec(format!("read provenance sidecar {}: {err}", path.display()))
        })?;
        serde_json::from_str(&raw).map_err(|err| {
            DistillError::TrainerExec(format!(
                "parse provenance sidecar {}: {err}",
                path.display()
            ))
        })
    }
}

/// Production `PeftTrainerExecutor` that spawns
/// `python <script> --corpus ... --out ... --teacher-source ...`
/// as a subprocess. The script path is resolved relative to the
/// configured repo root; the python interpreter is configured at
/// construction time so operators can pin the version (Python 3.11+
/// is required for peft/transformers/torch compatibility).
///
/// SECURITY (MT-122): the trainer subprocess is NOT an unguarded fork.
/// Its environment is cleared and re-populated from a strict allowlist
/// ([`sandboxed_trainer_env`]) so operator secrets in the parent
/// environment never reach the Python process. A [`LedgerBatcher`] is
/// MANDATORY at construction: every trainer spawn is registered as an
/// attributable `ProcessOwnershipLedger` START row before the process is
/// awaited and a matching STOP row after it exits, so the fork is always
/// attributable and reclaimable — there is no unattributed code path.
pub struct PythonPeftTrainerExecutor {
    python_path: PathBuf,
    script_path: PathBuf,
    extra_args: Vec<String>,
    cpu_only: bool,
    process_ledger: Arc<LedgerBatcher>,
    owner_role: String,
}

impl PythonPeftTrainerExecutor {
    /// Construct from explicit python+script paths. The process ledger is
    /// mandatory (MT-122): the trainer subprocess is always registered as an
    /// attributable `ProcessOwnershipLedger` row.
    pub fn new(
        python_path: PathBuf,
        script_path: PathBuf,
        process_ledger: Arc<LedgerBatcher>,
    ) -> Self {
        Self {
            python_path,
            script_path,
            extra_args: Vec::new(),
            cpu_only: false,
            process_ledger,
            owner_role: DEFAULT_DISTILL_OWNER_ROLE.to_string(),
        }
    }

    /// Override the owner role recorded on the ledger row (defaults to
    /// `DISTILLATION_PIPELINE`).
    pub fn with_owner_role(mut self, owner_role: impl Into<String>) -> Self {
        self.owner_role = owner_role.into();
        self
    }

    /// Convenience: locate the bundled `train_lora.py` at
    /// `<repo_root>/scripts/distill/train_lora.py`.
    pub fn from_repo_root(
        python_path: PathBuf,
        repo_root: &Path,
        process_ledger: Arc<LedgerBatcher>,
    ) -> Self {
        let script_path = repo_root
            .join("scripts")
            .join("distill")
            .join("train_lora.py");
        Self::new(python_path, script_path, process_ledger)
    }

    /// Force the trainer onto CPU. Required for CI / no-GPU host runs.
    pub fn with_cpu_only(mut self, cpu_only: bool) -> Self {
        self.cpu_only = cpu_only;
        self
    }

    /// Append extra arguments to the subprocess invocation (operator
    /// override surface; e.g. `--max-steps 100`).
    pub fn with_extra_args(mut self, args: Vec<String>) -> Self {
        self.extra_args = args;
        self
    }

    pub fn python_path(&self) -> &Path {
        &self.python_path
    }

    pub fn script_path(&self) -> &Path {
        &self.script_path
    }
}

impl PeftTrainerExecutor for PythonPeftTrainerExecutor {
    fn run(&self, config: &DistillJobConfig) -> Result<(), DistillError> {
        if !self.script_path.is_file() {
            return Err(DistillError::TrainerUnavailable(format!(
                "trainer script missing at {}",
                self.script_path.display()
            )));
        }
        let mut command = Command::new(&self.python_path);
        command
            .arg(&self.script_path)
            .arg("--corpus")
            .arg(&config.corpus_jsonl_path)
            .arg("--teacher")
            .arg(&config.teacher_model_path)
            .arg("--student")
            .arg(&config.student_base_model_path)
            .arg("--teacher-source")
            .arg(config.teacher_source.cli_arg_value())
            .arg("--out")
            .arg(&config.output_lora_dir)
            .arg("--license-tag")
            .arg(&config.license_tag)
            .arg("--operator-signature")
            .arg(&config.operator_signature)
            .arg("--rank")
            .arg(config.hyperparams.rank.to_string())
            .arg("--alpha")
            .arg(config.hyperparams.alpha.to_string())
            .arg("--dropout")
            .arg(config.hyperparams.dropout.to_string())
            .arg("--epochs")
            .arg(config.hyperparams.epochs.to_string())
            .arg("--lr")
            .arg(config.hyperparams.learning_rate.to_string())
            .arg("--batch-size")
            .arg(config.hyperparams.batch_size.to_string());
        if let Some(max_steps) = config.max_steps {
            command.arg("--max-steps").arg(max_steps.to_string());
        }
        if self.cpu_only {
            command.arg("--cpu-only");
        }
        for arg in &self.extra_args {
            command.arg(arg);
        }
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        // HBR-QUIET: the Python trainer is backgrounded by Handshake and must
        // not pop a console window on Windows.
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }

        // SECURITY (MT-122): never inherit the parent environment — clear it
        // and re-inject only the OS-essential allowlist + HANDSHAKE_DISTILL_*
        // so operator secrets cannot leak into the Python trainer subprocess.
        command.env_clear();
        command.envs(sandboxed_trainer_env(std::env::vars()));

        // MT-122: ledger registration is UNCONDITIONAL. The subprocess is
        // spawned, registered as an attributable ProcessOwnershipLedger START
        // row BEFORE it is awaited (so it is never an unguarded/unattributable
        // fork), then a matching STOP row is recorded after it exits so the
        // process is reclaimable across its full lifecycle. There is no
        // unattributed code path.
        let child = command.spawn().map_err(|err| {
            DistillError::TrainerExec(format!(
                "spawn python {}: {err}",
                self.python_path.display()
            ))
        })?;
        let record_id = ProcessOwnershipRecordId::new_v7();
        let start = distillation_process_start(
            record_id,
            distillation_spawn_meta(child.id(), &self.owner_role, config),
        );
        self.process_ledger
            .record_start(start.clone())
            .map_err(|err| {
                DistillError::TrainerExec(format!(
                    "process ledger START registration failed for distillation trainer: {err}"
                ))
            })?;
        let output = child.wait_with_output().map_err(|err| {
            DistillError::TrainerExec(format!(
                "await python {}: {err}",
                self.python_path.display()
            ))
        })?;
        // Record the matching STOP row regardless of trainer exit status so
        // the ProcessOwnershipLedger reflects the full lifecycle (the
        // subprocess is no longer running once wait_with_output returns).
        let stop = ProcessStop::from_start(&start, output.status.code())
            .with_stop_reason("distillation_trainer_exit");
        self.process_ledger.record_stop(stop).map_err(|err| {
            DistillError::TrainerExec(format!(
                "process ledger STOP registration failed for distillation trainer: {err}"
            ))
        })?;
        if !output.status.success() {
            let stderr_text = String::from_utf8_lossy(&output.stderr).into_owned();
            let exit_code = output.status.code().unwrap_or(-1);
            // Exit code 3 from the script = peft/transformers/torch
            // not importable. Surface that distinctly so operators get
            // a clear remediation path.
            if exit_code == 3 {
                return Err(DistillError::TrainerUnavailable(stderr_text));
            }
            return Err(DistillError::TrainerExec(format!(
                "python trainer exited with code {exit_code}: {stderr_text}"
            )));
        }
        Ok(())
    }
}

/// Reviews a corpus through [`ContentReview`] and returns the verdicts
/// per turn alongside aggregate counts. The verdict ordering matches
/// `corpus.turns` ordering so callers can zip if they need per-turn
/// drill-down.
pub fn review_corpus(
    corpus: &TrainingCorpus,
    review_config: ContentReviewConfig,
) -> Result<(Vec<ReviewVerdict>, CorpusReviewSummary), DistillError> {
    let reviewed = review_corpus_with_events(corpus, review_config)?;
    Ok((reviewed.verdicts, reviewed.summary))
}

pub fn review_corpus_with_events(
    corpus: &TrainingCorpus,
    review_config: ContentReviewConfig,
) -> Result<CorpusReviewWithEvents, DistillError> {
    let mut reviewer = ContentReview::new(review_config);
    let mut verdicts = Vec::with_capacity(corpus.turns.len());
    let mut outcomes = Vec::with_capacity(corpus.turns.len());
    let mut pass_count = 0_usize;
    let mut quarantine_count = 0_usize;
    let mut reject_count = 0_usize;
    for turn in &corpus.turns {
        let outcome = reviewer
            .review_with_events(turn)
            .map_err(|err| DistillError::InvalidConfig(format!("content review: {err}")))?;
        let verdict = outcome.verdict.clone();
        match &verdict {
            ReviewVerdict::Pass { .. } => pass_count += 1,
            ReviewVerdict::Quarantine { .. } => quarantine_count += 1,
            ReviewVerdict::Reject { .. } => reject_count += 1,
        }
        verdicts.push(verdict);
        outcomes.push(outcome);
    }
    Ok(CorpusReviewWithEvents {
        verdicts,
        outcomes,
        summary: CorpusReviewSummary {
            turn_count: corpus.turns.len(),
            pass_count,
            quarantine_count,
            reject_count,
        },
    })
}

#[derive(Deserialize)]
struct TrainingCorpusJsonlRow {
    id: Option<String>,
    session_id: Option<String>,
    model_id: Option<String>,
    prompt: String,
    completion: String,
    finish_reason: Option<String>,
    license_tag: Option<String>,
    source_event_ids: Option<Vec<String>>,
    sourced_at_utc: Option<String>,
}

/// Read a JSONL corpus from disk into the richer [`TrainingCorpus`]
/// shape required by ContentReview. Rows written by this module already
/// carry provenance fields; legacy trainer-minimal rows are accepted by
/// filling stable fallback metadata before review.
pub fn read_training_corpus_jsonl(
    path: &Path,
    fallback_session_id: &str,
    fallback_license_tag: &str,
) -> Result<TrainingCorpus, DistillError> {
    let file = File::open(path)
        .map_err(|err| DistillError::CorpusRead(format!("open {}: {err}", path.display())))?;
    let mut turns = Vec::new();
    for (idx, raw) in BufReader::new(file).lines().enumerate() {
        let line_no = idx + 1;
        let raw = raw.map_err(|err| {
            DistillError::CorpusRead(format!("read {} line {line_no}: {err}", path.display()))
        })?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let row: TrainingCorpusJsonlRow = serde_json::from_str(trimmed).map_err(|err| {
            DistillError::CorpusRead(format!(
                "parse {} line {line_no} as training row: {err}",
                path.display()
            ))
        })?;
        turns.push(TrainingTurn {
            id: row.id.unwrap_or_else(|| format!("jsonl-line-{line_no}")),
            session_id: row
                .session_id
                .unwrap_or_else(|| fallback_session_id.to_string()),
            model_id: row.model_id.unwrap_or_else(|| "unknown".to_string()),
            prompt: row.prompt,
            completion: row.completion,
            finish_reason: row.finish_reason,
            license_tag: row
                .license_tag
                .unwrap_or_else(|| fallback_license_tag.to_string()),
            source_event_ids: row.source_event_ids.unwrap_or_default(),
            sourced_at_utc: row.sourced_at_utc.unwrap_or_default(),
        });
    }
    Ok(TrainingCorpus {
        session_id: fallback_session_id.to_string(),
        turns,
    })
}

/// Write the passing turns to a JSONL file in the format the Python
/// trainer expects: one `{ "prompt": ..., "completion": ... }` object
/// per line.
pub fn write_filtered_corpus_jsonl(
    corpus: &TrainingCorpus,
    verdicts: &[ReviewVerdict],
    path: &std::path::Path,
) -> Result<usize, DistillError> {
    use std::io::Write;
    if corpus.turns.len() != verdicts.len() {
        return Err(DistillError::InvalidConfig(format!(
            "turn/verdict length mismatch: {} vs {}",
            corpus.turns.len(),
            verdicts.len()
        )));
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|err| {
                DistillError::CorpusWrite(format!("mkdir {}: {err}", parent.display()))
            })?;
        }
    }
    let mut file = std::fs::File::create(path)
        .map_err(|err| DistillError::CorpusWrite(format!("create {}: {err}", path.display())))?;
    let mut written = 0_usize;
    for (turn, verdict) in corpus.turns.iter().zip(verdicts.iter()) {
        if !matches!(verdict, ReviewVerdict::Pass { .. }) {
            continue;
        }
        let line = serde_json::json!({
            "id": turn.id,
            "prompt": turn.prompt,
            "completion": turn.completion,
            "license_tag": turn.license_tag,
            "model_id": turn.model_id,
            "session_id": turn.session_id,
        })
        .to_string();
        writeln!(file, "{line}")
            .map_err(|err| DistillError::CorpusWrite(format!("write {}: {err}", path.display())))?;
        written += 1;
    }
    Ok(written)
}

/// Top-level orchestrator. The trait-injected executor performs the
/// actual training; this function is responsible for the gating + I/O
/// + provenance assembly.
pub fn distill(
    corpus: &TrainingCorpus,
    config: DistillJobConfig,
    review_config: ContentReviewConfig,
    executor: &dyn PeftTrainerExecutor,
    finished_at_utc: &str,
) -> Result<DistilledLoraArtifact, DistillError> {
    validate_distill_config(&config)?;

    let reviewed = review_corpus_with_events(corpus, review_config)?;
    finish_distill(
        corpus,
        config,
        reviewed.verdicts,
        reviewed.summary,
        executor,
        finished_at_utc,
    )
}

/// Async orchestrator variant for production callers that need
/// content-review telemetry durably recorded before any trainer gate
/// can abort the job.
pub async fn distill_with_flight_recorder<R>(
    corpus: &TrainingCorpus,
    config: DistillJobConfig,
    review_config: ContentReviewConfig,
    executor: &dyn PeftTrainerExecutor,
    finished_at_utc: &str,
    recorder: &R,
    trace_id: Uuid,
    job_id: &str,
) -> Result<DistilledLoraArtifact, DistillError>
where
    R: FlightRecorder + ?Sized,
{
    if job_id.trim().is_empty() {
        return Err(DistillError::InvalidConfig(
            "job_id must not be empty for flight recorder distillation".to_string(),
        ));
    }
    validate_distill_config(&config)?;

    let reviewed = review_corpus_with_events(corpus, review_config)?;
    for outcome in &reviewed.outcomes {
        outcome
            .record_flight_recorder_events(recorder, trace_id, job_id)
            .await?;
    }

    finish_distill(
        corpus,
        config,
        reviewed.verdicts,
        reviewed.summary,
        executor,
        finished_at_utc,
    )
}

fn validate_distill_config(config: &DistillJobConfig) -> Result<(), DistillError> {
    if config.operator_signature.trim().is_empty() {
        return Err(DistillError::InvalidConfig(
            "operator_signature must not be empty".to_string(),
        ));
    }
    if config.license_tag.trim().is_empty() {
        return Err(DistillError::InvalidConfig(
            "license_tag must not be empty".to_string(),
        ));
    }
    Ok(())
}

fn finish_distill(
    corpus: &TrainingCorpus,
    config: DistillJobConfig,
    verdicts: Vec<ReviewVerdict>,
    summary: CorpusReviewSummary,
    executor: &dyn PeftTrainerExecutor,
    finished_at_utc: &str,
) -> Result<DistilledLoraArtifact, DistillError> {
    if summary.pass_count == 0 {
        return Err(DistillError::NoPassingTurns {
            turn_count: summary.turn_count,
            pass_count: summary.pass_count,
        });
    }
    let written = write_filtered_corpus_jsonl(corpus, &verdicts, &config.corpus_jsonl_path)?;
    if written != summary.pass_count {
        return Err(DistillError::CorpusWrite(format!(
            "wrote {written} turns to {} but {} passed review",
            config.corpus_jsonl_path.display(),
            summary.pass_count
        )));
    }
    executor.run(&config)?;
    Ok(DistilledLoraArtifact {
        lora_dir: config.output_lora_dir.clone(),
        teacher_model_path: config.teacher_model_path.clone(),
        student_base_model_path: config.student_base_model_path.clone(),
        corpus_path: config.corpus_jsonl_path.clone(),
        corpus_turn_count: summary.turn_count as u32,
        corpus_quarantined_count: summary.quarantine_count as u32,
        corpus_rejected_count: summary.reject_count as u32,
        hyperparams: config.hyperparams,
        license_tag: config.license_tag,
        operator_signature: config.operator_signature,
        finished_at_utc: finished_at_utc.to_string(),
    })
}
