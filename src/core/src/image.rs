use anyhow::{Context, Result};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::icon;

const THUMB_MAX_DIM: u32 = 36;
pub const HASH_FILENAME_PREFIX_LEN: usize = 16;

/// Largest SVG source file copied into the thumbnail cache. SVG is copied
/// verbatim (Slint renders it), so an unbounded read would put an arbitrarily
/// large file on the UI thread's decode path.
const MAX_SVG_READ_BYTES: u64 = 8 * 1024 * 1024;

/// The 16-char hash prefix used as a cache filename stem. `None` when the hash
/// is empty, shorter than the prefix, or slicing would split a UTF-8 char: such
/// a hash can never have named a real cache file.
pub fn hash_key(hash: &str) -> Option<&str> {
    let end = hash.len().min(HASH_FILENAME_PREFIX_LEN);
    (end > 0 && hash.is_char_boundary(end)).then(|| &hash[..end])
}

/// Preview thumbnails are written at this multiple of the logical preview size:
/// the popup is laid out in logical px but Slint rasterises it at device px, so
/// a 1× preview is upscaled and blurred on a HiDPI display.
pub const PREVIEW_PIXEL_RATIO: u32 = 2;

/// Records the pixel ratio the cached previews were written at, so previews
/// from a build with a different ratio are dropped once. See
/// [`migrate_preview_ratio`].
const PREVIEW_RATIO_MARKER: &str = ".preview_ratio";

/// Canonical list of all image-file extensions.  Single source of truth for
/// `filetype.rs` (DB `ClipType` classification) and `preview.rs` (hover popup
/// `resolved_type`).  Keep this in sync with the two downstream consumers.
pub const IMAGE_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "svg", "avif", "heic", "jxl", "ico", "bmp", "tiff", "tif",
    "psd", "xcf", "raw", "arw", "cr2", "nef", "dng",
];

/// Subset of [`IMAGE_EXTENSIONS`] that the `image` crate + jxl-oxide cannot
/// decode.  These get a placeholder thumbnail instead of failing silently.
const UNDECODABLE_IMAGE_EXTS: &[&str] = &["psd", "xcf", "raw", "arw", "cr2", "nef", "dng"];

/// Resolution at which SVG content is rasterised in `decode_image` when
/// the raw SVG byte stream is pasted (e.g. from a web app).  The file-
/// backed path (`store_both_thumbnails_for_file`) copies SVG files as-is
/// so Slint can render them natively at any size.
const SVG_RENDER_SIZE: u32 = 1024;

/// Fill for `currentColor` when rasterising an SVG source clip into a
/// thumbnail. usvg resolves `currentColor` to black (the SVG initial value),
/// which is invisible against the list's dark row background; a mid-grey is
/// legible on both light and dark themes.
const SVG_CURRENT_COLOR_FALLBACK: &str = "#888888";

/// Bytes to feed the SVG rasteriser for a source clip's thumbnail, or for a
/// cached SVG file (which may already contain `currentColor`). Only the
/// rendering copy substitutes `currentColor`; the stored clip content keeps the
/// original markup so a paste re-offers it unchanged.
pub fn svg_thumbnail_bytes(svg: &str) -> Vec<u8> {
    svg_bytes_with_color_fallback(svg.as_bytes())
}

/// Byte-slice form for cached SVG files read from disk. `currentColor` is
/// resolved to a mid-grey so alpha-mask-style icons stay visible on both light
/// and dark preview backgrounds.
pub fn svg_bytes_with_color_fallback(data: &[u8]) -> Vec<u8> {
    String::from_utf8_lossy(data)
        .replace("currentColor", SVG_CURRENT_COLOR_FALLBACK)
        .into_bytes()
}

