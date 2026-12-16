//! Temp-file helpers shared by the external-tool integrations.
//!
//! "Send to app" (`send_to.rs`) writes clip content to a temp file and
//! launches an external process that reads it. "Open in default app" uses the
//! same handoff for text clips. The KWin tracker script
//! (`src/ui/src/source_app.rs`) also stages its script through [`runtime_dir`].
//!
//! Handoff files are *not* deleted on a timer: a cold editor can take longer
//! than any fixed delay to open its argument. They are left in the 0700 runtime
//! directory and removed by [`sweep_stale`] once they are clearly orphaned.

use anyhow::{Context, Result};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

/// Age at which a file in the runtime directory counts as debris from a crashed
/// run rather than in-flight work: the launched tool has long finished starting
/// by then, so the file is no longer needed.
const STALE_AGE_SECS: u64 = 3600;

/// Ephemeral, per-user directory for files handed to external processes.
///
/// `$XDG_RUNTIME_DIR` is the sanctioned location — a `0700` tmpfs the session
/// clears at logout. `$TMPDIR` is the fallback for sessions that have none.
pub fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(std::env::temp_dir)
        .join("cliptoo")
}

/// Create [`runtime_dir`] with `0700`, drop debris left by a previous crashed
/// run, and return it.
///
/// The mode matters: file contents are clipboard payloads, and the `$TMPDIR`
/// fallback can land in a directory other local users can list.
pub async fn ensure_runtime_dir() -> Result<PathBuf> {
    let dir = runtime_dir();
    tokio::fs::create_dir_all(&dir)
        .await
        .with_context(|| format!("create temp dir {}", dir.display()))?;

    let mode = std::fs::Permissions::from_mode(0o700);
    if let Err(e) = tokio::fs::set_permissions(&dir, mode).await {
        tracing::warn!("temp dir {:?}: cannot set mode 0700: {e}", dir);
    }

    sweep_stale(&dir).await;
    Ok(dir)
}

/// True for handoff files created by [`launch_with_temp_files`]. Other files in
/// the runtime dir (the KWin tracker's `.previous` record) are durable state,
/// not debris, and must survive the sweep.
fn is_handoff_file(name: &str) -> bool {
    // `cliptoo_compare_` covers leftovers from releases that had the dropped
    // compare feature.
    name.starts_with("cliptoo_compare_")
        || name.starts_with("cliptoo_sendto_")
        || name.starts_with("cliptoo_open_")
}

/// Best-effort removal of handoff files older than [`STALE_AGE_SECS`]. A file
/// still within its cleanup delay may be in the middle of being read by a
/// launched tool, so only clearly orphaned files are touched.
async fn sweep_stale(dir: &Path) {
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        if !entry.file_name().to_str().is_some_and(is_handoff_file) {
            continue;
        }
        let Ok(meta) = entry.metadata().await else {
            continue;
        };
        let Ok(modified) = meta.modified() else {
            continue;
        };
        if modified
            .elapsed()
            .is_ok_and(|age| age.as_secs() > STALE_AGE_SECS)
        {
            let _ = tokio::fs::remove_file(entry.path()).await;
        }
    }
}

/// Write `content` to `path`, creating the file readable by its owner only.
async fn write_private(path: &Path, content: &[u8]) -> std::io::Result<()> {
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .await?;
    file.write_all(content).await?;
    file.flush().await
}

/// Launch `spawn` with one or more temp files, then manage their lifecycle.
///
/// Each `files` entry maps a filename template to its content. The template
/// must contain `{}`, which is replaced with a shared UUID so every file of one
/// invocation forms a recognizable set, e.g. `"cliptoo_sendto_{}.txt"`.
///
/// `spawn` receives the fully-resolved paths and is expected to launch the
/// external process. On error the files are removed immediately; on success
/// they are left for [`sweep_stale`], because the launched tool may take a
/// while to open them.
pub async fn launch_with_temp_files<F>(files: &[(&str, &[u8])], spawn: F) -> Result<()>
where
    F: FnOnce(&[PathBuf]) -> Result<()>,
{
    let tmp_dir = ensure_runtime_dir().await?;

    let uid = Uuid::new_v4().to_string();
    let paths: Vec<PathBuf> = files
        .iter()
        .map(|(tmpl, _)| tmp_dir.join(tmpl.replace("{}", &uid)))
        .collect();

    for ((tmpl, content), path) in files.iter().zip(&paths) {
        if let Err(e) = write_private(path, content).await {
            cleanup(&paths).await;
            return Err(e).with_context(|| format!("write temp file {tmpl}"));
        }
    }

    if let Err(e) = spawn(&paths) {
        cleanup(&paths).await;
        return Err(e);
    }
    Ok(())
}

async fn cleanup(paths: &[PathBuf]) {
    for p in paths {
        let _ = tokio::fs::remove_file(p).await;
    }
}

/// Spawn `cmd` and reap it on a detached thread so a long-lived daemon does not
/// collect zombies.
pub(crate) fn spawn_detached(cmd: &mut std::process::Command) -> std::io::Result<()> {
    let mut child = cmd.spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::is_handoff_file;

    #[test]
    fn sweep_only_targets_handoff_files() {
        assert!(is_handoff_file("cliptoo_sendto_abc.txt"));
        assert!(is_handoff_file("cliptoo_open_abc.html"));
        assert!(is_handoff_file("cliptoo_compare_left_abc.txt"));
        assert!(is_handoff_file("cliptoo_compare_right_abc.txt"));
        assert!(!is_handoff_file("cliptoo-activewindow.previous"));
        assert!(!is_handoff_file("cliptoo-activewindow-123.js"));
    }
}
