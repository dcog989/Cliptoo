use anyhow::{Context, Result, anyhow};
use ashpd::desktop::global_shortcuts::{BindShortcutsOptions, GlobalShortcuts, NewShortcut};
use ashpd::desktop::{CreateSessionOptions, Session};
use std::collections::HashMap;
use tokio::time::timeout;
use tracing::info;
use zbus::message::Type;
use zbus::{Connection, MatchRule, MessageStream, Variant};

use super::trigger::to_xdg_trigger;
use super::{
    APP_ID, BindOutcome, CREATE_SESSION_TIMEOUT, HOST_REGISTRY_IFACE, PORTAL_DEST, PORTAL_PATH,
};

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
pub(super) async fn open_portal_session()
-> Result<(GlobalShortcuts, Session<GlobalShortcuts>, MessageStream)> {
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
pub(super) async fn bind_shortcut(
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
pub(super) async fn clear_kglobalaccel_bindings(action: &str) {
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

#[cfg(test)]
mod tests {
    use super::is_cancelled;

    #[test]
    fn only_cancelled_responses_are_treated_as_user_cancel() {
        assert!(is_cancelled(&ashpd::Error::Response(
            ashpd::desktop::ResponseError::Cancelled
        )));
        assert!(!is_cancelled(&ashpd::Error::Response(
            ashpd::desktop::ResponseError::Other
        )));
    }
}
