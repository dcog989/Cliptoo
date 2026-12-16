//! Continuously track the application that owns the active window (the
//! "source app" for a copy) and expose it as a shared, near-real-time cache.
//!
//! KWin 6 removed the `org.kde.KWin.activeWindow` D-Bus method and reworked
//! `getWindowInfo` to take a window `uuid`; the only supported way to learn
//! the active window's application is the KWin scripting interface
//! (`org.kde.KWin` at `/Scripting`). A resident script subscribes to
//! `workspace.windowActivated` and pushes the active window's `resourceClass`
//! back to us with `callDBus` on every focus change; the callbacks arrive as
//! method calls on a dedicated session connection, which serves them through
//! the `org.cliptoo.Tracker` interface and directly updates the cache.
//!
//! A fresh on-demand query at ingest time is always stale: the listener
//! notices a copy up to one poll interval late, by which point focus may have
//! moved on. The clipboard watcher (`clipboard::watcher`) instead snapshots
//! this cache at the exact moment a selection change arrives, attributing the
//! copy to the app that actually produced it.

use std::sync::Arc;
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use futures::StreamExt;
use tracing::debug;
use zbus::message::Type;
use zbus::{MatchRule, MessageStream};

const KW_SCRIPTING_SERVICE: &str = "org.kde.KWin";
const KW_SCRIPTING_PATH: &str = "/Scripting";
const KW_SCRIPTING_IFACE: &str = "org.kde.kwin.Scripting";
const KW_SCRIPT_IFACE: &str = "org.kde.kwin.Script";
const SCRIPT_TIMEOUT: Duration = Duration::from_secs(2);
// D-Bus member the tracker script calls back on for every focus change.
// PascalCase: zbus derives the same name from the interface method, and the
// dispatch compares it byte for byte.
const SCRIPT_MEMBER: &str = "ActiveWindow";
// Interface serving `SCRIPT_MEMBER` on the tracker connection. The script must
// name it explicitly: zbus rejects a call that carries no interface field.
const TRACKER_IFACE: &str = "org.cliptoo.Tracker";
// Prefix for the per-attempt script name (see `install_tracker`). The suffix
// must differ on every attempt: KWin only runs a script under a name it has
// not loaded before.
const SCRIPT_NAME_PREFIX: &str = "cliptoo-activewindow";
static SCRIPT_GENERATION: AtomicU64 = AtomicU64::new(0);
// Bus name the script calls back on. Fixed, unlike the connection's unique
// name: KWin does not reliably replace the resident script on restart, so the
// loaded script may still be the previous process's — a fixed name makes it
// reach the running instance anyway.
const TRACKER_SERVICE: &str = "org.cliptoo.Cliptoo";
// Re-install cadence when the script can't be loaded or the stream dies
// (e.g. KWin restarted underneath us). The cache keeps its last value during
// the outage, which is better than nothing.
const RETRY_DELAY: Duration = Duration::from_secs(30);
// A first install right after startup can still fail for a transient reason
// (e.g. KWin busy while the session is coming up). Retry quickly once so a
// non-empty blacklist does not drop every clip for the full 30 s.
const FIRST_RETRY_DELAY: Duration = Duration::from_secs(2);

/// Shared cache of the active window's app id (`resourceClass`), kept current
/// by a resident KWin script. `None` while unknown (no KWin, scripting
/// unavailable, no active window).
pub type ActiveWindowCache = Arc<RwLock<Option<String>>>;

/// Start the background tracker and return the cache it maintains.
pub fn spawn_active_window_tracker() -> ActiveWindowCache {
    let cache: ActiveWindowCache = Arc::new(RwLock::new(None));
    let retry_cache = cache.clone();
    tokio::spawn(async move {
        let mut consecutive_failures: u32 = 0;
        loop {
            match install_tracker(&retry_cache).await {
                Ok(()) => {
                    debug!("active-window tracker stream ended; re-installing");
                    consecutive_failures = 0;
                }
                Err(e) => {
                    // Warn once, then go quiet: on a system without KWin the
                    // tracker can never load and must not spam the log.
                    if consecutive_failures == 0 {
                        tracing::warn!(
                            "active-window tracker unavailable: {e}; will keep retrying"
                        );
                    } else {
                        debug!("active-window tracker retry failed: {e}");
                    }
                    consecutive_failures = consecutive_failures.saturating_add(1);
                }
            }
            tokio::time::sleep(if consecutive_failures <= 1 {
                FIRST_RETRY_DELAY
            } else {
                RETRY_DELAY
            })
            .await;
        }
    });
    cache
}

/// Read the current active-window app id, if known.
pub fn current_active_app(cache: &ActiveWindowCache) -> Option<String> {
    cache.read().ok().and_then(|guard| guard.clone())
}

