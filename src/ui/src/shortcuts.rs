//! In-app action shortcuts: action catalog, persistence, matching and the
//! Settings editor wiring. Navigation, search and quick-paste keys stay fixed
//! in the Slint key handlers.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::rc::Rc;

use slint::{ComponentHandle, SharedString};

use cliptoo_core::Settings;

/// One assignable action and its default trigger. The order is the display
/// order in Settings (grouped by prefix) and the order of the Slint model.
struct ActionDef {
    id: &'static str,
    default_trigger: &'static str,
}

const ACTIONS: &[ActionDef] = &[
    // Clip actions.
    ActionDef {
        id: "clip.toggle-bookmark",
        default_trigger: "",
    },
    ActionDef {
        id: "clip.copy",
        default_trigger: "Ctrl+C",
    },
    ActionDef {
        id: "clip.decode-qr",
        default_trigger: "",
    },
    ActionDef {
        id: "clip.delete",
        default_trigger: "Delete",
    },
    ActionDef {
        id: "clip.edit",
        default_trigger: "Ctrl+E",
    },
    ActionDef {
        id: "clip.merge",
        default_trigger: "Ctrl+M",
    },
    ActionDef {
        id: "clip.move-down",
        default_trigger: "",
    },
    ActionDef {
        id: "clip.move-bottom",
        default_trigger: "",
    },
    ActionDef {
        id: "clip.move-top",
        default_trigger: "",
    },
    ActionDef {
        id: "clip.move-up",
        default_trigger: "",
    },
    ActionDef {
        id: "clip.open-default",
        default_trigger: "",
    },
    ActionDef {
        id: "clip.paste-plain",
        default_trigger: "",
    },
    ActionDef {
        id: "clip.paste-rich",
        default_trigger: "",
    },
    ActionDef {
        id: "clip.paste",
        default_trigger: "Return",
    },
    ActionDef {
        id: "clip.preview",
        default_trigger: "",
    },
    ActionDef {
        id: "clip.select-all",
        default_trigger: "Ctrl+A",
    },
    // Format transforms.
    ActionDef {
        id: "transform.timestamp",
        default_trigger: "",
    },
    ActionDef {
        id: "transform.camel",
        default_trigger: "",
    },
    ActionDef {
        id: "transform.capitalize",
        default_trigger: "",
    },
    ActionDef {
        id: "transform.deslug",
        default_trigger: "",
    },
    ActionDef {
        id: "transform.invert",
        default_trigger: "",
    },
    ActionDef {
        id: "transform.kebab",
        default_trigger: "",
    },
    ActionDef {
        id: "transform.lower",
        default_trigger: "",
    },
    ActionDef {
        id: "transform.lf1",
        default_trigger: "",
    },
    ActionDef {
        id: "transform.remove_lf",
        default_trigger: "",
    },
    ActionDef {
        id: "transform.sentence",
        default_trigger: "",
    },
    ActionDef {
        id: "transform.snake",
        default_trigger: "",
    },
    ActionDef {
        id: "transform.trim",
        default_trigger: "",
    },
    ActionDef {
        id: "transform.upper",
        default_trigger: "",
    },
    // Window actions.
    ActionDef {
        id: "window.context-menu",
        default_trigger: "Shift+F10",
    },
    ActionDef {
        id: "window.filter-grid",
        default_trigger: "Ctrl+Shift+F",
    },
    ActionDef {
        id: "window.settings",
        default_trigger: "Ctrl+,",
    },
];

pub(crate) enum ShortcutError {
    Invalid,
    Duplicate,
    UnknownAction,
}

/// Keys that the main window owns for navigation/search and cannot be rebound.
const RESERVED_KEYS: &[&str] = &[
    "Escape",
    "Tab",
    "Backspace",
    "UpArrow",
    "DownArrow",
    "PageUp",
    "PageDown",
    "Home",
    "End",
    "Menu",
];

fn is_function_key(key: &str) -> bool {
    matches!(
        key,
        "F1" | "F2" | "F3" | "F4" | "F5" | "F6" | "F7" | "F8" | "F9" | "F10" | "F11" | "F12"
    )
}