// ── Directory layout ──────────────────────────────────────────────────────────
//
// Full-resolution clipboard images are stored as PNG under `images_dir`:
//   `{images_dir}/{hash[..HASH_FILENAME_PREFIX_LEN]}.png`
//
// Thumbnails are stored as WebP under `thumbnails_dir` (a different path):
//   list-cell:  `{thumbnails_dir}/{hash[..HASH_FILENAME_PREFIX_LEN]}.webp`
//   preview:    `{thumbnails_dir}/{hash[..HASH_FILENAME_PREFIX_LEN]}_preview.webp`
//
// The two directories MUST be distinct: `prune_cache` sweeps each dir it is
// handed and deletes hash-named files with no matching row, and a `file_image`
// clip's Content points at the full-res PNG. The clipboard ingest passes
// `images_dir` and `thumbnails_dir` separately (see `image_files_exist`,
// `store_image_from` and `store_both_thumbnails_from`), satisfying this
// invariant.

// ── Decode ────────────────────────────────────────────────────────────────────

/// Decode an image payload (PNG/JPEG/WebP/SVG/JXL) under the decode limits; see
/// [`decode_raster`] and [`decode_vector_or_jxl`].
pub fn decode_image(data: &[u8]) -> Result<image::DynamicImage> {
    if let Some(img) = decode_raster(data) {
        return Ok(img);
    }
    decode_vector_or_jxl(data)
}

/// Largest image side accepted from a clipboard, file or download. A payload
/// under the byte cap can still declare gigapixel dimensions, so these limits
/// are what actually protects the process.
const MAX_DECODE_DIM: u32 = 16_384;
/// Largest decoded buffer accepted, in bytes: 96 MiB, roughly a 24 MP RGBA
/// frame. Anything bigger is refused rather than decoded and then downscaled.
const MAX_DECODE_ALLOC: u64 = 96 * 1024 * 1024;

fn decode_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_DECODE_DIM);
    limits.max_image_height = Some(MAX_DECODE_DIM);
    limits.max_alloc = Some(MAX_DECODE_ALLOC);
    limits
}

/// Largest icon side accepted from a fetched favicon, which is drawn at 32 px.
/// Icon fetches run several at a time and do not take the clipboard's
/// single-decode permit, so this cap is what bounds their memory.
const MAX_ICON_DECODE_DIM: u32 = 1024;
/// Largest decoded icon buffer, in bytes: 8 MiB, four times the cap above.
const MAX_ICON_DECODE_ALLOC: u64 = 8 * 1024 * 1024;

fn icon_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_ICON_DECODE_DIM);
    limits.max_image_height = Some(MAX_ICON_DECODE_DIM);
    limits.max_alloc = Some(MAX_ICON_DECODE_ALLOC);
    limits
}

fn decode_with_limits(data: &[u8], limits: image::Limits) -> Option<image::DynamicImage> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(data))
        .with_guessed_format()
        .ok()?;
    reader.limits(limits);
    reader.decode().ok()
}

/// Decode a raster image (PNG/JPEG/WebP/...) under the limits above. Returns
/// `None` for an undecodable image or one over them, so a decompression bomb
/// cannot allocate its declared dimensions.
pub fn decode_raster(data: &[u8]) -> Option<image::DynamicImage> {
    decode_with_limits(data, decode_limits())
}

/// Decode a fetched favicon under [`icon_limits`]. `None` for an undecodable
/// icon or one far larger than any icon needs to be.
pub fn decode_icon(data: &[u8]) -> Option<image::DynamicImage> {
    decode_with_limits(data, icon_limits())
}

