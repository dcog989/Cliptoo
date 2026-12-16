use std::io::Read;
use std::path::{Path, PathBuf};

use cliptoo_core::url::{extract_domain, url_cache_key};

use super::html::{
    MAX_FAVICON_CANDIDATES, find_dark_favicon_candidates, page_title, root_favicon_url,
    site_favicon_hrefs,
};
use super::http::{download_bytes, http_client, is_fetchable_url};

/// Cached icons are drawn at ~16 logical px; 32 keeps them sharp on HiDPI and
/// stops a site's 512px icon from holding a 1 MiB RGBA buffer in the LRU.
const FAVICON_MAX_DIM: u32 = 32;

/// Cache-file suffixes for the two theme variants. Light and dark favicons
/// are cached side-by-side (`{key}.webp` vs `{key}.dark.webp`) so
/// switching themes never evicts the other variant.
pub const FAVICON_LIGHT_SUFFIX: &str = ".webp";
pub const FAVICON_DARK_SUFFIX: &str = ".dark.webp";

/// The cache filename for a favicon cache key under the given theme.
pub fn favicon_file_name(key: &str, dark: bool) -> String {
    if dark {
        format!("{key}{FAVICON_DARK_SUFFIX}")
    } else {
        format!("{key}{FAVICON_LIGHT_SUFFIX}")
    }
}

/// Shared icon store inside the favicon cache, named by the icon's own URL.
/// A page's cache file is hardlinked to its icon here, so pages that declare
/// the same icon share one download and one copy of the bytes.
const ICON_STORE_DIR: &str = ".icons";

fn icon_store_path(fav_dir: &Path, icon_url: &str) -> Option<PathBuf> {
    let key = url_cache_key(icon_url)?;
    Some(
        fav_dir
            .join(ICON_STORE_DIR)
            .join(favicon_file_name(&key, false)),
    )
}

/// Put `icon_url`'s icon in this page's cache slot. A store hit skips the
/// request entirely: another page on this or any other host already fetched
/// the same icon URL.
async fn fetch_icon(
    client: &reqwest::Client,
    icon_url: &str,
    fav_dir: &Path,
    fav_path: &Path,
) -> bool {
    let Some(store_path) = icon_store_path(fav_dir, icon_url) else {
        return false;
    };
    if cached_favicon(&store_path).is_some() {
        return link_icon(&store_path, fav_path);
    }
    let Some(bytes) = download_bytes(client, icon_url).await else {
        return false;
    };
    save_favicon(&store_path, &bytes) && link_icon(&store_path, fav_path)
}

/// Make this page's cache file share the stored icon's bytes. The cache is a
/// plain directory, so a filesystem without hardlinks only pays a copy.
fn link_icon(store_path: &Path, fav_path: &Path) -> bool {
    let _ = std::fs::remove_file(fav_path);
    let linked = std::fs::hard_link(store_path, fav_path)
        .or_else(|_| std::fs::copy(store_path, fav_path).map(|_| ()))
        .is_ok();
    if linked {
        // A hard link shares the store entry's old mtime; refresh it so the
        // maintenance recent-file guard keeps this new page entry.
        if let Ok(file) = std::fs::OpenOptions::new().write(true).open(fav_path) {
            let _ = file.set_modified(std::time::SystemTime::now());
        }
    }
    linked
}

/// Fetch a link's favicon, honouring the active theme. In dark mode the
/// site's own `prefers-color-scheme: dark` favicon is used when one is
/// declared (matching what a browser tab would show), falling back to the
/// DuckDuckGo icon so sites without a dark variant still get a cached icon.
/// Icons are stored once per icon URL and hardlinked into the page's cache
/// file, so pages that declare the same icon share one download.
pub async fn fetch_favicon(url: &str, fav_dir: &Path, dark: bool) -> Option<PathBuf> {
    if !super::fetch_enabled() {
        return None;
    }
    let key = url_cache_key(url)?;
    let fav_path = fav_dir.join(favicon_file_name(&key, dark));
    if let Some(path) = cached_favicon(&fav_path) {
        return Some(path);
    }
    let client = http_client()?;
    // The page is fetched at most once per call; its own icon declarations are
    // all read from this one response.
    let html = fetch_page(client, url).await;
    // The page download already carries the title; keep it so a later hover
    // does not fetch the same page again just for the title.
    if let Some(title) = html.as_deref().and_then(page_title) {
        cache_page_title(url, &title, fav_dir);
    }
    store_favicon(client, url, fav_dir, &fav_path, dark, html.as_deref()).await
}

