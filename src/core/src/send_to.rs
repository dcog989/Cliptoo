// "Send To" integration — pipe clip content to a user-defined external app.
//
// Each SendToApp entry (from Settings) has a `name` and `path`. The clip
// content is written to a temp file and the path is passed as the first
// argument, mirroring the behaviour of `code <path>` etc.
//
// The temp file is left in place for the launched app to read; the runtime
// directory's stale sweep removes it later (see `temp.rs`).

use anyhow::{Context, Result, bail};
use std::path::PathBuf;

/// Launch a user-defined external app with the clip content.
///
/// `app_path` — executable path from `Settings::send_to_apps`.
/// `content`  — full clip content (not preview).
pub async fn send_to(app_path: &str, content: &str) -> Result<()> {
    send_to_many(app_path, &[content]).await
}

/// Launch a user-defined external app with one temp file per clip, in order.
pub async fn send_to_many(app_path: &str, contents: &[&str]) -> Result<()> {
    if app_path.is_empty() {
        bail!("send_to: app_path is empty");
    }
    if contents.is_empty() {
        bail!("send_to: no clips");
    }

    let exe = PathBuf::from(app_path);
    if exe.is_file() {
        return send_to_exe(&exe, contents).await;
    }

    // Try PATH resolution as fallback (allows bare names like "code", "gedit").
    let resolved = which::which(app_path).with_context(|| {
        format!(
            "send_to: '{}' not found on PATH or as absolute path",
            app_path
        )
    })?;
    send_to_exe(&resolved, contents).await
}

async fn send_to_exe(exe: &std::path::Path, contents: &[&str]) -> Result<()> {
    let templates: Vec<String> = if contents.len() == 1 {
        vec!["cliptoo_sendto_{}.txt".to_string()]
    } else {
        (0..contents.len())
            .map(|i| format!("cliptoo_sendto_{{}}_{i}.txt"))
            .collect()
    };
    let files: Vec<(&str, &[u8])> = templates
        .iter()
        .zip(contents)
        .map(|(template, content)| (template.as_str(), content.as_bytes()))
        .collect();
    crate::temp::launch_with_temp_files(&files, |paths| {
        let mut cmd = std::process::Command::new(exe);
        cmd.args(paths);
        crate::temp::spawn_detached(&mut cmd)
            .map_err(|e| anyhow::anyhow!("spawn '{}': {e}", exe.display()))
    })
    .await
}
