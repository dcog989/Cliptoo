use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Prefix that marks a tag search (`##work`). Not user-configurable; background
/// refreshes with no settings handle must use the same one as the search box.
pub const DEFAULT_TAG_PREFIX: &str = "##";

/// Maximum (and default) opacity of the row action overlay, in percent.
pub const HOVER_ACTIONS_OPACITY_MAX: u32 = 100;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendToApp {
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    // Hotkeys
    pub hotkey: String,
    // User-assignable in-app action shortcuts: action id -> key trigger.
    pub shortcuts: BTreeMap<String, String>,

    // Window
    pub window_width: f64,
    pub window_height: f64,
    pub editor_window_width: f64,
    pub editor_window_height: f64,
    // Settings window size, persisted so user resizes survive restarts. A
    // height the user never adjusted follows the main window instead; the flag
    // distinguishes a real resize from heights older versions saved on close.
    pub settings_window_width: f64,
    pub settings_window_height: Option<f64>,
    pub settings_window_height_custom: bool,

    // Theming
    // accent_color is a "#RRGGBB" string; empty means "use the OS accent".
    pub accent_color: String,
    pub theme: String,

    // Typography / layout
    pub font_family: String,
    pub font_size: f64,
    pub clip_item_padding: String,
    // When true, clip-list body text is tinted by clip type. Text clips keep
    // the base list colour. See `ClipTypeMap.color-for` for the mapping.
    pub color_code_clip_types: bool,

    // Behaviour
    // Hover-preview delay in ms; 0 disables the hover preview, 1 is the
    // shortest enabled delay (shown as 0 ms in the settings slider).
    pub hover_preview_delay: u32,
    pub hover_image_preview_size: u32,
    // Per-action buttons shown in the row overlay while hovering a clip.
    // The first three preserve the old overlay; delete and open-default are
    // opt-in because an accidental click is more consequential.
    pub hover_action_preview: bool,
    pub hover_action_paste_plain: bool,
    pub hover_action_bookmark: bool,
    pub hover_action_delete: bool,
    pub hover_action_open_default: bool,
    // Opacity of the row action overlay, in percent (0–100). Hovering an
    // action icon temporarily shows the overlay at full opacity.
    pub hover_actions_opacity: u32,
    // When true, rich clips paste as stripped text and file clips paste as
    // their path text instead of offering `text/rtf`/`text/html`/`text/uri-list`.
    pub paste_as_plain_text: bool,
    // When true, remove leading and trailing whitespace from every paste.
    pub trim_whitespace_on_paste: bool,
    // When true, pasting a clip bumps it to the top of the list.
    pub paste_moves_clip_to_top: bool,
    // When true, link clips fetch and show site favicons; otherwise they show
    // the generic link icon and make no favicon requests.
    pub fetch_favicons: bool,
    // Clip control: capture-time rules, one per line:
    // [app](pattern)[#transform...]
    pub clip_rules: String,
    // When true, skip clips from password managers or that look like passwords.
    pub skip_password_clips: bool,
    // Modifier key that activates the quick-paste overlay:
    // "Right Alt" | "Left Alt" | "Control".
    pub quick_paste_modifier: String,

    // Data / retention
    pub max_clips: u32,
    pub max_age_days: u32,
    pub tag_prefix: String,
    // Folder for the automatic backup snapshot; empty disables automatic
    // backup. The folder is expected to be synced externally. The setting key
    // keeps its historical `bookmark_` name so existing config files continue
    // to load.
    pub bookmark_backup_dir: String,
    // When true, the automatic backup also includes inline text clips (plain,
    // rich, links, colours, code snippets, and text paths) in addition to
    // bookmarks.
    pub bookmark_backup_include_text: bool,
    // Stable random id per installation used in the auto-backup file name.
    // Hostnames change and can collide across machines sharing a folder.
    // Empty until first launch after upgrade; `main` generates and persists it.
    pub bookmark_backup_machine_id: String,

    // External tools
    pub send_to_apps: Vec<SendToApp>,

    // System
    pub start_with_system: bool,
    pub always_close_to_tray: bool,
    pub logging_level: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            hotkey: "Ctrl+Alt+Q".to_string(),
            shortcuts: BTreeMap::new(),
            window_width: 460.0,
            window_height: 600.0,
            editor_window_width: 520.0,
            editor_window_height: 420.0,
            settings_window_width: 560.0,
            settings_window_height: None,
            settings_window_height_custom: false,
            accent_color: String::new(),
            theme: "System".to_string(),
            // Empty means "use system monospace".
            font_family: String::new(),
            font_size: 13.0,
            clip_item_padding: "Standard".to_string(),
            color_code_clip_types: false,
            hover_preview_delay: 400,
            hover_image_preview_size: 300,
            hover_action_preview: true,
            hover_action_paste_plain: true,
            hover_action_bookmark: true,
            hover_action_delete: false,
            hover_action_open_default: false,
            hover_actions_opacity: HOVER_ACTIONS_OPACITY_MAX,
            paste_as_plain_text: false,
            trim_whitespace_on_paste: false,
            paste_moves_clip_to_top: true,
            fetch_favicons: true,
            clip_rules: String::new(),
            skip_password_clips: true,
            quick_paste_modifier: "Right Alt".to_string(),
            max_clips: 1000,
            max_age_days: 30,
            tag_prefix: DEFAULT_TAG_PREFIX.to_string(),
            bookmark_backup_dir: String::new(),
            bookmark_backup_include_text: true,
            bookmark_backup_machine_id: String::new(),
            send_to_apps: vec![],
            start_with_system: true,
            always_close_to_tray: true,
            logging_level: "Info".to_string(),
        }
    }
}

