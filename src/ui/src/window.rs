use slint::ComponentHandle;
use std::path::Path;
use std::time::Duration;

/// Gap between unmapping and re-mapping a summoned window, so the compositor
/// processes the unmap and treats the window as newly mapped.
pub(crate) const SUMMON_REMAP_DELAY: Duration = Duration::from_millis(50);

/// Delay before raising a child window that was opened from a closing popup,
/// so the popup has time to recede before activation.
const CHILD_RAISE_DELAY: Duration = Duration::from_millis(100);

/// Clear hover and tooltip state on `ui` by dispatching a pointer exit. Slint's
/// `TooltipArea` hides only on `PointerExited`; opening a modal or child window
/// hides that event from the parent, leaving a pending tooltip timer to fire
/// or an already-shown always-on-top tooltip window stuck over the desktop.
pub fn dismiss_tooltips<C: ComponentHandle + 'static>(ui: &C) {
    // Defer past the current input dispatch: window event delivery takes the
    // mouse state out of the window for the whole call, so a reentrant pointer
    // exit from inside a click handler would see an empty state and not clear
    // the hovered TooltipArea.
    let weak = ui.as_weak();
    slint::Timer::single_shot(Duration::ZERO, move || {
        if let Some(ui) = weak.upgrade() {
            ComponentHandle::window(&ui)
                .dispatch_event(slint::platform::WindowEvent::PointerExited);
        }
    });
}

/// Hide the main window. Also clears `window-visible`, which stops the
/// blur-detection poll (AppWindow.slint `focus-poll` is gated on it).
pub fn hide_window(ui: &crate::AppWindow) {
    // Settings is a modal transient of main. Unmapping main while it is open
    // drops the Wayland transient relationship, so the next show maps main
    // above Settings. Keep main mapped until Settings closes.
    if ui.get_settings_open() {
        return;
    }
    dismiss_tooltips(ui);
    crate::actions::close_preview();
    ui.set_window_visible(false);
    // Closing to tray clears any active search so the next show() reopens the
    // results for the current type filter rather than a stale search result set
    // with an empty search box. Set it directly: invoking `search-changed`
    // would run a query 120 ms later for a window nobody can see.
    ui.set_is_searching(false);
    ui.set_search_text("".into());
    // The list is rebuilt on show; holding its rows and decoded images while
    // hidden is the biggest idle UI allocation. Any delete still waiting for
    // its Undo window must land now: the hidden list is about to be rebuilt
    // from the database, which would otherwise resurrect the rows.
    crate::actions::flush_pending_delete();
    // The Undo toast must not survive the flush: the delete is committed now,
    // so a reopened window would show an Undo that can no longer restore it.
    ui.set_toast_visible(false);
    ui.set_toast_action_label("".into());
    crate::helpers::clear_clip_model(ui);
    let _ = ComponentHandle::hide(ui);
}

/// Show the main window and re-arm the blur-detection poll via
/// `window-visible`. Returns the `show` result so callers can propagate
/// platform errors.
pub fn show_window(ui: &crate::AppWindow) -> Result<(), slint::PlatformError> {
    // Never activate main over its open modal Settings window.
    if ui.get_settings_open() {
        return Ok(());
    }
    // A Preview window cannot be open while the main window was hidden; clear
    // any stale preview state so its scrim cannot survive into this show.
    crate::actions::close_preview();
    let result = ComponentHandle::show(ui);
    if result.is_ok() {
        ui.set_window_visible(true);
        // Activate/focus the window now. Otherwise the first click on a just-
        // shown window is consumed merely focusing it, so controls (e.g. the
        // toolbar buttons) would need a second click.
        crate::drag::activate_window(ui);
        // forward-focus only seeds focus-scope on the window's first-ever
        // activation. Re-anchor it explicitly on every show so a prior
        // session's click into search-input can't leave it permanently
        // focused, which would silence blur-to-tray (see AppWindow.slint
        // reset-focus doc comment).
        ui.invoke_reset_focus();
        // Always start the clip list at the top on show, rather than
        // wherever it was last scrolled to.
        ui.invoke_reset_scroll();
        // Ingests are ignored while the window is hidden
        // (see helpers::refresh_clips_live), so rebuild the list once here.
        ui.invoke_refresh_clips();
    }
    result
}

/// Raise a child window after the popup that opened it has receded. Qt's
/// `show()` does not raise, so defer activation briefly.
pub fn raise_after_popup<C: slint::ComponentHandle + 'static>(window: &C) {
    let weak = window.as_weak();
    slint::Timer::single_shot(CHILD_RAISE_DELAY, move || {
        if let Some(win) = weak.upgrade() {
            crate::drag::activate_window(&win);
        }
    });
}

/// Minimize for a paste that must not close to the tray: the target app takes
/// the keyboard focus, the window stays in the taskbar, and the hotkey brings
/// it back. Keeps the search text, selection and scroll position.
pub fn minimize_for_paste(ui: &crate::AppWindow) {
    crate::actions::close_preview();
    crate::drag::minimize_window(ui);
}

