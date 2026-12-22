//! One-way snapshot of bookmarked clips (and, when enabled, inline text clips)
//! to a user-chosen folder.
//!
//! The folder is expected to be synced externally (Dropbox, Google Drive, a
//! network drive). Each machine writes its own `cliptoo-bookmarks-<host>.json`
//! (the historical file-name prefix is kept so existing backups remain
//! restorable) so two machines backing up to the same folder cannot overwrite
//! or conflict with each other. The snapshot reuses the JSON export/import
//! format.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result, bail};

/// Quiet period after a backup-relevant change before the snapshot is rewritten,
/// so rapid changes write the file once.
const BACKUP_DEBOUNCE: Duration = Duration::from_secs(2);
/// File-name prefix for the per-machine snapshot. Kept as the historical
/// `bookmarks` name so existing backups stay restorable.
const BACKUP_FILE_PREFIX: &str = "cliptoo-bookmarks";
/// Fallback host label when the hostname cannot be read or sanitizes to empty.
const HOST_FALLBACK: &str = "host";
/// Cap on the sanitized host label so an overlong environment value cannot
/// exceed filesystem name limits.
const HOST_LABEL_MAX_CHARS: usize = 64;

static BACKUP_DIR: OnceLock<Mutex<String>> = OnceLock::new();
static INCLUDE_TEXT: AtomicBool = AtomicBool::new(true);
static REQUEST_GENERATION: AtomicU64 = AtomicU64::new(0);
/// Serialises snapshot writes between the debounced background task and the
/// manual "Back up now" action; both target the same `.tmp` sibling path.
static WRITE_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

fn dir_slot() -> &'static Mutex<String> {
    BACKUP_DIR.get_or_init(|| Mutex::new(String::new()))
}

fn write_lock() -> &'static tokio::sync::Mutex<()> {
    WRITE_LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Record the configured backup folder for background triggers.
pub fn set_dir(dir: &str) {
    let dir = dir.trim();
    let mut slot = dir_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    slot.clear();
    slot.push_str(dir);
}

/// Whether automatic backups also include inline text clips.
pub fn set_include_text(enabled: bool) {
    INCLUDE_TEXT.store(enabled, Ordering::Relaxed);
}

/// Whether automatic backups currently include inline text clips.
pub fn include_text_enabled() -> bool {
    INCLUDE_TEXT.load(Ordering::Relaxed)
}

fn configured_dir() -> String {
    dir_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// A hostname safe to use as a file-name component.
fn sanitize_host(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .take(HOST_LABEL_MAX_CHARS)
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('.');
    if trimmed.is_empty() {
        HOST_FALLBACK.to_string()
    } else {
        trimmed.to_string()
    }
}

fn host_label() -> String {
    let raw = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("HOSTNAME")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or_else(|| HOST_FALLBACK.to_string());
    sanitize_host(&raw)
}

/// Snapshot path inside `dir` for this machine.
pub fn backup_path(dir: &Path) -> PathBuf {
    dir.join(format!("{BACKUP_FILE_PREFIX}-{}.json", host_label()))
}

fn checked_dir(dir: &str) -> Result<PathBuf> {
    let trimmed = dir.trim();
    if trimmed.is_empty() {
        bail!("Auto Backup folder is not set");
    }
    let path = PathBuf::from(trimmed);
    if !path.is_dir() {
        bail!(
            "Auto Backup folder {} does not exist or is not a directory",
            path.display()
        );
    }
    Ok(path)
}

/// Write the bookmarks snapshot now. Returns the written file path.
pub async fn backup_now(db: &Arc<cliptoo_core::db::DbPool>, dir: &str) -> Result<PathBuf> {
    let dir = checked_dir(dir)?;
    let path = backup_path(&dir);
    let lock = write_lock();
    let _guard = lock.lock().await;
    cliptoo_core::export::export_auto_backup_to_file(db, &path, include_text_enabled())
        .await
        .with_context(|| format!("writing automatic backup {}", path.display()))?;
    Ok(path)
}

/// Import the snapshot from `dir` into the local database. Returns the number
/// of inserted clips and the snapshot path.
pub async fn restore_from_backup(
    db: &Arc<cliptoo_core::db::DbPool>,
    dir: &str,
) -> Result<(u64, PathBuf)> {
    let dir = checked_dir(dir)?;
    let path = backup_path(&dir);
    if !path.is_file() {
        bail!("automatic backup file {} does not exist", path.display());
    }
    let count = cliptoo_core::export::import_from_file(db, &path)
        .await
        .with_context(|| format!("reading automatic backup {}", path.display()))?;
    Ok((count, path))
}

/// Schedule a debounced snapshot write after a local clip mutation. A newer
/// request cancels the pending one; clearing the folder cancels it as well.
pub fn request(db: &Arc<cliptoo_core::db::DbPool>) {
    let generation = REQUEST_GENERATION.fetch_add(1, Ordering::Relaxed) + 1;
    let dir = configured_dir();
    if dir.is_empty() {
        return;
    }
    let db = db.clone();
    tokio::spawn(async move {
        tokio::time::sleep(BACKUP_DEBOUNCE).await;
        if REQUEST_GENERATION.load(Ordering::Relaxed) != generation {
            return;
        }
        match backup_now(&db, &dir).await {
            Ok(path) => tracing::debug!("automatic backup: wrote {}", path.display()),
            Err(e) => tracing::warn!("automatic backup failed: {e:#}"),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{HOST_FALLBACK, backup_path, sanitize_host};
    use std::path::Path;

    #[test]
    fn sanitizes_hostnames_for_file_names() {
        assert_eq!(sanitize_host("desk-top.local"), "desk-top.local");
        assert_eq!(sanitize_host("bad host/name"), "bad_host_name");
        assert_eq!(sanitize_host(" ... "), HOST_FALLBACK);
        assert_eq!(sanitize_host(""), HOST_FALLBACK);
        assert!(!sanitize_host("a/b\\c").contains('/'));
    }

    #[test]
    fn backup_path_stays_inside_the_configured_folder() {
        let dir = Path::new("/tmp/cliptoo-backup");
        let path = backup_path(dir);
        assert_eq!(path.parent(), Some(dir));
        let name = path.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("cliptoo-bookmarks-"));
        assert!(name.ends_with(".json"));
    }
}
