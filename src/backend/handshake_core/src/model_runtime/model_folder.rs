//! MT-196: the model files of the folder that the person chose, which engine opens each of them, and the Engine
//! Profile that a model and an engine make.
//!
//! The folder is a setting of this computer. A preference record may not hold a path of one computer (Master Spec
//! SET-STORE-003), so the choice, and the files of the models that have a profile, are in a file of the data folder.
//! The profiles themselves stay in the engine profile registry and name their model by its digest only.

use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::UNIX_EPOCH;

use handshake_dexterity::{Device, Engine, EngineProfile, Model, ModelFormat, Preset, Sampling};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::built_in_profile::standard_profile;
use super::chat_models::free_memory_bytes;
use super::chat_template;
use super::llama_cpp::gguf_loader::{gguf_chat_template, gguf_head};
use super::{EngineProfileSnapshotV1, ModelCatalog, ModelCatalogEntry, ModelRuntimeError};

const STATE_FILE: &str = "chat-model-folder.json";
const DEEPEST_FOLDER: usize = 4;
const MOST_FILES: usize = 5_000;
const MAX_CONFIG_BYTES: u64 = 4 * 1024 * 1024;
/// A model of the GenieX configuration, which is in no folder.
const GENIE_X_PREFIX: &str = "genie_x:";

#[derive(Debug, Default, Serialize, Deserialize)]
struct Saved {
    folder: Option<String>,
    #[serde(default)]
    models: Vec<SavedModel>,
}

/// The file of a model that has a profile, as it was when its digest was worked out.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct SavedModel {
    path: String,
    binding: String,
    artifact_sha256: String,
    content_sha256: String,
    bytes: u64,
    modified_ms: u64,
    /// What a llama.cpp chat with it sends: its own chat template or plain text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    chat_format: Option<String>,
}

/// The folder and its models.
#[derive(Debug, Serialize)]
pub struct ModelFolderView {
    pub folder: Option<String>,
    /// The folder of LM Studio, offered when it is another one.
    pub suggestion: Option<String>,
    /// Why the chosen folder shows no models.
    pub problem: Option<String>,
    /// Why GenieX cannot run on this computer at all.
    pub genie_x_problem: Option<String>,
    pub models: Vec<FolderModel>,
    /// What the llama.cpp profile of a model sends, by the digest of the model files.
    pub chat_formats: BTreeMap<String, String>,
}

/// One model. An engine field is `None` when that engine opens the model, else why it does not.
#[derive(Debug, Serialize)]
pub struct FolderModel {
    /// What [`prepare`] takes: the path below the folder, or a model of the GenieX configuration.
    pub model: String,
    pub name: String,
    pub detail: String,
    pub candle: Option<String>,
    pub llama_cpp: Option<String>,
    pub genie_x: Option<String>,
    /// Set when the free memory does not hold the model now with that engine.
    pub candle_memory: Option<String>,
    pub llama_cpp_memory: Option<String>,
}

/// Where the work on a model and an engine stands.
#[derive(Debug, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Preparation {
    /// The digest of the model files is being worked out; ask again.
    Working { done_bytes: u64, total_bytes: u64 },
    /// The profile to store, or the stored one of the same model and engine.
    Ready { snapshot: EngineProfileSnapshotV1, already_saved: bool },
    Failed { reason: String },
}

/// The folder of this computer's app data.
pub(crate) fn data_dir() -> Option<PathBuf> {
    std::env::var_os("HANDSHAKE_DATA_DIR").filter(|dir| !dir.is_empty()).map(PathBuf::from)
        .or_else(|| dirs::data_local_dir().map(|dir| dir.join("handshake")))
}

fn state_path() -> Option<PathBuf> {
    Some(data_dir()?.join(STATE_FILE))
}

/// A file opened so that others can read it, and nothing can write, delete or rename it while the handle is open.
#[cfg(windows)]
pub(crate) fn open_held(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    // FILE_SHARE_READ only.
    std::fs::OpenOptions::new().read(true).share_mode(0x0000_0001).open(path)
}

/// The person's own model file, held where it is (see [`open_held`]), and the path that the handle names: no folder
/// link leads there that could be pointed elsewhere, and Windows does not rename a folder while a file in it is
/// held. `None`: this file cannot be held so and is copied.
#[cfg(windows)]
pub(crate) fn hold_in_place(source: &Path) -> Option<(std::fs::File, PathBuf)> {
    let held = open_held(source).ok()?;
    if !held.metadata().ok()?.is_file() {
        return None;
    }
    let path = held_path(&held)?;
    // The computer of a share can change the file past this hold.
    (!on_network_share(&path)).then_some((held, path))
}

