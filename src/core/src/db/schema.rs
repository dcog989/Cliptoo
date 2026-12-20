//! SQL DDL for Cliptoo's SQLite schema and the versioned migration driver
//! ([`migrate`]) that applies it. `DbPool::open` runs `migrate` on every
//! launch: fresh databases get the baseline schema, older databases are
//! migrated up to [`SCHEMA_VERSION`] under `PRAGMA user_version` control.

use anyhow::Result;
use rusqlite::Connection;

pub const CREATE_CLIPS: &str = "
CREATE TABLE IF NOT EXISTS clips (
    Id                    INTEGER PRIMARY KEY AUTOINCREMENT,
    Content               TEXT,
    PreviewContent        TEXT,
    ContentHash           TEXT NOT NULL UNIQUE,
    ClipType              TEXT NOT NULL,
    SourceApp             TEXT,
    Timestamp             TEXT NOT NULL,
    IsBookmarked          INTEGER NOT NULL DEFAULT 0,
    WasTrimmed            INTEGER NOT NULL DEFAULT 0,
    HasLeadingWhitespace  INTEGER NOT NULL DEFAULT 0,
    IsMultiline           INTEGER NOT NULL DEFAULT 0,
    IsDeadhead            INTEGER NOT NULL DEFAULT 0,
    IsPinned              INTEGER NOT NULL DEFAULT 0,
    IsFileUri             INTEGER NOT NULL DEFAULT 0,
    SizeInBytes           INTEGER NOT NULL DEFAULT 0,
    PasteCount            INTEGER NOT NULL DEFAULT 0,
    Tags                  TEXT,
    ExpiresAt             INTEGER
);
";

pub const CREATE_CLIPS_FTS: &str = "
CREATE VIRTUAL TABLE IF NOT EXISTS clips_fts USING fts5(
    Content,
    Tags,
    content='clips',
    content_rowid='Id'
);
";

pub const CREATE_STATS: &str = "
CREATE TABLE IF NOT EXISTS stats (
    Key   TEXT PRIMARY KEY,
    Value TEXT
);
";

pub const SEED_STATS: &str = "
INSERT OR IGNORE INTO stats (Key, Value) VALUES
    ('UniqueClipsEver',     '0'),
    ('PasteCount',          '0'),
    ('CreationTimestamp',   datetime('now'));
";

pub const TRIGGER_FTS_INSERT: &str = "
CREATE TRIGGER IF NOT EXISTS clips_fts_insert AFTER INSERT ON clips BEGIN
    INSERT INTO clips_fts (rowid, Content, Tags) VALUES (new.Id, new.Content, new.Tags);
END;
";

pub const TRIGGER_FTS_DELETE: &str = "
CREATE TRIGGER IF NOT EXISTS clips_fts_delete AFTER DELETE ON clips BEGIN
    INSERT INTO clips_fts (clips_fts, rowid, Content, Tags) VALUES ('delete', old.Id, old.Content, old.Tags);
END;
";

pub const TRIGGER_FTS_UPDATE: &str = "
CREATE TRIGGER IF NOT EXISTS clips_fts_update AFTER UPDATE OF Content, Tags ON clips BEGIN
    INSERT INTO clips_fts (clips_fts, rowid, Content, Tags) VALUES ('delete', old.Id, old.Content, old.Tags);
    INSERT INTO clips_fts (rowid, Content, Tags) VALUES (new.Id, new.Content, new.Tags);
END;
";

/// FTS5 special command: errors if the `clips_fts` shadow tables disagree with
/// `clips`. Run by the scheduled maintenance pass, since a write that bypassed
/// the triggers above cannot be detected any other way.
///
/// `rank=1` is required: for an *external content* table the plain form only
/// checks the index against itself, not against the content table.
pub const FTS_INTEGRITY_CHECK: &str =
    "INSERT INTO clips_fts(clips_fts, rank) VALUES('integrity-check', 1);";

