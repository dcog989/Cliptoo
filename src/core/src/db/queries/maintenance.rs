use crate::db::schema;
use anyhow::Result;
use rusqlite::{Connection, params};
use tracing::warn;

// ── Maintenance queries ───────────────────────────────────────────────────────

/// Delete non-bookmarked, non-pinned clips older than `max_age_days`.
pub fn delete_clips_by_age(conn: &Connection, max_age_days: u32) -> Result<u64> {
    let n = conn.execute(
        "DELETE FROM clips
         WHERE IsBookmarked = 0
           AND IsPinned = 0
           AND Timestamp < datetime('now', ?1)",
        params![format!("-{max_age_days} days")],
    )? as u64;
    Ok(n)
}

/// Delete all but the newest `max_clips` non-bookmarked, non-pinned clips.
/// The `Id DESC` tiebreaker matches the browse query so a timestamp tie keeps
/// the same rows the UI shows first.
pub fn delete_clips_over_limit(conn: &Connection, max_clips: u32) -> Result<u64> {
    let n = conn.execute(
        "DELETE FROM clips
          WHERE IsBookmarked = 0
            AND IsPinned = 0
            AND Id NOT IN (
                SELECT Id FROM clips
                WHERE IsBookmarked = 0 AND IsPinned = 0
                ORDER BY Timestamp DESC, Id DESC
                LIMIT ?1
            )",
        params![max_clips],
    )? as u64;
    Ok(n)
}

/// Delete every non-bookmarked, non-pinned clip.
pub fn delete_unpinned_unbookmarked_clips(conn: &Connection) -> Result<u64> {
    let n = conn.execute(
        "DELETE FROM clips WHERE IsBookmarked = 0 AND IsPinned = 0",
        [],
    )? as u64;
    Ok(n)
}

/// Delete clips whose clip-control delete time has elapsed and return the
/// metadata needed to remove their files from disk.
pub struct ExpiredClip {
    pub content_hash: String,
    pub clip_type: String,
    pub content: Option<String>,
}

pub fn delete_expired_clips(conn: &Connection) -> Result<Vec<ExpiredClip>> {
    let mut stmt = conn.prepare(
        "DELETE FROM clips
         WHERE ExpiresAt IS NOT NULL
           AND ExpiresAt <= CAST(strftime('%s','now') AS INTEGER)
         RETURNING ContentHash, ClipType, Content",
    )?;
    let out = stmt
        .query_map([], |row| {
            Ok(ExpiredClip {
                content_hash: row.get(0)?,
                clip_type: row.get(1)?,
                content: row.get(2)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(out)
}

/// One stored clip as reclassification needs it: raw content, current type,
/// whether it was a copied file, and the stored hash used to guard the update.
pub struct ReclassifyClip {
    pub id: i64,
    pub content: String,
    pub clip_type: String,
    pub is_file_uri: bool,
    pub content_hash: String,
}

/// Collect one page of clips for reclassification, starting after `after_id`.
pub fn collect_clips_for_reclassify(
    conn: &Connection,
    after_id: i64,
    limit: i64,
    excluded_type: &str,
) -> Result<Vec<ReclassifyClip>> {
    let mut stmt = conn.prepare_cached(
        "SELECT Id, Content, ClipType, IsFileUri, ContentHash FROM clips
         WHERE Content IS NOT NULL AND ClipType != ?3 AND Id > ?1
         ORDER BY Id
         LIMIT ?2",
    )?;
    let mut out = Vec::new();
    for r in stmt.query_map(params![after_id, limit, excluded_type], |row| {
        Ok(ReclassifyClip {
            id: row.get(0)?,
            content: row.get(1)?,
            clip_type: row.get(2)?,
            is_file_uri: row.get::<_, i32>(3)? != 0,
            content_hash: row.get(4)?,
        })
    })? {
        match r {
            Ok(row) => out.push(row),
            Err(e) => warn!("reclassify: row read error: {e}"),
        }
    }
    Ok(out)
}

/// Update `ClipType` only when the row still holds the hash reclassification
/// read, so an edit saved during the pass is not overwritten.
pub fn update_clip_type_if_same_hash(
    conn: &Connection,
    id: i64,
    clip_type: &str,
    expected_hash: &str,
) -> Result<usize> {
    let n = conn.execute(
        "UPDATE clips SET ClipType = ?1 WHERE Id = ?2 AND ContentHash = ?3",
        params![clip_type, id, expected_hash],
    )?;
    Ok(n)
}

/// Every live clip id and its stored content hash.
pub fn collect_clip_id_hashes(conn: &Connection) -> Result<Vec<(i64, String)>> {
    let mut stmt = conn.prepare_cached("SELECT Id, ContentHash FROM clips")?;
    let out = stmt
        .query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?
        .flatten()
        .collect();
    Ok(out)
}

/// Content hash and stored content for every `file_image` clip, used to drop
/// cached placeholders for formats that became decodable.
pub fn file_image_clips(conn: &Connection) -> Result<Vec<(String, String)>> {
    let mut stmt = conn
        .prepare_cached("SELECT ContentHash, Content FROM clips WHERE ClipType = 'file_image'")?;
    let out = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .flatten()
        .collect();
    Ok(out)
}

/// Stored content values for clips of one type (used to derive live favicon
/// cache keys for Link clips).
pub fn clip_contents_by_type(conn: &Connection, clip_type: &str) -> Result<Vec<Option<String>>> {
    let mut stmt = conn.prepare_cached("SELECT Content FROM clips WHERE ClipType = ?1")?;
    let mut out = Vec::new();
    for r in stmt.query_map(params![clip_type], |row| row.get::<_, Option<String>>(0))? {
        match r {
            Ok(content) => out.push(content),
            Err(e) => warn!("prune_cache: link content read error: {e}"),
        }
    }
    Ok(out)
}

/// Collect file-type clip rows for deadhead processing. When
/// `spare_keep_signals` is true, both bookmarks and pinned clips are excluded.
pub fn collect_deadhead_clips(
    conn: &Connection,
    clip_types_sql: &str,
    spare_keep_signals: bool,
) -> Result<Vec<(i64, String, bool)>> {
    let keep_filter = if spare_keep_signals {
        " AND IsBookmarked = 0 AND IsPinned = 0"
    } else {
        ""
    };
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT Id, Content, IsDeadhead FROM clips
         WHERE ClipType IN ({clip_types_sql}){keep_filter}"
    ))?;
    let mut out = Vec::new();
    for r in stmt.query_map([], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get::<_, i32>(2)? != 0))
    })? {
        match r {
            Ok(row) => out.push(row),
            Err(e) => warn!("deadhead: row read error: {e}"),
        }
    }
    Ok(out)
}