fn decode_vector_or_jxl(data: &[u8]) -> Result<image::DynamicImage> {
    // SVG rasterization via resvg/usvg/tiny-skia
    if let Ok((rgba, w, h)) = icon::rasterize_svg(data, SVG_RENDER_SIZE)
        && let Some(img) = image::RgbaImage::from_raw(w, h, rgba)
    {
        return Ok(image::DynamicImage::ImageRgba8(img));
    }
    // JXL via jxl-oxide
    let jxl = jxl_oxide::JxlImage::builder()
        .read(std::io::Cursor::new(data))
        .map_err(|e| anyhow::anyhow!("jxl-oxide decode: {e}"))?;
    // The renderer produces an f32 buffer (16 bytes per RGBA pixel), four times
    // the u8 RGBA budget, so check the declared size before rendering: a small
    // JXL file can declare a huge canvas, and the raster limits in
    // `decode_limits` never see it.
    let (declared_w, declared_h) = (jxl.width(), jxl.height());
    let render_bytes = u64::from(declared_w)
        .saturating_mul(u64::from(declared_h))
        .saturating_mul(16);
    if declared_w > MAX_DECODE_DIM || declared_h > MAX_DECODE_DIM || render_bytes > MAX_DECODE_ALLOC
    {
        return Err(anyhow::anyhow!(
            "jxl image {declared_w}x{declared_h} exceeds decode limits"
        ));
    }
    let render = jxl
        .render_frame(0)
        .map_err(|e| anyhow::anyhow!("jxl render: {e}"))?;
    let fb = render.image_all_channels();
    let w = fb.width() as u32;
    let h = fb.height() as u32;
    let c = fb.channels();
    let raw: Vec<u8> = fb
        .buf()
        .iter()
        .map(|&v| (v.clamp(0.0, 1.0) * 255.0).round() as u8)
        .collect();
    let rgba = match c {
        0..=2 => return Err(anyhow::anyhow!("unsupported JXL channel count {c}")),
        3 => {
            let mut buf = Vec::with_capacity((w * h * 4) as usize);
            for ch in raw.chunks(3) {
                buf.extend_from_slice(&[ch[0], ch[1], ch[2], 255]);
            }
            image::RgbaImage::from_raw(w, h, buf).context("jxl rgba")?
        }
        4 => image::RgbaImage::from_raw(w, h, raw).context("jxl rgba")?,
        _ => return Err(anyhow::anyhow!("unsupported JXL channel count {c}")),
    };
    Ok(image::DynamicImage::ImageRgba8(rgba))
}

/// Downscale `img` to fit `max_dim`×`max_dim`, preserving aspect ratio. Returns
/// an unchanged copy when it already fits.
pub fn resize_to(img: &image::DynamicImage, max_dim: u32) -> image::DynamicImage {
    let (w, h) = (img.width(), img.height());
    if w.max(h) <= max_dim {
        return img.clone();
    }
    // Aspect-preserving downscale that fits within max_dim × max_dim. Lanczos3
    // rather than `thumbnail`'s triangle filter: the preview is drawn at device
    // pixels, where a cheap filter shows as soft text and edges.
    img.resize(max_dim, max_dim, image::imageops::FilterType::Lanczos3)
}

/// Decode an image file without reading it into memory first. Raster formats
/// stream under [`decode_limits`]; SVG/JXL have no streaming reader here and
/// fall back to a capped read. A multi-gigabyte file must never be slurped
/// whole just to make a thumbnail.
fn decode_image_file(path: &Path) -> Result<image::DynamicImage> {
    if let Ok(file) = image::ImageReader::open(path)
        && let Ok(mut reader) = file.with_guessed_format()
    {
        reader.limits(decode_limits());
        if let Ok(img) = reader.decode() {
            return Ok(img);
        }
    }
    decode_image(&read_capped(path, MAX_DECODE_ALLOC)?)
}

fn read_capped(path: &Path, cap: u64) -> Result<Vec<u8>> {
    let len = std::fs::metadata(path)?.len();
    if len > cap {
        anyhow::bail!("file too large for preview: {len} bytes");
    }
    Ok(std::fs::read(path)?)
}

/// Intrinsic pixel dimensions of an image file without decoding its pixels:
/// raster formats read just the header, SVG parses the viewport size and JXL
/// reads the codestream header.
pub fn image_file_dimensions(path: &Path) -> Option<(u32, u32)> {
    if let Ok((w, h)) = image::image_dimensions(path)
        && w > 0
        && h > 0
    {
        return Some((w, h));
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("svg") => {
            let data = read_capped(path, MAX_SVG_READ_BYTES).ok()?;
            let tree = resvg::usvg::Tree::from_data(
                &data,
                &resvg::usvg::Options::default(),
                &resvg::usvg::Resolvers::default(),
            )
            .ok()?;
            let size = tree.size();
            let w = size.width().round() as u32;
            let h = size.height().round() as u32;
            (w > 0 && h > 0).then_some((w, h))
        }
        Some("jxl") => {
            let jxl = jxl_oxide::JxlImage::builder().open(path).ok()?;
            let (w, h) = (jxl.width(), jxl.height());
            (w > 0 && h > 0).then_some((w, h))
        }
        _ => None,
    }
}

