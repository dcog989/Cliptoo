use crate::db::models::ClipType;
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};

use super::ordering::next_timestamp;

/// Insert a new clip or, if `ContentHash` already exists, bump its `Timestamp`
/// to now (bringing it to the top of the list) and refresh the metadata that
/// describes the copy just made (`ClipType`, `PreviewContent`, `SizeInBytes`,
/// `IsMultiline`, `IsFileUri`, `SourceApp`, `WasTrimmed`,
/// `HasLeadingWhitespace`) rather than the copy that created the row.
/// `IsDeadhead` and `IsPinned` are cleared because the caller just
/// re-copied the content: it is back at the top, and its insert-time classifier
/// already re-checked the path.
///
/// One exception: a path copied as plain text never downgrades an existing
/// file/folder row to `file_path` — see the guard below.
///
/// Returns `true` if a new row was inserted, `false` if an existing row was
/// bumped.  Both statements run inside the caller's `db.with(|conn| ...)` lock,
/// so they are serialised against all other writes on the single connection.
#[allow(clippy::too_many_arguments)]
pub fn insert_or_bump(
    conn: &Connection,
    content: &str,
    preview_content: &str,
    content_hash: &str,
    clip_type: &str,
    source_app: Option<&str>,
    was_trimmed: bool,
    has_leading_whitespace: bool,
    is_multiline: bool,
    size_in_bytes: i64,
    is_file_uri: bool,
) -> Result<bool> {
    insert_or_bump_at(
        conn,
        content,
        preview_content,
        content_hash,
        clip_type,
        source_app,
        was_trimmed,
        has_leading_whitespace,
        is_multiline,
        size_in_bytes,
        is_file_uri,
        false,
        &next_timestamp(),
        None,
    )
}

/// [`insert_or_bump`] with a caller-supplied timestamp and expiry, for payloads
/// read at one moment but stored later (an image whose decode runs on a
/// background task). Ordering is by `Timestamp`, so the stamp must be taken at
/// copy time or two quick copies can land in the wrong order. `expires_at`
/// replaces any previous expiry on a bump (`None` clears it).
#[allow(clippy::too_many_arguments)]
pub fn insert_or_bump_at(
    conn: &Connection,
    content: &str,
    preview_content: &str,
    content_hash: &str,
    clip_type: &str,
    source_app: Option<&str>,
    was_trimmed: bool,
    has_leading_whitespace: bool,
    is_multiline: bool,
    size_in_bytes: i64,
    is_file_uri: bool,
    is_bookmarked: bool,
    timestamp: &str,
    expires_at: Option<i64>,
) -> Result<bool> {
    // Determine insert-vs-bump by checking existence *before* the upsert,
    // rather than comparing `last_insert_rowid()` to the row's `Id` afterwards.
    // The latter is unreliable on a connection's very first statement: SQLite
    // only guarantees `last_insert_rowid()` is "left unchanged" on the
    // DO-UPDATE branch, and on a fresh connection "unchanged" means it is
    // still 0 — which would wrongly compare unequal to a real existing Id and
    // report a duplicate as newly inserted.
    let existing: Option<(String, bool)> = conn
        .query_row(
            "SELECT ClipType, IsFileUri FROM clips WHERE ContentHash = ?1",
            params![content_hash],
            |row| Ok((row.get(0)?, row.get::<_, i32>(1)? != 0)),
        )
        .optional()?;
    let already_existed = existing.is_some();

    // A path copied as plain text hashes to the same row as the file clip it
    // points at: both store the path as Content. Keep the stored file/folder
    // type and its file-uri flag — downgrading to `file_path` would drop the
    // clip's type, thumbnail and paste-as-file behaviour for a mere re-copy of
    // the same path as text.
    let (clip_type, is_file_uri) = match existing {
        Some((stored_type, stored_file_uri))
            if clip_type == ClipType::FilePath.as_str()
                && ClipType::parse(&stored_type).is_file_clip() =>
        {
            (stored_type, stored_file_uri)
        }
        _ => (clip_type.to_string(), is_file_uri),
    };

    conn.execute(
        "INSERT INTO clips
             (Content, PreviewContent, ContentHash, ClipType, SourceApp, Timestamp,
              WasTrimmed, HasLeadingWhitespace, IsMultiline, SizeInBytes, IsFileUri,
              ExpiresAt, IsBookmarked)
         VALUES (?1, ?2, ?3, ?4, ?5, ?11, ?6, ?7, ?8, ?9, ?10, ?12, ?13)
         ON CONFLICT(ContentHash) DO UPDATE SET
             Timestamp = ?11,
             PreviewContent = ?2,
             ClipType = ?4,
             SourceApp = ?5,
             WasTrimmed = ?6,
             HasLeadingWhitespace = ?7,
             IsMultiline = ?8,
             SizeInBytes = ?9,
             IsFileUri = ?10,
             ExpiresAt = ?12,
             IsBookmarked = MAX(IsBookmarked, ?13),
             IsDeadhead = 0,
             IsPinned = 0",
        params![
            content,
            preview_content,
            content_hash,
            clip_type,
            source_app,
            was_trimmed as i32,
            has_leading_whitespace as i32,
            is_multiline as i32,
            size_in_bytes,
            is_file_uri as i32,
            timestamp,
            expires_at,
            is_bookmarked as i32,
        ],
    )?;

    Ok(!already_existed)
}

