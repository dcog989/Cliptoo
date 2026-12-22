//! Native picker dialogs and the accent "Clear" handler. Each picker runs a
//! child process (python3/PyQt6 for fonts, kdialog for colors) and applies the
//! result to settings and the live theme.

use std::sync::atomic::{AtomicU64, Ordering};

use slint::ComponentHandle;

use super::theme_apply::{
    apply_theme_to_windows, fill_every_window, next_theme_request, theme_request_is_current,
};

/// Bumped when an accent dialog opens. A dialog result is applied only when it
/// is still the newest request, so closing two overlapping dialogs cannot let
/// the older one win.
static ACCENT_PICKER_REQUEST: AtomicU64 = AtomicU64::new(0);

/// Clear accent: empty accent_color means "use the OS default accent".
pub(super) fn setup_clear_accent(
    settings_win: &crate::SettingsWindow,
    main_ui: &crate::AppWindow,
    settings: &std::rc::Rc<std::cell::RefCell<cliptoo_core::Settings>>,
    settings_path: &std::path::Path,
    fillers: crate::theme::ThemeFillers,
) {
    let sw = settings_win.as_weak();
    let settings_ui = main_ui.as_weak();
    let s = settings.clone();
    let p = settings_path.to_path_buf();
    settings_win.on_clear_accent_color(move || {
        // Clear synchronously: the swatch and any save made before the theme
        // lookup finishes must see the cleared value.
        s.borrow_mut().accent_color = String::new();
        let request = next_theme_request();
        let sw = sw.clone();
        let settings_ui = settings_ui.clone();
        let p = p.clone();
        let fillers = fillers.clone();
        let s = s.clone();
        // Runs on the UI thread, so the live settings can be saved directly and
        // no other save can interleave with it.
        if let Err(e) = slint::spawn_local(async move {
            let snapshot = s.borrow().clone();
            let (is_dark, system_accent) = crate::theme::resolve_theme(&snapshot).await;
            if theme_request_is_current(request) {
                crate::theme::cache_resolved_theme(is_dark, system_accent);
                let swatch = crate::theme::default_accent_color();
                fill_every_window(
                    &settings_ui,
                    &sw,
                    &snapshot,
                    is_dark,
                    system_accent,
                    &fillers,
                    |t| crate::theme::fill_theme(t, &snapshot, is_dark, system_accent),
                );
                if let Some(win) = sw.upgrade() {
                    let g = win.global::<crate::SettingsValues>();
                    g.set_s_accent_color(swatch);
                    g.set_s_accent_custom(false);
                }
            }
            // Save the live settings, not the snapshot: a change made while the
            // theme resolved must not be overwritten.
            let _ = s.borrow().save(&p);
        }) {
            tracing::warn!("clear-accent: failed to schedule on the event loop: {e}");
        }
    });
}

/// Font picker — native KDE font dialog via Qt (PyQt6).
///
/// The dialog runs in a child `python3` process; the blocking `.output()` call
/// runs on a background thread so the app stays responsive while the dialog is
/// open. `slint::spawn_local` polls the continuation on the UI thread, which
/// is what lets it capture the non-Send `Rc<RefCell<Settings>>`. A missing or
/// failing python3/PyQt6 is logged and surfaced via the settings toast instead
/// of silently doing nothing; cancelling the dialog is not an error.
pub(super) fn setup_font_picker(
    settings_win: &crate::SettingsWindow,
    main_ui: &crate::AppWindow,
    settings: &std::rc::Rc<std::cell::RefCell<cliptoo_core::Settings>>,
    settings_path: &std::path::Path,
) {
    let sw = settings_win.as_weak();
    let settings_ui = main_ui.as_weak();
    let s = settings.clone();
    let p = settings_path.to_path_buf();
    settings_win.on_font_picker(move || {
        let script = r#"
from PyQt6.QtWidgets import QApplication, QFontDialog
app = QApplication([])
font, ok = QFontDialog.getFont()
if ok:
    print(font.family())
"#;
        let sw = sw.clone();
        let settings_ui = settings_ui.clone();
        let s = s.clone();
        let p = p.clone();
        // The callback fires from the event loop, so spawning can only fail
        // if it is shutting down; ignore the JoinHandle (dropping it does not
        // cancel the future) but surface the rare spawn error.
        if let Err(e) = slint::spawn_local(async move {
            let result = tokio::task::spawn_blocking(move || {
                std::process::Command::new("python3")
                    .arg("-c")
                    .arg(script)
                    .output()
            })
            .await;

            // A successful run prints the family on stdout; anything else
            // (missing python3/PyQt6, a non-zero exit, a cancelled dialog)
            // yields "". The failure cases are distinguished from a plain
            // cancel so they can be surfaced.
            let (family, error): (String, Option<String>) = match result {
                Ok(Ok(output)) if output.status.success() => (
                    String::from_utf8_lossy(&output.stdout).trim().to_string(),
                    None,
                ),
                Ok(Ok(output)) => (
                    String::new(),
                    Some(format!(
                        "python3 exited {}: {}",
                        output.status,
                        String::from_utf8_lossy(&output.stderr).trim()
                    )),
                ),
                Ok(Err(e)) => (String::new(), Some(format!("failed to run python3: {e}"))),
                Err(e) => (
                    String::new(),
                    Some(format!("font picker task panicked: {e}")),
                ),
            };
            if let Some(err) = error.as_ref() {
                tracing::warn!("font-picker: {err}");
            }

            if family.is_empty() {
                if error.is_some()
                    && let Some(win) = sw.upgrade()
                {
                    let message = win.global::<crate::Translations>().get_err_font_picker();
                    crate::settings::show_toast(&sw, &message, "error");
                }
                return;
            }

            {
                let mut settings = s.borrow_mut();
                settings.font_family.clone_from(&family);
                let _ = settings.save(&p);
            }
            apply_theme_to_windows(&settings_ui, &sw, |t| {
                t.set_font_family(crate::theme::content_font_family(&family).into());
            });
            if let Some(win) = sw.upgrade() {
                win.global::<crate::SettingsValues>()
                    .set_s_font_family(family.as_str().into());
            }
        }) {
            tracing::warn!("font-picker: failed to schedule on the event loop: {e}");
        }
    });
}