/// Write `path` through a temp file and a rename. A crash or a full disk must
/// not leave a truncated file at the final name, because every caller treats
/// "file exists" as "file is valid".
fn write_via_temp(path: &Path, write: impl FnOnce(&mut std::fs::File) -> Result<()>) -> Result<()> {
    let tmp = path.with_extension("tmp");
    let written = std::fs::File::create(&tmp)
        .map_err(Into::into)
        .and_then(|mut file| write(&mut file));
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    std::fs::rename(&tmp, path).with_context(|| format!("rename {tmp:?} to {path:?}"))
}

pub fn save_atomic(
    img: &image::DynamicImage,
    path: &Path,
    format: image::ImageFormat,
) -> Result<()> {
    write_via_temp(path, |file| img.write_to(file, format).map_err(Into::into))
}

// ── Full-resolution store (PNG, images_dir) ───────────────────────────────────

/// Refresh a reused cache file's mtime so maintenance's recent-file guard
/// treats the capture that is about to insert its row as in flight.
fn touch_modified(path: &Path) {
    if let Ok(file) = std::fs::OpenOptions::new().write(true).open(path) {
        let _ = file.set_modified(std::time::SystemTime::now());
    }
}

/// Path of the full-resolution clipboard image for `hash` under `dir`.
fn image_path(dir: &Path, hash: &str) -> Result<PathBuf> {
    let key = hash_key(hash).context("invalid content hash")?;
    Ok(dir.join(format!("{key}.png")))
}

/// True when the full-resolution image and both thumbnails for `hash` are
/// already on disk, so an ingest can skip decoding a duplicate copy. Reused
/// files are touched so a concurrent prune sees them as recent.
pub fn image_files_exist(images_dir: &Path, thumbnails_dir: &Path, hash: &str) -> Result<bool> {
    let image_path = image_path(images_dir, hash)?;
    if !image_path.exists() {
        return Ok(false);
    }
    let (thumb_path, preview_path) = thumbnail_paths(thumbnails_dir, hash)?;
    if !(thumb_path.exists() && preview_path.exists()) {
        return Ok(false);
    }
    touch_modified(&image_path);
    touch_modified(&thumb_path);
    touch_modified(&preview_path);
    Ok(true)
}

/// Store an already-decoded clipboard image as PNG, keyed by content-hash
/// prefix. Skips a file that already exists, so a re-copy writes nothing, but
/// refreshes its mtime for the cache-prune guard.
pub fn store_image_from(dir: &Path, hash: &str, img: &image::DynamicImage) -> Result<PathBuf> {
    let path = image_path(dir, hash)?;
    if path.exists() {
        touch_modified(&path);
    } else {
        save_atomic(img, &path, image::ImageFormat::Png)?;
    }
    Ok(path)
}

// ── Thumbnail store (WebP, thumbnails_dir) ────────────────────────────────────

/// Write the list-cell and preview thumbnails as WebP, skipping any file that
/// already exists. `render(dim)` produces the image for a given target
/// dimension and is only called for sizes that actually get written.
fn write_thumbnails_pair(
    thumb_path: &Path,
    preview_path: &Path,
    thumb_dim: u32,
    preview_dim: u32,
    render: impl Fn(u32) -> image::DynamicImage,
) -> Result<()> {
    if thumb_path.exists() {
        touch_modified(thumb_path);
    } else {
        let img = render(thumb_dim);
        save_atomic(&img, thumb_path, image::ImageFormat::WebP)?;
    }
    if preview_path.exists() {
        touch_modified(preview_path);
    } else {
        let img = render(preview_dim.saturating_mul(PREVIEW_PIXEL_RATIO));
        save_atomic(&img, preview_path, image::ImageFormat::WebP)?;
    }
    Ok(())
}

