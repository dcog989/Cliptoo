use std::sync::Arc;

use super::show_main_toast;
use super::toast::show_main_toast_action;
use super::{ClipDeps, helpers};
use slint::{ComponentHandle, Model};

/// A delete removed from the view but not yet from the database, so the toast's
/// Undo can bring the rows back.
struct UndoableDelete {
    ids: Vec<i32>,
    deps: ClipDeps,
}

thread_local! {
    static UNDOABLE_DELETE: std::cell::RefCell<Option<UndoableDelete>> =
        const { std::cell::RefCell::new(None) };
    static DELETE_GENERATION: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Armed Delete-key state: the clip ids and the time of the first press.
    static ARMED_DELETE: std::cell::RefCell<Option<(Vec<i32>, std::time::Instant)>> =
        const { std::cell::RefCell::new(None) };
}

/// Run a delete that is still inside its Undo window. Called when the window
/// hides (a rebuild would resurrect the rows) and when a new delete starts.
pub fn flush_pending_delete() {
    let entry = UNDOABLE_DELETE.with(|p| p.borrow_mut().take());
    DELETE_GENERATION.with(|g| g.set(g.get() + 1));
    clear_armed_delete();
    if let Some(entry) = entry {
        commit_delete(entry.deps, entry.ids);
    }
}

fn clear_armed_delete() {
    ARMED_DELETE.with(|p| p.borrow_mut().take());
}

/// Ids hidden optimistically by a delete still inside its Undo window. A list
/// refresh must skip them because the rows are not removed from the DB yet.
pub(crate) fn pending_delete_ids() -> Vec<i32> {
    UNDOABLE_DELETE.with(|p| {
        p.borrow()
            .as_ref()
            .map(|entry| entry.ids.clone())
            .unwrap_or_default()
    })
}

/// Take a pending Undo-window delete for the quit path, which must finish the
/// DB write before the event loop stops (and the runtime drops the task).
pub fn take_pending_delete_for_quit() -> Option<(Arc<cliptoo_core::db::DbPool>, Vec<i32>)> {
    let entry = UNDOABLE_DELETE.with(|p| p.borrow_mut().take());
    DELETE_GENERATION.with(|g| g.set(g.get() + 1));
    clear_armed_delete();
    entry.map(|entry| (entry.deps.db.clone(), entry.ids))
}

/// Discard a pending Undo-window delete without committing it (Undo).
pub(super) fn undo_pending_delete() -> bool {
    let had_pending = UNDOABLE_DELETE.with(|p| p.borrow_mut().take().is_some());
    DELETE_GENERATION.with(|g| g.set(g.get() + 1));
    clear_armed_delete();
    had_pending
}

/// Whether an armed Delete press confirms this key press.
pub(super) fn delete_confirmed(
    armed: Option<(Vec<i32>, std::time::Instant)>,
    ids: &[i32],
    now: std::time::Instant,
) -> bool {
    armed.is_some_and(|(armed, at)| {
        armed.as_slice() == ids && now.duration_since(at) <= DELETE_CONFIRM_WINDOW
    })
}

/// Arm a delete (first press) or run it (second press within
/// `DELETE_CONFIRM_WINDOW` on the same ids). Shared by the single-row and
/// multi-selection Delete paths.
pub(super) fn request_delete(deps: ClipDeps, ids: Vec<i32>) {
    if ids.is_empty() {
        return;
    }
    let now = std::time::Instant::now();
    let confirmed = ARMED_DELETE.with(|p| delete_confirmed(p.borrow_mut().take(), &ids, now));
    if confirmed {
        delete_clips(deps, ids);
    } else {
        let message = if let Some(ui) = deps.ui.upgrade() {
            ui.global::<crate::Translations>()
                .invoke_confirm_delete(ids.len() as i32)
        } else {
            return;
        };
        ARMED_DELETE.with(|p| *p.borrow_mut() = Some((ids, now)));
        if let Some(ui) = deps.ui.upgrade() {
            show_main_toast(&ui, &message, "warn");
        }
    }
}

pub(super) fn parse_selection_ids(tokens: &str) -> Vec<i32> {
    tokens
        .split(',')
        .filter_map(|t| t.parse::<i32>().ok())
        .collect()
}

pub(super) fn format_selection_ids(ids: &[i32]) -> String {
    ids.iter().map(i32::to_string).collect::<Vec<_>>().join(",")
}