/// FTS5 special command: merges the segment b-trees that repeated deletes leave
/// behind, keeping search fast and the index compact. Cheap when already merged.
pub const FTS_OPTIMIZE: &str = "INSERT INTO clips_fts(clips_fts) VALUES('optimize');";

/// FTS5 setting (3.42+): overwrite deleted text in the index instead of leaving
/// it in free space inside `clips_fts_data`. For a clipboard manager holding
/// passwords and tokens, a deleted clip must not stay readable in the file.
/// Persistent in `clips_fts_config`, so it only has to be set once.
pub const FTS_SECURE_DELETE: &str =
    "INSERT INTO clips_fts(clips_fts, rank) VALUES('secure-delete', 1);";

pub const PRAGMA_WAL: &str = "PRAGMA journal_mode = WAL;";
/// WAL + `NORMAL` never corrupts the database; it only risks losing the most
/// recent transactions if the machine loses power before the next checkpoint,
/// instead of fsyncing on every commit. A clipboard write is not worth an
/// fsync; the alternative is one disk flush per copied clip.
///
/// Per-connection and not stored in the file, so it must be set on every open
/// (unlike `journal_mode`, which is persistent).
pub const PRAGMA_SYNCHRONOUS_NORMAL: &str = "PRAGMA synchronous = NORMAL;";
/// Zero the bytes of deleted rows in every table. `FTS_SECURE_DELETE` only
/// scrubs the FTS index; without this, a deleted clip's `Content` stays
/// readable in the `clips` table's free pages until the next `VACUUM`.
/// Per-connection, like `synchronous`.
pub const PRAGMA_SECURE_DELETE: &str = "PRAGMA secure_delete = ON;";
/// Keeps `sqlite_stat1` current so the planner's index choices are based on the
/// real row distribution as the history grows, instead of the defaults it
/// assumes with no stats at all. Cheap: it only runs `ANALYZE` on tables whose
/// statistics have gone stale, and is a no-op otherwise.
pub const PRAGMA_OPTIMIZE: &str = "PRAGMA optimize;";
// NOTE: WAL mode.
// `PRAGMA journal_mode = WAL` is a no-op if another process already has the
// database open in a different mode; SQLite will silently keep the existing
// journal mode and `execute_batch` will succeed without error.  For this
// single-process desktop daemon that is fine, but any external debug tool
// opening the database will suppress WAL on that launch.

/// Rebuilds the file in place: every live row is rewritten into fresh pages, so
/// the freelist left behind by retention deletes returns to the filesystem and
/// the b-trees end up packed. Needs free space about the size of the database,
/// an exclusive lock, and no open transaction.
pub const VACUUM: &str = "VACUUM;";

/// `VACUUM` writes the rebuilt database into the WAL, so the sidecar ends up the
/// size of the whole file; the automatic checkpoint only resets it for reuse
/// and never truncates. This hands the space back and must run right after
/// `VACUUM`, outside a transaction.
pub const WAL_CHECKPOINT_TRUNCATE: &str = "PRAGMA wal_checkpoint(TRUNCATE);";

pub const CREATE_INDEX_CLIPS_TS: &str =
    "CREATE INDEX IF NOT EXISTS idx_clips_ts ON clips(IsBookmarked, Timestamp DESC);";

/// Index serving the unfiltered browse path (`WHERE 1=1 ORDER BY Timestamp
/// DESC, Id DESC` in `queries::search_clips`), hit on every paste-refresh and
/// filter change. `idx_clips_ts` cannot satisfy a plain `ORDER BY Timestamp` —
/// its leading column is `IsBookmarked`, which the `all` filter leaves
/// unconstrained — so without this the browse query did a full scan plus a
/// temp-b-tree sort. `Id DESC` is included to match the query's tiebreaker
/// exactly (equal timestamps sort by newest id first).
pub const CREATE_INDEX_CLIPS_TS_ALL: &str =
    "CREATE INDEX IF NOT EXISTS idx_clips_ts_all ON clips(Timestamp DESC, Id DESC);";