/// Write both thumbnails from one already-decoded image.
fn write_thumbnails_from(
    thumb_path: &Path,
    preview_path: &Path,
    img: &image::DynamicImage,
    preview_max_dim: u32,
) -> Result<()> {
    write_thumbnails_pair(
        thumb_path,
        preview_path,
        THUMB_MAX_DIM,
        preview_max_dim,
        |dim| resize_to(img, dim),
    )
}

/// Write the generic gradient placeholder as both thumbnails.
fn write_placeholder_pair(
    thumb_path: &Path,
    preview_path: &Path,
    preview_max_dim: u32,
) -> Result<()> {
    write_thumbnails_pair(
        thumb_path,
        preview_path,
        THUMB_MAX_DIM,
        preview_max_dim,
        make_placeholder,
    )
}

/// The list-cell and preview thumbnail paths for `hash` under `dir`.
fn thumbnail_paths(dir: &Path, hash: &str) -> Result<(PathBuf, PathBuf)> {
    let key = hash_key(hash).context("invalid content hash")?;
    Ok((
        dir.join(format!("{key}.webp")),
        dir.join(format!("{key}_preview.webp")),
    ))
}

/// Decode once and write both list-cell (36px) and preview thumbnails
/// as WebP to `thumbnails_dir`. This is the sole thumbnail write path.
///
/// `preview_max_dim` is the logical max dimension for the preview image; pass
/// `settings.hover_image_preview_size` (default 300) here. The stored preview
/// is [`PREVIEW_PIXEL_RATIO`]× that, in device pixels.
pub fn store_both_thumbnails(
    dir: &Path,
    hash: &str,
    data: &[u8],
    preview_max_dim: u32,
) -> Result<()> {
    let (thumb_path, preview_path) = thumbnail_paths(dir, hash)?;
    // Skip decoding entirely when both files already exist.
    if thumb_path.exists() && preview_path.exists() {
        touch_modified(&thumb_path);
        touch_modified(&preview_path);
        return Ok(());
    }
    let img = decode_image(data)?;
    write_thumbnails_from(&thumb_path, &preview_path, &img, preview_max_dim)
}

/// As [`store_both_thumbnails`], from an image the caller already decoded.
pub fn store_both_thumbnails_from(
    dir: &Path,
    hash: &str,
    img: &image::DynamicImage,
    preview_max_dim: u32,
) -> Result<()> {
    let (thumb_path, preview_path) = thumbnail_paths(dir, hash)?;
    if thumb_path.exists() && preview_path.exists() {
        touch_modified(&thumb_path);
        touch_modified(&preview_path);
        return Ok(());
    }
    write_thumbnails_from(&thumb_path, &preview_path, img, preview_max_dim)
}

/// Drop cached preview thumbnails written at a different [`PREVIEW_PIXEL_RATIO`]
/// so the next hover regenerates them sharp (a 1× preview is blurred on HiDPI).
/// Resolution-independent SVG previews and the 36px list-cell thumbnails are
/// kept. Runs once per ratio change; the marker makes later starts a no-op.
pub fn migrate_preview_ratio(thumbnails_dir: &Path) {
    let marker = thumbnails_dir.join(PREVIEW_RATIO_MARKER);
    let ratio = PREVIEW_PIXEL_RATIO.to_string();
    if std::fs::read_to_string(&marker).unwrap_or_default().trim() == ratio {
        return;
    }
    if let Ok(entries) = std::fs::read_dir(thumbnails_dir) {
        for entry in entries.filter_map(|e| e.ok()) {
            if entry
                .file_name()
                .to_string_lossy()
                .ends_with("_preview.webp")
                && let Err(e) = std::fs::remove_file(entry.path())
            {
                tracing::warn!("migrate_preview_ratio: {:?}: {e}", entry.path());
            }
        }
    }
    if let Err(e) = std::fs::write(&marker, ratio) {
        tracing::warn!("migrate_preview_ratio: {marker:?}: {e}");
    }
}

