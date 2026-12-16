use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use cliptoo_core::db::DbPool;
use cliptoo_core::favicon_failures;
use cliptoo_core::url::url_cache_key;
use futures::StreamExt;
use slint::ComponentHandle;
use slint::Model;

use super::cache::{favicon_file_name, fetch_favicon};
use super::fetch_enabled;

/// Domains fetched at once. Every fetch can make up to three HTTP requests, so
/// this keeps a large link history from opening hundreds of connections.
const FAVICON_FETCH_CONCURRENCY: usize = 4;

/// Completed fetches between UI reloads. Icons then land in the list as they
/// arrive instead of all at the end of a long batch, without paying a reload
/// per icon. One wave of [`FAVICON_FETCH_CONCURRENCY`] is enough for the first
/// icons to show up.
const FAVICON_RELOAD_EVERY: usize = FAVICON_FETCH_CONCURRENCY;

/// Pages (and theme variants) for which a favicon fetch has already been
/// dispatched this session. Keyed by `url-key:dark` so switching theme still
/// fetches the other variant. Inserted at dispatch time so
/// `check_pending_favicons` neither double-fetches an in-flight page across
/// overlapping refreshes nor re-fetches a page whose favicon cannot be
/// obtained (no site icon + DuckDuckGo 404) on every refresh. A successful
/// fetch reloads all matching rows, so no removal is needed. Per-session only:
/// cleared on restart, so a site that adds a favicon later is retried.
fn attempted_favicons() -> &'static Mutex<HashSet<String>> {
    static ATTEMPTED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    ATTEMPTED.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Forget every per-session dispatch, so "Clear caches" can re-fetch icons for
/// pages already attempted in this run. Without this the reset failure ledger
/// has no effect until a restart.
pub fn reset_attempted_favicons() {
    attempted_favicons()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clear();
}

/// A clip stops being fetched after this many failed favicon attempts. The
/// ledger is persistent and only reset by the "Clear caches" maintenance
/// action, so a link with no obtainable favicon costs at most a handful of
/// requests ever instead of one per session forever.
///
/// The ledger itself lives in `cliptoo_core::favicon_failures` so the
/// maintenance pass can prune counts for clips it deletes.
///
/// After populating the clip list, scan for link clips without their own
/// cached favicon and fetch them in the background. The model is reloaded as
/// icons land, so a long batch fills in progressively.
///
/// Must be called on the UI thread (e.g. inside `upgrade_in_event_loop`)
/// because it accesses the Slint model synchronously to collect pending
/// clip IDs.  The actual HTTP fetching happens on the tokio runtime.
pub fn check_pending_favicons(ui: &crate::AppWindow, db: &Arc<DbPool>, favicons_dir: &Path) {
    if !fetch_enabled() {
        return;
    }
    let model = ui.get_clips();
    let mut pending = Vec::new();
    let mut attempted = attempted_favicons()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // The active theme decides which cache file is fetched, so the ledger must
    // be keyed by variant too: a page attempted in dark mode must still be
    // fetched after switching to light (and vice versa).
    let dark = crate::theme::cached_resolved_theme().0;
    // Loaded on first use: a list whose links all have icons never pays for it.
    let mut failures: Option<HashMap<i64, u32>> = None;
    for i in 0..model.row_count() {
        if let Some(data) = model.row_data(i) {
            if data.clip_type.as_str() != "link" {
                continue;
            }
            let Some(key) = url_cache_key(&data.preview_content) else {
                continue;
            };
            // The page's own cache file decides; a page never renders another
            // page's icon.
            if favicons_dir.join(favicon_file_name(&key, dark)).exists() {
                continue;
            }
            // Budget exhausted: never fetch this clip again (until caches are
            // cleared) — the favicon has proven unobtainable.
            let failures = failures.get_or_insert_with(|| favicon_failures::load(favicons_dir));
            if favicon_failures::exhausted(failures, data.id as i64) {
                continue;
            }
            if attempted.insert(format!("{key}:{dark}")) {
                pending.push(data.id as i64);
            }
        }
    }
    // Stop holding the dispatch ledger while the HTTP work runs: a refresh
    // during a slow fetch must not block on this mutex.
    drop(attempted);
    if pending.is_empty() {
        return;
    }
    // Fetch the variant matching the current theme (dark cache entries are
    // fetched separately from light ones). One task with bounded concurrency:
    // one spawned task per link (the old code) opened hundreds of requests at
    // once, and every success reloaded the whole list, for O(links × rows) UI
    // work.
    let weak = ui.as_weak();
    let db = db.clone();
    let fav_dir = favicons_dir.to_owned();
    tokio::spawn(async move {
        let fetch_dir = fav_dir.clone();
        let mut stream = std::pin::pin!(
            futures::stream::iter(pending.into_iter().map(move |clip_id| {
                let db = db.clone();
                let fav_dir = fetch_dir.clone();
                async move {
                    if !fetch_enabled() {
                        return None;
                    }
                    let content = db
                        .with(|conn| cliptoo_core::db::queries::get_clip_content(conn, clip_id))
                        .await
                        .ok()?;
                    if !fetch_enabled() {
                        return None;
                    }
                    let key = url_cache_key(&content);
                    let fetched = fetch_favicon(&content, &fav_dir, dark).await.is_some();
                    Some((clip_id, key, fetched))
                }
            },))
            .buffer_unordered(FAVICON_FETCH_CONCURRENCY)
        );

        let mut outcomes = Vec::new();
        let mut reload_keys = HashSet::new();
        let mut completed = 0usize;
        while let Some(item) = stream.next().await {
            let Some((clip_id, key, fetched)) = item else {
                continue;
            };
            outcomes.push((clip_id, fetched));
            if fetched && let Some(key) = key {
                reload_keys.insert(key);
            }
            completed += 1;
            if completed.is_multiple_of(FAVICON_RELOAD_EVERY) {
                flush_favicon_reload(&weak, &fav_dir, &mut reload_keys);
            }
        }
        flush_favicon_reload(&weak, &fav_dir, &mut reload_keys);
        // One read-modify-write for the whole batch; a per-clip update would be
        // O(clips²) file writes.
        favicon_failures::record(&fav_dir, &outcomes);
    });
}

/// Send the icons that just landed to the UI, so rows switch to their page's
/// icon as soon as it is fetched.
fn flush_favicon_reload(
    weak: &slint::Weak<crate::AppWindow>,
    fav_dir: &Path,
    keys: &mut HashSet<String>,
) {
    if keys.is_empty() {
        return;
    }
    let keys = std::mem::take(keys);
    let fav_dir = fav_dir.to_owned();
    let _ = weak.upgrade_in_event_loop(move |ui| {
        crate::thumbnail_cache::reload_favicons_for(&ui, &fav_dir, &keys);
    });
}
