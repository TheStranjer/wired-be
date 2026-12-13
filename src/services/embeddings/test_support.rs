//! Tiny random models, so tests never need real model files.

use std::{fs, io::Cursor, path::Path};

use candle_core::{DType, Device};
use candle_nn::{Init, VarBuilder, VarMap};
use candle_transformers::models::{
    bert::{BertModel, Config},
    siglip::{self, VisionConfig, VisionModel},
};
use image::{ImageBuffer, ImageFormat, Rgb};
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

/// The shape of the tiny vision tower: 32 pixel images, vectors of length 8.
pub(crate) fn tiny_vision_config() -> VisionConfig {
    VisionConfig {
        hidden_size: 8,
        intermediate_size: 16,
        num_hidden_layers: 1,
        num_attention_heads: 2,
        image_size: 32,
        patch_size: 16,
        ..siglip::Config::base_patch16_224().vision_config
    }
}

/// Writes a random tiny `SigLIP` vision tower into `dir`.
pub(crate) fn write_tiny_image_model(dir: &Path) {
    let varmap = VarMap::new();
    let vb = VarBuilder::from_varmap(&varmap, DType::F32, &Device::Cpu).pp("vision_model");
    let cfg = tiny_vision_config();
    // candle creates the pooling head's attention weights as zeros, which would
    // give every picture the same vector, so they are made random first.
    let _weight = vb
        .pp("head")
        .pp("attention")
        .get_with_hints(
            (3 * cfg.hidden_size, cfg.hidden_size),
            "in_proj_weight",
            Init::Randn {
                mean: 0.0,
                stdev: 1.0,
            },
        )
        .expect("head weights");
    let _model: VisionModel = VisionModel::new(&cfg, true, vb).expect("tiny model");
    varmap.save(dir.join("model.safetensors")).expect("save");
}

/// A `width` by `height` PNG whose pixel at `(x, y)` is `pixel(x, y)`.
pub(crate) fn png<F: Fn(u32, u32) -> [u8; 3]>(width: u32, height: u32, pixel: F) -> Vec<u8> {
    let picture = ImageBuffer::from_fn(width, height, |x, y| Rgb(pixel(x, y)));
    let mut bytes = Vec::new();
    picture
        .write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
        .expect("encode a PNG");
    bytes
}
