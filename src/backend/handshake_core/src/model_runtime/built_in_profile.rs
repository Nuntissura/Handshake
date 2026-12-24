//! Engine Profiles for the engines inside the backend: what the files of a loaded model say about it, and the
//! standard profile that a person can make with one click.

use std::path::Path;

use handshake_dexterity::{Device, Engine, EngineProfile, Model, ModelFormat, Preset, Sampling};

use super::ModelCatalogEntry;

const STANDARD_CONTEXT_LIMIT: u32 = 8_192;
const STANDARD_MAX_TOKENS: u32 = 4_096;
/// Candle's quantized Llama holds this many positions, however long the context of the file is.
pub(crate) const CANDLE_LLAMA_GGUF_CONTEXT: u32 = 4_096;

/// Why a loaded model can have no profile. The app has a sentence for each code.
pub const CONTEXT_LENGTH_UNKNOWN: &str = "context_length_unknown";
pub const MODEL_FILES_UNREADABLE: &str = "model_files_unreadable";
/// The model has a profile already, and a row of its own with it.
pub const HAS_ENGINE_PROFILE: &str = "has_engine_profile";

/// What a profile must say about a model of a built-in engine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuiltInModel {
    pub engine: Engine,
    pub format: ModelFormat,
    /// The context length that the model itself allows.
    pub context_length: u32,
    /// The digest of the GGUF file, or for safetensors that of the weights, configuration and tokenizer together.
    /// The catalog holds only the digest of the weights.
    pub content_sha256: String,
}

/// The runtime binding under which the catalog lists the models of an engine.
pub fn catalog_binding(engine: Engine) -> &'static str {
    match engine {
        Engine::GenieXQairt | Engine::GenieXLlamaCpp => "genie_x",
        Engine::BuiltInCandle => "candle",
        Engine::BuiltInLlamaCpp => "llama_cpp",
    }
}

/// Reads the model files, but never the weights. `None` for a model of another engine.
pub(super) fn describe(entry: &ModelCatalogEntry) -> Option<Result<BuiltInModel, &'static str>> {
    let engine = match entry.runtime_binding.as_str() {
        "candle" => Engine::BuiltInCandle,
        "llama_cpp" => Engine::BuiltInLlamaCpp,
        _ => return None,
    };
    let path = Path::new(&entry.artifact_path);
    let read = if engine == Engine::BuiltInLlamaCpp || starts_with_gguf(path) {
        super::llama_cpp::gguf_loader::gguf_head(path).map(|head| {
            let context = match head.architecture.as_deref() {
                Some("llama") if engine == Engine::BuiltInCandle => {
                    head.context_length.map(|length| length.min(CANDLE_LLAMA_GGUF_CONTEXT))
                }
                _ => head.context_length,
            };
            (ModelFormat::Gguf, context, entry.artifact_sha256.clone())
        })
    } else {
        describe_safetensors(path, &entry.artifact_sha256)
            .map(|(context, digest)| (ModelFormat::Safetensors, context, digest))
    };
    Some(match read {
        Ok((format, Some(context_length), content_sha256)) => {
            Ok(BuiltInModel { engine, format, context_length, content_sha256 })
        }
        Ok((_, None, _)) => Err(CONTEXT_LENGTH_UNKNOWN),
        Err(error) => {
            tracing::warn!(target: "handshake_core", %error, "the files of a loaded model could not be read");
            Err(MODEL_FILES_UNREADABLE)
        }
    })
}

fn starts_with_gguf(path: &Path) -> bool {
    use std::io::Read as _;
    let mut magic = [0_u8; 4];
    std::fs::File::open(path).and_then(|mut file| file.read_exact(&mut magic)).is_ok() && &magic == b"GGUF"
}

#[cfg(feature = "candle-runtime-engine")]
fn describe_safetensors(path: &Path, weights_sha256: &str) -> Result<(Option<u32>, String), super::ModelRuntimeError> {
    super::candle::adapter::describe_candle_safetensors(path, weights_sha256)
}

#[cfg(not(feature = "candle-runtime-engine"))]
fn describe_safetensors(_: &Path, _: &str) -> Result<(Option<u32>, String), super::ModelRuntimeError> {
    Err(super::ModelRuntimeError::LoadError(super::candle::CANDLE_NATIVE_FEATURE_DISABLED.into()))
}

