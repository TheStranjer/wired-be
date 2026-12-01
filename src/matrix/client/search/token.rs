//! The `next_batch` token of a search: where in the hits the next page starts.
//!
//! It is the rank and the stream ordering of the last hit read, written as
//! `<rank bits in hex>.<stream ordering>`. Clients treat it as opaque.

use crate::{matrix::error::MatrixError, models::matrix_event_search::Cursor};

/// The token for the page that starts after `cursor`.
pub(super) fn encode(cursor: Cursor) -> String {
    format!("{:016x}.{}", cursor.rank.to_bits(), cursor.stream)
}

/// The cursor a token written by [`encode`] names.
///
/// # Errors
///
/// 400 `M_INVALID_PARAM` for any other text.
pub(super) fn decode(token: &str) -> Result<Cursor, MatrixError> {
    let invalid = || MatrixError::invalid_param("Invalid next_batch token");
    let (rank_text, stream_text) = token.split_once('.').ok_or_else(invalid)?;
    let bits = u64::from_str_radix(rank_text, 16).map_err(|_err| invalid())?;
    let rank = f64::from_bits(bits);
    if !rank.is_finite() {
        return Err(invalid());
    }
    Ok(Cursor {
        rank,
        stream: stream_text.parse().map_err(|_err| invalid())?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_reads_back_as_the_cursor_it_was_made_from() {
        for cursor in [
            Cursor {
                rank: 0.0,
                stream: 7,
            },
            Cursor {
                rank: 0.5,
                stream: -3,
            },
        ] {
            assert_eq!(decode(&encode(cursor)), Ok(cursor), "{cursor:?}");
        }
    }

    #[test]
    fn text_that_is_no_token_is_refused() {
        for bad in [
            "",
            "garbage",
            "1.2.3x",
            "zz.1",
            "0000000000000000.x",
            "7ff8000000000000.1",
        ] {
            let error = decode(bad).expect_err(bad);
            assert_eq!(error.errcode, "M_INVALID_PARAM", "{bad}");
        }
    }
}
