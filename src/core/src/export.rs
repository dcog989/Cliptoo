//! Export and import of the clip history as JSON.
//!
//! ## Export format
//!
//! JSON — a top-level array of clip objects.  Lossless, round-trippable via
//! serde.  This is the only export/import format; XML and CSV were removed
//! because they added maintenance burden with no consumer demand.
//!
//! Every `clips` column except `Id` is preserved on a round-trip: `Id` is
//! exported for reference but the import inserts fresh AUTOINCREMENT ids, so
//! ids are not preserved across a restore.
//!
//! Full-size images are **not** embedded: a `file_image` clip's `Content` is an
//! internal path under the app's data dir. The export is therefore not a backup
//! of image clips: once the rows are gone, the scheduled cache prune deletes
//! those PNGs. Files copied as `text/uri-list` are by nature external
//! references.
//!
//! ## Import
//!
//! Import is **additive**: rows with a `ContentHash` already in the DB are
//! silently skipped.  Rows whose hash is not the canonical 64-char lowercase
//! SHA-256 hex shape are rejected (see `import_rows`).  `UniqueClipsEver` is
//! incremented by the number of new inserts.  Clip types are normalised to the
//! canonical `ClipType` values (legacy names map to their current equivalent;
//! unknown strings fall back to text). Files over [`MAX_IMPORT_BYTES`] are
//! refused before they are read, and parsing runs off the database lock.
//! Exports are capped at the same limit while streaming so a snapshot cannot
//! grow past what the import path accepts.

use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDateTime, Utc};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::io::{BufWriter, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use tracing::{info, warn};

use crate::db::models::ClipType;
use crate::db::queries::{
    EPOCH_TS_PREFIX, TIMESTAMP_FORMAT, add_unique_clips_ever, all_content_hashes,
    insert_imported_clip, is_pin_timestamp, next_timestamp, timestamp_exists,
};

// ── Shared row type ───────────────────────────────────────────────────────────

/// A fully-populated clip row, including `Content`.
/// Used for both export serialisation and import deserialisation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportRow {
    /// Exported for reference only: import inserts fresh AUTOINCREMENT ids.
    #[serde(default)]
    pub id: i64,
    pub content: String,
    pub preview_content: String,
    pub content_hash: String,
    pub clip_type: String,
    pub source_app: Option<String>,
    pub timestamp: String,
    pub is_bookmarked: bool,
    pub was_trimmed: bool,
    pub has_leading_whitespace: bool,
    pub is_multiline: bool,
    pub size_in_bytes: i64,
    pub paste_count: i64,
    pub tags: Option<String>,
    // Fidelity flags. `IsFileUri` is not re-derivable from content: reclassify
    // uses it to keep copied-file clips (file_* / folder) from being read as
    // path-looking text and downgraded to file_path, so dropping it on import
    // silently corrupted re-imported file clips on the next reclassify pass.
    // `IsDeadhead` is only a UI presentation flag, but preserving it keeps an
    // export/import round-trip lossless.
    //
    // `#[serde(default)]` (false) lets export files written before these flags
    // existed still load — such rows were stored without the flags, so false is
    // their historical value.
    #[serde(default)]
    pub is_file_uri: bool,
    #[serde(default)]
    pub is_deadhead: bool,
    // `IsPinned` is exported explicitly; `None` only appears in older backups,
    // where import falls back to the epoch sentinel timestamp.
    #[serde(default)]
    pub is_pinned: Option<bool>,
}

// ── DB read helper ────────────────────────────────────────────────────────────

/// Fetch all clips from the DB as `ExportRow`s.
pub fn fetch_all(conn: &Connection) -> Result<Vec<ExportRow>> {
    crate::db::queries::fetch_export_rows(conn, false)
}

/// Fetch only bookmarked clips from the DB as `ExportRow`s.
pub fn fetch_bookmarked(conn: &Connection) -> Result<Vec<ExportRow>> {
    crate::db::queries::fetch_export_rows(conn, true)
}

// ── JSON ──────────────────────────────────────────────────────────────────────

/// Upper bound on an import file. Streaming keeps the history itself out of
/// memory, but one row's string fields are still allocated whole; the limit
/// bounds that allocation and catches accidental multi-GB files.
const MAX_IMPORT_BYTES: u64 = 256 * 1024 * 1024;

