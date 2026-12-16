//! Shared, lazily-initialized D-Bus session connection.
//!
//! `zbus::Connection::session()` opens a fresh socket and runs the SASL
//! handshake on every call — it is not cached internally by zbus. Several
//! call sites need a session-bus connection (`theme::detect_system_dark`,
//! `theme::detect_system_accent`, and the settings theme preview), so
//! establishing it once and reusing the same `Connection` (which is cheaply
//! `Clone`, backed by an `Arc` internally) avoids paying that setup cost
//! repeatedly. The active-window tracker owns its own connection instead:
//! it needs a well-known name and an object server.

use tokio::sync::Mutex;
use zbus::Connection;

static SESSION_CONNECTION: Mutex<Option<Connection>> = Mutex::const_new(None);

/// The shared session-bus connection, connecting on first use only, and
/// reconnecting after the bus it was connected to has gone away (a
/// dbus-broker restart would otherwise leave every later call on a dead
/// socket).
pub async fn session() -> zbus::Result<Connection> {
    // The async lock is held across the connect so concurrent first callers
    // wait for one connection instead of each opening their own.
    let mut guard = SESSION_CONNECTION.lock().await;
    if let Some(conn) = guard.as_ref().filter(|conn| !conn.is_closed()) {
        return Ok(conn.clone());
    }

    let conn = Connection::session().await?;
    *guard = Some(conn.clone());
    Ok(conn)
}
