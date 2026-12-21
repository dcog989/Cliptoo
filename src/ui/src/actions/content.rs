use anyhow::{Context, Result, bail};
use cliptoo_core::db::models::ClipType;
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

/// `www.` links have no scheme, so prepend HTTPS for xdg-open.
fn link_target(content: &str) -> String {
    let trimmed = content.trim();
    if trimmed
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("www."))
    {
        format!("https://{trimmed}")
    } else {
        trimmed.to_string()
    }
}

fn expand_home(path: &str) -> String {
    let Some(home) = dirs::home_dir() else {
        return path.to_string();
    };
    if path == "~" {
        return home.display().to_string();
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return home.join(rest).display().to_string();
    }
    path.to_string()
}

fn open_path(path: &str) -> Result<()> {
    if path.is_empty() {
        bail!("open: empty path");
    }
    let target = expand_home(path);
    let path = std::path::Path::new(&target);
    if !path.exists() {
        bail!("open: path does not exist: {}", path.display());
    }
    crate::external::try_open_with_default(&target)
        .with_context(|| format!("open {}", path.display()))
}

fn open_paths(content: &str) -> Result<()> {
    let paths: Vec<&str> = content.lines().filter(|line| !line.is_empty()).collect();
    if paths.is_empty() {
        bail!("open: clip has no paths");
    }
    // Open every copied file; report the first failure once.
    let mut first_error: Option<anyhow::Error> = None;
    for path in paths {
        if let Err(e) = open_path(path)
            && first_error.is_none()
        {
            first_error = Some(e);
        }
    }
    first_error.map_or(Ok(()), Err)
}

async fn open_temp_file(content: &str, extension: &str) -> Result<()> {
    let template = format!("cliptoo_open_{{}}.{extension}");
    cliptoo_core::temp::launch_with_temp_files(&[(&template, content.as_bytes())], |paths| {
        crate::external::try_open_with_default(&paths[0].to_string_lossy())
            .with_context(|| format!("open {}", paths[0].display()))
    })
    .await
}

async fn open_in_default_app(content: &str, clip_type: &str) -> Result<()> {
    let kind = ClipType::parse(clip_type);
    if kind.is_file_clip() {
        return open_paths(content);
    }
    match kind {
        ClipType::Link => {
            let target = link_target(content);
            crate::external::try_open_with_default(&target)
                .with_context(|| format!("open {target}"))
        }
        ClipType::FilePath => open_path(content),
        ClipType::Rtf => open_temp_file(content, "rtf").await,
        ClipType::Html => open_temp_file(content, "html").await,
        _ => open_temp_file(content, "txt").await,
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
            let trim_whitespace = transform_settings.borrow().trim_whitespace_on_paste;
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
                            trim_whitespace,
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

    // ── Open in default app ──────────────────────────────────────────────
    {
        let open_deps = deps.clone();
        ui.on_open_in_default_app(move |id: i32| {
            let deps = open_deps.clone();
            tokio::spawn(async move {
                match deps
                    .db
                    .with(|conn| {
                        cliptoo_core::db::queries::get_clip_content_type_and_hash(conn, id as i64)
                    })
                    .await
                {
                    Ok((content, clip_type, _hash)) => {
                        if let Err(e) = open_in_default_app(&content, &clip_type).await {
                            tracing::error!("Open in default app error (clip {id}): {e}");
                            let ui = deps.ui.clone();
                            let _ = ui.upgrade_in_event_loop(move |ui| {
                                let message =
                                    ui.global::<crate::Translations>().get_err_open_default();
                                show_main_toast(&ui, &message, "error");
                            });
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
        let resolve_path = move |app_index: i32| {
            usize::try_from(app_index).ok().and_then(|index| {
                sendto_settings
                    .borrow()
                    .send_to_apps
                    .get(index)
                    .map(|a| a.path.clone())
            })
        };
        let resolve_path_many = resolve_path.clone();
        ui.on_send_to_clip(move |id: i32, app_index: i32| {
            let deps = sendto_deps.clone();
            let Some(resolved_path) = resolve_path(app_index) else {
                tracing::warn!("Send-to index {app_index} is no longer in settings");
                return;
            };
            spawn_send_to(deps, resolved_path, vec![id]);
        });
        let sendto_many_deps = deps.clone();
        ui.on_send_to_clips(move |ids: slint::SharedString, app_index: i32| {
            let deps = sendto_many_deps.clone();
            let ids = super::delete::parse_selection_ids(ids.as_str());
            if ids.is_empty() {
                return;
            }
            let Some(resolved_path) = resolve_path_many(app_index) else {
                tracing::warn!("Send-to index {app_index} is no longer in settings");
                return;
            };
            spawn_send_to(deps, resolved_path, ids);
        });
    }
}

/// Fetch the given clips in order and hand them to the app as separate temp
/// files. Multi-selection sends every selected clip in one launch so tools
/// like Meld can compare them and editors open all of them.
fn spawn_send_to(deps: ClipDeps, app_path: String, ids: Vec<i32>) {
    tokio::spawn(async move {
        let fetched = deps
            .db
            .with(|conn| {
                let mut contents = Vec::with_capacity(ids.len());
                for id in &ids {
                    contents.push(cliptoo_core::db::queries::get_clip_content(
                        conn, *id as i64,
                    )?);
                }
                Ok(contents)
            })
            .await;
        match fetched {
            Ok(contents) => {
                let refs: Vec<&str> = contents.iter().map(String::as_str).collect();
                if let Err(e) = cliptoo_core::send_to::send_to_many(&app_path, &refs).await {
                    tracing::error!("Send-to error (app='{app_path}'): {e}");
                    let ui = deps.ui.clone();
                    let _ = ui.upgrade_in_event_loop(move |ui| {
                        let message = ui.global::<crate::Translations>().get_err_open_app();
                        show_main_toast(&ui, &message, "error");
                    });
                }
            }
            Err(e) => report_missing_clip(&deps, ids[0], &e),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{content_for_transform, link_target};

    #[test]
    fn link_target_adds_https_to_www_and_leaves_schemes_alone() {
        assert_eq!(
            link_target("www.example.com/path"),
            "https://www.example.com/path"
        );
        assert_eq!(link_target("  HTTPS://example.com"), "HTTPS://example.com");
        assert_eq!(
            link_target("mailto:user@example.com"),
            "mailto:user@example.com"
        );
    }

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
