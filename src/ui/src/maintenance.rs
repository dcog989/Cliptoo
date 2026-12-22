use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use futures::StreamExt;
use slint::ComponentHandle;
use zbus::{MessageStream, OwnedObjectPath, OwnedVariant, Variant};

const PORTAL_DEST: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const FILE_CHOOSER_IFACE: &str = "org.freedesktop.portal.FileChooser";
const REQUEST_IFACE: &str = "org.freedesktop.portal.Request";

/// Unique per-dialog handle token. The portal derives the Request object path
/// from it and echoes it back on the Response signal; a fixed token would give
/// two overlapping dialogs (e.g. a double-click on Export) the same object
/// path, so each listener could consume the other dialog's Response.
static FILE_CHOOSER_TOKEN: AtomicU64 = AtomicU64::new(0);

fn next_handle_token() -> String {
    let n = FILE_CHOOSER_TOKEN.fetch_add(1, Ordering::Relaxed);
    format!("cliptoo_maintenance_{n}")
}

/// Convert a `file://` URI to a plain filesystem path, or `None` if the URI
/// is not a file URI.
fn file_uri_to_path(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    Some(cliptoo_core::content::percent_decode_path(rest))
}

/// How long to wait for the portal's Response before giving up. A crashed or
/// wedged portal otherwise leaves the action pending with no feedback at all.
const DIALOG_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// Ask the user for a file path via the XDG portal FileChooser.
/// `save = true` shows a Save dialog, `false` an Open dialog.
/// Returns `None` if the user cancelled.
async fn pick_path(save: bool) -> anyhow::Result<Option<std::path::PathBuf>> {
    let conn = crate::dbus::session().await?;
    let mut stream = MessageStream::from(&conn);

    let method = if save { "SaveFile" } else { "OpenFile" };
    let title = if save {
        "Export Cliptoo history"
    } else {
        "Import Cliptoo history"
    };

    let mut options = HashMap::<&str, Variant>::new();
    options.insert("handle_token", Variant::from(next_handle_token()));
    if save {
        // `current_name` is a save-dialog option; an Open dialog ignores it.
        options.insert("current_name", Variant::from("cliptoo-export.json"));
    }

    let request_handle: OwnedObjectPath = conn
        .call_method(
            Some(PORTAL_DEST),
            PORTAL_PATH,
            Some(FILE_CHOOSER_IFACE),
            method,
            &("", title, &options),
        )
        .await?
        .body()
        .deserialize()?;

    // Wait for the Response signal on the request handle.
    tokio::time::timeout(DIALOG_TIMEOUT, async {
        while let Some(Ok(msg)) = stream.next().await {
            let hdr = msg.header();
            let on_path = hdr.path().is_some_and(|p| p == request_handle.as_str());
            let on_iface = hdr.interface().is_some_and(|i| i.as_str() == REQUEST_IFACE);
            let is_response = hdr.member().is_some_and(|m| m.as_str() == "Response");
            if !(on_path && on_iface && is_response) {
                continue;
            }

            let (code, results): (u32, HashMap<String, OwnedVariant>) = msg.body().deserialize()?;
            if code != 0 {
                return Ok(None);
            }

            let uris: Vec<String> = results
                .get("uris")
                .and_then(|v| v.clone().try_into().ok())
                .unwrap_or_default();
            let uri = uris.into_iter().next();
            return Ok(uri.and_then(|u| file_uri_to_path(&u).map(std::path::PathBuf::from)));
        }

        anyhow::bail!("file chooser message stream ended unexpectedly")
    })
    .await
    .map_err(|_| anyhow::anyhow!("file chooser did not answer within {DIALOG_TIMEOUT:?}"))?
}

/// Generation counter that invalidates an in-flight deferred clear when Undo
/// is pressed. A clear runs only when it still holds the generation it started
/// with.
struct PendingClear(AtomicU64);

impl PendingClear {
    const fn new() -> Self {
        Self(AtomicU64::new(0))
    }