pub fn get_clip_content(conn: &Connection, id: i64) -> Result<String> {
    let content: Option<String> = conn.query_row(
        "SELECT Content FROM clips WHERE Id = ?1",
        params![id],
        |row| row.get(0),
    )?;
    Ok(content.unwrap_or_default())
}

/// Fetch a clip's content, type and hash, in that order, for the paste, edit
/// and preview paths.
pub fn get_clip_content_type_and_hash(
    conn: &Connection,
    id: i64,
) -> Result<(String, String, String)> {
    let row: (String, String, String) = conn.query_row(
        "SELECT Content, ClipType, ContentHash FROM clips WHERE Id = ?1",
        params![id],
        |row| {
            Ok((
                row.get::<_, Option<String>>(0)?.unwrap_or_default(),
                row.get(1)?,
                row.get(2)?,
            ))
        },
    )?;
    Ok(row)
}

pub fn get_clip_tags(conn: &Connection, id: i64) -> Result<String> {
    let tags: Option<String> =
        conn.query_row("SELECT Tags FROM clips WHERE Id = ?1", params![id], |row| {
            row.get(0)
        })?;
    Ok(tags.unwrap_or_default())
}

pub fn delete_clip(conn: &Connection, id: i64) -> Result<()> {
    conn.execute("DELETE FROM clips WHERE Id = ?1", params![id])?;
    Ok(())
}

pub fn set_bookmarked(conn: &Connection, id: i64, value: bool) -> Result<()> {
    conn.execute(
        "UPDATE clips SET IsBookmarked = ?1 WHERE Id = ?2",
        params![value as i32, id],
    )?;
    Ok(())
}

pub fn update_tags(conn: &Connection, id: i64, tags: &str) -> Result<()> {
    let tags = if tags.trim().is_empty() {
        None
    } else {
        Some(tags.to_string())
    };
    conn.execute(
        "UPDATE clips SET Tags = ?1 WHERE Id = ?2",
        params![tags, id],
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn update_clip_content(
    conn: &Connection,
    id: i64,
    content: &str,
    preview_content: &str,
    content_hash: &str,
    clip_type: &str,
    was_trimmed: bool,
    has_leading_whitespace: bool,
    is_multiline: bool,
    size_in_bytes: i64,
) -> Result<()> {
    // `ContentHash` is UNIQUE and the hash is taken from the trimmed text, so
    // an edit that matches another clip would otherwise fail with a raw SQLite
    // "UNIQUE constraint failed" error. Name the real cause instead.
    let hash_owner: Option<i64> = conn
        .query_row(
            "SELECT Id FROM clips WHERE ContentHash = ?1 AND Id != ?2",
            params![content_hash, id],
            |row| row.get(0),
        )
        .optional()?;
    if hash_owner.is_some() {
        anyhow::bail!("another clip already has this text; edit or delete that one instead");
    }

    conn.execute(
        "UPDATE clips SET Content = ?1, PreviewContent = ?2, ContentHash = ?3, ClipType = ?4,
         WasTrimmed = ?5, HasLeadingWhitespace = ?6, IsMultiline = ?7, SizeInBytes = ?8,
         IsDeadhead = 0
         WHERE Id = ?9",
        params![
            content,
            preview_content,
            content_hash,
            clip_type,
            was_trimmed as i32,
            has_leading_whitespace as i32,
            is_multiline as i32,
            size_in_bytes,
            id,
        ],
    )?;
    Ok(())
}

/// Refresh a clip's file-derived size and multiline flags without touching
/// Content/PreviewContent. Used after editing a `file_text` clip so the stored
/// row reflects the rewritten file rather than its ingest-time (path-derived)
/// values.
pub fn update_clip_metadata(
    conn: &Connection,
    id: i64,
    size_in_bytes: i64,
    is_multiline: bool,
) -> Result<()> {
    conn.execute(
        "UPDATE clips SET SizeInBytes = ?1, IsMultiline = ?2 WHERE Id = ?3",
        params![size_in_bytes, is_multiline as i32, id],
    )?;
    Ok(())
}