#[cfg(windows)]
fn held_path(file: &std::fs::File) -> Option<PathBuf> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;

    let mut buffer = vec![0_u16; 32_768];
    // SAFETY: the handle is live for the call and the length passed is that of the buffer.
    let length = unsafe {
        GetFinalPathNameByHandleW(file.as_raw_handle() as _, buffer.as_mut_ptr(), buffer.len() as u32, 0)
    };
    let length = usize::try_from(length).ok().filter(|length| *length > 0 && *length < buffer.len())?;
    let path = String::from_utf16(&buffer[..length]).ok()?;
    // The plain form of a drive path, while it is short enough for every reader.
    Some(match path.strip_prefix(r"\\?\") {
        Some(plain) if !plain.starts_with(r"UNC\") && plain.len() < 248 => plain.into(),
        _ => path.into(),
    })
}

/// The name that the folder of a llama.cpp model copy begins with.
pub(crate) const STAGE_PREFIX: &str = "handshake-llama-gguf-";

/// The folder of the model copies, claimed by this backend for as long as it runs. A backend that finds no other
/// claim on it first removes what killed loads have left there.
fn claim_stage_folder() -> std::io::Result<PathBuf> {
    static CLAIM: OnceLock<std::fs::File> = OnceLock::new();
    let folder = data_dir()
        .ok_or_else(|| std::io::Error::other("no data folder"))?
        .join("model-stage");
    std::fs::create_dir_all(&folder)?;
    if CLAIM.get().is_none() {
        let claim = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(folder.join("in-use.lock"))?;
        if fs2::FileExt::try_lock_exclusive(&claim).is_ok() {
            // Not through a link: what the folder leads to then is not the app's alone.
            if std::fs::symlink_metadata(&folder)?.is_dir() {
                remove_left_copies(&folder);
            }
            fs2::FileExt::unlock(&claim)?;
        }
        fs2::FileExt::lock_shared(&claim)?;
        let _ = CLAIM.set(claim);
    }
    Ok(folder)
}

/// Removes only what the app writes: a folder of its own name with its one file in it. A link is not followed, and a
/// folder that holds anything else stays.
fn remove_left_copies(folder: &Path) {
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        // The type of the entry itself: a link to a folder is not a folder here.
        if !entry.file_type().is_ok_and(|kind| kind.is_dir())
            || !entry.file_name().to_string_lossy().starts_with(STAGE_PREFIX)
        {
            continue;
        }
        let copy = entry.path().join("model.gguf");
        if let Some(data) = std::fs::symlink_metadata(&copy).ok().filter(std::fs::Metadata::is_file) {
            let mut permissions = data.permissions();
            permissions.set_readonly(false);
            let _ = std::fs::set_permissions(&copy, permissions);
            if std::fs::remove_file(&copy).is_ok() {
                tracing::info!(target: "handshake_core", file = %copy.display(), bytes = data.len(), "removed a model copy that a killed load left");
            }
        }
        let _ = std::fs::remove_dir(entry.path());
    }
}

/// Called where the backend builds its model catalog at its start.
pub(crate) fn remove_left_copies_at_start() {
    if let Err(error) = claim_stage_folder() {
        tracing::warn!(target: "handshake_core", %error, "cannot look for left model copies");
    }
}

/// Where a model that cannot be held in place is copied to before a load, with room for its `bytes`.
pub(crate) fn stage_folder(bytes: u64) -> Result<PathBuf, ModelRuntimeError> {
    let folder = claim_stage_folder().map_err(|error| {
        ModelRuntimeError::LoadError(format!("cannot use the folder for a copy of the model: {error}"))
    })?;
    let free = fs2::available_space(&folder).map_err(|error| {
        ModelRuntimeError::LoadError(format!("cannot use {}: {error}", folder.display()))
    })?;
    // Leave the drive some room of its own.
    let needed = bytes.saturating_add(1 << 30);
    if free < needed {
        return Err(ModelRuntimeError::LoadError(format!(
            "This model is on a network drive or another program holds it, so it is copied before loading: \
             {} needs {} free and has {}",
            folder.display(),
            gigabytes(needed),
            gigabytes(free)
        )));
    }
    tracing::warn!(target: "handshake_core", folder = %folder.display(), bytes, "copying a model that cannot be held in place");
    Ok(folder)
}

/// Whether a file lies on a network share, also by way of a mapped drive or a folder link.
pub(crate) fn on_network_share(path: &Path) -> bool {
    use std::path::Prefix;
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    matches!(resolved.components().next(), Some(Component::Prefix(prefix))
        if matches!(prefix.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..)))
}

/// One writer at a time.
fn state_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn read_state() -> Saved {
    let Some(text) = state_path().and_then(|path| std::fs::read(path).ok()) else {
        return Saved::default();
    };
    serde_json::from_slice(&text).unwrap_or_else(|error| {
        tracing::warn!(target: "handshake_core", %error, "the chosen model folder could not be read");
        Saved::default()
    })
}

