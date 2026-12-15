use std::collections::HashSet;
use std::sync::OnceLock;

/// The page's `<title>`, trimmed to one line and with HTML entities decoded
/// (`Fish &amp; Chips` → `Fish & Chips`), so the popup shows page text, not
/// page source.
pub(super) fn page_title(html: &str) -> Option<String> {
    static TITLE_RE: OnceLock<Option<regex::Regex>> = OnceLock::new();
    let re = TITLE_RE.get_or_init(|| regex::Regex::new(r"(?i)<title>([^<]+)</title>").ok());
    re.as_ref()?
        .captures(html)
        .and_then(|c| c.get(1))
        .map(|m| {
            cliptoo_core::content::decode_entities(m.as_str())
                .trim()
                .to_string()
        })
        .filter(|title| !title.is_empty())
}

/// Regexes for scanning a page for its dark-mode favicon declaration. Two
/// mechanisms exist in the wild: a `<link rel="icon" media="(prefers-color-scheme:
/// dark)">` tag (what a dark browser tab would pick), and a `-dark`-suffixed
/// sibling next to a declared icon (GitHub's `data-base-href` names its icon
/// without an extension, so the suffix is appended to that). Attribute order
/// varies, so each `<link>` tag is captured whole and its attributes inspected
/// individually.
const LINK_TAG_RE: &str = r"(?is)<link\b[^>]*>";
const LINK_ATTR_RE: &str =
    r#"(?is)(?:^|\s)(rel|media|href|data-base-href)\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'=<>`]+))"#;

/// Extensions tried for a `-dark` sibling, matching the common asset naming.
const DARK_PROBE_EXTENSIONS: [&str; 3] = ["png", "webp", "svg"];

/// Extensions stripped from a declared icon href before the `-dark` suffix is
/// inserted (`favicon.svg` → `favicon-dark.svg`).
const ICON_EXTENSIONS: [&str; 8] = ["avif", "gif", "ico", "jpeg", "jpg", "png", "svg", "webp"];

/// Every declared icon costs one HTTP request. Cap the fan-out so a hostile or
/// sprawling page cannot pin one fetch task or fire dozens of requests on one
/// hover.
pub(super) const MAX_FAVICON_CANDIDATES: usize = 12;

/// Dark-variant favicon URL candidates from a already-downloaded page, as
/// `(direct, probes)`. `direct` hrefs are declared dark-mode icons; `probes`
/// are `-dark` siblings that only exist if they return 200.
type DarkFaviconCandidates = (Vec<String>, Vec<String>);

pub(super) fn find_dark_favicon_candidates(html: &str, base_url: &str) -> DarkFaviconCandidates {
    let mut direct = Vec::new();
    let mut probes = Vec::new();
    for (rel, media, href, base) in parse_link_tags(html) {
        let is_icon = rel
            .as_deref()
            .is_some_and(|r| r.split_whitespace().any(|w| w == "icon"));
        let dark_media = media.as_deref().is_some_and(|m| m.contains("dark"));
        let declared = href.as_deref().filter(|href| !href.starts_with("data:"));
        if is_icon
            && dark_media
            && let Some(url) = declared.and_then(|href| resolve_url(base_url, href))
        {
            direct.push(url);
        }
        // GitHub puts `data-base-href` on a non-icon `<link>`, so this probe
        // must not be gated on the `rel` attribute. A declared dark icon is
        // already in `direct`, so only the non-dark declarations are probed.
        let base_source = base.as_deref().filter(|href| !href.starts_with("data:"));
        let icon_source = if is_icon && !dark_media {
            declared
        } else {
            None
        };
        for source in base_source.into_iter().chain(icon_source) {
            if let Some(url) = resolve_url(base_url, source) {
                probes.extend(dark_probe_urls(&url));
            }
        }
    }
    direct.sort_unstable();
    direct.dedup();
    direct.truncate(MAX_FAVICON_CANDIDATES);
    probes.sort_unstable();
    probes.dedup();
    probes.truncate(MAX_FAVICON_CANDIDATES);
    (direct, probes)
}

