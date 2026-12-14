//! External-tool integrations: Send-To launches real processes with temp-file
//! payloads. The files must outlive the launch (a cold app may take seconds to
//! open them) and are left for the runtime directory's stale sweep.

/// Poll until `path` exists (the async-spawned helper has run), failing on
/// timeout.
async fn wait_until_exists(path: &std::path::Path) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !path.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "helper {:?} never ran",
            path
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

fn write_executable(dir: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, body).unwrap();
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    std::fs::set_permissions(&path, perms).unwrap();
    path
}

/// A Send-To launch writes the clip to a temp file, passes its path to the app
/// as the first argument, and leaves the file for the app to read.
#[tokio::test]
async fn send_to_delivers_content_and_keeps_the_handoff_file() {
    let dir = std::env::temp_dir().join(format!("cliptoo_sendto_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();

    let marker = dir.join("marker.txt");
    let script = write_executable(
        &dir,
        "capture.sh",
        &format!(
            "#!/bin/sh\n{{ printf '%s\\n' \"$1\"; cat \"$1\"; }} > {}\n",
            marker.display()
        ),
    );

    cliptoo_core::send_to::send_to(script.to_str().unwrap(), "hello world")
        .await
        .unwrap();

    wait_until_exists(&marker).await;

    let output = std::fs::read_to_string(&marker).unwrap();
    let mut lines = output.lines();
    let temp_path = std::path::PathBuf::from(lines.next().unwrap());
    assert_eq!(
        lines.next(),
        Some("hello world"),
        "clip content reached the app"
    );
    assert!(
        temp_path.exists(),
        "the handoff file must survive the launch for a slow app to read it"
    );

    let _ = std::fs::remove_file(&temp_path);
    let _ = std::fs::remove_dir_all(&dir);
}
