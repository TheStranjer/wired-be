//! Resizing an image to requested sizes, the Matrix thumbnail way.
//!
//! The client-server spec's "Thumbnails" section knows two methods. `scale`
//! keeps the aspect ratio and fits the image within the requested box;
//! `crop` fills the box exactly, cutting what overhangs from the middle. Neither
//! may upscale: when the image cannot be brought down to a requested size,
//! [`resize_images`] answers `None` for it and the caller serves the original.

use image::{ImageFormat, imageops::FilterType};

use super::{Thumbnail, analyze_image, decode, thumbnail_of};
use crate::error::AppResult;

/// How an image is brought to a requested size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResizeMethod {
    /// Fit within the box, keeping the aspect ratio.
    Scale,
    /// Fill the box exactly, cutting the overhang.
    Crop,
}

impl ResizeMethod {
    /// The method's name in the Matrix API and the database.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Scale => "scale",
            Self::Crop => "crop",
        }
    }

    /// The method named `name`, `None` for anything but `scale` and `crop`.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "scale" => Some(Self::Scale),
            "crop" => Some(Self::Crop),
            _ => None,
        }
    }
}

/// One size to bring an image to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResizeRequest {
    /// The box's width in pixels.
    pub width: u32,
    /// The box's height in pixels.
    pub height: u32,
    /// How to fit the image to the box.
    pub method: ResizeMethod,
}

impl ResizeRequest {
    /// Whether an image of `source` pixels (width, height) would not shrink to this size.
    ///
    /// A `scale` of an image inside the box would be a copy, and a `crop` of
    /// one short of the box on either edge would need an upscale.
    const fn keeps_original(self, source: (u32, u32)) -> bool {
        let (source_width, source_height) = source;
        match self.method {
            ResizeMethod::Scale => source_width <= self.width && source_height <= self.height,
            ResizeMethod::Crop => {
                source_width < self.width
                    || source_height < self.height
                    || (source_width == self.width && source_height == self.height)
            }
        }
    }
}

