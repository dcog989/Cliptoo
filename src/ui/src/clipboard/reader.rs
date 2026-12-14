use anyhow::Result;
use cliptoo_core::content::hash::normalize_line_endings;
use sha2::Digest;
use std::io::Read;
use wl_clipboard_rs::paste::{ClipboardType, Error as WlError, MimeType, Seat, get_contents};

use super::ClipboardPayload;

const IMAGE_MIME_TYPES: &[&str] = &[
    "image/png",
    "image/jpeg",
    "image/bmp",
    "image/webp",
    "image/tiff",
    "image/gif",
];

/// Largest text (or rich-text) payload accepted from the clipboard. Anything
/// larger is ignored: reading it, normalising it and classifying it would hold
/// several copies in memory, and any app can write the clipboard without focus.
const MAX_TEXT_BYTES: usize = 16 * 1024 * 1024;
/// Largest `text/uri-list` payload. A list of paths never needs more.
const MAX_URI_LIST_BYTES: usize = 1024 * 1024;
/// Largest image payload accepted. Decoding also allocates width×height×4.
const MAX_IMAGE_BYTES: usize = 64 * 1024 * 1024;

/// Per-rendition hashes of the last read, used to tell a new copy from a stale
/// re-read of the same selection. Reset together when the MIME set changes so
/// every rendition is re-read; adding a rendition means adding one pair to
/// [`Rendition`] and one field here, not another variable to remember to clear.
#[derive(Default)]
pub(super) struct LastHashes {
    text: Option<String>,
    rtf: Option<String>,
    html: Option<String>,
    image: Option<String>,
    file: Option<String>,
}

