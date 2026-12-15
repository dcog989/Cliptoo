use crate::db::models::{ClipData, ClipType};
use crate::db::schema;
use anyhow::Result;
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use std::sync::Mutex;
use tracing::warn;

// ── FTS5 snippet configuration ──────────────────────────────────────────────
// Tag snippets are shorter because tag values are typically brief labels.
pub const TAG_SNIPPET_TOKENS: i32 = 16;
pub const CONTENT_SNIPPET_TOKENS: i32 = 32;

/// Opening highlight sentinel emitted by FTS5 `snippet()`.
/// The UI crate must use the same delimiters when parsing match spans.
/// Control characters, not a printable marker: clipboard text can contain any
/// printable string, and one holding a literal marker would render as a false
/// highlight.
pub const FTS_HL_OPEN: &str = "\u{1}";
/// Closing highlight sentinel emitted by FTS5 `snippet()`.
pub const FTS_HL_CLOSE: &str = "\u{2}";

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

/// Fractional boost applied to a bookmarked clip's BM25 `rank` (1.5× total).
///
/// The boost is multiplicative, not additive: BM25 `rank` is a negative score
/// whose magnitude grows with corpus size and term rarity, so a fixed additive
/// bonus is meaningless. A `+1.0` bonus swamps a three-document test corpus
/// (ranks ~1e-6) yet is negligible against a large real one (ranks of ~-8), so
/// bookmarks never actually rose. Multiplying a negative rank by a factor > 1
/// makes it more negative — i.e. ranks the clip higher — proportionally to its
/// own match quality, independent of corpus size.
const BOOKMARK_BOOST: &str = "0.5";

/// Pastes beyond this count earn no further frequency boost, bounding how far a
/// long-lived hot clip can outrank a strong text match.
const FREQUENCY_CAP: i64 = 10;

/// Fractional boost per prior paste, before the cap (cap 10 × 0.05 ⇒ up to
/// 1.5×). Applied multiplicatively for the same corpus-scale reason as
/// [`BOOKMARK_BOOST`].
const FREQUENCY_BOOST: &str = "0.05";

/// ORDER BY body ranking FTS5 matches: text relevance scaled by bookmark and
/// use-frequency multipliers. `rank` is FTS5 BM25 (more negative = better), so
/// every factor is > 1 and multiplies the negative score proportional to how
/// well the clip matched. `MIN(PasteCount, cap)` is the scalar two-argument
/// `min`, keeping frequency gains bounded and monotonic.
fn rank_order() -> String {
    format!(
        "rank * (1 + c.IsBookmarked * {BOOKMARK_BOOST})\
         * (1 + MIN(c.PasteCount, {FREQUENCY_CAP}) * {FREQUENCY_BOOST})"
    )
}

