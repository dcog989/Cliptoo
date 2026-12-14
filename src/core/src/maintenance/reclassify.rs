//! Reclassification: re-run the content classifier over stored clips and
//! correct rows whose `ClipType` has drifted.

use anyhow::Result;
use rusqlite::Connection;
use std::sync::Arc;
use tracing::info;

use crate::content::classifier::ContentProcessor;
use crate::content::hash::normalize_line_endings;
use crate::db::DbPool;
use crate::db::models::ClipType;
use crate::db::queries;

/// Rows fetched per reclassification page. Bounds the content held in memory:
/// the stored `Content` can be up to 16 MB per clip, so loading the whole
/// history at once cost hundreds of MB (or GB) on a large history.
const RECLASSIFY_PAGE_SIZE: i64 = 200;

/// Collect one page of stored clips for reclassification, starting after
/// `after_id`. Split from the update step so the classification filesystem
/// checks run outside `db.with` — same shape as `deadhead_collect` for deadhead
/// marking — and paged so the whole history is never resident at once.
fn reclassify_collect(
    conn: &Connection,
    after_id: i64,
) -> Result<(Vec<queries::ReclassifyClip>, i64)> {
    // `file_image` clips are excluded: their Content is an internal path under
    // `images_dir` (see the listener's image branch), not a user-copied payload.
    // Re-running the classifier on it would misread the path as plain text and
    // reclassify the row from `file_image` to `file_path`, breaking the image
    // preview/thumbnail handlers. Nothing in Content identifies an image clip,
    // so the type is not re-derivable — leave the stored one alone.
    let rows = queries::collect_clips_for_reclassify(
        conn,
        after_id,
        RECLASSIFY_PAGE_SIZE,
        ClipType::FileImage.as_str(),
    )?;
    let last_id = rows.last().map(|row| row.id).unwrap_or(after_id);
    Ok((rows, last_id))
}

/// Re-run `ContentProcessor` on every stored clip and correct rows whose
/// `ClipType` no longer matches the classifier's result. Returns the number of
/// rows updated.
///
/// A row is only rewritten when the recomputed `ClipType` differs from the
/// stored one — a genuinely misclassified clip. Correctly classified rows
/// (including freshly copied ones) are left untouched, so reclassify never
/// reports clips that are already right. Only `ClipType` is corrected:
/// `WasTrimmed` / `HasLeadingWhitespace` cannot be re-derived from the trimmed
/// stored content, and `PreviewContent` / `SizeInBytes` / `IsMultiline` are
/// left as they describe the stored `Content`. A stored file clip whose path is
/// missing recomputes as `file_generic` or a non-file type (the classifier sees
/// only current disk state) and is deliberately left with its specific type —
/// deadhead maintenance already flags the missing path.
///
/// One page is classified outside the lock, then its changes are written in
/// their own transaction guarded by the stored `ContentHash` so an edit saved
/// during the pass is not overwritten; `ContentProcessor::process` calls
/// `Path::is_dir()` / `Path::is_file()` for path-like content, so running it
/// under the lock would block every other DB access (clipboard listener,
/// search) for the whole pass. Paging also bounds both the lock hold and the
/// memory per pass.
pub async fn reclassify_all(db: &Arc<DbPool>) -> Result<u64> {
    // Classification (incl. filesystem existence checks) runs outside the DB
    // lock, one page at a time; each page's changes are written before the next
    // page is read, so neither the lock nor the heap grows with the history.
    let mut updated: u64 = 0;
    let mut after_id = 0i64;
    loop {
        let (rows, last_id) = db
            .with(move |conn| reclassify_collect(conn, after_id))
            .await?;
        if rows.is_empty() {
            break;
        }
        after_id = last_id;
        let mut updates: Vec<(i64, String, String)> = Vec::new();
        for clip in rows {
            if clip.content.trim().is_empty() {
                continue;
            }
            let cur_type = ClipType::parse(&clip.clip_type);
            // `IsFileUri` only describes clips that are still file types. Text
            // clips from older builds can carry a stale true (the uri-list ingest
            // used to hard-code it); trusting that here would let a text block of
            // existing paths reclassify into a file clip.
            let is_copied_file = clip.is_file_uri && cur_type.is_file_clip();
            let normalised = normalize_line_endings(&clip.content);
            if let Some(c) = ContentProcessor::process(&normalised, is_copied_file) {
                let new_type = c.clip_type;
                if new_type.as_str() == clip.clip_type {
                    continue;
                }
                // A stored file clip whose paths are now missing recomputes as
                // `file_generic` (single missing path) or falls back to text/code
                // (multi-selection where none exist). The stored type reflects
                // what was copied, not what still exists — deadhead maintenance
                // already flags the missing path — so don't degrade it. This also
                // preserves legacy file clips whose stored IsFileUri is false and
                // would otherwise recompute as `file_path`.
                if cur_type.is_file_clip()
                    && (!new_type.is_file_clip() || new_type == ClipType::FileGeneric)
                {
                    continue;
                }
                updates.push((clip.id, clip.content_hash, new_type.as_str().to_string()));
            }
        }

        if updates.is_empty() {
            continue;
        }
        let page_updated = db
            .with(move |conn| {
                let tx = conn.unchecked_transaction()?;
                let mut page_updated: u64 = 0;
                for (id, content_hash, clip_type) in &updates {
                    page_updated +=
                        queries::update_clip_type_if_same_hash(&tx, *id, clip_type, content_hash)?
                            as u64;
                }
                tx.commit()?;
                Ok(page_updated)
            })
            .await?;
        updated += page_updated;
    }

    if updated > 0 {
        info!("reclassify_all: updated {updated} clips");
    }
    Ok(updated)
}
