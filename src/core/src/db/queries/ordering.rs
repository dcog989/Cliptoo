use anyhow::Result;
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use std::sync::Mutex;

/// Timestamp prefix used by `bump_to_bottom` — a fixed epoch date that sorts
/// before every real timestamp. A zero-padded pin counter is appended as a
/// suffix so bottom-pinned clips stay distinct (and therefore reorderable)
/// instead of all sharing one identical timestamp.
///
/// A pinned clip's `Timestamp` is a sentinel, not a real time, so any age or
/// count retention cutoff would otherwise treat it as ancient and sweep it.
/// The keep signal is the `IsPinned` column (`bump_to_bottom` sets it, and
/// retention exempts those rows), so the sentinel only controls list order —
/// reordering swaps timestamps and must not move the keep signal.
pub(crate) const EPOCH_TS_PREFIX: &str = "1970-01-01 00:00:00";
/// Zero-padded width of the pin counter appended to `EPOCH_TS_PREFIX`.
/// Fixed width keeps the padded values sortable as text.
pub(crate) const EPOCH_TS_SUFFIX_WIDTH: usize = 15;
/// Counter value for the first pin in a database. Each later pin takes the
/// lowest existing suffix minus one, so it sorts last and never reuses a value
/// (two rows with the same `Timestamp` make `move_one`'s swap a no-op).
const FIRST_PIN_SUFFIX: i64 = 999_999_999_999_999;

/// True when `s` is a bottom-pin sentinel: the plain epoch prefix (legacy
/// format) or the prefix plus a 15-digit pin counter. Import uses this to
/// restore `IsPinned`, since the JSON backup does not carry the flag.
pub fn is_pin_timestamp(s: &str) -> bool {
    if s == EPOCH_TS_PREFIX {
        return true;
    }
    s.strip_prefix(EPOCH_TS_PREFIX)
        .and_then(|rest| rest.strip_prefix('.'))
        .is_some_and(|digits| {
            digits.len() == EPOCH_TS_SUFFIX_WIDTH && digits.bytes().all(|b| b.is_ascii_digit())
        })
}

/// Last reserved write timestamp, microseconds since the Unix epoch.
/// Writes are serialised on the single connection, but the guard still
/// guarantees a strictly-increasing, collision-free value for back-to-back
/// writes landing within the same microsecond — the reorder swaps in
/// `move_up_one` / `move_down_one` depend on stored `Timestamp`s never being
/// equal (equal timestamps would make a swap a no-op).
static LAST_TS_MICROS: Mutex<u64> = Mutex::new(0);

/// Canonical serialised form of `clips.Timestamp`: UTC, microsecond precision.
/// Both `next_timestamp` (writes) and import normalisation
/// (`export::normalize_timestamp`) must render this exact shape, because the
/// ordering, reorder and retention queries compare `Timestamp` strings
/// lexicographically.
pub(crate) const TIMESTAMP_FORMAT: &str = "%Y-%m-%d %H:%M:%S%.6f";

/// Current UTC time as `YYYY-MM-DD HH:MM:SS.ffffff`, strictly increasing
/// across calls. Each call reserves a microsecond slot greater than every
/// previously reserved one, so two writes in the same microsecond still sort
/// in write order.
///
/// Public so a caller that reads a payload now but stores it later (a decoded
/// image on a background task) can stamp the copy time and keep list order.
pub fn next_timestamp() -> String {
    let now = Utc::now().timestamp_micros() as u64;
    let micros = {
        let mut last = LAST_TS_MICROS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *last = (*last).saturating_add(1).max(now);
        *last
    };
    let dt = DateTime::from_timestamp(
        (micros / 1_000_000) as i64,
        ((micros % 1_000_000) as u32) * 1_000,
    )
    .expect("reserved timestamp fits in UTC range");
    dt.format(TIMESTAMP_FORMAT).to_string()
}

/// Retention ceiling the settings UI offers for `max_clips`; 0 there keeps
/// everything.
pub const MAX_HISTORY_CLIPS: i64 = 10_000;

