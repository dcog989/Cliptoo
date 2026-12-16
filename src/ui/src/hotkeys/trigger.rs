//! Key/modifier parsing and translation between the settings display format
//! and the XDG Shortcuts portal trigger format.

/// Map a key token (as displayed in Settings) to the XKB keysym name the
/// portal backend (`xdg-desktop-portal-kde`'s `XdgShortcut::parse`) matches
/// via `xkb_keysym_from_name`. Letters, digits and most named keys (F5,
/// Return, …) round-trip unchanged, but ASCII punctuation the UI reports
/// literally (`+`, `-`, `=`, …) and named keys whose keysym differs from the
/// display name (`PageUp` → `Prior`, `Backspace` → `BackSpace`, `Space` →
/// `space`, …) must be translated — otherwise the key fails to parse and the
/// shortcut is registered with nothing bound.
fn to_xdg_key(key: &str) -> &str {
    match key {
        "+" => "plus",
        "-" => "minus",
        "=" => "equal",
        "/" => "slash",
        "*" => "asterisk",
        "," => "comma",
        "." => "period",
        ";" => "semicolon",
        ":" => "colon",
        "'" => "apostrophe",
        "\"" => "quotedbl",
        "`" => "grave",
        "~" => "asciitilde",
        "!" => "exclam",
        "@" => "at",
        "#" => "numbersign",
        "$" => "dollar",
        "%" => "percent",
        "^" => "asciicircum",
        "&" => "ampersand",
        "(" => "parenleft",
        ")" => "parenright",
        "_" => "underscore",
        "{" => "braceleft",
        "}" => "braceright",
        "[" => "bracketleft",
        "]" => "bracketright",
        "|" => "bar",
        "\\" => "backslash",
        "<" => "less",
        ">" => "greater",
        "?" => "question",
        " " | "Space" => "space",
        "UpArrow" => "Up",
        "DownArrow" => "Down",
        "LeftArrow" => "Left",
        "RightArrow" => "Right",
        "PageUp" => "Prior",
        "PageDown" => "Next",
        "Backtab" => "ISO_Left_Tab",
        "Backspace" => "BackSpace",
        "CapsLock" => "Caps_Lock",
        "ScrollLock" => "Scroll_Lock",
        "ShiftR" => "Shift_R",
        "ControlR" => "Control_R",
        "MetaR" => "Meta_R",
        "SysReq" => "Print",
        "Stop" => "XF86_Stop",
        "Back" => "XF86Back",
        "AltGr" => "ISO_Level3_Shift",
        _ => key,
    }
}

/// Split a hotkey into its modifier part and its key token. A trailing `+` is
/// the plus key itself, not a separator.
pub(crate) fn split_trigger(trigger: &str) -> (&str, &str) {
    match trigger.strip_suffix('+') {
        Some(before) => (before, "+"),
        None => match trigger.rsplit_once('+') {
            Some((mods, key)) => (mods, key),
            // A single token is the bare key (e.g. `F5`).
            None => ("", trigger),
        },
    }
}

/// Tokens that name a modifier rather than a key. A trigger that ends in one
/// has no key to bind: the portal accepts it, binds nothing, and reports
/// success, so the hotkey silently never fires.
const MODIFIER_NAMES: [&str; 13] = [
    "CTRL", "CONTROL", "SHIFT", "ALT", "ALTGR", "META", "SUPER", "LOGO", "WIN", "CAPS", "CAPSLOCK",
    "NUM", "NUMLOCK",
];

/// Map a modifier token to the only set the portal backend parses.
/// `ALTGR` is accepted as `ALT` because KDE reports the right Alt key (AltGr)
/// as the Alt modifier.
fn portal_modifier(token: &str) -> Option<&'static str> {
    match token.to_ascii_uppercase().as_str() {
        "CTRL" | "CONTROL" => Some("CTRL"),
        "SHIFT" => Some("SHIFT"),
        "CAPS" | "CAPSLOCK" => Some("CAPS"),
        "ALT" | "ALTGR" => Some("ALT"),
        "NUM" | "NUMLOCK" => Some("NUM"),
        "META" | "SUPER" | "LOGO" | "WIN" => Some("LOGO"),
        _ => None,
    }
}

/// True when the trigger ends in a real key and every modifier is one the
/// portal understands. `clean_hotkey_text` turns a capture with no key
/// (`Ctrl+`) into `CTRL`, and a hand-edited settings file can hold the same,
/// so this is checked before touching the portal.
pub(crate) fn has_bindable_key(trigger: &str) -> bool {
    let (mods, key) = split_trigger(trigger);
    !key.is_empty()
        && !MODIFIER_NAMES.iter().any(|m| key.eq_ignore_ascii_case(m))
        && mods
            .split('+')
            .filter(|m| !m.is_empty())
            .all(|m| portal_modifier(m).is_some())
}