/// Fetch a link's page title and favicon from a single page download. Both
/// live in the same HTML, so this is what keeps one hover from downloading the
/// same page two or three times.
pub async fn fetch_link_meta(
    url: &str,
    fav_dir: &Path,
    dark: bool,
) -> (Option<String>, Option<PathBuf>) {
    let Some(client) = http_client() else {
        return (None, None);
    };
    let html = fetch_page(client, url).await;
    let title = html.as_deref().and_then(page_title);
    let favicon = if !super::fetch_enabled() {
        None
    } else {
        match url_cache_key(url) {
            Some(key) => {
                let fav_path = fav_dir.join(favicon_file_name(&key, dark));
                match cached_favicon(&fav_path) {
                    Some(path) => Some(path),
                    None => {
                        store_favicon(client, url, fav_dir, &fav_path, dark, html.as_deref()).await
                    }
                }
            }
            None => None,
        }
    };
    (title, favicon)
}

/// The cached favicon, when the file still starts with a WebP header. A
/// truncated or foreign file is removed so the next fetch replaces it. The
/// header check avoids decoding the whole icon just to validate it.
fn cached_favicon(fav_path: &Path) -> Option<PathBuf> {
    let mut header = [0u8; 12];
    let mut file = std::fs::File::open(fav_path).ok()?;
    if file.read_exact(&mut header).is_ok() && &header[..4] == b"RIFF" && &header[8..] == b"WEBP" {
        return Some(fav_path.to_path_buf());
    }
    let _ = std::fs::remove_file(fav_path);
    None
}

/// Write the best available icon: the site's dark variant, its normal icon,
/// then the conventional root icon, then the DuckDuckGo proxy.
async fn store_favicon(
    client: &reqwest::Client,
    url: &str,
    fav_dir: &Path,
    fav_path: &Path,
    dark: bool,
    html: Option<&str>,
) -> Option<PathBuf> {
    // The local/LAN ban covers the whole fetch, including the root-icon and
    // DuckDuckGo fallbacks: otherwise a private hostname would still be sent
    // to the public icon proxy.
    if !super::fetch_enabled() || !is_fetchable_url(url) {
        return None;
    }
    let mut fetched = false;
    let mut budget = MAX_FAVICON_CANDIDATES;
    if let Some(html) = html {
        if dark {
            let (ok, used) = fetch_dark_favicon(client, url, fav_dir, fav_path, html, budget).await;
            budget = budget.saturating_sub(used);
            fetched = ok;
        }
        if !fetched
            && budget > 0
            && fetch_site_favicon(client, url, fav_dir, fav_path, html, budget).await
        {
            fetched = true;
        }
    }
    // The conventional root icon costs one request and is the same path a
    // browser falls back to; sites behind a bot filter that 404s their HTML
    // (crates.io), and pages that declare no icon, still serve it.
    if !fetched
        && let Some(root) = root_favicon_url(url)
        && fetch_icon(client, &root, fav_dir, fav_path).await
    {
        fetched = true;
    }
    if !fetched {
        let domain = extract_domain(url)?;
        let fallback_url = format!("https://icons.duckduckgo.com/ip3/{domain}.ico");
        fetched = fetch_icon(client, &fallback_url, fav_dir, fav_path).await;
    }
    if !fetched {
        return None;
    }
    Some(fav_path.to_path_buf())
}

/// Download a page for its title and icon declarations. Local and private
/// addresses are refused: a copied link can point at the user's own machine.
async fn fetch_page(client: &reqwest::Client, url: &str) -> Option<String> {
    let bytes = download_bytes(client, url).await?;
    Some(String::from_utf8_lossy_owned(bytes))
}

/// Pick the dark-mode favicon out of the page's `<link>` declarations and
/// `-dark` siblings, saving the first candidate that decodes as an icon. A
/// soft-404 that answers 200 with HTML must not stop the probe chain.
async fn fetch_dark_favicon(
    client: &reqwest::Client,
    base_url: &str,
    fav_dir: &Path,
    fav_path: &Path,
    html: &str,
    max_attempts: usize,
) -> (bool, usize) {
    let (direct, probes) = find_dark_favicon_candidates(html, base_url);
    let mut tried = 0;
    for url in direct.into_iter().chain(probes).take(max_attempts) {
        tried += 1;
        if fetch_icon(client, &url, fav_dir, fav_path).await {
            return (true, tried);
        }
    }
    (false, tried)
}

