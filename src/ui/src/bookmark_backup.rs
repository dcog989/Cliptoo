//! One-way snapshot of bookmarked clips (and, when enabled, inline text clips)
//! to a user-chosen folder.
//!
//! The folder is expected to be synced externally (Dropbox, Google Drive, a
//! network drive). Each machine writes its own
//! `cliptoo-bookmarks-<machine-id>.json` (legacy hostname-named files migrate
//! on first use; the historical file-name prefix is kept so existing backups
//! remain restorable) so two machines backing up to the same folder cannot
//! overwrite or conflict with each other. The snapshot reuses the JSON
//! export/import format. Automatic writes keep a non-empty snapshot when the
//! local set would be empty, so a lost/reset database cannot silently replace
//! the only backup with `[]`.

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
/// Fallback label when a hostname/machine id cannot be read or sanitizes to empty.
const HOST_FALLBACK: &str = "host";
/// Cap on a sanitized filename label so an overlong environment/settings value
/// cannot exceed filesystem name limits.
const LABEL_MAX_CHARS: usize = 64;
/// Length of the pretty-printed empty JSON array `[]`.
const EMPTY_EXPORT_BYTES: u64 = 2;

static BACKUP_DIR: OnceLock<Mutex<String>> = OnceLock::new();
static MACHINE_ID: OnceLock<Mutex<String>> = OnceLock::new();
static INCLUDE_TEXT: AtomicBool = AtomicBool::new(true);
static REQUEST_GENERATION: AtomicU64 = AtomicU64::new(0);
/// Serialises snapshot writes between the debounced background task and the
/// manual "Back up now" action; both target the same sibling temp path.
static WRITE_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
static STATUS_TX: OnceLock<tokio::sync::watch::Sender<BackupStatus>> = OnceLock::new();

/// Outcome of the most recent snapshot write, surfaced in Settings so a
/// background failure is not visible only in the log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackupStatus {
    Ok,
    Failed,
}

fn dir_slot() -> &'static Mutex<String> {
    BACKUP_DIR.get_or_init(|| Mutex::new(String::new()))
}

fn machine_slot() -> &'static Mutex<String> {
    MACHINE_ID.get_or_init(|| Mutex::new(String::new()))
}

fn write_lock() -> &'static tokio::sync::Mutex<()> {
    WRITE_LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn status_tx() -> &'static tokio::sync::watch::Sender<BackupStatus> {
    STATUS_TX.get_or_init(|| tokio::sync::watch::channel(BackupStatus::Ok).0)
}

fn set_status(status: BackupStatus) {
    status_tx().send_replace(status);
}

/// Current status of the last snapshot write.
pub fn current_status() -> BackupStatus {
    *status_tx().borrow()
}

/// Subscribe to snapshot write status changes for the Settings window.
pub fn subscribe_status() -> tokio::sync::watch::Receiver<BackupStatus> {
    status_tx().subscribe()
}

/// Record the configured backup folder for background triggers.
pub fn set_dir(dir: &str) {
    let dir = dir.trim();
    let mut slot = dir_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    slot.clear();
    slot.push_str(dir);
    set_status(BackupStatus::Ok);
}

/// Record the stable per-installation id used in this machine's backup name.
pub fn set_machine_id(id: &str) {
    let trimmed = id.trim();
    let mut slot = machine_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    slot.clear();
    if !trimmed.is_empty() {
        slot.push_str(&sanitize_label(trimmed));
    }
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

/// A label safe to use as a file-name component.
fn sanitize_label(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .take(LABEL_MAX_CHARS)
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

/// Legacy host-derived label, kept only to migrate pre-machine-id backups.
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
    sanitize_label(&raw)
}

fn machine_label() -> String {
    let id = machine_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    if id.is_empty() {
        // Only before `set_machine_id` runs (unit tests, early direct callers).
        host_label()
    } else {
        id
    }
}

fn backup_path_for(dir: &Path, label: &str) -> PathBuf {
    dir.join(format!("{BACKUP_FILE_PREFIX}-{label}.json"))
}

/// Snapshot path inside `dir` for this machine.
pub fn backup_path(dir: &Path) -> PathBuf {
    backup_path_for(dir, &machine_label())
}

/// Old hostname-based path, migrated to the stable id on first use.
fn legacy_backup_path(dir: &Path) -> PathBuf {
    backup_path_for(dir, &host_label())
}

/// Move a pre-machine-id snapshot to the stable name so upgrades keep their
/// existing backup and restore finds it. Best-effort: a failure leaves the
/// old file in place and is logged.
fn migrate_legacy_snapshot(dir: &Path, path: &Path) {
    let legacy = legacy_backup_path(dir);
    if legacy == path || path.exists() || !legacy.is_file() {
        return;
    }
    match std::fs::rename(&legacy, path) {
        Ok(()) => tracing::info!(
            "automatic backup: migrated legacy snapshot {} to {}",
            legacy.display(),
            path.display()
        ),
        Err(e) => tracing::warn!(
            "automatic backup: could not migrate legacy snapshot {}: {e}",
            legacy.display()
        ),
    }
}

/// Pretty-printed empty export is exactly `[]`; anything longer has rows.
fn existing_snapshot_has_rows(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.len() > EMPTY_EXPORT_BYTES)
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
    let result = backup_inner(db, dir, false).await;
    set_status(if result.is_ok() {
        BackupStatus::Ok
    } else {
        BackupStatus::Failed
    });
    result
}

