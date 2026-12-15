use std::sync::Arc;

use slint::ComponentHandle;

use super::ClipDeps;
use super::paste::report_missing_clip;

/// Wire the context-menu Edit callback and the lazy editor window.
#[allow(clippy::too_many_arguments)]
pub(super) fn setup_handler(
    ui: &crate::AppWindow,
    edit_slot: &crate::lazy_window::LazyWindow<crate::EditWindow>,
    db: &Arc<cliptoo_core::db::DbPool>,
    settings: &std::rc::Rc<std::cell::RefCell<cliptoo_core::Settings>>,
    dirs: &crate::app_dirs::AppDirs,
    tag_prefix: &str,
    theme_fillers: crate::theme::ThemeFillers,
    deps: &ClipDeps,
) {
    let tag_prefix = tag_prefix.to_string();
    // ── Edit clip (from context menu) ───────────────────────────────────
    {
        let ctx_edit_win = edit_slot.clone();
        let ctx_edit_settings = settings.clone();
        let ctx_edit_dirs = dirs.clone();
        let ctx_edit_db = db.clone();
        let ctx_edit_ui = ui.as_weak();
        let ctx_edit_fillers = theme_fillers.clone();
        let ctx_edit_prefix = tag_prefix.clone();
        let ctx_edit_deps = deps.clone();
        ui.on_edit_clip(move |id: i32| {
            let Some(ui_now) = ctx_edit_ui.upgrade() else {
                return;
            };
            // Build the editor on the first Edit: most sessions never open it.
            let edit_win = ctx_edit_win.get_or_create(|| {
                crate::edit::setup_edit_window(
                    &ui_now,
                    &ctx_edit_settings,
                    &ctx_edit_dirs,
                    &ctx_edit_db,
                    &ctx_edit_prefix,
                    &ctx_edit_fillers,
                )
            });
            let db = ctx_edit_db.clone();
            let edit = edit_win.as_weak();
            let ui = ctx_edit_ui.clone();
            let edit_deps = ctx_edit_deps.clone();
            let (edit_w, edit_h) = {
                let s = ctx_edit_settings.borrow();
                (s.editor_window_width as f32, s.editor_window_height as f32)
            };
            // Snapshot for re-applying the theme when the editor opens, so a
            // theme change made since startup is reflected here too.
            let s_snap = ctx_edit_settings.borrow().clone();
            tokio::spawn(async move {
                let (mut content, clip_type) = match db
                    .with(|conn| {
                        cliptoo_core::db::queries::get_clip_content_type_and_hash(conn, id as i64)
                    })
                    .await
                {
                    Ok((c, t, _)) => (c, t),
                    Err(e) => {
                        report_missing_clip(&edit_deps, id, &e);
                        return;
                    }
                };
                // A file clip stores the file path, not its text. Load the file's
                // actual contents so the editor — and its read-only code view —
                // opens on the file rather than on a bare path, whatever the
                // extension. A missing, binary or oversized file keeps the path
                // text. The mtime/size snapshot lets Save refuse to overwrite a
                // file that changed on disk after this read.
                let mut file_snapshot: Option<(f64, u64)> = None;
                if cliptoo_core::db::models::ClipType::parse(&clip_type).is_text_file() {
                    let path = content.clone();
                    let read = tokio::task::spawn_blocking(move || load_text_file(&path)).await;
                    if let Ok(Some((text, mtime, size))) = read {
                        content = text;
                        file_snapshot = Some((mtime, size));
                    }
                }
                let tags = db
                    .with(|conn| cliptoo_core::db::queries::get_clip_tags(conn, id as i64))
                    .await
                    .unwrap_or_default();
                let char_count = content.chars().count();
                let size_str = if content.len() > 1024 {
                    format!("{:.1} KB", content.len() as f64 / 1024.0)
                } else {
                    format!("{} B", content.len())
                };
                let meta = format!("{} · {} chars", size_str, char_count);

                let is_code = clip_type == "code_snippet" || clip_type == "file_dev";

                let _ = edit.upgrade_in_event_loop(move |edit| {
                    edit.set_clip_id(id);
                    edit.set_edit_content(content.into());
                    edit.set_initial_tags(tags.into());
                    edit.set_clip_type(clip_type.into());
                    edit.set_meta_info(meta.into());
                    crate::edit::begin_edit_session();
                    match file_snapshot {
                        Some((mtime, size)) => crate::edit::remember_file_snapshot(id, mtime, size),
                        None => crate::edit::forget_file_snapshot(),
                    }
                    // Fresh open: clear any dirty/discard state left by the
                    // previous clip (see EditWindow.slint dirty).
                    edit.set_dirty(false);
                    edit.set_confirm_cancel(false);
                    edit.window().set_size(slint::LogicalSize {
                        width: edit_w,
                        height: edit_h,
                    });
                    if let Some(ui) = ui.upgrade() {
                        // Guard blur-to-tray while the editor is visible; cleared
                        // when the editor closes (see edit.rs).
                        ui.set_edit_open(true);
                    }

                    edit.set_editing(!is_code);

                    // Slint globals are per-window-instance: the editor has its
                    // own `Theme` global that must be (re-)filled before showing.
                    crate::theme::fill_cached_theme(&edit.global::<crate::Theme>(), &s_snap);

                    let _ = edit.show();
                });
            });
        });
    }
}

/// Read a clip's file for the editor. Only regular files up to
/// `MAX_EDIT_FILE_BYTES` are read: a copied FIFO or device never ends, and a
/// multi-GB log would fill memory just to open a text box. Returns the text and
/// the mtime/size snapshot used to detect an external edit before saving.
fn load_text_file(path: &str) -> Option<(String, f64, u64)> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_EDIT_FILE_BYTES {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    let mtime = metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs_f64();
    Some((text, mtime, metadata.len()))
}

/// Largest file the editor loads, and the largest one Save may rewrite.
const MAX_EDIT_FILE_BYTES: u64 = 16 * 1024 * 1024;
