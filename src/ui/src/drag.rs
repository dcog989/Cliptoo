// The only `unsafe` in the codebase — Qt FFI shims (drag_qt.cpp) for window
// activation, the app-focus query, mouse-wheel delta normalization, and
// activation-click repair, and Preview-window anchoring, which Slint's public
// API can't provide on the Qt backend.
// Interactive window move is handled by the `WindowMoveArea` element in
// Toolbar.slint.
// Crate roots `#![deny(unsafe_code)]`; this module is the sole carve-out.
#![allow(unsafe_code)]

use i_slint_backend_qt::QtWidgetAccessor;

// Soundness invariants:
// - The widget pointer comes from QtWidgetAccessor::qt_widget_ptr(), a live
//   QWidget* valid for the window's lifetime; callers guard `Some(ptr)`.
// - Every caller runs on the Slint event loop / Qt GUI thread (a Qt
//   requirement); the pointer is never moved across threads.
// - The C++ shim trusts the cast (no null/type checks) and never leaks a
//   pointer back into Rust references; out-params are written by C++ and read
//   immediately.
unsafe extern "C" {
    fn cliptoo_activate_window(widget: *mut std::ffi::c_void);
    fn cliptoo_minimize_window(widget: *mut std::ffi::c_void);
    fn cliptoo_available_screen_geometry(
        widget: *mut std::ffi::c_void,
        left: *mut i32,
        top: *mut i32,
        width: *mut i32,
        height: *mut i32,
    );
    fn cliptoo_make_settings_dialog(dialog: *mut std::ffi::c_void, parent: *mut std::ffi::c_void);
    fn cliptoo_lock_settings_above(dialog: *mut std::ffi::c_void, parent: *mut std::ffi::c_void);
    fn cliptoo_make_preview_window(
        child: *mut std::ffi::c_void,
        parent: *mut std::ffi::c_void,
        hover_callback: extern "C" fn(bool),
    );
    fn cliptoo_clamp_preview(child: *mut std::ffi::c_void, parent: *mut std::ffi::c_void);
    fn cliptoo_app_has_focus() -> bool;
    fn cliptoo_normalize_wheel_delta();
    fn cliptoo_repair_activation_clicks();
    fn cliptoo_install_tooltip_dismiss_filter();
}

/// Raise and activate the window so the first click on a freshly-shown window
/// isn't consumed just focusing it. See cliptoo_activate_window in drag_qt.cpp.
/// Generic over `ComponentHandle` so child windows (Settings/About/Preview) can
/// raise themselves above the main window after Qt popups close.
pub fn activate_window<C: slint::ComponentHandle>(ui: &C) {
    let win = slint::ComponentHandle::window(ui);
    if let Some(ptr) = win.qt_widget_ptr() {
        unsafe {
            cliptoo_activate_window(ptr.as_ptr() as *mut std::ffi::c_void);
        }
    }
}

/// Available screen rectangle in logical px relative to the window's
/// top-left corner, matching PopupWindow coordinates. Falls back to the
/// window bounds when the screen query is unavailable.
pub fn available_screen_bounds<C: slint::ComponentHandle>(window: &C) -> (f32, f32, f32, f32) {
    let win = slint::ComponentHandle::window(window);
    let (mut left, mut top, mut width, mut height) = (0, 0, 0, 0);
    if let Some(ptr) = win.qt_widget_ptr() {
        unsafe {
            cliptoo_available_screen_geometry(
                ptr.as_ptr() as *mut std::ffi::c_void,
                &mut left,
                &mut top,
                &mut width,
                &mut height,
            );
        }
    }
    if width <= 0 || height <= 0 {
        let size = win.size();
        return (0.0, 0.0, size.width as f32, size.height as f32);
    }
    (left as f32, top as f32, width as f32, height as f32)
}

/// Minimize the window on the QWidget (see cliptoo_minimize_window in
/// drag_qt.cpp). Used by a paste that must not close to the tray.
pub fn minimize_window<C: slint::ComponentHandle>(ui: &C) {
    let win = slint::ComponentHandle::window(ui);
    if let Some(ptr) = win.qt_widget_ptr() {
        unsafe {
            cliptoo_minimize_window(ptr.as_ptr() as *mut std::ffi::c_void);
        }
    }
}

