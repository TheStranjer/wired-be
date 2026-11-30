//! Streaming stored events as a JSON response, a page at a time.
//!
//! A room's state can hold more than 50,000 events, so a response is never
//! built in memory. [`object_body`] writes a JSON object whose fields are
//! arrays of PDUs; each page of event IDs is loaded from the database only
//! when the connection is ready for it.

use std::io;

use axum::body::Body;
use bytes::Bytes;
use futures::{Stream, StreamExt as _, TryStreamExt as _, stream};
use serde_json::Value;
use sqlx::PgPool;

use crate::models::matrix_event::{self, MatrixEvent};

/// How many events one database round trip loads.
pub(in crate::matrix::federation) const PAGE_SIZE: usize = 1_000;

/// Where a stream of event pages has got to.
struct Cursor {
    /// The pool the pages are loaded from.
    db: PgPool,
    /// Every event ID to write, in order.
    ids: Vec<String>,
    /// The index of the next ID to load.
    offset: usize,
    /// How many IDs a page holds.
    page_size: usize,
    /// Whether an event was written already, so the next needs a comma.
    started: bool,
}

/// One chunk of the response: `text`, as bytes.
fn literal(text: String) -> impl Stream<Item = io::Result<Bytes>> {
    stream::once(std::future::ready(Ok(Bytes::from(text))))
}

/// `events` as comma-separated JSON, with a leading comma when `started`.
fn render(events: &[MatrixEvent], started: bool) -> io::Result<Bytes> {
    let mut out: Vec<u8> = Vec::new();
    for event in events {
        if started || !out.is_empty() {
            out.push(b',');
        }
        serde_json::to_writer(&mut out, &event.json).map_err(io::Error::from)?;
    }
    Ok(Bytes::from(out))
}

/// Loads and renders the next page of `cursor`; `None` when every ID is done.
async fn next_page(mut cursor: Cursor) -> Option<(io::Result<Bytes>, Cursor)> {
    if cursor.offset >= cursor.ids.len() {
        return None;
    }
    let end = cursor
        .offset
        .saturating_add(cursor.page_size)
        .min(cursor.ids.len());
    let page = cursor.ids.get(cursor.offset..end)?;
    let loaded = matrix_event::get_many(&cursor.db, page).await;
    cursor.offset = end;
    let chunk = match loaded {
        Ok(events) => render(&events, cursor.started),
        Err(err) => {
            cursor.offset = cursor.ids.len();
            Err(io::Error::other(err.to_string()))
        }
    };
    if chunk.as_ref().is_ok_and(|bytes| !bytes.is_empty()) {
        cursor.started = true;
    }
    Some((chunk, cursor))
}

/// The PDUs named by `ids`, as comma-separated JSON, `page_size` events a query.
///
/// An ID that is not stored is skipped. A database failure ends the stream
/// with an error, which cuts the response off.
fn pages(db: PgPool, ids: Vec<String>, page_size: usize) -> impl Stream<Item = io::Result<Bytes>> {
    stream::unfold(
        Cursor {
            db,
            ids,
            offset: 0,
            page_size: page_size.max(1),
            started: false,
        },
        next_page,
    )
}

/// A JSON object whose fields are arrays of the PDUs named by each field's IDs.
///
/// `fields` are written in order, e.g. `{"auth_chain": [...], "pdus": [...]}`.
/// Events are loaded `page_size` at a time as the body is read.
pub(super) fn object_body(
    db: &PgPool,
    fields: Vec<(&'static str, Vec<String>)>,
    page_size: usize,
) -> Body {
    object_body_with(db, &[], fields, page_size)
}

/// [`object_body`], with `scalars` written as the object's first fields.
///
/// A scalar is any JSON value, written as is; it is meant to be small, since
/// it is held in memory.
pub(in crate::matrix::federation) fn object_body_with(
    db: &PgPool,
    scalars: &[(&'static str, Value)],
    fields: Vec<(&'static str, Vec<String>)>,
    page_size: usize,
) -> Body {
    let pool = db.clone();
    let lead = scalars
        .iter()
        .map(|(name, value)| format!("\"{name}\":{value}"))
        .collect::<Vec<String>>()
        .join(",");
    let has_lead = !lead.is_empty();
    let chunks = literal(format!("{{{lead}"))
        .chain(stream::iter(fields.into_iter().enumerate()).flat_map(
            move |(index, (name, ids))| {
                let opening = if index == 0 && !has_lead { "" } else { "," };
                literal(format!("{opening}\"{name}\":["))
                    .chain(pages(pool.clone(), ids, page_size))
                    .chain(literal("]".to_owned()))
            },
        ))
        .chain(literal("}".to_owned()))
        .try_filter(|chunk| std::future::ready(!chunk.is_empty()));
    Body::from_stream(chunks)
}
