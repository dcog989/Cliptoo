// system_info.rs — the text behind the About window's copy button: what a bug
// report needs. Reads sysfs/procfs, and asks the GL or Vulkan driver for the
// card's name when one of those tools is installed.

/// Hardware, OS and app details, one per line. Blocking: it may run `glxinfo`,
/// so call it off the UI thread.
pub fn summary() -> String {
    let mut lines = vec![format!(
        "Cliptoo {} ({})",
        env!("CARGO_PKG_VERSION"),
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        }
    )];
    if let Ok(exe) = std::env::current_exe() {
        lines.push(format!("Install: {}", install_kind(&exe)));
    }
    // The two stacks a clipboard or hotkey bug report hinges on.
    lines.push("Clipboard: wl-clipboard-rs".to_owned());
    lines.push("Hotkeys: XDG portal (GlobalShortcuts)".to_owned());
    let os = read_trimmed("/etc/os-release")
        .and_then(|text| os_name(&text))
        .unwrap_or_else(|| "unknown".to_owned());
    lines.push(format!("OS: {os} ({})", std::env::consts::ARCH));
    if let Some(kernel) = read_trimmed("/proc/sys/kernel/osrelease") {
        lines.push(format!("Kernel: {kernel}"));
    }
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").ok();
    let session = std::env::var("XDG_SESSION_TYPE").ok();
    match (desktop, session) {
        (Some(desktop), Some(session)) => lines.push(format!("Desktop: {desktop} ({session})")),
        (Some(desktop), None) => lines.push(format!("Desktop: {desktop}")),
        (None, Some(session)) => lines.push(format!("Session: {session}")),
        (None, None) => {}
    }
    if let Some(cpu) = read_trimmed("/proc/cpuinfo").and_then(|text| cpu_name(&text)) {
        lines.push(format!("CPU: {cpu}"));
    }
    if let Some(kib) = read_trimmed("/proc/meminfo").and_then(|text| mem_total_kib(&text)) {
        lines.push(format!("Memory: {:.1} GiB", kib as f64 / 1024.0 / 1024.0));
    }
    if let Some(gpu) = graphics() {
        lines.push(format!("GPU: {gpu}"));
    }
    lines.join("\n")
}

fn read_trimmed(path: &str) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// Where Cliptoo runs from, without publishing the user's home directory.
/// shortcut: only the /usr prefix is checked; a package installed elsewhere
/// reports as a local build.
fn install_kind(exe: &std::path::Path) -> &'static str {
    if exe.starts_with("/usr/") {
        "system package"
    } else {
        "local build"
    }
}

fn os_name(os_release: &str) -> Option<String> {
    let line = os_release
        .lines()
        .find(|line| line.starts_with("PRETTY_NAME="))?;
    Some(
        line.trim_start_matches("PRETTY_NAME=")
            .trim_matches('"')
            .to_owned(),
    )
}

fn cpu_name(cpuinfo: &str) -> Option<String> {
    let line = cpuinfo
        .lines()
        .find(|line| line.starts_with("model name"))?;
    Some(line.split_once(':')?.1.trim().to_owned())
}

fn mem_total_kib(meminfo: &str) -> Option<u64> {
    let line = meminfo.lines().find(|line| line.starts_with("MemTotal:"))?;
    line.split_whitespace().nth(1)?.parse().ok()
}

/// The first DRM card: driver name and PCI id, e.g. `amdgpu 1002:744c`.
fn graphics_card() -> Option<String> {
    let entries = std::fs::read_dir("/sys/class/drm").ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        // `card0-DP-1` and friends are connectors, not devices.
        if !name.starts_with("card") || name.contains('-') {
            continue;
        }
        let Ok(uevent) = std::fs::read_to_string(entry.path().join("device/uevent")) else {
            continue;
        };
        let field = |key: &str| {
            uevent
                .lines()
                .find_map(|line| line.strip_prefix(key).map(str::to_owned))
        };
        let parts: Vec<String> = [field("DRIVER="), field("PCI_ID=")]
            .into_iter()
            .flatten()
            .collect();
        if !parts.is_empty() {
            return Some(parts.join(" ").to_lowercase());
        }
    }
    None
}

/// The card's marketing name if a driver can report it, else the sysfs
/// fallback: `pci.ids` maps one entry to several SKUs, so it is not used.
/// shortcut: the name needs glxinfo or vulkaninfo installed; without either the
/// report falls back to driver and PCI id, which still identifies the card.
fn graphics() -> Option<String> {
    // Probed once: the card cannot change mid-session, and a stuck Vulkan
    // driver must not be re-spawned by every copy.
    static NAME: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    NAME.get_or_init(|| {
        command_output("glxinfo", &["-B"])
            .and_then(|text| gl_device_name(&text))
            .or_else(|| {
                command_output("vulkaninfo", &["--summary"])
                    .and_then(|text| vulkan_device_name(&text))
            })
            .or_else(graphics_card)
    })
    .clone()
}

fn command_output(command: &str, args: &[&str]) -> Option<String> {
    let output = std::process::Command::new(command)
        .args(args)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// `    Device: AMD Radeon RX 7900 XT (radeonsi, navi31, ...) (0x744c)`.
fn gl_device_name(text: &str) -> Option<String> {
    let value = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("Device:"))?
        .trim();
    Some(value.split(" (").next()?.to_owned())
}

/// `deviceName         = AMD Radeon RX 7900 XT (RADV NAVI31)`.
fn vulkan_device_name(text: &str) -> Option<String> {
    let value = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("deviceName"))?
        .split_once('=')?
        .1
        .trim();
    Some(value.split(" (").next()?.to_owned())
}

#[cfg(test)]
mod tests {
    use super::{cpu_name, gl_device_name, mem_total_kib, os_name, vulkan_device_name};

    #[test]
    fn parses_the_pretty_os_name() {
        assert_eq!(
            os_name("NAME=\"CachyOS\"\nPRETTY_NAME=\"CachyOS Linux\"\n"),
            Some("CachyOS Linux".to_owned())
        );
        assert_eq!(os_name("NAME=\"CachyOS\"\n"), None);
    }

    #[test]
    fn parses_the_cpu_model_and_memory() {
        let cpuinfo = "processor\t: 0\nmodel name\t: AMD Ryzen 7 5800X3D\n";
        assert_eq!(cpu_name(cpuinfo).as_deref(), Some("AMD Ryzen 7 5800X3D"));
        assert_eq!(
            mem_total_kib("MemTotal:       16288612 kB\n"),
            Some(16288612)
        );
        assert_eq!(mem_total_kib("MemFree: 1 kB\n"), None);
    }

    #[test]
    fn parses_the_gpu_name_from_gl_and_vulkan() {
        let gl = "    Vendor: AMD (0x1002)\n    Device: AMD Radeon RX 7900 XT (radeonsi, navi31) (0x744c)\n";
        assert_eq!(gl_device_name(gl).as_deref(), Some("AMD Radeon RX 7900 XT"));
        let vulkan = "\tdeviceName         = AMD Radeon RX 7900 XT (RADV NAVI31)\n";
        assert_eq!(
            vulkan_device_name(vulkan).as_deref(),
            Some("AMD Radeon RX 7900 XT")
        );
        assert_eq!(gl_device_name("no device here"), None);
        assert_eq!(vulkan_device_name("apiVersion = 1.3"), None);
    }
}
