use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use slint::ComponentHandle;

use super::ClipDeps;
use super::paste::report_missing_clip;

/// Everything the Preview window needs to open and reload a clip.
#[derive(Clone)]
struct ClipWindowDeps {
    slot: crate::lazy_window::LazyWindow<crate::PreviewWindow>,
    db: Arc<cliptoo_core::db::DbPool>,
    settings: Rc<RefCell<cliptoo_core::Settings>>,
    dirs: crate::app_dirs::AppDirs,
    tag_prefix: String,
    theme_fillers: crate::theme::ThemeFillers,
    deps: ClipDeps,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WindowState {
    Hidden,
    Hover,
    Pinned,
}

struct PreviewUiState {
    mode: WindowState,
    clip_id: Option<i32>,
    row_hovered: bool,
    preview_hovered: bool,
    hide_generation: u64,
    window: Option<slint::Weak<crate::PreviewWindow>>,
    app: Option<slint::Weak<crate::AppWindow>>,
    deps: Option<ClipWindowDeps>,
}

thread_local! {
    // UI-thread state for the one Preview window: whether it is hidden, shown
    // by row hover, or pinned open (explicit Preview/Edit), plus the pointer
    // hover flags that decide when a hover-shown window may hide.
    static PREVIEW_STATE: RefCell<PreviewUiState> = const {
        RefCell::new(PreviewUiState {
            mode: WindowState::Hidden,
            clip_id: None,
            row_hovered: false,
            preview_hovered: false,
            hide_generation: 0,
            window: None,
            app: None,
            deps: None,
        })
    };
}

/// Horizontal offset (logical px) of the hover-shown Preview window from the
/// hovered row's pointer position.
const HOVER_OFFSET_X: f32 = 20.0;
/// Grace after the pointer leaves a row before an unpinned hover preview hides.
const ROW_EXIT_HIDE_GRACE: Duration = Duration::from_millis(160);
/// Minimum grace after the pointer leaves the Preview window.
const PREVIEW_EXIT_HIDE_GRACE: Duration = Duration::from_millis(450);
/// Extra wait beyond the configured hover delay when the pointer returns from
/// the Preview window to a row, so the row timer can re-request the preview.
const PREVIEW_RETURN_MARGIN: Duration = Duration::from_millis(150);
/// Fallback anchor (main-window-local) for a pinned Preview window opened
/// without a hover position.
const PINNED_ANCHOR_X: f32 = 24.0;
const PINNED_ANCHOR_Y: f32 = 48.0;

/// Wire the Preview/Edit callbacks and the lazy Preview window.
#[allow(clippy::too_many_arguments)]
pub(super) fn setup_handler(
    ui: &crate::AppWindow,
    edit_slot: &crate::lazy_window::LazyWindow<crate::PreviewWindow>,
    db: &Arc<cliptoo_core::db::DbPool>,
    settings: &Rc<RefCell<cliptoo_core::Settings>>,
    dirs: &crate::app_dirs::AppDirs,
    tag_prefix: &str,
    theme_fillers: crate::theme::ThemeFillers,
    deps: &ClipDeps,
) {
    let open_deps = ClipWindowDeps {
        slot: edit_slot.clone(),
        db: db.clone(),
        settings: settings.clone(),
        dirs: dirs.clone(),
        tag_prefix: tag_prefix.to_string(),
        theme_fillers,
        deps: deps.clone(),
    };

    // ── Preview/Edit from the keyboard or row actions ───────────────────
    {
        let open = open_deps.clone();
        ui.on_edit_clip(move |id: i32| {
            open_clip_window(open.clone(), id, false, None);
        });
    }
    {
        let open = open_deps.clone();
        ui.on_preview_clip(move |id: i32| {
            open_clip_window(open.clone(), id, true, None);
        });
    }

    // ── Hover preview: the same Preview window, anchored to the hovered row ─
    {
        let open = open_deps;
        ui.on_hover_preview(move |id: i32, x: f32, y: f32| {
            open_hover_preview(open.clone(), id, x, y);
        });
    }
    ui.on_hover_preview_exited(|| hover_row_exited());
    ui.on_dismiss_hover_preview(|| dismiss_hover_preview());
}

fn bump_generation(state: &mut PreviewUiState) {
    state.hide_generation = state.hide_generation.wrapping_add(1);
}

fn schedule_hover_hide(delay: Duration) {
    let generation = PREVIEW_STATE.with(|cell| {
        let mut state = cell.borrow_mut();
        bump_generation(&mut state);
        state.hide_generation
    });
    slint::Timer::single_shot(delay, move || {
        let should_hide = PREVIEW_STATE.with(|cell| {
            let state = cell.borrow();
            state.hide_generation == generation
                && state.mode == WindowState::Hover
                && !state.row_hovered
                && !state.preview_hovered
        });
        if should_hide {
            hide_hover_window();
        }
    });
}

fn hide_hover_window() {
    let (window, app) = PREVIEW_STATE.with(|cell| {
        let mut state = cell.borrow_mut();
        if state.mode != WindowState::Hover {
            return (None, None);
        }
        state.mode = WindowState::Hidden;
        bump_generation(&mut state);
        state.row_hovered = false;
        state.preview_hovered = false;
        state.clip_id = None;
        (state.window.clone(), state.app.clone())
    });
    let window = window.and_then(|weak| weak.upgrade());
    let app = app.and_then(|weak| weak.upgrade());
    crate::preview::cancel_preview_load();
    if let Some(window) = &window {
        let _ = window.hide();
    }
    if let Some(app) = &app {
        app.set_hover_preview_visible(false);
        if slint::ComponentHandle::window(app).is_visible() {
            crate::drag::activate_window(app);
        }
    }
}

/// Hide an unpinned hover-shown Preview window (pinned windows stay open).
pub(crate) fn dismiss_hover_preview() {
    let is_hover = PREVIEW_STATE.with(|cell| cell.borrow().mode == WindowState::Hover);
    if is_hover {
        hide_hover_window();
    }
}

/// Called when the pointer enters or leaves the Preview window itself.
pub(crate) fn preview_pointer_hovered(inside: bool) {
    let (mode, row_hovered) = PREVIEW_STATE.with(|cell| {
        let mut state = cell.borrow_mut();
        state.preview_hovered = inside;
        if inside {
            bump_generation(&mut state);
        }
        (state.mode, state.row_hovered)
    });
    if mode == WindowState::Hover && !inside && !row_hovered {
        let hover_delay = PREVIEW_STATE.with(|cell| {
            cell.borrow()
                .deps
                .as_ref()
                .map_or(0, |deps| deps.settings.borrow().hover_preview_delay)
        });
        let grace = PREVIEW_EXIT_HIDE_GRACE.max(
            Duration::from_millis(u64::from(hover_delay)).saturating_add(PREVIEW_RETURN_MARGIN),
        );
        schedule_hover_hide(grace);
    }
}

/// Called when the pointer leaves a row that had an active hover preview.
fn hover_row_exited() {
    let (mode, preview_hovered) = PREVIEW_STATE.with(|cell| {
        let mut state = cell.borrow_mut();
        state.row_hovered = false;
        (state.mode, state.preview_hovered)
    });
    if mode == WindowState::Hover && !preview_hovered {
        schedule_hover_hide(ROW_EXIT_HIDE_GRACE);
    }
}

/// Called from the Preview/Edit switch. Choosing Edit in a hover-shown window
/// pins it and activates it so its editor can take keyboard focus.
pub(crate) fn preview_mode_changed(preview_mode: bool) {
    if preview_mode {
        return;
    }
    let (window, app, open, clip_id) = PREVIEW_STATE.with(|cell| {
        let mut state = cell.borrow_mut();
        if state.mode != WindowState::Hover {
            return (None, None, None, None);
        }
        state.mode = WindowState::Pinned;
        bump_generation(&mut state);
        state.row_hovered = false;
        state.preview_hovered = false;
        (
            state.window.clone(),
            state.app.clone(),
            state.deps.clone(),
            state.clip_id,
        )
    });
    let window = window.and_then(|weak| weak.upgrade());
    let app = app.and_then(|weak| weak.upgrade());
    if let Some(app) = &app {
        app.set_hover_preview_visible(false);
        app.set_preview_open(true);
    }
    if let (Some(open), Some(id)) = (open, clip_id) {
        // A hover preview skipped the full editor payload; hide it and reload
        // pinned so the editor opens on the loaded content.
        if let Some(window) = &window {
            let _ = window.hide();
        }
        open_clip_window(open, id, false, None);
    } else if let Some(window) = &window {
        crate::drag::activate_window(window);
    }
}

/// Called when the Preview window closes through Cancel/Close, Save, or WM.
pub(crate) fn preview_window_closed() {
    let (app, window) = PREVIEW_STATE.with(|cell| {
        let mut state = cell.borrow_mut();
        state.mode = WindowState::Hidden;
        bump_generation(&mut state);
        state.row_hovered = false;
        state.preview_hovered = false;
        state.clip_id = None;
        (state.app.clone(), state.window.clone())
    });
    if let Some(window) = window.and_then(|weak| weak.upgrade()) {
        let _ = window.hide();
    }
    if let Some(app) = app.and_then(|weak| weak.upgrade()) {
        app.set_hover_preview_visible(false);
        app.set_preview_open(false);
    }
}

fn position_preview_at(app: &crate::AppWindow, window: &crate::PreviewWindow, x: f32, y: f32) {
    window
        .window()
        .set_position(slint::LogicalPosition::new(x + HOVER_OFFSET_X, y));
    crate::drag::clamp_preview(window, app);
}

/// Hover on a row: show the one Preview window in Preview mode, unpinned.
fn open_hover_preview(open: ClipWindowDeps, id: i32, x: f32, y: f32) {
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
fn open_clip_window(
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
