//! Settings window wiring: construction, persisted-property seeding, close
//! persistence, and the top-level handlers that route menu/maintenance events.

use slint::ComponentHandle;

pub(crate) use self::parse::{LOG_LEVELS, clean_hotkey_text, idx_of};
use self::parse::{
    QUICK_PASTE_MODIFIERS, ROW_PADDINGS, THEMES, format_send_to_apps, hover_delay_to_slider,
    normalize_choice,
};

mod commit;
mod parse;
mod pickers;
pub(crate) mod theme_apply;

/// Minimum height of the Settings window. Must match `min-height` in
/// `SettingsWindow.slint`; used so a WM-forced minimum is not mistaken for a
/// user resize when the window closes.
const MIN_SETTINGS_HEIGHT: f32 = 400.0;

/// Build the hover-overlay configuration pushed to the main window.
pub(crate) fn hover_actions(s: &cliptoo_core::Settings) -> crate::HoverActions {
    let max_opacity = cliptoo_core::settings::HOVER_ACTIONS_OPACITY_MAX;
    crate::HoverActions {
        preview: s.hover_action_preview,
        paste_plain: s.hover_action_paste_plain,
        bookmark: s.hover_action_bookmark,
        delete: s.hover_action_delete,
        open_default: s.hover_action_open_default,
        opacity: s.hover_actions_opacity.min(max_opacity) as f32 / max_opacity as f32,
    }
}

/// Show a toast on the settings window (its bottom overlay). Severity is
/// "info" | "warn" | "error". Shared so every action reports failures the
/// same way.
pub(crate) fn show_toast(win: &slint::Weak<crate::SettingsWindow>, message: &str, severity: &str) {
    show_toast_action(win, message, severity, "");
}

fn apply_toast(win: &crate::SettingsWindow, message: &str, severity: &str, action_label: &str) {
    win.set_toast_visible(false);
    win.set_toast_message(message.into());
    win.set_toast_severity(severity.into());
    win.set_toast_action_label(action_label.into());
    win.set_toast_visible(true);
    win.invoke_restart_toast();
}

/// Toast with one action button (e.g. Undo). The action callback is wired on
/// the settings window and routed to `undo-maintenance`.
pub(crate) fn show_toast_action(
    win: &slint::Weak<crate::SettingsWindow>,
    message: &str,
    severity: &str,
    action_label: &str,
) {
    let message = message.to_string();
    let severity = severity.to_string();
    let action_label = action_label.to_string();
    let _ = win.upgrade_in_event_loop(move |win| {
        apply_toast(&win, &message, &severity, &action_label);
    });
}

/// Show a toast from code already on the UI thread.
pub(super) fn show_toast_now(win: &crate::SettingsWindow, message: &str, severity: &str) {
    apply_toast(win, message, severity, "");
}

/// Hide the current toast and clear its action, so a completed deferred action
/// cannot still offer Undo.
pub(crate) fn hide_toast(win: &slint::Weak<crate::SettingsWindow>) {
    let _ = win.upgrade_in_event_loop(|win| {
        win.set_toast_visible(false);
        win.set_toast_action_label("".into());
    });
}

/// Persist the settings window's current size into `Settings` so a resized
/// window keeps its size across restarts, and update the window's own
/// `stored-width`/`stored-height` so its `preferred-*` binding reflects the
/// resized geometry (otherwise re-showing the window snaps back to the stale
/// preferred size). A height the user never adjusted stays `None`, so the next
/// open follows the main window again.
fn persist_window_size(
    win: &crate::SettingsWindow,
    settings: &std::rc::Rc<std::cell::RefCell<cliptoo_core::Settings>>,
    path: &std::path::Path,
) {
    let size = win.window().size();
    win.set_stored_width(size.width as f32);
    win.set_stored_height(size.height as f32);
    let mut s = settings.borrow_mut();
    s.settings_window_width = size.width as f64;
    if (size.height as f32 - win.get_opened_height()).abs() > 1.0 {
        s.settings_window_height = Some(size.height as f64);
        s.settings_window_height_custom = true;
    }
    let _ = s.save(path);
}