/// Written beside the file and then renamed over it, so that a cut-off write leaves the old file.
fn write_state(saved: &Saved) -> std::io::Result<()> {
    let path = state_path().ok_or_else(|| std::io::Error::other("this computer has no data folder"))?;
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let beside = path.with_extension("json.new");
    let mut file = std::fs::File::create(&beside)?;
    file.write_all(&serde_json::to_vec_pretty(saved)?)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(beside, path)
}

/// Chooses the folder. It has to be there.
pub fn set_folder(folder: &str) -> Result<(), String> {
    let folder = folder.trim();
    if folder.is_empty() {
        return Err("Write the whole path of the folder that holds your model files first.".into());
    }
    if !Path::new(folder).is_absolute() || !Path::new(folder).is_dir() {
        return Err(format!("There is no folder {folder}. Give the whole path of a folder on this computer."));
    }
    let _writer = state_lock();
    let mut saved = read_state();
    saved.folder = Some(folder.to_owned());
    write_state(&saved).map_err(|error| format!("The folder could not be stored: {error}"))
}

fn lm_studio_folder() -> Option<String> {
    let home = dirs::home_dir()?;
    let studio = std::fs::read_to_string(home.join(".lmstudio-home-pointer")).ok()
        .map(|path| PathBuf::from(path.trim()))
        .unwrap_or_else(|| home.join(".lmstudio"));
    let settings: serde_json::Value = serde_json::from_slice(&std::fs::read(studio.join("settings.json")).ok()?).ok()?;
    let folder = settings.get("downloadsFolder")?.as_str()?;
    Path::new(folder).is_dir().then(|| folder.to_owned())
}

/// The folder, its models and what opens them. Reads only the heads of the files.
pub fn view(catalog: Option<&ModelCatalog>) -> ModelFolderView {
    let folder = read_state().folder;
    let configured: Vec<_> = catalog.map(ModelCatalog::list).unwrap_or_default().into_iter()
        .filter(|entry| entry.runtime_binding == "genie_x").collect();
    let genie_x_problem = if std::env::var_os("HANDSHAKE_GENIEX_CONFIG_PATH").is_none() {
        Some("GenieX is not set up on this computer: the backend was started without its configuration \
              (HANDSHAKE_GENIEX_CONFIG_PATH).".to_owned())
    } else if configured.is_empty() {
        Some("GenieX did not start. The backend log says why.".to_owned())
    } else {
        None
    };
    let mut problem = None;
    let mut models: Vec<FolderModel> = configured.iter().map(genie_x_model).collect();
    if let Some(folder) = folder.as_deref() {
        match walk(Path::new(folder)) {
            Ok(found) => {
                if found.is_empty() {
                    problem = Some(format!("The folder {folder} holds no GGUF and no safetensors model."));
                }
                let free = free_memory_bytes();
                models.extend(found.iter().map(|file| describe(file, genie_x_problem.as_deref(), free)));
            }
            Err(error) => problem = Some(format!("The folder {folder} cannot be read: {error}")),
        }
    }
    ModelFolderView {
        suggestion: lm_studio_folder().filter(|suggestion| folder.as_ref() != Some(suggestion)),
        folder,
        problem,
        genie_x_problem,
        models,
        // What a model did when it was loaded goes before what was found when its file was read.
        chat_formats: read_state().models.into_iter()
            .filter_map(|model| Some((model.content_sha256, model.chat_format?)))
            .chain(chat_template::lines_of_loaded())
            .collect(),
    }
}

/// A model of the folder: one file, or the parts of one model.
struct Found {
    name: String,
    path: PathBuf,
    bytes: u64,
    parts: usize,
    safetensors: bool,
}

fn walk(folder: &Path) -> std::io::Result<Vec<Found>> {
    let mut found = Vec::new();
    let mut folders = vec![(folder.to_path_buf(), 0)];
    let mut seen = 0;
    std::fs::read_dir(folder)?;
    while let Some((current, depth)) = folders.pop() {
        let Ok(entries) = std::fs::read_dir(&current) else { continue };
        let mut files = Vec::new();
        for entry in entries.flatten() {
            seen += 1;
            if seen > MOST_FILES {
                break;
            }
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_dir() && depth < DEEPEST_FOLDER {
                folders.push((entry.path(), depth + 1));
            } else if kind.is_file() {
                files.push((entry.path(), entry.metadata().map(|data| data.len()).unwrap_or(0)));
            }
        }
        files.sort();
        let relative = |path: &Path| path.strip_prefix(folder).unwrap_or(path).to_string_lossy().replace('\\', "/");
        let mut weights = Vec::new();
        for (path, bytes) in &files {
            let lower = path.file_name().and_then(|name| name.to_str()).unwrap_or("").to_ascii_lowercase();
            if lower.ends_with(".safetensors") {
                weights.push((path.clone(), *bytes));
            }
            // A projector for pictures is not a model of its own.
            if !lower.ends_with(".gguf") || lower.contains("mmproj") {
                continue;
            }
            let (mut bytes, mut parts) = (*bytes, 1);
            if let Some((stem, part)) = split_part(&lower) {
                if part != 1 {
                    continue;
                }
                let others = files.iter().filter(|(other, _)| other != path && other.file_name()
                    .and_then(|name| name.to_str())
                    .and_then(|name| split_part(&name.to_ascii_lowercase()).map(|(other, _)| other == stem))
                    .unwrap_or(false));
                for (_, more) in others {
                    bytes += more;
                    parts += 1;
                }
            }
            found.push(Found { name: relative(path), path: path.clone(), bytes, parts, safetensors: false });
        }
        // Weights without a configuration beside them are no model of their own.
        if !weights.is_empty() && files.iter().any(|(path, _)| path.ends_with("config.json")) {
            found.push(Found {
                name: relative(&current),
                path: weights[0].0.clone(),
                bytes: weights.iter().map(|(_, bytes)| bytes).sum(),
                parts: weights.len(),
                safetensors: true,
            });
        }
    }
    found.sort_by(|left, right| left.name.to_ascii_lowercase().cmp(&right.name.to_ascii_lowercase()));
    Ok(found)
}

