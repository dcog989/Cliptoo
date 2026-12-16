//! Favicon fetching, cache handling, HTML parsing and pending-list refresh.

use std::sync::atomic::{AtomicBool, Ordering};

mod cache;
mod html;
mod http;
mod pending;

pub use cache::{
    cache_page_title, favicon_file_name, fetch_favicon, fetch_link_meta, load_cached_page_title,
};
pub use pending::{check_pending_favicons, reset_attempted_favicons};

/// Mirrors the `fetch_favicons` setting so background fetches and list row
/// conversion read the live value without a settings handle.
static FETCH_ENABLED: AtomicBool = AtomicBool::new(true);

pub fn set_fetch_enabled(enabled: bool) {
    FETCH_ENABLED.store(enabled, Ordering::Relaxed);
}

pub fn fetch_enabled() -> bool {
    FETCH_ENABLED.load(Ordering::Relaxed)
}
