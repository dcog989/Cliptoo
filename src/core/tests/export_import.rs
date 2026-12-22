mod common;

use cliptoo_core::content::classifier::ContentProcessor;
use cliptoo_core::db::DbPool;
use std::sync::Arc;

/// Insert a text clip, deriving a canonical SHA-256 hash from the content —
/// the import path rejects non-canonical hashes, so a round-trip needs real ones.
async fn insert_text(db: &Arc<DbPool>, content: &str, clip_type: &str) {
    common::insert_clip(
        db,
        content,
        &cliptoo_core::content::hash::sha256_hex(content),
        clip_type,
    )
    .await;
}

#[tokio::test]
async fn export_bookmarks_only() {
    let dir = std::env::temp_dir().join(format!("cliptoo_bm_{}", std::process::id()));
    let db = Arc::new(DbPool::open(&dir).unwrap());

    insert_text(&db, "plain clip", "text").await;
    insert_text(&db, "fav clip", "text").await;

    let fav_id = db
        .with(|conn| cliptoo_core::db::queries::search_clips(conn, "fav", "all", 10, 0, None))
        .await
        .unwrap()[0]
        .id;
    db.with(|conn| cliptoo_core::db::queries::set_bookmarked(conn, fav_id, true))
        .await
        .unwrap();

    let out = dir.with_extension("bm.json");
    cliptoo_core::export::export_bookmarked_to_file(&db, &out)
        .await
        .unwrap();
    let text = tokio::fs::read_to_string(&out).await.unwrap();

    assert!(
        text.contains("fav clip"),
        "bookmarked clip must be exported"
    );
    assert!(
        !text.contains("plain clip"),
        "non-bookmarked clip must be skipped"
    );
    assert_eq!(text.matches("\"content\": \"fav clip\"").count(), 1);

    let _ = std::fs::remove_file(&out);
    let _ = std::fs::remove_file(&dir);
    let _ = std::fs::remove_file(dir.with_extension("wal"));
    let _ = std::fs::remove_file(dir.with_extension("shm"));
}

