//! Clip control: declarative capture-time rules and password-clip skipping.
//!
//! Rule syntax (one per line, blank lines and `#` comments ignored):
//! `[app](pattern)[#transform[#transform...]]`.
//! The app selector is optional; `*` also means any app. A numeric pattern
//! without transforms is a delete-after shorthand: `0` drops the clip, `N`
//! stores it and deletes it after N seconds. Patterns are literal substrings;
//! prefix with `re:` for a regular expression. Pattern rules match text
//! content and must end in `#drop` or one or more transform keys.

use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;

use cliptoo_core::transform::transform;

#[derive(Debug, Clone)]
enum RuleMatcher {
    Any,
    Regex(Regex),
}

#[derive(Debug, Clone)]
enum RuleAction {
    Drop,
    Ttl(u64),
    Transforms(Vec<String>),
}

#[derive(Debug, Clone)]
struct ClipRule {
    app: Option<String>,
    matcher: RuleMatcher,
    action: RuleAction,
    bookmark: bool,
}

#[derive(Debug, Clone, Default)]
pub struct RuleSet {
    rules: Vec<ClipRule>,
    has_app_rules: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Decision {
    pub drop: bool,
    pub ttl_secs: Option<u64>,
    /// Transformed text when a transform rule matched; None leaves content alone.
    pub content: Option<String>,
    /// Mark the stored clip as bookmarked.
    pub bookmark: bool,
}

impl RuleSet {
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut rules = Vec::new();
        for (idx, raw) in text.lines().enumerate() {
            let line_no = idx + 1;
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            rules.push(parse_rule(line, line_no)?);
        }
        Ok(Self::from_rules(rules))
    }

    /// Parse all valid lines and warn about the rest. Used when loading saved
    /// rules so one bad line cannot silently disable every other rule.
    fn parse_permissive(text: &str) -> Self {
        let mut rules = Vec::new();
        for (idx, raw) in text.lines().enumerate() {
            let line_no = idx + 1;
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            match parse_rule(line, line_no) {
                Ok(rule) => rules.push(rule),
                Err(e) => tracing::warn!("clip control rule ignored: {e}"),
            }
        }
        Self::from_rules(rules)
    }

    fn from_rules(rules: Vec<ClipRule>) -> Self {
        let has_app_rules = rules.iter().any(|r| r.app.is_some());
        Self {
            rules,
            has_app_rules,
        }
    }

    pub fn has_app_rules(&self) -> bool {
        self.has_app_rules
    }

    pub fn decide(&self, source_app: Option<&str>, content: Option<&str>) -> Decision {
        for rule in &self.rules {
            if let Some(app) = &rule.app {
                let Some(source) = source_app else {
                    // Fail closed: with app-scoped rules configured and no
                    // source attribution, dropping is safer than leaking a
                    // clip past an app exclusion.
                    return Decision {
                        drop: true,
                        ..Decision::default()
                    };
                };
                let resource = source.rsplit(['.', '-']).next().unwrap_or(source);
                if !source.eq_ignore_ascii_case(app) && !resource.eq_ignore_ascii_case(app) {
                    continue;
                }
            }
            match &rule.matcher {
                RuleMatcher::Any => {}
                RuleMatcher::Regex(re) => {
                    let Some(text) = content else {
                        continue;
                    };
                    if !re.is_match(text) {
                        continue;
                    }
                }
            }
            let mut decision = match &rule.action {
                RuleAction::Drop => Decision {
                    drop: true,
                    ..Decision::default()
                },
                RuleAction::Ttl(secs) => Decision {
                    ttl_secs: Some(*secs),
                    ..Decision::default()
                },
                RuleAction::Transforms(keys) => {
                    let mut out = content.unwrap_or_default().to_string();
                    for key in keys {
                        out = transform(&out, key);
                    }
                    Decision {
                        content: Some(out),
                        ..Decision::default()
                    }
                }
            };
            decision.bookmark = rule.bookmark;
            return decision;
        }
        Decision::default()
    }
}

