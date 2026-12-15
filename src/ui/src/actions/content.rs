use slint::ComponentHandle;

use super::paste::report_missing_clip;
use super::toast::show_paste_error;
use super::{ClipDeps, show_main_toast};

/// Strip rich-text markup so Format transforms the text the user sees, not
/// RTF control words or HTML tags.
fn content_for_transform(content: String, clip_type: &str) -> String {
    match clip_type {
        "rtf" => cliptoo_core::content::strip_rtf(&content),
        "html" => cliptoo_core::content::strip_html(&content),
        _ => content,
    }
}

/// Wire the copy, transform and send-to callbacks.
pub(super) fn setup_handlers(
    ui: &crate::AppWindow,
    deps: &ClipDeps,
    settings: &std::rc::Rc<std::cell::RefCell<cliptoo_core::Settings>>,
    tray_available: &std::rc::Rc<std::cell::Cell<bool>>,
) {
    // ── Copy clip to the clipboard without pasting (Ctrl+C) ─────────────
    {
        let copy_deps = deps.clone();
        let copy_settings = settings.clone();
        ui.on_copy_clip(move |id: i32| {
            let deps = copy_deps.clone();
            // Same rich/plain choice a paste would make, read per activation so
            // a settings change applies without a restart.
            let offer_rich = !copy_settings.borrow().paste_as_plain_text;
            tokio::spawn(async move {
                match deps
                    .db
                    .with(|conn| {
                        cliptoo_core::db::queries::get_clip_content_type_and_hash(conn, id as i64)
                    })
                    .await
                {
                    Ok((content, clip_type, _hash)) => {
                        // Keep the clipboard listener from re-ingesting our write.
                        crate::paste::register_suppression(&deps.suppression, &content, &clip_type);
                        if let Err(e) = crate::paste::write_content_to_clipboard(
                            &content, &clip_type, offer_rich,
                        )
                        .await
                        {
                            tracing::error!("Copy error: {e}");
                            let ui = deps.ui.clone();
                            let _ = ui.upgrade_in_event_loop(move |ui| {
                                let message = ui.global::<crate::Translations>().get_err_copy();
                                show_main_toast(&ui, &message, "error");
                            });
                        }
                    }
                    Err(e) => report_missing_clip(&deps, id, &e),
                }
            });
        });
    }

    // ── Transform clip ───────────────────────────────────────────────────
    {
        let transform_deps = deps.clone();
        let transform_settings = settings.clone();
        let transform_tray = std::rc::Rc::clone(tray_available);
        ui.on_transform_clip(move |id: i32, key: slint::SharedString| {
            let deps = transform_deps.clone();
            let key = key.to_string();
            let keep_open =
                !transform_settings.borrow().always_close_to_tray || !transform_tray.get();
            tokio::spawn(async move {
                match deps
                    .db
                    .with(|conn| {
                        cliptoo_core::db::queries::get_clip_content_type_and_hash(conn, id as i64)
                    })
                    .await
                {
                    Ok((content, clip_type, _hash)) => {
                        let plain = content_for_transform(content, &clip_type);
                        let transformed = cliptoo_core::transform::transform(&plain, &key);
                        if let Err(e) = crate::paste::paste_content(
                            &transformed,
                            "text",
                            &deps.suppression,
                            &deps.ui,
                            false,
                            keep_open,
                        )
                        .await
                        {
                            tracing::error!("Transform paste error (key={key}): {e}");
                            show_paste_error(&deps.ui, &e);
                        }
                    }
                    Err(e) => report_missing_clip(&deps, id, &e),
                }
            });
        });
    }

    // ── Send to app ──────────────────────────────────────────────────────
    {
        let sendto_deps = deps.clone();
        let sendto_settings = settings.clone();
        ui.on_send_to_clip(move |id: i32, app_index: i32| {
            let deps = sendto_deps.clone();
            let resolved_path = usize::try_from(app_index).ok().and_then(|index| {
                sendto_settings
                    .borrow()
                    .send_to_apps
                    .get(index)
                    .map(|a| a.path.clone())
            });
            let Some(resolved_path) = resolved_path else {
                tracing::warn!("Send-to index {app_index} is no longer in settings");
                return;
            };
            tokio::spawn(async move {
                match deps
                    .db
                    .with(|conn| cliptoo_core::db::queries::get_clip_content(conn, id as i64))
                    .await
                {
                    Ok(content) => {
                        if let Err(e) =
                            cliptoo_core::send_to::send_to(&resolved_path, &content).await
                        {
                            tracing::error!("Send-to error (app='{resolved_path}'): {e}");
                            let ui = deps.ui.clone();
                            let _ = ui.upgrade_in_event_loop(move |ui| {
                                let message = ui.global::<crate::Translations>().get_err_open_app();
                                show_main_toast(&ui, &message, "error");
                            });
                        }
                    }
                    Err(e) => report_missing_clip(&deps, id, &e),
                }
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::content_for_transform;

    #[test]
    fn transform_strips_rich_markup() {
        assert_eq!(
            content_for_transform("<p>hello</p>".to_string(), "html"),
            "hello"
        );
        assert_eq!(
            content_for_transform(r"{\rtf1\ansi hello}".to_string(), "rtf"),
            "hello"
        );
        assert_eq!(
            content_for_transform("<p>hello</p>".to_string(), "text"),
            "<p>hello</p>"
        );
    }
}