/// Automatic backups include all inline text clips plus any bookmarked clip,
/// while unbookmarked file clips stay out of the snapshot.
#[tokio::test]
async fn export_auto_backup_includes_bookmarks_and_inline_text() {
    let dir = std::env::temp_dir().join(format!("cliptoo_autobk_{}", std::process::id()));
    clean_up(&dir);
    let db = Arc::new(DbPool::open(&dir).unwrap());

    let text_clips = [
        ("plain text clip", "text"),
        (r"{\rtf1 rich text}", "rtf"),
        ("<b>rich html</b>", "html"),
        ("https://example.com/link", "link"),
        ("#ff0000", "color"),
        ("fn main() {}", "code_snippet"),
        ("/tmp/notes.txt", "file_path"),
    ];
    for (content, clip_type) in text_clips {
        insert_text(&db, content, clip_type).await;
    }
    insert_text(&db, "/tmp/photo.png", "file_image").await;
    insert_text(&db, "/tmp/archive.zip", "file_archive").await;

    let bookmark_hashes = [
        cliptoo_core::content::hash::sha256_hex("plain text clip"),
        cliptoo_core::content::hash::sha256_hex("/tmp/archive.zip"),
    ];
    for hash in &bookmark_hashes {
        db.with(|conn| {
            conn.execute(
                "UPDATE clips SET IsBookmarked = 1 WHERE ContentHash = ?1",
                [hash],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    }

    let out = dir.with_extension("autobk.json");
    cliptoo_core::export::export_auto_backup_to_file(&db, &out, true)
        .await
        .unwrap();
    let text = tokio::fs::read_to_string(&out).await.unwrap();
    let rows: Vec<cliptoo_core::export::ExportRow> = serde_json::from_str(&text).unwrap();
    let contents: Vec<&str> = rows.iter().map(|r| r.content.as_str()).collect();

    for (content, clip_type) in text_clips {
        assert!(
            contents.contains(&content),
            "{clip_type} clip must be backed up"
        );
    }
    assert_eq!(
        contents
            .iter()
            .copied()
            .filter(|c| *c == "plain text clip")
            .count(),
        1,
        "a bookmarked text clip must appear once"
    );
    assert!(
        contents.contains(&"/tmp/archive.zip"),
        "a bookmarked file clip must be backed up"
    );
    assert!(
        !contents.contains(&"/tmp/photo.png"),
        "an unbookmarked file clip must stay out of the backup"
    );
    assert_eq!(contents.len(), 8, "exactly the backup set is exported");

    let out_bookmarks = dir.with_extension("autobk-bookmarks.json");
    cliptoo_core::export::export_auto_backup_to_file(&db, &out_bookmarks, false)
        .await
        .unwrap();
    let text = tokio::fs::read_to_string(&out_bookmarks).await.unwrap();
    let rows: Vec<cliptoo_core::export::ExportRow> = serde_json::from_str(&text).unwrap();
    let contents: Vec<&str> = rows.iter().map(|r| r.content.as_str()).collect();
    assert_eq!(
        contents.len(),
        2,
        "disabling text clips leaves only bookmarked clips"
    );
    assert!(contents.contains(&"plain text clip"));
    assert!(contents.contains(&"/tmp/archive.zip"));

    clean_up(&dir);
    let _ = std::fs::remove_file(&out);
    let _ = std::fs::remove_file(&out_bookmarks);
}

/// Bookmarked clips must be weighted above regular clips in full-text search:
/// a bookmark ranks ahead of a non-bookmark even when its raw match is slightly
/// worse (the multiplicative boost outweighs the gap, so ties and close matches
/// both win).
#[tokio::test]
async fn search_ranks_bookmarks_first() {
    // Distinct content + hashes (insert_or_bump dedupes on hash), so the FTS
    // ranks differ; the bookmark boost must still lift it to the top.
    let dir = std::env::temp_dir().join(format!("cliptoo_bmrank_{}", std::process::id()));
    let db = Arc::new(DbPool::open(&dir).unwrap());
    let clips = [
        ("the quick brown fox", "hash_plain_best"),
        ("quick fox runs fast", "hash_bm"),
        ("a quick fox", "hash_plain_2"),
    ];

    for (content, hash) in clips {
        db.with(|conn| {
            let c = cliptoo_core::content::classifier::ContentProcessor::process(content, false)
                .unwrap();
            cliptoo_core::db::queries::insert_or_bump(
                conn,
                content,
                &c.preview_content,
                hash,
                "text",
                None,
                c.was_trimmed,
                c.has_leading_whitespace,
                c.is_multiline,
                c.size_in_bytes,
                false,
            )
        })
        .await
        .unwrap();
    }

    // Identify the bookmark row by hash, then bookmark it.
    let all = db
        .with(|conn| cliptoo_core::db::queries::search_clips(conn, "quick fox", "all", 10, 0, None))
        .await
        .unwrap();
    let bookmarked = all
        .iter()
        .find(|c| c.content_hash == "hash_bm")
        .expect("bookmark clip present")
        .id;
    db.with(|conn| cliptoo_core::db::queries::set_bookmarked(conn, bookmarked, true))
        .await
        .unwrap();

    let results = db
        .with(|conn| cliptoo_core::db::queries::search_clips(conn, "quick fox", "all", 10, 0, None))
        .await
        .unwrap();
    assert!(
        results.len() >= 3,
        "expected all three clips to match the FTS query"
    );
    assert_eq!(
        results[0].id, bookmarked,
        "bookmarked clip must be weighted above non-bookmarked matches"
    );

    let _ = std::fs::remove_file(&dir);
    let _ = std::fs::remove_file(dir.with_extension("wal"));
    let _ = std::fs::remove_file(dir.with_extension("shm"));
}

/// Frequently pasted clips must be weighted above comparable matches: a clip
/// with a slightly worse (or equal) raw FTS rank overtakes a better one once it
/// has been pasted enough times — the capped frequency boost outweighs a small
/// rank gap.
#[tokio::test]
async fn search_ranks_frequently_pasted_first() {
    let dir = std::env::temp_dir().join(format!("cliptoo_freqrank_{}", std::process::id()));
    clean_up(&dir);
    let db = Arc::new(DbPool::open(&dir).unwrap());

    insert_text(&db, "the quick brown fox", "text").await;
    insert_text(&db, "quick fox runs fast", "text").await;

    let base = db
        .with(|conn| cliptoo_core::db::queries::search_clips(conn, "quick fox", "all", 10, 0, None))
        .await
        .unwrap();
    assert_eq!(base.len(), 2, "both clips must match the FTS query");
    let boosted = base[1].id;

    // 100 exceeds the frequency cap, so the bonus saturates at its maximum.
    db.with(|conn| {
        conn.execute("UPDATE clips SET PasteCount = 100 WHERE Id = ?1", [boosted])
            .map_err(Into::into)
    })
    .await
    .unwrap();

    let ranked = db
        .with(|conn| cliptoo_core::db::queries::search_clips(conn, "quick fox", "all", 10, 0, None))
        .await
        .unwrap();
    assert_eq!(
        ranked[0].id, boosted,
        "frequently pasted clip must be weighted above a better raw match"
    );

    clean_up(&dir);
}

#[tokio::test]
async fn export_import_roundtrip() {
    let dir = std::env::temp_dir().join(format!("cliptoo_ei_{}", std::process::id()));
    let db1 = Arc::new(DbPool::open(&dir).unwrap());

    insert_text(&db1, "hello world", "text").await;
    insert_text(&db1, "https://example.com", "link").await;

    // Pin the link clip so the round-trip has to restore `IsPinned` from the
    // sentinel timestamp (the JSON carries no flag).
    let link_hash = cliptoo_core::content::hash::sha256_hex("https://example.com");
    let link_id: i64 = db1
        .with(|conn| {
            Ok(conn.query_row(
                "SELECT Id FROM clips WHERE ContentHash = ?1",
                [&link_hash],
                |row| row.get(0),
            )?)
        })
        .await
        .unwrap();
    db1.with(|conn| cliptoo_core::db::queries::bump_to_bottom(conn, link_id))
        .await
        .unwrap();

    let out = dir.with_extension("json");
    let n = cliptoo_core::export::export_to_file(&db1, &out)
        .await
        .unwrap();
    assert!(n > 0, "export produced bytes");

    let db2 = Arc::new(DbPool::open(&dir.with_extension("2")).unwrap());
    let inserted = cliptoo_core::export::import_from_file(&db2, &out)
        .await
        .unwrap();
    assert_eq!(inserted, 2);

    let pinned: i64 = db2
        .with(|conn| {
            Ok(conn.query_row(
                "SELECT IsPinned FROM clips WHERE ContentHash = ?1",
                [&link_hash],
                |row| row.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(pinned, 1, "import restores the bottom pin");

    let _ = std::fs::remove_file(&out);
    let _ = std::fs::remove_file(&dir);
    let _ = std::fs::remove_file(dir.with_extension("2"));
}

fn clean_up(dir: &std::path::Path) {
    let _ = std::fs::remove_file(dir);
    let _ = std::fs::remove_file(dir.with_extension("wal"));
    let _ = std::fs::remove_file(dir.with_extension("shm"));
}

/// Imported clips with foreign (ISO-8601 `T`-separated) timestamps must be
/// normalised to the canonical space-separated UTC form. The ordering and
/// retention queries compare `Timestamp` strings lexicographically against
/// space-separated cutoffs, so an ISO `T` (0x54 > 0x20) would sort after the
/// cutoff on the same date and evade the age-based retention sweep.
#[tokio::test]
async fn import_normalizes_foreign_timestamps_to_canonical_form() {
    let dir = std::env::temp_dir().join(format!("cliptoo_impts_{}", std::process::id()));
    clean_up(&dir);
    let db = Arc::new(DbPool::open(&dir).unwrap());

    let json = r#"[
        {"id": 1, "content": "ancient clip", "preview_content": "ancient clip",
         "content_hash": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
         "clip_type": "text", "source_app": null,
         "timestamp": "2020-01-01T00:00:00", "is_bookmarked": false,
         "was_trimmed": false, "has_leading_whitespace": false,
         "is_multiline": false, "size_in_bytes": 12, "paste_count": 0, "tags": null}
    ]"#;
    let inserted = db
        .with(|conn| cliptoo_core::export::import_json(conn, json.as_bytes()))
        .await
        .unwrap();
    assert_eq!(inserted, 1);

    let ts: String = db
        .with(|conn| {
            let t = conn.query_row("SELECT Timestamp FROM clips WHERE Id = 1", [], |row| {
                row.get(0)
            })?;
            Ok(t)
        })
        .await
        .unwrap();
    assert_eq!(
        ts, "2020-01-01 00:00:00.000000",
        "foreign timestamp must be normalised to canonical UTC form"
    );

    // End to end: the canonical value is a real, old time, so age-based
    // retention sweeps it.
    let cfg = cliptoo_core::maintenance::RetentionConfig {
        max_clips: 0,
        max_age_days: 30,
    };
    let deleted = db
        .with(|conn| cliptoo_core::maintenance::retention(conn, &cfg))
        .await
        .unwrap();
    assert_eq!(
        deleted, 1,
        "ancient imported clip is swept by age retention"
    );

    clean_up(&dir);
}

/// Two imported rows whose timestamps normalise to the same instant must not
/// share a stored `Timestamp`: move up/down swaps the strings, so a tie makes
/// the swap a no-op and those clips can never be reordered.
#[tokio::test]
async fn import_gives_duplicate_timestamps_distinct_values() {
    let dir = std::env::temp_dir().join(format!("cliptoo_imptsdup_{}", std::process::id()));
    clean_up(&dir);
    let db = Arc::new(DbPool::open(&dir).unwrap());

    let json = r#"[
        {"id": 1, "content": "first", "preview_content": "first",
         "content_hash": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
         "clip_type": "text", "source_app": null,
         "timestamp": "2024-01-01T00:00:00", "is_bookmarked": false,
         "was_trimmed": false, "has_leading_whitespace": false,
         "is_multiline": false, "size_in_bytes": 5, "paste_count": 0, "tags": null},
        {"id": 2, "content": "second", "preview_content": "second",
         "content_hash": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
         "clip_type": "text", "source_app": null,
         "timestamp": "2024-01-01T00:00:00", "is_bookmarked": false,
         "was_trimmed": false, "has_leading_whitespace": false,
         "is_multiline": false, "size_in_bytes": 6, "paste_count": 0, "tags": null}
    ]"#;
    let inserted = db
        .with(|conn| cliptoo_core::export::import_json(conn, json.as_bytes()))
        .await
        .unwrap();
    assert_eq!(inserted, 2);

    let (first, second): (String, String) = db
        .with(|conn| {
            let a = conn.query_row(
                "SELECT Timestamp FROM clips
                 WHERE ContentHash LIKE 'aaaa%'",
                [],
                |row| row.get(0),
            )?;
            let b = conn.query_row(
                "SELECT Timestamp FROM clips
                 WHERE ContentHash LIKE 'bbbb%'",
                [],
                |row| row.get(0),
            )?;
            Ok((a, b))
        })
        .await
        .unwrap();
    assert_ne!(first, second, "a timestamp tie makes move up/down a no-op");

    clean_up(&dir);
}

/// An unparseable imported timestamp falls back to the current time, so the
/// row still imports while keeping the canonical shape (garbage in the
/// `Timestamp` column would poison ordering and retention comparisons).
#[tokio::test]
async fn import_falls_back_to_current_time_for_unparseable_timestamps() {
    let dir = std::env::temp_dir().join(format!("cliptoo_imptsbad_{}", std::process::id()));
    clean_up(&dir);
    let db = Arc::new(DbPool::open(&dir).unwrap());

    let json = r#"[
        {"id": 1, "content": "weird clip", "preview_content": "weird clip",
         "content_hash": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
         "clip_type": "text", "source_app": null,
         "timestamp": "yesterday-ish", "is_bookmarked": false,
         "was_trimmed": false, "has_leading_whitespace": false,
         "is_multiline": false, "size_in_bytes": 10, "paste_count": 0, "tags": null}
    ]"#;
    let inserted = db
        .with(|conn| cliptoo_core::export::import_json(conn, json.as_bytes()))
        .await
        .unwrap();
    assert_eq!(inserted, 1);

    let ts: String = db
        .with(|conn| {
            let t = conn.query_row("SELECT Timestamp FROM clips WHERE Id = 1", [], |row| {
                row.get(0)
            })?;
            Ok(t)
        })
        .await
        .unwrap();
    // Canonical µs shape: `YYYY-MM-DD HH:MM:SS.ffffff` (26 chars, space at 10).
    assert_eq!(ts.len(), 26, "canonical timestamp, got {ts:?}");
    assert_eq!(ts.as_bytes()[10], b' ', "space separator, got {ts:?}");

    clean_up(&dir);
}

/// Rows whose `content_hash` is not a canonical 64-char lowercase hex digest
/// are rejected (skipped), so a corrupt or foreign hash can never reach the
/// DB where `prune_cache` byte-slices its first 16 bytes into a filename key.
#[tokio::test]
async fn import_skips_rows_with_invalid_content_hash() {
    let dir = std::env::temp_dir().join(format!("cliptoo_imphash_{}", std::process::id()));
    clean_up(&dir);
    let db = Arc::new(DbPool::open(&dir).unwrap());

    let json = r#"[
        {"id": 1, "content": "good clip", "preview_content": "good clip",
         "content_hash": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
         "clip_type": "text", "source_app": null, "timestamp": "2020-01-01 00:00:00",
         "is_bookmarked": false, "was_trimmed": false, "has_leading_whitespace": false,
         "is_multiline": false, "size_in_bytes": 9, "paste_count": 0, "tags": null},
        {"id": 2, "content": "short hash", "preview_content": "short hash",
         "content_hash": "nothex", "clip_type": "text", "source_app": null,
         "timestamp": "2020-01-02 00:00:00", "is_bookmarked": false,
         "was_trimmed": false, "has_leading_whitespace": false, "is_multiline": false,
         "size_in_bytes": 10, "paste_count": 0, "tags": null},
        {"id": 3, "content": "utf8 hash", "preview_content": "utf8 hash",
         "content_hash": "123456789012345😀", "clip_type": "text", "source_app": null,
         "timestamp": "2020-01-03 00:00:00", "is_bookmarked": false,
         "was_trimmed": false, "has_leading_whitespace": false, "is_multiline": false,
         "size_in_bytes": 9, "paste_count": 0, "tags": null},
        {"id": 4, "content": "uppercase hex", "preview_content": "uppercase hex",
         "content_hash": "ABCDEFABCDEFABCDEFABCDEFABCDEFABCDEFABCDEFABCDEFABCDEFABCDEFABCD",
         "clip_type": "text", "source_app": null, "timestamp": "2020-01-04 00:00:00",
         "is_bookmarked": false, "was_trimmed": false, "has_leading_whitespace": false,
         "is_multiline": false, "size_in_bytes": 12, "paste_count": 0, "tags": null}
    ]"#;
    let inserted = db
        .with(|conn| cliptoo_core::export::import_json(conn, json.as_bytes()))
        .await
        .unwrap();
    assert_eq!(
        inserted, 1,
        "only the valid-hash row is imported; malformed rows are skipped"
    );

    let hashes: Vec<String> = db
        .with(|conn| {
            let mut stmt = conn.prepare_cached("SELECT ContentHash FROM clips")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            let mut v = Vec::new();
            for r in rows {
                v.push(r?);
            }
            Ok(v)
        })
        .await
        .unwrap();
    assert_eq!(hashes.len(), 1);
    assert!(
        cliptoo_core::export::is_valid_content_hash(&hashes[0]),
        "stored hash is canonical"
    );

    clean_up(&dir);
}

/// A copied-file clip (IsFileUri=1) must keep that flag through an
/// export/import round-trip. reclassify re-runs the classifier with the stored
/// IsFileUri flag, so without it the clip would be read as path-looking text
/// and silently downgraded from a file_* type to file_path.
#[tokio::test]
async fn import_preserves_is_file_uri_across_reclassify() {
    let dir = std::env::temp_dir().join(format!("cliptoo_isuri_{}", std::process::id()));
    clean_up(&dir);
    let db1 = Arc::new(DbPool::open(&dir).unwrap());

    // A copied file: Content is a real path, IsFileUri=1, ClipType taken from
    // the classifier so reclassify agrees with the stored type. The payload
    // lives in its own directory — `dir` is a SQLite file, not a folder.
    let file_dir = std::env::temp_dir().join(format!("cliptoo_isuri_file_{}", std::process::id()));
    std::fs::create_dir_all(&file_dir).unwrap();
    let file_path = file_dir.join("payload.txt");
    std::fs::write(&file_path, b"x").unwrap();
    let path_str = file_path.to_str().unwrap().to_string();

    let c = ContentProcessor::process(&path_str, true).unwrap();
    db1.with(|conn| {
        cliptoo_core::db::queries::insert_or_bump(
            conn,
            &path_str,
            &c.preview_content,
            &c.content_hash,
            c.clip_type.as_str(),
            None,
            c.was_trimmed,
            c.has_leading_whitespace,
            c.is_multiline,
            c.size_in_bytes,
            true, // is_file_uri — copied as a file
        )
    })
    .await
    .unwrap();
    let stored_type = c.clip_type.as_str().to_string();

    let out = dir.with_extension("json");
    cliptoo_core::export::export_to_file(&db1, &out)
        .await
        .unwrap();

    let db2 = Arc::new(DbPool::open(&dir.with_extension("2")).unwrap());
    let inserted = cliptoo_core::export::import_from_file(&db2, &out)
        .await
        .unwrap();
    assert_eq!(inserted, 1);

    let n = cliptoo_core::maintenance::reclassify_all(&db2)
        .await
        .unwrap();
    assert_eq!(n, 0, "file clip must not be reclassified after import");

    let (clip_type, is_file_uri): (String, i32) = db2
        .with(|conn| {
            let t = conn.query_row(
                "SELECT ClipType, IsFileUri FROM clips WHERE Id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            Ok(t)
        })
        .await
        .unwrap();
    assert_eq!(clip_type, stored_type);
    assert_eq!(is_file_uri, 1);

    clean_up(&dir);
    clean_up(&dir.with_extension("2"));
    let _ = std::fs::remove_file(&out);
    let _ = std::fs::remove_dir_all(&file_dir);
}

/// Imported clip types are normalised to canonical stored values: unknown
/// strings fall back to text, legacy names map to their current equivalent —
/// arbitrary strings never reach the ClipType column.
#[tokio::test]
async fn import_normalizes_unknown_and_legacy_clip_types() {
    let dir = std::env::temp_dir().join(format!("cliptoo_imptype_{}", std::process::id()));
    clean_up(&dir);
    let db = Arc::new(DbPool::open(&dir).unwrap());

    let json = r#"[
        {"id": 1, "content": "bogus type clip", "preview_content": "bogus type clip",
         "content_hash": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
         "clip_type": "not_a_real_type", "source_app": null, "timestamp": "2020-01-01 00:00:00",
         "is_bookmarked": false, "was_trimmed": false, "has_leading_whitespace": false,
         "is_multiline": false, "size_in_bytes": 9, "paste_count": 0, "tags": null},
        {"id": 2, "content": "legacy font clip", "preview_content": "legacy font clip",
         "content_hash": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
         "clip_type": "file_font", "source_app": null, "timestamp": "2020-01-02 00:00:00",
         "is_bookmarked": false, "was_trimmed": false, "has_leading_whitespace": false,
         "is_multiline": false, "size_in_bytes": 10, "paste_count": 0, "tags": null}
    ]"#;
    let inserted = db
        .with(|conn| cliptoo_core::export::import_json(conn, json.as_bytes()))
        .await
        .unwrap();
    assert_eq!(inserted, 2);

    let types: Vec<String> = db
        .with(|conn| {
            let mut stmt = conn.prepare_cached("SELECT ClipType FROM clips ORDER BY Id")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            let mut v = Vec::new();
            for r in rows {
                v.push(r?);
            }
            Ok(v)
        })
        .await
        .unwrap();
    assert_eq!(types, vec!["text".to_string(), "file_generic".to_string()]);

    clean_up(&dir);
}

/// A timestamp in the future must be clamped to now: retention compares
/// `Timestamp` against a cutoff, so a future date would never age out and
/// would sort above every new clip.
#[tokio::test]
async fn import_clamps_future_timestamps_to_now() {
    let dir = std::env::temp_dir().join(format!("cliptoo_impfuture_{}", std::process::id()));
    clean_up(&dir);
    let db = Arc::new(DbPool::open(&dir).unwrap());

    let before = cliptoo_core::db::queries::next_timestamp();
    let json = r#"[
        {"id": 1, "content": "from the future", "preview_content": "from the future",
         "content_hash": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
         "clip_type": "text", "source_app": null,
         "timestamp": "2999-01-01 00:00:00", "is_bookmarked": false,
         "was_trimmed": false, "has_leading_whitespace": false,
         "is_multiline": false, "size_in_bytes": 15, "paste_count": 0, "tags": null}
    ]"#;
    let inserted = db
        .with(|conn| cliptoo_core::export::import_json(conn, json.as_bytes()))
        .await
        .unwrap();
    assert_eq!(inserted, 1);

    let ts: String = db
        .with(|conn| {
            let t = conn.query_row("SELECT Timestamp FROM clips WHERE Id = 1", [], |row| {
                row.get(0)
            })?;
            Ok(t)
        })
        .await
        .unwrap();
    assert!(
        ts.as_str() > before.as_str(),
        "future timestamp must be replaced with the import time, got {ts:?}"
    );
    assert!(
        ts.as_str() < "2100-01-01 00:00:00",
        "stored timestamp must not stay in the future, got {ts:?}"
    );

    clean_up(&dir);
}

/// Legacy backups have no explicit `is_pinned` field; the epoch sentinel
/// timestamp must still restore the pin.
#[tokio::test]
async fn import_restores_legacy_sentinel_pin_without_flag() {
    let dir = std::env::temp_dir().join(format!("cliptoo_imppinlegacy_{}", std::process::id()));
    clean_up(&dir);
    let db = Arc::new(DbPool::open(&dir).unwrap());

    let json = r#"[
        {"id": 1, "content": "pinned clip", "preview_content": "pinned clip",
         "content_hash": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
         "clip_type": "text", "source_app": null,
         "timestamp": "1970-01-01 00:00:00.999999999999999", "is_bookmarked": false,
         "was_trimmed": false, "has_leading_whitespace": false,
         "is_multiline": false, "size_in_bytes": 11, "paste_count": 0, "tags": null}
    ]"#;
    let inserted = db
        .with(|conn| cliptoo_core::export::import_json(conn, json.as_bytes()))
        .await
        .unwrap();
    assert_eq!(inserted, 1);

    let is_pinned: i64 = db
        .with(|conn| {
            Ok(
                conn.query_row("SELECT IsPinned FROM clips WHERE Id = 1", [], |row| {
                    row.get(0)
                })?,
            )
        })
        .await
        .unwrap();
    assert_eq!(is_pinned, 1, "legacy sentinel timestamp restores the pin");

    clean_up(&dir);
}

/// A failure halfway through the inserts rolls back every row and the stats
/// update, leaving the database untouched.
#[tokio::test]
async fn import_rolls_back_all_rows_when_an_insert_fails() {
    let dir = std::env::temp_dir().join(format!("cliptoo_impfail_{}", std::process::id()));
    clean_up(&dir);
    let db = Arc::new(DbPool::open(&dir).unwrap());

    // Abort the second row's insert after the first row has already been
    // inserted inside the import transaction.
    db.with(|conn| {
        conn.execute_batch(
            "CREATE TRIGGER reject_second BEFORE INSERT ON clips
             WHEN new.ContentHash = 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb'
             BEGIN SELECT RAISE(ABORT, 'boom'); END;",
        )?;
        Ok(())
    })
    .await
    .unwrap();

    let json = r#"[
        {"id": 1, "content": "first", "preview_content": "first",
         "content_hash": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
         "clip_type": "text", "source_app": null, "timestamp": "2024-01-01 00:00:00",
         "is_bookmarked": false, "was_trimmed": false, "has_leading_whitespace": false,
         "is_multiline": false, "size_in_bytes": 5, "paste_count": 0, "tags": null},
        {"id": 2, "content": "second", "preview_content": "second",
         "content_hash": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
         "clip_type": "text", "source_app": null, "timestamp": "2024-01-02 00:00:00",
         "is_bookmarked": false, "was_trimmed": false, "has_leading_whitespace": false,
         "is_multiline": false, "size_in_bytes": 6, "paste_count": 0, "tags": null}
    ]"#;
    let result = db
        .with(|conn| cliptoo_core::export::import_json(conn, json.as_bytes()))
        .await;
    assert!(result.is_err(), "insert error must fail the import");

    let count: i64 = db
        .with(|conn| Ok(conn.query_row("SELECT COUNT(*) FROM clips", [], |row| row.get(0))?))
        .await
        .unwrap();
    assert_eq!(count, 0, "all rows must be rolled back");
    let unique: String = db
        .with(|conn| {
            Ok(conn.query_row(
                "SELECT Value FROM stats WHERE Key = 'UniqueClipsEver'",
                [],
                |row| row.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(unique, "0", "UniqueClipsEver must not change");

    clean_up(&dir);
}

/// An oversized import file is refused before it is read or materialised.
#[tokio::test]
async fn import_rejects_oversized_files() {
    const ONE_OVER_LIMIT: u64 = 256 * 1024 * 1024 + 1;

    let dir = std::env::temp_dir().join(format!("cliptoo_impsize_{}", std::process::id()));
    clean_up(&dir);
    let db = Arc::new(DbPool::open(&dir).unwrap());

    // Sparse file: reports the huge length without allocating real space.
    let path = dir.with_extension("big.json");
    let f = std::fs::File::create(&path).unwrap();
    f.set_len(ONE_OVER_LIMIT).unwrap();
    drop(f);

    let err = cliptoo_core::export::import_from_file(&db, &path)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("byte limit"),
        "unexpected error: {err}"
    );

    clean_up(&dir);
    let _ = std::fs::remove_file(&path);
}
