use anyhow::Result;
use rusqlite::{Connection, params};

use super::ordering::next_timestamp;

/// Total number of clips currently stored.
pub fn count_clips(conn: &Connection) -> Result<i64> {
    let n = conn.query_row("SELECT COUNT(*) FROM clips", [], |row| row.get(0))?;
    Ok(n)
}

/// Number of currently bookmarked clips.
pub fn count_bookmarked_clips(conn: &Connection) -> Result<i64> {
    let n = conn.query_row(
        "SELECT COUNT(*) FROM clips WHERE IsBookmarked = 1",
        [],
        |row| row.get(0),
    )?;
    Ok(n)
}

pub fn get_stat(conn: &Connection, key: &str) -> Result<Option<String>> {
    let result = conn.query_row(
        "SELECT Value FROM stats WHERE Key = ?1",
        params![key],
        |row| row.get(0),
    );
    match result {
        Ok(v) => Ok(Some(v)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Atomically increment an integer stat.
///
pub fn increment_stat(conn: &Connection, key: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO stats (Key, Value) VALUES (?1, 1)
         ON CONFLICT(Key) DO UPDATE SET Value = CAST(CAST(Value AS INTEGER) + 1 AS TEXT)",
        params![key],
    )?;
    Ok(())
}

/// Atomically counts a paste and, when `move_to_top`, timestamps the clip to
/// the top. Also bumps the global paste counter. Always counts, whatever the
/// reorder setting says — only the reorder is optional.
pub fn record_paste(conn: &Connection, id: i64, move_to_top: bool) -> Result<()> {
    // Single transaction: a crash between the clip's PasteCount bump and the
    // global counter would otherwise desync the two stats.
    let tx = conn.unchecked_transaction()?;
    if move_to_top {
        tx.execute(
            "UPDATE clips SET Timestamp = ?1, IsPinned = 0, PasteCount = PasteCount + 1 WHERE Id = ?2",
            params![next_timestamp(), id],
        )?;
    } else {
        tx.execute(
            "UPDATE clips SET PasteCount = PasteCount + 1 WHERE Id = ?1",
            params![id],
        )?;
    }
    increment_stat(&tx, crate::stats::KEY_PASTE_COUNT)?;
    tx.commit()?;
    Ok(())
}
