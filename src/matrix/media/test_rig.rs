//! Fixtures for the tests of remote and federation media.
//!
//! [`with_matrix`] gives a test state Matrix state whose federation client
//! speaks plain HTTP and whose key ring knows no network; [`spawn_mock`]
//! starts a mock remote homeserver on loopback that answers the federation
//! media endpoint the way each id of [`ids`] says.

use std::{
    io::Cursor,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
};

use axum::{
    Json, Router,
    extract::{Path, State},
    http::{
        HeaderMap, StatusCode,
        header::{AUTHORIZATION, CONTENT_DISPOSITION, CONTENT_TYPE},
    },
    response::{IntoResponse as _, Response},
    routing::get,
};
use futures::future::BoxFuture;
use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::{net::TcpListener, sync::Semaphore};

use super::multipart::{self, PartSpec};
use crate::{
    config::MatrixSigningKey,
    matrix::{
        federation::{
            backfill::Backfills,
            client::FederationClient,
            keyring::{KeyRing, KeyTransport, TransportError},
            transactions::FederationHandlers,
        },
        signing_key::ServerSigningKey,
        state_handle::MatrixState,
        sync::notifier::MatrixNotifier,
    },
    models::matrix_server_key::{self, NewServerKey},
    state::AppState,
};

/// A `valid_until_ts` far in the future.
const FAR: i64 = 4_000_000_000_000;
/// The boundary the mock's answers use.
const BOUNDARY: &str = "mockboundary";
/// The bytes of the fake PNG the mock serves as `png`: not decodable.
pub const FAKE_PNG: &[u8] = b"\x89PNG\r\n\x1a\nnot really an image";

/// The media ids the mock answers, and what each does.
pub mod ids {
    /// A fake PNG named `cat.png`.
    pub const PNG: &str = "png";
    /// A real 100x100 PNG named `pic.png`.
    pub const PIC: &str = "pic";
    /// A text file with no name.
    pub const TEXT: &str = "text";
    /// A hand-written `multipart/mixed` body with a `text/plain` file.
    pub const RAW: &str = "raw";
    /// A `Location` part pointing at the mock's own `/cdn/pic`.
    pub const REDIRECT: &str = "redirect";
    /// A file of 9 bytes.
    pub const NINE: &str = "nine";
    /// A file of 70,000 bytes.
    pub const HUGE: &str = "huge";
    /// A 404 `M_NOT_FOUND`.
    pub const MISSING: &str = "missing";
    /// A 500.
    pub const BOOM: &str = "boom";
    /// A success that is not `multipart/mixed`.
    pub const JUNK: &str = "junk";
    /// A `multipart/mixed` body with only the metadata part.
    pub const ONE_PART: &str = "onepart";
}

/// The mock remote homeserver: what it was asked, and where it listens.
#[derive(Debug)]
pub struct Mock {
    /// The server name of the mock: `127.0.0.1:<port>`.
    pub name: String,
    /// How many federation media requests reached it.
    pub hits: AtomicUsize,
    /// How many requests reached its `/cdn/pic`.
    pub cdn_hits: AtomicUsize,
    /// The `Authorization` header of the latest federation media request.
    pub authorization: Mutex<Option<String>>,
}

impl Mock {
    /// How many federation media requests have arrived.
    #[must_use]
    pub fn hit_count(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }

    /// How many requests have reached the `Location` target.
    #[must_use]
    pub fn cdn_hit_count(&self) -> usize {
        self.cdn_hits.load(Ordering::SeqCst)
    }

    /// The `Authorization` header of the latest federation media request.
    #[must_use]
    pub fn last_authorization(&self) -> Option<String> {
        self.authorization
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// A PNG of `width` x `height`, every pixel one color.
///
/// # Panics
///
/// If the image cannot be encoded, which a plain RGBA image always can.
#[must_use]
pub fn png(width: u32, height: u32) -> Vec<u8> {
    let mut out = Vec::new();
    DynamicImage::ImageRgba8(RgbaImage::from_pixel(
        width,
        height,
        Rgba([20, 120, 220, 255]),
    ))
    .write_to(Cursor::new(&mut out), ImageFormat::Png)
    .expect("the fixture encodes");
    out
}

/// A key transport that reaches nobody, so only cached keys are known.
#[derive(Debug)]
struct Offline;

impl KeyTransport for Offline {
    fn fetch_server_keys<'a>(
        &'a self,
        server: &'a str,
    ) -> BoxFuture<'a, Result<Value, TransportError>> {
        Box::pin(async move { Err(TransportError(format!("{server} is unreachable"))) })
    }

    fn query_notary<'a>(
        &'a self,
        notary: &'a str,
        _origin: &'a str,
        _key_id: &'a str,
        _minimum_valid_until_ts: i64,
    ) -> BoxFuture<'a, Result<Value, TransportError>> {
        Box::pin(async move { Err(TransportError(format!("{notary} is unreachable"))) })
    }
}

/// A signing key of `server` with the id `a_key1` and a seed of `byte`s.
///
/// # Panics
///
/// Never in practice: a 32-byte seed always makes a key.
#[must_use]
pub fn key_of(server: &str, byte: u8) -> ServerSigningKey {
    let seed = MatrixSigningKey {
        key_id: "a_key1".to_owned(),
        seed: [byte; 32],
    };
    ServerSigningKey::from_seed(server, &seed).expect("the seed is usable")
}

/// Makes the key ring of `pool` accept signatures of `key`.
///
/// # Panics
///
/// If the key cannot be written to the database.
pub async fn trust(pool: &PgPool, key: &ServerSigningKey) {
    matrix_server_key::upsert(
        pool,
        &NewServerKey {
            server_name: &key.server_name,
            key_id: &key.key_id,
            public_key: &key.public_key_base64(),
            valid_until_ts: FAR,
            key_json: &json!({}),
        },
    )
    .await
    .expect("the key is cached");
}

