use anyhow::{Context, Result, anyhow};
use ashpd::desktop::global_shortcuts::{BindShortcutsOptions, GlobalShortcuts, NewShortcut};
use ashpd::desktop::{CreateSessionOptions, Session};
use futures::StreamExt;
use std::collections::HashMap;
use std::time::Duration;
use tokio::time::timeout;
use tracing::info;
use zbus::message::Type;
use zbus::{Connection, MatchRule, MessageStream, Variant};

const PORTAL_DEST: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const HOST_REGISTRY_IFACE: &str = "org.freedesktop.host.portal.Registry";

/// Application id used to register with the portal. Must match the basename
/// of an installed `.desktop` file (the PKGBUILD installs `cliptoo.desktop`).
const APP_ID: &str = "cliptoo";

/// How long a hotkey value must stay unchanged before a re-registration is
/// triggered.
const HOTKEY_DEBOUNCE: Duration = Duration::from_millis(800);

/// Timeout for the non-interactive `CreateSession` call. `BindShortcuts` is
/// interactive (the portal shows a confirmation dialog), so it has no timeout.
const CREATE_SESSION_TIMEOUT: Duration = Duration::from_secs(10);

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
enum BindOutcome {
    Bound,
    Cancelled,
}

/// Map a key token (as displayed in Settings) to the XKB keysym name the
/// portal backend (`xdg-desktop-portal-kde`'s `XdgShortcut::parse`) matches
/// via `xkb_keysym_from_name`. Letters, digits and most named keys (F5,
/// Return, …) round-trip unchanged, but ASCII punctuation the UI reports
/// literally (`+`, `-`, `=`, …) and named keys whose keysym differs from the
/// display name (`PageUp` → `Prior`, `Backspace` → `BackSpace`, `Space` →
/// `space`, …) must be translated — otherwise the key fails to parse and the
/// shortcut is registered with nothing bound.
fn to_xdg_key(key: &str) -> &str {
    match key {
        "+" => "plus",
        "-" => "minus",
        "=" => "equal",
        "/" => "slash",
        "*" => "asterisk",
        "," => "comma",
        "." => "period",
        ";" => "semicolon",
        ":" => "colon",
        "'" => "apostrophe",
        "\"" => "quotedbl",
        "`" => "grave",
        "~" => "asciitilde",
        "!" => "exclam",
        "@" => "at",
        "#" => "numbersign",
        "$" => "dollar",
        "%" => "percent",
        "^" => "asciicircum",
        "&" => "ampersand",
        "(" => "parenleft",
        ")" => "parenright",
        "_" => "underscore",
        "{" => "braceleft",
        "}" => "braceright",
        "[" => "bracketleft",
        "]" => "bracketright",
        "|" => "bar",
        "\\" => "backslash",
        "<" => "less",
        ">" => "greater",
        "?" => "question",
        " " | "Space" => "space",
        "UpArrow" => "Up",
        "DownArrow" => "Down",
        "LeftArrow" => "Left",
        "RightArrow" => "Right",
        "PageUp" => "Prior",
        "PageDown" => "Next",
        "Backtab" => "ISO_Left_Tab",
        "Backspace" => "BackSpace",
        "CapsLock" => "Caps_Lock",
        "ScrollLock" => "Scroll_Lock",
        "ShiftR" => "Shift_R",
        "ControlR" => "Control_R",
        "MetaR" => "Meta_R",
        "SysReq" => "Print",
        "Stop" => "XF86_Stop",
        "Back" => "XF86Back",
        "AltGr" => "ISO_Level3_Shift",
        _ => key,
    }
}

/// Split a hotkey into its modifier part and its key token. A trailing `+` is
/// the plus key itself, not a separator.
fn split_trigger(trigger: &str) -> (&str, &str) {
    match trigger.strip_suffix('+') {
        Some(before) => (before, "+"),
        None => match trigger.rsplit_once('+') {
            Some((mods, key)) => (mods, key),
            // A single token is the bare key (e.g. `F5`).
            None => ("", trigger),
        },
    }
}

