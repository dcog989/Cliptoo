use anyhow::{Context, Result};
use cliptoo_core::content::hash::{normalize_line_endings, sha256_u64};
use cliptoo_core::db::models::ClipType;
use evdev::uinput::VirtualDevice;
use evdev::{AttributeSet, EventType, InputEvent, KeyCode};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use wl_clipboard_rs::copy::{ClipboardType, MimeSource, MimeType, Options, Seat, Source};

/// How long a paste-suppression group stays valid after `insert`. Must exceed
/// the clipboard listener's 5 s `READ_TIMEOUT` (in `clipboard/listener.rs`)
/// plus poll margin: a hung prior clipboard owner can delay the first read of
/// our own write until that timeout fires. A later insert refreshes the
/// deadline. Matching one hash consumes the whole group, so extra time does
/// not keep a sibling rendition suppressed after our paste was seen.
const SUPPRESSION_TTL: Duration = Duration::from_secs(8);

/// How long to wait for the compositor to move keyboard focus off Cliptoo
/// before injecting Ctrl+V, and the poll step used to check it.
const FOCUS_LOSS_TIMEOUT: Duration = Duration::from_millis(500);
const FOCUS_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Extra wait after Cliptoo loses activation, before injecting Ctrl+V.
///
/// Focus moves asynchronously: our window letting go does not mean the
/// compositor has focused the window underneath yet. A key injected in that
/// gap is dropped, so the first paste silently does nothing and the next one
/// lands. This restores the margin the old fixed sleep gave every paste while
/// keeping the "don't paste into Cliptoo" check above.
const FOCUS_SETTLE: Duration = Duration::from_millis(80);

struct SuppressionGroup {
    deadline: Instant,
    hashes: Vec<u64>,
}

pub struct PasteSuppressionSet {
    inner: Mutex<Vec<SuppressionGroup>>,
}

