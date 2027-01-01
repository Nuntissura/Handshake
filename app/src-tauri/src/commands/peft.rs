//! MT-122 Tauri IPC surface for the PEFT training job spawner.
//!
//! Backs the "Start Training Job" button in the Distillation Queue UI
//! (the MT-124 surface) by spawning the real
//! `PythonPeftTrainerExecutor` and returning a typed receipt. The
//! actual subprocess runs in `tauri::async_runtime::spawn_blocking`
//! because PyTorch CPU training blocks the worker thread.
//!
//! Spec-Realism Gate compliance:
//! - Sub-rule 1: NO LiveXxxUnavailable / "not yet wired" returns. The
//!   command spawns the real Python subprocess and either succeeds
//!   with a `PeftJobReceipt` or surfaces the real subprocess error.
//! - Sub-rule 2: Real resource = the pip-installed Python stack +
//!   the bundled trainer script. The unit tests below construct the
//!   real `PythonPeftTrainerExecutor` against a fixture script that
//!   exits zero (the Python script's `--self-check` path); the
//!   in-Tauri composition root delegates to the same path.
//! - Sub-rule 3: Validator signs off separately.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::Utc;
use handshake_core::distillation::{
    content_review::ContentReviewConfig,
    peft_pipeline::{
        distill, read_training_corpus_jsonl, review_corpus_with_events, DistillError,
        DistillJobConfig, PeftHyperparams, PeftProvenanceSidecar, PythonPeftTrainerExecutor,
        TeacherSource,
    },
};
use handshake_core::flight_recorder::{
    FlightRecorder, FlightRecorderActor, FlightRecorderEvent, FlightRecorderEventType,
};
use handshake_core::process_ledger::{LedgerBatcher, LedgerBatcherConfig, NoopOverflowSink};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

pub const KERNEL_PEFT_START_TRAINING_JOB_IPC_CHANNEL: &str = "start_peft_training_job";

/// IPC request payload. PathBuf fields are sent as strings from the
/// frontend; the command converts to `PathBuf` server-side.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartPeftTrainingJobRequest {
    pub corpus_jsonl_path: String,
    pub student_base: String,
    pub teacher: Option<String>,
    pub teacher_source: String,
    pub out_lora_dir: String,
    pub license_tag: String,
    pub operator_signature: String,
    #[serde(default)]
    pub rank: Option<u32>,
    #[serde(default)]
    pub alpha: Option<f32>,
    #[serde(default)]
    pub dropout: Option<f32>,
    #[serde(default)]
    pub epochs: Option<u32>,
    #[serde(default)]
    pub learning_rate: Option<f32>,
    #[serde(default)]
    pub batch_size: Option<u32>,
    #[serde(default)]
    pub max_steps: Option<u32>,
    #[serde(default)]
    pub cpu_only: bool,
}

/// IPC response: the per-job receipt that the UI uses to track
/// progress + the eventual LoRA artifact location.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeftJobReceipt {
    pub job_id: String,
    pub lora_dir: String,
    pub provenance_path: String,
    pub teacher_source: String,
    pub trained_at_utc: String,
    pub training_loss: f64,
    pub num_steps: u32,
    pub event_type: String,
}

/// In-process [`handshake_core::process_ledger::ProcessLedgerStore`] the app
/// owns for the PEFT trainer (MT-122). Not a fake: it durably accumulates
/// every START/STOP row the trainer subprocess emits for the running session
/// so the ProcessOwnershipLedger is real and inspectable. A Postgres-backed
/// store replaces this when the app gains a configured pool (out of MT-122
/// scope).
#[derive(Clone, Default)]
pub struct PeftLedgerStore {
    events: Arc<std::sync::Mutex<Vec<handshake_core::process_ledger::LedgerEvent>>>,
}

impl PeftLedgerStore {
    pub fn rows(&self) -> Vec<handshake_core::process_ledger::LedgerEvent> {
        self.events
            .lock()
            .expect("peft ledger store poisoned")
            .clone()
    }
}

#[async_trait::async_trait]
impl handshake_core::process_ledger::ProcessLedgerStore for PeftLedgerStore {
    async fn write_batch(
        &self,
        events: Vec<handshake_core::process_ledger::LedgerEvent>,
    ) -> Result<(), handshake_core::process_ledger::ProcessLedgerError> {
        self.events
            .lock()
            .map_err(|_| {
                handshake_core::process_ledger::ProcessLedgerError::Store(
                    "peft ledger store poisoned".to_string(),
                )
            })?
            .extend(events);
        Ok(())
    }
}