/// A profile with ordinary settings under an id that `taken` does not hold.
pub fn standard_profile(entry: &ModelCatalogEntry, model: &BuiltInModel, taken: impl Fn(&str) -> bool) -> EngineProfile {
    let mut slug = String::new();
    for character in entry.display_name.chars().take(80) {
        if character.is_ascii_alphanumeric() || matches!(character, '.' | '_') {
            slug.push(character.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = match slug.trim_end_matches('-') { "" => "model", slug => slug };
    let mut id = format!("{slug}-standard");
    let mut number = 2_u32;
    while taken(&id) {
        id = format!("{slug}-standard-{number}");
        number += 1;
    }
    let context_limit = model.context_length.min(STANDARD_CONTEXT_LIMIT);
    let sampling = match model.engine {
        Engine::BuiltInCandle => Sampling::BuiltInCandle { temperature: 0.7, top_k: 40, top_p: 0.95, seed: 0 },
        _ => Sampling::BuiltInLlamaCpp { temperature: 0.7, top_k: 40, top_p: 0.95, min_p: 0.05, seed: 0 },
    };
    EngineProfile {
        id,
        revision: 1,
        model: Model {
            id: slug.to_owned(),
            format: model.format,
            content_sha256: model.content_sha256.clone(),
            compiled_context: Some(model.context_length),
        },
        engine: model.engine,
        preset: Preset {
            name: format!("{slug} (standard)"),
            context_limit,
            max_tokens: (context_limit / 2).min(STANDARD_MAX_TOKENS),
            sampling,
        },
        device: Device::Cpu,
    }
}

/// The sampling of a profile for a built-in engine. `None` for another engine. 0 for `top_k` means "no limit";
/// candle would keep no token at all with it. The three penalties are not part of a profile and stay off.
pub fn sampling_params(sampling: &Sampling) -> Option<super::SamplingParams> {
    let (temperature, top_k, top_p, min_p, seed) = match sampling {
        Sampling::BuiltInCandle { temperature, top_k, top_p, seed } => (temperature, top_k, top_p, None, seed),
        Sampling::BuiltInLlamaCpp { temperature, top_k, top_p, min_p, seed } => {
            (temperature, top_k, top_p, Some(*min_p as f32), seed)
        }
        Sampling::Qairt { .. } | Sampling::LlamaCpp { .. } => return None,
    };
    Some(super::SamplingParams {
        temperature: Some(*temperature as f32),
        top_p: Some(*top_p as f32),
        top_k: Some(*top_k).filter(|limit| *limit > 0),
        min_p,
        seed: Some(*seed),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_standard_profile_is_valid_and_no_limit_stays_no_limit() {
        let entry = ModelCatalogEntry {
            model_id: "id".into(), display_name: "Tiny LLama/v0".into(), base_model_tag: "tag".into(),
            artifact_sha256: "11".repeat(32), artifact_path: "model".into(), runtime_binding: "candle".into(),
            runtime_role: super::super::ModelRuntimeRole::Completion, default_selectable: true,
            supports_embedding: false, embedding_dimension: None, ready: true,
        };
        for (engine, format) in [
            (Engine::BuiltInCandle, ModelFormat::Safetensors), (Engine::BuiltInLlamaCpp, ModelFormat::Gguf),
        ] {
            let model = BuiltInModel { engine, format, context_length: 2_048, content_sha256: "22".repeat(32) };
            let profile = standard_profile(&entry, &model, |id| id == "tiny-llama-v0-standard");
            profile.validate().expect("the standard profile is accepted");
            assert_eq!(profile.id, "tiny-llama-v0-standard-2");
            assert_eq!(profile.model.content_sha256, model.content_sha256);
            assert_eq!(sampling_params(&profile.preset.sampling).unwrap().top_k, Some(40));
        }
        let unlimited = Sampling::BuiltInCandle { temperature: 0.7, top_k: 0, top_p: 1.0, seed: 3 };
        let params = sampling_params(&unlimited).unwrap();
        assert_eq!((params.top_k, params.repetition_penalty, params.seed), (None, None, Some(3)));
    }
}
