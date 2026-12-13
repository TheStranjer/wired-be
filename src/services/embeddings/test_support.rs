//! Tiny random models, so tests never need real model files.

use std::{fs, path::Path};

use candle_core::{DType, Device};
use candle_nn::{VarBuilder, VarMap};
use candle_transformers::models::bert::{BertModel, Config};
use serde_json::json;

/// A word-level tokenizer that needs no regex.
const TOKENIZER_JSON: &str = r#"{"version":"1.0","truncation":null,"padding":null,"added_tokens":[],"normalizer":null,
"pre_tokenizer":{"type":"WhitespaceSplit"},"post_processor":null,"decoder":null,
"model":{"type":"WordLevel","vocab":{"[UNK]":0,"[PAD]":1,"passage:":2,"hello":3,"world":4,"cats":5,"dogs":6,"birds":7},"unk_token":"[UNK]"}}"#;

/// Writes a random tiny BERT text model into `dir`, reading at most 64 tokens.
pub(crate) fn write_tiny_text_model(dir: &Path) {
    write_tiny_text_model_with_positions(dir, 64);
}

/// Writes the tiny text model with room for `positions` tokens.
pub(crate) fn write_tiny_text_model_with_positions(dir: &Path, positions: usize) {
    let config = json!({
        "vocab_size": 8,
        "hidden_size": 8,
        "num_hidden_layers": 1,
        "num_attention_heads": 2,
        "intermediate_size": 16,
        "hidden_act": "gelu",
        "hidden_dropout_prob": 0.0,
        "max_position_embeddings": positions,
        "type_vocab_size": 2,
        "initializer_range": 0.02,
        "layer_norm_eps": 1e-12,
        "pad_token_id": 1,
        "position_embedding_type": "absolute",
        "use_cache": true,
        "classifier_dropout": null,
        "model_type": "bert",
    });
    fs::write(dir.join("config.json"), config.to_string()).expect("config");
    fs::write(dir.join("tokenizer.json"), TOKENIZER_JSON).expect("tokenizer");
    let parsed: Config = serde_json::from_value(config).expect("a BERT config");
    let varmap = VarMap::new();
    let vb = VarBuilder::from_varmap(&varmap, DType::F32, &Device::Cpu);
    let _model: BertModel = BertModel::load(vb, &parsed).expect("tiny model");
    varmap.save(dir.join("model.safetensors")).expect("save");
}
