use futures::StreamExt;
use std::time::Duration;
use tokio::time::timeout;

use super::portal::{bind_shortcut, clear_kglobalaccel_bindings, open_portal_session};
use super::trigger::has_bindable_key;
use super::{BindOutcome, HOTKEY_DEBOUNCE, HotkeyStatus};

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
    use std::time::Duration;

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