/// `name-00002-of-00005.gguf` is part 2 of `name`.
fn split_part(lower: &str) -> Option<(&str, u32)> {
    let rest = lower.strip_suffix(".gguf")?;
    let (rest, total) = rest.rsplit_once("-of-")?;
    let (stem, part) = rest.rsplit_once('-')?;
    (total.len() == 5 && part.len() == 5 && total.bytes().all(|byte| byte.is_ascii_digit()))
        .then_some(())?;
    Some((stem, part.parse().ok()?))
}

/// What opens a model: the reasons against Candle and llama.cpp, and the architecture.
struct Verdict {
    candle: Option<String>,
    llama_cpp: Option<String>,
    architecture: Option<String>,
}

fn judge(file: &Found) -> Verdict {
    let mut verdict = if file.safetensors { judge_safetensors(file) } else { judge_gguf(file) };
    if !cfg!(feature = "candle-runtime-engine") {
        verdict.candle = Some("This build of Handshake has no Candle engine.".into());
    }
    if !cfg!(feature = "llama-cpp-runtime-engine") && !file.safetensors {
        verdict.llama_cpp = Some("This build of Handshake has no llama.cpp engine.".into());
    }
    verdict
}

fn neither(reason: &str, architecture: Option<String>) -> Verdict {
    Verdict { candle: Some(reason.to_owned()), llama_cpp: Some(reason.to_owned()), architecture }
}

/// What the llama.cpp of this build loads: `LLM_ARCH_NAMES` of llama-cpp-sys-2 0.1.146. Without the check the
/// list would promise a model that fails at its first answer. Renew it with that crate.
const LLAMA_CPP_ARCHITECTURES: &[&str] = &[
    "llama", "llama4", "deci", "falcon", "grok", "gpt2", "gptj", "gptneox", "mpt", "baichuan", "starcoder",
    "refact", "bert", "modern-bert", "nomic-bert", "nomic-bert-moe", "neo-bert", "jina-bert-v2",
    "jina-bert-v3", "eurobert", "bloom", "stablelm", "qwen", "qwen2", "qwen2moe", "qwen2vl", "qwen3",
    "qwen3moe", "qwen3next", "qwen3vl", "qwen3vlmoe", "qwen35", "qwen35moe", "phi2", "phi3", "phimoe",
    "plamo", "plamo2", "plamo3", "codeshell", "orion", "internlm2", "minicpm", "minicpm3", "gemma", "gemma2",
    "gemma3", "gemma3n", "gemma4", "gemma-embedding", "starcoder2", "mamba", "mamba2", "jamba", "falcon-h1",
    "xverse", "command-r", "cohere2", "dbrx", "olmo", "olmo2", "olmoe", "openelm", "arctic", "deepseek",
    "deepseek2", "deepseek2-ocr", "chatglm", "glm4", "glm4moe", "glm-dsa", "bitnet", "t5", "t5encoder",
    "jais", "jais2", "nemotron", "nemotron_h", "nemotron_h_moe", "exaone", "exaone4", "exaone-moe", "rwkv6",
    "rwkv6qwen2", "rwkv7", "arwkv7", "granite", "granitemoe", "granitehybrid", "chameleon",
    "wavtokenizer-dec", "plm", "bailingmoe", "bailingmoe2", "dots1", "arcee", "afmoe", "ernie4_5",
    "ernie4_5-moe", "hunyuan-moe", "hunyuan-dense", "smollm3", "gpt-oss", "lfm2", "lfm2moe", "dream",
    "smallthinker", "llada", "llada-moe", "seed_oss", "grovemoe", "apertus", "minimax-m2", "cogvlm", "rnd1",
    "pangu-embedded", "mistral3", "mistral4", "paddleocr", "mimo2", "step35", "llama-embed", "maincoder",
    "kimi-linear",
];

