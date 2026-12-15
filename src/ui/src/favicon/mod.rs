//! Favicon fetching, cache handling, HTML parsing and pending-list refresh.

mod cache;
mod html;
mod http;
mod pending;

pub use cache::{
    cache_page_title, favicon_file_name, fetch_favicon, fetch_link_meta, load_cached_page_title,
};
pub use pending::{check_pending_favicons, reset_attempted_favicons};