/// Fetch the site's own declared favicon — any `rel="icon"` link, not gated on
/// a dark-mode `media` query. Runs after the dark-variant probe so a dark icon
/// is preferred in dark themes, but a site that only ships a normal icon still
/// gets its favicon instead of falling through to the DuckDuckGo proxy (which
/// 404s for many smaller sites).
async fn fetch_site_favicon(
    client: &reqwest::Client,
    base_url: &str,
    fav_dir: &Path,
    fav_path: &Path,
    html: &str,
    max_attempts: usize,
) -> bool {
    // The spec's default icon is the last `rel="icon"` without a `sizes`
    // attribute; try from the end so an overriding declaration wins, then work
    // backwards through the rest.
    for url in site_favicon_hrefs(html, base_url)
        .into_iter()
        .rev()
        .take(max_attempts)
    {
        if fetch_icon(client, &url, fav_dir, fav_path).await {
            return true;
        }
    }
    false
}

/// Persist favicon `bytes` to `fav_path` as WebP, downscaled to
/// [`FAVICON_MAX_DIM`]. Bitmap formats go through the `image` crate; SVG is
/// rasterized with resvg first. Written through a temp file so a crash cannot
/// leave a truncated icon that later calls treat as cached.
fn save_favicon(fav_path: &Path, bytes: &[u8]) -> bool {
    if let Some(parent) = fav_path.parent()
        && std::fs::create_dir_all(parent).is_err()
    {
        return false;
    }
    if let Some(img) = cliptoo_core::image::decode_icon(bytes) {
        let icon = cliptoo_core::image::resize_to(&img, FAVICON_MAX_DIM);
        return cliptoo_core::image::save_atomic(&icon, fav_path, image::ImageFormat::WebP).is_ok();
    }
    if looks_like_svg(bytes)
        && let Ok((rgba, w, h)) = cliptoo_core::icon::rasterize_svg(bytes, FAVICON_MAX_DIM)
    {
        // resvg produces premultiplied alpha; convert to straight alpha so
        // the saved WebP renders without halo artifacts.
        let mut straight = rgba;
        for px in straight.chunks_mut(4) {
            let a = px[3] as u32;
            if a > 0 && a < 255 {
                px[0] = ((px[0] as u32 * 255) / a) as u8;
                px[1] = ((px[1] as u32 * 255) / a) as u8;
                px[2] = ((px[2] as u32 * 255) / a) as u8;
            }
        }
        return image::RgbaImage::from_raw(w, h, straight).is_some_and(|img| {
            let icon = image::DynamicImage::ImageRgba8(img);
            cliptoo_core::image::save_atomic(&icon, fav_path, image::ImageFormat::WebP).is_ok()
        });
    }
    false
}

fn looks_like_svg(bytes: &[u8]) -> bool {
    std::str::from_utf8(bytes)
        .ok()
        .map(str::trim_start)
        .is_some_and(|s| s.starts_with("<svg") || s.starts_with("<?xml"))
}

/// Title cache file for one page, keyed by [`url_cache_key`].
fn title_cache_path(url: &str, fav_dir: &Path) -> Option<PathBuf> {
    Some(fav_dir.join(format!("{}.title", url_cache_key(url)?)))
}

pub fn load_cached_page_title(url: &str, fav_dir: &Path) -> Option<String> {
    let path = title_cache_path(url, fav_dir)?;
    std::fs::read_to_string(&path).ok()
}

pub fn cache_page_title(url: &str, title: &str, fav_dir: &Path) {
    let Some(path) = title_cache_path(url, fav_dir) else {
        return;
    };
    let _ = std::fs::write(&path, title);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_are_cached_per_url_not_per_domain() {
        let dir = Path::new("/tmp/cliptoo-titles");
        let first = title_cache_path("https://github.com/a", dir).unwrap();
        let second = title_cache_path("https://github.com/b", dir).unwrap();
        assert_ne!(first, second);
        assert_eq!(
            first,
            title_cache_path("https://github.com/a", dir).unwrap()
        );
    }
    #[test]
    fn linking_a_shared_icon_refreshes_the_page_mtime() {
        let dir = std::env::temp_dir().join(format!("cliptoo_favicon_link_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("store.webp");
        let page = dir.join("page.webp");
        std::fs::write(&store, b"icon").unwrap();
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(3600);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&store)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(old))
            .unwrap();

        assert!(link_icon(&store, &page));
        let modified = std::fs::metadata(&page).unwrap().modified().unwrap();
        assert!(modified > old, "new page link must look recent");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