/// Normalize a color-dialog result to an uppercase `#RRGGBB` string, returning
/// `None` when the output is not a 6-digit hex color (e.g. the user cancelled).
fn normalize_picker_hex(raw: &str) -> Option<String> {
    let hex = raw.trim().trim_start_matches('#');
    if hex.len() == 6 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(format!("#{}", hex.to_ascii_uppercase()))
    } else {
        None
    }
}

/// Accent color picker — native KDE color dialog via `kdialog --getcolor`.
///
/// The dialog runs in a child `kdialog` process; the blocking `.output()` call
/// runs on a background thread so the app stays responsive while the dialog is
/// open. `slint::spawn_local` polls the continuation on the UI thread, which
/// is what lets it capture the non-Send `Rc<RefCell<Settings>>`. Cancelling the
/// dialog is not an error; a launch failure is logged and surfaced via the
/// settings toast instead of silently doing nothing.
pub(super) fn setup_accent_picker(
    settings_win: &crate::SettingsWindow,
    main_ui: &crate::AppWindow,
    settings: &std::rc::Rc<std::cell::RefCell<cliptoo_core::Settings>>,
    settings_path: &std::path::Path,
    fillers: crate::theme::ThemeFillers,
) {
    let sw = settings_win.as_weak();
    let settings_ui = main_ui.as_weak();
    let s = settings.clone();
    let p = settings_path.to_path_buf();
    settings_win.on_accent_picker(move || {
        let sw = sw.clone();
        let settings_ui = settings_ui.clone();
        let s = s.clone();
        let p = p.clone();
        let fillers = fillers.clone();
        // Preselect the colour currently shown on the swatch. When "Clear" is
        // active this is the resolved OS/default accent, so the dialog still
        // opens on the colour the user actually sees.
        let current = sw.upgrade().map(|win| {
            let c = win.global::<crate::SettingsValues>().get_s_accent_color();
            format!("#{:02X}{:02X}{:02X}", c.red(), c.green(), c.blue())
        });
        let title = sw
            .upgrade()
            .map(|win| {
                win.global::<crate::Translations>()
                    .get_accent_picker_title()
                    .to_string()
            })
            .unwrap_or_else(|| "Cliptoo accent".to_string());
        let request = ACCENT_PICKER_REQUEST.fetch_add(1, Ordering::Relaxed) + 1;
        if let Err(e) = slint::spawn_local(async move {
            let result = tokio::task::spawn_blocking(move || {
                let mut cmd = std::process::Command::new("kdialog");
                cmd.arg("--title").arg(title);
                if let Some(current) = current.as_deref() {
                    cmd.arg("--default").arg(current);
                }
                cmd.arg("--getcolor").output()
            })
            .await;

            // A successful run prints `#rrggbb`; a cancelled dialog exits
            // non-zero with nothing on stderr. A missing hex is treated as a
            // cancel; only genuine launch/output errors are surfaced.
            let (hex, error): (Option<String>, Option<String>) = match result {
                Ok(Ok(output)) if output.status.success() => (
                    normalize_picker_hex(&String::from_utf8_lossy(&output.stdout)),
                    None,
                ),
                Ok(Ok(output)) => {
                    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
                    (
                        None,
                        if stderr.is_empty() {
                            None
                        } else {
                            Some(format!("kdialog exited {}: {stderr}", output.status))
                        },
                    )
                }
                Ok(Err(e)) => (None, Some(format!("failed to run kdialog: {e}"))),
                Err(e) => (None, Some(format!("accent picker task panicked: {e}"))),
            };
            if let Some(err) = error.as_ref() {
                tracing::warn!("accent-picker: {err}");
            }

            // A newer dialog replaced this one while it was open; its result is
            // the one the user is waiting for.
            if ACCENT_PICKER_REQUEST.load(Ordering::Relaxed) != request {
                return;
            }
            let Some(hex) = hex else {
                if error.is_some()
                    && let Some(win) = sw.upgrade()
                {
                    let message = win.global::<crate::Translations>().get_err_color_picker();
                    crate::settings::show_toast(&sw, &message, "error");
                }
                return;
            };
            // Invalidate any in-flight theme re-resolve that snapshotted the
            // previous accent; this apply is newer.
            next_theme_request();

            {
                let mut settings = s.borrow_mut();
                settings.accent_color.clone_from(&hex);
                let _ = settings.save(&p);
            }
            let snapshot = s.borrow().clone();
            let (is_dark, _) = crate::theme::cached_resolved_theme();
            // The resolved cache still holds the old OS accent when the previous
            // accent was empty. Replace it with the picked colour, or the editor
            // (which re-fills from the cache on open) shows the OS accent.
            crate::theme::cache_resolved_theme(is_dark, None);
            fill_every_window(&settings_ui, &sw, &snapshot, is_dark, None, &fillers, |t| {
                crate::theme::fill_accent(t, &snapshot, is_dark, None)
            });
            if let Some(win) = sw.upgrade() {
                let g = win.global::<crate::SettingsValues>();
                g.set_s_accent_color(crate::theme::accent_hex_to_color(&hex));
                g.set_s_accent_custom(true);
            }
        }) {
            tracing::warn!("accent-picker: failed to schedule on the event loop: {e}");
        }
    });
}