fn judge_gguf(file: &Found) -> Verdict {
    let head = match gguf_head(&file.path) {
        Ok(head) => head,
        Err(_) => return neither("The file is not a GGUF model that can be read.", None),
    };
    let architecture = head.architecture.clone();
    if file.parts > 1 {
        return neither(
            "The model is split over several files; the file check covers one file only.",
            architecture,
        );
    }
    let name = head.architecture.as_deref().unwrap_or("unnamed");
    if matches!(name, "bert" | "nomic-bert" | "nomic-bert-moe" | "jina-bert-v2" | "t5encoder") {
        return neither("An embedding or encoder model; it does not chat.", architecture);
    }
    if head.context_length.is_none() {
        return neither("The file states no context length.", architecture);
    }
    let tokenizer = head.tokenizer_model.as_deref().unwrap_or("");
    let pre = head.tokenizer_pre.as_deref().unwrap_or("");
    let candle = match name {
        "llama" if supports_candle_tokenizer(name, tokenizer, pre) => candle_tensor_problem(&file.path),
        "qwen3" if supports_candle_tokenizer(name, tokenizer, pre) => None,
        "qwen3" | "llama" if tokenizer == "llama" => Some(
            "Candle reads the tokenizers of Llama 3 and Qwen3 only; this model has a SentencePiece tokenizer.".into(),
        ),
        "qwen3" | "llama" => Some(format!(
            "Candle reads the tokenizers of Llama 3 and Qwen3 only; this model has another one ({pre})."
        )),
        other => Some(format!("Candle does not open the {other} architecture.")),
    };
    let llama_cpp = (!LLAMA_CPP_ARCHITECTURES.contains(&name))
        .then(|| format!("The llama.cpp of this app does not know the {name} architecture yet."));
    Verdict { candle, llama_cpp, architecture }
}

#[cfg(feature = "candle-runtime-engine")]
fn supports_candle_tokenizer(architecture: &str, model: &str, pre: &str) -> bool {
    super::candle::tokenizer::supports_gguf_tokenizer(architecture, model, pre)
}

#[cfg(not(feature = "candle-runtime-engine"))]
fn supports_candle_tokenizer(_: &str, _: &str, _: &str) -> bool {
    false
}

/// Only the table of the tensors and the keys past what the head above reads tell these.
#[cfg(feature = "candle-runtime-engine")]
fn candle_tensor_problem(path: &Path) -> Option<String> {
    let content = std::fs::File::open(path).ok().and_then(|file| {
        candle_core::quantized::gguf_file::Content::read(&mut std::io::BufReader::new(file)).ok()
    });
    match content {
        Some(content) if super::candle::transformer::gguf_scales_positions(&content) => Some(
            "This file needs llama.cpp: Candle does not apply its position scaling and would answer differently."
                .into(),
        ),
        Some(content) if super::candle::transformer::gguf_llama_head_width_differs(&content) => Some(
            "This file needs llama.cpp: Candle reads only attention heads of the usual width.".into(),
        ),
        Some(_) => None,
        None => Some("Candle cannot read the tensors of this file.".into()),
    }
}

#[cfg(not(feature = "candle-runtime-engine"))]
fn candle_tensor_problem(_: &Path) -> Option<String> {
    None
}

fn judge_safetensors(file: &Found) -> Verdict {
    let folder = file.path.parent().unwrap_or_else(|| Path::new("."));
    let mut text = Vec::new();
    let config: serde_json::Value = std::fs::File::open(folder.join("config.json"))
        .and_then(|config| config.take(MAX_CONFIG_BYTES).read_to_end(&mut text))
        .ok()
        .and_then(|_| serde_json::from_slice(&text).ok())
        .unwrap_or_default();
    let kind = config["model_type"].as_str().unwrap_or("unnamed").to_owned();
    let context = config["max_position_embeddings"].as_u64().and_then(|length| u32::try_from(length).ok())
        .filter(|length| *length > 0);
    let candle = if kind != "llama" {
        Some(format!("Candle does not open the {kind} architecture from safetensors."))
    } else if file.parts > 1 {
        Some("The weights are split over several files; Candle reads one weights file.".into())
    } else if !folder.join("tokenizer.json").is_file() {
        Some("The folder has no tokenizer.json.".into())
    } else if context.is_none() {
        Some("The configuration states no context length.".into())
    } else {
        None
    };
    let llama_cpp = Some("llama.cpp reads GGUF files only.".into());
    Verdict { candle, llama_cpp, architecture: Some(kind) }
}

fn gigabytes(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / 1e9)
}

/// Beside the weights: the context and the engine.
const ENGINE_MEMORY_BYTES: u64 = 512 * 1024 * 1024;

