use std::{collections::HashMap, path::Path, sync::Arc};

use crate::model_runtime::{ModelId, ModelRuntimeError};

pub const TOKENIZER_JSON_FILE: &str = "tokenizer.json";

#[cfg(any(feature = "tokenization", feature = "candle-runtime-engine"))]
pub type CandleTokenizerCache = HashMap<ModelId, Arc<tokenizers::Tokenizer>>;

#[cfg(not(any(feature = "tokenization", feature = "candle-runtime-engine")))]
pub type CandleTokenizerCache = HashMap<ModelId, Arc<CandleTokenizerPlaceholder>>;

#[cfg(not(any(feature = "tokenization", feature = "candle-runtime-engine")))]
#[derive(Debug)]
pub struct CandleTokenizerPlaceholder {
    pub path: std::path::PathBuf,
}

pub fn tokenizer_json_path_for_artifact(artifact_path: &Path) -> std::path::PathBuf {
    if artifact_path.is_dir() {
        return artifact_path.join(TOKENIZER_JSON_FILE);
    }

    artifact_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(TOKENIZER_JSON_FILE)
}

#[cfg(any(feature = "tokenization", feature = "candle-runtime-engine"))]
pub fn cache_tokenizer_if_present(
    cache: &mut CandleTokenizerCache,
    id: ModelId,
    artifact_path: &Path,
) -> Result<(), ModelRuntimeError> {
    let tokenizer_path = tokenizer_json_path_for_artifact(artifact_path);
    if !tokenizer_path.is_file() {
        return Ok(());
    }

    let tokenizer = tokenizers::Tokenizer::from_file(&tokenizer_path).map_err(|error| {
        ModelRuntimeError::LoadError(format!(
            "failed to load Candle tokenizer {}: {error}",
            tokenizer_path.display()
        ))
    })?;
    cache.insert(id, Arc::new(tokenizer));
    Ok(())
}

#[cfg(not(any(feature = "tokenization", feature = "candle-runtime-engine")))]
pub fn cache_tokenizer_if_present(
    cache: &mut CandleTokenizerCache,
    id: ModelId,
    artifact_path: &Path,
) -> Result<(), ModelRuntimeError> {
    let tokenizer_path = tokenizer_json_path_for_artifact(artifact_path);
    if tokenizer_path.is_file() {
        cache.insert(
            id,
            Arc::new(CandleTokenizerPlaceholder {
                path: tokenizer_path,
            }),
        );
    }
    Ok(())
}

/// The supported embedded tokenizer of a GGUF model: the byte-level BPE of Qwen3 or of Llama 3. The captured template
/// is provenance only: GenerateRequest remains plain/preformatted text and does not render it.
#[cfg(feature = "candle-runtime-engine")]
#[derive(Debug)]
pub struct Qwen3GgufTokenizer {
    pub tokenizer: Arc<tokenizers::Tokenizer>,
    pub eos_token_ids: Vec<u32>,
    pub chat_template: String,
    pub vocab_size: u32,
}

/// Whether Candle reads the tokenizer that a GGUF model of this architecture names.
pub(crate) fn supports_gguf_tokenizer(architecture: &str, model: &str, pre: &str) -> bool {
    model == "gpt2" && matches!((architecture, pre), ("qwen3", "qwen2") | ("llama", "llama-bpe"))
}