pub fn bump_to_top(conn: &Connection, id: i64) -> Result<()> {
    conn.execute(
        "UPDATE clips SET Timestamp = ?1, IsPinned = 0 WHERE Id = ?2",
        params![next_timestamp(), id],
    )?;
    Ok(())
}

/// Next bottom-pin counter value: one below every suffix already stored, so a
/// newly pinned clip always sorts last and never reuses a value.
fn next_pin_suffix(conn: &Connection) -> Result<i64> {
    let start = EPOCH_TS_PREFIX.len() + 2; // first suffix digit, 1-based
    let pinned_len = EPOCH_TS_PREFIX.len() + 1 + EPOCH_TS_SUFFIX_WIDTH;
    let lowest: Option<i64> = conn.query_row(
        &format!(
            "SELECT MIN(CAST(substr(Timestamp, {start}) AS INTEGER)) FROM clips
             WHERE Timestamp LIKE '{EPOCH_TS_PREFIX}.%'
               AND length(Timestamp) = {pinned_len}"
        ),
        [],
        |row| row.get(0),
    )?;
    Ok(lowest.unwrap_or(FIRST_PIN_SUFFIX).saturating_sub(1))
}

pub fn bump_to_bottom(conn: &Connection, id: i64) -> Result<()> {
    let ts = format!(
        "{EPOCH_TS_PREFIX}.{:0width$}",
        next_pin_suffix(conn)?,
        width = EPOCH_TS_SUFFIX_WIDTH
    );
    conn.execute(
        "UPDATE clips SET Timestamp = ?1, IsPinned = 1 WHERE Id = ?2",
        params![ts, id],
    )?;
    Ok(())
}

pub fn move_up_one(conn: &Connection, id: i64) -> Result<()> {
    move_one(conn, id, true)
}

pub fn move_down_one(conn: &Connection, id: i64) -> Result<()> {
    move_one(conn, id, false)
}

/// Swap `id`'s timestamp with its immediate neighbour's, up or down the list.
///
/// A pinned clip must never trade its bottom-pin sentinel timestamp with an
/// unpinned neighbour: the sentinel means "ancient" to age retention, so the
/// neighbour would be swept, and the pinned clip would lose its place. Moves
/// across the pinned boundary are refused (`Err`) instead — the UI then
/// refreshes rather than showing a move that did not happen. Reordering within
/// the pinned group (or within the normal group) still works.
fn move_one(conn: &Connection, id: i64, up: bool) -> Result<()> {
    let (current_ts, current_pinned): (String, bool) = conn.query_row(
        "SELECT Timestamp, IsPinned FROM clips WHERE Id = ?1",
        params![id],
        |row| Ok((row.get(0)?, row.get::<_, i32>(1)? != 0)),
    )?;

    let (cmp, order) = if up { (">", "ASC") } else { ("<", "DESC") };
    let neighbour = conn
        .query_row(
            &format!(
                "SELECT Id, Timestamp, IsPinned FROM clips
                 WHERE (Timestamp, Id) {cmp} (?1, ?2)
                 ORDER BY Timestamp {order}, Id {order}
                 LIMIT 1"
            ),
            params![&current_ts, id],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i32>(2)? != 0,
                ))
            },
        )
        .optional()?;

    // Swap the two clips' timestamps inside one transaction: a crash between
    // the pair of writes would otherwise leave both rows holding the same
    // timestamp. The reads above run under the caller's connection lock, so
    // no write can interleave between them and this transaction.
    if let Some((neighbour_id, neighbour_ts, neighbour_pinned)) = neighbour {
        if neighbour_pinned != current_pinned {
            anyhow::bail!("refusing to move a clip across the pinned group");
        }
        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE clips SET Timestamp = ?1 WHERE Id = ?2",
            params![&neighbour_ts, id],
        )?;
        tx.execute(
            "UPDATE clips SET Timestamp = ?1 WHERE Id = ?2",
            params![&current_ts, neighbour_id],
        )?;
        tx.commit()?;
    }
    Ok(())
}