/// Tokens that name a modifier rather than a key. A trigger that ends in one
/// has no key to bind: the portal accepts it, binds nothing, and reports
/// success, so the hotkey silently never fires.
const MODIFIER_NAMES: [&str; 13] = [
    "CTRL", "CONTROL", "SHIFT", "ALT", "ALTGR", "META", "SUPER", "LOGO", "WIN", "CAPS", "CAPSLOCK",
    "NUM", "NUMLOCK",
];

/// Map a modifier token to the only set the portal backend parses.
/// `ALTGR` is accepted as `ALT` because KDE reports the right Alt key (AltGr)
/// as the Alt modifier.
fn portal_modifier(token: &str) -> Option<&'static str> {
    match token.to_ascii_uppercase().as_str() {
        "CTRL" | "CONTROL" => Some("CTRL"),
        "SHIFT" => Some("SHIFT"),
        "CAPS" | "CAPSLOCK" => Some("CAPS"),
        "ALT" | "ALTGR" => Some("ALT"),
        "NUM" | "NUMLOCK" => Some("NUM"),
        "META" | "SUPER" | "LOGO" | "WIN" => Some("LOGO"),
        _ => None,
    }
}

/// True when the trigger ends in a real key and every modifier is one the
/// portal understands. `clean_hotkey_text` turns a capture with no key
/// (`Ctrl+`) into `CTRL`, and a hand-edited settings file can hold the same,
/// so this is checked before touching the portal.
pub(crate) fn has_bindable_key(trigger: &str) -> bool {
    let (mods, key) = split_trigger(trigger);
    !key.is_empty()
        && !MODIFIER_NAMES.iter().any(|m| key.eq_ignore_ascii_case(m))
        && mods
            .split('+')
            .filter(|m| !m.is_empty())
            .all(|m| portal_modifier(m).is_some())
}

/// Convert a Qt-style hotkey string (as stored in settings, e.g. `Ctrl+Alt+z`)
/// to the XDG Shortcuts spec format the portal expects (e.g. `CTRL+ALT+z`).
///
/// The portal backend (xdg-desktop-portal-kde's `XdgShortcut::parse`) matches
/// modifier names case-sensitively against `{SHIFT, CAPS, CTRL, ALT, NUM, LOGO}`,
/// so a mixed-case trigger like `Ctrl+Alt+z` fails to parse and the shortcut is
/// registered with no key bound. Normalise the modifier tokens here instead of
/// changing what the user types in the settings UI.
///
/// A `+` key collides with the `+` separator (`Ctrl++` = Ctrl + the plus key),
/// and the backend rejects a literal `++` ("empty modifier"). The key token is
/// therefore split off from the right and translated to its keysym name, so a
/// `Ctrl++` hotkey becomes `CTRL+plus`.
fn to_xdg_trigger(trigger: &str) -> String {
    let (mods_str, key) = split_trigger(trigger);

    let mods = mods_str
        .split('+')
        .filter(|m| !m.is_empty())
        .map(|m| match portal_modifier(m) {
            Some(mapped) => mapped.to_string(),
            None => m.to_ascii_uppercase(),
        })
        .collect::<Vec<_>>();

    let mut out = mods.join("+");
    if !out.is_empty() {
        out.push('+');
    }
    out.push_str(to_xdg_key(key));
    out
}

/// Stream with one item per owner change of `org.freedesktop.portal.Desktop`
/// — a start, a crash or a package-upgrade restart.
async fn portal_owner_changes(conn: &Connection) -> Result<MessageStream> {
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender("org.freedesktop.DBus")
        .path("/org/freedesktop/DBus")
        .interface("org.freedesktop.DBus")
        .member("NameOwnerChanged")
        .add_arg(PORTAL_DEST)
        .build()?;
    Ok(MessageStream::for_match_rule(rule, conn, None).await?)
}

/// Register the app id with the host portal registry. Best-effort: if it
/// fails, the portal rejects `CreateSession` on its own with a clearer error
/// in the log.
async fn register_app_id(conn: &Connection) {
    let reg_options = HashMap::<&str, Variant>::new();
    match conn
        .call_method(
            Some(PORTAL_DEST),
            PORTAL_PATH,
            Some(HOST_REGISTRY_IFACE),
            "Register",
            &(APP_ID, &reg_options),
        )
        .await
    {
        Ok(_) => info!("registered app id {APP_ID} with the portal"),
        Err(e) => {
            tracing::warn!(
                "failed to register app id {APP_ID} with the portal: {e}. \
                 The XDG Desktop Portal requires an app id to register a \
                 global shortcut; ensure cliptoo is installed with its \
                 `.desktop` file (matching `{APP_ID}.desktop`)."
            );
        }
    }
}