#[cfg(feature = "candle-runtime-engine")]
pub fn tokenizer_from_qwen3_gguf_metadata(
    metadata: &HashMap<String, candle_core::quantized::gguf_file::Value>,
) -> Result<Qwen3GgufTokenizer, ModelRuntimeError> {
    use candle_core::quantized::gguf_file::Value;
    use tokenizers::{AddedToken, Tokenizer, models::bpe::{BPE, Vocab},
        pre_tokenizers::{byte_level::ByteLevel, sequence::Sequence, split::{Split, SplitPattern}},
        SplitDelimiterBehavior};
    let invalid = |detail: &str| ModelRuntimeError::LoadError(format!("unsupported or malformed GGUF tokenizer: {detail}"));
    let string = |key: &str| -> Result<&str, ModelRuntimeError> {
        match metadata.get(key) { Some(Value::String(v)) => Ok(v), _ => Err(invalid(key)) }
    };
    let architecture = string("general.architecture")?;
    let llama = architecture == "llama";
    if !supports_gguf_tokenizer(architecture, string("tokenizer.ggml.model")?, string("tokenizer.ggml.pre")?) {
        return Err(invalid("architecture/model/pre"));
    }
    let add_bos = match metadata.get("tokenizer.ggml.add_bos_token") {
        None | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) if llama => true,
        _ => return Err(invalid("tokenizer.ggml.add_bos_token")),
    };
    match metadata.get("tokenizer.ggml.add_eos_token") {
        None | Some(Value::Bool(false)) => {}, _ => return Err(invalid("tokenizer.ggml.add_eos_token"))
    }
    let array = |key: &str| -> Result<&Vec<Value>, ModelRuntimeError> {
        match metadata.get(key) { Some(Value::Array(v)) if !v.is_empty() && v.len() <= 1_000_000 => Ok(v), _ => Err(invalid(key)) }
    };
    let tokens = array("tokenizer.ggml.tokens")?;
    let types = array("tokenizer.ggml.token_type")?;
    if tokens.len() != types.len() { return Err(invalid("token/type count differs")); }
    let mut vocab = Vocab::default();
    let mut added = Vec::new();
    for (index, (token, kind)) in tokens.iter().zip(types).enumerate() {
        let (Value::String(token), Value::I32(kind)) = (token, kind) else { return Err(invalid("token/type value")); };
        if token.is_empty() || token.len() > 65536 || !matches!(*kind, 1 | 3 | 4 | 5)
            || vocab.insert(token.clone(), index as u32).is_some() { return Err(invalid("empty/duplicate/unsupported token")); }
        if matches!(*kind, 3 | 4) { added.push(AddedToken::from(token.clone(), *kind == 3).normalized(false)); }
    }
    for symbol in ByteLevel::alphabet() {
        if !vocab.contains_key(&symbol.to_string()) { return Err(invalid("missing GPT2 byte alphabet token")); }
    }
    let mut merge_pairs = std::collections::HashSet::new();
    let mut merges = Vec::new();
    for value in array("tokenizer.ggml.merges")? {
        let Value::String(pair) = value else { return Err(invalid("merge value")); };
        let Some((left, right)) = pair.split_once(' ') else { return Err(invalid("merge pair")); };
        if left.is_empty() || right.is_empty() || right.contains(' ') { return Err(invalid("merge pair")); }
        if !merge_pairs.insert((left.to_owned(), right.to_owned())) { return Err(invalid("duplicate merge pair")); }
        merges.push((left.to_owned(), right.to_owned()));
    }
    let model = BPE::builder().vocab_and_merges(vocab, merges).byte_fallback(false).build()
        .map_err(|e| invalid(&format!("BPE: {e}")))?;
    let mut tokenizer = Tokenizer::new(model);
    // The two pretokenizers differ only in how many digits make one piece. Tokenization itself is HF tokenizers.
    let digits = if llama { r"\p{N}{1,3}" } else { r"\p{N}" };
    let pattern = [r"(?i:'s|'t|'re|'ve|'m|'ll|'d)|[^\r\n\p{L}\p{N}]?\p{L}+|", digits,
        r"| ?[^\s\p{L}\p{N}]+[\r\n]*|\s*[\r\n]+|\s+(?!\S)|\s+"].concat();
    let split = Split::new(SplitPattern::Regex(pattern), SplitDelimiterBehavior::Isolated, false)
        .map_err(|e| invalid(&format!("pretokenizer: {e}")))?;
    tokenizer.with_pre_tokenizer(Some(Sequence::new(vec![split.into(), ByteLevel::new(false, false, false).into()])));
    tokenizer.with_decoder(Some(ByteLevel::new(false, false, false)));
    tokenizer.add_tokens(added)
        .map_err(|e| invalid(&format!("added tokens: {e}")))?;
    for (index, token) in tokens.iter().enumerate() {
        let Value::String(token) = token else { unreachable!() };
        if tokenizer.token_to_id(token) != Some(index as u32) { return Err(invalid("token ID changed")); }
    }
    let eos = metadata.get("tokenizer.ggml.eos_token_id").ok_or_else(|| invalid("missing EOS"))?
        .to_u32().map_err(|_| invalid("EOS type"))?;
    if eos as usize >= tokens.len() || !matches!(types[eos as usize], Value::I32(3)) { return Err(invalid("EOS ID/type")); }
    for key in ["tokenizer.ggml.bos_token_id", "tokenizer.ggml.padding_token_id"] {
        if let Some(value) = metadata.get(key) {
            let id = value.to_u32().map_err(|_| invalid(key))?;
            if id as usize >= tokens.len() { return Err(invalid(key)); }
        }
    }
    let mut eos_token_ids = vec![eos];
    let chat_template = if llama {
        // Llama 3 chat models end a turn with `<|eot_id|>`, whatever the file names as its end token.
        eos_token_ids.extend(tokenizer.token_to_id("<|eot_id|>").filter(|end_of_turn| *end_of_turn != eos));
        // A base model has no template.
        string("tokenizer.chat_template").unwrap_or_default()
    } else {
        let template = string("tokenizer.chat_template")?;
        if template.is_empty() { return Err(invalid("chat template")); }
        template
    };
    if chat_template.len() > 1024 * 1024 { return Err(invalid("chat template")); }
    if add_bos {
        let bos = metadata.get("tokenizer.ggml.bos_token_id").ok_or_else(|| invalid("missing BOS"))?
            .to_u32().map_err(|_| invalid("BOS type"))?;
        let Some(Value::String(bos_token)) = tokens.get(bos as usize) else { return Err(invalid("BOS ID")); };
        let template = tokenizers::processors::template::TemplateProcessing::builder()
            .try_single(vec![bos_token.as_str(), "$A"])
            .map_err(|e| invalid(&format!("BOS template: {e}")))?
            .special_tokens(vec![(bos_token.as_str(), bos)])
            .build()
            .map_err(|e| invalid(&format!("BOS template: {e}")))?;
        tokenizer.with_post_processor(Some(template));
    }
    Ok(Qwen3GgufTokenizer { tokenizer: Arc::new(tokenizer), eos_token_ids,
        chat_template: chat_template.to_owned(), vocab_size: tokens.len() as u32 })
}