/// Resolve the ClipList selection spec (row range minus removed ids, plus
/// added ids) against the current model. Model order is kept so a merge joins
/// the clips in the order they appear in the list.
pub(super) fn selection_ids(
    ui: &slint::Weak<crate::AppWindow>,
    lo: i32,
    hi: i32,
    added: &str,
    removed: &str,
) -> Vec<i32> {
    let Some(ui) = ui.upgrade() else {
        return Vec::new();
    };
    if hi < 0 {
        return Vec::new();
    }
    let added = parse_selection_ids(added);
    let removed = parse_selection_ids(removed);
    let model = ui.get_clips();
    let mut ids = Vec::new();
    for index in 0..model.row_count() {
        let Some(data) = model.row_data(index) else {
            continue;
        };
        let in_range = index as i32 >= lo && index as i32 <= hi;
        if (in_range && !removed.contains(&data.id)) || added.contains(&data.id) {
            ids.push(data.id);
        }
    }
    ids
}

/// Remove clips from the view now and from the database after the Undo window.
/// The row disappears immediately; Undo re-queries and brings it back.
pub(super) fn delete_clips(deps: ClipDeps, ids: Vec<i32>) {
    if ids.is_empty() {
        return;
    }
    // A second delete commits the first one; the toast only has one Undo slot.
    flush_pending_delete();

    if let Some(ui) = deps.ui.upgrade() {
        // Remove the rows in place when they are in the model (every visible
        // delete is); a filtered or paged view still holds its visible rows.
        let _ = helpers::remove_rows_by_id(&ui, &ids);
        let global = ui.global::<crate::Translations>();
        let message = global.invoke_deleted(ids.len() as i32);
        let undo = global.get_undo();
        show_main_toast_action(&ui, &message, "info", &undo);
    }

    let generation = DELETE_GENERATION.with(|g| {
        let next = g.get() + 1;
        g.set(next);
        next
    });
    UNDOABLE_DELETE.with(|p| {
        *p.borrow_mut() = Some(UndoableDelete {
            ids: ids.clone(),
            deps: deps.clone(),
        });
    });

    let timer_deps = deps.clone();
    slint::Timer::single_shot(UNDO_WINDOW, move || {
        if DELETE_GENERATION.with(|g| g.get()) != generation {
            return;
        }
        let entry = UNDOABLE_DELETE.with(|p| p.borrow_mut().take());
        if let Some(entry) = entry {
            commit_delete(entry.deps, entry.ids);
        }
        if let Some(ui) = timer_deps.ui.upgrade() {
            ui.set_toast_action_label("".into());
        }
    });
}

/// Delete the clips from the database, then re-query. The re-query is needed
/// even when the rows were already removed from the model: a refresh during
/// the Undo window could have put them back (the rows still existed in the DB),
/// and a failed delete must restore optimistically removed rows.
fn commit_delete(deps: ClipDeps, ids: Vec<i32>) {
    let view = helpers::current_view_state(&deps.ui);
    tokio::spawn(async move {
        let result = delete_clips_from_db(&deps.db, &ids).await;
        if let Err(e) = &result {
            tracing::error!("commit_delete: delete failed: {e:#}");
        } else {
            crate::bookmark_backup::request(&deps.db);
        }
        deps.refresh(&view).await;
    });
}

/// Delete the given clip ids in one transaction. Also used by the quit path,
/// which awaits it before stopping the event loop.
pub(crate) async fn delete_clips_from_db(
    db: &Arc<cliptoo_core::db::DbPool>,
    ids: &[i32],
) -> anyhow::Result<()> {
    db.with(|conn| {
        let tx = conn.unchecked_transaction()?;
        for id in ids {
            cliptoo_core::db::queries::delete_clip(&tx, *id as i64)?;
        }
        tx.commit()?;
        Ok(())
    })
    .await
}

/// How long the Delete key stays armed for the confirming second press.
const DELETE_CONFIRM_WINDOW: std::time::Duration = std::time::Duration::from_secs(2);

/// How long a deleted clip stays recoverable before the database write runs.
const UNDO_WINDOW: std::time::Duration = std::time::Duration::from_secs(8);