/// `-dark` siblings for one icon URL: `favicon.svg` → `favicon-dark.{png,webp,svg}`.
/// Query and fragment are dropped because the sibling is a different file, and
/// a URL that already names a dark asset is left alone.
fn dark_probe_urls(url: &str) -> Vec<String> {
    let stem = icon_stem(url);
    if stem.ends_with("-dark") {
        return Vec::new();
    }
    DARK_PROBE_EXTENSIONS
        .iter()
        .map(|ext| format!("{stem}-dark.{ext}"))
        .collect()
}

/// Strip one recognised image extension from a URL's path, leaving any
/// extensionless asset name (GitHub's `.../favicon`) untouched.
fn icon_stem(url: &str) -> &str {
    let clean = url.split(['?', '#']).next().unwrap_or(url);
    let Some((stem, ext)) = clean.rsplit_once('.') else {
        return clean;
    };
    if ICON_EXTENSIONS
        .iter()
        .any(|known| ext.eq_ignore_ascii_case(known))
    {
        stem
    } else {
        clean
    }
}

/// Parse every `<link>` tag in `html` into its `(rel, media, href,
/// data-base-href)` attributes. Attribute order varies in the wild, so each tag
/// is captured whole and its attributes inspected individually. Shared by the
/// dark-variant probe and the generic site-favicon fallback.
type LinkAttrs = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

fn parse_link_tags(html: &str) -> Vec<LinkAttrs> {
    static TAG_RE: OnceLock<Option<regex::Regex>> = OnceLock::new();
    static ATTR_RE: OnceLock<Option<regex::Regex>> = OnceLock::new();
    let tag_re = TAG_RE.get_or_init(|| regex::Regex::new(LINK_TAG_RE).ok());
    let attr_re = ATTR_RE.get_or_init(|| regex::Regex::new(LINK_ATTR_RE).ok());
    let (Some(tag_re), Some(attr_re)) = (tag_re.as_ref(), attr_re.as_ref()) else {
        return Vec::new();
    };
    let mut tags = Vec::new();
    for cap in tag_re.captures_iter(html) {
        let Some(tag) = cap.get(0) else {
            continue;
        };
        let mut rel = None;
        let mut media = None;
        let mut href = None;
        let mut base = None;
        for a in attr_re.captures_iter(tag.as_str()) {
            let value = a
                .get(2)
                .or_else(|| a.get(3))
                .or_else(|| a.get(4))
                .map_or("", |m| m.as_str());
            match a[1].to_ascii_lowercase().as_str() {
                "rel" => rel = Some(value.to_ascii_lowercase()),
                "media" => media = Some(value.to_ascii_lowercase()),
                "href" => href = Some(value.to_string()),
                "data-base-href" => base = Some(value.to_string()),
                _ => {}
            }
        }
        tags.push((rel, media, href, base));
    }
    tags
}

/// Collect the site's non-dark declared icon URLs, in document order.
pub(super) fn site_favicon_hrefs(html: &str, base_url: &str) -> Vec<String> {
    let mut hrefs = Vec::new();
    let mut seen = HashSet::new();
    for (rel, media, href, _) in parse_link_tags(html) {
        let Some(rel) = rel else {
            continue;
        };
        if !rel.split_whitespace().any(|w| w == "icon") {
            continue;
        }
        // Dark-mode variants are probed separately and take priority.
        if media.as_deref().is_some_and(|m| m.contains("dark")) {
            continue;
        }
        let Some(href) = href.as_deref() else {
            continue;
        };
        if href.starts_with("data:") {
            continue;
        }
        if let Some(url) = resolve_url(base_url, href)
            && seen.insert(url.clone())
        {
            hrefs.push(url);
        }
    }
    // Keep the last declarations: they override earlier ones.
    let skip = hrefs.len().saturating_sub(MAX_FAVICON_CANDIDATES);
    hrefs.drain(..skip);
    hrefs
}

/// Resolve a (possibly relative) favicon `href` against the page's base URL.
/// RFC 3986 resolution via `url::Url::join`, so a relative icon declared by a
/// page under a path (e.g. `/page/favicon.svg`) resolves against that page,
/// while a root-relative href (`/icon.png`) resolves against the origin.
fn resolve_url(base_url: &str, href: &str) -> Option<String> {
    url::Url::parse(base_url)
        .ok()?
        .join(href)
        .ok()
        .map(|u| u.to_string())
}