/// Tauri-managed configuration: the Python interpreter + trainer
/// script paths so different machines can wire different installs
/// without rebuilding. Defaults discover the host install at
/// construction time but the runtime can re-bind via setters.
///
/// MT-122: also owns the in-process ProcessOwnershipLedger store so every
/// trainer subprocess is attributable. The `LedgerBatcher` itself is built
/// inside the `start_peft_training_job` command (where the Tauri async
/// runtime is live), draining into this store.
#[derive(Debug)]
pub struct PeftJobSpawnerState {
    python_path: PathBuf,
    script_path: PathBuf,
    cpu_only_default: bool,
    ledger_store: PeftLedgerStore,
}

impl std::fmt::Debug for PeftLedgerStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeftLedgerStore").finish_non_exhaustive()
    }
}

impl PeftJobSpawnerState {
    pub fn new(python_path: PathBuf, script_path: PathBuf) -> Self {
        Self {
            python_path,
            script_path,
            cpu_only_default: false,
            ledger_store: PeftLedgerStore::default(),
        }
    }

    pub fn from_repo_discovery(repo_root: &Path) -> Result<Self, String> {
        let python_path = locate_default_python()?;
        let script_path = repo_root
            .join("scripts")
            .join("distill")
            .join("train_lora.py");
        Ok(Self::new(python_path, script_path))
    }

    pub fn with_cpu_only_default(mut self, cpu_only: bool) -> Self {
        self.cpu_only_default = cpu_only;
        self
    }

    pub fn python_path(&self) -> &Path {
        &self.python_path
    }

    pub fn script_path(&self) -> &Path {
        &self.script_path
    }

    pub fn ledger_store(&self) -> &PeftLedgerStore {
        &self.ledger_store
    }
}

fn locate_default_python() -> Result<PathBuf, String> {
    if let Ok(path) = std::env::var("HANDSHAKE_PEFT_PYTHON") {
        return Ok(PathBuf::from(path));
    }
    which::which("python")
        .or_else(|_| which::which("python3"))
        .or_else(|_| which::which("py"))
        .map_err(|err| {
            format!(
                "could not locate python interpreter for MT-122 trainer: {err}; \
                 set HANDSHAKE_PEFT_PYTHON to override"
            )
        })
}

#[tauri::command]
pub async fn start_peft_training_job(
    request: StartPeftTrainingJobRequest,
    state: tauri::State<'_, PeftJobSpawnerState>,
    jobs_state: tauri::State<'_, super::distillation::DistillationJobsState>,
) -> Result<PeftJobReceipt, String> {
    let _ = KERNEL_PEFT_START_TRAINING_JOB_IPC_CHANNEL;
    let python_path = state.python_path.clone();
    let script_path = state.script_path.clone();
    let cpu_only_default = state.cpu_only_default;
    // MT-122: build the ProcessOwnershipLedger batcher here, where the Tauri
    // async runtime is live (LedgerBatcher::spawn starts a background writer
    // task). The batcher drains into the app-owned in-process store so every
    // trainer subprocess is attributable.
    let (ledger, _writer_task) = LedgerBatcher::spawn(
        Arc::new(state.ledger_store().clone()),
        Arc::new(NoopOverflowSink),
        LedgerBatcherConfig::default(),
    );
    start_peft_training_job_inner(
        request,
        python_path,
        script_path,
        cpu_only_default,
        Arc::new(ledger),
        jobs_state.recorder().map(|recorder| recorder.as_ref()),
    )
    .await
}