/// Wire the delete, undo and selection callbacks.
pub(super) fn setup_handlers(ui: &crate::AppWindow, deps: &ClipDeps) {
    // ── Delete clip (context menu) ───────────────────────────────────────
    {
        let del_deps = deps.clone();
        ui.on_delete_clip(move |id: i32| {
            delete_clips(del_deps.clone(), vec![id]);
        });
    }

    // ── Delete clip (Delete key) ─────────────────────────────────────────
    // The key sits next to Backspace and the delete cannot be undone, so one
    // press only arms the delete and says so; a second press on the same
    // clip(s) within DELETE_CONFIRM_WINDOW removes them.
    {
        let del_deps = deps.clone();
        ui.on_request_delete(move |id: i32| {
            request_delete(del_deps.clone(), vec![id]);
        });
    }

    // ── Delete the multi-selection (Delete key) ──────────────────────────
    // Same arm-then-confirm guard as a single delete; the selection is resolved
    // against the model at key time so stale range indices cannot hit rows that
    // moved or disappeared.
    {
        let del_deps = deps.clone();
        ui.on_request_delete_selection(
            move |lo: i32, hi: i32, added: slint::SharedString, removed: slint::SharedString| {
                let ids = selection_ids(&del_deps.ui, lo, hi, &added, &removed);
                request_delete(del_deps.clone(), ids);
            },
        );
    }

    // ── Snapshot the context menu selection ─────────────────────────────
    // Resolve the live selection range to clip ids when the menu opens, so a
    // model refresh while the menu is open cannot retarget its bulk actions.
    {
        let snap_ui = ui.as_weak();
        ui.on_snapshot_selection(
            move |lo: i32, hi: i32, added: slint::SharedString, removed: slint::SharedString| {
                let ids = selection_ids(&snap_ui, lo, hi, &added, &removed);
                slint::SharedString::from(format_selection_ids(&ids))
            },
        );
    }

    // ── Bulk delete from the context menu ────────────────────────────────
    // The menu already armed the row on the first click, so this deletes at
    // once instead of arming again in Rust. The menu passes the id list it
    // snapshotted when it opened.
    {
        let del_deps = deps.clone();
        ui.on_delete_selection(move |ids: slint::SharedString| {
            let ids = parse_selection_ids(ids.as_str());
            if !ids.is_empty() {
                delete_clips(del_deps.clone(), ids);
            }
        });
    }

    // ── Undo a delete (toast action) ─────────────────────────────────────
    {
        let undo_deps = deps.clone();
        ui.on_undo_delete(move || {
            let had_pending = undo_pending_delete();
            if let Some(ui) = undo_deps.ui.upgrade() {
                ui.set_toast_action_label("".into());
                ui.set_toast_visible(false);
            }
            // The rows are still in the database; re-querying restores them.
            if had_pending {
                undo_deps.refresh_live();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DELETE_CONFIRM_WINDOW, delete_clips_from_db, delete_confirmed, parse_selection_ids,
    };
    use std::time::{Duration, Instant};

    #[test]
    fn selection_id_tokens_round_trip() {
        assert_eq!(parse_selection_ids("1,2,3"), vec![1, 2, 3]);
        assert!(parse_selection_ids("").is_empty());
    }

    #[test]
    fn delete_confirmation_requires_same_ids_within_window() {
        let now = Instant::now();
        let ids = vec![1, 2];
        assert!(delete_confirmed(
            Some((ids.clone(), now)),
            &ids,
            now + Duration::from_secs(1)
        ));
        assert!(!delete_confirmed(
            Some((vec![1], now)),
            &ids,
            now + Duration::from_secs(1)
        ));
        assert!(!delete_confirmed(
            Some((ids.clone(), now)),
            &ids,
            now + DELETE_CONFIRM_WINDOW + Duration::from_millis(1)
        ));
        assert!(!delete_confirmed(None, &ids, now));
    }

    #[tokio::test]
    async fn delete_transaction_removes_every_requested_clip() {
        let dir =
            std::env::temp_dir().join(format!("cliptoo_actions_delete_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db =
            std::sync::Arc::new(cliptoo_core::db::DbPool::open(&dir.join("clips.db")).unwrap());
        let mut ids = Vec::new();
        for i in 0..3 {
            let content = format!("clip {i}");
            let hash = format!("hash{i}");
            let id = db
                .with(|conn| {
                    cliptoo_core::db::queries::insert_or_bump(
                        conn,
                        &content,
                        &content,
                        &hash,
                        "text",
                        None,
                        false,
                        false,
                        false,
                        content.len() as i64,
                        false,
                    )?;
                    let id: i64 = conn.query_row(
                        "SELECT Id FROM clips WHERE ContentHash = ?1",
                        [hash.as_str()],
                        |row| row.get(0),
                    )?;
                    Ok(id)
                })
                .await
                .unwrap();
            ids.push(id as i32);
        }

        delete_clips_from_db(&db, &ids[..2]).await.unwrap();
        let remaining: Vec<i64> = db
            .with(|conn| {
                let mut stmt = conn.prepare("SELECT Id FROM clips ORDER BY Id")?;
                let rows = stmt
                    .query_map([], |row| row.get(0))?
                    .collect::<Result<Vec<i64>, _>>()?;
                Ok(rows)
            })
            .await
            .unwrap();
        assert_eq!(remaining, vec![ids[2] as i64]);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