/// Index for the short-lived expiry purge, which asks for rows whose
/// `ExpiresAt` has passed; NULL rows (ordinary clips) stay out of the index.
pub const CREATE_INDEX_CLIPS_EXPIRES: &str =
    "CREATE INDEX IF NOT EXISTS idx_clips_expires ON clips(ExpiresAt) WHERE ExpiresAt IS NOT NULL;";

/// v2 migration: add the `IsDeadhead` column for databases created before the
/// deadhead feature shipped. Existing rows default to live (0). Gated by
/// `user_version` in [`migrate`] — never a per-launch guard — so the plain
/// `ALTER TABLE` is safe even though SQLite rejects adding a column that
/// already exists.
pub const MIGRATE_ADD_IS_DEADHEAD: &str =
    "ALTER TABLE clips ADD COLUMN IsDeadhead INTEGER NOT NULL DEFAULT 0";

/// v3 migration: add the `IsFileUri` column for databases created before it
/// existed, with the text-origin default so pre-existing rows keep behaving as
/// text. Gated by `user_version` in [`migrate`] — never a per-launch guard.
pub const MIGRATE_ADD_IS_FILE_URI: &str =
    "ALTER TABLE clips ADD COLUMN IsFileUri INTEGER NOT NULL DEFAULT 0";

/// v5 migration: turn on FTS5 `secure-delete` for databases that predate it.
/// [`FTS_SECURE_DELETE`] is persistent state rather than a schema change, but
/// it is still stamped under `user_version` so it runs exactly once.
pub const MIGRATE_FTS_SECURE_DELETE: &str = FTS_SECURE_DELETE;

/// v6 migration: add the `IsPinned` column. Before it, "move to bottom" was
/// encoded only in the `Timestamp` sentinel, and reordering two clips swaps
/// their timestamps — which moved the keep signal onto the other clip. The
/// column makes the exemption travel with the clip. Existing sentinel rows are
/// backfilled so previously pinned clips keep surviving retention. The literal
/// values are frozen here on purpose: a shipped migration must never change.
pub const MIGRATE_ADD_IS_PINNED: &str = "
ALTER TABLE clips ADD COLUMN IsPinned INTEGER NOT NULL DEFAULT 0;
UPDATE clips SET IsPinned = 1
 WHERE Timestamp = '1970-01-01 00:00:00'
    OR (Timestamp LIKE '1970-01-01 00:00:00.%' AND length(Timestamp) = 35);
";

/// v7 migration: add the nullable `ExpiresAt` column for clip-control
/// delete-after rules and its partial index for the expiry purge.
pub const MIGRATE_ADD_EXPIRES_AT: &str = "
ALTER TABLE clips ADD COLUMN ExpiresAt INTEGER;
CREATE INDEX IF NOT EXISTS idx_clips_expires ON clips(ExpiresAt) WHERE ExpiresAt IS NOT NULL;
";

/// Current schema version. Bump when the schema changes and append a matching
/// entry to `MIGRATIONS`; never edit or reorder a migration that has shipped.
pub const SCHEMA_VERSION: u32 = 7;

/// Ordered schema migrations. Each entry raises the schema to `target_version`
/// and runs exactly once, inside its own transaction that also stamps
/// `user_version` — a crash mid-migration rolls back both the schema change
/// and the stamp, so the next open retries cleanly.
const MIGRATIONS: &[(u32, &str)] = &[
    (2, MIGRATE_ADD_IS_DEADHEAD),
    (3, MIGRATE_ADD_IS_FILE_URI),
    (4, CREATE_INDEX_CLIPS_TS_ALL),
    (5, MIGRATE_FTS_SECURE_DELETE),
    (6, MIGRATE_ADD_IS_PINNED),
    (7, MIGRATE_ADD_EXPIRES_AT),
];

