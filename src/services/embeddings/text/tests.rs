//! The text encoder over a tiny random model.

use tempfile::TempDir;

use super::*;
use crate::services::embeddings::test_support::{
    write_tiny_text_model, write_tiny_text_model_with_positions,
};

/// How far apart two components may be and still count as equal.
const TOLERANCE: f32 = 1e-4;

/// A directory holding the tiny model.
fn model_dir() -> TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    write_tiny_text_model(dir.path());
    dir
}

/// The tiny model, loaded.
fn encoder() -> TextEncoder {
    TextEncoder::load(model_dir().path()).expect("the tiny model loads")
}

/// The vectors of `texts`, in order.
fn encode(encoder: &TextEncoder, texts: &[&str]) -> Vec<Vec<f32>> {
    let owned: Vec<String> = texts.iter().map(|&text| text.to_owned()).collect();
    encoder.encode(&owned).expect("the texts encode")
}

/// The vector of one text.
fn vector(encoder: &TextEncoder, text: &str) -> Vec<f32> {
    encode(encoder, &[text]).pop().expect("one vector")
}

/// Whether two vectors agree in every component.
fn close(left: &[f32], right: &[f32]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(a, b)| (a - b).abs() <= TOLERANCE)
}

/// What loading `dir` fails with.
fn load_error(dir: &TempDir) -> EmbedError {
    TextEncoder::load(dir.path()).expect_err("the directory must not load")
}

/// One text gives one vector of the hidden size and length one.
#[test]
fn a_text_becomes_one_unit_vector() {
    let vectors = encode(&encoder(), &["hello world"]);
    assert_eq!(vectors.len(), 1, "one vector");
    let only = vectors.first().expect("one vector");
    assert_eq!(only.len(), 8, "the hidden size");
    let norm = only.iter().map(|x| x * x).sum::<f32>().sqrt();
    assert!((norm - 1.0).abs() <= TOLERANCE, "norm {norm}");
}

/// The same text reads the same, in one batch or two.
#[test]
fn equal_texts_get_equal_vectors() {
    let encoder = encoder();
    let vectors = encode(&encoder, &["hello cats", "hello cats"]);
    let alone = vector(&encoder, "hello cats");
    assert_eq!(vectors.len(), 2, "one per text");
    for one in &vectors {
        assert!(close(one, &alone), "{one:?} vs {alone:?}");
    }
}

/// The padding a longer neighbor forces is masked out.
#[test]
fn padding_does_not_change_a_vector() {
    let encoder = encoder();
    let alone = vector(&encoder, "hello");
    let batch = encode(&encoder, &["hello", "hello world cats dogs birds"]);
    let padded = batch.first().expect("two vectors");
    assert!(close(&alone, padded), "{alone:?} vs {padded:?}");
}

/// Other words give another vector, in the order asked for.
#[test]
fn different_texts_get_different_vectors() {
    let encoder = encoder();
    let batch = encode(&encoder, &["cats", "dogs"]);
    let [cats, dogs] = batch.as_slice() else {
        panic!("two vectors, got {}", batch.len());
    };
    assert!(!close(cats, dogs), "{cats:?} vs {dogs:?}");
    assert!(close(cats, &vector(&encoder, "cats")), "order kept");
}

/// An empty batch never reaches the model.
#[test]
fn no_texts_no_vectors() {
    assert!(
        encode(&encoder(), &[]).is_empty(),
        "nothing in, nothing out"
    );
}

/// Only the first tokens of a long text are read, the prefix among them.
#[test]
fn a_long_text_is_cut_off() {
    let dir = tempfile::tempdir().expect("tempdir");
    write_tiny_text_model_with_positions(dir.path(), MAX_TOKENS);
    let encoder = TextEncoder::load(dir.path()).expect("the tiny model loads");
    let kept = "hello ".repeat(MAX_TOKENS - 1);
    let longer = format!("{kept}cats dogs birds");
    assert!(
        close(&vector(&encoder, &kept), &vector(&encoder, &longer)),
        "what is past the limit changes nothing"
    );
}

/// A directory that is not there fails on its first file.
#[test]
fn a_missing_directory_is_an_io_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let err = TextEncoder::load(&dir.path().join("absent")).expect_err("no directory");
    assert!(matches!(err, EmbedError::Io(_)), "{err:?}");
}

/// A configuration lacking the model's sizes is refused.
#[test]
fn a_broken_config_is_a_config_error() {
    let dir = model_dir();
    fs::write(dir.path().join("config.json"), "{}").expect("write");
    let err = load_error(&dir);
    assert!(matches!(err, EmbedError::Config(_)), "{err:?}");
}

/// A tokenizer file that is missing or not a tokenizer is refused.
#[test]
fn a_bad_tokenizer_is_a_tokenizer_error() {
    let dir = model_dir();
    fs::write(dir.path().join("tokenizer.json"), "{}").expect("write");
    let broken = load_error(&dir);
    assert!(matches!(broken, EmbedError::Tokenizer(_)), "{broken:?}");
    fs::remove_file(dir.path().join("tokenizer.json")).expect("remove");
    let missing = load_error(&dir);
    assert!(matches!(missing, EmbedError::Tokenizer(_)), "{missing:?}");
}

/// Weights have to be there and have to be safetensors.
#[test]
fn bad_weights_are_refused() {
    let dir = model_dir();
    fs::write(dir.path().join("model.safetensors"), "not weights").expect("write");
    let broken = load_error(&dir);
    assert!(matches!(broken, EmbedError::Model(_)), "{broken:?}");
    fs::remove_file(dir.path().join("model.safetensors")).expect("remove");
    let missing = load_error(&dir);
    assert!(matches!(missing, EmbedError::Io(_)), "{missing:?}");
}

/// A word the tokenizer has no id for, not even the unknown one, fails.
#[test]
fn an_unencodable_text_is_a_tokenizer_error() {
    let dir = model_dir();
    let path = dir.path().join("tokenizer.json");
    let tokenizer = fs::read_to_string(&path)
        .expect("read")
        .replace(r#""unk_token":"[UNK]""#, r#""unk_token":"[ABSENT]""#);
    fs::write(&path, tokenizer).expect("write");
    let err = TextEncoder::load(dir.path())
        .and_then(|encoder| encoder.encode(&["zebras".to_owned()]))
        .expect_err("no id for the word");
    assert!(matches!(err, EmbedError::Tokenizer(_)), "{err:?}");
}

/// The debug form names the device and leaves the weights out.
#[test]
fn debug_output_leaves_the_model_out() {
    let debug = format!("{:?}", encoder());
    assert!(debug.starts_with("TextEncoder"), "{debug}");
    assert!(debug.contains("Cpu"), "{debug}");
}
