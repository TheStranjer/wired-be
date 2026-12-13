//! The image encoder over a tiny random model.

use tempfile::TempDir;

use super::*;
use crate::services::embeddings::{
    fingerprint::fingerprint,
    test_support::{png, tiny_vision_config, write_tiny_image_model},
};

/// How far apart two components may be and still count as equal.
const TOLERANCE: f32 = 1e-4;

/// A directory holding the tiny model.
fn model_dir() -> TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    write_tiny_image_model(dir.path());
    dir
}

/// The tiny model, loaded.
fn encoder() -> ImageEncoder {
    ImageEncoder::load_with(model_dir().path(), &tiny_vision_config())
        .expect("the tiny model loads")
}

/// A plain red picture.
fn red() -> Vec<u8> {
    png(40, 30, |_, _| [255, 0, 0])
}

/// A black and white checkered picture.
fn checkered() -> Vec<u8> {
    png(40, 30, |x, y| {
        // Eight pixel squares: the bit worth 8 flips from one to the next.
        if (x ^ y) & 8 == 0 {
            [255, 255, 255]
        } else {
            [0, 0, 0]
        }
    })
}

/// The vectors of `images`, in order.
fn encode(encoder: &ImageEncoder, images: &[Vec<u8>]) -> Vec<Option<Vec<f32>>> {
    encoder.encode(images).expect("the images encode")
}

/// The vector of one decodable image.
fn vector(encoder: &ImageEncoder, image: Vec<u8>) -> Vec<f32> {
    encode(encoder, &[image])
        .pop()
        .flatten()
        .expect("one vector")
}

/// Whether two vectors agree in every component.
fn close(left: &[f32], right: &[f32]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(a, b)| (a - b).abs() <= TOLERANCE)
}

/// Asserts that `values` has the hidden size and length one.
fn assert_unit(values: &[f32]) {
    assert_eq!(values.len(), 8, "the hidden size");
    let norm = values.iter().map(|x| x * x).sum::<f32>().sqrt();
    assert!((norm - 1.0).abs() <= TOLERANCE, "norm {norm}");
}

/// One picture gives one vector of the hidden size and length one.
#[test]
fn an_image_becomes_one_unit_vector() {
    let vectors = encode(&encoder(), &[red()]);
    assert_eq!(vectors.len(), 1, "one vector");
    let only = vectors.into_iter().flatten().next().expect("a vector");
    assert_unit(&only);
}

/// The same picture reads the same, in one batch or two.
#[test]
fn the_same_image_gets_the_same_vector() {
    let encoder = encoder();
    let alone = vector(&encoder, checkered());
    let batch = encode(&encoder, &[checkered(), checkered()]);
    assert_eq!(batch.len(), 2, "one per image");
    for one in batch.into_iter().map(|one| one.expect("a vector")) {
        assert!(close(&one, &alone), "{one:?} vs {alone:?}");
    }
}

/// Different pictures do not share a vector.
#[test]
fn different_images_get_different_vectors() {
    let encoder = encoder();
    let first = vector(&encoder, red());
    let second = vector(&encoder, checkered());
    assert!(!close(&first, &second), "{first:?} vs {second:?}");
}

/// Pictures wider or taller than the model's square are stretched to it.
#[test]
fn non_square_images_are_accepted() {
    let encoder = encoder();
    for (width, height) in [(40, 30), (7, 90)] {
        let picture = png(width, height, |_, _| [0, 128, 255]);
        assert_unit(&vector(&encoder, picture));
    }
}

/// A broken picture leaves its place empty and the others keep theirs.
#[test]
fn undecodable_bytes_get_none_and_the_rest_still_encode() {
    let encoder = encoder();
    let vectors = encode(&encoder, &[red(), b"not an image".to_vec(), checkered()]);
    let [Some(first), None, Some(third)] = vectors.as_slice() else {
        panic!("expected a vector, nothing, a vector: {vectors:?}");
    };
    assert!(close(first, &vector(&encoder, red())), "the first is red");
    assert!(
        close(third, &vector(&encoder, checkered())),
        "the third is checkered"
    );
}

/// With nothing to run, every answer is empty.
#[test]
fn only_undecodable_bytes_run_nothing() {
    let vectors = encode(&encoder(), &[b"not an image".to_vec()]);
    assert_eq!(vectors, [None], "no vector");
}

/// No pictures, no vectors.
#[test]
fn no_images_no_vectors() {
    assert!(
        encode(&encoder(), &[]).is_empty(),
        "nothing in, nothing out"
    );
}

/// A directory without weights does not load.
#[test]
fn a_missing_weights_file_is_an_io_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let err = ImageEncoder::load(dir.path()).expect_err("no weights");
    assert!(matches!(err, EmbedError::Io(_)), "{err}");
}

/// Weights of another shape than the preset are refused.
#[test]
fn weights_of_another_shape_are_a_model_error() {
    let err = ImageEncoder::load(model_dir().path()).expect_err("tiny weights");
    assert!(matches!(err, EmbedError::Model(_)), "{err}");
}

/// An image size beyond `u32` is refused before any file is read.
#[test]
fn an_oversized_image_size_is_a_model_error() {
    let cfg = VisionConfig {
        image_size: usize::MAX,
        ..tiny_vision_config()
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let err = ImageEncoder::load_with(dir.path(), &cfg).expect_err("too large");
    assert!(matches!(err, EmbedError::Model(_)), "{err}");
}

/// The debug form names the side and leaves the weights out.
#[test]
fn debug_shows_the_side() {
    let shown = format!("{:?}", encoder());
    assert!(shown.starts_with("ImageEncoder { side: 32"), "{shown}");
}

/// The model's files are enough to name it.
#[test]
fn the_tiny_model_has_a_fingerprint() {
    let dir = model_dir();
    let name = fingerprint(dir.path(), &IMAGE_FILES).expect("a fingerprint");
    assert_eq!(name.len(), 16, "{name}");
}