/// `copies` is how often the weights are in memory while the engine loads them.
fn memory_warning(bytes: u64, copies: u64, free: Option<u64>) -> Option<String> {
    let needed = bytes.saturating_mul(copies).saturating_add(ENGINE_MEMORY_BYTES);
    free.filter(|free| *free < needed).map(|free| {
        format!("Needs about {} of free memory; {} are free now.", gigabytes(needed), gigabytes(free))
    })
}

/// llama.cpp holds the weights once; Candle also holds the bytes it reads, and reads safetensors weights into
/// numbers of twice the usual size.
pub(crate) const LLAMA_CPP_COPIES: u64 = 1;

pub(crate) fn candle_copies(safetensors: bool) -> u64 {
    if safetensors { 3 } else { 2 }
}

/// Refuses a load that the free memory does not hold, before it takes the backend down.
pub(crate) fn require_memory(path: &Path, copies: u64) -> Result<(), ModelRuntimeError> {
    let bytes = std::fs::metadata(path).map(|data| data.len()).unwrap_or(0);
    match memory_warning(bytes, copies, free_memory_bytes()) {
        Some(warning) => Err(ModelRuntimeError::LoadError(format!("Not enough free memory for this model. {warning}"))),
        None => Ok(()),
    }
}

fn network_note(path: &Path) -> Option<String> {
    on_network_share(path)
        .then(|| "On a network drive: the file is copied to this computer at each load.".to_owned())
}

fn describe(file: &Found, genie_x_problem: Option<&str>, free: Option<u64>) -> FolderModel {
    let verdict = judge(file);
    let mut detail = vec![if file.safetensors { "safetensors".to_owned() } else { "GGUF".to_owned() }];
    detail.extend(verdict.architecture);
    detail.push(gigabytes(file.bytes));
    if file.parts > 1 {
        detail.push(format!("{} files", file.parts));
    }
    FolderModel {
        model: file.name.clone(),
        name: file.name.clone(),
        detail: detail.join(", "),
        candle: verdict.candle,
        llama_cpp: verdict.llama_cpp,
        genie_x: Some(genie_x_problem.map_or_else(
            || "GenieX opens only the models of its own configuration.".to_owned(),
            str::to_owned,
        )),
        candle_memory: memory_warning(file.bytes, candle_copies(file.safetensors), free)
            .or_else(|| network_note(&file.path)),
        llama_cpp_memory: memory_warning(file.bytes, LLAMA_CPP_COPIES, free).or_else(|| network_note(&file.path)),
    }
}

fn genie_x_model(entry: &ModelCatalogEntry) -> FolderModel {
    let belongs = Some("This model belongs to the GenieX configuration.".to_owned());
    FolderModel {
        model: format!("{GENIE_X_PREFIX}{}", entry.display_name),
        name: entry.display_name.clone(),
        detail: "from the GenieX configuration".into(),
        candle: belongs.clone(),
        llama_cpp: belongs,
        genie_x: (!entry.artifact_path.to_ascii_lowercase().ends_with(".gguf")).then(|| {
            "A QAIRT model: make its profile under Advanced, with its compiled context length.".to_owned()
        }),
        candle_memory: None,
        llama_cpp_memory: None,
    }
}

fn length_and_time(path: &Path) -> Option<(u64, u64)> {
    let data = std::fs::metadata(path).ok()?;
    let modified = data.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some((data.len(), u64::try_from(modified.as_millis()).ok()?))
}

fn unchanged(model: &SavedModel) -> bool {
    length_and_time(Path::new(&model.path)) == Some((model.bytes, model.modified_ms))
}

fn name_of(path: &Path) -> String {
    let weights = path.extension().is_some_and(|extension| extension.eq_ignore_ascii_case("safetensors"));
    // A safetensors file is mostly called `model`; its folder has the name of the model.
    let named = if weights { path.parent().and_then(Path::file_name) } else { path.file_stem() };
    named.unwrap_or_default().to_string_lossy().into_owned()
}

/// Puts the models that have a profile into the catalog, to be loaded when a chat uses them. A file that changed
/// since its profile was made stays out: its digest is no longer the one the profile names.
pub(crate) fn register_saved(catalog: &ModelCatalog) {
    for model in read_state().models.iter().filter(|model| unchanged(model)) {
        register(catalog, model);
    }
}

fn register(catalog: &ModelCatalog, model: &SavedModel) -> ModelCatalogEntry {
    catalog.add_on_demand(&model.path, &model.binding, &name_of(Path::new(&model.path)), &model.artifact_sha256)
}

/// The digest of the files of one model, while it is worked out.
struct Job {
    done: AtomicU64,
    total: u64,
    outcome: OnceLock<Result<SavedModel, String>>,
}