/// Shared close path: persist the window size, then let the main window drop
/// its blur-to-tray guard for the settings window. Used by the window manager
/// close and the in-window close (ESC).
fn close_settings(
    win: &slint::Weak<crate::SettingsWindow>,
    main_ui: &slint::Weak<crate::AppWindow>,
    settings: &std::rc::Rc<std::cell::RefCell<cliptoo_core::Settings>>,
    path: &std::path::Path,
) {
    if let Some(win) = win.upgrade() {
        crate::window::dismiss_tooltips(&win);
        persist_window_size(&win, settings, path);
        let _ = win.hide();
    }
    if let Some(ui) = main_ui.upgrade() {
        ui.set_settings_open(false);
    }
}

/// Handle the window manager's close request. The in-window close (ESC) goes
/// through `setup_settings_closing`; both share `close_settings`.
fn setup_close_persistence(
    settings_win: &crate::SettingsWindow,
    main_ui: &crate::AppWindow,
    settings: &std::rc::Rc<std::cell::RefCell<cliptoo_core::Settings>>,
    settings_path: &std::path::Path,
) {
    let main_ui = main_ui.as_weak();
    let sw = settings_win.as_weak();
    let s = settings.clone();
    let p = settings_path.to_path_buf();
    settings_win.window().on_close_requested(move || {
        close_settings(&sw, &main_ui, &s, &p);
        slint::CloseRequestResponse::HideWindow
    });
}

/// Push every persisted setting into the window's properties. Returns true
/// when a stored choice had to be rewritten to its canonical option.
fn init_settings_properties(
    settings_win: &crate::SettingsWindow,
    settings: &std::rc::Rc<std::cell::RefCell<cliptoo_core::Settings>>,
    settings_path: &std::path::Path,
) -> bool {
    let mut s = settings.borrow_mut();
    // A stored value that no longer matches its option list (hand edit, or an
    // option renamed between versions) is rewritten to the fallback option, so
    // the dropdown and the behaviour that reads the string cannot disagree.
    let mut rewritten = false;
    rewritten |= normalize_choice(&mut s.quick_paste_modifier, &QUICK_PASTE_MODIFIERS);
    rewritten |= normalize_choice(&mut s.logging_level, &LOG_LEVELS);
    rewritten |= normalize_choice(&mut s.theme, &THEMES);
    rewritten |= normalize_choice(&mut s.clip_item_padding, &ROW_PADDINGS);
    if rewritten {
        let _ = s.save(settings_path);
    }

    settings_win.set_stored_width(s.settings_window_width as f32);
    settings_win.set_stored_height(if s.settings_window_height_custom {
        s.settings_window_height.unwrap_or(s.window_height)
    } else {
        s.window_height
    } as f32);
    let v = settings_win.global::<crate::SettingsValues>();
    v.set_s_hotkey(clean_hotkey_text(s.hotkey.as_str()).into());
    v.set_s_start_with_system(s.start_with_system);
    v.set_s_always_close_to_tray(s.always_close_to_tray);
    v.set_s_quick_paste_mod_idx(idx_of(&s.quick_paste_modifier, &QUICK_PASTE_MODIFIERS));
    v.set_s_theme_idx(idx_of(&s.theme, &THEMES));
    v.set_s_accent_color(if s.accent_color.trim().is_empty() {
        crate::theme::default_accent_color()
    } else {
        crate::theme::accent_hex_to_color(&s.accent_color)
    });
    v.set_s_accent_custom(!s.accent_color.trim().is_empty());
    v.set_s_font_family(s.font_family.as_str().into());
    v.set_s_font_size_hundredths((s.font_size * 100.0) as i32);
    v.set_s_row_padding_idx(idx_of(&s.clip_item_padding, &ROW_PADDINGS));
    v.set_hover_delay(hover_delay_to_slider(s.hover_preview_delay) as i32);
    v.set_s_hover_action_preview(s.hover_action_preview);
    v.set_s_hover_action_paste_plain(s.hover_action_paste_plain);
    v.set_s_hover_action_bookmark(s.hover_action_bookmark);
    v.set_s_hover_action_delete(s.hover_action_delete);
    v.set_s_hover_action_open_default(s.hover_action_open_default);
    v.set_s_hover_actions_opacity(
        s.hover_actions_opacity
            .min(cliptoo_core::settings::HOVER_ACTIONS_OPACITY_MAX) as i32,
    );
    v.set_s_image_preview_size(s.hover_image_preview_size as i32);
    v.set_s_color_code_clip_types(s.color_code_clip_types);
    v.set_s_paste_as_plain_text(s.paste_as_plain_text);
    v.set_s_trim_whitespace_on_paste(s.trim_whitespace_on_paste);
    v.set_s_paste_moves_to_top(s.paste_moves_clip_to_top);
    v.set_s_fetch_favicons(s.fetch_favicons);
    v.set_s_clip_rules(s.clip_rules.clone().into());
    v.set_s_clip_rules_error(
        match crate::clip_control::RuleSet::parse(&s.clip_rules) {
            Ok(_) => String::new(),
            Err(e) => e,
        }
        .into(),
    );
    v.set_s_skip_password_clips(s.skip_password_clips);
    v.set_s_send_to_apps(format_send_to_apps(&s.send_to_apps).into());
    v.set_s_max_clips(s.max_clips as i32);
    v.set_s_max_age_days(s.max_age_days as i32);
    v.set_s_bookmark_backup_dir(s.bookmark_backup_dir.clone().into());
    v.set_s_bookmark_backup_include_text(s.bookmark_backup_include_text);
    v.set_s_bookmark_backup_failed(
        crate::bookmark_backup::current_status() == crate::bookmark_backup::BackupStatus::Failed,
    );
    crate::shortcuts::publish_settings_model(settings_win, &s);
    rewritten
}

