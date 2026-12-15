/// User agent sent with every outbound HTTP request.
pub const USER_AGENT: &str = concat!("Cliptoo/", env!("CARGO_PKG_VERSION"));

/// Open a path or URL with the desktop's default handler. The child is reaped
/// on a detached thread: dropping a `Child` without `wait` leaves a zombie in a
/// process that stays up for the whole session.
pub fn try_open_with_default(target: &str) -> std::io::Result<()> {
    let mut child = std::process::Command::new("xdg-open").arg(target).spawn()?;
    let target = target.to_string();
    std::thread::spawn(move || match child.wait() {
        Ok(status) if !status.success() => {
            tracing::warn!("xdg-open {target} exited with {status}");
        }
        Err(e) => tracing::warn!("xdg-open {target}: {e}"),
        Ok(_) => {}
    });
    Ok(())
}

/// Fire-and-forget wrapper for callers that only log failures.
pub fn open_with_default(target: &str) {
    if let Err(e) = try_open_with_default(target) {
        tracing::warn!("xdg-open {target}: {e}");
    }
}