/// One-time cleanup: drop cached placeholder webp files written for clips whose
/// format just gained decode support, so the list and preview regenerate them.
pub fn evict_placeholder_caches(thumbnails_dir: &Path, hashes: &[String]) {
    const MARKER: &str = ".decodable_formats";
    const VERSION: &str = "avif-tiff";
    let marker = thumbnails_dir.join(MARKER);
    if std::fs::read_to_string(&marker).unwrap_or_default().trim() == VERSION {
        return;
    }
    for hash in hashes {
        let Some(key) = hash_key(hash) else {
            continue;
        };
        for suffix in [".webp", "_preview.webp"] {
            let path = thumbnails_dir.join(format!("{key}{suffix}"));
            if let Err(e) = std::fs::remove_file(&path)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!("evict_placeholder_caches: {path:?}: {e}");
            }
        }
    }
    if let Err(e) = std::fs::write(&marker, VERSION) {
        tracing::warn!("evict_placeholder_caches: {marker:?}: {e}");
    }
}

// ── Placeholder thumbnail ────────────────────────────────────────────────────
//
// Formats like PSD, XCF, and camera raw are classified as FileImage but cannot
// be decoded.  Rather than failing silently, we write a gentle gradient
// placeholder so the list cell and preview popup always have something to show.

fn make_placeholder(size: u32) -> image::DynamicImage {
    let mut img = image::RgbaImage::new(size, size);
    for y in 0..size {
        for x in 0..size {
            let v = (x as f64 / size as f64 * 30.0 + y as f64 / size as f64 * 20.0) as u8;
            img.put_pixel(
                x,
                y,
                image::Rgba([
                    160u8.saturating_add(v),
                    170u8.saturating_add(v),
                    185u8.saturating_add(v),
                    255,
                ]),
            );
        }
    }
    image::DynamicImage::ImageRgba8(img)
}

// ── File-aware thumbnail store ───────────────────────────────────────────────