fn jobs() -> std::sync::MutexGuard<'static, HashMap<(PathBuf, &'static str), Arc<Job>>> {
    static JOBS: OnceLock<Mutex<HashMap<(PathBuf, &'static str), Arc<Job>>>> = OnceLock::new();
    JOBS.get_or_init(Mutex::default).lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn digest_files(path: &Path, binding: &'static str, done: &AtomicU64) -> Result<SavedModel, String> {
    let unreadable = |error: std::io::Error| format!("The model file could not be read: {error}");
    let before = length_and_time(path).ok_or_else(|| "The model file is not there anymore.".to_owned())?;
    let mut file = std::fs::File::open(path).map_err(unreadable)?;
    let mut hasher = Sha256::new();
    let mut block = vec![0_u8; 4 * 1024 * 1024];
    loop {
        let read = file.read(&mut block).map_err(unreadable)?;
        if read == 0 {
            break;
        }
        hasher.update(&block[..read]);
        done.fetch_add(read as u64, Ordering::Relaxed);
    }
    if length_and_time(path) != Some(before) {
        return Err("The model file changed while it was read.".into());
    }
    let artifact_sha256 = hex::encode(hasher.finalize());
    let safetensors = path.extension().is_some_and(|extension| extension.eq_ignore_ascii_case("safetensors"));
    let content_sha256 = if safetensors { bundle_digest(path, &artifact_sha256)? } else { artifact_sha256.clone() };
    Ok(SavedModel {
        path: path.to_string_lossy().into_owned(),
        binding: binding.to_owned(),
        artifact_sha256,
        content_sha256,
        bytes: before.0,
        modified_ms: before.1,
        chat_format: (binding == "llama_cpp").then(|| {
            chat_template::describe(gguf_chat_template(path).ok().flatten().as_deref()).to_owned()
        }),
    })
}

#[cfg(feature = "candle-runtime-engine")]
fn bundle_digest(path: &Path, weights_sha256: &str) -> Result<String, String> {
    super::candle::adapter::describe_candle_safetensors(path, weights_sha256)
        .map(|(_, digest)| digest)
        .map_err(|error| error.to_string())
}

#[cfg(not(feature = "candle-runtime-engine"))]
fn bundle_digest(_: &Path, _: &str) -> Result<String, String> {
    Err("This build of Handshake has no Candle engine.".into())
}

/// The profile of a model of the list with an engine (`candle`, `llama_cpp` or `genie_x`). `stored` are the profiles
/// of the registry, without the deleted ones; `taken` says whether an id was ever used. The first call for a model
/// reads all of it in the background; ask again until the answer is not [`Preparation::Working`].
pub fn prepare(
    catalog: &ModelCatalog,
    model: &str,
    engine: &str,
    stored: &[EngineProfileSnapshotV1],
    taken: impl Fn(&str) -> bool,
) -> Preparation {
    let failed = |reason: &str| Preparation::Failed { reason: reason.to_owned() };
    if let Some(name) = model.strip_prefix(GENIE_X_PREFIX) {
        return match catalog.list().into_iter()
            .find(|entry| entry.runtime_binding == "genie_x" && entry.display_name == name)
        {
            Some(entry) if engine == "genie_x" => genie_x_profile(&entry, stored, taken),
            Some(_) => failed("This model belongs to the GenieX configuration."),
            None => failed("GenieX has no such model."),
        };
    }
    let binding: &'static str = match engine {
        "candle" => "candle",
        "llama_cpp" => "llama_cpp",
        _ => return failed("GenieX opens only the models of its own configuration."),
    };
    let Some(folder) = read_state().folder else {
        return failed("Choose a model folder first.");
    };
    if Path::new(model).components().any(|part| !matches!(part, Component::Normal(_) | Component::CurDir)) {
        return failed("The model is not in the chosen folder.");
    }
    let file = match walk(Path::new(&folder)) {
        Ok(found) => found.into_iter().find(|file| file.name == model),
        Err(_) => None,
    };
    let Some(file) = file else {
        return failed("The model is not in the chosen folder anymore.");
    };
    let verdict = judge(&file);
    if let Some(reason) = if binding == "candle" { verdict.candle } else { verdict.llama_cpp } {
        return Preparation::Failed { reason };
    }

    let known = read_state().models.into_iter()
        .find(|saved| saved.binding == binding && Path::new(&saved.path) == file.path && unchanged(saved));
    let saved = match known {
        Some(saved) => saved,
        None => {
            let key = (file.path.clone(), binding);
            let mut jobs = jobs();
            match jobs.get(&key).cloned() {
                Some(job) => match job.outcome.get() {
                    None => return working(&job),
                    Some(outcome) => {
                        jobs.remove(&key);
                        match outcome {
                            Ok(saved) => {
                                if let Err(error) = remember(saved) {
                                    return Preparation::Failed { reason: error };
                                }
                                saved.clone()
                            }
                            Err(reason) => return failed(reason),
                        }
                    }
                },
                None => {
                    let job = Arc::new(Job { done: AtomicU64::new(0), total: file.bytes, outcome: OnceLock::new() });
                    jobs.insert(key, job.clone());
                    let (path, reading) = (file.path.clone(), job.clone());
                    std::thread::spawn(move || {
                        // A read that panics still ends the job, or the page would stay busy for good.
                        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            digest_files(&path, binding, &reading.done)
                        }));
                        let _ = reading.outcome.set(outcome.unwrap_or_else(|_| {
                            Err("Reading the model failed unexpectedly. Save it again to retry.".to_owned())
                        }));
                    });
                    return working(&job);
                }
            }
        }
    };

    let entry = register(catalog, &saved);
    let read = match catalog.built_in_model(&entry) {
        Some(Ok(read)) => read,
        _ => return failed("The model files could not be read."),
    };
    if let Some(snapshot) = same_as(stored, read.engine, &read.content_sha256) {
        return Preparation::Ready { snapshot, already_saved: true };
    }
    let mut profile = standard_profile(&entry, &read, taken);
    let engine_name = if read.engine == Engine::BuiltInCandle { "Candle" } else { "llama.cpp" };
    profile.preset.name = format!("{} ({engine_name})", entry.display_name);
    ready(profile)
}

