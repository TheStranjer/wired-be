//! Reading one collection of a remote actor: its count, and for the follow
//! collections whether the list is hidden.
//!
//! A collection document yields a [`Collection`]. For `followers` and
//! `following` the first page named by `first` is also asked for, signed, to
//! learn whether the list is refused; [`decide`] folds both answers into a
//! [`Shown`]: the count to store and what the account hides.

use serde_json::Value;
use tracing::debug;
use url::Url;

use crate::{
    error::{AppError, AppResult},
    federation::fetch_actor::{FetchError, Signer, containment::ensure_same_host, fetch_document},
    http_client::HttpError,
    models::user::Hidden,
    state::AppState,
    util::url::{parse_http_url, same_origin},
};

/// Cap on one fetched collection document: 1 MiB. Only `totalItems` and
/// `first` are read, so anything larger is an attack or a mistake.
const MAX_COLLECTION_BYTES: usize = 1024 * 1024;

/// What the document of one collection says about its count.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Collection {
    /// The document states a usable `totalItems`.
    Count(i32),
    /// The document was read and states no usable `totalItems`.
    CountHidden,
    /// The collection itself answered 401 or 403.
    Refused,
    /// The collection is absent, on another origin, 404, 410 or unreadable.
    Unknown,
}

/// A collection document read, with the page it points to.
struct Read {
    /// What the document says about the count.
    kind: Collection,
    /// The `first` of the document when it is a string.
    first: Option<String>,
}

/// What a collection stores and what it hides.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Shown {
    /// The count to store: NULL when unknown or hidden.
    pub(super) count: Option<i32>,
    /// What the collection hides.
    pub(super) hidden: Hidden,
}

/// Folds the collection document and the first-page probe into what is stored.
///
/// A count is hidden when the document states none, when the collection
/// itself is refused, or when it says `0` and the first page is refused
/// (Pleroma writes `0` for a hidden following count). The list is hidden when
/// the collection or its first page is refused.
pub(super) const fn decide(kind: Collection, first_refused: bool) -> Shown {
    let count_hidden = match kind {
        Collection::CountHidden | Collection::Refused => true,
        Collection::Count(0) => first_refused,
        Collection::Count(_) | Collection::Unknown => false,
    };
    let count = match kind {
        Collection::Count(total) if !count_hidden => Some(total),
        Collection::Count(_)
        | Collection::CountHidden
        | Collection::Refused
        | Collection::Unknown => None,
    };
    Shown {
        count,
        hidden: Hidden {
            list: first_refused || matches!(kind, Collection::Refused),
            count: count_hidden,
        },
    }
}

/// What reading a collection needs: the state, the actor's origin and the signer.
///
/// A collection on another origin is not the actor's to speak for.
pub(super) struct Reader<'a> {
    /// The shared state: its HTTP client does the fetch.
    pub(super) state: &'a AppState,
    /// The actor id, parsed.
    pub(super) origin: Url,
    /// The identity that signs each `GET`, `None` while `SIGN_FETCHES` is off.
    pub(super) signer: Option<Signer>,
}

impl Reader<'_> {
    /// The `totalItems` of the collection at `collection`, `None` when it gives none.
    ///
    /// # Errors
    ///
    /// [`AppError::BadGateway`] for a transport failure or a server error.
    pub(super) async fn total_items(&self, collection: Option<&str>) -> AppResult<Option<i32>> {
        let read = self.read(collection).await?;
        Ok(match read.kind {
            Collection::Count(total) => Some(total),
            Collection::CountHidden | Collection::Refused | Collection::Unknown => None,
        })
    }

    /// What the follow collection at `collection` shows: its count and what it hides.
    ///
    /// When the document was read and its `first` is a URL on the actor's
    /// origin, that page is asked for too, and a 401 or 403 means the list
    /// is hidden. Further pages are never read.
    ///
    /// # Errors
    ///
    /// [`AppError::BadGateway`] for a transport failure or a server error,
    /// on the collection or on its first page.
    pub(super) async fn shown(&self, collection: Option<&str>) -> AppResult<Shown> {
        let read = self.read(collection).await?;
        let probed = matches!(read.kind, Collection::Count(_) | Collection::CountHidden);
        let page = read
            .first
            .as_deref()
            .filter(|page| probed && self.on_origin(page));
        let first_refused = match page {
            Some(page) => self.page_refused(page).await?,
            None => false,
        };
        Ok(decide(read.kind, first_refused))
    }

    /// Whether `url` is on the actor's origin.
    fn on_origin(&self, url: &str) -> bool {
        parse_http_url(url).is_some_and(|target| same_origin(&self.origin, &target))
    }

    /// Whether the page at `url` answers 401 or 403.
    async fn page_refused(&self, url: &str) -> AppResult<bool> {
        match self.fetch(url).await {
            Ok(_document) => Ok(false),
            Err(err) => unanswered(&err, url).map(|kind| kind == Collection::Refused),
        }
    }

    /// Reads the collection document at `collection`.
    async fn read(&self, collection: Option<&str>) -> AppResult<Read> {
        let unknown = Read {
            kind: Collection::Unknown,
            first: None,
        };
        let Some(url) = collection else {
            return Ok(unknown);
        };
        if !self.on_origin(url) {
            debug!(%url, actor = %self.origin, "a collection on another origin is not read");
            return Ok(unknown);
        }
        match self.fetch(url).await {
            Ok(document) => Ok(Read {
                kind: count_of(&document).map_or(Collection::CountHidden, Collection::Count),
                first: document
                    .get("first")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            }),
            Err(err) => Ok(Read {
                kind: unanswered(&err, url)?,
                first: None,
            }),
        }
    }

    /// Fetches `url` signed and contained to the host that served it.
    async fn fetch(&self, url: &str) -> Result<Value, FetchError> {
        fetch_document(
            &self.state.http_client,
            url,
            self.signer.as_ref(),
            MAX_COLLECTION_BYTES,
        )
        .await
        .and_then(|(document, served)| ensure_same_host(url, &served).map(|()| document))
    }
}

/// The count a collection document states: its top-level `totalItems`.
///
/// `None` unless that is a non-negative integer that fits an `i32`.
pub(super) fn count_of(document: &Value) -> Option<i32> {
    document
        .get("totalItems")
        .and_then(Value::as_u64)
        .and_then(|total| i32::try_from(total).ok())
}

/// What a failed `GET` of `url` means for the collection.
///
/// [`Collection::Refused`] for a 401 or 403, [`Collection::Unknown`] when
/// the origin will not or cannot answer otherwise, an error when it might yet.
pub(super) fn unanswered(err: &FetchError, url: &str) -> AppResult<Collection> {
    let refused = matches!(err, FetchError::Http(HttpError::Status(401 | 403)));
    let transient = match err {
        FetchError::Gone
        | FetchError::NotFound
        | FetchError::Invalid(_)
        | FetchError::AcctMismatch
        | FetchError::Webfinger(_) => false,
        FetchError::Http(http) => match http {
            HttpError::InvalidUrl
            | HttpError::TooLarge
            | HttpError::Blocked(_)
            | HttpError::Status(401 | 403 | 404 | 410) => false,
            HttpError::Timeout | HttpError::Connect(_) | HttpError::Status(_) => true,
        },
    };
    if transient {
        return Err(AppError::BadGateway(format!(
            "could not read the collection `{url}`: {err}"
        )));
    }
    debug!(%url, %err, "a collection that gives no count");
    Ok(if refused {
        Collection::Refused
    } else {
        Collection::Unknown
    })
}