/// The root icon a browser requests when a page declares none. Used when the
/// page could not be read, so its own declarations are unknown.
pub(super) fn root_favicon_url(url: &str) -> Option<String> {
    url::Url::parse(url)
        .ok()?
        .join("/favicon.ico")
        .ok()
        .map(|u| u.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_icon_links_regardless_of_attribute_order() {
        let html = r#"
            <link rel="icon" sizes="32x32" href="/favicon.ico">
            <link href="icon.png" media="(prefers-color-scheme: dark)" rel="icon">
            <link rel="shortcut icon" href="//cdn.example.com/icon.svg">
            <link data-base-href="https://github.com/foo/bar" rel="stylesheet" href="style.css">
        "#;
        let tags = parse_link_tags(html);
        assert_eq!(tags.len(), 4);
        // Default icon: rel + href captured in any order.
        assert_eq!(tags[0].0.as_deref(), Some("icon"));
        assert_eq!(tags[0].2.as_deref(), Some("/favicon.ico"));
        // Dark variant.
        assert_eq!(tags[1].1.as_deref(), Some("(prefers-color-scheme: dark)"));
        assert_eq!(tags[1].2.as_deref(), Some("icon.png"));
        // `rel` with extra keywords still counts as an icon.
        assert_eq!(tags[2].0.as_deref(), Some("shortcut icon"));
        assert_eq!(tags[2].2.as_deref(), Some("//cdn.example.com/icon.svg"));
        // Non-icon stylesheet carries the data-base-href.
        assert_eq!(tags[3].3.as_deref(), Some("https://github.com/foo/bar"));
    }

    #[test]
    fn parses_uppercase_and_unquoted_icon_links() {
        let html = r#"
            <LINK REL="icon" HREF="/upper.ico">
            <link rel=icon href=/unquoted.ico data-base-href=https://github.com/foo/bar>
        "#;
        let tags = parse_link_tags(html);
        assert_eq!(tags.len(), 2);
        assert_eq!(tags[0].0.as_deref(), Some("icon"));
        assert_eq!(tags[0].2.as_deref(), Some("/upper.ico"));
        assert_eq!(tags[1].0.as_deref(), Some("icon"));
        assert_eq!(tags[1].2.as_deref(), Some("/unquoted.ico"));
        assert_eq!(tags[1].3.as_deref(), Some("https://github.com/foo/bar"));
    }

    #[test]
    fn caps_and_dedups_favicon_candidates() {
        let mut dark_html = String::new();
        for i in 0..100 {
            dark_html.push_str(&format!(
                r#"<link rel="icon" media="(prefers-color-scheme: dark)" href="/dark{i}.svg">"#
            ));
        }
        let (direct, probes) = find_dark_favicon_candidates(&dark_html, "https://example.com/");
        assert_eq!(direct.len(), MAX_FAVICON_CANDIDATES);
        assert!(probes.is_empty());

        let mut site_html = String::new();
        for i in 0..50 {
            site_html.push_str(&format!(r#"<link rel="icon" href="/icon{i}.png">"#));
        }
        for _ in 0..50 {
            site_html.push_str(r#"<link rel="icon" href="/repeat.png">"#);
        }
        let hrefs = site_favicon_hrefs(&site_html, "https://example.com/");
        assert_eq!(hrefs.len(), MAX_FAVICON_CANDIDATES);
        let mut unique = hrefs.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), hrefs.len(), "candidates must be deduplicated");
    }

    #[test]
    fn site_favicon_collects_icon_hrefs_and_skips_dark_and_data() {
        let html = r#"
            <link rel="icon" href="data:image/svg+xml,...">
            <link rel="icon" sizes="16x16" href="/favicon-16.png">
            <link rel="icon" media="(prefers-color-scheme: dark)" href="/dark.svg">
            <link rel="icon" href="/favicon-32.png">
        "#;
        assert_eq!(
            site_favicon_hrefs(html, "https://example.com"),
            vec![
                "https://example.com/favicon-16.png".to_string(),
                "https://example.com/favicon-32.png".to_string(),
            ]
        );
    }
    #[test]
    fn resolves_relative_favicon_against_page_path_not_domain_root() {
        // Regression: a page under a path declaring `favicon.svg` used to be
        // resolved against the domain root, 404ing for GitHub Pages sites.
        assert_eq!(
            resolve_url(
                "https://dcog989.github.io/Default-fonts-per-OS/",
                "favicon.svg"
            )
            .unwrap(),
            "https://dcog989.github.io/Default-fonts-per-OS/favicon.svg"
        );
        assert_eq!(
            resolve_url(
                "https://dcog989.github.io/Goat-Color-Picker-Palette/",
                "favicon.svg"
            )
            .unwrap(),
            "https://dcog989.github.io/Goat-Color-Picker-Palette/favicon.svg"
        );
    }

    #[test]
    fn resolves_root_relative_and_absolute_hrefs() {
        assert_eq!(
            resolve_url("https://example.com/dir/page.html", "/root-icon.png").unwrap(),
            "https://example.com/root-icon.png"
        );
        assert_eq!(
            resolve_url(
                "https://example.com/dir/page.html",
                "//cdn.example.com/i.png"
            )
            .unwrap(),
            "https://cdn.example.com/i.png"
        );
        assert_eq!(
            resolve_url(
                "https://example.com/dir/page.html",
                "https://other.net/i.svg"
            )
            .unwrap(),
            "https://other.net/i.svg"
        );
        assert_eq!(
            resolve_url("https://example.com/page?x=1", "icon.png").unwrap(),
            "https://example.com/icon.png"
        );
    }

    #[test]
    fn resolves_root_favicon_for_any_page_path() {
        assert_eq!(
            root_favicon_url("https://crates.io/crates/zbus").unwrap(),
            "https://crates.io/favicon.ico"
        );
        assert_eq!(
            root_favicon_url("http://localhost:8080/a/b?c=1#d").unwrap(),
            "http://localhost:8080/favicon.ico"
        );
        assert_eq!(root_favicon_url("not a url"), None);
    }

    #[test]
    fn extracts_the_page_title() {
        assert_eq!(
            page_title("<html><head><title> Hello &amp; bye </title></head></html>"),
            Some("Hello & bye".to_string())
        );
        assert_eq!(
            page_title("<title>caf&#233;</title>"),
            Some("café".to_string())
        );
        assert_eq!(page_title("<title></title>"), None);
        assert_eq!(page_title("<p>no title</p>"), None);
    }

    #[test]
    fn probes_dark_icon_from_a_non_icon_base_href() {
        // GitHub carries `data-base-href` on a stylesheet link, not an icon one;
        // the probe must still be generated.
        let html =
            r#"<link data-base-href="https://github.com/foo/bar" rel="stylesheet" href="x.css">"#;
        let (direct, probes) = find_dark_favicon_candidates(html, "https://github.com/");
        assert!(direct.is_empty());
        assert_eq!(
            probes.first().map(String::as_str),
            Some("https://github.com/foo/bar-dark.png")
        );
    }

    #[test]
    fn probes_dark_siblings_of_declared_icons() {
        let html = r#"
            <link rel="icon" href="/favicon.png">
            <link rel="icon" href="/favicon.svg?v=2">
            <link rel="icon" href="/favicon">
            <link rel="icon" href="/icon-dark.png">
            <link rel="icon" media="(prefers-color-scheme: dark)" href="/dark.svg">
            <link rel="apple-touch-icon" href="/touch.png">
        "#;
        let (direct, probes) = find_dark_favicon_candidates(html, "https://example.com/page");
        assert_eq!(direct, vec!["https://example.com/dark.svg".to_string()]);
        assert_eq!(
            probes,
            vec![
                "https://example.com/favicon-dark.png".to_string(),
                "https://example.com/favicon-dark.svg".to_string(),
                "https://example.com/favicon-dark.webp".to_string(),
            ]
        );
    }
}