impl LastHashes {
    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Outcome of probing one clipboard rendition.
enum Probe {
    /// Not on the clipboard (or empty, or the read raced a change).
    Absent,
    /// On the clipboard with the same hash as the last read: the selection is
    /// unchanged. The caller must stop — falling through to a lower-priority
    /// rendition would ingest the accessory `text/plain` of the same selection
    /// (a file's path, an image's URL/alt text) as a clip of its own.
    Unchanged,
    /// New content to ingest.
    Found(ClipboardPayload),
}

/// Read one rendition from the clipboard, capped at `max_bytes`.
///
/// `None` means the clipboard offers no such rendition (or is empty, or the
/// read raced a change). The flag is true when the payload was longer than the
/// cap; one byte past it is read so an oversized payload is detectable.
async fn read_rendition(
    mime: MimeType<'static>,
    max_bytes: usize,
) -> Result<Option<(Vec<u8>, bool)>> {
    let result = tokio::task::spawn_blocking(move || {
        get_contents(ClipboardType::Regular, Seat::Unspecified, mime)
    })
    .await
    .map_err(|e| anyhow::anyhow!("spawn_blocking: {e}"))?;

    let (reader, _mime) = match result {
        Ok(r) => r,
        Err(WlError::NoSeats | WlError::ClipboardEmpty | WlError::NoMimeType) => return Ok(None),
        Err(e) => return Err(e.into()),
    };

    let mut bytes = Vec::new();
    reader
        .take((max_bytes + 1) as u64)
        .read_to_end(&mut bytes)?;
    let oversized = bytes.len() > max_bytes;
    Ok(Some((bytes, oversized)))
}

/// Read a text-family payload (`text/plain` or `text/rtf`) and return a
/// [`ClipboardPayload::Text`] when the content is new and non-empty. Shared by
/// the plain-text and RTF probes; the classifier detects RTF from the content
/// itself (`is_rtf`).
async fn try_text_payload(
    mime: MimeType<'static>,
    last_hash: &mut Option<String>,
) -> Result<Probe> {
    let Some((raw_bytes, oversized)) = read_rendition(mime, MAX_TEXT_BYTES).await? else {
        return Ok(Probe::Absent);
    };

    // Decode lossily: cutting the stream can split a UTF-8 character.
    let raw = String::from_utf8_lossy_owned(raw_bytes);

    let normalized = normalize_line_endings(&raw);
    let (hash, sup_hash) = cliptoo_core::content::hash::sha256_hex_and_prefix(&normalized);

    if last_hash.as_deref() == Some(&hash) {
        return Ok(Probe::Unchanged);
    }
    *last_hash = Some(hash.clone());

    if oversized {
        tracing::warn!("clipboard: text payload over {MAX_TEXT_BYTES} bytes ignored");
        return Ok(Probe::Unchanged);
    }

    if normalized.trim().is_empty() {
        return Ok(Probe::Absent);
    }

    Ok(Probe::Found(ClipboardPayload::Text {
        hash,
        content: normalized,
        sup_hash,
    }))
}

async fn try_text(last_hash: &mut Option<String>) -> Result<Probe> {
    try_text_payload(MimeType::Text, last_hash).await
}

/// Read the raw `text/rtf` payload, if offered. Rich-text producers (e.g.
/// LibreOffice) expose the RTF markup under this MIME type and a plain-text
/// rendition under `text/plain`; polling `text/rtf` first is what lets the
/// classifier record an `Rtf` clip instead of a lossy `Text` one. The payload
/// reuses `ClipboardPayload::Text` — the classifier detects RTF from the
/// content itself (`is_rtf`).
async fn try_rtf(last_hash: &mut Option<String>) -> Result<Probe> {
    try_text_payload(MimeType::Specific("text/rtf"), last_hash).await
}

/// Read the raw `text/html` payload, if offered. Browsers and office suites
/// expose rich text as `text/html` (with or without a `text/rtf` rendition);
/// polling it before `text/plain` lets the classifier record an `Html` clip
/// instead of a lossy `Text` one. The payload reuses
/// `ClipboardPayload::Text` — the classifier detects HTML from the content
/// itself (`is_html`).
async fn try_html(last_hash: &mut Option<String>) -> Result<Probe> {
    try_text_payload(MimeType::Specific("text/html"), last_hash).await
}

async fn try_file_uri_list(last_hash: &mut Option<String>) -> Result<Probe> {
    let Some((raw_bytes, oversized)) =
        read_rendition(MimeType::Specific("text/uri-list"), MAX_URI_LIST_BYTES).await?
    else {
        return Ok(Probe::Absent);
    };

    let raw = String::from_utf8_lossy(&raw_bytes);

    let content = raw
        .lines()
        .filter_map(|line| line.strip_prefix("file://"))
        .map(cliptoo_core::content::percent_decode_path)
        .collect::<Vec<_>>()
        .join("\n");

    if content.is_empty() {
        return Ok(Probe::Absent);
    }

    let (hash, sup_hash) = cliptoo_core::content::hash::sha256_hex_and_prefix(&content);

    if last_hash.as_deref() == Some(&hash) {
        return Ok(Probe::Unchanged);
    }
    *last_hash = Some(hash);

    if oversized {
        tracing::warn!("clipboard: uri-list over {MAX_URI_LIST_BYTES} bytes ignored");
        return Ok(Probe::Unchanged);
    }

    Ok(Probe::Found(ClipboardPayload::FileUri {
        content,
        sup_hash,
    }))
}

/// Probe the image type the clipboard advertises first. Each probe opens its
/// own Wayland transfer, so an app that offers only `image/webp` should not pay
/// for the png/jpeg/bmp attempts ahead of it. The fixed list stays as the
/// fallback for a stale MIME list.
fn image_mimes_in_probe_order(mime_types: Option<&[String]>) -> Vec<&'static str> {
    let advertised =
        |mime: &&str| mime_types.is_some_and(|types| types.iter().any(|t| t.as_str() == *mime));
    let mut ordered = IMAGE_MIME_TYPES.to_vec();
    ordered.sort_by_key(|mime| !advertised(mime));
    ordered
}

async fn try_image(last_hash: &mut Option<String>, mime_types: Option<&[String]>) -> Result<Probe> {
    for &mime_str in &image_mimes_in_probe_order(mime_types) {
        let Some((data, oversized)) =
            read_rendition(MimeType::Specific(mime_str), MAX_IMAGE_BYTES).await?
        else {
            continue;
        };

        if data.is_empty() {
            continue;
        }

        let digest = sha2::Sha256::digest(&data);
        let hash = const_hex::encode(digest);

        if last_hash.as_deref() == Some(&hash) {
            return Ok(Probe::Unchanged);
        }
        *last_hash = Some(hash.clone());

        if oversized {
            tracing::warn!("clipboard: image payload over {MAX_IMAGE_BYTES} bytes ignored");
            return Ok(Probe::Unchanged);
        }

        return Ok(Probe::Found(ClipboardPayload::Image {
            hash,
            data,
            mime: mime_str.to_string(),
        }));
    }

    Ok(Probe::Absent)
}

/// One clipboard representation, in the order the reader probes them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rendition {
    FileUri,
    Rtf,
    Image,
    Html,
    Text,
}

