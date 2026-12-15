use slint::ComponentHandle;

/// Show a toast on the main window. Severity is "info" | "warn" | "error".
pub(crate) fn show_main_toast(ui: &crate::AppWindow, message: &str, severity: &str) {
    show_main_toast_action(ui, message, severity, "");
}

/// Show a toast with one action button (e.g. "Undo"). The action callback is
/// wired per window (AppWindow's toast action is the delete undo).
pub(crate) fn show_main_toast_action(
    ui: &crate::AppWindow,
    message: &str,
    severity: &str,
    action_label: &str,
) {
    ui.set_toast_visible(false);
    ui.set_toast_message(message.into());
    ui.set_toast_severity(severity.into());
    ui.set_toast_action_label(action_label.into());
    ui.set_toast_visible(true);
    ui.invoke_restart_toast();
}

/// A paste failed, likely after the window was already hidden for it. Bring
/// the window back and show the error; a log line alone leaves the user with a
/// vanished window and no paste.
pub(super) fn show_paste_error(ui: &slint::Weak<crate::AppWindow>, error: &anyhow::Error) {
    tracing::error!("Paste failed: {error:#}");
    let ui = ui.clone();
    let _ = ui.upgrade_in_event_loop(move |ui| {
        crate::window::summon_window(&ui);
        let message = ui.global::<crate::Translations>().get_err_paste();
        show_main_toast(&ui, &message, "error");
    });
}