/// Forward the header's About button to the main window, which owns the lazy
/// About window.
fn setup_about_forwarding(settings_win: &crate::SettingsWindow, main_ui: &crate::AppWindow) {
    let main_ui = main_ui.as_weak();
    let settings_win_weak = settings_win.as_weak();
    settings_win.on_about_clicked(move || {
        if let Some(settings_win) = settings_win_weak.upgrade() {
            crate::window::dismiss_tooltips(&settings_win);
        }
        if let Some(ui) = main_ui.upgrade() {
            ui.invoke_open_about();
        }
    });
}

/// Copy the shortcuts ledger and clip-rule help to the clipboard. Registered
/// as our own copy so the clipboard listener does not add it to history;
/// reports the result as a toast.
fn setup_shortcut_copy(
    settings_win: &crate::SettingsWindow,
    suppression: &std::sync::Arc<crate::paste::PasteSuppressionSet>,
) {
    fn spawn_copy(
        sw: &slint::Weak<crate::SettingsWindow>,
        suppression: &std::sync::Arc<crate::paste::PasteSuppressionSet>,
        text: String,
    ) {
        let suppression = suppression.clone();
        let sw = sw.clone();
        tokio::spawn(async move {
            crate::paste::register_suppression(&suppression, &text, "text");
            let result = crate::paste::write_content_to_clipboard(&text, "text", false).await;
            let _ = sw.upgrade_in_event_loop(move |win| {
                let translations = win.global::<crate::Translations>();
                match result {
                    Ok(()) => {
                        let message = translations.get_copied_to_clipboard();
                        show_toast_now(&win, message.as_str(), "info");
                    }
                    Err(e) => {
                        tracing::error!("clipboard copy failed: {e:#}");
                        let message = translations.get_copy_failed();
                        show_toast_now(&win, message.as_str(), "error");
                    }
                }
            });
        });
    }

    let sw = settings_win.as_weak();
    let shortcut_suppression = suppression.clone();
    settings_win.on_copy_shortcuts(move |text: slint::SharedString| {
        spawn_copy(&sw, &shortcut_suppression, text.to_string());
    });

    let sw = settings_win.as_weak();
    let rules_suppression = suppression.clone();
    settings_win.on_copy_clip_rules_help(move |text: slint::SharedString| {
        spawn_copy(&sw, &rules_suppression, text.to_string());
    });
}