/// Bring the window on screen and focused, from any state — hidden, minimized,
/// or already visible. Re-maps it rather than un-minimizing: the compositor
/// grants activation to a freshly mapped window but ignores it for one that is
/// merely un-iconified (verified from the Qt Wayland log: every re-map comes
/// back `WindowActive`).
pub fn summon_window(ui: &crate::AppWindow) {
    // Settings is modal to main: bring Settings forward instead of re-mapping
    // main, which would drop Settings' transient parent and put main above it.
    if ui.get_settings_open() {
        ui.invoke_summon_settings();
        return;
    }
    if ComponentHandle::window(ui).is_visible() {
        crate::actions::close_preview();
        ui.set_window_visible(false);
        let _ = ComponentHandle::hide(ui);
    }
    // Qt coalesces a hide and a show in the same callback into a no-op, so the
    // compositor has to see the unmap before the surface is mapped again.
    let weak = ui.as_weak();
    slint::Timer::single_shot(SUMMON_REMAP_DELAY, move || {
        if let Some(ui) = weak.upgrade() {
            let _ = show_window(&ui);
        }
    });
}

/// Toggle the main window's visibility: hide when visible, show when hidden.
/// Shared by the global-hotkey and system-tray handlers.
pub fn toggle_window(ui: &crate::AppWindow) {
    // Settings is modal to main; toggling main underneath it would either
    // orphan Settings or raise main above it.
    if ui.get_settings_open() {
        return;
    }
    if ComponentHandle::window(ui).is_visible() {
        hide_window(ui);
    } else {
        let _ = show_window(ui);
    }
}

/// Window resize via stored width/height.
pub fn setup_resize(ui: &crate::AppWindow) {
    let resize_origin = std::rc::Rc::new(std::cell::RefCell::new(None::<(f32, f32)>));
    {
        let origin = resize_origin.clone();
        let weak = ui.as_weak();
        ui.on_resize_start(move || {
            let ui = match weak.upgrade() {
                Some(u) => u,
                None => return,
            };
            *origin.borrow_mut() = Some((ui.get_stored_width(), ui.get_stored_height()));
        });
    }
    {
        let origin = resize_origin.clone();
        let weak = ui.as_weak();
        ui.on_resize_delta(move |dx: f32, dy: f32| {
            let ui = match weak.upgrade() {
                Some(u) => u,
                None => return,
            };
            let (base_w, base_h) = match *origin.borrow() {
                Some(s) => s,
                None => return,
            };
            let new_w = (base_w + dx).max(ui.get_min_window_width());
            let new_h = (base_h + dy).max(ui.get_min_window_height());
            ui.set_stored_width(new_w);
            ui.set_stored_height(new_h);
        });
    }
    {
        let origin = resize_origin;
        ui.on_resize_ended(move || {
            *origin.borrow_mut() = None;
        });
    }
}

/// Copy the main window's current logical size into the live settings struct.
pub fn save_current_size(
    ui: &crate::AppWindow,
    settings: &std::cell::RefCell<cliptoo_core::Settings>,
) {
    let size = slint::ComponentHandle::window(ui).size();
    let mut s = settings.borrow_mut();
    s.window_width = size.width as f64;
    s.window_height = size.height as f64;
}

fn save_size_and_hide(
    ui: &crate::AppWindow,
    settings: &std::cell::RefCell<cliptoo_core::Settings>,
    path: &Path,
) {
    save_current_size(ui, settings);
    let _ = settings.borrow().save(path);
    hide_window(ui);
}

/// Reentrancy guard shared by the close handlers. Marks the guard cell active
/// while the returned handle is alive and releases it on drop, so every exit
/// path (early returns, dropped weak handle, timer callback) resets it without
/// a manual `set(false)`. Blur-close and window-close can fire back-to-back;
/// the guard keeps the second from re-entering `save_size_and_hide` while the
/// first is still mid-flight.
struct CloseGuard(std::rc::Rc<std::cell::Cell<bool>>);

impl CloseGuard {
    /// Acquire the guard if it is free; returns `None` when a close handler is
    /// already running.
    fn try_acquire(guard: &std::rc::Rc<std::cell::Cell<bool>>) -> Option<Self> {
        if guard.get() {
            return None;
        }
        guard.set(true);
        Some(Self(guard.clone()))
    }
}

