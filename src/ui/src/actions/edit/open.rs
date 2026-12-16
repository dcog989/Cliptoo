use slint::ComponentHandle;

use super::hover::preview_window_closed;
use super::{ClipWindowDeps, PREVIEW_STATE, WindowState, bump_generation};
use crate::actions::paste::report_missing_clip;

/// Horizontal offset (logical px) of the hover-shown Preview window from the
/// hovered row's pointer position.
const HOVER_OFFSET_X: f32 = 20.0;
/// Fallback anchor (main-window-local) for a pinned Preview window opened
/// without a hover position.
const PINNED_ANCHOR_X: f32 = 24.0;
const PINNED_ANCHOR_Y: f32 = 48.0;

fn position_preview_at(app: &crate::AppWindow, window: &crate::PreviewWindow, x: f32, y: f32) {
    window
        .window()
        .set_position(slint::LogicalPosition::new(x + HOVER_OFFSET_X, y));
    crate::drag::clamp_preview(window, app);
}

/// Hover on a row: show the one Preview window in Preview mode, unpinned.
pub(super) fn open_hover_preview(open: ClipWindowDeps, id: i32, x: f32, y: f32) {
    enum Action {
        Ignore,
        Reposition,
        Load,
    }
    let action = PREVIEW_STATE.with(|cell| {
        let mut state = cell.borrow_mut();
        if state.mode == WindowState::Pinned {
            return Action::Ignore;
        }
        if state.mode == WindowState::Hover && state.clip_id == Some(id) {
            state.row_hovered = true;
            bump_generation(&mut state);
            return Action::Reposition;
        }
        state.mode = WindowState::Hover;
        state.clip_id = Some(id);
        state.row_hovered = true;
        state.preview_hovered = false;
        bump_generation(&mut state);
        Action::Load
    });
    match action {
        Action::Ignore => {}
        Action::Reposition => {
            let (window, app) = PREVIEW_STATE.with(|cell| {
                let state = cell.borrow();
                (state.window.clone(), state.app.clone())
            });
            if let (Some(window), Some(app)) = (
                window.and_then(|weak| weak.upgrade()),
                app.and_then(|weak| weak.upgrade()),
            ) && slint::ComponentHandle::window(&window).is_visible()
            {
                position_preview_at(&app, &window, x, y);
            }
        }
        Action::Load => open_clip_window(open, id, true, Some((x, y))),
    }
}