/// Normalise an imported clip `Timestamp` to the canonical app format — UTC,
/// space-separated `YYYY-MM-DD HH:MM:SS[.ffffff]`. The ordering, reorder and
/// retention queries compare `Timestamp` strings lexicographically and assume
/// that single shape, so a foreign value (an ISO-8601 `T` separator, or a
/// timezone offset) would otherwise sort out of band and evade the age-based
/// retention sweep.
///
/// Values already in the app's own shape are kept byte-for-byte so an
/// export/import round-trip preserves ordering and pin state exactly — this
/// includes the bottom-pin sentinel, whose 15-digit fraction chrono cannot
/// parse. Foreign values are converted to UTC; unparseable values return
/// `None` and the caller falls back to the current time.
fn normalize_timestamp(s: &str) -> Option<String> {
    // App-written canonical shapes (space-separated; `%.f` accepts both
    // integer and fractional seconds): keep verbatim.
    if NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f").is_ok() {
        return Some(s.to_string());
    }
    // Bottom-pin sentinel: `1970-01-01 00:00:00.{padded Id}`.
    if let Some(rest) = s.strip_prefix(EPOCH_TS_PREFIX)
        && let Some(digits) = rest.strip_prefix('.')
        && !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
    {
        return Some(s.to_string());
    }

    // Foreign formats: RFC3339 / ISO-8601 with a timezone offset, or a `T`-
    // separated naive value; both denote UTC instants. Convert to UTC.
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.with_timezone(&Utc).format(TIMESTAMP_FORMAT).to_string());
    }
    if let Ok(dt) = DateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f%z") {
        return Some(dt.with_timezone(&Utc).format(TIMESTAMP_FORMAT).to_string());
    }
    if let Ok(ndt) = NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f") {
        return Some(ndt.format(TIMESTAMP_FORMAT).to_string());
    }
    None
}

