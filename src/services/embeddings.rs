//! Post embeddings: what the embedding models are fed and what runs them.
//!
//! An embedding is a vector saying what a post is about, so that Connected
//! can rank candidates by how close they are to what the reader engaged
//! with. [`post_text`] composes what the text model reads and [`text`] runs
//! it, and [`image`] runs a vision model over a post's pictures;
//! [`fingerprint`] names the model that made a vector. The vectors themselves
//! are stored by [`crate::models::status_embedding`], filled by the
//! [`connected.embed_text`](crate::jobs::connected_embed_text) and
//! [`connected.embed_images`](crate::jobs::connected_embed_images) jobs, and
//! [`memory`] tells what a run of them cost. [`vector`] is the arithmetic the
//! [`connected.profiles`](crate::jobs::connected_profiles) job averages them
//! with.
//!
//! Models are loaded from directories the admin provides and are never
//! downloaded. Loading reads the whole weights file into memory, because
//! memory-mapping it needs `unsafe`.

pub mod error;
pub mod fingerprint;
pub mod image;
pub mod memory;
mod norm;
pub mod post_text;
#[cfg(test)]
pub mod test_support;
pub mod text;
pub mod vector;
