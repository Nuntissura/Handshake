//! A tiny model for the unit tests of this crate.

use std::collections::HashMap;

use candle_core::{DType, Device, Tensor};
use serde_json::json;

/// The smallest model the Candle runtime loads: one RWKV v7 block, all weights
/// constant. Returns the artifact path and its digest.
pub(crate) fn write_tiny_candle_model(directory: &std::path::Path) -> (String, String) {
    let mut tensors = HashMap::new();
    let mut put = |name: String, shape: &[usize], ones: bool| {
        let tensor = if ones {
            Tensor::ones(shape, DType::F32, &Device::Cpu)
        } else {
            Tensor::zeros(shape, DType::F32, &Device::Cpu)
        };
        tensors.insert(name, tensor.expect("tiny tensor"));
    };
    for name in ["emb.weight", "head.weight", "blocks.0.ffn.key.weight"] {
        put(name.to_owned(), &[8, 4], false);
    }
    put("blocks.0.ffn.value.weight".to_owned(), &[4, 8], false);
    for norm in [
        "blocks.0.ln0",
        "blocks.0.ln1",
        "blocks.0.ln2",
        "blocks.0.att.ln_x",
        "ln_out",
    ] {
        put(format!("{norm}.weight"), &[4], true);
        put(format!("{norm}.bias"), &[4], false);
    }
    for name in [
        "att.x_r", "att.x_w", "att.x_k", "att.x_v", "att.x_a", "att.x_g", "att.w0", "att.a0",
        "att.k_k", "att.k_a", "ffn.x_k",
    ] {
        put(format!("blocks.0.{name}"), &[1, 1, 4], false);
    }
    for name in ["w1", "a1", "v1", "g1"] {
        put(format!("blocks.0.att.{name}"), &[4, 2], false);
    }
    for name in ["w2", "a2", "v2", "g2"] {
        put(format!("blocks.0.att.{name}"), &[2, 4], false);
    }
    put("blocks.0.att.r_k".to_owned(), &[2, 2], false);
    for name in ["receptance", "key", "value", "output"] {
        put(format!("blocks.0.att.{name}.weight"), &[4, 4], false);
    }
    let artifact = directory.join("model.safetensors");
    candle_core::safetensors::save(&tensors, &artifact).expect("write tiny model");
    std::fs::write(
        directory.join("config.json"),
        json!({
            "architectures": ["RWKV7ForCausalLM"],
            "eos_token_id": 7,
            "head_dim": 2,
            "hidden_size": 4,
            "intermediate_size": 8,
            "model_type": "rwkv7",
            "num_hidden_layers": 1,
            "vocab_size": 8,
        })
        .to_string(),
    )
    .expect("write tiny model configuration");
    let sha256 = super::adapter::sha256_file(&artifact)
        .expect("digest of the tiny model");
    (artifact.to_string_lossy().into_owned(), sha256)
}
