use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use slint::{ComponentHandle, Model};

/// Rows fetched per list page. The default window shows ~17 rows and a
/// maximized 4K window ~45–60; 100 rows is about two screens, covers the usual
/// scroll depth, and keeps each UI-thread thumbnail decode short.
const CLIP_PAGE_SIZE: i64 = 100;

/// Bumped whenever the clip model is replaced or changed in place, and when a
/// new refresh starts so older in-flight refreshes are superseded. A background
/// query checks it before applying its result, so a slow refresh cannot re-add
/// a deleted row or append a page that belongs to the previous list.
static MODEL_GENERATION: AtomicU64 = AtomicU64::new(0);

fn model_generation() -> u64 {
    MODEL_GENERATION.load(Ordering::Relaxed)
}

fn model_changed() {
    MODEL_GENERATION.fetch_add(1, Ordering::Relaxed);
}

/// Snapshot of the visible list for a background requery: the active query and
/// filter, how many rows the model already holds (so a refresh keeps the pages
/// the user scrolled through), and whether the selection belongs to the old
/// view (a new search or filter starts at the first row).
#[derive(Clone, Default)]
pub struct ViewState {
    pub query: String,
    pub filter: String,
    pub loaded_rows: i64,
    pub reset_selection: bool,
    /// Scroll the selected row into view after the new model lands (used by
    /// reorders, matching the in-place model path's scroll).
    pub reveal_selection: bool,
}

/// Snapshot the list's view on the UI thread, so a background refresh triggered
/// by a mutation (delete, move, paste bump, edit save) keeps the user's current
/// view instead of resetting to "all" while the toolbar's filter icon and search
/// box still show the old state. Call from a UI-thread callback (Slint
/// handlers), then pass it to [`refresh_clips`].
pub fn current_view_state(ui: &slint::Weak<crate::AppWindow>) -> ViewState {
    let Some(ui) = ui.upgrade() else {
        return ViewState::default();
    };
    ViewState {
        query: ui.get_search_text().to_string(),
        filter: ui.get_active_filter().to_string(),
        loaded_rows: ui.get_clips().row_count() as i64,
        reset_selection: false,
        reveal_selection: false,
    }
}

/// Re-query using the view (query/filter) the window shows right now. The live
/// Slint properties are read in an event-loop callback, so a background ingest
/// can never apply results for a view the user has already left.
///
/// A hidden window is not rebuilt: every copy used to re-query and reconvert
/// the whole loaded list (up to `max_clips`) while the app sat in the tray. The
/// show path (`AppWindow.refresh-clips`) refreshes once when it opens again.
pub fn refresh_clips_live(
    db: &Arc<cliptoo_core::db::DbPool>,
    ui: &slint::Weak<crate::AppWindow>,
    td: &Path,
    fd: &Path,
    tag_prefix: &str,
) {
    let db = db.clone();
    let td = td.to_path_buf();
    let fd = fd.to_path_buf();
    let prefix = tag_prefix.to_string();
    let weak = ui.clone();
    let _ = weak.upgrade_in_event_loop(move |ui| {
        if !ui.get_window_visible() {
            return;
        }
        let view = current_view_state(&ui.as_weak());
        let ui = ui.as_weak();
        tokio::spawn(async move {
            refresh_clips(&db, &ui, &td, &fd, &view, &prefix).await;
        });
    });
}

/// Whether a query result still matches the live model generation and view.
fn result_is_current(
    result_generation: u64,
    current_generation: u64,
    result_query: &str,
    result_filter: &str,
    current_query: &str,
    current_filter: &str,
) -> bool {
    result_generation == current_generation
        && result_query == current_query
        && result_filter == current_filter
}

/// Trim a `limit + 1` query result back to `limit` rows and report whether
/// older rows exist beyond it.
fn split_page<T>(mut rows: Vec<T>, limit: usize) -> (Vec<T>, bool) {
    let has_more = rows.len() > limit;
    rows.truncate(limit);
    (rows, has_more)
}