/// Normalise a captured trigger into the canonical form used by settings and
/// by the key-event matcher. Returns `Ok("")` for an explicit clear.
fn normalize_trigger(raw: &str) -> Result<String, ()> {
    let cleaned = crate::settings::clean_hotkey_text(raw);
    if cleaned.is_empty() {
        return Ok(String::new());
    }
    if !crate::hotkeys::has_bindable_key(&cleaned) {
        return Err(());
    }

    let (mods_str, key) = crate::hotkeys::split_trigger(&cleaned);
    let mut mods: Vec<&'static str> = Vec::new();
    for token in mods_str.split('+').filter(|token| !token.is_empty()) {
        let canonical = match token.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => "Ctrl",
            "alt" | "altgr" => "Alt",
            "shift" => "Shift",
            "meta" | "super" | "logo" | "win" => "Meta",
            _ => return Err(()),
        };
        if !mods.contains(&canonical) {
            mods.push(canonical);
        }
    }

    if RESERVED_KEYS.contains(&key) {
        return Err(());
    }
    let has_non_shift_modifier = mods.iter().any(|modifier| *modifier != "Shift");
    if key.chars().count() == 1 && !has_non_shift_modifier {
        return Err(());
    }
    if mods.is_empty() && key != "Return" && key != "Delete" && !is_function_key(key) {
        return Err(());
    }

    let mut out = String::new();
    for modifier in ["Ctrl", "Alt", "Shift", "Meta"] {
        if mods.contains(&modifier) {
            if !out.is_empty() {
                out.push('+');
            }
            out.push_str(modifier);
        }
    }
    if !out.is_empty() {
        out.push('+');
    }
    out.push_str(key);
    Ok(out)
}

fn find_action(id: &str) -> Option<&'static ActionDef> {
    ACTIONS.iter().find(|action| action.id == id)
}

/// Fill defaults for new actions, drop unknown ids and clear malformed or
/// duplicate stored triggers. Returns true when the map was rewritten.
pub(crate) fn normalize_settings(settings: &mut Settings) -> bool {
    let before = settings.shortcuts.clone();
    let old = std::mem::take(&mut settings.shortcuts);
    let mut normalized = BTreeMap::new();
    let mut seen_triggers = HashSet::new();

    for action in ACTIONS {
        let value = match old.get(action.id) {
            Some(stored) if stored.trim().is_empty() => String::new(),
            Some(stored) => match normalize_trigger(stored) {
                Ok(trigger) => trigger,
                Err(()) => {
                    tracing::warn!(
                        "shortcuts: clearing invalid stored trigger '{}' for {}",
                        stored,
                        action.id
                    );
                    String::new()
                }
            },
            None => action.default_trigger.to_string(),
        };
        let value = if !value.is_empty() && !seen_triggers.insert(value.clone()) {
            tracing::warn!(
                "shortcuts: clearing duplicate stored trigger '{}' for {}",
                value,
                action.id
            );
            String::new()
        } else {
            value
        };
        normalized.insert(action.id.to_string(), value);
    }

    let changed = normalized != before;
    settings.shortcuts = normalized;
    changed
}

fn apply_change(settings: &mut Settings, action: &str, raw: &str) -> Result<(), ShortcutError> {
    if find_action(action).is_none() {
        return Err(ShortcutError::UnknownAction);
    }
    let value = normalize_trigger(raw).map_err(|()| ShortcutError::Invalid)?;
    if !value.is_empty()
        && settings
            .shortcuts
            .iter()
            .any(|(other_action, other_trigger)| {
                other_action.as_str() != action && other_trigger == &value
            })
    {
        return Err(ShortcutError::Duplicate);
    }
    settings.shortcuts.insert(action.to_string(), value);
    Ok(())
}

fn trigger_of(settings: &Settings, action: &ActionDef) -> String {
    settings
        .shortcuts
        .get(action.id)
        .cloned()
        .unwrap_or_else(|| action.default_trigger.to_string())
}

fn action_for_trigger(settings: &Settings, trigger: &str) -> String {
    if trigger.is_empty() {
        return String::new();
    }
    ACTIONS
        .iter()
        .find(|action| trigger_of(settings, action) == trigger)
        .map(|action| action.id.to_string())
        .unwrap_or_default()
}

/// Push the ordered action/trigger list into the Settings window global.
pub(crate) fn publish_settings_model(win: &crate::SettingsWindow, settings: &Settings) {
    let bindings: Vec<crate::ShortcutBinding> = ACTIONS
        .iter()
        .map(|action| crate::ShortcutBinding {
            action: action.id.into(),
            trigger: trigger_of(settings, action).into(),
        })
        .collect();
    let model = Rc::new(slint::VecModel::<crate::ShortcutBinding>::from(bindings));
    win.global::<crate::SettingsValues>()
        .set_action_shortcuts(model.into());
}