fn working(job: &Job) -> Preparation {
    Preparation::Working { done_bytes: job.done.load(Ordering::Relaxed), total_bytes: job.total }
}

fn remember(model: &SavedModel) -> Result<(), String> {
    let _writer = state_lock();
    let mut saved = read_state();
    saved.models.retain(|known| (known.path != model.path || known.binding != model.binding)
        && Path::new(&known.path).is_file());
    saved.models.push(model.clone());
    write_state(&saved).map_err(|error| format!("The model could not be stored: {error}"))
}

fn same_as(stored: &[EngineProfileSnapshotV1], engine: Engine, content_sha256: &str) -> Option<EngineProfileSnapshotV1> {
    stored.iter().find(|snapshot| snapshot.profile.engine == engine
        && snapshot.profile.model.content_sha256 == content_sha256).cloned()
}

fn ready(profile: EngineProfile) -> Preparation {
    match EngineProfileSnapshotV1::new(profile) {
        Ok(snapshot) => Preparation::Ready { snapshot, already_saved: false },
        Err(error) => Preparation::Failed { reason: format!("No profile can be made of this model: {error}") },
    }
}

/// A GenieX model that is a GGUF file runs with its llama.cpp on the CPU. Its id is the one of the configuration.
fn genie_x_profile(
    entry: &ModelCatalogEntry,
    stored: &[EngineProfileSnapshotV1],
    taken: impl Fn(&str) -> bool,
) -> Preparation {
    if let Some(snapshot) = same_as(stored, Engine::GenieXLlamaCpp, &entry.artifact_sha256) {
        return Preparation::Ready { snapshot, already_saved: true };
    }
    let Some(context) = gguf_head(Path::new(&entry.artifact_path)).ok().and_then(|head| head.context_length) else {
        return Preparation::Failed { reason: "A QAIRT model: make its profile under Advanced.".into() };
    };
    let mut id = format!("{}-geniex", entry.display_name);
    let mut number = 2_u32;
    while taken(&id) {
        id = format!("{}-geniex-{number}", entry.display_name);
        number += 1;
    }
    let context_limit = context.min(8_192);
    ready(EngineProfile {
        id,
        revision: 1,
        model: Model {
            id: entry.display_name.clone(),
            format: ModelFormat::GgufQ4_0,
            content_sha256: entry.artifact_sha256.clone(),
            compiled_context: None,
        },
        engine: Engine::GenieXLlamaCpp,
        preset: Preset {
            name: format!("{} (GenieX)", entry.display_name),
            context_limit,
            max_tokens: (context_limit / 2).min(4_096),
            sampling: Sampling::LlamaCpp { temperature: 0.7, top_k: 40, top_p: 0.95, min_p: 0.05 },
        },
        device: Device::Cpu,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mt196_only_the_apps_own_left_model_copies_are_removed() {
        let folder = tempfile::tempdir().expect("stage folder");
        let [left, shared, other] = ["handshake-llama-gguf-left", "handshake-llama-gguf-shared", "other"]
            .map(|name| folder.path().join(name));
        for copy in [&left, &shared, &other] {
            std::fs::create_dir(copy).expect("copy folder");
            std::fs::write(copy.join("model.gguf"), b"copy").expect("copy");
        }
        std::fs::write(shared.join("notes.txt"), b"not the app's").expect("another file");

        remove_left_copies(folder.path());

        assert!(!left.exists(), "a left copy goes with its folder");
        assert!(shared.join("notes.txt").is_file(), "another file and its folder stay");
        assert!(other.join("model.gguf").is_file(), "a folder of another name is not looked into");
    }
}