/// Query the DB for clips and replace the UI model.
///
/// Fetches at least one page and never fewer rows than the model already holds,
/// so a refresh triggered by a new copy keeps the pages the user scrolled
/// through instead of truncating the list back to the first page.
pub async fn refresh_clips(
    db: &Arc<cliptoo_core::db::DbPool>,
    ui: &slint::Weak<crate::AppWindow>,
    td: &Path,
    fd: &Path,
    view: &ViewState,
    tag_prefix: &str,
) {
    let limit = view.loaded_rows.max(CLIP_PAGE_SIZE);
    // Reserve a new generation before the query: a newer refresh invalidates
    // this one, so an older snapshot can never apply after a newer refresh
    // started (and any in-flight page load belongs to the previous model).
    let generation = MODEL_GENERATION.fetch_add(1, Ordering::Relaxed) + 1;
    let result = db
        .with(|conn| {
            cliptoo_core::db::queries::search_clips(
                conn,
                &view.query,
                &view.filter,
                limit + 1,
                0,
                Some(tag_prefix),
            )
        })
        .await;
    if let Err(e) = &result {
        // A failed query must not look like "the search box ignores me": the
        // model below is left untouched, so say so instead of silently
        // keeping the previous list.
        tracing::error!(
            "refresh_clips: query {:?}/{:?} failed: {e:#}",
            view.query,
            view.filter
        );
        let _ = ui.upgrade_in_event_loop(|ui| {
            let message = ui.global::<crate::Translations>().get_err_load_clips();
            crate::actions::show_main_toast(&ui, &message, "error");
        });
    }
    if let Ok(clips) = result {
        // One extra row was fetched to know whether older rows exist beyond
        // the page; the list appends the next page as it nears the end.
        let (mut clips, has_more) = split_page(clips, limit as usize);
        let db2 = db.clone();
        let td = td.to_path_buf();
        let fd = fd.to_path_buf();
        let prefix = tag_prefix.to_string();
        // Snapshot the view so a result built for a query/filter the user has
        // since left is dropped instead of overwriting the newer list.
        let query = view.query.clone();
        let filter = view.filter.clone();
        let reset_selection = view.reset_selection;
        let reveal_selection = view.reveal_selection;
        let _ = ui.upgrade_in_event_loop(move |ui| {
            // The window closed while the query ran. Rebuilding the list would
            // repopulate a hidden window (and re-decode its thumbnails).
            if !ui.get_window_visible() {
                return;
            }
            if !result_is_current(
                generation,
                model_generation(),
                &query,
                &filter,
                ui.get_search_text().as_str(),
                ui.get_active_filter().as_str(),
            ) {
                return;
            }
            // A delete inside its Undo window has only removed the row from
            // the model; the DB still has it. Skip those ids so a background
            // refresh does not resurrect a row the user just deleted.
            let pending_delete = crate::actions::pending_delete_ids();
            clips.retain(|clip| !pending_delete.contains(&(clip.id as i32)));
            // Capture the currently selected clip so a background refresh
            // (e.g. a new clipboard ingest) doesn't yank the user's selection
            // and scroll position. A new query/filter starts at the first row
            // instead, matching the scroll-to-top the search handler does.
            let prev_selected = if reset_selection {
                None
            } else {
                let idx = ui.get_selected_index();
                if idx >= 0 {
                    ui.get_clips().row_data(idx as usize).map(|d| d.id)
                } else {
                    None
                }
            };
            let slint_clips = crate::thumbnail_cache::convert_vec(clips, &td, &fd);
            let model = std::rc::Rc::new(slint::VecModel::<crate::ClipData>::from(slint_clips));
            ui.set_clips(model.clone().into());
            ui.set_clips_has_more(has_more);
            ui.set_clips_loaded(true);
            let new_idx = prev_selected.and_then(|id| {
                (0..model.row_count()).find(|&i| model.row_data(i).is_some_and(|d| d.id == id))
            });
            ui.set_selected_index(new_idx.map(|i| i as i32).unwrap_or(0));
            model_changed();
            if reveal_selection {
                ui.invoke_scroll_selected_into_view();
            }
            crate::favicon::check_pending_favicons(&ui, &db2, &fd);
            crate::thumbnail_cache::check_pending_thumbnails(&ui, &db2, &td, &fd, &prefix);
        });
    }
}