/// Build the probe order for one clipboard generation.
///
/// File copies come first: a file manager exposes the copied path both as
/// text/uri-list and text/plain, and reading plain text first would store a
/// `file_path` clip instead of the real folder/file type. RTF and HTML beat
/// plain text for the same reason (keeping the markup), with HTML skipped when
/// RTF or an image is already the primary rendition. Images precede plain text
/// when advertised so a browser's image URL/alt text does not become a
/// separate clip; `probe_images` gates the multi-MB download. The trailing
/// image probe catches a stale MIME list that omitted an offered image.
fn probe_plan(mime_types: Option<&[String]>, probe_images: bool) -> Vec<Rendition> {
    let offered = |mime: &str| mime_types.is_some_and(|mt| mt.iter().any(|m| m.as_str() == mime));
    let offers_image = IMAGE_MIME_TYPES.iter().any(|mime| offered(mime));
    let offers_rtf = offered("text/rtf");

    let mut plan = vec![Rendition::FileUri, Rendition::Rtf];
    if probe_images && offers_image {
        plan.push(Rendition::Image);
    }
    if !offers_image && !offers_rtf {
        plan.push(Rendition::Html);
    }
    plan.push(Rendition::Text);
    if probe_images && !offers_image {
        plan.push(Rendition::Image);
    }
    plan
}

/// An unchanged non-text rendition means the selection itself is unchanged, so
/// its lower-priority text/plain is accessory and must not be read. Only plain
/// text may fall through (to the stale-MIME image fallback).
fn probe_stops_on_unchanged(rendition: Rendition) -> bool {
    !matches!(rendition, Rendition::Text)
}

pub(super) async fn poll_clipboard(
    hashes: &mut LastHashes,
    mime_types: Option<&[String]>,
    probe_images: bool,
) -> Result<Option<ClipboardPayload>> {
    for rendition in probe_plan(mime_types, probe_images) {
        let probe = match rendition {
            Rendition::FileUri => try_file_uri_list(&mut hashes.file).await?,
            Rendition::Rtf => try_rtf(&mut hashes.rtf).await?,
            Rendition::Image => try_image(&mut hashes.image, mime_types).await?,
            Rendition::Html => try_html(&mut hashes.html).await?,
            Rendition::Text => try_text(&mut hashes.text).await?,
        };
        match probe {
            Probe::Found(payload) => return Ok(Some(payload)),
            Probe::Unchanged if probe_stops_on_unchanged(rendition) => return Ok(None),
            Probe::Unchanged | Probe::Absent => {}
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mimes(entries: &[&str]) -> Vec<String> {
        entries.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn file_and_rich_renditions_are_probed_before_text() {
        assert_eq!(
            probe_plan(Some(&mimes(&["text/plain", "text/uri-list"])), true),
            vec![
                Rendition::FileUri,
                Rendition::Rtf,
                Rendition::Html,
                Rendition::Text,
                Rendition::Image,
            ]
        );
        assert_eq!(
            probe_plan(Some(&mimes(&["text/plain", "text/html", "text/rtf"])), true),
            vec![
                Rendition::FileUri,
                Rendition::Rtf,
                Rendition::Text,
                Rendition::Image,
            ]
        );
    }

    #[test]
    fn image_beats_html_and_text_only_when_probed() {
        let clipboard = mimes(&["text/plain", "text/html", "image/png"]);
        assert_eq!(
            probe_plan(Some(&clipboard), true),
            vec![
                Rendition::FileUri,
                Rendition::Rtf,
                Rendition::Image,
                Rendition::Text,
            ]
        );
        assert_eq!(
            probe_plan(Some(&clipboard), false),
            vec![Rendition::FileUri, Rendition::Rtf, Rendition::Text]
        );
    }

    #[test]
    fn unchanged_non_text_rendition_stops_before_accessory_text() {
        assert!(probe_stops_on_unchanged(Rendition::FileUri));
        assert!(probe_stops_on_unchanged(Rendition::Rtf));
        assert!(probe_stops_on_unchanged(Rendition::Image));
        assert!(probe_stops_on_unchanged(Rendition::Html));
        assert!(!probe_stops_on_unchanged(Rendition::Text));
    }

    #[test]
    fn advertised_image_mime_is_tried_first() {
        let advertised = mimes(&["image/webp"]);
        let order = image_mimes_in_probe_order(Some(&advertised));
        assert_eq!(order[0], "image/webp");
        assert_eq!(order.len(), IMAGE_MIME_TYPES.len());
    }
}