fn parse_rule(line: &str, line_no: usize) -> Result<ClipRule, String> {
    let open = line
        .find('(')
        .ok_or_else(|| format!("Line {line_no}: expected '('"))?;
    let app_part = line[..open].trim();
    if app_part.split_whitespace().count() > 1 {
        return Err(format!(
            "Line {line_no}: app selector cannot contain spaces"
        ));
    }
    let app = if app_part.is_empty() || app_part == "*" {
        None
    } else {
        Some(app_part.to_ascii_lowercase())
    };
    let regex_mode = line[open + 1..].starts_with("re:");
    let close = find_closing_paren(line, open, regex_mode)
        .ok_or_else(|| format!("Line {line_no}: missing closing ')'"))?;
    let raw_pattern = &line[open + 1..close];
    if raw_pattern.is_empty() {
        return Err(format!("Line {line_no}: empty pattern"));
    }
    let suffix = line[close + 1..].trim();
    let mut transforms = Vec::new();
    let mut is_drop = false;
    let mut is_bookmark = false;
    if !suffix.is_empty() {
        let Some(chain) = suffix.strip_prefix('#') else {
            return Err(format!("Line {line_no}: expected #transform after ')'"));
        };
        for part in chain.split('#') {
            let name = part.trim();
            if name.is_empty() {
                return Err(format!("Line {line_no}: empty transform"));
            }
            if name == "drop" {
                is_drop = true;
                continue;
            }
            if name == "bookmark" {
                is_bookmark = true;
                continue;
            }
            let Some(canonical) = normalize_transform(name) else {
                return Err(format!("Line {line_no}: unknown transform '{name}'"));
            };
            transforms.push(canonical.to_string());
        }
        if transforms.is_empty() && !is_drop && !is_bookmark {
            return Err(format!("Line {line_no}: missing transform"));
        }
        if is_drop && (!transforms.is_empty() || is_bookmark) {
            return Err(format!(
                "Line {line_no}: #drop cannot be combined with transforms or #bookmark"
            ));
        }
    }

    let literal_pattern = (!regex_mode).then(|| unescape_literal(raw_pattern));
    if !is_drop && transforms.is_empty() {
        if let Some(pattern) = literal_pattern.as_deref()
            && let Ok(secs) = pattern.parse::<u64>()
        {
            let action = if secs == 0 {
                RuleAction::Drop
            } else {
                RuleAction::Ttl(secs)
            };
            return Ok(ClipRule {
                app,
                matcher: RuleMatcher::Any,
                action,
                bookmark: is_bookmark,
            });
        }
        if !is_bookmark {
            return Err(format!(
                "Line {line_no}: pattern rule needs #drop, #bookmark or a transform"
            ));
        }
    }

    let regex_pattern = match literal_pattern {
        Some(pattern) => regex::escape(&pattern),
        None => match raw_pattern.strip_prefix("re:") {
            Some("") => {
                return Err(format!("Line {line_no}: empty regular expression"));
            }
            Some(re) => re.to_string(),
            None => raw_pattern.to_string(),
        },
    };
    let regex =
        Regex::new(&regex_pattern).map_err(|e| format!("Line {line_no}: invalid regex: {e}"))?;
    let action = if is_drop {
        RuleAction::Drop
    } else {
        RuleAction::Transforms(transforms)
    };
    Ok(ClipRule {
        app,
        matcher: RuleMatcher::Regex(regex),
        action,
        bookmark: is_bookmark,
    })
}

