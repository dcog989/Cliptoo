mod common;

use cliptoo_core::db::DbPool;
use std::sync::Arc;

fn clean_up(dir: &std::path::Path) {
    let _ = std::fs::remove_file(dir);
    let _ = std::fs::remove_file(dir.with_extension("wal"));
    let _ = std::fs::remove_file(dir.with_extension("shm"));
}

async fn temp_db(name: &str) -> (std::path::PathBuf, Arc<DbPool>) {
    let dir = std::env::temp_dir().join(format!("cliptoo_{name}_{}", std::process::id()));
    clean_up(&dir);
    let db = Arc::new(DbPool::open(&dir).unwrap());
    (dir, db)
}

/// `update_clip_metadata` refreshes the file-derived size/multiline flags of
/// an existing clip without touching its content or preview (the edit path
/// for `file_text` clips, whose Content stays the file path).
#[tokio::test]
async fn update_clip_metadata_refreshes_size_and_multiline() {
    let (dir, db) = temp_db("metadata_refresh").await;
    common::insert_clip(&db, "/tmp/doc.txt", "hash-a", "file_text").await;

    let id = db
        .with(|conn| {
            cliptoo_core::db::queries::search_clips(conn, "", "all", 10, 0, None)
                .map(|clips| clips[0].id)
        })
        .await
        .unwrap();

    db.with(|conn| cliptoo_core::db::queries::update_clip_metadata(conn, id, 8192, true))
        .await
        .unwrap();

    let after = db
        .with(|conn| {
            cliptoo_core::db::queries::search_clips(conn, "", "all", 10, 0, None)
                .map(|clips| (clips[0].size_in_bytes, clips[0].is_multiline))
        })
        .await
        .unwrap();
    assert_eq!(after, (8192, true));

    // Content (the path) is untouched.
    let content = db
        .with(|conn| cliptoo_core::db::queries::get_clip_content(conn, id))
        .await
        .unwrap();
    assert_eq!(content, "/tmp/doc.txt");

    clean_up(&dir);
}

/// Editing a clip's content clears a stale deadhead flag. Deadhead detection
/// only collects file-type clips, so a row edited into a text clip would
/// otherwise keep the strikethrough forever.
#[tokio::test]
async fn update_clip_content_clears_deadhead_flag() {
    let (dir, db) = temp_db("content_clears_deadhead").await;
    common::insert_clip(&db, "/tmp/gone.png", "hash-dead", "file_generic").await;
    let id: i64 = db
        .with(|conn| Ok(conn.query_row("SELECT Id FROM clips LIMIT 1", [], |row| row.get(0))?))
        .await
        .unwrap();
    db.with(|conn| Ok(conn.execute("UPDATE clips SET IsDeadhead = 1 WHERE Id = ?1", [id])?))
        .await
        .unwrap();

    db.with(|conn| {
        cliptoo_core::db::queries::update_clip_content(
            conn,
            id,
            "a note",
            "a note",
            "hash-note",
            "text",
            false,
            false,
            false,
            6,
        )
    })
    .await
    .unwrap();

    let dead: i32 = db
        .with(|conn| {
            Ok(
                conn.query_row("SELECT IsDeadhead FROM clips WHERE Id = ?1", [id], |row| {
                    row.get(0)
                })?,
            )
        })
        .await
        .unwrap();
    assert_eq!(dead, 0, "the stale deadhead flag is cleared on edit");

    clean_up(&dir);
}