/// Drop every row and every decoded thumbnail/favicon cached for the hidden
/// window.
///
/// The list is rebuilt by `show_window` (`refresh-clips`), so a window sitting
/// in the tray does not need its rows: keeping up to `max_clips` rows and their
/// image textures for a list nobody is looking at is the largest piece of idle
/// UI memory. Bumps the model generation so a refresh that started before the
/// clear cannot repopulate the hidden list.
pub fn clear_clip_model(ui: &crate::AppWindow) {
    ui.set_clips(std::rc::Rc::new(slint::VecModel::<crate::ClipData>::from(Vec::new())).into());
    ui.set_clips_has_more(false);
    // The next show re-queries; until that result lands, show no empty state.
    ui.set_clips_loaded(false);
    ui.set_selected_index(0);
    model_changed();
    crate::thumbnail_cache::clear_caches();
}

/// Query one page past the rows the model already holds and append it.
///
/// Called from the list's `load-more` callback (UI thread), so the current
/// view, the offset and the model are all read before the query runs. The
/// `pending` flag holds the request to one page in flight: a wheel fling fires
/// the list's near-end check on several ticks, and two queries at the same
/// offset would append the same rows twice. It is cleared once the page is
/// applied, or on any path that drops it.
pub fn load_more_clips_live(
    db: &Arc<cliptoo_core::db::DbPool>,
    ui: &slint::Weak<crate::AppWindow>,
    td: &Path,
    fd: &Path,
    tag_prefix: &str,
    pending: Arc<AtomicBool>,
) {
    let Some(window) = ui.upgrade() else {
        pending.store(false, Ordering::Relaxed);
        return;
    };
    let offset = window.get_clips().row_count() as i64;
    let query = window.get_search_text().to_string();
    let filter = window.get_active_filter().to_string();
    let generation = model_generation();
    drop(window);

    let db = db.clone();
    let ui = ui.clone();
    let td = td.to_path_buf();
    let fd = fd.to_path_buf();
    let prefix = tag_prefix.to_string();
    tokio::spawn(async move {
        let result = db
            .with(|conn| {
                cliptoo_core::db::queries::search_clips(
                    conn,
                    &query,
                    &filter,
                    CLIP_PAGE_SIZE + 1,
                    offset,
                    Some(&prefix),
                )
            })
            .await;
        let clips = match result {
            Ok(clips) => clips,
            Err(e) => {
                tracing::error!("load_more: query {query:?}/{filter:?} at {offset} failed: {e:#}");
                pending.store(false, Ordering::Relaxed);
                return;
            }
        };
        let (mut clips, has_more) = split_page(clips, CLIP_PAGE_SIZE as usize);
        let done = pending.clone();
        let prefix_for_ui = prefix.clone();
        let sent = ui.upgrade_in_event_loop(move |ui| {
            done.store(false, Ordering::Relaxed);
            // Drop a page built for a view the user has since left, or for a
            // model that has since been replaced: mixing it into the new model
            // would interleave two result sets (or skip rows).
            if !result_is_current(
                generation,
                model_generation(),
                &query,
                &filter,
                ui.get_search_text().as_str(),
                ui.get_active_filter().as_str(),
            ) {
                return;
            }
            let pending_delete = crate::actions::pending_delete_ids();
            clips.retain(|clip| !pending_delete.contains(&(clip.id as i32)));
            ui.set_clips_has_more(has_more);
            let model = ui.get_clips();
            for clip in crate::thumbnail_cache::convert_vec(clips, &td, &fd) {
                if let Err(e) = model.insert_row(model.row_count(), clip) {
                    tracing::warn!("load_more: append failed: {e}");
                    break;
                }
            }
            // Do not bump the generation here: a page append must not discard
            // an in-flight refresh that carries newer rows from the database.
            // Rows appended by scrolling were never scanned for missing
            // icons/thumbnails; fetch and generate them now that they are shown.
            crate::favicon::check_pending_favicons(&ui, &db, &fd);
            crate::thumbnail_cache::check_pending_thumbnails(&ui, &db, &td, &fd, &prefix_for_ui);
        });
        if sent.is_err() {
            pending.store(false, Ordering::Relaxed);
        }
    });
}

/// A single-row reorder already applied to the DB, to mirror in the UI model.
#[derive(Clone, Copy)]
pub enum RowMove {
    Top,
    Bottom,
    Up,
    Down,
}