/// Open one portal connection and `GlobalShortcuts` session, plus the stream
/// that reports portal restarts. The session is reused across hotkey edits;
/// it is only closed when the portal/session ends or the app exits.
async fn open_portal_session() -> Result<(GlobalShortcuts, Session<GlobalShortcuts>, MessageStream)>
{
    let conn = Connection::session()
        .await
        .context("session bus connection")?;

    // The portal rejects `CreateSession` with "An app id is required" unless
    // it can identify the calling app. For an unsandboxed host app the only
    // portable way to supply one is the host Registry interface; the app id
    // must match an installed `.desktop` file basename. This MUST be the
    // first portal call on this connection, so it is done before anything
    // else.
    register_app_id(&conn).await;

    // A portal restart destroys every session, but zbus keeps this process's
    // signal streams open across the bus-name owner change (it follows the new
    // owner), so the Activated stream would wait forever on a session that no
    // longer exists. Watch the portal name and end the session when it changes,
    // so the outer loop registers a fresh one.
    let portal_owner_changed = portal_owner_changes(&conn)
        .await
        .context("cannot watch the portal bus name")?;

    let proxy = GlobalShortcuts::with_connection(conn)
        .await
        .context("GlobalShortcuts portal proxy")?;

    let session = match timeout(
        CREATE_SESSION_TIMEOUT,
        proxy.create_session(CreateSessionOptions::default()),
    )
    .await
    {
        Ok(Ok(session)) => session,
        Ok(Err(e)) => return Err(e).context("creating a GlobalShortcuts session"),
        Err(_) => return Err(anyhow!("timed out creating a GlobalShortcuts session")),
    };

    Ok((proxy, session, portal_owner_changed))
}

/// True only for the portal response that means the user declined the dialog.
/// Other errors are transient and are retried with backoff.
fn is_cancelled(err: &ashpd::Error) -> bool {
    matches!(
        err,
        ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled)
    )
}

/// Bind the single toggle shortcut on an existing session. `BindShortcuts` is
/// interactive on KDE: the portal shows a confirmation dialog, so this call
/// deliberately has no timeout. A cancelled dialog returns `Cancelled` so the
/// caller does not immediately re-prompt.
async fn bind_shortcut(
    proxy: &GlobalShortcuts,
    session: &Session<GlobalShortcuts>,
    shortcut_id: &str,
    description: &str,
    trigger: &str,
) -> Result<BindOutcome> {
    let trigger = to_xdg_trigger(trigger);
    let shortcut = NewShortcut::new(shortcut_id.to_string(), description.to_string())
        .preferred_trigger(Some(trigger.as_str()));
    let bind_request = proxy
        .bind_shortcuts(session, &[shortcut], None, BindShortcutsOptions::default())
        .await
        .context("BindShortcuts failed")?;

    match bind_request.response() {
        Ok(_) => {
            info!("registered global shortcut {shortcut_id}: {trigger}");
            Ok(BindOutcome::Bound)
        }
        Err(e) if is_cancelled(&e) => {
            tracing::warn!("global shortcut bind was cancelled by the user");
            Ok(BindOutcome::Cancelled)
        }
        Err(e) => Err(e).context("BindShortcuts response failed"),
    }
}

/// Best-effort: remove `action` from KGlobalAccel so a changed hotkey takes
/// effect.
///
/// The portal's `BindShortcuts` keeps the keys already stored for a shortcut
/// that exists in KGlobalAccel (it treats it as "returning" and restores the
/// stored keys, ignoring the new `preferred_trigger`). Removing the action
/// first makes the portal see it as new and apply the changed trigger.
/// KDE-specific; on other backends this is a harmless no-op.
pub async fn clear_kglobalaccel_bindings(action: &str) {
    const KGLOBALACCEL_DEST: &str = "org.kde.kglobalaccel";
    const KGLOBALACCEL_PATH: &str = "/kglobalaccel";
    const KGLOBALACCEL_IFACE: &str = "org.kde.KGlobalAccel";

    let Ok(conn) = Connection::session().await else {
        return;
    };
    let _ = conn
        .call_method(
            Some(KGLOBALACCEL_DEST),
            KGLOBALACCEL_PATH,
            Some(KGLOBALACCEL_IFACE),
            "unregister",
            &(APP_ID, action),
        )
        .await;
}

