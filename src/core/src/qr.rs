//! QR decoding for image clips.
//!
//! Decoding is on demand (context menu), never part of the capture path, so an
//! image clip costs nothing until the user asks for its code.

use std::path::Path;

use anyhow::{Context, Result};

/// Longest side handed to the detector. rqrr's grid search is linear in pixels,
/// so a full 4K screenshot would otherwise pin a blocking thread for seconds.
const MAX_DECODE_DIM: u32 = 2048;

/// Largest source image accepted for QR decoding. Larger files are rejected
/// before decoding rather than decoded in full only to be downscaled.
const MAX_SOURCE_DIM: u32 = 16_384;

/// Decode allocation limit for the source image. Fits 8K screenshots but
/// rejects a decompression bomb before it can exhaust memory.
const MAX_SOURCE_ALLOC: u64 = 256 * 1024 * 1024;

/// Most codes shown for one image. A screen full of codes is not a clipboard
/// use case; the cap keeps the result window bounded.
const MAX_CODES: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrCode {
    /// Stable kind key ("url", "wifi", "email", "phone", "contact", "text");
    /// the UI owns the translated label.
    pub kind: &'static str,
    pub payload: String,
}

/// Decode every QR code in the image file at `path`.
///
/// Fails only when the file cannot be opened or decoded as an image. An image
/// without a QR code yields an empty list.
pub fn decode_path(path: &Path) -> Result<Vec<QrCode>> {
    let mut reader = image::ImageReader::open(path)
        .with_context(|| format!("opening image {}", path.display()))?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_SOURCE_DIM);
    limits.max_image_height = Some(MAX_SOURCE_DIM);
    limits.max_alloc = Some(MAX_SOURCE_ALLOC);
    reader.limits(limits);
    let img = reader
        .with_guessed_format()
        .with_context(|| format!("reading image format {}", path.display()))?
        .decode()
        .with_context(|| format!("decoding image {}", path.display()))?;
    Ok(decode_image(&cap_for_scan(img)))
}

fn cap_for_scan(image: image::DynamicImage) -> image::DynamicImage {
    if image.width().max(image.height()) > MAX_DECODE_DIM {
        image.thumbnail(MAX_DECODE_DIM, MAX_DECODE_DIM)
    } else {
        image
    }
}

fn decode_image(image: &image::DynamicImage) -> Vec<QrCode> {
    let gray = image.to_luma8();
    let mut codes = scan(&gray);
    if codes.is_empty() {
        // White-on-dark codes are common on dark-themed screens; rqrr only
        // detects dark modules on a light background, so retry inverted.
        let mut inverted = gray;
        for pixel in inverted.pixels_mut() {
            pixel[0] = u8::MAX - pixel[0];
        }
        codes = scan(&inverted);
    }
    codes
}

fn scan(gray: &image::GrayImage) -> Vec<QrCode> {
    let mut prepared = rqrr::PreparedImage::prepare(gray.clone());
    prepared
        .detect_grids()
        .into_iter()
        .take(MAX_CODES)
        .filter_map(|grid| grid.decode().ok())
        .map(|(_, payload)| QrCode {
            kind: kind_key(&payload),
            payload,
        })
        .collect()
}

/// Trimmed payload when it is an http(s) URL that the Open button may launch.
pub fn openable_url(payload: &str) -> Option<&str> {
    let trimmed = payload.trim_start();
    let is_http = ["http://", "https://"].iter().any(|prefix| {
        trimmed
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    });
    is_http.then_some(trimmed)
}

fn kind_key(payload: &str) -> &'static str {
    let payload = payload.trim_start();
    if openable_url(payload).is_some() {
        "url"
    } else if payload.starts_with("WIFI:") {
        "wifi"
    } else if payload.starts_with("mailto:") {
        "email"
    } else if payload.starts_with("tel:") {
        "phone"
    } else if payload.starts_with("BEGIN:VCARD") {
        "contact"
    } else {
        "text"
    }
}

#[cfg(test)]
mod tests {
    use super::{cap_for_scan, kind_key, openable_url};

    #[test]
    fn payload_kind_keys() {
        assert_eq!(kind_key("https://example.com"), "url");
        assert_eq!(kind_key("  http://example.com"), "url");
        assert_eq!(kind_key("HTTPS://example.com"), "url");
        assert_eq!(kind_key("WIFI:S:net;T:WPA;P:secret;;"), "wifi");
        assert_eq!(kind_key("mailto:a@b.c"), "email");
        assert_eq!(kind_key("tel:+123"), "phone");
        assert_eq!(kind_key("BEGIN:VCARD\nVERSION:3.0"), "contact");
        assert_eq!(kind_key("just text"), "text");
        // A URL scheme is not enough: only http(s) is opened by the UI.
        assert_eq!(kind_key("file:///etc/passwd"), "text");
    }

    #[test]
    fn openable_url_trims_and_checks_http_only() {
        assert_eq!(
            openable_url("  https://example.com"),
            Some("https://example.com")
        );
        assert_eq!(
            openable_url("HTTP://example.com"),
            Some("HTTP://example.com")
        );
        assert_eq!(openable_url("file:///etc/passwd"), None);
    }

    #[test]
    fn large_images_are_capped_before_scanning() {
        let large = image::DynamicImage::ImageLuma8(image::GrayImage::from_pixel(
            4096,
            2048,
            image::Luma([255]),
        ));
        let capped = cap_for_scan(large);
        assert!(capped.width().max(capped.height()) <= super::MAX_DECODE_DIM);
    }

    #[test]
    fn image_without_code_decodes_to_empty() {
        let blank = image::DynamicImage::ImageLuma8(image::GrayImage::from_pixel(
            64,
            64,
            image::Luma([255]),
        ));
        assert!(super::decode_image(&blank).is_empty());
    }
}
