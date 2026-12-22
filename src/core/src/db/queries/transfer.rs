use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};

use crate::db::models::ClipType;

/// Clips past their clip-control expiry are hidden from export until the purge
/// task removes the row.
const EXPIRY_FILTER: &str =
    "(ExpiresAt IS NULL OR ExpiresAt > CAST(strftime('%s','now') AS INTEGER))";

/// Fetch clips as export rows, optionally only bookmarked ones, ordered by
/// Timestamp DESC. Kept here so export serialisation stays in sync with the
/// `clips` schema and the UI's row projections.
pub fn fetch_export_rows(
    conn: &Connection,
    bookmarked_only: bool,
) -> Result<Vec<crate::export::ExportRow>> {
    let filter = if bookmarked_only {
        format!("WHERE IsBookmarked = 1 AND {EXPIRY_FILTER}")
    } else {
        format!("WHERE {EXPIRY_FILTER}")
    };
    query_export_rows(conn, &filter)
}

/// Fetch clips included in automatic backups: every bookmarked clip, plus every
/// inline text clip (plain/rich text, links, colours, code snippets, and
/// path-looking text) when `include_text` is true, ordered by Timestamp DESC.
pub fn fetch_auto_backup(
    conn: &Connection,
    include_text: bool,
) -> Result<Vec<crate::export::ExportRow>> {
    let filter = if include_text {
        let text_types = ClipType::ALL
            .iter()
            .filter(|t| t.is_inline_text())
            .map(|t| format!("'{}'", t.as_str()))
            .collect::<Vec<_>>()
            .join(", ");
        format!("WHERE (IsBookmarked = 1 OR ClipType IN ({text_types})) AND {EXPIRY_FILTER}")
    } else {
        format!("WHERE IsBookmarked = 1 AND {EXPIRY_FILTER}")
    };
    query_export_rows(conn, &filter)
}

fn query_export_rows(conn: &Connection, filter: &str) -> Result<Vec<crate::export::ExportRow>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT Id, Content, PreviewContent, ContentHash, ClipType,
                SourceApp, Timestamp, IsBookmarked, WasTrimmed,
                HasLeadingWhitespace, IsMultiline, SizeInBytes, PasteCount, Tags,
                IsFileUri, IsDeadhead, IsPinned
         FROM clips
         {filter}
         ORDER BY Timestamp DESC"
    ))?;

    let rows = stmt
        .query_map([], |row| {
            Ok(crate::export::ExportRow {
                id: row.get(0)?,
                content: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                preview_content: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                content_hash: row.get(3)?,
                clip_type: row.get(4)?,
                source_app: row.get(5)?,
                timestamp: row.get(6)?,
                is_bookmarked: row.get::<_, i32>(7)? != 0,
                was_trimmed: row.get::<_, i32>(8)? != 0,
                has_leading_whitespace: row.get::<_, i32>(9)? != 0,
                is_multiline: row.get::<_, i32>(10)? != 0,
                size_in_bytes: row.get(11)?,
                paste_count: row.get(12)?,
                tags: row.get(13)?,
                is_file_uri: row.get::<_, i32>(14)? != 0,
                is_deadhead: row.get::<_, i32>(15)? != 0,
                is_pinned: Some(row.get::<_, i32>(16)? != 0),
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(anyhow::Error::from)?;

    Ok(rows)
}

/// Every stored clip hash, used to skip duplicates during import.
pub fn all_content_hashes(conn: &Connection) -> Result<std::collections::HashSet<String>> {
    let mut stmt = conn.prepare_cached("SELECT ContentHash FROM clips")?;
    let hashes = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<std::result::Result<_, _>>()?;
    Ok(hashes)
}

/// True when a clip already has this exact Timestamp string.
pub fn timestamp_exists(conn: &Connection, timestamp: &str) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM clips WHERE Timestamp = ?1",
            params![timestamp],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Insert one validated import row with its already-normalised metadata.
pub fn insert_imported_clip(
    conn: &Connection,
    row: &crate::export::ExportRow,
    clip_type: &str,
    timestamp: &str,
    is_pinned: bool,
) -> Result<()> {
    conn.execute(
        "INSERT INTO clips (
             Content, PreviewContent, ContentHash, ClipType, SourceApp,
             Timestamp, IsBookmarked, WasTrimmed, HasLeadingWhitespace,
             IsMultiline, SizeInBytes, PasteCount, Tags, IsFileUri, IsDeadhead,
             IsPinned
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
        params![
            &row.content,
            &row.preview_content,
            &row.content_hash,
            clip_type,
            row.source_app.as_deref(),
            timestamp,
            row.is_bookmarked as i32,
            row.was_trimmed as i32,
            row.has_leading_whitespace as i32,
            row.is_multiline as i32,
            row.size_in_bytes,
            row.paste_count,
            row.tags.as_deref(),
            row.is_file_uri as i32,
            row.is_deadhead as i32,
            is_pinned as i32,
        ],
    )?;
    Ok(())
}

/// Add the number of imported clips to the lifetime unique-clip stat.
pub fn add_unique_clips_ever(conn: &Connection, added: u64) -> Result<()> {
    conn.execute(
        "UPDATE stats SET Value = CAST(CAST(Value AS INTEGER) + ?1 AS TEXT)
         WHERE Key = 'UniqueClipsEver'",
        params![added as i64],
    )?;
    Ok(())
}