/// Re-copying an existing clip refreshes the metadata derived from the new copy
/// instead of keeping the first copy's values — including the trim flags, so
/// the list's whitespace marker follows the latest copy — and clears a stale
/// deadhead flag: the caller just classified the content again, so the path
/// exists. Paired with the timestamp bump that brings the row to the top.
#[tokio::test]
async fn insert_or_bump_refreshes_stale_metadata() {
    let (dir, db) = temp_db("bump_refresh").await;

    db.with(|conn| {
        cliptoo_core::db::queries::insert_or_bump(
            conn,
            "/tmp/photo.png",
            "old preview",
            "hash-bump",
            "file_generic",
            Some("first-app"),
            true,
            true,
            false,
            42,
            false,
        )
    })
    .await
    .unwrap();

    let id: i64 = db
        .with(|conn| {
            Ok(conn.query_row(
                "SELECT Id FROM clips WHERE ContentHash = 'hash-bump'",
                [],
                |row| row.get(0),
            )?)
        })
        .await
        .unwrap();

    // A previous deadhead pass flagged the row while the path was missing.
    db.with(|conn| Ok(conn.execute("UPDATE clips SET IsDeadhead = 1 WHERE Id = ?1", [id])?))
        .await
        .unwrap();

    // The first copy arrived indented; the row records that for the list's
    // whitespace marker.
    let flags: (i32, i32) = db
        .with(|conn| {
            Ok(conn.query_row(
                "SELECT WasTrimmed, HasLeadingWhitespace FROM clips WHERE Id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(flags, (1, 1), "the first copy's trim flags are stored");

    let inserted = db
        .with(|conn| {
            cliptoo_core::db::queries::insert_or_bump(
                conn,
                "/tmp/photo.png",
                "new preview",
                "hash-bump",
                "file_image",
                Some("second-app"),
                false,
                false,
                true,
                4096,
                true,
            )
        })
        .await
        .unwrap();
    assert!(!inserted, "same hash must bump, not insert");

    let (clip, is_file_uri) = db
        .with(|conn| {
            let clip = cliptoo_core::db::queries::search_clips(conn, "", "all", 10, 0, None)?
                .into_iter()
                .next()
                .expect("bumped row is still listed");
            let is_file_uri: i32 = conn.query_row(
                "SELECT IsFileUri FROM clips WHERE Id = ?1",
                [clip.id],
                |row| row.get(0),
            )?;
            Ok((clip, is_file_uri))
        })
        .await
        .unwrap();

    assert_eq!(
        clip.clip_type,
        cliptoo_core::db::models::ClipType::FileImage
    );
    assert_eq!(clip.preview_content, "new preview");
    assert_eq!(clip.size_in_bytes, 4096);
    assert!(clip.is_multiline);
    assert!(
        !clip.was_trimmed,
        "the re-copy's trim flags replace the first copy's"
    );
    assert!(!clip.has_leading_whitespace);
    assert!(!clip.is_deadhead);
    assert_eq!(clip.source_app.as_deref(), Some("second-app"));
    assert_eq!(is_file_uri, 1);

    clean_up(&dir);
}

/// A path copied as plain text hashes to the same row as the file clip it
/// points at. The bump must keep the file type and its file-uri flag instead of
/// downgrading the row to `file_path`, which would drop the image thumbnail and
/// paste-as-file behaviour.
#[tokio::test]
async fn plain_text_path_does_not_downgrade_a_file_clip() {
    let (dir, db) = temp_db("bump_no_downgrade").await;

    let path = "/tmp/screenshot.webp";
    let insert = |clip_type: &'static str, is_file_uri: bool| {
        let db = db.clone();
        async move {
            db.with(move |conn| {
                cliptoo_core::db::queries::insert_or_bump(
                    conn,
                    path,
                    path,
                    "hash-downgrade",
                    clip_type,
                    Some("org.kde.dolphin"),
                    false,
                    false,
                    false,
                    path.len() as i64,
                    is_file_uri,
                )
            })
            .await
            .unwrap()
        }
    };

    assert!(insert("file_image", true).await, "first copy inserts");
    assert!(!insert("file_path", false).await, "same hash bumps");

    let (clip_type, is_file_uri): (String, i32) = db
        .with(|conn| {
            Ok(conn.query_row(
                "SELECT ClipType, IsFileUri FROM clips WHERE ContentHash = 'hash-downgrade'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(clip_type, "file_image");
    assert_eq!(is_file_uri, 1);

    clean_up(&dir);
}

/// The FTS index must follow an edit and a delete. `clips_fts` is an external
/// content table kept in sync by triggers, so a broken trigger leaves an edited
/// clip matching its old text (and a deleted one still matching) with no error.
#[tokio::test]
async fn fts_index_follows_edit_and_delete() {
    let (dir, db) = temp_db("fts_sync").await;
    common::insert_clip(&db, "alpha", "hash-alpha", "text").await;
    let id: i64 = db
        .with(|conn| {
            Ok(conn.query_row(
                "SELECT Id FROM clips WHERE ContentHash = 'hash-alpha'",
                [],
                |row| row.get(0),
            )?)
        })
        .await
        .unwrap();

    db.with(|conn| {
        cliptoo_core::db::queries::update_clip_content(
            conn,
            id,
            "beta",
            "beta",
            "hash-beta",
            "text",
            false,
            false,
            false,
            4,
        )
    })
    .await
    .unwrap();

    let old_text = db
        .with(|conn| cliptoo_core::db::queries::search_clips(conn, "alpha", "all", 10, 0, None))
        .await
        .unwrap();
    assert!(
        old_text.is_empty(),
        "the pre-edit text must stop matching: {old_text:?}"
    );
    let new_text = db
        .with(|conn| cliptoo_core::db::queries::search_clips(conn, "beta", "all", 10, 0, None))
        .await
        .unwrap();
    assert_eq!(new_text.len(), 1, "the edited text must match");

    db.with(|conn| cliptoo_core::db::queries::delete_clip(conn, id))
        .await
        .unwrap();
    let deleted = db
        .with(|conn| cliptoo_core::db::queries::search_clips(conn, "beta", "all", 10, 0, None))
        .await
        .unwrap();
    assert!(deleted.is_empty(), "a deleted clip must stop matching");

    clean_up(&dir);
}

/// `ContentHash` is UNIQUE and derived from the trimmed text, so an edit onto
/// text another clip already holds must fail with a message a user can act on,
/// not an SQLite constraint error, and must leave the row untouched.
#[tokio::test]
async fn update_clip_content_refuses_text_another_clip_holds() {
    let (dir, db) = temp_db("content_collision").await;
    common::insert_clip(&db, "alpha", "hash-alpha", "text").await;
    common::insert_clip(&db, "beta", "hash-beta", "text").await;
    let id: i64 = db
        .with(|conn| {
            Ok(conn.query_row(
                "SELECT Id FROM clips WHERE ContentHash = 'hash-beta'",
                [],
                |row| row.get(0),
            )?)
        })
        .await
        .unwrap();

    let result = db
        .with(|conn| {
            cliptoo_core::db::queries::update_clip_content(
                conn,
                id,
                "alpha",
                "alpha",
                "hash-alpha",
                "text",
                false,
                false,
                false,
                5,
            )
        })
        .await;

    let err = result.expect_err("a hash owned by another clip must be refused");
    assert!(
        format!("{err}").contains("another clip already has this text"),
        "unexpected error: {err:#}"
    );
    let content = db
        .with(|conn| cliptoo_core::db::queries::get_clip_content(conn, id))
        .await
        .unwrap();
    assert_eq!(content, "beta", "the refused edit must not change the row");

    clean_up(&dir);
}

/// The DDL leaves `Content`/`PreviewContent` nullable even though every writer
/// supplies a value, so a hand-edited row must not fail the whole list query.
#[tokio::test]
async fn null_content_still_lists() {
    let (dir, db) = temp_db("null_content").await;
    db.with(|conn| {
        Ok(conn.execute(
            "INSERT INTO clips (Content, PreviewContent, ContentHash, ClipType, Timestamp)
             VALUES (NULL, NULL, 'hash-null', 'text', '2020-01-01T00:00:00')",
            [],
        )?)
    })
    .await
    .unwrap();

    let (preview, id) = db
        .with(|conn| {
            let clips = cliptoo_core::db::queries::search_clips(conn, "", "all", 10, 0, None)?;
            assert_eq!(clips.len(), 1);
            Ok((clips[0].preview_content.clone(), clips[0].id))
        })
        .await
        .unwrap();
    assert_eq!(preview, "");

    let content = db
        .with(|conn| cliptoo_core::db::queries::get_clip_content(conn, id))
        .await
        .unwrap();
    assert_eq!(content, "");

    clean_up(&dir);
}