impl Settings {
    /// Generate and store the stable auto-backup machine id if it is missing.
    /// Returns true when the field changed and should be persisted.
    pub fn ensure_bookmark_backup_machine_id(&mut self) -> bool {
        if !self.bookmark_backup_machine_id.trim().is_empty() {
            return false;
        }
        self.bookmark_backup_machine_id = uuid::Uuid::new_v4().to_string();
        true
    }

    /// Map the configured `logging_level` string to a tracing `LevelFilter`.
    pub fn log_level_filter(&self) -> tracing_subscriber::filter::LevelFilter {
        match self.logging_level.to_lowercase().as_str() {
            "debug" | "trace" => tracing_subscriber::filter::LevelFilter::DEBUG,
            "info" => tracing_subscriber::filter::LevelFilter::INFO,
            "warn" | "warning" => tracing_subscriber::filter::LevelFilter::WARN,
            "error" => tracing_subscriber::filter::LevelFilter::ERROR,
            _ => tracing_subscriber::filter::LevelFilter::INFO,
        }
    }

    /// Load settings from the given path, falling back to defaults on error.
    /// Corrupted or unreadable files are renamed to a `.bak` before returning
    /// defaults, and the defaults are persisted in the file's place.
    pub fn load(path: &Path) -> Self {
        Self::load_with_warnings(path).0
    }