async fn backup_inner(
    db: &Arc<cliptoo_core::db::DbPool>,
    dir: &str,
    protect_existing: bool,
) -> Result<PathBuf> {
    let dir = checked_dir(dir)?;
    let path = backup_path(&dir);
    migrate_legacy_snapshot(&dir, &path);
    let lock = write_lock();
    let _guard = lock.lock().await;
    let include_text = include_text_enabled();
    let rows = db
        .with(|conn| cliptoo_core::db::queries::fetch_auto_backup(conn, include_text))
        .await?;
    if protect_existing && rows.is_empty() && existing_snapshot_has_rows(&path) {
        tracing::warn!(
            "automatic backup: kept non-empty snapshot {} because the local backup set is empty",
            path.display()
        );
        return Ok(path);
    }
    cliptoo_core::export::write_export_rows(rows, &path, "export_auto_backup_to_file").await?;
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
    let lock = write_lock();
    let _guard = lock.lock().await;
    migrate_legacy_snapshot(&dir, &path);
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
        match backup_inner(&db, &dir, true).await {
            Ok(path) => {
                set_status(BackupStatus::Ok);
                tracing::debug!("automatic backup: wrote {}", path.display())
            }
            Err(e) => {
                set_status(BackupStatus::Failed);
                tracing::warn!("automatic backup failed: {e:#}");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{
        HOST_FALLBACK, backup_path_for, existing_snapshot_has_rows, legacy_backup_path,
        migrate_legacy_snapshot, sanitize_label,
    };
    use std::path::Path;

    #[test]
    fn sanitizes_labels_for_file_names() {
        assert_eq!(sanitize_label("desk-top.local"), "desk-top.local");
        assert_eq!(sanitize_label("bad host/name"), "bad_host_name");
        assert_eq!(sanitize_label(" ... "), HOST_FALLBACK);
        assert_eq!(sanitize_label(""), HOST_FALLBACK);
        assert!(!sanitize_label("a/b\\c").contains('/'));
        let long = sanitize_label(&"a".repeat(200));
        assert_eq!(long.len(), super::LABEL_MAX_CHARS);
    }

    #[test]
    fn backup_path_stays_inside_the_configured_folder() {
        let dir = Path::new("/tmp/cliptoo-backup");
        let path = backup_path_for(dir, "machine-id");
        assert_eq!(path.parent(), Some(dir));
        assert_eq!(
            path.file_name().unwrap().to_string_lossy(),
            "cliptoo-bookmarks-machine-id.json"
        );
    }

    #[test]
    fn empty_snapshot_is_recognized_by_size() {
        let dir = std::env::temp_dir().join(format!("cliptoo_bkempty_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("snapshot.json");
        std::fs::write(&path, b"[]").unwrap();
        assert!(!existing_snapshot_has_rows(&path));
        std::fs::write(&path, b"[{}]").unwrap();
        assert!(existing_snapshot_has_rows(&path));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_hostname_snapshot_migrates_to_machine_id_path() {
        let dir = std::env::temp_dir().join(format!("cliptoo_bkmigrate_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let legacy = legacy_backup_path(&dir);
        std::fs::write(&legacy, b"[{}]").unwrap();
        let new_path = backup_path_for(&dir, "machine-id");
        migrate_legacy_snapshot(&dir, &new_path);
        assert!(!legacy.exists());
        assert!(new_path.is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn automatic_backup_does_not_replace_non_empty_snapshot_with_empty_set() {
        let dir = std::env::temp_dir().join(format!("cliptoo_bkguard_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let backup_dir = dir.join("backup");
        std::fs::create_dir_all(&backup_dir).unwrap();
        let db_path = dir.join("clips.db");
        let db = std::sync::Arc::new(cliptoo_core::db::DbPool::open(&db_path).unwrap());

        super::set_machine_id("guard-test");
        let snapshot = super::backup_path(&backup_dir);
        std::fs::write(&snapshot, b"[{\"content\":\"kept\"}]").unwrap();

        let path = super::backup_inner(&db, backup_dir.to_str().unwrap(), true)
            .await
            .unwrap();
        assert_eq!(path, snapshot);
        assert_eq!(
            std::fs::read_to_string(&snapshot).unwrap(),
            "[{\"content\":\"kept\"}]",
            "an empty local backup set must not erase a populated snapshot"
        );
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
        let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
