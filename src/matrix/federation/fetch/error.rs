//! Why fetching events or state from other servers failed.

use std::{error::Error, fmt};

use crate::matrix::federation::client::FederationError;

/// What is wrong with one PDU a server sent.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PduError {
    /// The PDU is not a usable event; the detail.
    Malformed(String),
    /// The PDU's reference hash is not the event ID that was asked for.
    EventIdMismatch {
        /// The event ID that was asked for.
        expected: String,
        /// The event ID the PDU actually has.
        computed: String,
    },
    /// A signature the event needs is bad or missing.
    BadSignature {
        /// The event whose signatures failed.
        event_id: String,
    },
}

impl fmt::Display for PduError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed(detail) => write!(f, "malformed event: {detail}"),
            Self::EventIdMismatch { expected, computed } => {
                write!(f, "event id mismatch: wanted {expected}, got {computed}")
            }
            Self::BadSignature { event_id } => {
                write!(f, "the signatures of {event_id} do not verify")
            }
        }
    }
}

impl Error for PduError {}

/// Why one destination did not give the answer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AttemptError {
    /// The destination is backing off, so it was not asked.
    BackingOff,
    /// The request failed.
    Request(FederationError),
    /// The answer is not shaped as the endpoint's response; the detail.
    Response(String),
    /// A PDU in the answer was refused.
    Pdu(PduError),
}

impl fmt::Display for AttemptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BackingOff => f.write_str("backing off"),
            Self::Request(err) => write!(f, "request failed: {}", err.kind()),
            Self::Response(detail) => write!(f, "unusable response: {detail}"),
            Self::Pdu(err) => write!(f, "{err}"),
        }
    }
}

impl From<FederationError> for AttemptError {
    fn from(err: FederationError) -> Self {
        Self::Request(err)
    }
}

impl From<PduError> for AttemptError {
    fn from(err: PduError) -> Self {
        Self::Pdu(err)
    }
}

/// One destination that was tried or skipped, and why it gave nothing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Attempt {
    /// The server name.
    pub destination: String,
    /// Why it gave no answer.
    pub error: AttemptError,
}

/// Why nothing could be fetched.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FetchError {
    /// The room version has no rules to verify its events with; the detail.
    UnsupportedVersion(String),
    /// No candidate destination was offered.
    NoDestinations,
    /// No candidate gave the answer: each one tried or skipped, in order.
    Exhausted(Vec<Attempt>),
}

impl fmt::Display for FetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedVersion(detail) => f.write_str(detail),
            Self::NoDestinations => f.write_str("no destination to fetch from"),
            Self::Exhausted(attempts) => {
                let reasons: Vec<String> = attempts
                    .iter()
                    .map(|attempt| format!("{}: {}", attempt.destination, attempt.error))
                    .collect();
                write!(f, "no destination answered: {}", reasons.join("; "))
            }
        }
    }
}

impl Error for FetchError {}
