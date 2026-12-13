//! Runs the `SigLIP` vision tower over images.

use std::{
    fmt::{self, Display},
    fs,
    path::Path,
};

use candle_core::{DType, Device, Module as _, Tensor};
use candle_nn::VarBuilder;
use candle_transformers::models::siglip::{Config, VisionConfig, VisionModel};
use image::imageops::FilterType;

use super::{error::EmbedError, norm::unit_rows};

#[cfg(test)]
mod tests;

/// The only file the image model needs; its architecture is the candle `SigLIP` base preset.
pub const IMAGE_FILES: [&str; 1] = ["model.safetensors"];

/// One answer per image, in order: its vector, or `None` when it does not decode.
pub type ImageVectors = Vec<Option<Vec<f32>>>;

/// A loaded `SigLIP` vision tower.
///
/// Loading and encoding are CPU-heavy: callers run them inside
/// `tokio::task::spawn_blocking`.
pub struct ImageEncoder {
    /// The vision model with its pooling head.
    model: VisionModel,
    /// The side length images are scaled to.
    side: u32,
    /// Where tensors live: always the CPU.
    device: Device,
}

impl fmt::Debug for ImageEncoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImageEncoder")
            .field("side", &self.side)
            .field("device", &self.device)
            .finish_non_exhaustive()
    }
}

impl ImageEncoder {
    /// Loads the `SigLIP` base patch16 224 vision tower from `dir`.
    ///
    /// # Errors
    ///
    /// [`EmbedError`] when the weights are missing or invalid.
    pub fn load(dir: &Path) -> Result<Self, EmbedError> {
        Self::load_with(dir, &Config::base_patch16_224().vision_config)
    }

    /// Loads a vision tower of the given shape from `dir` (tests use a tiny one).
    ///
    /// # Errors
    ///
    /// [`EmbedError`] when the weights are missing or do not fit `cfg`.
    pub fn load_with(dir: &Path, cfg: &VisionConfig) -> Result<Self, EmbedError> {
        let device = Device::Cpu;
        let side = u32::try_from(cfg.image_size).map_err(bad_size)?;
        let weights = fs::read(dir.join("model.safetensors"))?;
        let vb = VarBuilder::from_buffered_safetensors(weights, DType::F32, &device)?;
        let model = VisionModel::new(cfg, true, vb.pp("vision_model"))?;
        Ok(Self {
            model,
            side,
            device,
        })
    }

    /// One unit-length vector per image, in order; images that fail to decode get `None`.
    ///
    /// # Errors
    ///
    /// [`EmbedError`] when running the model fails.
    pub fn encode(&self, images: &[Vec<u8>]) -> Result<ImageVectors, EmbedError> {
        let mut decoded = Vec::with_capacity(images.len());
        let mut batch = Vec::with_capacity(images.len());
        for bytes in images {
            let tensor = pixels(bytes, self.side, &self.device)?;
            decoded.push(tensor.is_some());
            batch.extend(tensor);
        }
        let mut vectors = self.run(&batch)?.into_iter();
        Ok(decoded
            .into_iter()
            .map(|ok| ok.then(|| vectors.next()).flatten())
            .collect())
    }

    /// One unit-length vector per preprocessed image; an empty batch runs nothing.
    fn run(&self, batch: &[Tensor]) -> candle_core::Result<Vec<Vec<f32>>> {
        if batch.is_empty() {
            return Ok(Vec::new());
        }
        // A batch of one is still the permuted view, so it is laid out here.
        let stacked = Tensor::stack(batch, 0)?.contiguous()?;
        let pooled = self.model.forward(&stacked)?;
        unit_rows(&pooled)?.to_vec2::<f32>()
    }
}

/// An image as the model reads it, or `None` when the bytes do not decode.
///
/// The tensor is `(3, side, side)`, each channel scaled from `0..=255` to
/// `-1..=1`, which is `SigLIP`'s mean 0.5 and standard deviation 0.5.
fn pixels(bytes: &[u8], side: u32, device: &Device) -> Result<Option<Tensor>, EmbedError> {
    let decoded = match image::load_from_memory(bytes) {
        Ok(decoded) => decoded,
        Err(err) => {
            tracing::debug!(error = %err, "an image to embed does not decode");
            return Ok(None);
        }
    };
    let values: Vec<f32> = decoded
        .resize_exact(side, side, FilterType::CatmullRom)
        .to_rgb8()
        .into_raw()
        .into_iter()
        .map(|value| f32::from(value) / 127.5 - 1.0)
        .collect();
    let edge = usize::try_from(side).map_err(bad_size)?;
    let tensor = Tensor::from_vec(values, (edge, edge, 3), device)?.permute((2, 0, 1))?;
    Ok(Some(tensor))
}

/// The model error for an image size that does not fit its integer type.
fn bad_size<E: Display>(err: E) -> candle_core::Error {
    candle_core::Error::Msg(format!("the model's image size is out of range: {err}"))
}