/// Wire the main window key-event lookup callback.
pub(crate) fn setup_action_handler(ui: &crate::AppWindow, settings: &Rc<RefCell<Settings>>) {
    let settings = settings.clone();
    ui.on_shortcut_action(
        move |text: SharedString, ctrl: bool, alt: bool, shift: bool, meta: bool| -> SharedString {
            let mut raw = String::new();
            if ctrl {
                raw.push_str("Ctrl+");
            }
            if alt {
                raw.push_str("Alt+");
            }
            if shift {
                raw.push_str("Shift+");
            }
            if meta {
                raw.push_str("Meta+");
            }
            raw.push_str(text.as_str());
            let Ok(trigger) = normalize_trigger(&raw) else {
                return SharedString::new();
            };
            action_for_trigger(&settings.borrow(), &trigger).into()
        },
    );
}

/// Wire the Settings page's shortcut capture callback.
pub(crate) fn setup_commit(
    settings_win: &crate::SettingsWindow,
    settings: &Rc<RefCell<Settings>>,
    settings_path: &std::path::Path,
) {
    let sw = settings_win.as_weak();
    let settings = settings.clone();
    let path = settings_path.to_path_buf();
    settings_win.on_shortcut_changed(move |action: SharedString, raw: SharedString| {
        let action = action.to_string();
        let raw = raw.to_string();
        let result = {
            let mut settings = settings.borrow_mut();
            apply_change(&mut settings, &action, &raw)
        };
        let Some(win) = sw.upgrade() else {
            return;
        };
        match result {
            Ok(()) => {
                let snapshot = settings.borrow();
                if let Err(e) = snapshot.save(&path) {
                    tracing::warn!("shortcuts: could not save settings: {e}");
                }
                publish_settings_model(&win, &snapshot);
            }
            Err(error) => {
                let translations = win.global::<crate::Translations>();
                let message = match error {
                    ShortcutError::Invalid => translations.get_err_shortcut_invalid(),
                    ShortcutError::Duplicate => translations.get_err_shortcut_duplicate(),
                    ShortcutError::UnknownAction => return,
                };
                crate::settings::show_toast_now(&win, message.as_str(), "error");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_trigger_requires_a_bindable_combination() {
        assert_eq!(
            normalize_trigger("Ctrl+Shift+u"),
            Ok("Ctrl+Shift+U".to_string())
        );
        assert_eq!(normalize_trigger("Delete"), Ok("Delete".to_string()));
        assert_eq!(normalize_trigger("\u{000a}"), Ok("Return".to_string()));
        assert!(normalize_trigger("u").is_err());
        assert!(normalize_trigger("Shift+u").is_err());
        assert!(normalize_trigger("Escape").is_err());
        assert!(normalize_trigger("Ctrl+Home").is_err());
    }

    #[test]
    fn normalize_settings_fills_defaults_and_clears_duplicates() {
        let mut settings = Settings::default();
        settings
            .shortcuts
            .insert("clip.copy".into(), "Ctrl+C".into());
        settings
            .shortcuts
            .insert("clip.delete".into(), "Ctrl+C".into());
        assert!(normalize_settings(&mut settings));
        assert_eq!(settings.shortcuts["clip.paste"], "Return");
        assert_eq!(settings.shortcuts["clip.copy"], "Ctrl+C");
        assert_eq!(settings.shortcuts["clip.delete"], "");
    }

    #[test]
    fn apply_change_rejects_duplicate_triggers() {
        let mut settings = Settings::default();
        normalize_settings(&mut settings);
        assert!(matches!(
            apply_change(&mut settings, "clip.toggle-bookmark", "Ctrl+C"),
            Err(ShortcutError::Duplicate)
        ));
        assert!(matches!(
            apply_change(&mut settings, "clip.toggle-bookmark", "b"),
            Err(ShortcutError::Invalid)
        ));
        assert!(apply_change(&mut settings, "clip.toggle-bookmark", "Ctrl+B").is_ok());
        assert_eq!(settings.shortcuts["clip.toggle-bookmark"], "Ctrl+B");
    }
}