/// `state` with Matrix state: a federation client speaking plain HTTP, and an offline key ring.
#[must_use]
pub fn with_matrix(state: AppState, pool: &PgPool) -> AppState {
    let signing_key = Arc::new(key_of(&state.config.matrix.server_name, 7));
    let federation =
        FederationClient::for_tests(pool, Arc::clone(&signing_key), &state.config.matrix)
            .with_plain_http();
    let matrix = MatrixState {
        signing_key,
        federation,
        notifier: MatrixNotifier::new(pool),
        key_ring: KeyRing::new(pool.clone(), Arc::new(Offline), Vec::new()),
        state_res_permits: Semaphore::new(1),
        federation_permits: Semaphore::new(1),
        inbound: FederationHandlers::default(),
        acls: crate::matrix::federation::acl::ServerAcls::default(),
        backfills: Backfills::new(1),
        app_services: crate::matrix::appservice::AppServiceRegistry::default(),
    };
    AppState {
        matrix: Some(Arc::new(matrix)),
        ..state
    }
}

/// The response of a multipart `body` made with [`BOUNDARY`].
fn multipart_response(body: Vec<u8>) -> Response {
    ([(CONTENT_TYPE, multipart::content_type(BOUNDARY))], body).into_response()
}

/// A `multipart/mixed` answer: the `{}` metadata, then one more part.
fn answer(second: PartSpec<'_>) -> Response {
    multipart_response(multipart::build(
        BOUNDARY,
        &[
            PartSpec {
                headers: &[("Content-Type", "application/json")],
                body: b"{}",
            },
            second,
        ],
    ))
}

/// An answer whose file part has `content_type`, `disposition` and `bytes`.
fn file_answer(content_type: &str, disposition: Option<&str>, bytes: &[u8]) -> Response {
    let mut headers = vec![("Content-Type", content_type)];
    if let Some(value) = disposition {
        headers.push(("Content-Disposition", value));
    }
    answer(PartSpec {
        headers: &headers,
        body: bytes,
    })
}

/// The hand-written body of [`ids::RAW`].
const RAW_BODY: &str = "--rawb\r\nContent-Type: application/json\r\n\r\n{}\r\n--rawb\r\n\
     Content-Type: text/plain\r\nContent-Disposition: attachment; filename=\"raw.txt\"\r\n\
     \r\nraw bytes\r\n--rawb--\r\n";

/// An error answer of `status`.
fn error_answer(status: StatusCode, errcode: &str) -> Response {
    (status, Json(json!({"errcode": errcode, "error": "mock"}))).into_response()
}

/// The federation media route: records the request and answers as the id says.
async fn download(
    State(mock): State<Arc<Mock>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let _earlier = mock.hits.fetch_add(1, Ordering::SeqCst);
    *mock
        .authorization
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let cat = "attachment; filename=\"cat.png\"";
    let pic = "attachment; filename=\"pic.png\"";
    let location = format!("http://{}/cdn/pic", mock.name);
    match id.as_str() {
        ids::PNG => file_answer("image/png", Some(cat), FAKE_PNG),
        ids::PIC => file_answer("image/png", Some(pic), &png(100, 100)),
        ids::TEXT => file_answer("text/plain", None, b"hello"),
        ids::RAW => ([(CONTENT_TYPE, "multipart/mixed; boundary=rawb")], RAW_BODY).into_response(),
        ids::REDIRECT => answer(PartSpec {
            headers: &[("Location", location.as_str())],
            body: b"",
        }),
        ids::NINE => file_answer("text/plain", None, b"123456789"),
        ids::HUGE => file_answer("text/plain", None, &vec![b'x'; 70_000]),
        ids::JUNK => "just text".into_response(),
        ids::ONE_PART => multipart_response(multipart::build(
            BOUNDARY,
            &[PartSpec {
                headers: &[("Content-Type", "application/json")],
                body: b"{}",
            }],
        )),
        ids::BOOM => error_answer(StatusCode::INTERNAL_SERVER_ERROR, "M_UNKNOWN"),
        _missing => error_answer(StatusCode::NOT_FOUND, "M_NOT_FOUND"),
    }
}

/// The route a `Location` part points at: a PNG with a name of its own.
async fn cdn(State(mock): State<Arc<Mock>>) -> Response {
    let _earlier = mock.cdn_hits.fetch_add(1, Ordering::SeqCst);
    (
        [
            (CONTENT_TYPE, "image/png"),
            (CONTENT_DISPOSITION, "attachment; filename=\"cdn.png\""),
        ],
        png(100, 100),
    )
        .into_response()
}

/// Starts the mock remote homeserver on a free loopback port.
///
/// # Panics
///
/// If no loopback port can be bound.
pub async fn spawn_mock() -> Arc<Mock> {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a free port");
    let mock = Arc::new(Mock {
        name: listener.local_addr().expect("a local address").to_string(),
        hits: AtomicUsize::new(0),
        cdn_hits: AtomicUsize::new(0),
        authorization: Mutex::new(None),
    });
    let app = Router::new()
        .route("/_matrix/federation/v1/media/download/{id}", get(download))
        .route("/cdn/pic", get(cdn))
        .with_state(Arc::clone(&mock));
    drop(tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, app).await {
            tracing::debug!("mock homeserver stopped: {err}");
        }
    }));
    mock
}

/// A server name that nothing listens on: a loopback port that was free a moment ago.
///
/// # Panics
///
/// If no loopback port can be bound.
pub async fn closed_server_name() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a free port");
    let name = listener.local_addr().expect("a local address").to_string();
    drop(listener);
    name
}