/// Convert a Qt-style hotkey string (as stored in settings, e.g. `Ctrl+Alt+z`)
/// to the XDG Shortcuts spec format the portal expects (e.g. `CTRL+ALT+z`).
///
/// The portal backend (xdg-desktop-portal-kde's `XdgShortcut::parse`) matches
/// modifier names case-sensitively against `{SHIFT, CAPS, CTRL, ALT, NUM, LOGO}`,
/// so a mixed-case trigger like `Ctrl+Alt+z` fails to parse and the shortcut is
/// registered with no key bound. Normalise the modifier tokens here instead of
/// changing what the user types in the settings UI.
///
/// A `+` key collides with the `+` separator (`Ctrl++` = Ctrl + the plus key),
/// and the backend rejects a literal `++` ("empty modifier"). The key token is
/// therefore split off from the right and translated to its keysym name, so a
/// `Ctrl++` hotkey becomes `CTRL+plus`.
pub(super) fn to_xdg_trigger(trigger: &str) -> String {
    let (mods_str, key) = split_trigger(trigger);

    let mods = mods_str
        .split('+')
        .filter(|m| !m.is_empty())
        .map(|m| match portal_modifier(m) {
            Some(mapped) => mapped.to_string(),
            None => m.to_ascii_uppercase(),
        })
        .collect::<Vec<_>>();

    let mut out = mods.join("+");
    if !out.is_empty() {
        out.push('+');
    }
    out.push_str(to_xdg_key(key));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn to_xdg_trigger_normalises_modifiers() {
        assert_eq!(to_xdg_trigger("Ctrl+Alt+z"), "CTRL+ALT+z");
        assert_eq!(to_xdg_trigger("Control+Super+p"), "CTRL+LOGO+p");
        assert_eq!(to_xdg_trigger("Shift+Win+F5"), "SHIFT+LOGO+F5");
        assert_eq!(to_xdg_trigger("AltGr+Q"), "ALT+Q");
    }

    #[test]
    fn to_xdg_trigger_leaves_bare_keys_alone() {
        assert_eq!(to_xdg_trigger("F5"), "F5");
        assert_eq!(to_xdg_trigger("a"), "a");
    }

    #[test]
    fn to_xdg_trigger_translates_punctuation_keys() {
        assert_eq!(to_xdg_trigger("Ctrl++"), "CTRL+plus");
        assert_eq!(to_xdg_trigger("+"), "plus");
        assert_eq!(to_xdg_trigger("Ctrl+-"), "CTRL+minus");
        assert_eq!(to_xdg_trigger("Ctrl+="), "CTRL+equal");
        assert_eq!(to_xdg_trigger("Ctrl+."), "CTRL+period");
        assert_eq!(to_xdg_trigger("Ctrl+<"), "CTRL+less");
        assert_eq!(to_xdg_trigger("Ctrl+>"), "CTRL+greater");
        assert_eq!(to_xdg_trigger("Shift+?"), "SHIFT+question");
    }

    #[test]
    fn to_xdg_trigger_maps_named_keys_to_keysyms() {
        assert_eq!(to_xdg_trigger("Ctrl+Backspace"), "CTRL+BackSpace");
        assert_eq!(to_xdg_trigger("Ctrl+PageUp"), "CTRL+Prior");
        assert_eq!(to_xdg_trigger("Ctrl+UpArrow"), "CTRL+Up");
        assert_eq!(to_xdg_trigger("Ctrl+ScrollLock"), "CTRL+Scroll_Lock");
        assert_eq!(to_xdg_trigger("Ctrl+F12"), "CTRL+F12");
        assert_eq!(to_xdg_trigger("Ctrl+Space"), "CTRL+space");
        assert_eq!(to_xdg_trigger("Ctrl+ShiftR"), "CTRL+Shift_R");
        assert_eq!(to_xdg_trigger("Ctrl+Back"), "CTRL+XF86Back");
    }

    #[test]
    fn split_trigger_keeps_a_trailing_plus_as_the_key() {
        assert_eq!(split_trigger("Ctrl+Alt+Q"), ("Ctrl+Alt", "Q"));
        assert_eq!(split_trigger("F5"), ("", "F5"));
        assert_eq!(split_trigger("Ctrl++"), ("Ctrl+", "+"));
        assert_eq!(split_trigger("+"), ("", "+"));
    }

    #[test]
    fn has_bindable_key_rejects_bare_modifiers_and_unknown_modifiers() {
        assert!(has_bindable_key("Ctrl+Alt+Q"));
        assert!(has_bindable_key("Ctrl++"));
        assert!(has_bindable_key("F5"));
        assert!(has_bindable_key("AltGr+Q"));
        // What `clean_hotkey_text` makes of a capture with no key.
        assert!(!has_bindable_key("CTRL"));
        assert!(!has_bindable_key("Ctrl+Shift"));
        assert!(!has_bindable_key(""));
        assert!(!has_bindable_key("Hyper+Q"));
    }
}