/// True when `h` matches the canonical ContentHash shape produced by
/// `content::hash::sha256_hex`: a 64-char **lowercase** SHA-256 hex digest.
///
/// `import_json` rejects anything else.  A foreign or corrupt hash would
/// poison the thumbnail/favicon filename keys derived from its first
/// `HASH_FILENAME_PREFIX_LEN` bytes, and — because that derivation is a byte
/// slice over UTF-8 — a hash whose first 16 bytes split a multi-byte char
/// would panic the scheduled `prune_cache` task.  Uppercase hex is rejected
/// too: thumbnail filenames are built from lowercase prefixes, so an
/// uppercase hash would dedup against a different prefix than the files it
/// keys.
pub fn is_valid_content_hash(h: &str) -> bool {
    h.len() == 64
        && h.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// Import clips from a JSON byte slice.  Existing rows (by ContentHash) are
/// skipped.  Rows whose `content_hash` is not a canonical 64-char lowercase
/// SHA-256 hex digest are rejected (skipped with a warning).  Returns the
/// number of rows actually inserted.
pub fn import_json(conn: &Connection, data: &[u8]) -> Result<u64> {
    if data.len() as u64 > MAX_IMPORT_BYTES {
        anyhow::bail!(
            "import payload of {} bytes exceeds the {MAX_IMPORT_BYTES} byte limit",
            data.len()
        );
    }
    let rows: Vec<ExportRow> = serde_json::from_slice(data).context("parse import JSON")?;
    import_rows(conn, rows)
}

/// Insert parsed rows in one transaction, skipping invalid or already-stored
/// hashes. Runs on an already-parsed history so file reading and JSON parsing
/// stay off the database lock. The whole import is atomic: any insert error
/// rolls back every row and the stats update.
fn import_rows(conn: &Connection, rows: Vec<ExportRow>) -> Result<u64> {
    let mut existing_hashes = all_content_hashes(conn)?;

    // Single transaction; an uncommitted drop rolls back automatically, so no
    // manual ROLLBACK arms are needed on the error paths below.
    let tx = conn
        .unchecked_transaction()
        .context("begin import transaction")?;
    let import_now = next_timestamp();
    let mut inserted: u64 = 0;

    for row in rows {
        // Reject hashes that are not canonical 64-char lowercase SHA-256 hex.
        // A malformed hash would poison the thumbnail/favicon filename keys
        // derived from its first `HASH_FILENAME_PREFIX_LEN` bytes and could
        // panic `prune_cache` if that byte-slice splits a multi-byte UTF-8
        // char; skipping the row keeps the rest of the import usable.
        if !is_valid_content_hash(&row.content_hash) {
            warn!(
                "import: skipping clip with invalid content_hash {:?} (expected 64 lowercase hex chars)",
                row.content_hash
            );
            continue;
        }

        // Also catches duplicate hashes *within* the same import file, since
        // the set is updated below as each row is inserted.
        if existing_hashes.contains(&row.content_hash) {
            continue;
        }

        // Normalise the imported timestamp to the canonical shape before
        // storing (see `normalize_timestamp`). A value beyond `import_now`
        // would sort above every new clip and never fall below the retention
        // cutoff, so it is clamped instead of stored.
        let timestamp = match normalize_timestamp(&row.timestamp) {
            Some(ts) if ts <= import_now => ts,
            Some(ts) => {
                warn!(
                    "import: future timestamp {:?} for clip hash {:?}; using current time",
                    ts, row.content_hash
                );
                import_now.clone()
            }
            None => {
                warn!(
                    "import: unparseable timestamp {:?} for clip hash {:?}; using current time",
                    row.timestamp, row.content_hash
                );
                import_now.clone()
            }
        };
        // Two clips with the same Timestamp make move up/down a no-op (the swap
        // writes equal strings). The app never writes ties, so only a foreign
        // export can hit this: give the later row a fresh timestamp.
        let timestamp = if timestamp_exists(&tx, &timestamp)? {
            next_timestamp()
        } else {
            timestamp
        };

        // Normalise the imported clip type to a canonical stored value. Legacy
        // type names (`file_database`, `file_font`, ...) map to their current
        // equivalent and unknown strings fall back to text, so arbitrary
        // strings never land in the ClipType column.
        let clip_type = ClipType::parse(&row.clip_type).as_str().to_string();
        if clip_type != row.clip_type {
            warn!(
                "import: clip type {:?} normalised to {:?}",
                row.clip_type, clip_type
            );
        }

        // Older backups have no explicit pin flag; restore it from the epoch
        // sentinel timestamp instead.
        let is_pinned = row
            .is_pinned
            .unwrap_or_else(|| is_pin_timestamp(&timestamp));
        insert_imported_clip(&tx, &row, &clip_type, &timestamp, is_pinned)
            .with_context(|| format!("insert imported clip hash={}", row.content_hash))?;

        existing_hashes.insert(row.content_hash.clone());
        inserted += 1;
    }

    if inserted > 0 {
        add_unique_clips_ever(&tx, inserted).context("increment UniqueClipsEver")?;
    }

    tx.commit().context("commit import transaction")?;

    info!("import_json: {inserted} rows inserted");
    Ok(inserted)
}

// ── Dispatch helpers ──────────────────────────────────────────────────────────

/// Export the DB to the given path in JSON format.
pub async fn export_to_file(
    db: &std::sync::Arc<crate::db::DbPool>,
    path: &std::path::Path,
) -> Result<usize> {
    let rows = db.with(fetch_all).await?;
    write_export_rows(rows, path, "export_to_file").await
}

/// Export only bookmarked clips to the given path in JSON format.
pub async fn export_bookmarked_to_file(
    db: &std::sync::Arc<crate::db::DbPool>,
    path: &std::path::Path,
) -> Result<usize> {
    let rows = db.with(fetch_bookmarked).await?;
    write_export_rows(rows, path, "export_bookmarked_to_file").await
}

/// Export the automatic-backup set: bookmarked clips, plus inline text clips
/// when `include_text` is true.
pub async fn export_auto_backup_to_file(
    db: &std::sync::Arc<crate::db::DbPool>,
    path: &std::path::Path,
    include_text: bool,
) -> Result<usize> {
    let rows = db
        .with(|conn| crate::db::queries::fetch_auto_backup(conn, include_text))
        .await?;
    write_export_rows(rows, path, "export_auto_backup_to_file").await
}

/// Export files hold clipboard payloads, so create them owner-only.
const EXPORT_FILE_MODE: u32 = 0o600;
/// Unique temp suffix per write in this process so a planted or stale file at
/// a predictable path cannot block the write; `create_new` still refuses to
/// follow an existing symlink.
static EXPORT_TMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Serialise already-fetched rows to `path` as JSON, streaming into a temp
/// sibling and renaming it into place. The write is capped at
/// [`MAX_IMPORT_BYTES`] so every export this app produces can be imported.
/// Runs on a blocking thread and returns the number of bytes written.
pub async fn write_export_rows(
    rows: Vec<ExportRow>,
    path: &Path,
    label: &'static str,
) -> Result<usize> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || write_export_blocking(rows, &path, label))
        .await
        .context("export task panicked")?
}