/// Auto Backup folder picker — native KDE folder dialog via kdialog.
/// The result is applied through the normal `setting-changed` path so the
/// debounced save and the immediate backup request run once.
pub(super) fn setup_bookmark_backup_picker(settings_win: &crate::SettingsWindow) {
    let sw = settings_win.as_weak();
    settings_win.on_backup_folder_picker(move || {
        let Some(win) = sw.upgrade() else {
            return;
        };
        let title = win
            .global::<crate::Translations>()
            .get_bookmark_backup_picker_title()
            .to_string();
        let start = win
            .global::<crate::SettingsValues>()
            .get_s_bookmark_backup_dir()
            .to_string();
        let sw = sw.clone();
        if let Err(e) = slint::spawn_local(async move {
            let result = tokio::task::spawn_blocking(move || {
                let mut cmd = std::process::Command::new("kdialog");
                cmd.arg("--title").arg(title);
                cmd.arg("--getexistingdirectory");
                let start = start.trim();
                if !start.is_empty() {
                    cmd.arg(start);
                }
                cmd.output()
            })
            .await;

            let (path, error): (Option<String>, Option<String>) = match result {
                Ok(Ok(output)) if output.status.success() => {
                    let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
                    if path.is_empty() {
                        (None, None)
                    } else if std::path::Path::new(&path).is_dir() {
                        (Some(path), None)
                    } else {
                        (
                            None,
                            Some(format!("kdialog returned a non-directory path: {path}")),
                        )
                    }
                }
                Ok(Ok(output)) => {
                    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
                    (
                        None,
                        if stderr.is_empty() {
                            None
                        } else {
                            Some(format!("kdialog exited {}: {stderr}", output.status))
                        },
                    )
                }
                Ok(Err(e)) => (None, Some(format!("failed to run kdialog: {e}"))),
                Err(e) => (
                    None,
                    Some(format!("automatic backup folder picker task panicked: {e}")),
                ),
            };
            if let Some(err) = error.as_ref() {
                tracing::warn!("auto-backup-picker: {err}");
            }
            if let Some(path) = path
                && let Some(win) = sw.upgrade()
            {
                let path_shared = slint::SharedString::from(path.as_str());
                win.global::<crate::SettingsValues>()
                    .set_s_bookmark_backup_dir(path_shared.clone());
                win.invoke_setting_changed(
                    slint::SharedString::from("bookmark_backup_dir"),
                    path_shared,
                );
            } else if error.is_some()
                && let Some(win) = sw.upgrade()
            {
                let message = win
                    .global::<crate::Translations>()
                    .get_err_bookmark_backup_picker();
                crate::settings::show_toast(&sw, message.as_str(), "error");
            }
        }) {
            tracing::warn!("auto-backup-picker: failed to schedule on the event loop: {e}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::normalize_picker_hex;

    #[test]
    fn normalize_picker_hex_accepts_hex_and_rejects_cancel() {
        assert_eq!(
            normalize_picker_hex("#7c6ee6\n").as_deref(),
            Some("#7C6EE6")
        );
        assert_eq!(normalize_picker_hex("7C6EE6").as_deref(), Some("#7C6EE6"));
        assert_eq!(normalize_picker_hex(""), None);
        assert_eq!(normalize_picker_hex("#12345"), None);
        assert_eq!(normalize_picker_hex("#gggggg"), None);
    }
}
