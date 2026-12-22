use super::delete::selection_ids;
use super::show_main_toast;
use super::toast::show_paste_error;
use slint::ComponentHandle;

use super::{ClipDeps, helpers};

/// Join selected clips into one clipboard payload and paste it. Text clips
/// are newline-joined; rich clips contribute their visible text so a mixed
/// selection never writes malformed markup; when every clip is a file clip the
/// payload stays a multi-path file clip so `text/uri-list` is offered too.
async fn paste_selection_clips(
    deps: ClipDeps,
    view: helpers::ViewState,
    ids: Vec<i32>,
    paste_plain: bool,
    trim_whitespace: bool,
    moves_top: bool,
    keep_open: bool,
) {
    let fetched = deps
        .db
        .with(|conn| {
            let mut parts = Vec::with_capacity(ids.len());
            let mut all_files = true;
            for id in &ids {
                let (content, clip_type, _hash) =
                    cliptoo_core::db::queries::get_clip_content_type_and_hash(conn, *id as i64)
                        .map_err(|e| {
                            anyhow::anyhow!("clip {id} is no longer in the database: {e}")
                        })?;
                all_files &= cliptoo_core::db::models::ClipType::parse(&clip_type).is_file_clip();
                let content = match clip_type.as_str() {
                    "rtf" => cliptoo_core::content::strip_rtf(&content),
                    "html" => cliptoo_core::content::strip_html(&content),
                    _ => content,
                };
                parts.push(content);
            }
            Ok((parts, all_files))
        })
        .await;
    let (parts, all_files) = match fetched {
        Ok(fetched) => fetched,
        Err(e) => {
            tracing::warn!("paste selection: {e:#}");
            if let Some(ui) = deps.ui.upgrade() {
                let message = ui.global::<crate::Translations>().get_clip_gone();
                show_main_toast(&ui, &message, "warn");
            }
            helpers::refresh_clips_live(
                &deps.db,
                &deps.ui,
                &deps.thumbs,
                &deps.favicons,
                &deps.tag_prefix,
            );
            return;
        }
    };

    let payload = cliptoo_core::content::normalize_line_endings(&parts.join("\n"));
    let clip_type = if all_files { "file_generic" } else { "text" };
    // Reverse order so the first selected row ends up on top when pasting
    // moves the clips back to the top of the history.
    let recorded = deps
        .db
        .with(|conn| {
            for id in ids.iter().rev() {
                cliptoo_core::db::queries::record_paste(conn, *id as i64, moves_top)?;
            }
            Ok(())
        })
        .await
        .is_ok();
    if recorded {
        crate::bookmark_backup::request(&deps.db);
    }

    if let Err(e) = crate::paste::paste_content(
        &payload,
        clip_type,
        &deps.suppression,
        &deps.ui,
        paste_plain,
        trim_whitespace,
        keep_open,
    )
    .await
    {
        tracing::error!("Paste error: {e}");
        show_paste_error(&deps.ui, &e);
    }
    if moves_top {
        deps.refresh(&view).await;
    }
}

/// Paste one clip: count it, write the clipboard, then refresh the list. The
/// refresh runs last so the paste keystroke is not delayed by rebuilding up to
/// a page of thumbnail images.
pub(super) async fn paste_clip(
    deps: ClipDeps,
    view: helpers::ViewState,
    id: i32,
    paste_plain: bool,
    trim_whitespace: bool,
    moves_top: bool,
    keep_open: bool,
) {
    let recorded = deps
        .db
        .with(|conn| cliptoo_core::db::queries::record_paste(conn, id as i64, moves_top))
        .await
        .is_ok();
    if recorded {
        crate::bookmark_backup::request(&deps.db);
    }
    let result = deps
        .db
        .with(|conn| cliptoo_core::db::queries::get_clip_content_type_and_hash(conn, id as i64))
        .await;
    match result {
        Ok((content, clip_type, _hash)) => {
            if let Err(e) = crate::paste::paste_content(
                &content,
                &clip_type,
                &deps.suppression,
                &deps.ui,
                paste_plain,
                trim_whitespace,
                keep_open,
            )
            .await
            {
                tracing::error!("Paste error: {e}");
                show_paste_error(&deps.ui, &e);
            }
        }
        // A retention pass can delete a row while the window still lists it;
        // re-query so the row disappears instead of the click doing nothing.
        Err(e) => {
            report_missing_clip(&deps, id, &e);
            return;
        }
    }
    if moves_top {
        deps.refresh(&view).await;
    }
}

