use std::{
    collections::HashSet,
    fs::File,
    io::{self, BufReader, Cursor, Read},
    path::Path,
};

use sha2::{Digest, Sha256};

use super::{super::*, context::LlamaCppContext, tokenizer_cache::LlamaTokenizer};

pub const NOT_GGUF_V2_V3_ARTIFACT: &str = "not a GGUF v2/v3 artifact";

const GGUF_MAGIC: &[u8; 4] = b"GGUF";
const GGUF_VERSION_2: u32 = 2;
const GGUF_VERSION_3: u32 = 3;
const GGUF_TYPE_UINT8: u32 = 0;
const GGUF_TYPE_INT8: u32 = 1;
const GGUF_TYPE_UINT16: u32 = 2;
const GGUF_TYPE_INT16: u32 = 3;
const GGUF_TYPE_UINT32: u32 = 4;
const GGUF_TYPE_INT32: u32 = 5;
const GGUF_TYPE_FLOAT32: u32 = 6;
const GGUF_TYPE_BOOL: u32 = 7;
const GGUF_TYPE_STRING: u32 = 8;
const GGUF_TYPE_ARRAY: u32 = 9;
const GGUF_TYPE_UINT64: u32 = 10;
const GGUF_TYPE_INT64: u32 = 11;
const GGUF_TYPE_FLOAT64: u32 = 12;
const MAX_GGUF_STRING_BYTES: u64 = 16 * 1024 * 1024;
const MAX_GGUF_ARRAY_VALUES: u64 = 10_000_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GpuLayerOffload {
    CpuOnly,
    LayerCount(u32),
    All,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlamaCppModelLoadConfig {
    pub gpu_layers: GpuLayerOffload,
    pub main_gpu: i32,
    pub vocab_only: bool,
    pub use_mmap: bool,
    pub use_mlock: bool,
}

impl Default for LlamaCppModelLoadConfig {
    fn default() -> Self {
        Self {
            gpu_layers: GpuLayerOffload::CpuOnly,
            main_gpu: 0,
            vocab_only: false,
            // Attested llama.cpp loads retain a private staged GGUF and disable
            // mmap so later source/stage path changes cannot become lazy reads.
            use_mmap: false,
            use_mlock: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LlamaCppEmbeddingPooling {
    Unspecified,
    None,
    Mean,
    Cls,
    Last,
    Rank,
}

impl Default for LlamaCppEmbeddingPooling {
    fn default() -> Self {
        Self::Unspecified
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlamaCppContextLoadConfig {
    pub n_ctx: u32,
    pub n_batch: u32,
    pub n_threads: u32,
    pub embeddings: bool,
    pub causal_attn: bool,
    pub n_seq_max: u32,
    pub embedding_pooling: LlamaCppEmbeddingPooling,
}

impl Default for LlamaCppContextLoadConfig {
    fn default() -> Self {
        Self {
            n_ctx: 8192,
            n_batch: 512,
            n_threads: default_n_threads(),
            embeddings: true,
            causal_attn: true,
            n_seq_max: 1,
            embedding_pooling: LlamaCppEmbeddingPooling::default(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LlamaCppLoadConfig {
    pub model: LlamaCppModelLoadConfig,
    pub context: LlamaCppContextLoadConfig,
}

pub(super) fn load_staged_gguf_context(
    staged_path: &Path,
    config: &LlamaCppLoadConfig,
) -> Result<LlamaCppContext, ModelRuntimeError> {
    LlamaCppContext::load_from_file(staged_path, config)
}

/// Validate only declarative fields. Artifact bytes are intentionally not read
/// here: the attested loader captures the configured source through one open,
/// then performs every byte/content check against its private staged copy.
pub fn validate_llama_cpp_load_spec_fields(spec: &LoadSpec) -> Result<(), ModelRuntimeError> {
    if spec.runtime_kind != RuntimeKind::LlamaCpp {
        return Err(ModelRuntimeError::LoadError(format!(
            "LlamaCppRuntime requires RuntimeKind::LlamaCpp, got {:?}",
            spec.runtime_kind
        )));
    }

    if spec.provider != ProviderKind::Local {
        return Err(ModelRuntimeError::LoadError(format!(
            "LlamaCppRuntime accepts only local provider specs, got {:?}",
            spec.provider
        )));
    }

    if spec.declared_capabilities.supports_activation_steering {
        return Err(ModelRuntimeError::LoadError(
            "LlamaCppRuntime cannot declare activation_steering support".to_string(),
        ));
    }

    Ok(())
}

/// Preserve the engine-disabled diagnostic contract without manufacturing an
/// integrity receipt or attempting native construction. This opens the source
/// once, validates the configured digest and GGUF header from the same stream,
/// then the caller returns the typed feature-disabled error.
pub(super) fn validate_disabled_backend_artifact(
    path: &Path,
    expected_sha256: [u8; 32],
) -> Result<(), ModelRuntimeError> {
    let mut file = File::open(path).map_err(|error| {
        ModelRuntimeError::LoadError(format!(
            "failed to open llama.cpp artifact {}: {error}",
            path.display()
        ))
    })?;
    if !file
        .metadata()
        .map_err(|error| {
            ModelRuntimeError::LoadError(format!(
                "failed to inspect llama.cpp artifact {}: {error}",
                path.display()
            ))
        })?
        .is_file()
    {
        return Err(ModelRuntimeError::LoadError(format!(
            "llama.cpp artifact must be a regular file: {}",
            path.display()
        )));
    }

    let mut hasher = Sha256::new();
    let mut header = Vec::with_capacity(8);
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|error| {
            ModelRuntimeError::LoadError(format!(
                "failed to read llama.cpp artifact {}: {error}",
                path.display()
            ))
        })?;
        if read == 0 {
            break;
        }
        if header.len() < 8 {
            let needed = 8 - header.len();
            header.extend_from_slice(&buffer[..read.min(needed)]);
        }
        hasher.update(&buffer[..read]);
    }
    read_magic_version(&mut Cursor::new(header), path)?;
    let actual: [u8; 32] = hasher.finalize().into();
    if actual != expected_sha256 {
        return Err(ModelRuntimeError::LoadError(format!(
            "llama.cpp artifact sha256 mismatch: expected {}, got {}",
            hex::encode(expected_sha256),
            hex::encode(actual)
        )));
    }
    Ok(())
}

pub fn validate_gguf_magic(path: &Path) -> Result<u32, ModelRuntimeError> {
    let mut reader = open_reader(path)?;
    read_magic_version(&mut reader, path)
}

pub(crate) fn parse_gguf_tokenizer_metadata(
    path: &Path,
) -> Result<LlamaTokenizer, ModelRuntimeError> {
    let mut reader = open_reader(path)?;
    read_magic_version(&mut reader, path)?;
    let _tensor_count = read_u64(&mut reader, path, "tensor_count")?;
    let metadata_count = read_u64(&mut reader, path, "metadata_kv_count")?;

    let mut tokens = None;
    let mut bos_id = None;
    let mut eos_id = None;
    let mut split_metadata_key = None;

    for _ in 0..metadata_count {
        let key = read_string(&mut reader, path, "metadata key")?;
        let value_type = read_u32(&mut reader, path, "metadata value type")?;

        match key.as_str() {
            "tokenizer.ggml.tokens" => {
                tokens = Some(read_string_array(&mut reader, value_type, path, &key)?);
            }
            "tokenizer.ggml.bos_token_id" => {
                bos_id = Some(read_token_id(&mut reader, value_type, path, &key)?);
            }
            "tokenizer.ggml.eos_token_id" => {
                eos_id = Some(read_token_id(&mut reader, value_type, path, &key)?);
            }
            // A split GGUF causes llama.cpp's path-based loader to derive and
            // open sibling shard paths. A one-file receipt cannot truthfully
            // attest those additional bytes, so the v1 loader rejects every
            // split marker before native construction.
            "split.no" | "split.count" | "split.tensors.count" => {
                skip_value(&mut reader, value_type, path, 0)?;
                split_metadata_key.get_or_insert_with(|| key.clone());
            }
            _ => skip_value(&mut reader, value_type, path, 0)?,
        }
    }

    if let Some(key) = split_metadata_key {
        return Err(ModelRuntimeError::LoadError(format!(
            "split GGUF artifacts are not supported by the single-file integrity schema ({key} present in {})",
            path.display()
        )));
    }

    let tokens = tokens.ok_or_else(|| {
        ModelRuntimeError::LoadError(format!(
            "GGUF tokenizer metadata missing tokenizer.ggml.tokens in {}",
            path.display()
        ))
    })?;

    let special_tokens = collect_special_tokens(&tokens, bos_id, eos_id);
    Ok(LlamaTokenizer {
        vocab_size: tokens.len(),
        bos_id,
        eos_id,
        special_tokens,
    })
}

/// What the head of a GGUF file says about its model.
#[derive(Debug, Default)]
pub(crate) struct GgufHead {
    pub(crate) architecture: Option<String>,
    pub(crate) tokenizer_model: Option<String>,
    pub(crate) tokenizer_pre: Option<String>,
    /// The one that the file declares for its own architecture.
    pub(crate) context_length: Option<u32>,
}

/// Reads the metadata up to the list of tokens, never the weights, so that a folder of large models lists quickly.
pub(crate) fn gguf_head(path: &Path) -> Result<GgufHead, ModelRuntimeError> {
    let mut reader = open_reader(path)?;
    read_magic_version(&mut reader, path)?;
    let _tensor_count = read_u64(&mut reader, path, "tensor_count")?;
    let metadata_count = read_u64(&mut reader, path, "metadata_kv_count")?;
    let mut head = GgufHead::default();
    let mut declared = Vec::new();
    for _ in 0..metadata_count {
        let key = read_string(&mut reader, path, "metadata key")?;
        // The list of tokens is large and comes late; stop before it when nothing is missing.
        let complete = head.tokenizer_model.as_deref()
            .is_some_and(|model| model != "gpt2" || head.tokenizer_pre.is_some())
            && declared.iter().any(|(owner, _)| Some(owner) == head.architecture.as_ref());
        if key == "tokenizer.ggml.tokens" && complete {
            break;
        }
        let value_type = read_u32(&mut reader, path, "metadata value type")?;
        let text = match key.as_str() {
            "general.architecture" => Some(&mut head.architecture),
            "tokenizer.ggml.model" => Some(&mut head.tokenizer_model),
            "tokenizer.ggml.pre" => Some(&mut head.tokenizer_pre),
            _ => None,
        };
        if let Some(text) = text.filter(|_| value_type == GGUF_TYPE_STRING) {
            *text = Some(read_string(&mut reader, path, &key)?);
        } else if let Some(owner) = key.strip_suffix(".context_length") {
            declared.push((owner.to_owned(), read_token_id(&mut reader, value_type, path, &key)?));
        } else {
            skip_value(&mut reader, value_type, path, 0)?;
        }
    }
    head.context_length = declared.into_iter()
        .find(|(owner, length)| Some(owner) == head.architecture.as_ref() && *length > 0)
        .map(|(_, length)| length);
    Ok(head)
}

/// The chat template that the file carries. It comes after the list of tokens, so this reads past that list.
pub(crate) fn gguf_chat_template(path: &Path) -> Result<Option<String>, ModelRuntimeError> {
    let mut reader = open_reader(path)?;
    read_magic_version(&mut reader, path)?;
    let _tensor_count = read_u64(&mut reader, path, "tensor_count")?;
    let metadata_count = read_u64(&mut reader, path, "metadata_kv_count")?;
    for _ in 0..metadata_count {
        let key = read_string(&mut reader, path, "metadata key")?;
        let value_type = read_u32(&mut reader, path, "metadata value type")?;
        if key == "tokenizer.chat_template" && value_type == GGUF_TYPE_STRING {
            return read_string(&mut reader, path, &key).map(Some);
        }
        skip_value(&mut reader, value_type, path, 0)?;
    }
    Ok(None)
}

fn default_n_threads() -> u32 {
    std::thread::available_parallelism()
        .map(|threads| threads.get().min(8) as u32)
        .unwrap_or(1)
        .max(1)
}

fn open_reader(path: &Path) -> Result<BufReader<File>, ModelRuntimeError> {
    File::open(path).map(BufReader::new).map_err(|error| {
        ModelRuntimeError::LoadError(format!(
            "failed to open llama.cpp artifact {}: {error}",
            path.display()
        ))
    })
}

fn read_magic_version<R: Read>(reader: &mut R, path: &Path) -> Result<u32, ModelRuntimeError> {
    let mut magic = [0_u8; 4];
    if let Err(error) = reader.read_exact(&mut magic) {
        return Err(invalid_gguf(path, Some(error)));
    }

    let version = read_u32(reader, path, "GGUF version").map_err(|error| match error {
        ModelRuntimeError::LoadError(_) => invalid_gguf(path, None),
        other => other,
    })?;

    if &magic != GGUF_MAGIC || !matches!(version, GGUF_VERSION_2 | GGUF_VERSION_3) {
        return Err(invalid_gguf(path, None));
    }

    Ok(version)
}

fn invalid_gguf(path: &Path, error: Option<io::Error>) -> ModelRuntimeError {
    let detail = error.map(|error| format!(": {error}")).unwrap_or_default();
    ModelRuntimeError::LoadError(format!(
        "{NOT_GGUF_V2_V3_ARTIFACT}: {}{detail}",
        path.display()
    ))
}

fn read_string_array<R: Read>(
    reader: &mut R,
    value_type: u32,
    path: &Path,
    key: &str,
) -> Result<Vec<String>, ModelRuntimeError> {
    if value_type != GGUF_TYPE_ARRAY {
        return Err(ModelRuntimeError::LoadError(format!(
            "{key} must be a GGUF array<string> in {}",
            path.display()
        )));
    }

    let element_type = read_u32(reader, path, "array element type")?;
    if element_type != GGUF_TYPE_STRING {
        return Err(ModelRuntimeError::LoadError(format!(
            "{key} must be a GGUF array<string> in {}",
            path.display()
        )));
    }

    let len = read_u64(reader, path, "array length")?;
    ensure_array_len(len, path)?;
    let mut values = Vec::with_capacity(usize::try_from(len).map_err(|_| {
        ModelRuntimeError::LoadError(format!("GGUF array too large in {}", path.display()))
    })?);
    for _ in 0..len {
        values.push(read_string(reader, path, key)?);
    }
    Ok(values)
}

fn read_token_id<R: Read>(
    reader: &mut R,
    value_type: u32,
    path: &Path,
    key: &str,
) -> Result<u32, ModelRuntimeError> {
    let value = match value_type {
        GGUF_TYPE_UINT32 => u64::from(read_u32(reader, path, key)?),
        GGUF_TYPE_UINT64 => read_u64(reader, path, key)?,
        GGUF_TYPE_INT32 => {
            let value = read_i32(reader, path, key)?;
            if value < 0 {
                return Err(invalid_token_id(path, key));
            }
            value as u64
        }
        GGUF_TYPE_INT64 => {
            let value = read_i64(reader, path, key)?;
            if value < 0 {
                return Err(invalid_token_id(path, key));
            }
            value as u64
        }
        _ => {
            return Err(ModelRuntimeError::LoadError(format!(
                "{key} must be a numeric GGUF token id in {}",
                path.display()
            )))
        }
    };

    u32::try_from(value).map_err(|_| invalid_token_id(path, key))
}

fn invalid_token_id(path: &Path, key: &str) -> ModelRuntimeError {
    ModelRuntimeError::LoadError(format!(
        "{key} has an invalid token id in {}",
        path.display()
    ))
}

fn collect_special_tokens(
    tokens: &[String],
    bos_id: Option<u32>,
    eos_id: Option<u32>,
) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut special_tokens = Vec::new();

    for token_id in [bos_id, eos_id].into_iter().flatten() {
        if let Some(token) = tokens.get(token_id as usize) {
            push_unique(token, &mut seen, &mut special_tokens);
        }
    }

    for token in tokens {
        if token.starts_with('<') && token.ends_with('>') {
            push_unique(token, &mut seen, &mut special_tokens);
        }
    }

    special_tokens
}

fn push_unique(token: &str, seen: &mut HashSet<String>, values: &mut Vec<String>) {
    if seen.insert(token.to_string()) {
        values.push(token.to_string());
    }
}

fn skip_value<R: Read>(
    reader: &mut R,
    value_type: u32,
    path: &Path,
    depth: u8,
) -> Result<(), ModelRuntimeError> {
    match value_type {
        GGUF_TYPE_UINT8 | GGUF_TYPE_INT8 | GGUF_TYPE_BOOL => read_exact_len(reader, path, 1),
        GGUF_TYPE_UINT16 | GGUF_TYPE_INT16 => read_exact_len(reader, path, 2),
        GGUF_TYPE_UINT32 | GGUF_TYPE_INT32 | GGUF_TYPE_FLOAT32 => read_exact_len(reader, path, 4),
        GGUF_TYPE_UINT64 | GGUF_TYPE_INT64 | GGUF_TYPE_FLOAT64 => read_exact_len(reader, path, 8),
        GGUF_TYPE_STRING => {
            let _ = read_string(reader, path, "metadata string")?;
            Ok(())
        }
        GGUF_TYPE_ARRAY => {
            if depth > 1 {
                return Err(ModelRuntimeError::LoadError(format!(
                    "unsupported nested GGUF metadata array in {}",
                    path.display()
                )));
            }
            let element_type = read_u32(reader, path, "array element type")?;
            let len = read_u64(reader, path, "array length")?;
            ensure_array_len(len, path)?;
            for _ in 0..len {
                skip_value(reader, element_type, path, depth + 1)?;
            }
            Ok(())
        }
        other => Err(ModelRuntimeError::LoadError(format!(
            "unsupported GGUF metadata type {other} in {}",
            path.display()
        ))),
    }
}

fn ensure_array_len(len: u64, path: &Path) -> Result<(), ModelRuntimeError> {
    if len > MAX_GGUF_ARRAY_VALUES {
        return Err(ModelRuntimeError::LoadError(format!(
            "GGUF metadata array length {len} exceeds cap {MAX_GGUF_ARRAY_VALUES} in {}",
            path.display()
        )));
    }
    Ok(())
}

fn read_exact_len<R: Read>(
    reader: &mut R,
    path: &Path,
    len: usize,
) -> Result<(), ModelRuntimeError> {
    let mut buffer = vec![0_u8; len];
    reader.read_exact(&mut buffer).map_err(|error| {
        ModelRuntimeError::LoadError(format!(
            "failed to read GGUF metadata in {}: {error}",
            path.display()
        ))
    })
}

fn read_string<R: Read>(
    reader: &mut R,
    path: &Path,
    label: &str,
) -> Result<String, ModelRuntimeError> {
    let len = read_u64(reader, path, label)?;
    if len > MAX_GGUF_STRING_BYTES {
        return Err(ModelRuntimeError::LoadError(format!(
            "GGUF {label} length {len} exceeds cap {MAX_GGUF_STRING_BYTES} in {}",
            path.display()
        )));
    }
    let len = usize::try_from(len).map_err(|_| {
        ModelRuntimeError::LoadError(format!("GGUF {label} is too large in {}", path.display()))
    })?;
    let mut bytes = vec![0_u8; len];
    reader.read_exact(&mut bytes).map_err(|error| {
        ModelRuntimeError::LoadError(format!(
            "failed to read GGUF {label} in {}: {error}",
            path.display()
        ))
    })?;
    String::from_utf8(bytes).map_err(|error| {
        ModelRuntimeError::LoadError(format!(
            "GGUF {label} is not UTF-8 in {}: {error}",
            path.display()
        ))
    })
}

fn read_u32<R: Read>(reader: &mut R, path: &Path, label: &str) -> Result<u32, ModelRuntimeError> {
    let mut bytes = [0_u8; 4];
    reader.read_exact(&mut bytes).map_err(|error| {
        ModelRuntimeError::LoadError(format!(
            "failed to read GGUF {label} in {}: {error}",
            path.display()
        ))
    })?;
    Ok(u32::from_le_bytes(bytes))
}

fn read_i32<R: Read>(reader: &mut R, path: &Path, label: &str) -> Result<i32, ModelRuntimeError> {
    let mut bytes = [0_u8; 4];
    reader.read_exact(&mut bytes).map_err(|error| {
        ModelRuntimeError::LoadError(format!(
            "failed to read GGUF {label} in {}: {error}",
            path.display()
        ))
    })?;
    Ok(i32::from_le_bytes(bytes))
}

fn read_u64<R: Read>(reader: &mut R, path: &Path, label: &str) -> Result<u64, ModelRuntimeError> {
    let mut bytes = [0_u8; 8];
    reader.read_exact(&mut bytes).map_err(|error| {
        ModelRuntimeError::LoadError(format!(
            "failed to read GGUF {label} in {}: {error}",
            path.display()
        ))
    })?;
    Ok(u64::from_le_bytes(bytes))
}

fn read_i64<R: Read>(reader: &mut R, path: &Path, label: &str) -> Result<i64, ModelRuntimeError> {
    let mut bytes = [0_u8; 8];
    reader.read_exact(&mut bytes).map_err(|error| {
        ModelRuntimeError::LoadError(format!(
            "failed to read GGUF {label} in {}: {error}",
            path.display()
        ))
    })?;
    Ok(i64::from_le_bytes(bytes))
}