/// How long to wait after a failed registration before retrying. Keeps a
/// late-starting portal from leaving the hotkey unregistered forever: on
/// login, `xdg-desktop-portal` typically starts *after* autostart apps. The
/// delay is long enough to be a silent background retry and short enough
/// that a user who installed/fixed the portal gets the hotkey back promptly.
const REGISTRATION_RETRY_DELAY: Duration = Duration::from_secs(15);

/// Ceiling for the retry delay. Without it a machine with no portal backend
/// would query the portal forever at the base rate; with it the cost settles
/// at one attempt every few minutes.
const MAX_REGISTRATION_RETRY_DELAY: Duration = Duration::from_secs(300);

/// Compute the next retry delay and remember the hotkey it belongs to.
fn next_retry_delay(
    retry_delay: &mut Duration,
    failed_hotkey: &mut Option<String>,
    hotkey: &str,
) -> Duration {
    *retry_delay = if failed_hotkey.as_deref() == Some(hotkey) {
        (*retry_delay * 2).min(MAX_REGISTRATION_RETRY_DELAY)
    } else {
        REGISTRATION_RETRY_DELAY
    };
    *failed_hotkey = Some(hotkey.to_string());
    *retry_delay
}

/// Publish the current registration state to the Settings window, skipping
/// identical consecutive values.
fn publish_status(tx: &tokio::sync::watch::Sender<Option<HotkeyStatus>>, status: HotkeyStatus) {
    let next = Some(status);
    if *tx.borrow() != next {
        let _ = tx.send(next);
    }
}

/// Wait until the hotkey value has stopped changing for `HOTKEY_DEBOUNCE`.
/// Returns `true` when the sender has been dropped (shutdown).
async fn wait_for_quiet_hotkey(hotkey_rx: &mut tokio::sync::watch::Receiver<String>) -> bool {
    loop {
        match timeout(HOTKEY_DEBOUNCE, hotkey_rx.changed()).await {
            Err(_) => return false,
            Ok(Err(_)) => return true,
            Ok(Ok(())) => {}
        }
    }
}

/// Wait for the next hotkey change and let the edit settle. Returns `true`
/// when the sender has been dropped (shutdown).
async fn wait_for_hotkey_change(hotkey_rx: &mut tokio::sync::watch::Receiver<String>) -> bool {
    match hotkey_rx.changed().await {
        Ok(()) => {}
        Err(_) => return true,
    }
    wait_for_quiet_hotkey(hotkey_rx).await
}

/// Wait for the next registration attempt: the retry interval, or the user
/// finishing a hotkey edit (debounced), whichever comes first. Returns `true`
/// when the sender has been dropped (shutdown).
async fn wait_for_retry(
    hotkey_rx: &mut tokio::sync::watch::Receiver<String>,
    retry_delay: Duration,
) -> bool {
    tokio::select! {
        changed = hotkey_rx.changed() => match changed {
            Ok(()) => {}
            Err(_) => return true,
        },
        _ = tokio::time::sleep(retry_delay) => return false,
    }

    // The hotkey changed: debounce the rest of the edit, then re-register
    // with the final combo.
    wait_for_quiet_hotkey(hotkey_rx).await
}

/// Sleep until `deadline`, or forever when there is no pending edit. Used as
/// a guarded `select!` branch for the debounce timer.
async fn sleep_until_optional(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending::<()>().await,
    }
}

enum SessionExit {
    Shutdown,
    Reconnect,
    RebindFailed,
}