enum FilterClause {
    /// SQL fragment with no extra bind parameter.
    NoParam(&'static str),
    /// SQL fragment whose single `?` is bound to the original filter string.
    BindFilter(&'static str),
}

impl FilterClause {
    fn sql(&self) -> &'static str {
        match self {
            FilterClause::NoParam(s) | FilterClause::BindFilter(s) => s,
        }
    }
}

/// Filter strings that map 1:1 to a stored `ClipType` value. Derived from
/// `ClipType::ALL` so a new variant cannot be forgotten here and silently fall
/// back to "no filter". `Html` has no button of its own (Rich Text covers it)
/// and `FileGeneric` is reached through the "file" filter below.
fn is_own_type_filter(t: &ClipType) -> bool {
    !matches!(t, ClipType::Html | ClipType::FileGeneric)
}

fn clip_type_filter(filter: &str) -> FilterClause {
    match filter {
        "bookmarked" => FilterClause::NoParam("AND c.IsBookmarked = 1"),
        // Rich Text: clipboard rich-text content (RTF + HTML markup). These
        // are clipboard content types, distinct from the document *files*
        // a file manager copy produces (see "file_document").
        "rtf" => FilterClause::NoParam("AND c.ClipType IN ('rtf', 'html')"),
        // A copied generic file: one that isn't any specific type.
        "file" => FilterClause::NoParam("AND c.ClipType = 'file_generic'"),
        _ if ClipType::ALL
            .iter()
            .any(|t| t.as_str() == filter && is_own_type_filter(t)) =>
        {
            FilterClause::BindFilter("AND c.ClipType = ?")
        }
        _ => FilterClause::NoParam(""),
    }
}

fn row_to_clipdata(row: &rusqlite::Row) -> rusqlite::Result<ClipData> {
    Ok(ClipData {
        id: row.get(0)?,
        // The DDL allows NULL here even though every writer supplies a value;
        // tolerate it so one hand-edited row cannot blank the whole list.
        preview_content: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
        content_hash: row.get(2)?,
        clip_type: crate::db::models::ClipType::parse(&row.get::<_, String>(3)?),
        source_app: row.get(4)?,
        timestamp: row.get(5)?,
        is_bookmarked: row.get::<_, i32>(6)? != 0,
        was_trimmed: row.get::<_, i32>(7)? != 0,
        has_leading_whitespace: row.get::<_, i32>(8)? != 0,
        size_in_bytes: row.get(9)?,
        paste_count: row.get(10)?,
        tags: row.get(11)?,
        match_context: row.get(12)?,
        is_multiline: row.get::<_, i32>(13)? != 0,
        is_deadhead: row.get::<_, i32>(14)? != 0,
    })
}

/// Wrap each whitespace-delimited term in double-quotes with a `*` suffix for
/// FTS5 prefix matching. Embedded double-quotes are escaped by doubling them,
/// making it safe to pass arbitrary user input as an FTS5 MATCH expression.
fn build_fts_query(query: &str) -> String {
    query
        .split_whitespace()
        .map(|term| format!("\"{}\"*", term.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Execute a pre-built search SQL string and collect the rows.
///
/// `extra_params` are bound first (e.g. the FTS MATCH expression), then
/// `filter` if `ft` is `BindFilter`, then `limit` and `offset`.
/// Using `prepare_cached` means SQLite re-uses the compiled statement across
/// calls — important on the keystroke hot-path.
fn run_search(
    conn: &Connection,
    sql: &str,
    ft: &FilterClause,
    filter: &str,
    extra_params: &[&dyn rusqlite::ToSql],
    limit: i64,
    offset: i64,
) -> Result<Vec<ClipData>> {
    let mut stmt = conn.prepare_cached(sql)?;

    // Build the full parameter list: [extra...] [filter?] limit offset
    let mut p: Vec<&dyn rusqlite::ToSql> = extra_params.to_vec();
    if let FilterClause::BindFilter(_) = ft {
        p.push(&filter);
    }
    p.push(&limit);
    p.push(&offset);

    stmt.query_map(p.as_slice(), row_to_clipdata)?
        .map(|r| r.map_err(anyhow::Error::from))
        .collect()
}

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
        &next_timestamp(),
    )
}

/// [`insert_or_bump`] with a caller-supplied timestamp, for payloads read at
/// one moment but stored later (an image whose decode runs on a background
/// task). Ordering is by `Timestamp`, so the stamp must be taken at copy time
/// or two quick copies can land in the wrong order.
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
    timestamp: &str,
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
              WasTrimmed, HasLeadingWhitespace, IsMultiline, SizeInBytes, IsFileUri)
         VALUES (?1, ?2, ?3, ?4, ?5, ?11, ?6, ?7, ?8, ?9, ?10)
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
        ],
    )?;

    Ok(!already_existed)
}

/// Shared SELECT projections for `search_clips`, kept in `row_to_clipdata`
/// column order (indices 0–14).
///
/// Browse-mode projection (plain `clips` scan). Column 13 is `NULL` because
/// there is no FTS match to highlight.
const BROWSE_PROJECTION: &str = "Id, PreviewContent, ContentHash, ClipType, SourceApp, Timestamp,
        IsBookmarked, WasTrimmed, HasLeadingWhitespace, SizeInBytes, PasteCount, Tags, NULL,
        IsMultiline, IsDeadhead";

/// Clips whose `Content` exceeds this many bytes are returned without an inline
/// highlight. FTS5 `snippet()` reads the row's full `Content`, and a handful of
/// multi-MB pasted HTML clips made broad prefix searches take seconds (the
/// snippet is computed for every matched row before the ORDER BY/LIMIT trims
/// them). Skipping the highlight for oversized clips keeps ordinary searches
/// fast; those clips still appear, just unhighlighted.
///
/// The predicate reads the stored `SizeInBytes` instead of `length(c.Content)`:
/// measuring the text would load the very value this cap exists to avoid.
/// `SizeInBytes` is the byte length of `Content` for every type except
/// `file_image`, which stores the image's size (see `fts_projection`).
const MAX_SNIPPET_CONTENT_BYTES: i64 = 16 * 1024;

/// FTS-mode projection — `c.`-prefixed (JOIN against `clips`) with the
/// highlight snippet in the match-context column.
///
/// `cap_by_size` bounds the snippet to clips under [`MAX_SNIPPET_CONTENT_BYTES`]
/// (set for the `Content` column, whose values can be multi-MB). The `Tags`
/// column holds short labels, so it is never capped. `file_image` is exempt:
/// its `SizeInBytes` is the image's byte count, not the length of the short
/// internal path held in `Content`, and that path is what the FTS index matches.
fn fts_projection(fts_col: i32, tokens: i32, cap_by_size: bool) -> String {
    let snippet = format!(
        "snippet(clips_fts, {fts_col}, '{hl_open}', '{hl_close}', '…', {tokens})",
        hl_open = FTS_HL_OPEN,
        hl_close = FTS_HL_CLOSE,
    );
    let snippet = if cap_by_size {
        format!(
            "CASE WHEN c.ClipType = 'file_image' \
                  OR c.SizeInBytes <= {MAX_SNIPPET_CONTENT_BYTES} \
             THEN {snippet} ELSE NULL END"
        )
    } else {
        snippet
    };
    format!(
        "c.Id, c.PreviewContent, c.ContentHash, c.ClipType, c.SourceApp, c.Timestamp,
         c.IsBookmarked, c.WasTrimmed, c.HasLeadingWhitespace, c.SizeInBytes, c.PasteCount, c.Tags,
         {snippet},
         c.IsMultiline, c.IsDeadhead"
    )
}