fn write_export_blocking(rows: Vec<ExportRow>, path: &Path, label: &'static str) -> Result<usize> {
    let tmp = export_tmp_path(path);
    let mut created = false;
    let result = (|| -> Result<usize> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true).mode(EXPORT_FILE_MODE);
        let mut file = options
            .open(&tmp)
            .with_context(|| format!("create {}", tmp.display()))?;
        created = true;

        let mut writer = BufWriter::new(ExportWriter {
            inner: &mut file,
            written: 0,
        });
        serde_json::to_writer_pretty(&mut writer, &rows).context("serialise clips to JSON")?;
        writer.flush().context("flush export")?;
        let written = writer.get_ref().written;
        drop(writer);
        // Free the full-content rows before fsyncing/renaming.
        drop(rows);
        file.sync_all()
            .with_context(|| format!("sync {}", tmp.display()))?;
        drop(file);
        std::fs::rename(&tmp, path)
            .with_context(|| format!("rename {} to {}", tmp.display(), path.display()))?;
        if let Err(e) = sync_parent_dir(path) {
            tracing::warn!("{label}: exported file, but directory sync failed: {e}");
        }
        Ok(written as usize)
    })();

    if result.is_err() && created {
        let _ = std::fs::remove_file(&tmp);
    }
    result.inspect(|&len| {
        info!("{label}: wrote {len} bytes to {path:?}");
    })
}

struct ExportWriter<W> {
    inner: W,
    written: u64,
}

impl<W: Write> Write for ExportWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.written >= MAX_IMPORT_BYTES {
            return Err(std::io::Error::other(format!(
                "export exceeds the {MAX_IMPORT_BYTES} byte import limit"
            )));
        }
        let remaining = (MAX_IMPORT_BYTES - self.written) as usize;
        let take = buf.len().min(remaining);
        let n = self.inner.write(&buf[..take])?;
        self.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

fn export_tmp_path(path: &Path) -> PathBuf {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("cliptoo-export");
    let seq = EXPORT_TMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(".{name}.cliptoo-{}-{seq}.tmp", std::process::id()))
}

fn sync_parent_dir(path: &Path) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::File::open(parent)?.sync_all()
}