/// Keep the global toggle shortcut registered. Re-registers on the existing
/// portal session when the user changes the hotkey (debounced), and recreates
/// the session when the portal restarts, the session closes, or registration
/// fails (the portal was not yet running).
pub async fn run_hotkey_loop(
    ui: slint::Weak<crate::AppWindow>,
    mut hotkey_rx: tokio::sync::watch::Receiver<String>,
    status_tx: tokio::sync::watch::Sender<Option<HotkeyStatus>>,
) {
    const TOGGLE_ID: &str = "toggle-cliptoo";
    // User-visible label for the shortcut shown by the portal backend (e.g.
    // KDE's "Configure Shortcuts" dialog).
    const TOGGLE_DESCRIPTION: &str = "Toggle the Cliptoo window";

    let mut retry_delay = REGISTRATION_RETRY_DELAY;
    let mut failed_hotkey: Option<String> = None;

    'sessions: loop {
        let main_hotkey = hotkey_rx.borrow().clone();
        if !has_bindable_key(&main_hotkey) {
            tracing::warn!("hotkey '{main_hotkey}' has no bindable key; waiting for a valid one");
            publish_status(&status_tx, HotkeyStatus::Invalid);
            if wait_for_hotkey_change(&mut hotkey_rx).await {
                break 'sessions;
            }
            continue 'sessions;
        }

        let (proxy, session, mut portal_owner_changed) = match open_portal_session().await {
            Ok(opened) => opened,
            Err(e) => {
                tracing::warn!("Global shortcuts unavailable: {e:#}");
                publish_status(&status_tx, HotkeyStatus::Failed);
                let delay = next_retry_delay(&mut retry_delay, &mut failed_hotkey, &main_hotkey);
                if wait_for_retry(&mut hotkey_rx, delay).await {
                    break 'sessions;
                }
                continue 'sessions;
            }
        };

        let mut activated = match proxy.receive_activated().await {
            Ok(stream) => stream,
            Err(e) => {
                tracing::warn!("failed to subscribe to Activated signals: {e}");
                let _ = session.close().await;
                publish_status(&status_tx, HotkeyStatus::Failed);
                let delay = next_retry_delay(&mut retry_delay, &mut failed_hotkey, &main_hotkey);
                if wait_for_retry(&mut hotkey_rx, delay).await {
                    break 'sessions;
                }
                continue 'sessions;
            }
        };

        let mut session_closed = match session.receive_closed().await {
            Ok(stream) => stream,
            Err(e) => {
                tracing::warn!("failed to watch the shortcut session: {e}");
                let _ = session.close().await;
                publish_status(&status_tx, HotkeyStatus::Failed);
                let delay = next_retry_delay(&mut retry_delay, &mut failed_hotkey, &main_hotkey);
                if wait_for_retry(&mut hotkey_rx, delay).await {
                    break 'sessions;
                }
                continue 'sessions;
            }
        };

        let mut current_hotkey = main_hotkey.clone();
        match bind_shortcut(
            &proxy,
            &session,
            TOGGLE_ID,
            TOGGLE_DESCRIPTION,
            &current_hotkey,
        )
        .await
        {
            Ok(BindOutcome::Bound) => {
                retry_delay = REGISTRATION_RETRY_DELAY;
                failed_hotkey = None;
                publish_status(&status_tx, HotkeyStatus::Registered);
            }
            Ok(BindOutcome::Cancelled) => {
                // Keep the session so a later edit can rebind on it, but do
                // not re-open the confirmation dialog until the user asks.
                retry_delay = REGISTRATION_RETRY_DELAY;
                failed_hotkey = None;
                publish_status(&status_tx, HotkeyStatus::Failed);
            }
            Err(e) => {
                tracing::warn!("BindShortcuts failed: {e:#}");
                let _ = session.close().await;
                publish_status(&status_tx, HotkeyStatus::Failed);
                let delay = next_retry_delay(&mut retry_delay, &mut failed_hotkey, &current_hotkey);
                if wait_for_retry(&mut hotkey_rx, delay).await {
                    break 'sessions;
                }
                continue 'sessions;
            }
        }

        let mut debounce_deadline: Option<tokio::time::Instant> = None;
        let exit = loop {
            tokio::select! {
                signal = activated.next() => match signal {
                    Some(event) => {
                        if event.shortcut_id() == TOGGLE_ID {
                            let weak = ui.clone();
                            let _ = weak.upgrade_in_event_loop(move |ui| {
                                // Re-map instead of toggling: a minimized window's
                                // state cannot be trusted, and the shortcut must always
                                // bring the window back focused.
                                crate::window::summon_window(&ui);
                            });
                        }
                    }
                    None => {
                        tracing::warn!("global shortcut activation stream ended; re-registering");
                        break SessionExit::Reconnect;
                    }
                },
                closed = session_closed.next() => {
                    let _ = closed;
                    tracing::warn!("global shortcut session closed; re-registering");
                    break SessionExit::Reconnect;
                },
                change = portal_owner_changed.next() => {
                    match change {
                        Some(Ok(_)) => tracing::warn!(
                            "the XDG Desktop Portal restarted; re-registering the global shortcut"
                        ),
                        Some(Err(e)) => {
                            tracing::warn!("portal bus-name watch failed: {e}; re-registering");
                        }
                        None => tracing::warn!("portal bus-name watch ended; re-registering"),
                    }
                    break SessionExit::Reconnect;
                },
                changed = hotkey_rx.changed() => match changed {
                    Ok(()) => {
                        debounce_deadline = Some(tokio::time::Instant::now() + HOTKEY_DEBOUNCE);
                    }
                    Err(_) => break SessionExit::Shutdown,
                },
                _ = sleep_until_optional(debounce_deadline), if debounce_deadline.is_some() => {
                    debounce_deadline = None;
                    let new_hotkey = hotkey_rx.borrow().clone();
                    if !has_bindable_key(&new_hotkey) {
                        tracing::warn!(
                            "hotkey '{new_hotkey}' has no bindable key; keeping the previous shortcut"
                        );
                        publish_status(&status_tx, HotkeyStatus::Invalid);
                        continue;
                    }
                    if new_hotkey != current_hotkey {
                        clear_kglobalaccel_bindings(TOGGLE_ID).await;
                    }
                    match bind_shortcut(
                        &proxy,
                        &session,
                        TOGGLE_ID,
                        TOGGLE_DESCRIPTION,
                        &new_hotkey,
                    )
                    .await
                    {
                        Ok(BindOutcome::Bound) => {
                            current_hotkey = new_hotkey;
                            retry_delay = REGISTRATION_RETRY_DELAY;
                            failed_hotkey = None;
                            publish_status(&status_tx, HotkeyStatus::Registered);
                        }
                        Ok(BindOutcome::Cancelled) => {
                            current_hotkey = new_hotkey;
                            publish_status(&status_tx, HotkeyStatus::Failed);
                        }
                        Err(e) => {
                            tracing::warn!("rebinding the global shortcut failed: {e:#}");
                            publish_status(&status_tx, HotkeyStatus::Failed);
                            break SessionExit::RebindFailed;
                        }
                    }
                }
            }
        };

        let _ = session.close().await;
        match exit {
            SessionExit::Shutdown => break 'sessions,
            SessionExit::Reconnect => continue 'sessions,
            SessionExit::RebindFailed => {
                let failed = hotkey_rx.borrow().clone();
                let delay = next_retry_delay(&mut retry_delay, &mut failed_hotkey, &failed);
                if wait_for_retry(&mut hotkey_rx, delay).await {
                    break 'sessions;
                }
                continue 'sessions;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn to_xdg_trigger_normalises_modifiers() {
        assert_eq!(to_xdg_trigger("Ctrl+Alt+z"), "CTRL+ALT+z");
        assert_eq!(to_xdg_trigger("Control+Super+p"), "CTRL+LOGO+p");
        assert_eq!(to_xdg_trigger("Shift+Win+F5"), "SHIFT+LOGO+F5");
        assert_eq!(to_xdg_trigger("AltGr+Q"), "ALT+Q");
    }

    #[test]
    fn to_xdg_trigger_leaves_bare_keys_alone() {
        assert_eq!(to_xdg_trigger("F5"), "F5");
        assert_eq!(to_xdg_trigger("a"), "a");
    }

    #[test]
    fn to_xdg_trigger_translates_punctuation_keys() {
        assert_eq!(to_xdg_trigger("Ctrl++"), "CTRL+plus");
        assert_eq!(to_xdg_trigger("+"), "plus");
        assert_eq!(to_xdg_trigger("Ctrl+-"), "CTRL+minus");
        assert_eq!(to_xdg_trigger("Ctrl+="), "CTRL+equal");
        assert_eq!(to_xdg_trigger("Ctrl+."), "CTRL+period");
        assert_eq!(to_xdg_trigger("Ctrl+<"), "CTRL+less");
        assert_eq!(to_xdg_trigger("Ctrl+>"), "CTRL+greater");
        assert_eq!(to_xdg_trigger("Shift+?"), "SHIFT+question");
    }

    #[test]
    fn to_xdg_trigger_maps_named_keys_to_keysyms() {
        assert_eq!(to_xdg_trigger("Ctrl+Backspace"), "CTRL+BackSpace");
        assert_eq!(to_xdg_trigger("Ctrl+PageUp"), "CTRL+Prior");
        assert_eq!(to_xdg_trigger("Ctrl+UpArrow"), "CTRL+Up");
        assert_eq!(to_xdg_trigger("Ctrl+ScrollLock"), "CTRL+Scroll_Lock");
        assert_eq!(to_xdg_trigger("Ctrl+F12"), "CTRL+F12");
        assert_eq!(to_xdg_trigger("Ctrl+Space"), "CTRL+space");
        assert_eq!(to_xdg_trigger("Ctrl+ShiftR"), "CTRL+Shift_R");
        assert_eq!(to_xdg_trigger("Ctrl+Back"), "CTRL+XF86Back");
    }

    #[test]
    fn split_trigger_keeps_a_trailing_plus_as_the_key() {
        assert_eq!(split_trigger("Ctrl+Alt+Q"), ("Ctrl+Alt", "Q"));
        assert_eq!(split_trigger("F5"), ("", "F5"));
        assert_eq!(split_trigger("Ctrl++"), ("Ctrl+", "+"));
        assert_eq!(split_trigger("+"), ("", "+"));
    }

    #[test]
    fn has_bindable_key_rejects_bare_modifiers_and_unknown_modifiers() {
        assert!(has_bindable_key("Ctrl+Alt+Q"));
        assert!(has_bindable_key("Ctrl++"));
        assert!(has_bindable_key("F5"));
        assert!(has_bindable_key("AltGr+Q"));
        // What `clean_hotkey_text` makes of a capture with no key.
        assert!(!has_bindable_key("CTRL"));
        assert!(!has_bindable_key("Ctrl+Shift"));
        assert!(!has_bindable_key(""));
        assert!(!has_bindable_key("Hyper+Q"));
    }

    #[test]
    fn only_cancelled_responses_are_treated_as_user_cancel() {
        assert!(is_cancelled(&ashpd::Error::Response(
            ashpd::desktop::ResponseError::Cancelled
        )));
        assert!(!is_cancelled(&ashpd::Error::Response(
            ashpd::desktop::ResponseError::Other
        )));
    }

    #[test]
    fn retry_delay_backs_off_and_resets_for_another_hotkey() {
        let mut delay = REGISTRATION_RETRY_DELAY;
        let mut failed = None;
        assert_eq!(
            next_retry_delay(&mut delay, &mut failed, "Ctrl+Alt+Q"),
            REGISTRATION_RETRY_DELAY
        );
        assert_eq!(
            next_retry_delay(&mut delay, &mut failed, "Ctrl+Alt+Q"),
            REGISTRATION_RETRY_DELAY * 2
        );
        assert_eq!(
            next_retry_delay(&mut delay, &mut failed, "Ctrl+Alt+W"),
            REGISTRATION_RETRY_DELAY
        );
    }

    #[tokio::test]
    async fn wait_for_retry_returns_after_delay() {
        let (_tx, mut rx) = tokio::sync::watch::channel(String::from("Ctrl+Alt+Q"));
        // No hotkey change: the retry interval elapses and we re-register.
        assert!(!wait_for_retry(&mut rx, Duration::from_millis(10)).await);
    }

    #[tokio::test]
    async fn wait_for_retry_stops_on_shutdown() {
        let (tx, mut rx) = tokio::sync::watch::channel(String::from("Ctrl+Alt+Q"));
        drop(tx);
        assert!(wait_for_retry(&mut rx, Duration::from_secs(60)).await);
    }

    #[tokio::test]
    async fn wait_for_hotkey_change_stops_on_shutdown() {
        let (tx, mut rx) = tokio::sync::watch::channel(String::from("Ctrl+Alt+Q"));
        drop(tx);
        assert!(wait_for_hotkey_change(&mut rx).await);
    }
}