    fn start(&self) -> u64 {
        self.0.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn cancel(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }

    fn still_pending(&self, generation: u64) -> bool {
        self.0.load(Ordering::SeqCst) == generation
    }
}

static CLEAR_HISTORY: PendingClear = PendingClear::new();

/// How long "Clear history" waits for Undo before deleting anything.
const CLEAR_UNDO_WINDOW: std::time::Duration = std::time::Duration::from_secs(8);

/// Poll interval for clip-control expiry. Short-lived clips (`myapp(10)`) need
/// deletion promptly, independent of the 6h maintenance pass.
const EXPIRY_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// Remove clips whose clip-control delete time elapsed, delete their cached
/// files, and refresh the visible list.
pub fn spawn_expiry_purge(
    db: Arc<cliptoo_core::db::DbPool>,
    thumbnails_dir: std::path::PathBuf,
    favicons_dir: std::path::PathBuf,
    images_dir: std::path::PathBuf,
    ui: slint::Weak<crate::AppWindow>,
    tag_prefix: String,
) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(EXPIRY_POLL_INTERVAL).await;
            let expired = match db
                .with(cliptoo_core::db::queries::delete_expired_clips)
                .await
            {
                Ok(rows) => rows,
                Err(e) => {
                    tracing::warn!("expiry purge failed: {e}");
                    continue;
                }
            };
            if expired.is_empty() {
                continue;
            }
            for clip in expired {
                if let Some(key) = cliptoo_core::image::hash_key(&clip.content_hash) {
                    let _ =
                        tokio::fs::remove_file(thumbnails_dir.join(format!("{key}.webp"))).await;
                    let _ =
                        tokio::fs::remove_file(thumbnails_dir.join(format!("{key}_preview.webp")))
                            .await;
                    let _ = tokio::fs::remove_file(thumbnails_dir.join(format!("{key}.svg"))).await;
                    if clip.clip_type == "file_image" {
                        let _ = tokio::fs::remove_file(images_dir.join(format!("{key}.png"))).await;
                    }
                }
                if clip.clip_type == "link"
                    && let Some(key) = clip
                        .content
                        .as_deref()
                        .and_then(cliptoo_core::url::url_cache_key)
                {
                    for suffix in [".webp", ".dark.webp", ".title"] {
                        let _ = tokio::fs::remove_file(favicons_dir.join(format!("{key}{suffix}")))
                            .await;
                    }
                }
            }
            crate::bookmark_backup::request(&db);
            crate::helpers::refresh_clips_live(
                &db,
                &ui,
                &thumbnails_dir,
                &favicons_dir,
                &tag_prefix,
            );
        }
    });
}