pub fn mark_clip_deadhead(conn: &Connection, id: i64) -> Result<usize> {
    let n = conn.execute(
        "UPDATE clips SET IsDeadhead = 1 WHERE Id = ?1 AND IsDeadhead = 0",
        params![id],
    )?;
    Ok(n)
}

pub fn clear_clip_deadhead(conn: &Connection, id: i64) -> Result<usize> {
    let n = conn.execute(
        "UPDATE clips SET IsDeadhead = 0 WHERE Id = ?1 AND IsDeadhead = 1",
        params![id],
    )?;
    Ok(n)
}

/// Delete the given clip ids only while they are still unbookmarked and
/// unpinned; returns the ids actually deleted.
pub fn delete_deadhead_clips(conn: &Connection, ids: &[i64]) -> Result<Vec<i64>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    // Ids are integers built here, never user text.
    let ids_sql = ids
        .iter()
        .map(|id| id.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let mut stmt = conn.prepare(&format!(
        "DELETE FROM clips
         WHERE Id IN ({ids_sql})
           AND IsBookmarked = 0
           AND IsPinned = 0
         RETURNING Id"
    ))?;
    let removed = stmt
        .query_map([], |row| row.get::<_, i64>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(removed)
}

/// Compact the database in place and truncate the WAL afterwards.
pub fn compact_database(conn: &Connection) -> Result<()> {
    conn.execute_batch(&format!(
        "{}\n{}",
        schema::VACUUM,
        schema::WAL_CHECKPOINT_TRUNCATE
    ))?;
    Ok(())
}

/// Index housekeeping: FTS integrity-check (log-only), planner stats, FTS
/// optimize, and a WAL truncate. The checkpoint is attempted even when an
/// earlier command fails so deleted payloads do not stay in the sidecar.
pub fn run_maintenance_housekeeping(conn: &Connection) -> Result<()> {
    if let Err(e) = conn.execute_batch(schema::FTS_INTEGRITY_CHECK) {
        warn!("maintenance: clips_fts integrity-check failed: {e}");
    }
    let mut first_error: Option<anyhow::Error> = None;
    for (label, sql) in [
        ("PRAGMA optimize", schema::PRAGMA_OPTIMIZE),
        ("FTS optimize", schema::FTS_OPTIMIZE),
        ("WAL truncate", schema::WAL_CHECKPOINT_TRUNCATE),
    ] {
        if let Err(e) = conn.execute_batch(sql) {
            warn!("maintenance: {label} failed: {e}");
            if first_error.is_none() {
                first_error = Some(e.into());
            }
        }
    }
    match first_error {
        Some(e) => Err(e),
        None => Ok(()),
    }
}