/// Load the resident KWin script, subscribe to its callbacks, and keep the
/// cache current until the stream ends.
async fn install_tracker(cache: &ActiveWindowCache) -> anyhow::Result<()> {
    // Dedicated connection for the fixed callback name, so a script left over
    // from an earlier process still reaches this instance (KWin does not
    // reliably replace the resident script, and the connection's unique name
    // changes on every restart). Serve the callback interface before owning
    // the name: zbus warns that calls can be lost otherwise.
    let conn = zbus::connection::Builder::session().build().await?;
    let reported = Arc::new(AtomicBool::new(false));
    conn.object_server()
        .at(
            "/",
            Tracker {
                cache: cache.clone(),
                reported: reported.clone(),
            },
        )
        .await
        .map_err(|e| anyhow::anyhow!("failed to serve the tracker interface: {e}"))?;
    conn.request_name(TRACKER_SERVICE)
        .await
        .map_err(|e| anyhow::anyhow!("failed to own {TRACKER_SERVICE}: {e}"))?;

    // Subscribe before loading the script so a fast initial `report()` can't
    // race ahead of us. Used only as a lifeline: the interface above handles
    // the calls, and a closed stream means the session bus went away.
    let rule = MatchRule::builder()
        .msg_type(Type::MethodCall)
        .member(SCRIPT_MEMBER)
        .build()?;
    let mut stream = MessageStream::for_match_rule(rule, &conn, None)
        .await
        .map_err(|e| anyhow::anyhow!("failed to subscribe to KWin callbacks: {e}"))?;
    let mut kwin_owners = kwin_owner_changes(&conn).await?;

    // per-attempt script name: KWin only executes a script the first time a
    // given name is loaded in its session. Reusing one name makes every retry
    // a silent no-op (the old handler keeps running), which is exactly what
    // killed tracking across restarts. Leftover scripts from earlier processes
    // keep reporting to the same fixed TRACKER_SERVICE, so they are harmless
    // duplicates until the next start unloads them.
    // shortcut: a crash before the name is recorded below leaks one inert
    // script until KWin restarts.
    let generation = SCRIPT_GENERATION.fetch_add(1, Ordering::Relaxed);
    let script_name = format!("{SCRIPT_NAME_PREFIX}-{}-{generation}", std::process::id());
    let runtime_dir = cliptoo_core::temp::ensure_runtime_dir().await?;
    let script_path = runtime_dir.join(format!("{script_name}.js"));

    // KWin cannot list loaded scripts, so the previous run's script can only be
    // removed by the name it was loaded under. Remember it in the runtime dir
    // (same lifetime as KWin's script engine) and unload it before loading this
    // process's script.
    let previous_path = runtime_dir.join(format!("{SCRIPT_NAME_PREFIX}.previous"));
    if let Ok(previous) = std::fs::read_to_string(&previous_path) {
        let previous = previous.trim();
        if !previous.is_empty() && previous != script_name {
            let _ = tokio::time::timeout(
                SCRIPT_TIMEOUT,
                conn.call_method(
                    Some(KW_SCRIPTING_SERVICE),
                    KW_SCRIPTING_PATH,
                    Some(KW_SCRIPTING_IFACE),
                    "unloadScript",
                    &(previous,),
                ),
            )
            .await;
        }
    }
    if let Err(e) = std::fs::write(&previous_path, &script_name) {
        tracing::warn!("tracker: cannot record script name {previous_path:?}: {e}");
    }

    let script = format!(
        "function report() {{ var w = workspace.activeWindow; var app = \"\"; if (w) {{ app = w.resourceClass || w.resourceName || \"\"; }} callDBus(\"{TRACKER_SERVICE}\", \"/\", \"{TRACKER_IFACE}\", \"{SCRIPT_MEMBER}\", app); }}\n\
         workspace.windowActivated.connect(report);\n\
         report();"
    );
    if std::fs::write(&script_path, script).is_err() {
        return Err(anyhow::anyhow!("failed to write tracker script"));
    }

    let loaded: i32 = match tokio::time::timeout(
        SCRIPT_TIMEOUT,
        conn.call_method(
            Some(KW_SCRIPTING_SERVICE),
            KW_SCRIPTING_PATH,
            Some(KW_SCRIPTING_IFACE),
            "loadScript",
            &(script_path.to_string_lossy().as_ref(), script_name.as_str()),
        ),
    )
    .await
    {
        Ok(Ok(msg)) => match msg.body().deserialize() {
            Ok(id) => id,
            Err(_) => {
                let _ = std::fs::remove_file(&script_path);
                return Err(anyhow::anyhow!("loadScript returned an unreadable id"));
            }
        },
        Ok(Err(e)) => {
            let _ = std::fs::remove_file(&script_path);
            return Err(anyhow::anyhow!("loadScript failed: {e}"));
        }
        Err(_) => {
            let _ = std::fs::remove_file(&script_path);
            return Err(anyhow::anyhow!("loadScript timed out"));
        }
    };
    if loaded < 0 {
        let _ = std::fs::remove_file(&script_path);
        return Err(anyhow::anyhow!("KWin rejected the tracker script"));
    }

    let script_obj = format!("{KW_SCRIPTING_PATH}/Script{loaded}");

    // `run` has a delayed reply that fires once the script has executed, so
    // awaiting it guarantees the initial `report()` was already issued. A hung
    // KWin must not stall the tracker, so every scripting call is bounded by
    // the same timeout.
    let run_result = tokio::time::timeout(
        SCRIPT_TIMEOUT,
        conn.call_method(
            Some(KW_SCRIPTING_SERVICE),
            script_obj.as_str(),
            Some(KW_SCRIPT_IFACE),
            "run",
            &(),
        ),
    )
    .await;
    match run_result {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => {
            let _ = std::fs::remove_file(&script_path);
            return Err(anyhow::anyhow!("script run failed: {e}"));
        }
        Err(_) => {
            let _ = std::fs::remove_file(&script_path);
            return Err(anyhow::anyhow!("script run timed out"));
        }
    }

    // KWin opens the script file at `run` time, not load time — deleting it
    // any earlier fails `run` with "Could not open …", leaving the resident
    // script dead (no top-level code, no signal connection) and the tracker
    // hanging on a stream that never sees a callback. The code lives in the
    // engine once `run` completes, so the file is safe to clean up only now.
    let _ = std::fs::remove_file(&script_path);

    // A never-used script name runs immediately, but still require the opening
    // `report()` before treating the tracker as live: a script that loaded but
    // never executed would otherwise hang here forever with every clip
    // attributed to no app.
    let report_timeout = tokio::time::timeout(SCRIPT_TIMEOUT, async {
        while !reported.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    if report_timeout.is_err() {
        return Err(anyhow::anyhow!(
            "tracker script loaded but never reported the active window"
        ));
    }

    debug!("active-window tracker installed");

    // Block on callbacks until the stream or KWin's bus owner goes away. An
    // idle KWin session legitimately produces no callbacks for a long stretch,
    // but a KWin restart emits NameOwnerChanged and drops the resident script,
    // so reconnect and reinstall it instead of waiting forever on stale state.
    loop {
        tokio::select! {
            msg = stream.next() => match msg {
                Some(Ok(_)) => {}
                Some(Err(e)) => {
                    return Err(anyhow::anyhow!("tracker stream error: {e}"));
                }
                // The stream closed (e.g. session bus restarted): re-install
                // from scratch so the script is reloaded.
                None => return Ok(()),
            },
            owner = kwin_owners.next() => match owner {
                Some(Ok(_)) => {
                    debug!("KWin owner changed; re-installing active-window tracker");
                    if let Ok(mut guard) = cache.write() {
                        *guard = None;
                    }
                    return Ok(());
                }
                Some(Err(e)) => {
                    return Err(anyhow::anyhow!("KWin owner watch failed: {e}"));
                }
                None => return Ok(()),
            },
        }
    }
}

/// Stream with one item per owner change of `org.kde.KWin` — a restart or a
/// crash that leaves the resident tracker script gone.
async fn kwin_owner_changes(conn: &zbus::Connection) -> anyhow::Result<MessageStream> {
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender("org.freedesktop.DBus")
        .path("/org/freedesktop/DBus")
        .interface("org.freedesktop.DBus")
        .member("NameOwnerChanged")
        .add_arg(KW_SCRIPTING_SERVICE)
        .build()?;
    Ok(MessageStream::for_match_rule(rule, conn, None).await?)
}

/// Callback target for the KWin tracker script. The script calls
/// [`SCRIPT_MEMBER`] on this interface for every focus change.
struct Tracker {
    cache: ActiveWindowCache,
    reported: Arc<AtomicBool>,
}

#[zbus::interface(name = "org.cliptoo.Tracker")]
impl Tracker {
    fn active_window(&self, app: String) {
        let app = (!app.is_empty()).then_some(app);
        if let Ok(mut guard) = self.cache.write() {
            *guard = app;
        }
        self.reported.store(true, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::{SCRIPT_MEMBER, TRACKER_IFACE, Tracker};
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use zbus::object_server::Interface;

    /// The script spells the interface name out as a literal; keep it in sync
    /// with the attribute on `Tracker`.
    #[test]
    fn tracker_interface_name_matches_the_script() {
        assert_eq!(Tracker::name().as_str(), TRACKER_IFACE);
    }

    /// The script spells the member out as a literal too, and zbus rejects a
    /// callback whose member does not match the method name exactly.
    #[test]
    fn tracker_member_matches_the_script() {
        let tracker = Tracker {
            cache: Default::default(),
            reported: Arc::new(AtomicBool::new(false)),
        };
        let mut xml = String::new();
        tracker.introspect_to_writer(&mut xml, 0);
        assert!(xml.contains(&format!(r#"name="{SCRIPT_MEMBER}""#)), "{xml}");
    }
}