impl Drop for CloseGuard {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

pub fn setup_close_handlers(
    ui: &crate::AppWindow,
    settings: &std::rc::Rc<std::cell::RefCell<cliptoo_core::Settings>>,
    dirs: &crate::app_dirs::AppDirs,
    tray_available: &std::rc::Rc<std::cell::Cell<bool>>,
) {
    let guard = std::rc::Rc::new(std::cell::Cell::new(false));
    let path = dirs.settings_path.clone();

    {
        let guard = guard.clone();
        let s = settings.clone();
        let p = path.clone();
        let weak = ui.as_weak();
        let tray = std::rc::Rc::clone(tray_available);
        ui.on_close_window(move || {
            // No tray to reach the window again: never hide it.
            if !tray.get() {
                return;
            }
            let Some(_guard) = CloseGuard::try_acquire(&guard) else {
                return;
            };
            let Some(ui) = weak.upgrade() else {
                return;
            };
            save_size_and_hide(&ui, &s, &p);
        });
    }
    {
        let guard = guard.clone();
        let s = settings.clone();
        let p = path.clone();
        let weak = ui.as_weak();
        let tray = std::rc::Rc::clone(tray_available);
        ui.window().on_close_requested(move || {
            // OS close (Alt+F4 / taskbar) must go through the same guarded
            // hide path as ESC, or it bypasses size save, delete flush and the
            // tray check.
            if !tray.get() {
                return slint::CloseRequestResponse::KeepWindowShown;
            }
            let Some(_guard) = CloseGuard::try_acquire(&guard) else {
                return slint::CloseRequestResponse::KeepWindowShown;
            };
            let Some(ui) = weak.upgrade() else {
                return slint::CloseRequestResponse::KeepWindowShown;
            };
            save_size_and_hide(&ui, &s, &p);
            slint::CloseRequestResponse::HideWindow
        });
    }
    {
        let guard = guard.clone();
        let s = settings.clone();
        let p = path;
        let weak = ui.as_weak();
        let tray = std::rc::Rc::clone(tray_available);
        ui.on_blur_closed(move || {
            // A blur while one of our own windows still holds activation (the
            // Settings/About/Preview/QR windows) is not a loss of focus for the
            // app.
            if crate::drag::app_has_focus() {
                return;
            }
            crate::actions::dismiss_hover_preview();

            let Some(guard) = CloseGuard::try_acquire(&guard) else {
                return;
            };

            // An open popup (context menu / filter) steals the window's
            // keyboard focus, so the poll can only notice the blur via OS
            // activation. Close the menu here — it is a separate
            // top-level window and would otherwise linger over the desktop
            // after the main window hides.
            if let Some(ui) = weak.upgrade() {
                ui.invoke_close_all_popups();
            }

            // "Hide when focus is lost" off (or no tray to reach the window
            // again): losing focus leaves the window open.
            if !s.borrow().always_close_to_tray || !tray.get() {
                return;
            }

            let weak2 = weak.clone();
            let s2 = s.clone();
            let p2 = p.clone();
            slint::Timer::single_shot(Duration::ZERO, move || {
                // Hold the guard for the whole callback, not just the outer
                // blur event, so a close fired while this runs is blocked.
                let _guard = guard;
                let Some(ui) = weak2.upgrade() else {
                    return;
                };
                save_size_and_hide(&ui, &s2, &p2);
            });
        });
    }
}

/// Poll the Qt window system for whether any of the app's windows still holds
/// OS activation and mirror it into `window-active`. The Slint focus-poll in
/// MainClipArea reads this to detect blur while a popup menu is open: a popup
/// steals the main window's keyboard focus, so item focus is not a reliable
/// "still focused" signal in that state. The returned timer must be kept
/// alive for the app's lifetime.
pub fn setup_window_active_poll(ui: &crate::AppWindow) -> slint::Timer {
    let weak = ui.as_weak();
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(200),
        move || {
            if let Some(ui) = weak.upgrade() {
                // The value is only read while the window is visible (the Slint
                // focus poll); skip the Qt query while it sits in the tray.
                if ui.get_window_visible() {
                    let active = crate::drag::app_has_focus();
                    ui.set_window_active(active);
                    if !active {
                        crate::actions::dismiss_hover_preview();
                    }
                }
            }
        },
    );
    timer
}

/// Expose the monitor's available area relative to the main window so Slint
/// popups clamp to the screen rather than the window bounds.
pub fn setup_screen_bounds(ui: &crate::AppWindow) {
    let weak = ui.as_weak();
    ui.on_screen_bounds(move || {
        let Some(ui) = weak.upgrade() else {
            return crate::ScreenBounds {
                left: 0.0,
                top: 0.0,
                width: 0.0,
                height: 0.0,
            };
        };
        let (left, top, width, height) = crate::drag::available_screen_bounds(&ui);
        crate::ScreenBounds {
            left,
            top,
            width,
            height,
        }
    });
}

/// When "always close to tray" is off, the window stays open but unfocused
/// after losing focus (see `on_blur_closed`), so switching back to it (e.g.
/// Alt+Tab, taskbar) never goes through `show_window()`'s `activate_window()`
/// call. The compositor restores keyboard focus but not Qt activation, so
/// the first click would just focus the window instead of registering on
/// the widget beneath it. Re-activate on every regained-focus event to
/// close that gap.
pub fn setup_focus_regained(ui: &crate::AppWindow) {
    let weak = ui.as_weak();
    ui.on_focus_regained(move || {
        if let Some(ui) = weak.upgrade() {
            crate::drag::activate_window(&ui);
        }
    });
}
