use std::time::Duration;

mod portal;
mod runner;
mod trigger;

pub use runner::run_hotkey_loop;
pub(crate) use trigger::{has_bindable_key, split_trigger};

pub(super) const PORTAL_DEST: &str = "org.freedesktop.portal.Desktop";
pub(super) const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
pub(super) const HOST_REGISTRY_IFACE: &str = "org.freedesktop.host.portal.Registry";

/// Application id used to register with the portal. Must match the basename
/// of an installed `.desktop` file (the PKGBUILD installs `cliptoo.desktop`).
pub(super) const APP_ID: &str = "cliptoo";

/// How long a hotkey value must stay unchanged before a re-registration is
/// triggered.
pub(super) const HOTKEY_DEBOUNCE: Duration = Duration::from_millis(800);

/// Timeout for the non-interactive `CreateSession` call. `BindShortcuts` is
/// interactive (the portal shows a confirmation dialog), so it has no timeout.
pub(super) const CREATE_SESSION_TIMEOUT: Duration = Duration::from_secs(10);

/// Registration state surfaced to the Settings window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotkeyStatus {
    Registered,
    /// Binding failed or the user cancelled the portal confirmation.
    Failed,
    /// The configured trigger has no bindable key.
    Invalid,
}

/// What `BindShortcuts` returned for the single shortcut.
pub(super) enum BindOutcome {
    Bound,
    Cancelled,
}
