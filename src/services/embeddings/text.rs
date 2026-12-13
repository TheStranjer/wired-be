//! Runs a BERT-family sentence model over texts.

use std::{fmt, fs, path::Path};

use candle_core::{DType, Device, Tensor};
use candle_nn::VarBuilder;
use candle_transformers::models::bert::{BertModel, Config};
use tokenizers::{Encoding, PaddingParams, PaddingStrategy, Tokenizer, TruncationParams};

use super::error::EmbedError;

#[cfg(test)]
mod tests;

/// The files a text model directory holds.
pub const TEXT_FILES: [&str; 3] = ["config.json", "tokenizer.json", "model.safetensors"];

/// The prefix the e5 family expects in front of a passage.
const PASSAGE_PREFIX: &str = "passage: ";

/// The most tokens read from one text.
const MAX_TOKENS: usize = 256;

/// A loaded text model and its tokenizer.
///
/// Loading and encoding are CPU-heavy: callers run them inside
/// `tokio::task::spawn_blocking`.
pub struct TextEncoder {
    /// The sentence model.
    model: BertModel,
    /// The model's tokenizer, padding to the longest text of a batch.
    tokenizer: Tokenizer,
    /// Where tensors live: always the CPU.
    device: Device,
}

impl fmt::Debug for TextEncoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TextEncoder")
            .field("device", &self.device)
            .finish_non_exhaustive()
    }
}

impl TextEncoder {
    /// Loads `config.json`, `tokenizer.json` and `model.safetensors` from `dir`.
    ///
    /// # Errors
    ///
    /// [`EmbedError`] when a file is missing or invalid.
    pub fn load(dir: &Path) -> Result<Self, EmbedError> {
        let device = Device::Cpu;
        let config: Config = serde_json::from_slice(&fs::read(dir.join("config.json"))?)?;
        let mut tokenizer =
            Tokenizer::from_file(dir.join("tokenizer.json")).map_err(EmbedError::tokenizer)?;
        let pad_id = tokenizer
            .token_to_id("<pad>")
            .or_else(|| tokenizer.token_to_id("[PAD]"))
            .unwrap_or(0);
        let pad_token = tokenizer.id_to_token(pad_id).unwrap_or_default();
        let _padded: &mut _ = tokenizer.with_padding(Some(PaddingParams {
            strategy: PaddingStrategy::BatchLongest,
            pad_id,
            pad_token,
            ..PaddingParams::default()
        }));
        let _truncated: &mut _ = tokenizer
            .with_truncation(Some(TruncationParams {
                max_length: MAX_TOKENS,
                ..TruncationParams::default()
            }))
            .map_err(EmbedError::tokenizer)?;
        let weights = fs::read(dir.join("model.safetensors"))?;
        let vb = VarBuilder::from_buffered_safetensors(weights, DType::F32, &device)?;
        let model = BertModel::load(vb, &config)?;
        Ok(Self {
            model,
            tokenizer,
            device,
        })
    }

    /// One unit-length vector per text, in order.
    ///
    /// # Errors
    ///
    /// [`EmbedError`] when tokenizing or running the model fails.
    pub fn encode(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, EmbedError> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let inputs: Vec<String> = texts
            .iter()
            .map(|text| format!("{PASSAGE_PREFIX}{text}"))
            .collect();
        let encodings = self
            .tokenizer
            .encode_batch(inputs, true)
            .map_err(EmbedError::tokenizer)?;
        let ids = stacked(&encodings, Encoding::get_ids, &self.device)?;
        let mask = stacked(&encodings, Encoding::get_attention_mask, &self.device)?;
        let hidden = self.model.forward(&ids, &ids.zeros_like()?, Some(&mask))?;
        Ok(mean_pooled(&hidden, &mask)?.to_vec2::<f32>()?)
    }
}

/// One row per encoding of what `part` picks, stacked into a `(batch, seq)` tensor.
fn stacked(
    encodings: &[Encoding],
    part: fn(&Encoding) -> &[u32],
    device: &Device,
) -> candle_core::Result<Tensor> {
    let rows = encodings
        .iter()
        .map(|encoding| Tensor::new(part(encoding), device))
        .collect::<candle_core::Result<Vec<_>>>()?;
    Tensor::stack(&rows, 0)
}

/// The mean of the unmasked token vectors of each row, scaled to unit length.
fn mean_pooled(hidden: &Tensor, mask: &Tensor) -> candle_core::Result<Tensor> {
    let weights = mask.to_dtype(DType::F32)?.unsqueeze(2)?;
    let summed = hidden.broadcast_mul(&weights)?.sum(1)?;
    let mean = summed.broadcast_div(&weights.sum(1)?)?;
    let norms = mean.sqr()?.sum_keepdim(1)?.sqrt()?;
    mean.broadcast_div(&norms)
}