/// Search clips by full-text query and/or type filter.
///
/// `tag_prefix`: when the raw user query starts with this string, the search is
/// routed to the FTS5 `Tags` column instead of `Content`. `None` means the
/// caller has no settings handle (a background refresh) and falls back to
/// [`crate::settings::DEFAULT_TAG_PREFIX`], so tag syntax never silently
/// degrades into a content search. Pass `Some("")` to disable tags entirely.
pub fn search_clips(
    conn: &Connection,
    query: &str,
    filter: &str,
    limit: i64,
    offset: i64,
    tag_prefix: Option<&str>,
) -> Result<Vec<ClipData>> {
    let ft = clip_type_filter(filter);

    // Determine whether this is a tag search and, if so, strip the prefix.
    let prefix = tag_prefix.unwrap_or(crate::settings::DEFAULT_TAG_PREFIX);
    let (is_tag_search, effective_query) =
        match (!prefix.is_empty() && query.starts_with(prefix)).then_some(prefix) {
            Some(pfx) => (true, query[pfx.len()..].trim()),
            None => (false, query),
        };

    // ── Browse (no query text) ────────────────────────────────────────────────
    if effective_query.trim().is_empty() && !is_tag_search {
        let sql = format!(
            "SELECT {projection}
             FROM clips c
             WHERE 1=1 {filter_sql}
             ORDER BY Timestamp DESC, Id DESC
             LIMIT ? OFFSET ?",
            projection = BROWSE_PROJECTION,
            filter_sql = ft.sql(),
        );
        return run_search(conn, &sql, &ft, filter, &[], limit, offset);
    }

    // ── Tag-prefix search ─────────────────────────────────────────────────────
    if is_tag_search {
        if effective_query.is_empty() {
            // "##" alone — return all clips that have any tags (no FTS needed).
            let sql = format!(
                "SELECT {projection}
                 FROM clips c
                 WHERE Tags IS NOT NULL AND Tags != '' {filter_sql}
                 ORDER BY Timestamp DESC, Id DESC
                 LIMIT ? OFFSET ?",
                projection = BROWSE_PROJECTION,
                filter_sql = ft.sql(),
            );
            return run_search(conn, &sql, &ft, filter, &[], limit, offset);
        }

        // FTS5 column filter syntax: `Tags : <query>` restricts to the Tags column.
        let fts_query = build_fts_query(effective_query);
        let fts_col_query = format!("Tags : {fts_query}");
        let sql = format!(
            "SELECT {projection}
             FROM clips_fts
             JOIN clips c ON c.Id = clips_fts.rowid
             WHERE clips_fts MATCH ? {filter_sql}
             ORDER BY {rank_order}
             LIMIT ? OFFSET ?",
            projection = fts_projection(1, TAG_SNIPPET_TOKENS, false),
            filter_sql = ft.sql(),
            rank_order = rank_order(),
        );
        return run_search(conn, &sql, &ft, filter, &[&fts_col_query], limit, offset);
    }

    // ── Full-text content search ──────────────────────────────────────────────
    // Wrap each whitespace-delimited term in double-quotes (escaping embedded
    // double-quotes by doubling them) and append `*` for prefix matching.
    // This gives incremental results as the user types while safely handling
    // FTS5 special characters.
    let fts_query = build_fts_query(query);
    let sql = format!(
        "SELECT {projection}
         FROM clips_fts
         JOIN clips c ON c.Id = clips_fts.rowid
         WHERE clips_fts MATCH ? {filter_sql}
         ORDER BY {rank_order}
         LIMIT ? OFFSET ?",
        projection = fts_projection(0, CONTENT_SNIPPET_TOKENS, true),
        filter_sql = ft.sql(),
        rank_order = rank_order(),
    );
    run_search(conn, &sql, &ft, filter, &[&fts_query], limit, offset)
}

/// Fetch clips as export rows, optionally only bookmarked ones, ordered by
/// Timestamp DESC. Kept here so export serialisation stays in sync with the
/// `clips` schema and the UI's row projections.
pub fn fetch_export_rows(
    conn: &Connection,
    bookmarked_only: bool,
) -> Result<Vec<crate::export::ExportRow>> {
    let filter = if bookmarked_only {
        "WHERE IsBookmarked = 1"
    } else {
        ""
    };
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

pub fn bump_to_top(conn: &Connection, id: i64) -> Result<()> {
    conn.execute(
        "UPDATE clips SET Timestamp = ?1, IsPinned = 0 WHERE Id = ?2",
        params![next_timestamp(), id],
    )?;
    Ok(())
}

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
