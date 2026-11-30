//! Choosing the stored thumbnail that answers a request.
//!
//! The client-server spec gives the size a client asks for as the least it
//! wants: a server must not answer with less unless the original is smaller.
//! The rules, by method, over the thumbnails already stored:
//!
//! - `crop` thumbnails fill their box, so one answers a request when it has the
//!   request's aspect ratio and is at least as wide (and so as tall).
//! - `scale` thumbnails fit within a box, so one answers a request when it
//!   reaches the requested width or the requested height: the image fitted to
//!   the requested box is then no larger than it.
//!
//! Of the thumbnails that answer, the smallest wins.

use crate::{
    models::matrix_media_thumbnail::MatrixMediaThumbnail,
    services::media_processing::{ResizeMethod, ResizeRequest},
};

/// Whether `stored` is big enough to answer `wanted`.
fn answers(stored: &MatrixMediaThumbnail, wanted: ResizeRequest) -> bool {
    if stored.method != wanted.method.as_str() {
        return false;
    }
    let (width, height) = (i64::from(stored.width), i64::from(stored.height));
    let (wanted_width, wanted_height) = (i64::from(wanted.width), i64::from(wanted.height));
    match wanted.method {
        ResizeMethod::Scale => width >= wanted_width || height >= wanted_height,
        ResizeMethod::Crop => {
            width >= wanted_width
                && height >= wanted_height
                && width * wanted_height == height * wanted_width
        }
    }
}

/// The smallest of `stored` that answers `wanted`, `None` when none does.
///
/// Thumbnails of equal pixel area are told apart by their size in bytes.
#[must_use]
pub fn best_match(
    stored: &[MatrixMediaThumbnail],
    wanted: ResizeRequest,
) -> Option<&MatrixMediaThumbnail> {
    stored
        .iter()
        .filter(|candidate| answers(candidate, wanted))
        .min_by_key(|candidate| {
            (
                i64::from(candidate.width) * i64::from(candidate.height),
                candidate.size,
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stored thumbnail of `width` x `height` made by `method`, `size` bytes.
    fn stored(width: i32, height: i32, method: &str, size: i64) -> MatrixMediaThumbnail {
        MatrixMediaThumbnail {
            server_name: "example.org".to_owned(),
            media_id: "abc".to_owned(),
            width,
            height,
            method: method.to_owned(),
            content_type: "image/jpeg".to_owned(),
            storage_key: format!("u/abc_{width}x{height}_{method}.jpg"),
            size,
        }
    }

    /// A request for `width` x `height` by `method`.
    const fn wanted(width: u32, height: u32, method: ResizeMethod) -> ResizeRequest {
        ResizeRequest {
            width,
            height,
            method,
        }
    }

    /// The pre-generated thumbnails of a 1000x500 image.
    fn presets() -> Vec<MatrixMediaThumbnail> {
        vec![
            stored(32, 32, "crop", 1),
            stored(96, 96, "crop", 2),
            stored(320, 160, "scale", 3),
            stored(640, 320, "scale", 4),
            stored(800, 400, "scale", 5),
        ]
    }

    /// The `(width, height)` of the thumbnail chosen for a request.
    fn chosen(stored_set: &[MatrixMediaThumbnail], request: ResizeRequest) -> Option<(i32, i32)> {
        best_match(stored_set, request).map(|found| (found.width, found.height))
    }

    #[test]
    fn crop_takes_the_smallest_square_that_is_big_enough() {
        let set = presets();

        assert_eq!(
            chosen(&set, wanted(20, 20, ResizeMethod::Crop)),
            Some((32, 32)),
            "smaller than the smallest"
        );
        assert_eq!(
            chosen(&set, wanted(32, 32, ResizeMethod::Crop)),
            Some((32, 32)),
            "exactly the smallest"
        );
        assert_eq!(
            chosen(&set, wanted(33, 33, ResizeMethod::Crop)),
            Some((96, 96)),
            "one pixel over the smallest"
        );
        assert_eq!(
            chosen(&set, wanted(97, 97, ResizeMethod::Crop)),
            None,
            "no crop is big enough"
        );
    }

    #[test]
    fn crop_needs_the_aspect_ratio_of_the_request() {
        let set = presets();

        assert_eq!(
            chosen(&set, wanted(64, 48, ResizeMethod::Crop)),
            None,
            "no square has the 4:3 ratio"
        );
        let with_wide = [stored(128, 96, "crop", 6), stored(96, 96, "crop", 2)];
        assert_eq!(
            chosen(&with_wide, wanted(64, 48, ResizeMethod::Crop)),
            Some((128, 96)),
            "a crop of the same ratio answers"
        );
    }

    #[test]
    fn scale_takes_the_smallest_that_reaches_the_width_or_the_height() {
        let set = presets();

        assert_eq!(
            chosen(&set, wanted(100, 100, ResizeMethod::Scale)),
            Some((320, 160)),
            "the smallest scale"
        );
        assert_eq!(
            chosen(&set, wanted(330, 170, ResizeMethod::Scale)),
            Some((640, 320)),
            "bigger than the first in both edges"
        );
        let tall = [stored(120, 240, "scale", 1), stored(240, 480, "scale", 2)];
        assert_eq!(
            chosen(&tall, wanted(500, 200, ResizeMethod::Scale)),
            Some((120, 240)),
            "the height alone reaches the request"
        );
        assert_eq!(
            chosen(&set, wanted(900, 700, ResizeMethod::Scale)),
            None,
            "larger than every scale"
        );
    }

    #[test]
    fn the_method_of_the_request_decides_which_thumbnails_count() {
        let only_crops = [stored(96, 96, "crop", 2)];
        let only_scales = [stored(320, 160, "scale", 3)];

        assert_eq!(
            chosen(&only_crops, wanted(10, 10, ResizeMethod::Scale)),
            None,
            "a crop does not answer a scale"
        );
        assert_eq!(
            chosen(&only_scales, wanted(10, 10, ResizeMethod::Crop)),
            None,
            "a scale does not answer a crop"
        );
    }

    #[test]
    fn equal_areas_go_to_the_smaller_file() {
        let set = [stored(100, 50, "scale", 9), stored(50, 100, "scale", 4)];

        assert_eq!(
            chosen(&set, wanted(10, 10, ResizeMethod::Scale)),
            Some((50, 100)),
            "the 4-byte file"
        );
    }

    #[test]
    fn nothing_stored_answers_nothing() {
        assert_eq!(
            chosen(&[], wanted(32, 32, ResizeMethod::Crop)),
            None,
            "no thumbnails"
        );
    }
}