/// Bring `conn` up to [`SCHEMA_VERSION`]. No-ops when already current.
///
/// * **Fresh database** (no `clips` table): the full baseline schema is built
///   atomically in one transaction and stamped at `SCHEMA_VERSION`.
/// * **Versioned database**: pending migrations run in order, each in its own
///   transaction.
/// * **Legacy unversioned database**: introspected once to determine the
///   highest migration already applied (by column presence), stamped, then
///   migrated forward like a versioned database. The baseline tables are
///   assumed present — every shipped version created them on first open, so
///   only columns are ever missing.
pub fn migrate(conn: &Connection) -> Result<()> {
    let mut version = user_version(conn)?;

    if version >= SCHEMA_VERSION {
        return Ok(());
    }

    if version == 0 {
        if !table_exists(conn, "clips")? {
            return apply_baseline(conn);
        }
        version = legacy_version(conn)?;
        set_user_version(conn, version)?;
    }

    for (target, sql) in MIGRATIONS {
        if version < *target {
            let tx = conn.unchecked_transaction()?;
            tx.execute_batch(sql)?;
            tx.pragma_update(None, "user_version", *target)?;
            tx.commit()?;
            version = *target;
        }
    }
    Ok(())
}

/// Create the full baseline schema for a brand-new database and stamp it at
/// `SCHEMA_VERSION`, all in one transaction. A crash mid-setup leaves
/// `user_version` at 0 and the next open retries the whole block.
fn apply_baseline(conn: &Connection) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(&format!(
        "{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}",
        CREATE_CLIPS,
        CREATE_CLIPS_FTS,
        FTS_SECURE_DELETE,
        CREATE_STATS,
        SEED_STATS,
        TRIGGER_FTS_INSERT,
        TRIGGER_FTS_DELETE,
        TRIGGER_FTS_UPDATE,
        CREATE_INDEX_CLIPS_TS,
        CREATE_INDEX_CLIPS_TS_ALL,
        CREATE_INDEX_CLIPS_EXPIRES,
    ))?;
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    tx.commit()?;
    Ok(())
}

fn user_version(conn: &Connection) -> Result<u32> {
    let v: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    Ok(v as u32)
}

fn set_user_version(conn: &Connection, v: u32) -> Result<()> {
    conn.pragma_update(None, "user_version", v)?;
    Ok(())
}

fn table_exists(conn: &Connection, name: &str) -> Result<bool> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [name],
        |row| row.get(0),
    )?;
    Ok(n > 0)
}

fn column_exists(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let columns: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<_, _>>()?;
    Ok(columns.iter().any(|c| c == column))
}

/// Infer the version of a legacy database written before `user_version`
/// stamping existed. Advances past every migration whose column is already
/// present, so an unversioned database lands exactly where its schema puts it
/// and only genuinely missing changes run.
fn legacy_version(conn: &Connection) -> Result<u32> {
    let mut version = 1;
    if column_exists(conn, "clips", "IsDeadhead")? {
        version = 2;
    }
    if column_exists(conn, "clips", "IsFileUri")? {
        version = 3;
    }
    Ok(version)
}

// NOTE: FTS column name coupling.
// `clips_fts` is declared with `content='clips'`, binding it to the `clips`
// table.  The column names used in the FTS virtual table definition (`Content`,
// `Tags`) and in every trigger below must exactly match the `clips` column
// names — SQLite FTS5 is case-sensitive on some builds.  If either column is
// ever renamed in `CREATE_CLIPS`, the FTS table definition, all three triggers,
// and any `INSERT INTO clips_fts(clips_fts) VALUES('rebuild')` call must be
// updated atomically in the same migration — i.e. in a single entry of
// `MIGRATIONS`, so the coupled change lands in one transaction gated by
// `user_version`.
//
// FTS divergence risk.
// Because `clips_fts` is an *external content* table, any write to `clips`
// that bypasses the three triggers above (e.g. a direct `UPDATE clips SET
// Content = ...` outside of the trigger columns, or a bulk import) will leave
// the FTS index stale without any error.  To detect divergence early, the
// scheduled maintenance pass runs [`FTS_INTEGRITY_CHECK`], which returns an
// error if the FTS shadow tables are inconsistent with `clips`; it logs rather
// than rebuilding, so a bypassing writer stays visible instead of being masked.
// A full manual rebuild (slow but safe) is:
//   INSERT INTO clips_fts(clips_fts) VALUES('rebuild');
