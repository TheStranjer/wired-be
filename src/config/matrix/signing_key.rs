//! Parses `MATRIX_SIGNING_KEY`, one line in Synapse's `signing.key` format:
//! `ed25519 <key_id> <base64 seed>`.

use std::fmt;

use base64::{Engine as _, engine::general_purpose::STANDARD_NO_PAD};

/// The bytes of an ed25519 seed.
const SEED_LEN: usize = 32;

/// The ed25519 key a homeserver signs its events and requests with.
///
/// `Debug` shows the key id and hides the seed.
#[derive(Clone, PartialEq, Eq)]
pub struct MatrixSigningKey {
    /// The key id, the part after `ed25519:` in a signature (`a_AbCd`).
    pub key_id: String,
    /// The 32-byte ed25519 seed the private key is made from.
    pub seed: [u8; SEED_LEN],
}

impl fmt::Debug for MatrixSigningKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MatrixSigningKey")
            .field("key_id", &self.key_id)
            .field("seed", &"<redacted>")
            .finish()
    }
}

impl MatrixSigningKey {
    /// Parses a `signing.key` line, `ed25519 <key_id> <base64 seed>`.
    ///
    /// # Errors
    ///
    /// A reason fit for a log: it never quotes the seed.
    pub fn parse(raw: &str) -> Result<Self, String> {
        parse_signing_key(raw)
    }

    /// The key as one `signing.key` line, the inverse of [`parse`](Self::parse).
    ///
    /// The line holds the seed: store it as a secret and never log it.
    #[must_use]
    pub fn to_line(&self) -> String {
        format!(
            "ed25519 {} {}",
            self.key_id,
            STANDARD_NO_PAD.encode(self.seed)
        )
    }
}

/// Parses a `signing.key` line.
///
/// The error is a reason fit for a log: it never quotes the seed.
pub(super) fn parse_signing_key(raw: &str) -> Result<MatrixSigningKey, String> {
    let mut parts = raw.split_whitespace();
    let (Some(algorithm), Some(key_id), Some(encoded), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err("expected `ed25519 <key_id> <base64 seed>`".to_owned());
    };
    if algorithm != "ed25519" {
        return Err("the algorithm must be `ed25519`".to_owned());
    }
    if !key_id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Err("the key id may only hold letters, digits and underscores".to_owned());
    }
    // Synapse writes the seed without padding; a padded one is accepted too.
    let Ok(bytes) = STANDARD_NO_PAD.decode(encoded.trim_end_matches('=')) else {
        return Err("the seed is not valid base64".to_owned());
    };
    let Ok(seed) = <[u8; SEED_LEN]>::try_from(bytes) else {
        return Err(format!("the seed must decode to {SEED_LEN} bytes"));
    };
    Ok(MatrixSigningKey {
        key_id: key_id.to_owned(),
        seed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A well-formed `signing.key` line whose seed is 32 bytes of `byte`.
    fn line(key_id: &str, byte: u8) -> String {
        format!(
            "ed25519 {key_id} {}",
            STANDARD_NO_PAD.encode([byte; SEED_LEN])
        )
    }

    #[test]
    fn parses_a_synapse_line() {
        let key = parse_signing_key(&line("a_AbCd", 7)).unwrap();
        assert_eq!(key.key_id, "a_AbCd");
        assert_eq!(key.seed, [7; SEED_LEN]);
    }

    #[test]
    fn accepts_padding_and_surrounding_whitespace() {
        let padded = format!(
            "  ed25519\tk1  {}= \n",
            STANDARD_NO_PAD.encode([9; SEED_LEN])
        );
        let key = parse_signing_key(&padded).unwrap();
        assert_eq!(key.key_id, "k1");
        assert_eq!(key.seed, [9; SEED_LEN]);
    }

    #[test]
    fn refuses_the_wrong_shape() {
        let seed = STANDARD_NO_PAD.encode([1; SEED_LEN]);
        for raw in [
            String::new(),
            "ed25519".to_owned(),
            "ed25519 a_x".to_owned(),
            format!("ed25519 a_x {seed} extra"),
            format!("rsa a_x {seed}"),
            format!("ed25519 a:x {seed}"),
            "ed25519 a_x not*base64".to_owned(),
            format!("ed25519 a_x {}", STANDARD_NO_PAD.encode([1; 16])),
            format!("ed25519 a_x {}", STANDARD_NO_PAD.encode([1; 33])),
        ] {
            assert!(parse_signing_key(&raw).is_err(), "{raw:?} is refused");
        }
    }

    #[test]
    fn errors_never_quote_the_seed() {
        let raw = format!("rsa a_x {}", STANDARD_NO_PAD.encode([200; SEED_LEN]));
        let seed = raw.rsplit(' ').next().unwrap();
        let reason = parse_signing_key(&raw).unwrap_err();
        assert!(!reason.contains(seed), "reason {reason}");
    }

    #[test]
    fn to_line_round_trips_through_parse() {
        let key = parse_signing_key(&line("a_x", 3)).unwrap();
        assert_eq!(key.to_line(), line("a_x", 3));
        assert_eq!(MatrixSigningKey::parse(&key.to_line()).unwrap(), key);
    }

    #[test]
    fn debug_hides_the_seed() {
        let key = parse_signing_key(&line("a_x", 5)).unwrap();
        let debug = format!("{key:?}");
        assert!(debug.contains("a_x"), "key id shown: {debug}");
        assert!(debug.contains("<redacted>"), "redaction marker: {debug}");
        assert!(!debug.contains('5'), "no seed byte: {debug}");
    }
}