/// Load a clip and show the Preview window in Preview or Edit mode. The window
/// is built on first use; most sessions never open it. `hover_pos` is Some for
/// a hover-shown unpinned preview (anchored and not activated), None for an
/// explicitly opened/pinned window.
pub(super) fn open_clip_window(
    open: ClipWindowDeps,
    id: i32,
    preview_mode: bool,
    hover_pos: Option<(f32, f32)>,
) {
    let Some(ui_now) = open.deps.ui.upgrade() else {
        return;
    };
    if hover_pos.is_none() {
        PREVIEW_STATE.with(|cell| {
            let mut state = cell.borrow_mut();
            state.mode = WindowState::Pinned;
            state.clip_id = Some(id);
            state.row_hovered = false;
            state.preview_hovered = false;
            bump_generation(&mut state);
        });
    }
    let edit_win = open.slot.get_or_create(|| {
        crate::edit::setup_preview_window(
            &ui_now,
            &open.settings,
            &open.dirs,
            &open.db,
            &open.tag_prefix,
            &open.theme_fillers,
        )
    });
    PREVIEW_STATE.with(|cell| {
        let mut state = cell.borrow_mut();
        state.window = Some(edit_win.as_weak());
        state.app = Some(ui_now.as_weak());
        state.deps = Some(open.clone());
    });
    let db = open.db.clone();
    let edit = edit_win.as_weak();
    let ui = open.deps.ui.clone();
    let edit_deps = open.deps.clone();
    let dirs = open.dirs.clone();
    let (edit_w, edit_h, s_snap, preview_max_dim) = {
        let s = open.settings.borrow();
        (
            s.editor_window_width as f32,
            s.editor_window_height as f32,
            s.clone(),
            s.hover_image_preview_size,
        )
    };
    let preview_generation = crate::preview::begin_preview_load();

    tokio::spawn(async move {
        let (stored_content, clip_type, content_hash) = match db
            .with(|conn| cliptoo_core::db::queries::get_clip_content_type_and_hash(conn, id as i64))
            .await
        {
            Ok((content, clip_type, hash)) => (content, clip_type, hash),
            Err(e) => {
                if crate::preview::preview_generation_is_current(preview_generation) {
                    preview_window_closed();
                }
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
        let mut edit_content = stored_content.clone();
        let mut file_snapshot: Option<(f64, u64)> = None;
        let is_hover_preview = hover_pos.is_some();
        if !is_hover_preview && cliptoo_core::db::models::ClipType::parse(&clip_type).is_text_file()
        {
            let path = stored_content.clone();
            let read = tokio::task::spawn_blocking(move || load_text_file(&path)).await;
            if let Ok(Some((text, mtime, size))) = read {
                edit_content = text;
                file_snapshot = Some((mtime, size));
            }
        }
        let tags = if is_hover_preview {
            String::new()
        } else {
            db.with(|conn| cliptoo_core::db::queries::get_clip_tags(conn, id as i64))
                .await
                .unwrap_or_default()
        };
        let char_count = edit_content.chars().count();
        let size_str = if edit_content.len() > 1024 {
            format!("{:.1} KB", edit_content.len() as f64 / 1024.0)
        } else {
            format!("{} B", edit_content.len())
        };
        let meta = format!("{} · {} chars", size_str, char_count);

        let is_code = clip_type == "code_snippet" || clip_type == "file_dev";

        let _ = edit.upgrade_in_event_loop(move |edit| {
            if !crate::preview::preview_generation_is_current(preview_generation) {
                return;
            }
            let still_wanted = PREVIEW_STATE.with(|cell| {
                let state = cell.borrow();
                match hover_pos {
                    Some(_) => state.mode == WindowState::Hover && state.clip_id == Some(id),
                    None => state.mode == WindowState::Pinned && state.clip_id == Some(id),
                }
            });
            if !still_wanted {
                return;
            }
            let Some(ui_now) = ui.upgrade() else {
                return;
            };
            edit.set_clip_id(id);
            edit.set_original_content(edit_content.clone().into());
            edit.set_edit_content(edit_content.into());
            edit.set_original_tags(tags.clone().into());
            edit.set_initial_tags(tags.into());
            edit.set_clip_type(clip_type.clone().into());
            edit.set_meta_info(meta.into());
            crate::edit::begin_edit_session();
            match file_snapshot {
                Some((mtime, size)) => crate::edit::remember_file_snapshot(id, mtime, size),
                None => crate::edit::forget_file_snapshot(),
            }
            // Fresh open: clear any dirty/discard state left by the previous
            // clip (see PreviewWindow.slint dirty).
            edit.set_preview_mode(preview_mode);
            edit.set_dirty(false);
            edit.set_confirm_cancel(false);
            edit.window().set_size(slint::LogicalSize {
                width: edit_w,
                height: edit_h,
            });
            ui_now.set_preview_open(hover_pos.is_none());
            ui_now.set_hover_preview_visible(hover_pos.is_some());
            edit.set_editing(!is_code);
            // Slint globals are per-window-instance: the window has its own
            // `Theme` global that must be (re-)filled before showing.
            crate::theme::fill_cached_theme(&edit.global::<crate::Theme>(), &s_snap);
            // Fill the rich Preview tab from the stored clip (path/content
            // semantics differ from the editable text loaded above).
            crate::preview::render_preview(
                &ui_now,
                &edit,
                crate::preview::PreviewRequest {
                    clip_id: id,
                    clip_type: &clip_type,
                    content: &stored_content,
                    content_hash: &content_hash,
                },
                &dirs.favicons_dir,
                &dirs.thumbnails_dir,
                preview_max_dim,
                crate::preview::preview_generation_cell(),
                preview_generation,
            );
            let (x, y) = hover_pos.unwrap_or((PINNED_ANCHOR_X, PINNED_ANCHOR_Y));
            position_preview_at(&ui_now, &edit, x, y);
            let _ = edit.show();
            if hover_pos.is_none() {
                crate::drag::activate_window(&edit);
            }
        });
    });
}

/// Read a clip's file for the editor. Only regular files up to
/// `MAX_EDIT_FILE_BYTES` are read; a copied FIFO or device never ends, and a
/// multi-GB log would fill memory just to open a text box. Returns the text and
/// the mtime/size snapshot used to detect an external edit on save.
fn load_text_file(path: &str) -> Option<(String, f64, u64)> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_EDIT_FILE_BYTES {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    let mtime = metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())?;
    Some((text, mtime, metadata.len()))
}

/// Largest file the editor loads, and the largest size Save may rewrite.
const MAX_EDIT_FILE_BYTES: u64 = 16 * 1024 * 1024;