/// Set up the manual maintenance actions handler on the main window.
pub fn setup_manual_maintenance(
    ui: &crate::AppWindow,
    db: &Arc<cliptoo_core::db::DbPool>,
    dirs: &crate::app_dirs::AppDirs,
    settings: &std::rc::Rc<std::cell::RefCell<cliptoo_core::Settings>>,
    settings_win: &crate::SettingsWindow,
) {
    {
        let undo_win = settings_win.as_weak();
        settings_win.on_undo_maintenance(move || {
            // Cancel the pending clear; the database was not touched yet.
            CLEAR_HISTORY.cancel();
            crate::settings::hide_toast(&undo_win);
        });
    }
    let maint_db = db.clone();
    let maint_td = dirs.thumbnails_dir.clone();
    let maint_fd = dirs.favicons_dir.clone();
    let maint_id = dirs.images_dir.clone();
    let maint_settings = settings.clone();
    let maint_ui = ui.as_weak();
    let maint_win = settings_win.as_weak();
    let maint_td2 = dirs.thumbnails_dir.clone();
    let maint_db_path = dirs.db_path.clone();
    ui.on_maintenance_action(move |key: slint::SharedString| {
        let key = key.to_string();
        let db = maint_db.clone();
        let td = maint_td.clone();
        let fd = maint_fd.clone();
        let id_dir = maint_id.clone();
        let td2 = maint_td2.clone();
        let db_path = maint_db_path.clone();
        let settings = maint_settings.clone();
        let ui = maint_ui.clone();
        let settings_win = maint_win.clone();
        let (max_clips, max_age_days, tag_prefix, backup_dir) = {
            let s = settings.borrow();
            (
                s.max_clips,
                s.max_age_days,
                s.tag_prefix.clone(),
                s.bookmark_backup_dir.clone(),
            )
        };
        // Read the translated text on the UI thread; the spawned task must not
        // touch Slint properties.
        let (history_cleared, undo, err_message, err_backup, err_backup_no_folder, err_restore) =
            match settings_win.upgrade() {
                Some(win) => {
                    let global = win.global::<crate::Translations>();
                    (
                        global.get_history_cleared(),
                        global.get_undo(),
                        global.get_err_maintenance(),
                        global.get_err_bookmark_backup(),
                        global.get_err_bookmark_backup_no_folder(),
                        global.get_err_bookmark_restore(),
                    )
                }
                None => (
                    slint::SharedString::from(""),
                    slint::SharedString::from(""),
                    slint::SharedString::from(""),
                    slint::SharedString::from(""),
                    slint::SharedString::from(""),
                    slint::SharedString::from(""),
                ),
            };
        tokio::spawn(async move {
            // Clear History is deferred so the toast's Undo can still stop it.
            if key == "clear-history" {
                let generation = CLEAR_HISTORY.start();
                crate::settings::show_toast_action(&settings_win, &history_cleared, "info", &undo);
                tokio::time::sleep(CLEAR_UNDO_WINDOW).await;
                if !CLEAR_HISTORY.still_pending(generation) {
                    return;
                }
                crate::settings::hide_toast(&settings_win);
                if let Err(e) = db.with(cliptoo_core::maintenance::clear_history).await {
                    tracing::error!("maintenance_action 'clear-history' failed: {e}");
                    crate::settings::show_toast(&settings_win, &err_message, "error");
                    return;
                }
                if let Err(e) = cliptoo_core::maintenance::run_scheduled(
                    &db,
                    cliptoo_core::maintenance::RetentionConfig {
                        max_clips,
                        max_age_days,
                    },
                    &td,
                    &fd,
                    &id_dir,
                )
                .await
                {
                    tracing::error!("maintenance follow-up after 'clear-history' failed: {e}");
                }
                crate::helpers::refresh_clips_live(&db, &ui, &td2, &fd, &tag_prefix);
                crate::stats_ui::refresh(settings_win.clone(), db.clone(), db_path.clone());
                crate::bookmark_backup::request(&db);
                return;
            }

            let result: anyhow::Result<Option<String>> = async {
                match key.as_str() {
                    "clear-caches" => {
                        // Orphan sweep first: it also removes full-resolution
                        // PNGs whose clip is gone, which the clear below must
                        // not touch (those are paste payloads, not cache).
                        cliptoo_core::maintenance::prune_cache(&db, &td, &fd, &id_dir).await?;
                        let removed = cliptoo_core::maintenance::clear_cache_files(&td, &fd).await;
                        // A clear re-allows favicon retries for clips whose
                        // fetch budget was exhausted, and for pages already
                        // attempted earlier in this session.
                        cliptoo_core::favicon_failures::reset_all(&fd);
                        crate::favicon::reset_attempted_favicons();
                        // Evict the decoded LRUs on the UI thread so the
                        // refresh below re-reads from disk instead of serving
                        // images whose files were just removed, and so the
                        // decoded pixels are actually freed. Queued before the
                        // refresh's own event-loop closure, so it runs first.
                        let _ = ui.upgrade_in_event_loop(|_| {
                            crate::thumbnail_cache::clear_caches();
                        });
                        Ok(Some(format!("Cleared {removed} cache files")))
                    }
                    "deadhead" => {
                        let n = cliptoo_core::maintenance::delete_deadheads(&db).await?;
                        Ok(Some(if n == 0 {
                            "No clips with missing files found".to_string()
                        } else {
                            format!("Removed {n} clips with missing files")
                        }))
                    }
                    "reclassify" => {
                        let n = cliptoo_core::maintenance::reclassify_all(&db).await?;
                        Ok(Some(if n == 0 {
                            "No clips reclassified".to_string()
                        } else {
                            format!("Reclassified {n} clips")
                        }))
                    }
                    "compact" => {
                        let before = crate::stats_ui::db_size_on_disk(&db_path);
                        db.with(cliptoo_core::maintenance::compact).await?;
                        let after = crate::stats_ui::db_size_on_disk(&db_path);
                        crate::stats_ui::refresh(settings_win.clone(), db.clone(), db_path.clone());
                        Ok(Some(format!(
                            "Database compacted: {} → {}",
                            crate::stats_ui::format_size(before),
                            crate::stats_ui::format_size(after)
                        )))
                    }
                    "export" => match pick_path(true).await? {
                        Some(path) => {
                            cliptoo_core::export::export_to_file(&db, &path).await?;
                            Ok(Some(format!(
                                "Exported to {} (images not included)",
                                path.display()
                            )))
                        }
                        None => Ok(None),
                    },
                    "export-bookmarks" => match pick_path(true).await? {
                        Some(path) => {
                            cliptoo_core::export::export_bookmarked_to_file(&db, &path).await?;
                            Ok(Some(format!(
                                "Exported bookmarks to {} (images not included)",
                                path.display()
                            )))
                        }
                        None => Ok(None),
                    },
                    "import" => match pick_path(false).await? {
                        Some(path) => {
                            let count = cliptoo_core::export::import_from_file(&db, &path).await?;
                            let msg = format!("Imported {count} clips from {}", path.display());
                            crate::helpers::refresh_clips_live(&db, &ui, &td2, &fd, &tag_prefix);
                            Ok(Some(msg))
                        }
                        None => Ok(None),
                    },
                    "backup-bookmarks" => {
                        let path = crate::bookmark_backup::backup_now(&db, &backup_dir).await?;
                        Ok(Some(format!("Backed up to {}", path.display())))
                    }
                    "restore-bookmarks" => {
                        let (count, path) =
                            crate::bookmark_backup::restore_from_backup(&db, &backup_dir).await?;
                        crate::helpers::refresh_clips_live(&db, &ui, &td2, &fd, &tag_prefix);
                        Ok(Some(format!(
                            "Restored {count} clips from {}",
                            path.display()
                        )))
                    }
                    other => {
                        tracing::warn!("maintenance_action: unknown key '{other}'");
                        Ok(None)
                    }
                }
            }
            .await;

            // Cancelled file dialogs are `Ok(None)`: no toast and no list change.
            match &result {
                Ok(Some(msg)) => crate::settings::show_toast(&settings_win, msg, "info"),
                Ok(None) => {}
                Err(e) => {
                    tracing::error!("maintenance_action '{key}' failed: {e}");
                    let no_folder =
                        matches!(key.as_str(), "backup-bookmarks" | "restore-bookmarks")
                            && backup_dir.trim().is_empty();
                    let message = if no_folder {
                        &err_backup_no_folder
                    } else {
                        match key.as_str() {
                            "backup-bookmarks" => &err_backup,
                            "restore-bookmarks" => &err_restore,
                            _ => &err_message,
                        }
                    };
                    let severity = if no_folder { "warn" } else { "error" };
                    crate::settings::show_toast(&settings_win, message.as_str(), severity);
                }
            }

            // Backup-affecting changes refresh the debounced snapshot.
            if result.is_ok()
                && matches!(
                    key.as_str(),
                    "clear-history" | "deadhead" | "reclassify" | "import" | "restore-bookmarks"
                )
            {
                crate::bookmark_backup::request(&db);
            }

            // The follow-up pass can delete rows (retention), so run it
            // before the refresh or the list keeps rows that are gone.
            match key.as_str() {
                "clear-history" | "deadhead" | "reclassify" => {
                    if let Err(e) = cliptoo_core::maintenance::run_scheduled(
                        &db,
                        cliptoo_core::maintenance::RetentionConfig {
                            max_clips,
                            max_age_days,
                        },
                        &td,
                        &fd,
                        &id_dir,
                    )
                    .await
                    {
                        tracing::error!("maintenance follow-up after '{key}' failed: {e}");
                    }
                }
                _ => {}
            }

            // Exports and automatic backup read the DB but change nothing; import
            // and backup restore refreshed the list above and compact
            // refreshed the statistics.
            let need_refresh = !matches!(
                key.as_str(),
                "import"
                    | "compact"
                    | "export"
                    | "export-bookmarks"
                    | "backup-bookmarks"
                    | "restore-bookmarks"
            );
            if need_refresh {
                crate::helpers::refresh_clips_live(&db, &ui, &td2, &fd, &tag_prefix);
            }
            // The statistics section is on screen (this action came from
            // it), so refresh it for every action that changed the DB.
            if matches!(
                key.as_str(),
                "clear-history" | "deadhead" | "reclassify" | "import" | "restore-bookmarks"
            ) {
                crate::stats_ui::refresh(settings_win.clone(), db.clone(), db_path.clone());
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two overlapping dialogs must never share a handle token, or one could
    /// consume the other's Response signal.
    #[test]
    fn file_chooser_tokens_are_unique() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..100 {
            assert!(seen.insert(next_handle_token()), "token must be unique");
        }
    }

    #[test]
    fn undo_cancels_the_pending_clear_and_a_new_clear_supersedes_the_old() {
        let pending = PendingClear::new();
        let first = pending.start();
        assert!(pending.still_pending(first));

        pending.cancel();
        assert!(!pending.still_pending(first));

        let second = pending.start();
        assert!(pending.still_pending(second));
        let third = pending.start();
        assert!(!pending.still_pending(second));
        assert!(pending.still_pending(third));
    }
}