/// Whether the visible model is the full, timestamp-ordered clip list: no active
/// text query, no type/bookmark filter, and not truncated by paging. Only then
/// does the model's row order match the DB's `ORDER BY Timestamp DESC, Id DESC`,
/// so a single-row mutation can be mirrored in the model instead of re-querying
/// and rebuilding it (`search_clips` orders filtered or full-text results
/// differently, so those must re-query).
pub fn model_is_timestamp_ordered(ui: &crate::AppWindow) -> bool {
    is_full_unfiltered_view(
        ui.get_search_text().as_str(),
        ui.get_active_filter().as_str(),
        ui.get_clips_has_more(),
    )
}

/// The guard behind [`model_is_timestamp_ordered`], split out so it can be
/// tested without a window.
fn is_full_unfiltered_view(search: &str, filter: &str, has_more: bool) -> bool {
    search.is_empty() && filter == "all" && !has_more
}

/// Mirror a clip reorder in the UI model in place, keeping the selected clip
/// selected. Does nothing unless [`model_is_timestamp_ordered`] still holds
/// when the mutation runs, so a view change since the DB write can't corrupt a
/// filtered or full-text-ordered model.
pub fn apply_row_move(ui: &crate::AppWindow, id: i32, how: RowMove) {
    if !model_is_timestamp_ordered(ui) {
        return;
    }
    let model = ui.get_clips();
    let Some(index) = row_index_of(&model, id) else {
        return;
    };
    let previous_selection = selected_clip_id(ui);
    let last = model.row_count().saturating_sub(1);
    match how {
        RowMove::Top if index > 0 => {
            if let Some(data) = model.row_data(index) {
                if let Err(e) = model.remove_row(index) {
                    tracing::warn!("apply_row_move(Top): remove row {index} failed: {e}");
                    return;
                }
                if let Err(e) = model.insert_row(0, data) {
                    tracing::warn!("apply_row_move(Top): insert row failed: {e}");
                    return;
                }
            }
        }
        RowMove::Bottom if index < last => {
            if let Some(data) = model.row_data(index) {
                if let Err(e) = model.remove_row(index) {
                    tracing::warn!("apply_row_move(Bottom): remove row {index} failed: {e}");
                    return;
                }
                if let Err(e) = model.push_row(data) {
                    tracing::warn!("apply_row_move(Bottom): push row failed: {e}");
                    return;
                }
            }
        }
        RowMove::Up if index > 0 => swap_rows(&model, index - 1, index),
        RowMove::Down if index < last => swap_rows(&model, index, index + 1),
        _ => {}
    }
    model_changed();
    // The multi-selection is a row-index range; the move shifted the rows
    // under it, so collapse it to the cursor row.
    ui.invoke_reset_selection();
    restore_selection(ui, previous_selection, 0);
    ui.invoke_scroll_selected_into_view();
    ui.invoke_dismiss_preview();
}

/// Resolve clip ids to distinct model row indexes in descending order, safe to
/// remove in sequence, plus the lowest index for selection fallback.
fn removal_order(
    ids: &[i32],
    mut index_of: impl FnMut(i32) -> Option<usize>,
) -> Option<(Vec<usize>, usize)> {
    if ids.is_empty() {
        return None;
    }
    let mut indexes = Vec::with_capacity(ids.len());
    for id in ids {
        indexes.push(index_of(*id)?);
    }
    indexes.sort_unstable();
    indexes.dedup();
    let fallback = indexes[0];
    indexes.reverse();
    Some((indexes, fallback))
}

/// Remove clip rows from the UI model in place, keeping the selected clip
/// selected and otherwise landing on the position of the first removed row.
/// Returns false when a row is not in the model, so the caller re-queries
/// instead of trusting a partial removal.
pub fn remove_rows_by_id(ui: &crate::AppWindow, ids: &[i32]) -> bool {
    let model = ui.get_clips();
    let Some((indexes, fallback)) = removal_order(ids, |id| row_index_of(&model, id)) else {
        return false;
    };
    let previous_selection = selected_clip_id(ui);
    for index in indexes {
        if let Err(e) = model.remove_row(index) {
            tracing::warn!("remove_rows_by_id: remove row {index} failed: {e}");
            return false;
        }
    }
    model_changed();
    // The multi-selection is a row-index range; with the selected rows gone it
    // would map onto whatever rows shifted up into it.
    ui.invoke_reset_selection();
    restore_selection(ui, previous_selection, fallback);
    ui.invoke_dismiss_preview();
    true
}

