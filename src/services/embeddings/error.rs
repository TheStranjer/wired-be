//! What can go wrong loading or running an embedding model.

use std::{
    error::Error,
    fmt::{self, Display},
    io,
};

/// Why a model could not be loaded or run.
#[derive(Debug)]
pub enum EmbedError {
    /// A model file could not be read.
    Io(io::Error),
    /// `config.json` is not a valid model configuration.
    Config(serde_json::Error),
    /// The model failed to load or to run.
    Model(candle_core::Error),
    /// The tokenizer failed to load or to encode.
    Tokenizer(String),
}

impl EmbedError {
    /// A tokenizer failure, kept as its message.
    #[must_use]
    pub fn tokenizer<E: Display>(err: E) -> Self {
        Self::Tokenizer(err.to_string())
    }
}

impl Display for EmbedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "a model file could not be read: {err}"),
            Self::Config(err) => write!(f, "config.json is not a valid model configuration: {err}"),
            Self::Model(err) => write!(f, "the model failed to load or run: {err}"),
            Self::Tokenizer(message) => write!(f, "the tokenizer failed: {message}"),
        }
    }
}

impl Error for EmbedError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Config(err) => Some(err),
            Self::Model(err) => Some(err),
            Self::Tokenizer(_) => None,
        }
    }
}

impl From<io::Error> for EmbedError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<serde_json::Error> for EmbedError {
    fn from(err: serde_json::Error) -> Self {
        Self::Config(err)
    }
}

impl From<candle_core::Error> for EmbedError {
    fn from(err: candle_core::Error) -> Self {
        Self::Model(err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each wrapped error is the source and shows in the message.
    #[test]
    fn wrapped_errors_are_sources() {
        let config = serde_json::from_str::<u8>("{").expect_err("broken json");
        let errors = [
            (EmbedError::from(io::Error::other("disk")), "a model file"),
            (EmbedError::from(config), "config.json"),
            (
                EmbedError::from(candle_core::Error::Msg("shape".to_owned())),
                "the model failed",
            ),
        ];
        for (err, start) in errors {
            let source = err.source().expect("a source").to_string();
            let message = err.to_string();
            assert!(message.starts_with(start), "{message}");
            assert!(message.ends_with(&source), "{message}");
        }
    }

    /// A tokenizer failure keeps only its message.
    #[test]
    fn a_tokenizer_error_keeps_the_message() {
        let err = EmbedError::tokenizer("no vocabulary");
        assert!(err.source().is_none(), "no source");
        assert_eq!(
            err.to_string(),
            "the tokenizer failed: no vocabulary",
            "message"
        );
    }
}
