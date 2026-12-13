//! Names a model by its files.

use std::{fs, path::Path};

use sha2::{Digest as _, Sha256};

use super::error::EmbedError;

/// How many bytes of the digest make a fingerprint.
const FINGERPRINT_BYTES: usize = 8;

/// A short identity of the model files in `dir`, so vectors from different models are never compared.
///
/// Hashes the bytes of the small files and only the length of `.safetensors`
/// files. The answer is 16 lowercase hex characters.
///
/// # Errors
///
/// [`EmbedError::Io`] when a file cannot be read.
pub fn fingerprint(dir: &Path, files: &[&str]) -> Result<String, EmbedError> {
    let mut hasher = Sha256::new();
    for name in files {
        hasher.update(name.as_bytes());
        let path = dir.join(name);
        let weights = Path::new(name)
            .extension()
            .is_some_and(|extension| extension == "safetensors");
        if weights {
            hasher.update(fs::metadata(path)?.len().to_le_bytes());
        } else {
            hasher.update(fs::read(path)?);
        }
    }
    let mut word: u64 = 0;
    for byte in hasher.finalize().iter().copied().take(FINGERPRINT_BYTES) {
        word = (word << 8) | u64::from(byte);
    }
    Ok(format!("{word:016x}"))
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    /// The files each test fingerprints.
    const FILES: [&str; 2] = ["config.json", "model.safetensors"];

    /// A directory holding [`FILES`].
    fn model_dir() -> TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        write(&dir, "config.json", "{}");
        write(&dir, "model.safetensors", "weights");
        dir
    }

    /// Writes `contents` as `name` in `dir`.
    fn write(dir: &TempDir, name: &str, contents: &str) {
        fs::write(dir.path().join(name), contents).expect("write");
    }

    /// The fingerprint of [`FILES`] in `dir`.
    fn of(dir: &TempDir) -> String {
        fingerprint(dir.path(), &FILES).expect("readable files")
    }

    /// The same files give the same 16 hex characters, wherever they are.
    #[test]
    fn the_same_files_give_the_same_fingerprint() {
        let dir = model_dir();
        let first = of(&dir);
        assert_eq!(first, of(&dir), "stable");
        assert_eq!(first, of(&model_dir()), "independent of the directory");
        assert_eq!(first.len(), 16, "eight bytes");
        assert!(
            first
                .chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)),
            "{first}"
        );
    }

    /// A small file is hashed by its bytes.
    #[test]
    fn a_changed_config_changes_the_fingerprint() {
        let dir = model_dir();
        let before = of(&dir);
        write(&dir, "config.json", "[]");
        assert_ne!(before, of(&dir), "same length, other bytes");
    }

    /// A weights file is hashed by its length alone.
    #[test]
    fn only_the_length_of_the_weights_counts() {
        let dir = model_dir();
        let before = of(&dir);
        write(&dir, "model.safetensors", "WEIGHTS");
        assert_eq!(before, of(&dir), "same length");
        write(&dir, "model.safetensors", "more weights");
        assert_ne!(before, of(&dir), "another length");
    }

    /// Every listed file has to be there, weights included.
    #[test]
    fn a_missing_file_is_an_io_error() {
        for name in FILES {
            let dir = model_dir();
            fs::remove_file(dir.path().join(name)).expect("remove");
            let err = fingerprint(dir.path(), &FILES).expect_err("a missing file");
            assert!(matches!(err, EmbedError::Io(_)), "{name}: {err:?}");
        }
    }
}
