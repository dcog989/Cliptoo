// No `unsafe` anywhere in this crate except the Qt FFI shim in `drag.rs`
// (which carries a module-level `#![allow(unsafe_code)]`).
#![deny(unsafe_code)]

use anyhow::Result;
use slint::VecModel;
use std::sync::Arc;
use tracing::info;

mod about;
mod actions;
mod alloc;
mod app_dirs;
mod autostart;
mod bookmark_backup;
mod clip_control;
mod clipboard;
mod dbus;
mod decode_limit;
mod desktop_integration;
mod drag;
mod edit;
mod external;
mod favicon;
mod helpers;
mod hotkeys;
mod instance;
mod lazy_window;
mod maintenance;
mod paste;
mod positioning;
mod preview;
mod qr;
mod search;
mod settings;
mod shortcuts;
mod source_app;
mod stats_ui;
mod system_info;
mod theme;
mod thumbnail_cache;

mod window;

slint::include_modules!();

#[tokio::main]
async fn main() -> Result<()> {
    // Before any image-sized buffer: see alloc.rs.
    alloc::tune();
    let dirs = app_dirs::AppDirs::resolve()?;
    // Checked before load(): load() writes a default settings file on first
    // launch, so afterwards every launch looks like a returning one.
    let first_run = !dirs.settings_path.exists();
    let (mut settings, settings_warnings) =
        cliptoo_core::Settings::load_with_warnings(&dirs.settings_path);
    // Mirror the preview size for list-driven thumbnail generation (see
    // `thumbnail_cache::check_pending_thumbnails`).
    thumbnail_cache::set_preview_max_dim(settings.hover_image_preview_size);
    favicon::set_fetch_enabled(settings.fetch_favicons);
    let _log_guard = cliptoo_core::logger::init(&dirs.logs_dir, settings.log_level_filter());
    for warning in settings_warnings {
        tracing::warn!("{warning}");
    }
    let settings_changed =
        shortcuts::normalize_settings(&mut settings) | settings.ensure_bookmark_backup_machine_id();
    if settings_changed && let Err(e) = settings.save(&dirs.settings_path) {
        tracing::warn!("settings: could not save normalized settings: {e}");
    }

    // reqwest is built with `rustls-no-provider`, so it reads the process-wide
    // provider and panics on the first `Client::build()` if none is installed.
    // Must run before any client is constructed; an already-installed provider
    // is fine. aws-lc-rs is the rustls default and the only provider with
    // post-quantum key exchange.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    info!("Cliptoo starting");

    // A second instance would fight the first over the fixed-name KWin tracker
    // script and register a duplicate global shortcut, so only the first runs.
    // A lock file that cannot be created must not stop the app from starting.
    match instance::acquire(&dirs.lock_path) {
        Ok(true) => {}
        Ok(false) => {
            info!("another Cliptoo instance is already running; exiting");
            return Ok(());
        }
        Err(e) => tracing::warn!("single-instance lock unavailable: {e}"),
    }

    // After the instance check: a second copy must not rewrite the cache files
    // the running instance is reading. Cached hover previews from an older
    // pixel ratio are upscaled (blurred) in the popup; drop them so the next
    // hover regenerates at the current ratio.
    cliptoo_core::image::migrate_preview_ratio(&dirs.thumbnails_dir);

    // Build the Ctrl+V virtual keyboard now rather than on the first paste:
    // evdev drops events for a device the compositor has not opened yet, which
    // made the first paste of a session fail silently. See paste.rs.
    paste::init_virtual_keyboard();

    if settings.start_with_system {
        if let Err(e) = autostart::ensure_autostart() {
            tracing::warn!("autostart: failed to create desktop file: {e}");
        }
    } else if let Err(e) = autostart::remove_autostart() {
        // Reconcile a stale autostart file (e.g. one left behind after the
        // setting was turned off elsewhere) so Cliptoo doesn't start on the
        // next login against the user's preference.
        tracing::warn!("autostart: failed to remove stale desktop file: {e}");
    }

    // Synchronous: the portal only accepts the app id once `cliptoo.desktop`
    // exists, and the hotkey loop starts below.
    desktop_integration::install();

    let db = Arc::new(cliptoo_core::db::DbPool::open(&dirs.db_path)?);
    bookmark_backup::set_machine_id(&settings.bookmark_backup_machine_id);
    bookmark_backup::set_dir(&settings.bookmark_backup_dir);
    bookmark_backup::set_include_text(settings.bookmark_backup_include_text);
    bookmark_backup::request(&db);
    // Newly decodable AVIF/TIFF clips may still have placeholder thumbnails
    // cached; drop only those files once so the real images regenerate.
    let stale: Vec<String> = db
        .with(cliptoo_core::db::queries::file_image_clips)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|(_, content)| {
            let first = content.lines().next().unwrap_or(content);
            let ext = std::path::Path::new(first)
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase);
            matches!(ext.as_deref(), Some("avif" | "tif" | "tiff"))
        })
        .map(|(hash, _)| hash)
        .collect();
    cliptoo_core::image::evict_placeholder_caches(&dirs.thumbnails_dir, &stale);
    let ui = AppWindow::new()?;

    // App-wide: scroll by the wheel's angleDelta instead of Wayland's tiny
    // pixelDelta, which otherwise makes one notch scroll only a few pixels.
    drag::normalize_wheel_delta();
    // App-wide: complete a click whose press the compositor consumed while
    // activating the inactive window, so the first click registers.
    drag::repair_activation_clicks();
    // App-wide: clear Slint hover state on press/deactivate/hide so tooltips
    // cannot strand their always-on-top Qt::ToolTip window.
    drag::install_tooltip_dismiss_filter();

    ui.set_clips(std::rc::Rc::new(VecModel::<ClipData>::from(vec![])).into());
    theme::apply_theme(&ui, &settings).await;
    ui.set_stored_width(settings.window_width as f32);
    ui.set_stored_height(settings.window_height as f32);
    ui.set_quick_paste_mod(settings.quick_paste_modifier.clone().into());
    ui.set_hover_actions(settings::hover_actions(&settings));

    let settings = std::rc::Rc::new(std::cell::RefCell::new(settings));
    let clip_state = Arc::new(std::sync::Mutex::new(
        clip_control::ClipControlState::from_settings(&settings.borrow()),
    ));
    shortcuts::setup_action_handler(&ui, &settings);
    let tag_prefix = settings.borrow().tag_prefix.clone();
    // True only once the tray icon is actually on screen. The setting alone is
    // not enough: creation can fail, and a tray enabled mid-session does not
    // exist until the next launch.
    let tray_available = std::rc::Rc::new(std::cell::Cell::new(false));

    // Watch channel: the settings UI publishes hotkey changes here; the global
    // shortcut registration loop below re-registers when they change.
    let (hotkey_tx, hotkey_rx) = tokio::sync::watch::channel(settings.borrow().hotkey.clone());
    // Registration state published by the hotkey loop and shown in Settings.
    let (hotkey_status_tx, hotkey_status_rx) =
        tokio::sync::watch::channel(None::<hotkeys::HotkeyStatus>);

    // Watch channel: the settings UI publishes retention changes here; the
    // scheduled maintenance task reads the latest values on each pass.
    let (retention_tx, retention_rx) =
        tokio::sync::watch::channel(cliptoo_core::maintenance::RetentionConfig {
            max_clips: settings.borrow().max_clips,
            max_age_days: settings.borrow().max_age_days,
        });

    // Shared hover-image-preview size: the settings UI updates it on change;
    // the clipboard listener reads it per thumbnail generation, so the setting
    // applies to newly ingested images without a restart.
    let image_preview_size = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(
        settings.borrow().hover_image_preview_size,
    ));

    window::setup_resize(&ui);
    window::setup_close_handlers(&ui, &settings, &dirs, &tray_available);
    window::setup_focus_regained(&ui);
    window::setup_screen_bounds(&ui);
    // Keep the timer alive for the app's lifetime.
    let _window_active_poll = window::setup_window_active_poll(&ui);

    // Windows other than the main/settings ones (tray, About) hold their own
    // `Theme` global; register them here so a live theme/accent change reaches
    // them too (see theme::ThemeFillers).
    let theme_fillers = theme::new_theme_fillers();

    // Shared suppression: clipboard writes the app makes itself must not be
    // re-ingested as new clips by the listener.
    let suppression = Arc::new(paste::PasteSuppressionSet::new());

    // Settings, About, Preview and QR are built on first use (see lazy_window):
    // creating them at startup costs their whole scene graph for a window most
    // sessions never open. Only the main and tray windows exist here.
    let settings_slot = lazy_window::LazyWindow::<SettingsWindow>::new();
    settings::register_settings(
        &ui,
        &settings_slot,
        settings.clone(),
        dirs.clone(),
        db.clone(),
        hotkey_tx,
        hotkey_status_rx,
        retention_tx,
        clip_state.clone(),
        image_preview_size.clone(),
        theme_fillers.clone(),
        suppression.clone(),
    );
    // Follow live OS appearance changes (KDE/XDG portal `SettingChanged`).
    settings::theme_apply::watch_system_theme(
        ui.as_weak(),
        settings_slot,
        settings.clone(),
        dirs.favicons_dir.clone(),
        db.clone(),
        theme_fillers.clone(),
    );

    let about_slot = lazy_window::LazyWindow::<AboutWindow>::new();
    about::register_about(
        &ui,
        &about_slot,
        dirs.clone(),
        settings.clone(),
        &suppression,
        theme_fillers.clone(),
    );

    search::setup_search(&ui, &db, &dirs, &tag_prefix);

    search::setup_filter(&ui, &db, &dirs, &tag_prefix);

    // One Preview window (with an in-place Edit switch), built on first use.
    let preview_slot = lazy_window::LazyWindow::<PreviewWindow>::new();
    let qr_slot = lazy_window::LazyWindow::<QrWindow>::new();

    qr::setup_qr(
        &ui,
        &qr_slot,
        &db,
        &suppression,
        settings.clone(),
        theme_fillers.clone(),
    );
    actions::setup_clip_actions(
        &ui,
        &preview_slot,
        &db,
        &settings,
        &dirs,
        &suppression,
        &tag_prefix,
        &tray_available,
        theme_fillers,
    );

    const MAINTENANCE_INTERVAL_SECS: u64 = 6 * 60 * 60;
    let backup_db = db.clone();
    cliptoo_core::maintenance::spawn_scheduler(
        db.clone(),
        dirs.thumbnails_dir.clone(),
        dirs.favicons_dir.clone(),
        dirs.images_dir.clone(),
        retention_rx,
        MAINTENANCE_INTERVAL_SECS,
        move || bookmark_backup::request(&backup_db),
    );
    maintenance::spawn_expiry_purge(
        db.clone(),
        dirs.thumbnails_dir.clone(),
        dirs.favicons_dir.clone(),
        dirs.images_dir.clone(),
        ui.as_weak(),
        tag_prefix.clone(),
    );

    // ── Clipboard listener ─────────────────────────────────────────────
    // Active-window tracker: a resident KWin script keeps a shared cache of
    // the focused app; the clipboard watcher snapshots it at the exact moment
    // a copy lands, so the recorded source app is the app the user copied
    // *from* even when focus moves on before the listener ingests.
    let active_window_cache = source_app::spawn_active_window_tracker();
    let (selection_tx, selection_rx) = tokio::sync::watch::channel(None::<String>);
    let watcher_connected =
        clipboard::spawn_clipboard_watcher(active_window_cache.clone(), selection_tx);
    clipboard::spawn_listener(
        db.clone(),
        ui.as_weak(),
        dirs.thumbnails_dir.clone(),
        dirs.favicons_dir.clone(),
        dirs.images_dir.clone(),
        tag_prefix.clone(),
        suppression.clone(),
        clip_state,
        image_preview_size.clone(),
        selection_rx,
        active_window_cache,
        watcher_connected,
    );

    // The clip list is populated by `show_window` (AppWindow `refresh-clips`):
    // background refreshes are skipped while the window is hidden, so the show
    // path is the one that fills the list from history.

    // ── Global shortcuts ───────────────────────────────────────────────
    {
        let ui_weak = ui.as_weak();
        tokio::spawn(async move {
            hotkeys::run_hotkey_loop(ui_weak, hotkey_rx, hotkey_status_tx).await;
        });
    }

    // ── System tray ────────────────────────────────────────────────────
    // The tray is always attempted: it is the only way to reach the window
    // while hidden. If creation or showing fails, the window never hides (see
    // the close handlers).
    let mut _tray = None;
    let quit_in_progress = std::rc::Rc::new(std::cell::Cell::new(false));
    match CliptooTray::new() {
        Ok(tray) => {
            {
                let win = ui.as_weak();
                tray.on_toggle_window(move || {
                    if let Some(w) = win.upgrade() {
                        window::toggle_window(&w);
                    }
                });
            }

            // Quit via the event loop so `main` returns cleanly: the log
            // guard is flushed on drop and the "Cliptoo exiting" line is
            // emitted, instead of a hard exit that skips teardown.
            let quit_settings = settings.clone();
            let quit_settings_path = dirs.settings_path.clone();
            let quit_ui = ui.as_weak();
            let quit_guard = quit_in_progress.clone();
            tray.on_quit_app(move || {
                if quit_guard.replace(true) {
                    return;
                }
                // Persist the live window size and settings before the
                // event loop stops, or the last edit is lost on quit.
                if let Some(win) = quit_ui.upgrade() {
                    window::save_current_size(&win, &quit_settings);
                }
                let _ = quit_settings.borrow().save(&quit_settings_path);
                match crate::actions::take_pending_delete_for_quit() {
                    Some((db, ids)) => {
                        let ui_for_quit = quit_ui.clone();
                        tokio::spawn(async move {
                            if let Err(e) = crate::actions::delete_clips_from_db(&db, &ids).await {
                                tracing::error!("quit delete failed: {e:#}");
                            }
                            let _ = ui_for_quit.upgrade_in_event_loop(|_| {
                                let _ = slint::quit_event_loop();
                            });
                        });
                    }
                    None => {
                        let _ = slint::quit_event_loop();
                    }
                }
            });

            // Slint 1.18 reports a missing system tray backend from show().
            // Only keep the tray when it actually appeared: otherwise
            // start_hidden below would hide the window behind a tray icon
            // that isn't there, leaving the app unreachable.
            match tray.show() {
                Ok(()) => {
                    tray_available.set(true);
                    _tray = Some(tray);
                }
                Err(e) => {
                    tracing::warn!("System tray unavailable, keeping the window visible: {e}")
                }
            }
        }
        Err(e) => tracing::warn!("System tray unavailable (app will still work): {e}"),
    }

    // Start closed to tray. Only fall back to showing the window when the
    // tray failed to initialise or show, otherwise the app would be unreachable.
    // The first launch always shows the window, so a new user sees the app.
    // When "Hide when focus is lost" is off, start with the window visible.
    let start_hidden = !first_run && _tray.is_some() && settings.borrow().always_close_to_tray;
    if start_hidden {
        window::hide_window(&ui);
    } else {
        window::show_window(&ui)?;
    }
    slint::run_event_loop_until_quit()?;

    info!("Cliptoo exiting");
    Ok(())
}

#[cfg(test)]
mod tests {
    /// Fails if a bump ever puts reqwest and rustls on different versions:
    /// reqwest's client then panics on the missing process provider.
    #[test]
    fn rustls_provider_installed_for_reqwest() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        assert!(reqwest::Client::builder().build().is_ok());
    }
}