/// Forward maintenance actions from the settings window to the main window.
fn setup_maintenance_forwarding(settings_win: &crate::SettingsWindow, main_ui: &crate::AppWindow) {
    let main_ui = main_ui.as_weak();
    settings_win.on_maintenance_action(move |key: slint::SharedString| {
        if let Some(ui) = main_ui.upgrade() {
            ui.invoke_maintenance_action(key);
        }
    });
}

/// When the settings window closes from inside the window (ESC), reset
/// settings-open so ESC and blur-to-tray work again on the main window, and
/// persist the size.
fn setup_settings_closing(
    settings_win: &crate::SettingsWindow,
    main_ui: &crate::AppWindow,
    settings: &std::rc::Rc<std::cell::RefCell<cliptoo_core::Settings>>,
    settings_path: &std::path::Path,
) {
    let main_ui = main_ui.as_weak();
    let sw = settings_win.as_weak();
    let s = settings.clone();
    let p = settings_path.to_path_buf();
    settings_win.on_settings_closing(move || {
        close_settings(&sw, &main_ui, &s, &p);
    });
}

/// Show the settings window from the toolbar button or Ctrl+,.
fn present_settings(
    win: &crate::SettingsWindow,
    main_ui: &crate::AppWindow,
    settings: &std::rc::Rc<std::cell::RefCell<cliptoo_core::Settings>>,
) {
    // Guard blur-to-tray while the settings window is visible; cleared when the
    // settings window closes.
    crate::window::dismiss_tooltips(main_ui);
    main_ui.set_settings_open(true);
    let main_height = main_ui.get_stored_height();
    // Always reopen on the Function page, regardless of where the user left
    // off.
    win.set_current_page("function".into());
    // Never adjusted: follow the main window's current height. An adjusted
    // height is restored from Settings instead.
    let height = {
        let s = settings.borrow();
        if s.settings_window_height_custom {
            s.settings_window_height.unwrap_or(main_height as f64) as f32
        } else {
            main_height
        }
    }
    .max(MIN_SETTINGS_HEIGHT);
    win.set_stored_height(height);
    win.set_opened_height(height);
    // preferred-* is only read by the backend the first time a window is shown,
    // so a reused window must be told the stored size explicitly.
    win.window().set_size(slint::LogicalSize {
        width: win.get_stored_width(),
        height,
    });
    win.show().ok();
    // Qt's show() doesn't raise a freshly-shown window; after a popup
    // (context/filter menu) closes it can restart under the main window.
    // Raise+activate so Settings always opens on top.
    crate::drag::lock_settings_above(win, main_ui);
    // forward-focus only seeds the scope on the first activation; clear any
    // control focus (e.g. a tab clicked before closing) left from last time.
    win.invoke_reset_focus();
}

/// Bring an already-open Settings window forward from any state: re-map it so
/// the compositor grants activation, then re-attach its transient parent to
/// main (show() can recreate the Qt window and drop it).
fn summon_settings(win: &crate::SettingsWindow, main_ui: &crate::AppWindow) {
    if ComponentHandle::window(win).is_visible() {
        let _ = ComponentHandle::hide(win);
    }
    let win = win.as_weak();
    let main = main_ui.as_weak();
    slint::Timer::single_shot(crate::window::SUMMON_REMAP_DELAY, move || {
        if let (Some(win), Some(main)) = (win.upgrade(), main.upgrade()) {
            // Settings may have closed during the unmap gap.
            if main.get_settings_open() && win.show().is_ok() {
                crate::drag::lock_settings_above(&win, &main);
            }
        }
    });
}

/// Show the current hotkey registration state and follow later changes, so a
/// failed bind reaches the Settings window instead of only the log.
fn setup_hotkey_status(
    settings_win: &crate::SettingsWindow,
    mut status_rx: tokio::sync::watch::Receiver<Option<crate::hotkeys::HotkeyStatus>>,
) {
    let sw = settings_win.as_weak();
    report_hotkey_status(&sw, *status_rx.borrow());
    tokio::spawn(async move {
        while status_rx.changed().await.is_ok() {
            report_hotkey_status(&sw, *status_rx.borrow());
        }
    });
}