fn find_closing_paren(s: &str, open: usize, regex_mode: bool) -> Option<usize> {
    let mut depth = 1usize;
    let mut in_class = false;
    let mut escaped = false;
    for (offset, ch) in s[open + 1..].char_indices() {
        let idx = open + 1 + offset;
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if regex_mode && in_class {
            if ch == ']' {
                in_class = false;
            }
            continue;
        }
        match ch {
            '[' if regex_mode => in_class = true,
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

/// Resolve the escapes permitted inside a literal pattern (`\(`, `\)`, `\\`)
/// so the outer rule parentheses stay unambiguous while the regex escaping
/// later matches the intended text, not the backslashes.
fn unescape_literal(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some(next @ ('(' | ')' | '\\')) => out.push(next),
            Some(next) => {
                out.push('\\');
                out.push(next);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// User-facing clip-rule transform name -> `transform.rs` implementation key.
const TRANSFORM_TABLE: &[(&str, &str)] = &[
    ("lower", "lower"),
    ("upper", "upper"),
    ("trim", "trim"),
    ("capitalize", "capitalize"),
    ("sentence", "sentence"),
    ("invert", "invert"),
    ("kebab", "kebab"),
    ("snake", "snake"),
    ("camel", "camel"),
    ("deslug", "deslug"),
    ("normalise", "lf1"),
    ("remove_lf", "remove_lf"),
    ("timestamp", "timestamp"),
];

fn normalize_transform(name: &str) -> Option<&'static str> {
    TRANSFORM_TABLE
        .iter()
        .find_map(|(key, engine)| (*key == name).then_some(*engine))
}

#[derive(Debug, Clone, Default)]
pub struct ClipControlState {
    pub rules: RuleSet,
    pub skip_passwords: bool,
}

impl ClipControlState {
    pub fn from_settings(settings: &cliptoo_core::Settings) -> Self {
        Self {
            rules: RuleSet::parse_permissive(&settings.clip_rules),
            skip_passwords: settings.skip_password_clips,
        }
    }

    pub fn set_rules(&mut self, text: &str) -> Result<(), String> {
        let rules = RuleSet::parse(text)?;
        self.rules = rules;
        Ok(())
    }
}

/// Password-manager hint MIME types (KDE/Klipper convention) mark a selection
/// as secret; password managers set these on the clipboard before any content
/// is read.
pub fn has_password_hint(mime_types: &[String]) -> bool {
    mime_types.iter().any(|mime| {
        let lower = mime.to_ascii_lowercase();
        lower == "x-kde-passwordmanagerhint" || lower == "application/x-kde-passwordmanagerhint"
    })
}

/// Conservative fallback for untagged secrets: a single-line ASCII token with
/// at least three character classes (lower, upper, digit, symbol), excluding
/// URLs, emails, paths and identifier/version tokens whose only punctuation is
/// `._-`.
pub fn looks_like_password(content: &str) -> bool {
    let s = content.trim();
    if s.len() < 10 || s.len() > 128 || !s.is_ascii() {
        return false;
    }
    if s.chars().any(char::is_whitespace) {
        return false;
    }
    if s.starts_with('/')
        || s.starts_with('~')
        || s.starts_with('.')
        || s.contains("://")
        || s.contains('@')
        || s.contains('/')
        || s.contains('\\')
    {
        return false;
    }
    let mut lower = false;
    let mut upper = false;
    let mut digit = false;
    let mut symbol = false;
    for ch in s.chars() {
        if ch.is_ascii_lowercase() {
            lower = true;
        } else if ch.is_ascii_uppercase() {
            upper = true;
        } else if ch.is_ascii_digit() {
            digit = true;
        } else if ch.is_ascii_graphic() && !matches!(ch, '.' | '_' | '-') {
            symbol = true;
        }
    }
    let classes = lower as u8 + upper as u8 + digit as u8 + symbol as u8;
    classes >= 3 && (lower || upper) && (digit || symbol)
}

pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn expiry_epoch(ttl_secs: u64) -> i64 {
    let ttl = i64::try_from(ttl_secs).unwrap_or(i64::MAX);
    unix_now().saturating_add(ttl)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_only_rule_matches_any_app_and_transforms() {
        let rules = RuleSet::parse("(plain text)#lower").unwrap();
        let d = rules.decide(Some("org.kde.konsole"), Some("A plain text clip"));
        assert!(!d.drop);
        assert_eq!(d.content.as_deref(), Some("a plain text clip"));
        assert!(rules.decide(None, Some("plain text")).content.is_some());
        assert!(rules.decide(None, Some("unrelated")).content.is_none());
    }

    #[test]
    fn app_rules_match_resource_name_and_numeric_syntax() {
        let rules = RuleSet::parse("konsole(0)\nmyapp(10)\n").unwrap();
        assert!(rules.decide(Some("org.kde.konsole"), None).drop);
        let ttl = rules.decide(Some("myapp"), None).ttl_secs;
        assert_eq!(ttl, Some(10));
        assert!(!rules.decide(Some("firefox"), None).drop);
    }

    #[test]
    fn regex_rule_does_not_match_non_text_payloads() {
        let rules = RuleSet::parse("(secret)#drop").unwrap();
        assert!(rules.decide(None, Some("secret value")).drop);
        assert!(!rules.decide(None, None).drop);
    }

    #[test]
    fn patterns_are_literal_unless_prefixed_with_re() {
        let literal = RuleSet::parse("(a+b)#drop").unwrap();
        assert!(literal.decide(None, Some("a+b")).drop);
        assert!(!literal.decide(None, Some("aaab")).drop);

        let regex = RuleSet::parse("(re:cat|dog)#drop").unwrap();
        assert!(regex.decide(None, Some("cat")).drop);
        assert!(regex.decide(None, Some("dog")).drop);
    }

    #[test]
    fn normalise_maps_to_the_lf1_transform() {
        let rules = RuleSet::parse("(x)#normalise").unwrap();
        assert_eq!(
            rules
                .decide(None, Some("x\r\n\r\n\r\ny"))
                .content
                .as_deref(),
            Some("x\n\ny")
        );
    }

    #[test]
    fn invalid_rules_report_the_line() {
        assert!(RuleSet::parse("bad line").unwrap_err().contains("Line 1"));
        assert!(
            RuleSet::parse("(foo)#unknown")
                .unwrap_err()
                .contains("unknown transform")
        );
    }

    #[test]
    fn password_mime_hint_matches_kde_names() {
        assert!(has_password_hint(&[
            "text/plain".into(),
            "x-kde-passwordManagerHint".into()
        ]));
        assert!(!has_password_hint(&["text/plain".into()]));
    }

    #[test]
    fn legend_lists_every_supported_transform() {
        let legend = include_str!("../../ui/ui/ClipRulesHelp.slint");
        for (key, _) in TRANSFORM_TABLE {
            assert!(
                legend.contains(&format!("keys: \"{key}\",")),
                "legend missing {key}"
            );
        }
        assert!(legend.contains("keys: \"bookmark\","));
        assert!(legend.contains("keys: \"drop\","));
        assert!(!legend.contains("keys: \"lf1\","));
    }

    #[test]
    fn bookmark_rule_sets_decision_bookmark() {
        let rules = RuleSet::parse("(SECRET)#lower#bookmark").unwrap();
        let d = rules.decide(None, Some("SECRET"));
        assert_eq!(d.content.as_deref(), Some("secret"));
        assert!(d.bookmark);

        let ttl = RuleSet::parse("myapp(10)#bookmark").unwrap();
        let d = ttl.decide(Some("myapp"), None);
        assert_eq!(d.ttl_secs, Some(10));
        assert!(d.bookmark);

        let plain = RuleSet::parse("(foo)#bookmark").unwrap();
        let d = plain.decide(Some("firefox"), Some("foo"));
        assert_eq!(d.content.as_deref(), Some("foo"));
        assert!(d.bookmark);
    }

    #[test]
    fn app_rules_fail_closed_when_source_app_is_unknown() {
        let rules = RuleSet::parse("konsole(0)").unwrap();
        assert!(rules.decide(None, Some("anything")).drop);
        assert!(rules.decide(None, None).drop);

        let content_only = RuleSet::parse("(SECRET)#lower").unwrap();
        assert_eq!(
            content_only.decide(None, Some("SECRET")).content.as_deref(),
            Some("secret")
        );
    }

    #[test]
    fn literal_patterns_support_escaped_parens_and_backslashes() {
        let parens = RuleSet::parse("(a\\)b)#drop").unwrap();
        assert!(parens.decide(None, Some("a)b")).drop);
        assert!(!parens.decide(None, Some("a\\)b")).drop);

        let slash = RuleSet::parse("(back\\\\slash)#drop").unwrap();
        assert!(slash.decide(None, Some("back\\slash")).drop);
    }

    #[test]
    fn permissive_parse_keeps_valid_lines_when_one_is_invalid() {
        let rules = RuleSet::parse_permissive("konsole(0)\nbad line\nfirefox(0)\n");
        assert!(rules.decide(Some("konsole"), None).drop);
        assert!(rules.decide(Some("firefox"), None).drop);
        assert!(!rules.decide(Some("vim"), None).drop);
    }

    #[test]
    fn password_heuristic_skips_versions_and_paths_but_keeps_secrets() {
        for token in [
            "v1.2.3-rc1",
            "user_name_123",
            "./build/run-v2.sh",
            "/home/me/file.txt",
        ] {
            assert!(!looks_like_password(token), "false positive: {token}");
        }
        assert!(looks_like_password("Tr0ub4dor&3"));
        assert!(looks_like_password("MyPassword123"));
    }
}
