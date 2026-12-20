use std::path::PathBuf;
use std::sync::Arc;

use cliptoo_core::db::DbPool;
use tokio::sync::watch;

use crate::paste::PasteSuppressionSet;
use crate::source_app::ActiveWindowCache;

mod listener;
mod reader;
mod watcher;

pub use listener::run_listener;
pub use watcher::spawn_clipboard_watcher;

/// Spawn the clipboard listener as a background task. Wraps `run_listener`
/// with error logging so the entrypoint doesn't inline the tokio spawn.
#[allow(clippy::too_many_arguments)]
pub fn spawn_listener(
    db: Arc<DbPool>,
    ui: slint::Weak<crate::AppWindow>,
    thumbnails_dir: PathBuf,
    favicons_dir: PathBuf,
    images_dir: PathBuf,
    tag_prefix: String,
    suppression: Arc<PasteSuppressionSet>,
    clip_state: Arc<std::sync::Mutex<crate::clip_control::ClipControlState>>,
    preview_max_dim: Arc<std::sync::atomic::AtomicU32>,
    selection_rx: watch::Receiver<Option<String>>,
    active_window: ActiveWindowCache,
    watcher_connected: Arc<std::sync::atomic::AtomicBool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        if let Err(e) = run_listener(
            db,
            ui,
            thumbnails_dir,
            favicons_dir,
            images_dir,
            tag_prefix,
            suppression,
            clip_state,
            preview_max_dim,
            selection_rx,
            active_window,
            watcher_connected,
        )
        .await
        {
            tracing::error!("Clipboard listener error: {e}");
        }
    })
}

enum ClipboardPayload {
    Text {
        hash: String,
        content: String,
        sup_hash: u64,
    },
    Image {
        hash: String,
        data: Vec<u8>,
        mime: String,
    },
    FileUri {
        content: String,
        sup_hash: u64,
    },
}
