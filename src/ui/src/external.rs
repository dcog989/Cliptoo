/// User agent sent with every outbound HTTP request.
pub const USER_AGENT: &str = concat!("Cliptoo/", env!("CARGO_PKG_VERSION"));

/// Open a path or URL with the desktop's default handler. The child is reaped
/// on a detached thread: dropping a `Child` without `wait` leaves a zombie in a
/// process that stays up for the whole session.
pub fn open_with_default(target: &str) {
    match std::process::Command::new("xdg-open").arg(target).spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(e) => tracing::warn!("xdg-open {target}: {e}"),
    }
}
