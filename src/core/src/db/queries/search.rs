use crate::db::models::{ClipData, ClipType};
use anyhow::Result;
use rusqlite::Connection;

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

/// Exclude clips whose clip-control delete time has elapsed, even before the
/// short purge task removes the row.
const EXPIRY_CLAUSE: &str =
    "AND (c.ExpiresAt IS NULL OR c.ExpiresAt > CAST(strftime('%s','now') AS INTEGER))";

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
             WHERE 1=1 {expiry_sql} {filter_sql}
             ORDER BY Timestamp DESC, Id DESC
             LIMIT ? OFFSET ?",
            projection = BROWSE_PROJECTION,
            expiry_sql = EXPIRY_CLAUSE,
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
                 WHERE Tags IS NOT NULL AND Tags != '' {expiry_sql} {filter_sql}
                 ORDER BY Timestamp DESC, Id DESC
                 LIMIT ? OFFSET ?",
                projection = BROWSE_PROJECTION,
                expiry_sql = EXPIRY_CLAUSE,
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
             WHERE clips_fts MATCH ? {expiry_sql} {filter_sql}
             ORDER BY {rank_order}
             LIMIT ? OFFSET ?",
            projection = fts_projection(1, TAG_SNIPPET_TOKENS, false),
            expiry_sql = EXPIRY_CLAUSE,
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
         WHERE clips_fts MATCH ? {expiry_sql} {filter_sql}
         ORDER BY {rank_order}
         LIMIT ? OFFSET ?",
        projection = fts_projection(0, CONTENT_SNIPPET_TOKENS, true),
        expiry_sql = EXPIRY_CLAUSE,
        filter_sql = ft.sql(),
        rank_order = rank_order(),
    );
    run_search(conn, &sql, &ft, filter, &[&fts_query], limit, offset)
}
