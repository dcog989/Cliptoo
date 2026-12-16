use std::time::Duration;

use slint::ComponentHandle;

use super::open::open_clip_window;
use super::{PREVIEW_STATE, WindowState, bump_generation};

/// Grace after the pointer leaves a row before an unpinned hover preview hides.
const ROW_EXIT_HIDE_GRACE: Duration = Duration::from_millis(160);
/// Minimum grace after the pointer leaves the Preview window.
const PREVIEW_EXIT_HIDE_GRACE: Duration = Duration::from_millis(450);
/// Extra wait beyond the configured hover delay when the pointer returns from
/// the Preview window to a row, so the row timer can re-request the preview.
const PREVIEW_RETURN_MARGIN: Duration = Duration::from_millis(150);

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

/// Close the Preview window whatever its mode and clear all preview state.
/// Used when the main window hides or minimizes: the Preview window is its Qt
/// child and goes away with it, so keeping the pinned state would leave the
/// scrim stuck on and suppress hover previews when the main window returns.
pub(crate) fn close_preview() {
    crate::preview::cancel_preview_load();
    preview_window_closed();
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
pub(super) fn hover_row_exited() {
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