    /// Like [`Self::load`], but returns the warnings instead of logging them.
    /// Callers that load settings before the logger is initialised can log
    /// them once the logger exists.
    pub fn load_with_warnings(path: &Path) -> (Self, Vec<String>) {
        let mut warnings = Vec::new();
        if !path.exists() {
            let defaults = Self::default();
            let _ = defaults.save(path);
            return (defaults, warnings);
        }

        let raw = match std::fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Race between the exists() check and the read; treat as first launch.
                let defaults = Self::default();
                let _ = defaults.save(path);
                return (defaults, warnings);
            }
            Err(e) => {
                // Transient I/O error (permissions, filesystem full, etc.).
                // Move the original aside first so persisting defaults below
                // cannot overwrite a file that may still be intact.
                warnings.push(format!("settings: failed to read {path:?}: {e}"));
                let _ = std::fs::rename(path, backup_path(path));
                // Persist defaults in the file's place, like the parse-error
                // branch, so the next launch is not mistaken for a first run.
                let defaults = Self::default();
                let _ = defaults.save(path);
                return (defaults, warnings);
            }
        };

        let parsed = serde_json::from_str::<serde_json::Value>(&raw).and_then(|v| {
            serde_json::from_value::<Self>(migrate_legacy_blacklist(migrate_legacy_hover_actions(
                v,
            )))
        });
        match parsed {
            Ok(s) => (s, warnings),
            Err(e) => {
                warnings.push(format!(
                    "settings: parse error in {path:?}: {e}; renaming to .bak"
                ));
                let _ = std::fs::rename(path, backup_path(path));
                // Persist defaults in the file's place so a crash now still
                // leaves a valid settings file instead of none.
                let defaults = Self::default();
                let _ = defaults.save(path);
                (defaults, warnings)
            }
        }
    }

    /// Atomically write settings: write to .tmp then rename over live file. A
    /// failed write or rename removes the .tmp and is logged: every caller
    /// discards the error, and a silently unsaved setting looks like the app
    /// forgot it.
    pub fn save(&self, path: &Path) -> Result<()> {
        let json = serde_json::to_string_pretty(self)?;
        let tmp = path.with_extension("tmp");
        let written = std::fs::write(&tmp, &json).and_then(|()| std::fs::rename(&tmp, path));
        if let Err(e) = written {
            let _ = std::fs::remove_file(&tmp);
            tracing::warn!("settings: cannot save {:?}: {e}", path);
            return Err(e.into());
        }
        Ok(())
    }
}

/// Split the pre-checkbox `hover_action_buttons` master toggle into the five
/// per-action flags when loading an older settings file. A disabled master
/// leaves every action off; an enabled one keeps the three actions it used to
/// show. Existing per-action keys are left untouched.
fn migrate_legacy_hover_actions(mut value: serde_json::Value) -> serde_json::Value {
    const LEGACY_KEY: &str = "hover_action_buttons";
    let Some(obj) = value.as_object_mut() else {
        return value;
    };
    let Some(legacy) = obj.remove(LEGACY_KEY) else {
        return value;
    };
    let legacy = legacy.as_bool().unwrap_or(true);
    for (key, default) in [
        ("hover_action_preview", legacy),
        ("hover_action_paste_plain", legacy),
        ("hover_action_bookmark", legacy),
        ("hover_action_delete", false),
        ("hover_action_open_default", false),
    ] {
        if !obj.contains_key(key) {
            obj.insert(key.to_string(), serde_json::Value::Bool(default));
        }
    }
    value
}

/// Convert a pre-clip-control `blacklisted_apps` list into `app(0)` drop rules
/// appended to `clip_rules`. Existing `clip_rules` are preserved; duplicate
/// rules are skipped so repeated loads before the next save stay idempotent.
fn migrate_legacy_blacklist(mut value: serde_json::Value) -> serde_json::Value {
    const LEGACY_KEY: &str = "blacklisted_apps";
    let Some(obj) = value.as_object_mut() else {
        return value;
    };
    let Some(legacy) = obj.remove(LEGACY_KEY) else {
        return value;
    };
    let entries = legacy.as_array().cloned().unwrap_or_default();
    let mut rules = obj
        .get("clip_rules")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim_end()
        .to_string();
    for entry in entries {
        let Some(app) = entry.as_str().map(str::trim) else {
            continue;
        };
        if app.is_empty()
            || app
                .chars()
                .any(|c| c.is_whitespace() || matches!(c, '(' | ')' | '#'))
        {
            continue;
        }
        let rule = format!("{app}(0)");
        if rules.lines().any(|line| line.trim() == rule) {
            continue;
        }
        if !rules.is_empty() {
            rules.push('\n');
        }
        rules.push_str(&rule);
    }
    if !rules.is_empty() {
        obj.insert("clip_rules".to_string(), serde_json::Value::String(rules));
    }
    value
}