impl PasteSuppressionSet {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Vec::new()),
        }
    }

    fn insert_group(&self, hashes: impl IntoIterator<Item = u64>) {
        let hashes: Vec<u64> = hashes.into_iter().collect();
        if hashes.is_empty() {
            return;
        }
        let mut guard = self.inner.lock().expect("PasteSuppressionSet lock");
        let now = Instant::now();
        // Expired groups would otherwise only be dropped on a later lookup;
        // the set only ever holds the last couple of pastes.
        guard.retain(|group| group.deadline > now);
        guard.push(SuppressionGroup {
            deadline: now + SUPPRESSION_TTL,
            hashes,
        });
    }

    pub fn check_and_remove(&self, hash: u64) -> bool {
        let mut guard = self.inner.lock().expect("PasteSuppressionSet lock");
        let now = Instant::now();
        guard.retain(|group| group.deadline > now);
        let Some(index) = guard.iter().position(|group| group.hashes.contains(&hash)) else {
            return false;
        };
        guard.remove(index);
        true
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn paste_content(
    content: &str,
    clip_type: &str,
    suppression: &PasteSuppressionSet,
    window: &slint::Weak<crate::AppWindow>,
    paste_as_plain_text: bool,
    trim_whitespace: bool,
    keep_window_open: bool,
) -> Result<()> {
    let content = if trim_whitespace {
        content.trim()
    } else {
        content
    };
    register_suppression(suppression, content, clip_type);

    write_content_to_clipboard(content, clip_type, !paste_as_plain_text).await?;

    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    window
        .upgrade_in_event_loop(move |ui| {
            // Focus has to leave the window before the injected Ctrl+V, or the
            // paste lands in Cliptoo. Close-to-tray hides; otherwise minimize,
            // so the window stays reachable and the hotkey re-maps it.
            if keep_window_open {
                crate::window::minimize_for_paste(&ui);
            } else {
                crate::window::hide_window(&ui);
            }
            let _ = tx.send(());
        })
        .context("hiding the window before paste")?;
    rx.await.context("window event loop closed before hiding")?;

    // Wayland moves focus asynchronously. Injecting as soon as hide() returns
    // would paste into Cliptoo's own search field under load, so wait until the
    // app reports no activation (bounded, in case focus is held elsewhere).
    let deadline = Instant::now() + FOCUS_LOSS_TIMEOUT;
    loop {
        let (tx, rx) = tokio::sync::oneshot::channel::<bool>();
        window
            .upgrade_in_event_loop(move |_| {
                let _ = tx.send(crate::drag::app_has_focus());
            })
            .context("querying app focus")?;
        if !rx
            .await
            .context("window event loop closed while waiting for focus")?
        {
            break;
        }
        if Instant::now() >= deadline {
            anyhow::bail!("Cliptoo kept keyboard focus; paste cancelled");
        }
        tokio::time::sleep(FOCUS_POLL_INTERVAL).await;
    }

    tokio::time::sleep(FOCUS_SETTLE).await;

    // Key injection sleeps between press and release; keep it off the async
    // worker it would otherwise block.
    tokio::task::spawn_blocking(simulate_ctrl_v)
        .await
        .context("input simulation task")?
        .context("input simulation")?;

    Ok(())
}

/// Mark a clip's payload as self-originated so the clipboard listener does not
/// re-ingest it as a new clip. The listener polls text/rtf and text/html
/// before text/plain, so after a rich write it re-reads the raw markup, while
/// after a plain-text write it re-reads the stripped text. Register both
/// hashes in one group so whichever payload the listener sees consumes the
/// whole paste. (For non-rich content the raw hash covers text/plain.)
pub fn register_suppression(suppression: &PasteSuppressionSet, content: &str, clip_type: &str) {
    let mut hashes = vec![sha256_u64(&normalize_line_endings(content))];
    if clip_type == "rtf" {
        let stripped = cliptoo_core::content::strip_rtf(content);
        hashes.push(sha256_u64(&normalize_line_endings(&stripped)));
    } else if clip_type == "html" {
        let stripped = cliptoo_core::content::strip_html(content);
        hashes.push(sha256_u64(&normalize_line_endings(&stripped)));
    }
    suppression.insert_group(hashes);
}

/// Write a clip's payload to the regular Wayland clipboard without pasting it.
/// `offer_rich` controls whether a rich or file clip advertises its non-text
/// rendition in addition to the `text/plain` fallback: the raw `text/rtf` /
/// `text/html` for an RTF/HTML clip, or `text/uri-list` for a file clip. When
/// false only `text/plain` is offered, so the clip pastes as text — a file clip
/// pastes its path instead of being turned into a file attachment by targets
/// that prefer `text/uri-list` (e.g. opencode, Zed).
pub async fn write_content_to_clipboard(
    content: &str,
    clip_type: &str,
    offer_rich: bool,
) -> Result<()> {
    let is_file_clip = ClipType::parse(clip_type).is_file_clip();
    let is_rtf = clip_type == "rtf";
    let is_html = clip_type == "html";
    let is_rich = is_rtf || is_html;

    // The text/plain offer is the stripped rich text for RTF/HTML clips, the
    // content itself otherwise.
    let plain_text: std::borrow::Cow<str> = if is_rtf {
        std::borrow::Cow::Owned(cliptoo_core::content::strip_rtf(content))
    } else if is_html {
        std::borrow::Cow::Owned(cliptoo_core::content::strip_html(content))
    } else {
        std::borrow::Cow::Borrowed(content)
    };

    let normalized = normalize_line_endings(&plain_text);

    let data = normalized.clone();
    // `content` is a borrowed &str and cannot move into the 'static blocking
    // closure, so pre-normalize the raw rich payload here.
    let rich_raw = if is_rich && offer_rich {
        Some(normalize_line_endings(content))
    } else {
        None
    };
    let rich_mime = if is_rtf { "text/rtf" } else { "text/html" };

    tokio::task::spawn_blocking(move || -> Result<()> {
        let mut opts = Options::new();
        opts.clipboard(ClipboardType::Regular).seat(Seat::All);
        if is_file_clip && offer_rich {
            // File write: the decoded paths as text/plain plus a text/uri-list
            // rendition. A plain paste (`offer_rich == false`) takes the
            // single-source branch below instead, offering the path as text
            // only. Plain text is listed first on purpose: wl-clipboard-rs uses
            // the first text/* source to populate the generic text aliases
            // (text/plain;charset=utf-8, UTF8_STRING, …). With the uri-list
            // first, those aliases carry `file://` URLs, and apps that request
            // the modern text/plain;charset=utf-8 type (e.g. Zed) get a URI
            // instead of the path.
            let uri_list = build_uri_list(&data);
            opts.copy_multi(vec![
                MimeSource {
                    source: Source::Bytes(data.into_bytes().into_boxed_slice()),
                    mime_type: MimeType::Text,
                },
                MimeSource {
                    source: Source::Bytes(uri_list.into_bytes().into_boxed_slice()),
                    mime_type: MimeType::Specific("text/uri-list".into()),
                },
            ])
        } else if let Some(raw) = rich_raw {
            // Rich-text write: offer the raw markup (formatted) plus the
            // stripped text/plain fallback so targets without rich support
            // still insert the text instead of nothing. Plain text is listed
            // first for the same alias reason as above — otherwise the generic
            // text aliases would carry the raw markup.
            opts.copy_multi(vec![
                MimeSource {
                    source: Source::Bytes(data.into_bytes().into_boxed_slice()),
                    mime_type: MimeType::Text,
                },
                MimeSource {
                    source: Source::Bytes(raw.into_bytes().into_boxed_slice()),
                    mime_type: MimeType::Specific(rich_mime.into()),
                },
            ])
        } else {
            opts.copy(
                Source::Bytes(data.into_bytes().into_boxed_slice()),
                MimeType::Text,
            )
        }
        .map_err(|e| anyhow::anyhow!("clipboard write: {e}"))
    })
    .await
    .context("spawn clipboard write")??;

    Ok(())
}

/// Build a `text/uri-list` payload from decoded newline-joined paths (the
/// storage format of file clips). Each path becomes a percent-encoded `file://`
/// URI on its own line; the list ends with a trailing CRLF as the freedesktop
/// clipboard spec requires.
fn build_uri_list(decoded_paths: &str) -> String {
    decoded_paths
        .lines()
        .filter_map(|p| url::Url::from_file_path(std::path::Path::new(p)).ok())
        .map(|u| u.to_string())
        .collect::<Vec<_>>()
        .join("\r\n")
        + "\r\n"
}

/// Injects Ctrl+V through a virtual uinput keyboard device.
///
/// A spawned `wtype` is not viable here: KWin does not advertise the wlr
/// virtual-keyboard protocol, so wtype can never bind. uinput is compositor-
/// agnostic and works through the device node's logind uaccess ACL. This is
/// the same mechanism ydotool uses, without an external binary.
const DEVICE_NAME: &str = "cliptoo virtual keyboard";
const VIRTUAL_DEVICE_SETTLE: Duration = Duration::from_millis(50);
const UINPUT_RETRY_DELAY: Duration = Duration::from_secs(2);
const KEY_STRESS_DELAY: Duration = Duration::from_millis(10);
const PRESSED: i32 = 1;
const RELEASED: i32 = 0;

/// Persistent uinput device, built once at startup and reused for every paste.
/// Previously a new `VirtualDevice` was created and destroyed on every paste,
/// paying the 50ms compositor hotplug settle delay each time and causing KWin
/// to see an input device appear and disappear on every single paste.
static VIRTUAL_KEYBOARD: Mutex<Option<VirtualDevice>> = Mutex::new(None);

/// Build the virtual keyboard before the first paste.
///
/// evdev buffers a device's events only for clients that already have the node
/// open, so a keyboard built inside the first paste races the compositor: until
/// libinput has opened the new node (udev settle plus the compositor's own
/// adoption, both of which lag under load) the injected Ctrl+V is dropped and
/// that paste fails silently — the next one succeeds, on the now-warm device.
/// Building it at startup leaves it adopted long before any paste can happen.
/// Failure is non-fatal: a background thread retries until the device is
/// built, and a paste before then reports an error instead of injecting into
/// a device the compositor has not adopted yet.
pub fn init_virtual_keyboard() {
    let mut guard = VIRTUAL_KEYBOARD
        .lock()
        .expect("virtual keyboard mutex poisoned");
    if guard.is_some() {
        return;
    }
    match create_virtual_keyboard() {
        Ok(device) => {
            *guard = Some(device);
            return;
        }
        Err(e) => {
            tracing::warn!("uinput keyboard not ready ({e:#}); retrying in the background");
        }
    }
    drop(guard);
    let spawned = std::thread::Builder::new()
        .name(String::from("cliptoo-uinput-retry"))
        .spawn(|| {
            loop {
                std::thread::sleep(UINPUT_RETRY_DELAY);
                let Ok(device) = create_virtual_keyboard() else {
                    continue;
                };
                let mut guard = VIRTUAL_KEYBOARD
                    .lock()
                    .expect("virtual keyboard mutex poisoned");
                if guard.is_none() {
                    *guard = Some(device);
                }
                break;
            }
        });
    if let Err(e) = spawned {
        tracing::warn!("failed to start uinput retry thread: {e}");
    }
}

fn create_virtual_keyboard() -> Result<VirtualDevice> {
    let device = VirtualDevice::builder()
        .context("open /dev/uinput")?
        .name(DEVICE_NAME)
        .with_keys(
            &[KeyCode::KEY_LEFTCTRL, KeyCode::KEY_V]
                .into_iter()
                .collect::<AttributeSet<KeyCode>>(),
        )
        .context("configure uinput keyboard capabilities")?
        .build()
        .context("create uinput keyboard device")?;

    // Let the compositor hotplug the new input device before emitting, so the
    // first keystroke is not dropped during device setup. Paid once, when the
    // device is built (at startup), since it is then reused for every paste.
    std::thread::sleep(VIRTUAL_DEVICE_SETTLE);

    Ok(device)
}

fn simulate_ctrl_v() -> Result<()> {
    let mut guard = VIRTUAL_KEYBOARD
        .lock()
        .expect("virtual keyboard mutex poisoned");
    let Some(device) = guard.as_mut() else {
        anyhow::bail!("virtual keyboard is not ready; try again");
    };

    device
        .emit(&[
            key_event(KeyCode::KEY_LEFTCTRL, PRESSED),
            key_event(KeyCode::KEY_V, PRESSED),
        ])
        .context("inject Ctrl+V key press")?;

    // Separate press from release so the target application registers a
    // distinct keydown/keyup rather than a simultaneous event.
    std::thread::sleep(KEY_STRESS_DELAY);

    device
        .emit(&[
            key_event(KeyCode::KEY_V, RELEASED),
            key_event(KeyCode::KEY_LEFTCTRL, RELEASED),
        ])
        .context("inject Ctrl+V key release")?;

    Ok(())
}

fn key_event(key: KeyCode, value: i32) -> InputEvent {
    InputEvent::new(EventType::KEY.0, key.code(), value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suppression_hash_is_consumed_once() {
        let set = PasteSuppressionSet::new();
        set.insert_group([7]);
        assert!(set.check_and_remove(7));
        assert!(!set.check_and_remove(7));
        assert!(!set.check_and_remove(8));
    }

    #[test]
    fn html_registration_consumes_both_renditions_together() {
        let raw = "<b>hello</b>";
        let stripped = cliptoo_core::content::strip_html(raw);
        let raw_hash = sha256_u64(&normalize_line_endings(raw));
        let stripped_hash = sha256_u64(&normalize_line_endings(&stripped));

        let set = PasteSuppressionSet::new();
        register_suppression(&set, raw, "html");
        assert!(set.check_and_remove(raw_hash));
        assert!(!set.check_and_remove(stripped_hash));

        let set = PasteSuppressionSet::new();
        register_suppression(&set, raw, "html");
        assert!(set.check_and_remove(stripped_hash));
        assert!(!set.check_and_remove(raw_hash));
    }

    #[test]
    fn rtf_registration_consumes_both_renditions_together() {
        let raw = r"{\rtf1 hello}";
        let stripped = cliptoo_core::content::strip_rtf(raw);
        let raw_hash = sha256_u64(&normalize_line_endings(raw));
        let stripped_hash = sha256_u64(&normalize_line_endings(&stripped));

        let set = PasteSuppressionSet::new();
        register_suppression(&set, raw, "rtf");
        assert!(set.check_and_remove(raw_hash));
        assert!(!set.check_and_remove(stripped_hash));
    }

    #[test]
    fn plain_text_registration_covers_only_the_payload() {
        let set = PasteSuppressionSet::new();
        register_suppression(&set, "hello", "text");
        assert!(set.check_and_remove(sha256_u64(&normalize_line_endings("hello"))));
    }

    #[test]
    fn uri_list_percent_encodes_paths_and_ends_with_crlf() {
        assert_eq!(
            build_uri_list("/tmp/a b\n/tmp/c"),
            "file:///tmp/a%20b\r\nfile:///tmp/c\r\n"
        );
    }

    #[test]
    fn uri_list_skips_paths_that_are_not_absolute() {
        assert_eq!(
            build_uri_list("relative/path\n/tmp/ok"),
            "file:///tmp/ok\r\n"
        );
    }
}
