use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use super::ClipDeps;

mod hover;
mod open;

use hover::hover_row_exited;
pub(crate) use hover::{
    close_preview, dismiss_hover_preview, preview_mode_changed, preview_pointer_hovered,
    preview_window_closed,
};
use open::{open_clip_window, open_hover_preview};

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
    ui.on_hover_preview_exited(hover_row_exited);
    ui.on_dismiss_hover_preview(dismiss_hover_preview);
}

fn bump_generation(state: &mut PreviewUiState) {
    state.hide_generation = state.hide_generation.wrapping_add(1);
}