/// Apply a bookmark change to the visible row and stamp the model generation
/// so an in-flight refresh cannot overwrite it with the pre-toggle snapshot.
pub fn set_bookmark_in_model(ui: &crate::AppWindow, id: i32, bookmarked: bool) {
    let model = ui.get_clips();
    for i in 0..model.row_count() {
        if let Some(mut data) = model.row_data(i)
            && data.id == id
        {
            data.is_bookmarked = bookmarked;
            model.set_row_data(i, data);
            model_changed();
            return;
        }
    }
}

fn row_index_of(model: &slint::ModelRc<crate::ClipData>, id: i32) -> Option<usize> {
    (0..model.row_count()).find(|&i| model.row_data(i).is_some_and(|d| d.id == id))
}

fn selected_clip_id(ui: &crate::AppWindow) -> Option<i32> {
    let index = ui.get_selected_index();
    if index < 0 {
        return None;
    }
    ui.get_clips().row_data(index as usize).map(|d| d.id)
}

fn pick_selection(previous: Option<usize>, fallback: usize, row_count: usize) -> usize {
    previous.unwrap_or_else(|| fallback.min(row_count.saturating_sub(1)))
}

/// Re-point `selected-index` at `previous`'s new row, or at `fallback` (clamped
/// to the model) when it is gone. `fallback` 0 keeps the old top-of-list
/// behaviour; a removal passes the removed row's index so the selection stays
/// where the user was instead of jumping to an off-screen first row.
fn restore_selection(ui: &crate::AppWindow, previous: Option<i32>, fallback: usize) {
    let model = ui.get_clips();
    let previous_index = previous.and_then(|id| row_index_of(&model, id));
    let index = pick_selection(previous_index, fallback, model.row_count());
    ui.set_selected_index(index as i32);
}

fn swap_rows(model: &slint::ModelRc<crate::ClipData>, a: usize, b: usize) {
    if let (Some(a_data), Some(b_data)) = (model.row_data(a), model.row_data(b)) {
        model.set_row_data(a, b_data);
        model.set_row_data(b, a_data);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        is_full_unfiltered_view, pick_selection, removal_order, result_is_current, split_page,
    };

    #[test]
    fn only_the_unfiltered_full_list_is_timestamp_ordered() {
        assert!(is_full_unfiltered_view("", "all", false));
        assert!(!is_full_unfiltered_view("foo", "all", false));
        assert!(!is_full_unfiltered_view("", "text", false));
        assert!(!is_full_unfiltered_view("", "all", true));
    }

    #[test]
    fn a_result_must_match_both_generation_and_view() {
        assert!(result_is_current(2, 2, "foo", "all", "foo", "all"));
        assert!(!result_is_current(1, 2, "foo", "all", "foo", "all"));
        assert!(!result_is_current(2, 2, "old", "all", "new", "all"));
        assert!(!result_is_current(2, 2, "foo", "all", "foo", "text"));
    }

    #[test]
    fn extra_row_marks_more_and_is_dropped() {
        let (rows, more) = split_page(vec![1, 2, 3], 2);
        assert_eq!(rows, vec![1, 2]);
        assert!(more);
        let (rows, more) = split_page(vec![1, 2], 2);
        assert_eq!(rows, vec![1, 2]);
        assert!(!more);
    }

    #[test]
    fn removal_order_is_descending_and_deduplicated() {
        let order = removal_order(&[5, 2, 5], |id| match id {
            5 => Some(4),
            2 => Some(1),
            _ => None,
        });
        assert_eq!(order, Some((vec![4, 1], 1)));
        assert_eq!(removal_order(&[], |_| Some(0)), None);
        assert_eq!(removal_order(&[9], |_| None), None);
    }

    #[test]
    fn selection_falls_back_within_model_bounds() {
        assert_eq!(pick_selection(Some(3), 0, 5), 3);
        assert_eq!(pick_selection(None, 5, 3), 2);
        assert_eq!(pick_selection(None, 0, 0), 0);
    }
}