/// Import a JSON file into the DB.  Returns the number of new rows inserted.
pub async fn import_from_file(
    db: &std::sync::Arc<crate::db::DbPool>,
    path: &std::path::Path,
) -> Result<u64> {
    // Read and parse on a blocking thread, before taking the DB lock, so a
    // large backup does not stall clipboard capture or an async worker.
    let path = path.to_path_buf();
    let rows = tokio::task::spawn_blocking(move || -> Result<Vec<ExportRow>> {
        let size = std::fs::metadata(&path)
            .with_context(|| format!("stat import file {path:?}"))?
            .len();
        if size > MAX_IMPORT_BYTES {
            anyhow::bail!(
                "import file {path:?} is {size} bytes, exceeding the {MAX_IMPORT_BYTES} byte limit"
            );
        }
        let file =
            std::fs::File::open(&path).with_context(|| format!("open import file {path:?}"))?;
        serde_json::from_reader(std::io::BufReader::new(file)).context("parse import JSON")
    })
    .await
    .context("parse import task panicked")??;
    db.with(move |conn| import_rows(conn, rows)).await
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn make_row(id: i64, content: &str) -> ExportRow {
        ExportRow {
            id,
            content: content.to_string(),
            preview_content: content[..content.len().min(40)].to_string(),
            content_hash: format!("hash{id:04}"),
            clip_type: "text".to_string(),
            source_app: None,
            timestamp: "2024-01-01T00:00:00".to_string(),
            is_bookmarked: false,
            was_trimmed: false,
            has_leading_whitespace: false,
            is_multiline: content.contains('\n'),
            size_in_bytes: content.len() as i64,
            paste_count: 0,
            tags: None,
            is_file_uri: false,
            is_deadhead: false,
            is_pinned: Some(false),
        }
    }

    #[test]
    fn json_round_trip() {
        let rows = vec![make_row(1, "hello world"), make_row(2, "foo\nbar")];
        let json = serde_json::to_vec_pretty(&rows).unwrap();
        let back: Vec<ExportRow> = serde_json::from_slice(&json).unwrap();
        assert_eq!(back.len(), 2);
        assert_eq!(back[0].content, "hello world");
        assert_eq!(back[1].content, "foo\nbar");
    }

    /// Export files written before the fidelity flags (`is_file_uri`,
    /// `is_deadhead`) existed must still load — both default to false, which is
    /// how those rows were stored back then.
    #[test]
    fn legacy_exports_without_fidelity_flags_still_load() {
        let json = r#"{
            "id": 1,
            "content": "legacy clip",
            "preview_content": "legacy clip",
            "content_hash": "hash0001",
            "clip_type": "text",
            "source_app": null,
            "timestamp": "2024-01-01T00:00:00",
            "is_bookmarked": false,
            "was_trimmed": false,
            "has_leading_whitespace": false,
            "is_multiline": false,
            "size_in_bytes": 11,
            "paste_count": 0,
            "tags": null
        }"#;
        let row: ExportRow = serde_json::from_str(json).unwrap();
        assert!(!row.is_file_uri);
        assert!(!row.is_deadhead);
        assert_eq!(row.is_pinned, None);
    }

    /// A file clip exported with `is_file_uri` / `is_deadhead` set round-trips
    /// both flags, so a re-imported clip survives reclassify without being
    /// downgraded to file_path.
    #[test]
    fn fidelity_flags_round_trip() {
        let mut row = make_row(1, "/tmp/some-archive.zip");
        row.clip_type = "file_archive".to_string();
        row.is_file_uri = true;
        row.is_deadhead = true;
        row.is_pinned = Some(true);
        let json = serde_json::to_vec_pretty(&row).unwrap();
        let back: ExportRow = serde_json::from_slice(&json).unwrap();
        assert!(back.is_file_uri);
        assert!(back.is_deadhead);
        assert_eq!(back.is_pinned, Some(true));
    }

    #[test]
    fn normalizes_foreign_timestamps_to_canonical_utc() {
        assert_eq!(
            normalize_timestamp("2024-01-01T00:00:00").unwrap(),
            "2024-01-01 00:00:00.000000"
        );
        assert_eq!(
            normalize_timestamp("2024-01-01T12:34:56.789012").unwrap(),
            "2024-01-01 12:34:56.789012"
        );
        assert_eq!(
            normalize_timestamp("2024-01-01T00:00:00Z").unwrap(),
            "2024-01-01 00:00:00.000000"
        );
        // Timezone offsets are shifted to UTC.
        assert_eq!(
            normalize_timestamp("2024-01-01T02:00:00+02:00").unwrap(),
            "2024-01-01 00:00:00.000000"
        );
        assert_eq!(
            normalize_timestamp("2024-01-01 00:00:00+02:00").unwrap(),
            "2023-12-31 22:00:00.000000"
        );
    }

    #[test]
    fn keeps_canonical_and_bottom_pin_timestamps_verbatim() {
        // App-written shapes round-trip byte-for-byte.
        assert_eq!(
            normalize_timestamp("2024-01-01 00:00:00").unwrap(),
            "2024-01-01 00:00:00"
        );
        assert_eq!(
            normalize_timestamp("2024-01-01 00:00:00.123456").unwrap(),
            "2024-01-01 00:00:00.123456"
        );
        // Bottom-pin sentinel: 15-digit fraction is not a parseable chrono
        // value, but must survive a round-trip unchanged.
        assert_eq!(
            normalize_timestamp("1970-01-01 00:00:00.000000000000015").unwrap(),
            "1970-01-01 00:00:00.000000000000015"
        );
        assert_eq!(
            normalize_timestamp("1970-01-01 00:00:00").unwrap(),
            "1970-01-01 00:00:00"
        );
    }

    #[test]
    fn rejects_unparseable_timestamps() {
        assert_eq!(normalize_timestamp(""), None);
        assert_eq!(normalize_timestamp("not a timestamp"), None);
        assert_eq!(normalize_timestamp("2024-13-45 99:00:00"), None);
    }

    #[test]
    fn accepts_canonical_sha256_hex_hashes() {
        let valid = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        assert!(is_valid_content_hash(valid));
    }

    #[test]
    fn rejects_malformed_content_hashes() {
        let valid = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        // Wrong length.
        assert!(!is_valid_content_hash(""));
        assert!(!is_valid_content_hash(&valid[..63]));
        assert!(!is_valid_content_hash(&format!("{valid}x")));
        // Non-hex characters.
        assert!(!is_valid_content_hash(&format!("g{}", &valid[1..])));
        assert!(!is_valid_content_hash(&format!("-{}", &valid[1..])));
        // Uppercase hex is not the canonical lowercase shape.
        assert!(!is_valid_content_hash(&valid.to_uppercase()));
        // Multi-byte UTF-8 — the first 16 bytes split an emoji, so a naive
        // prefix byte-slice would panic.
        assert!(!is_valid_content_hash("123456789012345😀"));
    }
}
