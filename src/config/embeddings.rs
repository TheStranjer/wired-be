//! Reads where the embedding models' files are.

use std::path::PathBuf;

use super::{
    error::ConfigError,
    parse::trimmed,
    vars::{WIRED_IMAGE_MODEL_DIR_VAR, WIRED_TEXT_MODEL_DIR_VAR},
};

/// Where the embedding models' files are.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EmbeddingsConfig {
    /// The text model's directory, absent when text embeddings are unavailable.
    pub text_model_dir: Option<PathBuf>,
    /// The image model's directory, absent when image embeddings are unavailable.
    pub image_model_dir: Option<PathBuf>,
}

/// The embedding model directories from the environment.
///
/// # Errors
///
/// [`ConfigError::RelativeModelDir`] when a set path is not absolute.
pub(crate) fn embeddings<F>(lookup: &F) -> Result<EmbeddingsConfig, ConfigError>
where
    F: Fn(&str) -> Option<String>,
{
    Ok(EmbeddingsConfig {
        text_model_dir: model_dir(lookup, WIRED_TEXT_MODEL_DIR_VAR)?,
        image_model_dir: model_dir(lookup, WIRED_IMAGE_MODEL_DIR_VAR)?,
    })
}

/// The absolute directory `var` names, `None` when it is unset or blank.
///
/// # Errors
///
/// [`ConfigError::RelativeModelDir`] naming `var` when the path is not absolute.
fn model_dir<F>(lookup: &F, var: &'static str) -> Result<Option<PathBuf>, ConfigError>
where
    F: Fn(&str) -> Option<String>,
{
    let Some(dir) = trimmed(lookup, var).map(PathBuf::from) else {
        return Ok(None);
    };
    if dir.is_absolute() {
        Ok(Some(dir))
    } else {
        Err(ConfigError::RelativeModelDir(var))
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;

    use super::*;
    use crate::config::test_support::{config_with, lookup_from, try_config_with};

    /// Both variables, each with the directory it fills.
    const VARS: [&str; 2] = [WIRED_TEXT_MODEL_DIR_VAR, WIRED_IMAGE_MODEL_DIR_VAR];

    /// The directory `var` fills in `config`.
    fn dir_of<'a>(config: &'a EmbeddingsConfig, var: &str) -> Option<&'a PathBuf> {
        if var == WIRED_TEXT_MODEL_DIR_VAR {
            config.text_model_dir.as_ref()
        } else {
            config.image_model_dir.as_ref()
        }
    }

    /// Nothing set leaves both kinds of embedding unavailable.
    #[test]
    fn unset_variables_give_no_directories() {
        let config = embeddings(&lookup_from(&[])).expect("nothing to refuse");
        assert_eq!(config, EmbeddingsConfig::default(), "both absent");
    }

    /// A blank value is the same as an unset one.
    #[test]
    fn blank_variables_give_no_directories() {
        for var in VARS {
            let config = embeddings(&lookup_from(&[(var, "   ")])).expect("blank is unset");
            assert_eq!(config, EmbeddingsConfig::default(), "{var}");
        }
    }

    /// An absolute path is read, trimmed, into its own field only.
    #[test]
    fn absolute_paths_are_read() {
        for var in VARS {
            let config =
                embeddings(&lookup_from(&[(var, " /srv/models/e5 ")])).expect("an absolute path");
            assert_eq!(
                dir_of(&config, var),
                Some(&PathBuf::from("/srv/models/e5")),
                "{var}"
            );
            for other in VARS.into_iter().filter(|other| *other != var) {
                assert_eq!(dir_of(&config, other), None, "{other} stays unset");
            }
        }
    }

    /// A relative path stops the startup, naming the variable.
    #[test]
    fn relative_paths_are_refused() {
        for var in VARS {
            let err = try_config_with(&[(var, "models/e5")]).expect_err("a relative path");
            assert_eq!(err, ConfigError::RelativeModelDir(var), "{var}");
            assert!(err.source().is_none(), "no source");
            assert_eq!(
                err.to_string(),
                format!("{var} must be an absolute path"),
                "message"
            );
        }
    }

    /// The directories reach the [`Config`](crate::config::Config) field.
    #[test]
    fn the_config_carries_the_directories() {
        let config = config_with(&[
            (WIRED_TEXT_MODEL_DIR_VAR, "/srv/models/e5"),
            (WIRED_IMAGE_MODEL_DIR_VAR, "/srv/models/siglip"),
        ]);
        assert_eq!(
            config.embeddings,
            EmbeddingsConfig {
                text_model_dir: Some(PathBuf::from("/srv/models/e5")),
                image_model_dir: Some(PathBuf::from("/srv/models/siglip")),
            },
            "both fields are wired"
        );
        let debug = format!("{config:?}");
        assert!(
            debug.contains("text_model_dir: Some(\"/srv/models/e5\")"),
            "the paths are visible in Debug output: {debug}"
        );
    }
}