/// Resizes the image in `bytes` to each of `requests`, decoding it once.
///
/// The answer has one entry per request, in order: the thumbnail, or `None`
/// when the image is already no larger than the request. The header gate
/// [`analyze_image`] runs first, so an image over `max_pixels` is refused
/// before any pixel is decoded, and nothing is decoded when every request
/// keeps the original. A thumbnail is a `PNG` when the source is a `PNG` or has
/// transparency to keep, else a quality-80 `JPEG`; an animated image gives its first frame.
///
/// # Errors
///
/// [`AppError::Unprocessable`](crate::error::AppError) with "Invalid image"
/// when the bytes are no readable image and with "Image too large" over
/// `max_pixels`; [`AppError::Internal`](crate::error::AppError) when a result
/// cannot be encoded.
pub fn resize_images(
    bytes: &[u8],
    max_pixels: u64,
    requests: &[ResizeRequest],
) -> AppResult<Vec<Option<Thumbnail>>> {
    let info = analyze_image(bytes, max_pixels)?;
    let source = (info.width, info.height);
    if requests
        .iter()
        .all(|request| request.keeps_original(source))
    {
        return Ok(requests.iter().map(|_| None).collect());
    }
    let image = decode(bytes, max_pixels, "resizing")?;
    let keep_png = image::guess_format(bytes).is_ok_and(|format| format == ImageFormat::Png);
    requests
        .iter()
        .map(|request| {
            if request.keeps_original(source) {
                return Ok(None);
            }
            let resized = match request.method {
                ResizeMethod::Scale => {
                    image.resize(request.width, request.height, FilterType::Lanczos3)
                }
                ResizeMethod::Crop => {
                    image.resize_to_fill(request.width, request.height, FilterType::Lanczos3)
                }
            };
            thumbnail_of(&resized, keep_png).map(Some)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};

    use super::*;
    use crate::{
        error::AppError,
        services::media_processing::{IMAGE_TOO_LARGE, INVALID_IMAGE},
    };

    /// No pixel limit worth hitting in a unit test.
    const ANY_SIZE: u64 = u64::MAX;

    /// A PNG of `width` x `height`, opaque, every pixel one color.
    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut out = Vec::new();
        DynamicImage::ImageRgba8(RgbaImage::from_pixel(
            width,
            height,
            Rgba([9, 99, 199, 255]),
        ))
        .write_to(Cursor::new(&mut out), ImageFormat::Png)
        .expect("the fixture encodes");
        out
    }

    /// A JPEG of `width` x `height`, every pixel one color.
    fn jpeg(width: u32, height: u32) -> Vec<u8> {
        let mut out = Vec::new();
        DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            width,
            height,
            image::Rgb([9, 99, 199]),
        ))
        .write_to(Cursor::new(&mut out), ImageFormat::Jpeg)
        .expect("the fixture encodes");
        out
    }

    /// A request for a `width` x `height` box by `method`.
    const fn request(width: u32, height: u32, method: ResizeMethod) -> ResizeRequest {
        ResizeRequest {
            width,
            height,
            method,
        }
    }

    /// The size `bytes` resize to for one request, `None` when the original stays.
    fn resized(bytes: &[u8], wanted: ResizeRequest) -> Option<(u32, u32, &'static str)> {
        let mut all = resize_images(bytes, ANY_SIZE, &[wanted]).expect("the fixture resizes");
        assert_eq!(all.len(), 1, "one answer per request");
        all.pop()
            .flatten()
            .map(|found| (found.width, found.height, found.content_type))
    }

    #[test]
    fn method_names_round_trip() {
        for method in [ResizeMethod::Scale, ResizeMethod::Crop] {
            assert_eq!(
                ResizeMethod::parse(method.as_str()),
                Some(method),
                "{method:?}"
            );
        }
        assert_eq!(ResizeMethod::parse("stretch"), None, "unknown name");
        assert_eq!(ResizeMethod::parse("Scale"), None, "names are lowercase");
    }

    #[test]
    fn scale_fits_within_the_box_keeping_the_aspect_ratio() {
        assert_eq!(
            resized(&png(1000, 500), request(320, 240, ResizeMethod::Scale)),
            Some((320, 160, "image/png")),
            "the width limits a wide image"
        );
        assert_eq!(
            resized(&png(500, 1000), request(320, 240, ResizeMethod::Scale)),
            Some((120, 240, "image/png")),
            "the height limits a tall image"
        );
    }

    #[test]
    fn a_jpeg_thumbnail_is_a_jpeg_and_a_png_one_a_png() {
        assert_eq!(
            resized(&jpeg(1000, 500), request(320, 240, ResizeMethod::Scale)),
            Some((320, 160, "image/jpeg")),
            "a JPEG stays a JPEG"
        );
        assert_eq!(
            resized(&png(1000, 500), request(32, 32, ResizeMethod::Scale)),
            Some((32, 16, "image/png")),
            "an opaque PNG stays a PNG"
        );
    }

    #[test]
    fn crop_fills_the_box_exactly() {
        assert_eq!(
            resized(&png(1000, 500), request(96, 96, ResizeMethod::Crop)),
            Some((96, 96, "image/png")),
            "a wide image is cropped square"
        );
        assert_eq!(
            resized(&png(500, 1000), request(64, 48, ResizeMethod::Crop)),
            Some((64, 48, "image/png")),
            "the box need not be square"
        );
        assert_eq!(
            resized(&png(96, 300), request(96, 96, ResizeMethod::Crop)),
            Some((96, 96, "image/png")),
            "one edge matches, the other is cut"
        );
    }

    #[test]
    fn an_image_that_would_need_an_upscale_stays_original() {
        assert_eq!(
            resized(&png(200, 100), request(320, 240, ResizeMethod::Scale)),
            None,
            "inside the box"
        );
        assert_eq!(
            resized(&png(320, 240), request(320, 240, ResizeMethod::Scale)),
            None,
            "exactly the box"
        );
        assert_eq!(
            resized(&png(200, 50), request(96, 96, ResizeMethod::Crop)),
            None,
            "a crop box taller than the image"
        );
        assert_eq!(
            resized(&png(96, 96), request(96, 96, ResizeMethod::Crop)),
            None,
            "a crop of the exact size"
        );
    }

    #[test]
    fn several_requests_are_answered_in_order() {
        let answers = resize_images(
            &png(700, 500),
            ANY_SIZE,
            &[
                request(32, 32, ResizeMethod::Crop),
                request(800, 600, ResizeMethod::Scale),
                request(640, 480, ResizeMethod::Scale),
            ],
        )
        .expect("the fixture resizes");

        let sizes: Vec<Option<(u32, u32)>> = answers
            .iter()
            .map(|answer| answer.as_ref().map(|found| (found.width, found.height)))
            .collect();
        assert_eq!(
            sizes,
            [Some((32, 32)), None, Some((640, 457))],
            "the 800x600 box keeps the original"
        );
    }

    #[test]
    fn requests_that_all_keep_the_original_decode_nothing() {
        let answers = resize_images(
            &png(10, 10),
            ANY_SIZE,
            &[
                request(32, 32, ResizeMethod::Crop),
                request(320, 240, ResizeMethod::Scale),
            ],
        )
        .expect("the header is enough");

        assert_eq!(answers.len(), 2, "one answer per request");
        assert!(answers.iter().all(Option::is_none), "all keep the original");
    }

    #[test]
    fn bytes_that_are_no_image_are_refused() {
        let refused = resize_images(
            b"not an image",
            ANY_SIZE,
            &[request(32, 32, ResizeMethod::Crop)],
        );

        assert!(
            matches!(&refused, Err(AppError::Unprocessable(text)) if text == INVALID_IMAGE),
            "{refused:?}"
        );
    }

    #[test]
    fn an_image_over_the_pixel_limit_is_refused() {
        let refused = resize_images(
            &png(300, 200),
            1_000,
            &[request(32, 32, ResizeMethod::Crop)],
        );

        assert!(
            matches!(&refused, Err(AppError::Unprocessable(text)) if text == IMAGE_TOO_LARGE),
            "{refused:?}"
        );
    }
}
