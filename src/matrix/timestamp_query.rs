//! The query string of the two `timestamp_to_event` endpoints, client and federation.

use serde::Deserialize;

use super::error::MatrixError;
use crate::models::matrix_event::Direction;

/// The `ts` and `dir` parameters as the request carries them, not yet checked.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct RawQuery {
    /// The timestamp, in milliseconds.
    ts: Option<String>,
    /// `f` for the nearest event after `ts`, `b` for the nearest before it.
    dir: Option<String>,
}

/// A checked lookup: where to start, and which way to look.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lookup {
    /// The timestamp, in milliseconds; an event stamped exactly then counts.
    pub ts: i64,
    /// Whether to look for the nearest event after or before `ts`.
    pub direction: Direction,
}

impl RawQuery {
    /// The lookup the query asks for.
    ///
    /// # Errors
    ///
    /// 400 `M_MISSING_PARAM` for an absent `ts` or `dir`, and 400
    /// `M_INVALID_PARAM` for a `ts` that is not an integer or a `dir` that is
    /// neither `f` nor `b`.
    pub fn parse(&self) -> Result<Lookup, MatrixError> {
        let raw_ts = self
            .ts
            .as_deref()
            .ok_or_else(|| MatrixError::missing_param("Missing required parameter ts"))?;
        let ts = raw_ts.parse::<i64>().map_err(|_err| {
            MatrixError::invalid_param(&format!("ts '{raw_ts}' is not an integer"))
        })?;
        let direction = match self.dir.as_deref() {
            Some("f") => Direction::Forwards,
            Some("b") => Direction::Backwards,
            Some(other) => {
                return Err(MatrixError::invalid_param(&format!(
                    "Unknown direction '{other}': expected 'f' or 'b'"
                )));
            }
            None => {
                return Err(MatrixError::missing_param("Missing required parameter dir"));
            }
        };
        Ok(Lookup { ts, direction })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A query with the given raw parameters.
    fn query(ts: Option<&str>, dir: Option<&str>) -> RawQuery {
        RawQuery {
            ts: ts.map(str::to_owned),
            dir: dir.map(str::to_owned),
        }
    }

    /// Both directions parse, and a negative timestamp is allowed.
    #[test]
    fn a_valid_query_is_read() {
        let forwards = query(Some("12"), Some("f")).parse().expect("valid");
        let backwards = query(Some("-5"), Some("b")).parse().expect("valid");

        assert_eq!(
            forwards,
            Lookup {
                ts: 12,
                direction: Direction::Forwards
            },
            "forwards"
        );
        assert_eq!(
            backwards,
            Lookup {
                ts: -5,
                direction: Direction::Backwards
            },
            "backwards"
        );
    }

    /// Absent parameters are `M_MISSING_PARAM`, unusable ones `M_INVALID_PARAM`.
    #[test]
    fn bad_queries_are_refused_with_the_right_code() {
        for (raw, errcode) in [
            (query(None, Some("f")), "M_MISSING_PARAM"),
            (query(Some("5"), None), "M_MISSING_PARAM"),
            (query(Some("soon"), Some("f")), "M_INVALID_PARAM"),
            (query(Some("5"), Some("x")), "M_INVALID_PARAM"),
            (query(Some("5"), Some("")), "M_INVALID_PARAM"),
        ] {
            let refused = raw.parse().expect_err("the query is refused");
            assert_eq!(refused.errcode(), errcode, "the refusal of {raw:?}");
        }
    }
}
