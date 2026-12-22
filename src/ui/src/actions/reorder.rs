use super::{ClipDeps, helpers};

/// Reorder a clip: the DB timestamp first, then the matching in-place model
/// move (or a re-query when the view is filtered or paged). `copy_rich` is set
/// for "move to top", which also loads the clip so Ctrl+V pastes it.
pub(super) fn move_clip(
    deps: ClipDeps,
    mut view: helpers::ViewState,
    id: i32,
    how: helpers::RowMove,
    copy_rich: Option<bool>,
) {
    view.reveal_selection = true;
    let in_place = deps
        .ui
        .upgrade()
        .is_some_and(|ui| helpers::model_is_timestamp_ordered(&ui));
    tokio::spawn(async move {
        let db_ok = deps
            .db
            .with(|conn| match how {
                helpers::RowMove::Top => cliptoo_core::db::queries::bump_to_top(conn, id as i64),
                helpers::RowMove::Bottom => {
                    cliptoo_core::db::queries::bump_to_bottom(conn, id as i64)
                }
                helpers::RowMove::Up => cliptoo_core::db::queries::move_up_one(conn, id as i64),
                helpers::RowMove::Down => cliptoo_core::db::queries::move_down_one(conn, id as i64),
            })
            .await
            .is_ok();
        if db_ok {
            crate::bookmark_backup::request(&deps.db);
        }
        if let Some(rich) = copy_rich {
            // Mirrors the paste path; the hash suppression keeps the listener
            // from re-ingesting our own write.
            let result = deps
                .db
                .with(|conn| {
                    cliptoo_core::db::queries::get_clip_content_type_and_hash(conn, id as i64)
                })
                .await;
            if let Ok((content, clip_type, _hash)) = result {
                crate::paste::register_suppression(&deps.suppression, &content, &clip_type);
                if let Err(e) =
                    crate::paste::write_content_to_clipboard(&content, &clip_type, rich).await
                {
                    tracing::error!("Move-to-top clipboard write error: {e}");
                }
            }
        }
        if in_place && db_ok {
            let _ = deps.ui.upgrade_in_event_loop(move |ui| {
                helpers::apply_row_move(&ui, id, how);
            });
        } else {
            deps.refresh(&view).await;
        }
    });
}

/// Wire the reorder callbacks.
pub(super) fn setup_handlers(
    ui: &crate::AppWindow,
    deps: &ClipDeps,
    settings: &std::rc::Rc<std::cell::RefCell<cliptoo_core::Settings>>,
) {
    // ── Move to top ──────────────────────────────────────────────────────
    {
        let mtt_deps = deps.clone();
        let mtt_settings = settings.clone();
        ui.on_move_to_top(move |id: i32| {
            let deps = mtt_deps.clone();
            // Same rich/plain choice a copy or paste would make.
            let offer_rich = !mtt_settings.borrow().paste_as_plain_text;
            let view = helpers::current_view_state(&deps.ui);
            move_clip(deps, view, id, helpers::RowMove::Top, Some(offer_rich));
        });
    }

    // ── Reorder ──────────────────────────────────────────────────────────
    {
        let mtb_deps = deps.clone();
        ui.on_move_to_bottom(move |id: i32| {
            let deps = mtb_deps.clone();
            let view = helpers::current_view_state(&deps.ui);
            move_clip(deps, view, id, helpers::RowMove::Bottom, None);
        });
    }
    {
        let muo_deps = deps.clone();
        ui.on_move_up_one(move |id: i32| {
            let deps = muo_deps.clone();
            let view = helpers::current_view_state(&deps.ui);
            move_clip(deps, view, id, helpers::RowMove::Up, None);
        });
    }
    {
        let mdo_deps = deps.clone();
        ui.on_move_down_one(move |id: i32| {
            let deps = mdo_deps.clone();
            let view = helpers::current_view_state(&deps.ui);
            move_clip(deps, view, id, helpers::RowMove::Down, None);
        });
    }
}