/// Parent the Settings window to the main window as a modal dialog so the
/// main window cannot be focused or raised over it. Must run before first show.
pub fn make_settings_dialog<C: slint::ComponentHandle, P: slint::ComponentHandle>(
    dialog: &C,
    parent: &P,
) {
    let dialog = slint::ComponentHandle::window(dialog).qt_widget_ptr();
    let parent = slint::ComponentHandle::window(parent).qt_widget_ptr();
    if let (Some(dialog), Some(parent)) = (dialog, parent) {
        unsafe {
            cliptoo_make_settings_dialog(
                dialog.as_ptr() as *mut std::ffi::c_void,
                parent.as_ptr() as *mut std::ffi::c_void,
            );
        }
    }
}

/// Re-attach Settings' transient parent after show() recreates its Qt window,
/// then raise and activate it above `main`.
pub fn lock_settings_above<C: slint::ComponentHandle, P: slint::ComponentHandle>(
    dialog: &C,
    parent: &P,
) {
    let dialog = slint::ComponentHandle::window(dialog).qt_widget_ptr();
    let parent = slint::ComponentHandle::window(parent).qt_widget_ptr();
    if let (Some(dialog), Some(parent)) = (dialog, parent) {
        unsafe {
            cliptoo_lock_settings_above(
                dialog.as_ptr() as *mut std::ffi::c_void,
                parent.as_ptr() as *mut std::ffi::c_void,
            );
        }
    }
}

/// Re-parent the Preview window's native window onto `main` as a clickable,
/// focusable tool-window child so it can be positioned beside a hovered row on
/// Wayland. Must run before the first show.
pub fn make_preview_window<C: slint::ComponentHandle, P: slint::ComponentHandle>(
    preview: &C,
    main: &P,
) {
    let child = slint::ComponentHandle::window(preview).qt_widget_ptr();
    let parent = slint::ComponentHandle::window(main).qt_widget_ptr();
    if let (Some(child), Some(parent)) = (child, parent) {
        unsafe {
            cliptoo_make_preview_window(
                child.as_ptr() as *mut std::ffi::c_void,
                parent.as_ptr() as *mut std::ffi::c_void,
                preview_hover_changed,
            );
        }
    }
}

/// Pull the Preview window back inside the screen's available area after a
/// position change. Must run on the Qt GUI thread.
pub fn clamp_preview<C: slint::ComponentHandle, P: slint::ComponentHandle>(child: &C, parent: &P) {
    let child = slint::ComponentHandle::window(child).qt_widget_ptr();
    let parent = slint::ComponentHandle::window(parent).qt_widget_ptr();
    if let (Some(child), Some(parent)) = (child, parent) {
        unsafe {
            cliptoo_clamp_preview(
                child.as_ptr() as *mut std::ffi::c_void,
                parent.as_ptr() as *mut std::ffi::c_void,
            );
        }
    }
}

extern "C" fn preview_hover_changed(inside: bool) {
    crate::actions::preview_pointer_hovered(inside);
}

/// Whether any of the app's windows still holds OS activation (see
/// cliptoo_app_has_focus in drag_qt.cpp). Polled by `setup_window_active_poll`
/// because an open popup menu steals the main window's keyboard focus, so the
/// blur-detection poll can't rely on item focus while a menu is up.
pub fn app_has_focus() -> bool {
    unsafe { cliptoo_app_has_focus() }
}

/// Install an application-wide Qt event filter that makes Slint's Qt backend
/// scroll by the wheel's `angleDelta` rather than Wayland's tiny `pixelDelta`
/// (see cliptoo_normalize_wheel_delta in drag_qt.cpp). Must run on the Qt GUI
/// thread after the backend has created `qApp`; call once at startup.
pub fn normalize_wheel_delta() {
    unsafe { cliptoo_normalize_wheel_delta() }
}

/// Install an application-wide Qt event filter that completes a click whose
/// press the compositor consumed while activating an inactive window (see
/// cliptoo_repair_activation_clicks in drag_qt.cpp). Must run on the Qt GUI
/// thread after the backend has created `qApp`; call once at startup.
pub fn repair_activation_clicks() {
    unsafe { cliptoo_repair_activation_clicks() }
}

/// Install an application-wide Qt event filter that hides the native tooltip
/// popup on a mouse press and clears Slint hover state when a window
/// deactivates or hides, so tooltips whose Qt::ToolTip window would otherwise
/// stay stuck above other windows are dismissed. Must run on the Qt GUI thread
/// after the backend has created `qApp`; call once at startup.
pub fn install_tooltip_dismiss_filter() {
    unsafe { cliptoo_install_tooltip_dismiss_filter() }
}
