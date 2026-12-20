use std::sync::Arc;

use slint::ComponentHandle;

use crate::helpers;

mod content;
mod delete;
mod edit;
mod merge;
mod paste;
mod reorder;
mod toast;

pub(crate) use delete::{delete_clips_from_db, pending_delete_ids};
pub use delete::{flush_pending_delete, take_pending_delete_for_quit};
pub(crate) use edit::{
    close_preview, dismiss_hover_preview, preview_mode_changed, preview_pointer_hovered,
    preview_window_closed,
};
pub(crate) use toast::show_main_toast;

/// Handles shared by the clip actions, cloned per callback so each background
/// task owns its copies.
#[derive(Clone)]
struct ClipDeps {
    db: Arc<cliptoo_core::db::DbPool>,
    ui: slint::Weak<crate::AppWindow>,
    thumbs: std::path::PathBuf,
    favicons: std::path::PathBuf,
    suppression: Arc<crate::paste::PasteSuppressionSet>,
    tag_prefix: String,
}

impl ClipDeps {
    async fn refresh(&self, view: &helpers::ViewState) {
        helpers::refresh_clips(
            &self.db,
            &self.ui,
            &self.thumbs,
            &self.favicons,
            view,
            &self.tag_prefix,
        )
        .await;
    }

    /// Re-query the view the window shows right now. Used when the window is
    /// shown again, so changes made while it was hidden appear at once.
    fn refresh_live(&self) {
        helpers::refresh_clips_live(
            &self.db,
            &self.ui,
            &self.thumbs,
            &self.favicons,
            &self.tag_prefix,
        );
    }
}

#[allow(clippy::too_many_arguments)]
pub fn setup_clip_actions(
    ui: &crate::AppWindow,
    edit_slot: &crate::lazy_window::LazyWindow<crate::PreviewWindow>,
    db: &Arc<cliptoo_core::db::DbPool>,
    settings: &std::rc::Rc<std::cell::RefCell<cliptoo_core::Settings>>,
    dirs: &crate::app_dirs::AppDirs,
    suppression: &Arc<crate::paste::PasteSuppressionSet>,
    tag_prefix: &str,
    tray_available: &std::rc::Rc<std::cell::Cell<bool>>,
    theme_fillers: crate::theme::ThemeFillers,
) {
    let tag_prefix = tag_prefix.to_string();

    // ── Context menu: send-to app names ─────────────────────────────────
    {
        let names: Vec<slint::SharedString> = settings
            .borrow()
            .send_to_apps
            .iter()
            .map(|a| slint::SharedString::from(a.name.as_str()))
            .collect();
        let model = std::rc::Rc::new(slint::VecModel::<slint::SharedString>::from(names));
        ui.set_ctx_send_to_apps(model.into());
    }

    let deps = ClipDeps {
        db: db.clone(),
        ui: ui.as_weak(),
        thumbs: dirs.thumbnails_dir.clone(),
        favicons: dirs.favicons_dir.clone(),
        suppression: suppression.clone(),
        tag_prefix: tag_prefix.clone(),
    };

    delete::setup_handlers(ui, &deps);

    merge::setup_handlers(ui, &deps);

    // ── Window shown again: pick up what changed while it was hidden ────
    {
        let refresh_deps = deps.clone();
        ui.on_refresh_clips(move || refresh_deps.refresh_live());
    }

    // ── Toggle bookmark ──────────────────────────────────────────────────
    {
        let bm_db = db.clone();
        let bm_ui = ui.as_weak();
        ui.on_toggle_bookmark(move |id: i32, current: bool| {
            let db = bm_db.clone();
            let ui = bm_ui.clone();
            tokio::spawn(async move {
                // Only reflect a write that actually happened: flipping the row
                // on a busy/full DB leaves the icon lying until the next refresh.
                if let Err(e) = db
                    .with(|conn| {
                        cliptoo_core::db::queries::set_bookmarked(conn, id as i64, !current)
                    })
                    .await
                {
                    tracing::error!("bookmark toggle failed for clip {id}: {e}");
                    let _ = ui.upgrade_in_event_loop(|ui| {
                        let message = ui.global::<crate::Translations>().get_err_save_bookmark();
                        show_main_toast(&ui, &message, "error");
                    });
                    return;
                }
                crate::bookmark_backup::request(&db);
                let _ = ui.upgrade_in_event_loop(move |ui| {
                    helpers::set_bookmark_in_model(&ui, id, !current);
                });
            });
        });
    }

    edit::setup_handler(
        ui,
        edit_slot,
        db,
        settings,
        dirs,
        &tag_prefix,
        theme_fillers.clone(),
        &deps,
    );

    content::setup_handlers(ui, &deps, settings, tray_available);
    reorder::setup_handlers(ui, &deps, settings);

    // ── Load the next page when the list nears its end ──────────────────
    // One page in flight at a time: a wheel fling runs the list's near-end
    // check on several ticks, and two queries at the same offset would append
    // the same rows twice. `helpers::load_more_clips_live` clears the flag.
    {
        let more_pending = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let more_deps = deps.clone();
        ui.on_load_more(move || {
            if more_pending.swap(true, std::sync::atomic::Ordering::Relaxed) {
                return;
            }
            helpers::load_more_clips_live(
                &more_deps.db,
                &more_deps.ui,
                &more_deps.thumbs,
                &more_deps.favicons,
                &more_deps.tag_prefix,
                more_pending.clone(),
            );
        });
    }

    paste::setup_handlers(ui, &deps, settings, tray_available);
}