/// Write thumbnails for a `FileImage` clip backed by an on-disk file.
///
/// * **SVG** – a valid file is copied to `{hash}.svg` /
///   `{hash}_preview.svg` with `currentColor` replaced by a mid-grey so
///   alpha-mask icons remain visible on dark and light backgrounds; Slint then
///   loads them natively. An invalid or empty SVG falls back to the
///   placeholder, like the undecodable formats below.
/// * **PSD, XCF, RAW, …** – a generic gradient placeholder is written as WebP
///   since the `image` crate cannot decode these.
/// * **All other formats** – decoded and written as WebP (same as
///   [`store_both_thumbnails`]).
pub fn store_both_thumbnails_for_file(
    dir: &Path,
    hash: &str,
    file_path: &Path,
    preview_max_dim: u32,
) -> Result<()> {
    let prefix = hash_key(hash).context("invalid content hash")?;

    let thumb_webp = dir.join(format!("{prefix}.webp"));
    let thumb_svg = dir.join(format!("{prefix}.svg"));
    let preview_webp = dir.join(format!("{prefix}_preview.webp"));
    let preview_svg = dir.join(format!("{prefix}_preview.svg"));

    let ext = file_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase());

    match ext.as_deref() {
        Some("svg") => {
            // Copy a valid SVG verbatim so Slint renders it natively (crisp at
            // any size). A 0-byte or malformed file (e.g. an empty placeholder
            // committed by mistake) must not be cached: Slint would later fail
            // to load it with "document does not have a root node". Fall back
            // to the placeholder used for undecodable formats and drop any
            // stale invalid SVG pair so it can't shadow the placeholder.
            let Ok(data) = read_capped(file_path, MAX_SVG_READ_BYTES) else {
                return write_placeholder_pair(&thumb_webp, &preview_webp, preview_max_dim);
            };
            if !icon::svg_is_valid(&data) {
                let _ = std::fs::remove_file(&thumb_svg);
                let _ = std::fs::remove_file(&preview_svg);
                return write_placeholder_pair(&thumb_webp, &preview_webp, preview_max_dim);
            }
            let render_data = svg_bytes_with_color_fallback(&data);
            if thumb_svg.exists() {
                touch_modified(&thumb_svg);
            } else {
                write_via_temp(&thumb_svg, |file| {
                    file.write_all(&render_data).map_err(Into::into)
                })?;
            }
            if preview_svg.exists() {
                touch_modified(&preview_svg);
            } else {
                write_via_temp(&preview_svg, |file| {
                    file.write_all(&render_data).map_err(Into::into)
                })?;
            }
            Ok(())
        }
        Some(e) if UNDECODABLE_IMAGE_EXTS.contains(&e) => {
            write_placeholder_pair(&thumb_webp, &preview_webp, preview_max_dim)
        }
        _ => {
            if thumb_webp.exists() && preview_webp.exists() {
                touch_modified(&thumb_webp);
                touch_modified(&preview_webp);
                return Ok(());
            }
            let img = decode_image_file(file_path)?;
            write_thumbnails_from(&thumb_webp, &preview_webp, &img, preview_max_dim)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("cliptoo_image_{}_{label}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn png_bytes(w: u32, h: u32) -> Vec<u8> {
        let mut out = std::io::Cursor::new(Vec::new());
        image::RgbImage::from_pixel(w, h, image::Rgb([10, 40, 90]))
            .write_to(&mut out, image::ImageFormat::Png)
            .unwrap();
        out.into_inner()
    }

    #[test]
    fn decode_limits_reject_oversized_images() {
        // Garbage decodes to nothing rather than panicking.
        assert!(decode_raster(b"not an image").is_none());
        let png = png_bytes(2, 2);
        assert!(decode_raster(&png).is_some());
        // The guards that stop a decompression bomb must stay in place.
        let limits = decode_limits();
        assert_eq!(limits.max_image_width, Some(MAX_DECODE_DIM));
        assert_eq!(limits.max_image_height, Some(MAX_DECODE_DIM));
        assert_eq!(limits.max_alloc, Some(MAX_DECODE_ALLOC));
    }

    #[test]
    fn decode_icon_uses_the_tighter_icon_limits() {
        // Icon fetches run several at a time without the decode permit, so the
        // per-icon cap is what bounds their memory.
        let limits = icon_limits();
        assert_eq!(limits.max_image_width, Some(MAX_ICON_DECODE_DIM));
        assert_eq!(limits.max_image_height, Some(MAX_ICON_DECODE_DIM));
        assert_eq!(limits.max_alloc, Some(MAX_ICON_DECODE_ALLOC));
        assert!(decode_icon(&png_bytes(32, 32)).is_some());
        assert!(decode_icon(b"not an image").is_none());
    }

    #[test]
    fn preview_thumbnail_is_stored_at_the_device_pixel_ratio() {
        let dir = temp_dir("ratio");
        let data = png_bytes(1200, 600);
        let hash = "0123456789abcdef0123";
        store_both_thumbnails(&dir, hash, &data, 300).unwrap();

        let preview = dir.join(format!(
            "{}_preview.webp",
            &hash[..HASH_FILENAME_PREFIX_LEN]
        ));
        let (pw, ph) = image::image_dimensions(&preview).unwrap();
        assert_eq!(pw.max(ph), 300 * PREVIEW_PIXEL_RATIO, "preview: {pw}x{ph}");

        let thumb = dir.join(format!("{}.webp", &hash[..HASH_FILENAME_PREFIX_LEN]));
        let (tw, th) = image::image_dimensions(&thumb).unwrap();
        assert!(tw.max(th) <= THUMB_MAX_DIM, "thumb: {tw}x{th}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn migrate_ratio_drops_stale_previews_once() {
        let dir = temp_dir("migrate");
        let thumb = dir.join("0123456789abcdef.webp");
        let stale = dir.join("0123456789abcdef_preview.webp");
        let svg = dir.join("0123456789abcdef_preview.svg");
        std::fs::write(&thumb, b"x").unwrap();
        std::fs::write(&stale, b"x").unwrap();
        std::fs::write(&svg, b"x").unwrap();

        migrate_preview_ratio(&dir);
        assert!(!stale.exists(), "stale preview must be dropped");
        assert!(thumb.exists(), "list-cell thumbnail must survive");
        assert!(svg.exists(), "SVG preview is resolution-independent");

        // Second start is a no-op: previews written since must survive.
        let fresh = dir.join("fedcba9876543210_preview.webp");
        std::fs::write(&fresh, b"y").unwrap();
        migrate_preview_ratio(&dir);
        assert!(fresh.exists(), "fresh preview must survive a restart");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn hash_key_truncates_to_prefix() {
        assert_eq!(hash_key("abcdef1234567890xyz"), Some("abcdef1234567890"));
    }

    #[test]
    fn hash_key_shorter_hash_stays_whole() {
        assert_eq!(hash_key("abc"), Some("abc"));
    }

    #[test]
    fn hash_key_exact_prefix_is_boundary() {
        assert_eq!(hash_key("abcdef1234567890"), Some("abcdef1234567890"));
    }

    #[test]
    fn hash_key_rejects_empty_and_split_hashes() {
        assert_eq!(hash_key(""), None);
        // 15 ASCII bytes followed by a 2-byte char: byte 16 splits it.
        let split = "abcdefghijklmno\u{00e9}";
        assert_eq!(split.len(), 17);
        assert_eq!(hash_key(split), None);
    }

    #[test]
    fn stores_reject_a_hash_that_cannot_name_a_cache_file() {
        let dir = temp_dir("short_hash");
        let split = "abcdefghijklmno\u{00e9}";
        assert!(store_both_thumbnails(&dir, split, &png_bytes(2, 2), 300).is_err());
        let img = decode_image(&png_bytes(2, 2)).unwrap();
        assert!(store_image_from(&dir, "", &img).is_err());
        assert!(store_both_thumbnails_from(&dir, split, &img, 300).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn image_files_exist_reports_both_stores() {
        let dir = temp_dir("exists");
        let hash = "0123456789abcdef0123";
        let img = decode_image(&png_bytes(2, 2)).unwrap();
        assert!(!image_files_exist(&dir, &dir, hash).unwrap());
        store_image_from(&dir, hash, &img).unwrap();
        assert!(
            !image_files_exist(&dir, &dir, hash).unwrap(),
            "thumbnails still missing"
        );
        store_both_thumbnails_from(&dir, hash, &img, 300).unwrap();
        assert!(image_files_exist(&dir, &dir, hash).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reusing_stored_images_refreshes_mtime() {
        let root = temp_dir("reuse");
        let images = root.join("images");
        let thumbs = root.join("thumbs");
        std::fs::create_dir_all(&images).unwrap();
        std::fs::create_dir_all(&thumbs).unwrap();
        let hash = "0123456789abcdef0123";
        let key = hash_key(hash).unwrap();
        let img = decode_image(&png_bytes(2, 2)).unwrap();
        store_image_from(&images, hash, &img).unwrap();
        store_both_thumbnails_from(&thumbs, hash, &img, 300).unwrap();
        let paths = [
            images.join(format!("{key}.png")),
            thumbs.join(format!("{key}.webp")),
            thumbs.join(format!("{key}_preview.webp")),
        ];
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(3600);
        for path in &paths {
            let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
            file.set_times(std::fs::FileTimes::new().set_modified(old))
                .unwrap();
        }

        assert!(image_files_exist(&images, &thumbs, hash).unwrap());
        for path in &paths {
            let modified = std::fs::metadata(path).unwrap().modified().unwrap();
            assert!(modified > old, "reused {path:?} must look recent");
        }
        std::fs::remove_dir_all(&root).unwrap();
    }
}