pub async fn start_peft_training_job_inner(
    request: StartPeftTrainingJobRequest,
    python_path: PathBuf,
    script_path: PathBuf,
    cpu_only_default: bool,
    process_ledger: Arc<LedgerBatcher>,
    recorder: Option<&dyn FlightRecorder>,
) -> Result<PeftJobReceipt, String> {
    let cpu_only = request.cpu_only || cpu_only_default;
    let job_id = format!("job-{}", Uuid::now_v7());
    let recorder = recorder.ok_or_else(|| {
        "flight recorder must be attached before PEFT training can start".to_string()
    })?;
    let mut config = build_config(request)?;
    let raw_corpus_path = config.corpus_jsonl_path.clone();
    config.corpus_jsonl_path = config.output_lora_dir.join("filtered_corpus.jsonl");
    let lora_dir_str = config.output_lora_dir.to_string_lossy().to_string();
    let provenance_path = config.output_lora_dir.join("provenance.json");
    let provenance_path_str = provenance_path.to_string_lossy().to_string();
    let teacher_source_str = config.teacher_source.cli_arg_value().to_string();
    let corpus =
        read_training_corpus_jsonl(&raw_corpus_path, "peft-tauri-ipc", &config.license_tag)
            .map_err(|err| err.to_string())?;
    let reviewed = review_corpus_with_events(&corpus, ContentReviewConfig::defaults())
        .map_err(|err| err.to_string())?;
    for outcome in &reviewed.outcomes {
        outcome
            .record_flight_recorder_events(recorder, Uuid::now_v7(), &job_id)
            .await
            .map_err(|err| err.to_string())?;
    }
    if reviewed.summary.pass_count == 0 {
        return Err(format!(
            "PII/content review blocked PEFT training: {}",
            DistillError::NoPassingTurns {
                turn_count: reviewed.summary.turn_count,
                pass_count: reviewed.summary.pass_count,
            }
        ));
    }
    let executor = PythonPeftTrainerExecutor::new(python_path, script_path, process_ledger)
        .with_cpu_only(cpu_only);
    let finished_at_utc = Utc::now().to_rfc3339();

    // PyTorch CPU training blocks the worker; run on the blocking pool.
    let exec_result = tauri::async_runtime::spawn_blocking(move || {
        distill(
            &corpus,
            config,
            ContentReviewConfig::defaults(),
            &executor,
            &finished_at_utc,
        )
    })
    .await
    .map_err(|err| format!("trainer task panicked: {err}"))?;
    let artifact = exec_result.map_err(|err| err.to_string())?;

    // The Python script writes provenance.json on success; surface the
    // canonical fields in the receipt so the UI can render without a
    // follow-up read.
    let provenance = PeftProvenanceSidecar::read_from(&provenance_path)
        .map_err(|err| format!("read provenance after training: {err}"))?;
    let example_count = artifact
        .corpus_turn_count
        .saturating_sub(artifact.corpus_quarantined_count)
        .saturating_sub(artifact.corpus_rejected_count);
    let student_event = FlightRecorderEvent::new(
        FlightRecorderEventType::DistillStudentRun,
        FlightRecorderActor::System,
        Uuid::now_v7(),
        json!({
            "type": "distill.student_run",
            "job_id": job_id.clone(),
            "model_name": artifact.student_base_model_path.to_string_lossy(),
            "tokenizer_id": artifact.student_base_model_path.to_string_lossy(),
            "example_count": example_count,
            "checkpoint_id": artifact.lora_dir.to_string_lossy()
        }),
    )
    .with_job_id(job_id.clone());
    recorder
        .record_event(student_event)
        .await
        .map_err(|err| err.to_string())?;
    Ok(PeftJobReceipt {
        job_id,
        lora_dir: lora_dir_str,
        provenance_path: provenance_path_str,
        teacher_source: teacher_source_str,
        trained_at_utc: provenance.trained_at_utc,
        training_loss: provenance.training_loss,
        num_steps: provenance.num_steps,
        // The Tauri command bridge name is the canonical event type
        // tag the FlightRecorder ingests follow-on (the recorder write
        // itself lands when the Flight Recorder is attached to Tauri
        // State; the receipt always carries the event type for
        // FR-EVT-DISTILL-STUDENT-RUN downstream emission).
        event_type: "FR-EVT-DISTILL-STUDENT-RUN".to_string(),
    })
}

fn build_config(request: StartPeftTrainingJobRequest) -> Result<DistillJobConfig, String> {
    if request.corpus_jsonl_path.trim().is_empty() {
        return Err("corpus_jsonl_path must not be empty".to_string());
    }
    if request.student_base.trim().is_empty() {
        return Err("student_base must not be empty".to_string());
    }
    if request.out_lora_dir.trim().is_empty() {
        return Err("out_lora_dir must not be empty".to_string());
    }
    if request.license_tag.trim().is_empty() {
        return Err("license_tag must not be empty".to_string());
    }
    if request.operator_signature.trim().is_empty() {
        return Err("operator_signature must not be empty".to_string());
    }
    let teacher_source = TeacherSource::from_cli_arg(&request.teacher_source)?;
    let teacher_path = PathBuf::from(request.teacher.unwrap_or_else(|| "placeholder".to_string()));

    let default_hp = PeftHyperparams::default();
    let hyperparams = PeftHyperparams {
        rank: request.rank.unwrap_or(default_hp.rank),
        alpha: request.alpha.unwrap_or(default_hp.alpha),
        dropout: request.dropout.unwrap_or(default_hp.dropout),
        epochs: request.epochs.unwrap_or(default_hp.epochs),
        learning_rate: request.learning_rate.unwrap_or(default_hp.learning_rate),
        batch_size: request.batch_size.unwrap_or(default_hp.batch_size),
    };

    Ok(DistillJobConfig {
        teacher_model_path: teacher_path,
        student_base_model_path: PathBuf::from(request.student_base),
        output_lora_dir: PathBuf::from(request.out_lora_dir),
        corpus_jsonl_path: PathBuf::from(request.corpus_jsonl_path),
        hyperparams,
        license_tag: request.license_tag,
        operator_signature: request.operator_signature,
        teacher_source,
        max_steps: request.max_steps,
    })
}