/// A clip the window still lists was deleted from the DB (scheduled
/// retention). Re-query the current view and tell the user why nothing pasted.
pub(super) fn report_missing_clip(deps: &ClipDeps, id: i32, error: &anyhow::Error) {
    tracing::warn!("clip {id} is no longer in the database: {error}");
    helpers::refresh_clips_live(
        &deps.db,
        &deps.ui,
        &deps.thumbs,
        &deps.favicons,
        &deps.tag_prefix,
    );
    let _ = deps.ui.upgrade_in_event_loop(|ui| {
        let message = ui.global::<crate::Translations>().get_clip_gone();
        show_main_toast(&ui, &message, "warn");
    });
}

/// Wire the click/Enter and paste-as callbacks.
pub(super) fn setup_handlers(
    ui: &crate::AppWindow,
    deps: &ClipDeps,
    settings: &std::rc::Rc<std::cell::RefCell<cliptoo_core::Settings>>,
    tray_available: &std::rc::Rc<std::cell::Cell<bool>>,
) {
    // ── Item activated (paste on click / Enter) ─────────────────────────
    {
        let paste_deps = deps.clone();
        let paste_settings = settings.clone();
        let paste_tray = std::rc::Rc::clone(tray_available);
        ui.on_item_activated(move |id: i32| {
            let deps = paste_deps.clone();
            let settings = paste_settings.clone();
            // Read on the UI thread (Rc<RefCell> is not Send); the settings are
            // consumed as plain bools inside the spawned task. Re-read per
            // activation so a setting change applies without a restart.
            let moves_top = settings.borrow().paste_moves_clip_to_top;
            let paste_plain = settings.borrow().paste_as_plain_text;
            let trim_whitespace = settings.borrow().trim_whitespace_on_paste;
            let keep_open = !settings.borrow().always_close_to_tray || !paste_tray.get();
            let view = helpers::current_view_state(&deps.ui);
            tokio::spawn(paste_clip(
                deps,
                view,
                id,
                paste_plain,
                trim_whitespace,
                moves_top,
                keep_open,
            ));
        });
    }

    // ── Paste the multi-selection (Enter, click, context menu) ──────────
    {
        let ps_deps = deps.clone();
        let ps_settings = settings.clone();
        let ps_tray = std::rc::Rc::clone(tray_available);
        ui.on_paste_selection(
            move |lo: i32,
                  hi: i32,
                  added: slint::SharedString,
                  removed: slint::SharedString,
                  mode: slint::SharedString| {
                let deps = ps_deps.clone();
                let ids = selection_ids(&deps.ui, lo, hi, &added, &removed);
                if ids.is_empty() {
                    return;
                }
                let paste_plain = if mode.is_empty() {
                    ps_settings.borrow().paste_as_plain_text
                } else {
                    mode.as_str() == "plain"
                };
                let moves_top = ps_settings.borrow().paste_moves_clip_to_top;
                let trim_whitespace = ps_settings.borrow().trim_whitespace_on_paste;
                let keep_open = !ps_settings.borrow().always_close_to_tray || !ps_tray.get();
                let view = helpers::current_view_state(&deps.ui);
                if ids.len() == 1 {
                    tokio::spawn(paste_clip(
                        deps,
                        view,
                        ids[0],
                        paste_plain,
                        trim_whitespace,
                        moves_top,
                        keep_open,
                    ));
                } else {
                    tokio::spawn(paste_selection_clips(
                        deps,
                        view,
                        ids,
                        paste_plain,
                        trim_whitespace,
                        moves_top,
                        keep_open,
                    ));
                }
            },
        );
    }

    // ── Paste as rich/plain (per-clip override from the context menu) ─────
    // RTF/HTML clips expose the rich/plain pair; file clips expose only
    // "plain", which pastes the path as text instead of offering
    // `text/uri-list`. The choice bypasses the global "paste as plain text"
    // toggle for this one paste.
    {
        let pas_deps = deps.clone();
        let pas_settings = settings.clone();
        let pas_tray = std::rc::Rc::clone(tray_available);
        ui.on_paste_as(move |id: i32, mode: slint::SharedString| {
            let deps = pas_deps.clone();
            // Same bookkeeping as a normal paste: always count it, and reorder
            // the list when the "paste moves clip to top" setting is on.
            let moves_top = pas_settings.borrow().paste_moves_clip_to_top;
            let trim_whitespace = pas_settings.borrow().trim_whitespace_on_paste;
            let keep_open = !pas_settings.borrow().always_close_to_tray || !pas_tray.get();
            let paste_plain = mode == "plain";
            let view = helpers::current_view_state(&deps.ui);
            tokio::spawn(paste_clip(
                deps,
                view,
                id,
                paste_plain,
                trim_whitespace,
                moves_top,
                keep_open,
            ));
        });
    }
}