/// Fixed-name backup for a settings file that cannot be read or parsed. One
/// backup, not history: a `.bak` per corruption would accumulate in the config
/// dir forever.
fn backup_path(path: &Path) -> PathBuf {
    path.with_file_name(format!(
        "{}.bak",
        path.file_name().unwrap_or_default().to_string_lossy()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Settings files written by an older version, or missing a key, must load
    /// with the default for that field instead of failing the whole file (a
    /// parse error renames the file and resets every setting).
    #[test]
    fn missing_fields_get_defaults() {
        let mut value = serde_json::to_value(Settings::default()).unwrap();
        value.as_object_mut().unwrap().remove("theme");
        value.as_object_mut().unwrap().remove("hotkey");
        let s: Settings = serde_json::from_value(value).unwrap();
        assert_eq!(s.theme, "System");
        assert_eq!(s.hotkey, "Ctrl+Alt+Q");
    }

    /// A corrupt settings file is moved to `settings.json.bak` and defaults are
    /// persisted in its place. A second corruption overwrites that one backup,
    /// so the config dir cannot fill with stale copies.
    #[test]
    fn corrupt_settings_are_backed_up_and_defaults_persisted() {
        let dir =
            std::env::temp_dir().join(format!("cliptoo_settings_corrupt_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cliptoo.json");
        std::fs::write(&path, "{ not valid json ").unwrap();

        let (s, warnings) = Settings::load_with_warnings(&path);
        assert_eq!(s.hotkey, "Ctrl+Alt+Q");
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("parse error"));

        // The corrupt file was moved aside, and defaults written back.
        assert!(dir.join("cliptoo.json.bak").is_file());

        // Corrupting the (now valid) file again replaces the backup rather than
        // adding another one.
        std::fs::write(&path, "{ still not json ").unwrap();
        let _ = Settings::load(&path);

        let backups: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.contains(".bak"))
            .collect();
        assert_eq!(backups, ["cliptoo.json.bak"]);

        let persisted = Settings::load(&path);
        assert_eq!(persisted.hotkey, "Ctrl+Alt+Q");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An unreadable path (not a parse error) is also moved aside, and defaults
    /// are persisted in its place so the next launch is not a first run.
    #[test]
    fn unreadable_settings_are_backed_up_and_defaults_persisted() {
        let dir = std::env::temp_dir().join(format!(
            "cliptoo_settings_unreadable_{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cliptoo.json");
        // A directory at the file path makes read_to_string fail with EISDIR.
        std::fs::create_dir(&path).unwrap();

        let s = Settings::load(&path);
        assert_eq!(s.hotkey, "Ctrl+Alt+Q");
        assert!(dir.join("cliptoo.json.bak").is_dir());
        assert!(path.is_file(), "defaults must be persisted in place");
        assert_eq!(Settings::load(&path).hotkey, "Ctrl+Alt+Q");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn backup_machine_id_is_generated_once_and_stable() {
        let mut s = Settings::default();
        assert!(s.ensure_bookmark_backup_machine_id());
        let id = s.bookmark_backup_machine_id.clone();
        assert!(!id.is_empty());
        assert!(!s.ensure_bookmark_backup_machine_id());
        assert_eq!(s.bookmark_backup_machine_id, id);
    }

    #[test]
    fn save_load_round_trip() {
        let dir = std::env::temp_dir().join(format!("cliptoo_settings_rt_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cliptoo.json");

        let s = Settings {
            hotkey: "Ctrl+Shift+V".to_string(),
            max_clips: 500,
            theme: "Dark".to_string(),
            send_to_apps: vec![SendToApp {
                name: "code".to_string(),
                path: "/usr/bin/code".to_string(),
            }],
            ..Settings::default()
        };
        s.save(&path).unwrap();

        let loaded = Settings::load(&path);
        assert_eq!(loaded.hotkey, "Ctrl+Shift+V");
        assert_eq!(loaded.max_clips, 500);
        assert_eq!(loaded.theme, "Dark");
        assert_eq!(loaded.send_to_apps.len(), 1);
        assert_eq!(loaded.send_to_apps[0].path, "/usr/bin/code");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Settings files written before the newer fields existed must load with
    /// their defaults rather than 0 / empty / false.
    #[test]
    fn legacy_files_get_non_accent_defaults() {
        let mut value = serde_json::to_value(Settings::default()).unwrap();
        value
            .as_object_mut()
            .unwrap()
            .remove("paste_moves_clip_to_top");
        value
            .as_object_mut()
            .unwrap()
            .remove("quick_paste_modifier");
        value
            .as_object_mut()
            .unwrap()
            .remove("always_close_to_tray");
        value
            .as_object_mut()
            .unwrap()
            .remove("settings_window_width");
        value
            .as_object_mut()
            .unwrap()
            .remove("settings_window_height");
        value
            .as_object_mut()
            .unwrap()
            .remove("color_code_clip_types");
        for key in [
            "hover_action_preview",
            "hover_action_paste_plain",
            "hover_action_bookmark",
            "hover_action_delete",
            "hover_action_open_default",
            "hover_actions_opacity",
        ] {
            value.as_object_mut().unwrap().remove(key);
        }
        value.as_object_mut().unwrap().remove("fetch_favicons");
        value.as_object_mut().unwrap().remove("clip_rules");
        value.as_object_mut().unwrap().remove("skip_password_clips");
        let s: Settings = serde_json::from_value(value).unwrap();
        assert!(s.paste_moves_clip_to_top);
        assert!(s.fetch_favicons);
        assert!(s.clip_rules.is_empty());
        assert!(s.skip_password_clips);
        assert_eq!(s.quick_paste_modifier, "Right Alt");
        assert!(s.always_close_to_tray);
        assert!((s.settings_window_width - 560.0).abs() < f64::EPSILON);
        assert_eq!(s.settings_window_height, None);
        assert!(!s.settings_window_height_custom);
        assert!(!s.color_code_clip_types);
        assert!(s.hover_action_preview);
        assert!(s.hover_action_paste_plain);
        assert!(s.hover_action_bookmark);
        assert!(!s.hover_action_delete);
        assert!(!s.hover_action_open_default);
        assert_eq!(s.hover_actions_opacity, HOVER_ACTIONS_OPACITY_MAX);
    }

    #[test]
    fn legacy_hover_action_buttons_migrates_to_per_action_flags() {
        let off: Settings = serde_json::from_value(migrate_legacy_hover_actions(
            serde_json::json!({ "hover_action_buttons": false }),
        ))
        .unwrap();
        assert!(!off.hover_action_preview);
        assert!(!off.hover_action_paste_plain);
        assert!(!off.hover_action_bookmark);
        assert!(!off.hover_action_delete);
        assert!(!off.hover_action_open_default);

        let on: Settings = serde_json::from_value(migrate_legacy_hover_actions(
            serde_json::json!({ "hover_action_buttons": true }),
        ))
        .unwrap();
        assert!(on.hover_action_preview);
        assert!(on.hover_action_paste_plain);
        assert!(on.hover_action_bookmark);
        assert!(!on.hover_action_delete);
        assert!(!on.hover_action_open_default);
    }

    #[test]
    fn legacy_blacklisted_apps_migrate_to_drop_rules() {
        let mut value = serde_json::to_value(Settings::default()).unwrap();
        value.as_object_mut().unwrap().remove("clip_rules");
        value.as_object_mut().unwrap().insert(
            "blacklisted_apps".to_string(),
            serde_json::json!(["org.kde.konsole", "firefox", " ", "bad app"]),
        );

        let once = migrate_legacy_blacklist(value);
        let s: Settings = serde_json::from_value(once).unwrap();
        assert_eq!(s.clip_rules, "org.kde.konsole(0)\nfirefox(0)");

        // Re-loading before the next save must not duplicate the rules.
        let again = migrate_legacy_blacklist(serde_json::json!({
            "blacklisted_apps": ["org.kde.konsole", "firefox"],
            "clip_rules": "org.kde.konsole(0)\nfirefox(0)"
        }));
        assert_eq!(again["clip_rules"], "org.kde.konsole(0)\nfirefox(0)");
    }
}