/// Show the current backup failure state and follow later changes, so a
/// background write failure reaches the Settings window instead of only the log.
fn setup_backup_status(settings_win: &crate::SettingsWindow) {
    let sw = settings_win.as_weak();
    let mut rx = crate::bookmark_backup::subscribe_status();
    tokio::spawn(async move {
        loop {
            let failed = *rx.borrow_and_update() == crate::bookmark_backup::BackupStatus::Failed;
            let sw = sw.clone();
            let _ = sw.upgrade_in_event_loop(move |win| {
                win.global::<crate::SettingsValues>()
                    .set_s_bookmark_backup_failed(failed);
            });
            if rx.changed().await.is_err() {
                break;
            }
        }
    });
}

fn report_hotkey_status(
    sw: &slint::Weak<crate::SettingsWindow>,
    status: Option<crate::hotkeys::HotkeyStatus>,
) {
    let Some(status) = status else {
        return;
    };
    if status == crate::hotkeys::HotkeyStatus::Registered {
        let _ = sw.upgrade_in_event_loop(move |win| clear_hotkey_error(&win));
        return;
    }
    let _ = sw.upgrade_in_event_loop(move |win| {
        let message = match status {
            crate::hotkeys::HotkeyStatus::Invalid => {
                win.global::<crate::Translations>().get_err_hotkey_invalid()
            }
            _ => win.global::<crate::Translations>().get_err_hotkey_bind(),
        };
        show_toast_now(&win, message.as_str(), "error");
    });
}

/// Hide the hotkey error toast (invalid or failed bind), leaving any other
/// error toast untouched.
pub(super) fn clear_hotkey_error(win: &crate::SettingsWindow) {
    if !win.get_toast_visible() || win.get_toast_severity().as_str() != "error" {
        return;
    }
    let tr = win.global::<crate::Translations>();
    let message = win.get_toast_message();
    let invalid = tr.get_err_hotkey_invalid();
    let bind = tr.get_err_hotkey_bind();
    if message.as_str() == invalid.as_str() || message.as_str() == bind.as_str() {
        win.set_toast_visible(false);
    }
}

/// Register the Settings open handler. The window itself is built on the first
/// open, not at startup, so a session that never opens it never pays for it.
#[allow(clippy::too_many_arguments)]
pub fn register_settings(
    ui: &crate::AppWindow,
    slot: &crate::lazy_window::LazyWindow<crate::SettingsWindow>,
    settings: std::rc::Rc<std::cell::RefCell<cliptoo_core::Settings>>,
    dirs: crate::app_dirs::AppDirs,
    db: std::sync::Arc<cliptoo_core::db::DbPool>,
    hotkey_tx: tokio::sync::watch::Sender<String>,
    hotkey_status_rx: tokio::sync::watch::Receiver<Option<crate::hotkeys::HotkeyStatus>>,
    retention_tx: tokio::sync::watch::Sender<cliptoo_core::maintenance::RetentionConfig>,
    clip_state: std::sync::Arc<std::sync::Mutex<crate::clip_control::ClipControlState>>,
    image_preview_size: std::sync::Arc<std::sync::atomic::AtomicU32>,
    theme_fillers: crate::theme::ThemeFillers,
    suppression: std::sync::Arc<crate::paste::PasteSuppressionSet>,
) {
    let weak_ui = ui.as_weak();
    let slot = slot.clone();
    let summon_ui = ui.as_weak();
    let summon_slot = slot.clone();
    ui.on_open_settings(move || {
        let Some(ui) = weak_ui.upgrade() else {
            return;
        };
        let hotkey_status_rx = hotkey_status_rx.clone();
        let win = slot.get_or_create(|| {
            create_settings_window(
                &ui,
                &settings,
                &dirs,
                &db,
                hotkey_tx.clone(),
                hotkey_status_rx,
                retention_tx.clone(),
                clip_state.clone(),
                image_preview_size.clone(),
                theme_fillers.clone(),
                suppression.clone(),
            )
        });
        present_settings(&win, &ui, &settings);
    });
    ui.on_summon_settings(move || {
        let Some(ui) = summon_ui.upgrade() else {
            return;
        };
        let Some(win) = summon_slot.get() else {
            return;
        };
        summon_settings(&win, &ui);
    });
}

