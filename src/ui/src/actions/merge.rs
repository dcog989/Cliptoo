use super::show_main_toast;
use slint::ComponentHandle;

use super::{ClipDeps, helpers};

/// Join the selected clips into one new clip and refresh the list. Text clips
/// are newline-joined; when every clip is a file clip the result is classified
/// as a multi-file payload (path list) instead of plain text.
pub(super) fn merge_clips(deps: ClipDeps, ids: Vec<i32>) {
    let view = helpers::current_view_state(&deps.ui);
    let count = ids.len();
    tokio::spawn(async move {
        let fetched = deps
            .db
            .with(|conn| {
                let mut parts = Vec::with_capacity(count);
                let mut all_files = true;
                for id in &ids {
                    let (content, clip_type, _hash) =
                        cliptoo_core::db::queries::get_clip_content_type_and_hash(conn, *id as i64)
                            .map_err(|e| {
                                anyhow::anyhow!("clip {id} is no longer in the database: {e}")
                            })?;
                    all_files &=
                        cliptoo_core::db::models::ClipType::parse(&clip_type).is_file_clip();
                    parts.push(content);
                }
                Ok((parts, all_files))
            })
            .await;
        let (parts, all_files) = match fetched {
            Ok(fetched) => fetched,
            Err(e) => {
                tracing::warn!("merge: {e:#}");
                let _ = deps.ui.upgrade_in_event_loop(|ui| {
                    let message = ui.global::<crate::Translations>().get_clip_gone();
                    show_main_toast(&ui, &message, "warn");
                });
                helpers::refresh_clips_live(
                    &deps.db,
                    &deps.ui,
                    &deps.thumbs,
                    &deps.favicons,
                    &deps.tag_prefix,
                );
                return;
            }
        };

        let normalized = cliptoo_core::content::normalize_line_endings(&parts.join("\n"));
        let Some(classified) =
            cliptoo_core::content::ContentProcessor::process(&normalized, all_files)
        else {
            return;
        };
        let inserted = deps
            .db
            .with(|conn| {
                cliptoo_core::db::queries::insert_or_bump(
                    conn,
                    &classified.content,
                    &classified.preview_content,
                    &classified.content_hash,
                    classified.clip_type.as_str(),
                    Some("Cliptoo"),
                    classified.was_trimmed,
                    classified.has_leading_whitespace,
                    classified.is_multiline,
                    classified.size_in_bytes,
                    all_files,
                )
            })
            .await;
        match inserted {
            Ok(_) => {
                if classified.clip_type.is_inline_text()
                    && crate::bookmark_backup::include_text_enabled()
                {
                    crate::bookmark_backup::request(&deps.db);
                }
                deps.refresh(&view).await;
                let _ = deps.ui.upgrade_in_event_loop(move |ui| {
                    let message = ui
                        .global::<crate::Translations>()
                        .invoke_merged(count as i32);
                    show_main_toast(&ui, &message, "info");
                });
            }
            Err(e) => {
                tracing::error!("merge insert failed: {e:#}");
                let _ = deps.ui.upgrade_in_event_loop(|ui| {
                    let message = ui.global::<crate::Translations>().get_err_merge();
                    show_main_toast(&ui, &message, "error");
                });
            }
        }
    });
}

use super::delete::{parse_selection_ids, selection_ids};

/// Wire the merge-selection callbacks.
pub(super) fn setup_handlers(ui: &crate::AppWindow, deps: &ClipDeps) {
    // ── Merge the multi-selection into one new clip (Ctrl+M) ────────────
    {
        let merge_deps = deps.clone();
        ui.on_merge_selection(
            move |lo: i32, hi: i32, added: slint::SharedString, removed: slint::SharedString| {
                let ids = selection_ids(&merge_deps.ui, lo, hi, &added, &removed);
                if ids.len() >= 2 {
                    merge_clips(merge_deps.clone(), ids);
                }
            },
        );
    }
    {
        let merge_ids_deps = deps.clone();
        ui.on_merge_selection_ids(move |ids: slint::SharedString| {
            let ids = parse_selection_ids(ids.as_str());
            if ids.len() >= 2 {
                merge_clips(merge_ids_deps.clone(), ids);
            }
        });
    }
}