#[allow(clippy::too_many_arguments)]
fn create_settings_window(
    ui: &crate::AppWindow,
    settings: &std::rc::Rc<std::cell::RefCell<cliptoo_core::Settings>>,
    dirs: &crate::app_dirs::AppDirs,
    db: &std::sync::Arc<cliptoo_core::db::DbPool>,
    hotkey_tx: tokio::sync::watch::Sender<String>,
    hotkey_status_rx: tokio::sync::watch::Receiver<Option<crate::hotkeys::HotkeyStatus>>,
    retention_tx: tokio::sync::watch::Sender<cliptoo_core::maintenance::RetentionConfig>,
    clip_state: std::sync::Arc<std::sync::Mutex<crate::clip_control::ClipControlState>>,
    image_preview_size: std::sync::Arc<std::sync::atomic::AtomicU32>,
    theme_fillers: crate::theme::ThemeFillers,
    suppression: std::sync::Arc<crate::paste::PasteSuppressionSet>,
) -> crate::SettingsWindow {
    let settings_win = crate::SettingsWindow::new().expect("SettingsWindow creation");

    // Lock Settings above the main window and block main until it closes.
    crate::drag::make_settings_dialog(&settings_win, ui);
    // A lazily created window missed the startup theme fill; fill it before any
    // handler reads a token.
    crate::theme::fill_cached_theme(&settings_win.global::<crate::Theme>(), &settings.borrow());
    setup_hotkey_status(&settings_win, hotkey_status_rx);
    setup_backup_status(&settings_win);

    setup_close_persistence(&settings_win, ui, settings, &dirs.settings_path);
    if init_settings_properties(&settings_win, settings, &dirs.settings_path) {
        // The normalised values were written back; apply them to the running
        // app too so the controls and behaviour cannot disagree until restart.
        ui.set_quick_paste_mod(settings.borrow().quick_paste_modifier.clone().into());
        theme_apply::reapply_theme(
            &ui.as_weak(),
            &settings_win.as_weak(),
            settings,
            dirs.favicons_dir.clone(),
            db,
            theme_fillers.clone(),
        );
    }
    setup_maintenance_forwarding(&settings_win, ui);
    setup_about_forwarding(&settings_win, ui);
    setup_shortcut_copy(&settings_win, &suppression);
    crate::shortcuts::setup_commit(&settings_win, settings, &dirs.settings_path);
    pickers::setup_clear_accent(
        &settings_win,
        ui,
        settings,
        &dirs.settings_path,
        theme_fillers.clone(),
    );
    setup_settings_closing(&settings_win, ui, settings, &dirs.settings_path);
    pickers::setup_accent_picker(
        &settings_win,
        ui,
        settings,
        &dirs.settings_path,
        theme_fillers.clone(),
    );
    pickers::setup_font_picker(&settings_win, ui, settings, &dirs.settings_path);
    pickers::setup_bookmark_backup_picker(&settings_win);
    commit::setup_setting_commit(
        &settings_win,
        ui,
        settings,
        &dirs.settings_path,
        dirs.favicons_dir.clone(),
        dirs.thumbnails_dir.clone(),
        db,
        hotkey_tx,
        retention_tx,
        clip_state,
        image_preview_size,
        theme_fillers,
    );
    // Registered here, not at startup: both only forward actions from this
    // window, which cannot exist before it does.
    crate::stats_ui::setup_stats(&settings_win, db, &dirs.db_path);
    crate::maintenance::setup_manual_maintenance(ui, db, dirs, settings, &settings_win);

    settings_win
}
