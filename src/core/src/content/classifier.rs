use crate::db::models::ClipType;

/// Result of running a payload through the content classification pipeline.
///
/// The caller is responsible for normalizing line endings before calling
/// `ContentProcessor::process()`.  The `content_hash` is computed from the
/// **trimmed** content that `process` returns, so suppression and DB dedup both
/// use the same hash.
pub struct ClassifiedContent {
    pub content: String,
    pub clip_type: ClipType,
    pub was_trimmed: bool,
    pub has_leading_whitespace: bool,
    pub is_multiline: bool,
    pub size_in_bytes: i64,
    pub preview_content: String,
    /// Full SHA-256 hex digest of trimmed `content` (64 chars).
    /// Used for DB `ContentHash` column (UNIQUE).
    pub content_hash: String,
}

/// Stateless content processor. Classifies incoming clipboard payloads.
///
/// `is_copied_file` tells the classifier whether the payload was copied as an
/// actual file/folder (via `text/uri-list`) or is plain text. This matters for
/// path detection: a path the user typed/copied as text is a `FilePath` clip,
/// while a file/folder copied from a file manager gets the `Folder`/`file_*`
/// classification.
///
/// Classification order (first match wins):
///   1. Whitespace trim detection
///   2. Empty / whitespace-only  → discard (returns None)
///   3. Rich text whose stripped plain text is a color → ClipType::Color
///   4. RTF detection             → ClipType::Rtf
///   5. HTML detection            → ClipType::Html
///   6. URL detection             → ClipType::Link
///   7. Color detection           → ClipType::Color
///   8. Path detection:
///      copied file → ClipType::Folder | file_*
///      plain text  → ClipType::FilePath
///   9. Code heuristic            → ClipType::CodeSnippet
///  10. Fallback                  → ClipType::Text
pub struct ContentProcessor;

impl ContentProcessor {
    /// Classify pre-normalized clipboard content.
    ///
    /// The caller must have called `normalize_line_endings()` on `raw` before
    /// passing it in.  This function trims whitespace, classifies, builds the
    /// preview, and computes `content_hash` from the **trimmed** result so that
    /// suppression and DB dedup both agree on the same hash.
    pub fn process(normalized: &str, is_copied_file: bool) -> Option<ClassifiedContent> {
        // Step 1: trim detection. Copied file paths may legally start or end
        // with whitespace; trimming one would point at a different file, so
        // keep the payload verbatim and only reject whitespace-only input.
        let (content, was_trimmed, has_leading_whitespace) = if is_copied_file {
            if normalized.trim().is_empty() {
                return None;
            }
            (normalized.to_string(), false, false)
        } else {
            let trimmed = normalized.trim();
            (
                trimmed.to_string(),
                trimmed != normalized,
                normalized.chars().next().is_some_and(char::is_whitespace),
            )
        };
        // Step 2: discard empty
        if content.is_empty() {
            return None;
        }

        // A rich rendition whose text is only a color (a swatch copied from a
        // palette) is a Color clip: the markup carries no information of its
        // own. Strip once here so the preview below can reuse the plain text.
        let rich_kind = if Self::is_rtf(&content) {
            Some(ClipType::Rtf)
        } else if Self::is_html(&content) {
            Some(ClipType::Html)
        } else {
            None
        };
        let rich_plain = rich_kind.as_ref().map(|kind| match kind {
            ClipType::Rtf => crate::content::strip_rtf(&content),
            _ => crate::content::strip_html(&content),
        });
        // Rich markup that strips to no visible text (an empty styled div, a
        // formatting-only RTF shell) is as empty as blank plain text: discard
        // it instead of storing a clip with a blank preview.
        if rich_plain
            .as_deref()
            .is_some_and(|plain| plain.trim().is_empty())
        {
            return None;
        }
        let rich_color = rich_plain
            .as_deref()
            .map(str::trim)
            .filter(|plain| crate::color::ColorParser::is_color(plain));

        // classify_path returns the decoded filesystem path alongside the type
        // so we don't have to decode/strip a second time below.
        let (clip_type, content) = if let Some(color) = rich_color {
            (ClipType::Color, color.to_string())
        } else if let Some(kind) = rich_kind {
            (kind, content)
        } else if Self::is_url(&content) {
            (ClipType::Link, content)
        } else if crate::color::ColorParser::is_color(&content) {
            (ClipType::Color, content)
        } else if is_copied_file {
            match Self::classify_path(&content) {
                Some((ft, decoded_path)) => (ft, decoded_path),
                None if Self::is_code_heuristic(&content) => (ClipType::CodeSnippet, content),
                None => (ClipType::Text, content),
            }
        } else if !Self::has_line_break(&content) && Self::is_single_path_token(&content) {
            // Text that is wholly a single file path (to a folder or file).
            // Multiline content (e.g. a code block that merely contains a
            // path) never counts — only the whole clip being a path does.
            // A `file://` scheme is stripped and percent-encoding decoded so
            // the stored path matches what `classify_path` stores for a
            // copied file: `file:///home/foo%20bar` becomes `/home/foo bar`.
            let decoded = content
                .strip_prefix("file://")
                .map(crate::content::percent_decode_path);
            (ClipType::FilePath, decoded.unwrap_or(content))
        } else if Self::is_code_heuristic(&content) {
            (ClipType::CodeSnippet, content)
        } else {
            (ClipType::Text, content)
        };

        let size_in_bytes = content.len() as i64;
        let is_multiline = Self::has_line_break(&content);
        // RTF and HTML clips preview as their stripped plain text; everything
        // else as-is. A link is stored untruncated: the row's favicon is keyed
        // by `url_cache_key(preview_content)`, so a cut URL would hash to a
        // different cache file than the fetch stored. A URL has no whitespace
        // to collapse, and the row elides it anyway.
        let preview_content = match clip_type {
            ClipType::Rtf | ClipType::Html => {
                crate::content::preview::build_preview(rich_plain.as_deref().unwrap_or_default())
            }
            ClipType::Link => content.clone(),
            _ => crate::content::preview::build_preview(&content),
        };
        let content_hash = crate::content::hash::sha256_hex(&content);

        Some(ClassifiedContent {
            content,
            clip_type,
            was_trimmed,
            has_leading_whitespace,
            is_multiline,
            size_in_bytes,
            preview_content,
            content_hash,
        })
    }

    fn is_url(s: &str) -> bool {
        // Case-insensitive scheme matching (HTTP://, Https://, ...); mailto:
        // takes a single colon and bare www. domains carry no scheme at all.
        Self::starts_with_ci(s, "http://")
            || Self::starts_with_ci(s, "https://")
            || Self::starts_with_ci(s, "ftp://")
            || Self::starts_with_ci(s, "mailto:")
            || Self::starts_with_ci(s, "www.")
    }

    /// Case-insensitive prefix match that is safe on non-ASCII content.
    fn starts_with_ci(s: &str, prefix: &str) -> bool {
        s.get(..prefix.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
    }

    /// True when `s` opens with `<tag>` (or `<tag ...>` / `<tag/>`), matched
    /// case-insensitively, without matching a longer element name.
    fn opens_tag_ci(s: &str, tag: &str) -> bool {
        let Some(rest) = s.strip_prefix('<') else {
            return false;
        };
        rest.get(..tag.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(tag))
            && rest
                .as_bytes()
                .get(tag.len())
                .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>' || *b == b'/')
    }

    /// True when `s` is an RTF document, tolerating a leading UTF-8 BOM that
    /// some Windows apps prepend to clipboard RTF.
    fn is_rtf(s: &str) -> bool {
        s.strip_prefix('\u{feff}')
            .unwrap_or(s)
            .starts_with(r"{\rtf")
    }

    /// True when `s` looks like an HTML fragment/document. Document-level
    /// markers (`<?xml` prologues, doctypes, comments such as Chrome's
    /// `<!--StartFragment-->`, `<html>`/`<head>`/`<body>`) match directly;
    /// otherwise the content must *open* with a tag and carry a matching
    /// open+close pair, so plain text with a stray `<` (e.g. "2 < 3",
    /// "<not a tag>") never counts. A leading BOM is tolerated, matching
    /// `is_rtf`.
    fn is_html(s: &str) -> bool {
        let body = s.trim_prefix('\u{feff}').trim_start();
        // SVG is markup-shaped but not HTML. Left to the HTML branch, it would
        // preview and paste as the empty result of stripping its tags.
        if crate::content::is_svg_markup(body) {
            return false;
        }
        if Self::starts_with_ci(body, "<?xml")
            || Self::starts_with_ci(body, "<!doctype")
            || Self::starts_with_ci(body, "<html")
            || Self::starts_with_ci(body, "<head")
            || Self::starts_with_ci(body, "<body")
            || Self::opens_tag_ci(body, "meta")
            || body.starts_with("<!--")
        {
            return true;
        }
        // A real HTML rendition always opens with a tag (`<div>`, `<span>`,
        // `<meta …>`, `<!--StartFragment-->`). Plain text that merely *contains*
        // tag pairs — markdown, prose quoting tags, pasted HTML source — must
        // stay text; the tag scan below would otherwise claim it.
        if !body.starts_with('<') {
            return false;
        }
        let bytes = body.as_bytes();
        let opens = bytes
            .windows(2)
            .filter(|w| w[0] == b'<' && w[1].is_ascii_alphabetic())
            .count();
        let closes = bytes
            .windows(3)
            .filter(|w| w[0] == b'<' && w[1] == b'/' && w[2].is_ascii_alphabetic())
            .count();
        opens >= 1 && closes >= 1
    }

    /// Any line break, including a lone CR and the Unicode line/paragraph
    /// separators some editors put on the clipboard. A block containing one is
    /// never a single copied path.
    fn has_line_break(s: &str) -> bool {
        s.chars()
            .any(|c| matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}'))
    }

    /// True when a single-line text clip is one path, not a whitespace-
    /// separated list of paths. A real path may contain spaces, so only extra
    /// path-*looking* tokens count against it.
    fn is_single_path_token(s: &str) -> bool {
        if !Self::looks_like_path(s) {
            return false;
        }
        let without_scheme = s.trim_prefix("file://");
        let decoded = crate::content::percent_decode_path(without_scheme);
        decoded
            .split_whitespace()
            .filter(|token| Self::looks_like_path(token))
            .count()
            <= 1
    }

    /// True when `raw` looks like a filesystem path, regardless of whether it
    /// exists on disk. `file://` prefixes and percent-encoding are handled, so
    /// both `file:///home/foo%20bar` and `/home/foo bar` count. Also accepts a
    /// newline-joined list of paths (a multi-selection `text/uri-list` payload).
    pub fn looks_like_path(raw: &str) -> bool {
        let without_scheme = raw.trim_prefix("file://");
        let decoded = crate::content::percent_decode_path(without_scheme);
        decoded.starts_with('/')
            || decoded.starts_with("~/")
            || decoded.starts_with("./")
            || decoded.starts_with("../")
            || decoded.len() >= 3
                && decoded.as_bytes()[1] == b':'
                && (decoded.as_bytes()[2] == b'\\' || decoded.as_bytes()[2] == b'/')
    }

    /// Checks whether `s` is a filesystem path (or newline-joined path list)
    /// and classifies it.
    ///
    /// Returns `Some((clip_type, decoded_paths))` on a match, where
    /// `decoded_paths` is the percent-decoded, `file://`-stripped content —
    /// ready to store as `Content`. A single existing path gets its precise
    /// type (`Folder` or a `file_*`); a single path-like path that no longer
    /// exists falls back to `FileGeneric`. A multi-path payload (a
    /// multi-selection copy) is `Folder` when every path is an existing
    /// directory, `FileImage` when every path is an existing image, otherwise
    /// `FileGeneric`, and is rejected entirely when *none* of its paths exist —
    /// a real uri-list comes from files the user just selected, while a text
    /// block that merely looks like paths does not.
    /// Missing single paths need no existence check: they become deadheads via
    /// maintenance.
    fn classify_path(s: &str) -> Option<(ClipType, String)> {
        use std::path::Path;
        if !Self::looks_like_path(s) {
            return None;
        }
        // The uri-list ingestion path already percent-decodes and strips the
        // `file://` prefix before calling `process`; only decode when the scheme
        // is still present, otherwise re-decoding would corrupt paths that
        // legitimately contain percent sequences (e.g. a file named `foo%20bar`).
        let decoded: Vec<String> = s
            .lines()
            .map(|line| match line.strip_prefix("file://") {
                Some(rest) => crate::content::percent_decode_path(rest),
                None => line.to_string(),
            })
            .collect();

        if decoded.len() == 1 {
            let path = Path::new(decoded[0].as_str());
            if path.is_dir() {
                return Some((ClipType::Folder, decoded[0].clone()));
            }
            if path.is_file() {
                let ft = crate::content::filetype::FileTypeClassifier::classify(path);
                return Some((ft, decoded[0].clone()));
            }
            // Path-like but present on disk neither as a file nor a directory
            // (deleted between the copy and the poll, or on a stale re-read).
            // Keep it a file clip so deadhead maintenance can track it, and so
            // reclassify does not downgrade a temporarily-gone path to text —
            // mirrors the multi-selection branch, which keeps missing paths
            // whenever at least one selected path still exists.
            return Some((ClipType::FileGeneric, decoded[0].clone()));
        }

        // Multi-selection copy. Reject when a line isn't path-like at all (a
        // stray non-path line shouldn't be silently classified as a file clip).
        if decoded.iter().any(|l| !Self::looks_like_path(l)) {
            return None;
        }
        // At least one path must exist. A file manager writes the uri-list from
        // the files the user just selected, so a list where none exist is text
        // that merely looks like paths (some sources re-offer such a block as
        // text/uri-list) and must stay Text instead of becoming a file clip.
        let mut any_exists = false;
        let mut all_dirs = true;
        let mut all_images = true;
        for line in &decoded {
            match std::fs::metadata(line.as_str()) {
                Ok(meta) if meta.is_dir() => {
                    any_exists = true;
                    all_images = false;
                }
                Ok(_) => {
                    any_exists = true;
                    all_dirs = false;
                    if crate::content::filetype::FileTypeClassifier::classify(Path::new(line))
                        != ClipType::FileImage
                    {
                        all_images = false;
                    }
                }
                Err(_) => {
                    all_dirs = false;
                    all_images = false;
                }
            }
        }
        if !any_exists {
            return None;
        }
        // A selection of only images keeps the image type so the list shows a
        // thumbnail; preview and thumbnail generation use the first path.
        let clip_type = if all_dirs {
            ClipType::Folder
        } else if all_images {
            ClipType::FileImage
        } else {
            ClipType::FileGeneric
        };
        Some((clip_type, decoded.join("\n")))
    }

    fn is_code_heuristic(s: &str) -> bool {
        // Coarse heuristic: multi-line content with enough structural tokens.
        // Intentionally conservative to reduce false positives on git diffs,
        // YAML, and prose.  The line minimum and score threshold are the main
        // knobs; refine per-format detection in a future pass.
        const CODE_MIN_LINES: usize = 3;
        const CODE_MIN_SCORE: usize = 2;
        // Require at least this percentage of lines to carry structural tokens.
        const CODE_SCORE_PERCENT: usize = 30;

        let line_count = s.lines().count();
        if line_count < CODE_MIN_LINES {
            return false;
        }
        let mut score: usize = 0;
        for (idx, line) in s.lines().enumerate() {
            if Self::is_code_line(line) {
                score += 1;
            }
            let processed = idx + 1;
            let best_possible = score + (line_count - processed);
            // Both thresholds met already — score only grows from here, the
            // total line count is fixed, so the outcome cannot change.
            if score >= CODE_MIN_SCORE && score * 100 >= line_count * CODE_SCORE_PERCENT {
                return true;
            }
            // Even if every remaining line scored 1, a threshold is unreachable.
            if best_possible < CODE_MIN_SCORE
                || best_possible * 100 < line_count * CODE_SCORE_PERCENT
            {
                return false;
            }
        }
        score >= CODE_MIN_SCORE && score * 100 >= line_count * CODE_SCORE_PERCENT
    }

    fn is_code_line(l: &str) -> bool {
        // Bracket tokens: hard structural evidence
        let brackets = l.contains('{') || l.contains('}');
        // Fat arrow only when followed by something (not bare YAML `key: value =>`)
        let fat_arrow = l.contains("=> ") || l.ends_with("=>");
        // Language keywords as whole words (not substrings of identifiers)
        let keyword = l.contains(" fn ")
            || l.starts_with("fn ")
            || l.contains(" def ")
            || l.starts_with("def ")
            || l.contains(" func ")
            || l.starts_with("func ")
            || l.contains(" class ")
            || l.starts_with("class ")
            || l.contains(" return ")
            || l.contains(" return;")
            || l.contains(" import ")
            || l.starts_with("import ")
            || l.contains(" pub ")
            || l.contains(" let ")
            || l.contains(" const ");
        brackets || fat_arrow || keyword
    }
}

#[cfg(test)]
mod tests {
    use super::ContentProcessor;
    use crate::db::models::ClipType;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "cliptoo_classifier_{}_{}",
            std::process::id(),
            name
        ))
    }

    #[test]
    fn single_existing_file_gets_specific_type() {
        let dir = temp_dir("single");
        let path = dir.join("sample.png");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, b"x").unwrap();
        let c = ContentProcessor::process(path.to_str().unwrap(), true).unwrap();
        assert_eq!(c.clip_type, ClipType::FileImage);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn multi_file_selection_is_generic_file() {
        let dir = temp_dir("multi");
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.txt");
        let b = dir.join("b.md");
        std::fs::write(&a, b"x").unwrap();
        std::fs::write(&b, b"x").unwrap();
        let content = format!("{}\n{}", a.display(), b.display());
        let c = ContentProcessor::process(&content, true).unwrap();
        assert_eq!(c.clip_type, ClipType::FileGeneric);
        assert!(c.is_multiline);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn multi_selection_all_images_is_file_image() {
        let dir = temp_dir("images");
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.png");
        let b = dir.join("b.webp");
        std::fs::write(&a, b"x").unwrap();
        std::fs::write(&b, b"x").unwrap();
        let content = format!("{}\n{}", a.display(), b.display());
        let c = ContentProcessor::process(&content, true).unwrap();
        assert_eq!(c.clip_type, ClipType::FileImage);
        assert!(c.is_multiline);
        // One non-image file in the selection keeps the generic type.
        let txt = dir.join("c.txt");
        std::fs::write(&txt, b"x").unwrap();
        let mixed = format!("{}\n{}", a.display(), txt.display());
        let c = ContentProcessor::process(&mixed, true).unwrap();
        assert_eq!(c.clip_type, ClipType::FileGeneric);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn multi_selection_all_dirs_is_folder() {
        let dir = temp_dir("dirs");
        let d1 = dir.join("one");
        let d2 = dir.join("two");
        std::fs::create_dir_all(&d1).unwrap();
        std::fs::create_dir_all(&d2).unwrap();
        let content = format!("{}\n{}", d1.display(), d2.display());
        let c = ContentProcessor::process(&content, true).unwrap();
        assert_eq!(c.clip_type, ClipType::Folder);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn multi_selection_missing_paths_stay_file_clips() {
        // A path that vanished is not a reason to reclassify a multi-selection
        // as text — deadhead maintenance handles the missing paths later.
        let dir = temp_dir("missing");
        let a = dir.join("a.txt");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&a, b"x").unwrap();
        let gone = dir.join("gone.png");
        let content = format!("{}\n{}", a.display(), gone.display());
        let c = ContentProcessor::process(&content, true).unwrap();
        assert_eq!(c.clip_type, ClipType::FileGeneric);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn single_missing_path_stays_file_clip() {
        // A single copied path whose file has vanished since the copy must
        // stay a file clip (FileGeneric) so deadhead maintenance can track it,
        // matching the multi-selection branch instead of degrading to text.
        let dir = temp_dir("missing_single");
        let gone = dir.join("gone.png");
        let c = ContentProcessor::process(gone.to_str().unwrap(), true).unwrap();
        assert_eq!(c.clip_type, ClipType::FileGeneric);
        assert!(!c.is_multiline);
    }

    #[test]
    fn single_non_path_text_stays_text() {
        let c = ContentProcessor::process("not a path at all", true).unwrap();
        assert_eq!(c.clip_type, ClipType::Text);
    }

    #[test]
    fn plain_single_path_text_is_file_path() {
        let c = ContentProcessor::process("/home/user/foo.txt", false).unwrap();
        assert_eq!(c.clip_type, ClipType::FilePath);
        assert_eq!(c.content, "/home/user/foo.txt");
    }

    #[test]
    fn file_uri_text_is_decoded_file_path() {
        // `file://` + percent-encoding is normalised like a copied file's
        // path, so the stored path is the real filesystem path, not the URI.
        let c = ContentProcessor::process("file:///home/user/foo%20bar.txt", false).unwrap();
        assert_eq!(c.clip_type, ClipType::FilePath);
        assert_eq!(c.content, "/home/user/foo bar.txt");
    }

    #[test]
    fn dense_code_is_code_snippet() {
        let code = "fn main() {\n    let x = 1;\n    return x;\n}";
        let c = ContentProcessor::process(code, false).unwrap();
        assert_eq!(c.clip_type, ClipType::CodeSnippet);
    }

    #[test]
    fn long_prose_without_tokens_stays_text() {
        // 40 lines of plain prose must not trip the code heuristic, exercising
        // the percent-threshold early-exit in is_code_heuristic.
        let prose = (0..40)
            .map(|i| format!("this is ordinary sentence number {i} with no brackets"))
            .collect::<Vec<_>>()
            .join("\n");
        let c = ContentProcessor::process(&prose, false).unwrap();
        assert_eq!(c.clip_type, ClipType::Text);
    }

    #[test]
    fn three_line_code_is_code_snippet() {
        // Dense short snippet satisfies the min-line + min-score thresholds.
        let code = "if (a) {\n  b();\n  c();\n}";
        let c = ContentProcessor::process(code, false).unwrap();
        assert_eq!(c.clip_type, ClipType::CodeSnippet);
    }

    #[test]
    fn rtf_without_bom_is_rtf() {
        let c = ContentProcessor::process(r"{\rtf1\ansi hello}", false).unwrap();
        assert_eq!(c.clip_type, ClipType::Rtf);
        assert_eq!(c.preview_content, "hello");
    }

    #[test]
    fn rtf_with_bom_is_rtf() {
        let c = ContentProcessor::process("\u{feff}{\\rtf1\\ansi hello}", false).unwrap();
        assert_eq!(c.clip_type, ClipType::Rtf);
        assert_eq!(c.preview_content, "hello");
    }

    #[test]
    fn color_in_rich_text_is_color() {
        // A swatch copied as rich text: the markup adds nothing, so the color
        // wins and the clip stores the plain color text.
        for (raw, color) in [
            ("<span style=\"color:#ff0000\">#ff0000</span>", "#ff0000"),
            (r"{\rtf1\ansi #00ff00}", "#00ff00"),
        ] {
            let c = ContentProcessor::process(raw, false).unwrap();
            assert_eq!(c.clip_type, ClipType::Color, "for {raw}");
            assert_eq!(c.content, color, "for {raw}");
            assert_eq!(c.preview_content, color, "for {raw}");
        }
    }

    #[test]
    fn empty_rich_markup_is_discarded() {
        for raw in [
            "<div style=\"font-family: monospace; white-space: pre;\"></div>",
            r"{\rtf1\ansi{\fonttbl{\f0\fnil Arial;}}\f0\fs24 }",
        ] {
            assert!(
                ContentProcessor::process(raw, false).is_none(),
                "must discard empty rich markup: {raw}"
            );
        }
    }

    #[test]
    fn html_fragment_is_html() {
        let c = ContentProcessor::process(
            "<div><span style=\"font-weight:bold\">hello</span></div>",
            false,
        )
        .unwrap();
        assert_eq!(c.clip_type, ClipType::Html);
        assert_eq!(c.preview_content, "hello");
    }

    #[test]
    fn html_document_markers_are_html() {
        for s in [
            "<html><head><title>t</title></head><body>hi</body></html>",
            "<!DOCTYPE html><p>hi</p>",
            "<?xml version=\"1.0\"?><html>hi</html>",
            "<!--StartFragment--><b>hi</b><!--EndFragment-->",
        ] {
            let c = ContentProcessor::process(s, false).unwrap();
            assert_eq!(c.clip_type, ClipType::Html, "for {s}");
        }
    }

    #[test]
    fn firefox_meta_prefixed_html_is_html() {
        // Firefox offers selected page text as text/html preceded by this
        // meta tag with no wrapping elements or closing tag.
        let raw =
            "<meta http-equiv=\"content-type\" content=\"text/html; charset=utf-8\">copied text";
        let c = ContentProcessor::process(raw, false).unwrap();
        assert_eq!(c.clip_type, ClipType::Html);
        assert_eq!(c.preview_content, "copied text");
    }

    #[test]
    fn tag_name_prefix_does_not_match_meta() {
        let c = ContentProcessor::process("<metadata>copied text", false).unwrap();
        assert_eq!(c.clip_type, ClipType::Text);
    }

    #[test]
    fn text_containing_tag_pairs_is_not_html() {
        // Markdown/prose that merely *quotes* HTML tags (a pasted bug report
        // with a fenced HTML snippet) is not an HTML rendition: only content
        // that opens with a tag is markup.
        let md = "## Report\n\n```html\n<!doctype html>\n<html><head><style>body{}</style></head></html>\n```\n\n<div>still prose</div>";
        let c = ContentProcessor::process(md, false).unwrap();
        assert_eq!(c.clip_type, ClipType::Text);
        assert_eq!(c.content, md);
    }

    #[test]
    fn stray_angle_brackets_stay_text() {
        for s in ["2 < 3 is true", "<not a tag>", "a < b > c"] {
            let c = ContentProcessor::process(s, false).unwrap();
            assert_eq!(c.clip_type, ClipType::Text, "for {s}");
        }
    }

    #[test]
    fn svg_markup_is_not_html() {
        // SVG has HTML's tag shape; classified as Html it would strip to an
        // empty preview/paste. It must stay a text clip with the markup intact.
        let svg = "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"24\" height=\"24\" viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"2\"><circle cx=\"12\" cy=\"12\" r=\"10\"/><path d=\"M17 12h.01\"/></svg>";
        let c = ContentProcessor::process(svg, false).unwrap();
        assert_eq!(c.clip_type, ClipType::Text);
        assert_eq!(c.content, svg);
        // The preview is truncated but keeps the opening tag the UI uses to
        // recognise an SVG source clip.
        assert!(c.preview_content.starts_with("<svg"));
    }

    #[test]
    fn svg_with_xml_prolog_is_not_html() {
        let svg = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><svg xmlns=\"http://www.w3.org/2000/svg\"></svg>";
        let c = ContentProcessor::process(svg, false).unwrap();
        assert_ne!(c.clip_type, ClipType::Html);
        assert!(c.preview_content.contains("<svg"));
    }

    #[test]
    fn plain_text_of_html_clipboard_stays_text() {
        // The text/plain rendition of an HTML clipboard must not classify as
        // Html itself; only markup does.
        let c = ContentProcessor::process("some plain copied text", false).unwrap();
        assert_eq!(c.clip_type, ClipType::Text);
    }

    #[test]
    fn urls_are_links() {
        for url in [
            "http://example.com",
            "https://example.com",
            "ftp://example.com",
            "HTTP://EXAMPLE.COM",
            "Https://example.com",
            "mailto:user@example.com",
            "MAILTO:user@example.com",
            "www.example.com",
            "WWW.EXAMPLE.COM",
        ] {
            let c = ContentProcessor::process(url, false).unwrap();
            assert_eq!(c.clip_type, ClipType::Link, "for {url}");
        }
    }

    #[test]
    fn long_link_preview_is_not_truncated() {
        // The favicon cache is keyed from `preview_content`, so a cut URL would
        // look up a different cache file than the fetch wrote.
        let url = format!("https://example.com/{}", "a".repeat(300));
        let c = ContentProcessor::process(&url, false).unwrap();
        assert_eq!(c.clip_type, ClipType::Link);
        assert_eq!(c.preview_content, c.content);
    }

    #[test]
    fn url_lookalikes_stay_text() {
        for s in [
            "example.com",
            "httpx://example.com",
            "mailto",
            "www",
            "wwwish.com",
            "not a url",
        ] {
            let c = ContentProcessor::process(s, false).unwrap();
            assert_eq!(c.clip_type, ClipType::Text, "for {s}");
        }
    }

    /// A block of paths copied as text — newline-, CR-, Unicode-separator- or
    /// space-separated — is text, never one file path.
    #[test]
    fn path_blocks_copied_as_text_stay_text() {
        for block in [
            "/home/user/a.jpg\n/home/user/b.webp",
            "/home/user/a.jpg\r/home/user/b.webp",
            "/home/user/a.jpg\u{2028}/home/user/b.webp",
            "/home/user/a.jpg /home/user/b.webp",
        ] {
            let c = ContentProcessor::process(block, false).unwrap();
            assert_eq!(c.clip_type, ClipType::Text, "for {block:?}");
        }
    }

    /// A path containing spaces is still one path; only extra path-looking
    /// tokens make the block something other than a file path.
    #[test]
    fn single_path_with_spaces_is_still_file_path() {
        let c = ContentProcessor::process("/home/user/My Documents/report.txt", false).unwrap();
        assert_eq!(c.clip_type, ClipType::FilePath);
    }

    /// A uri-list whose paths all fail to exist is not a file copy: a file
    /// manager can only select files that are there, and some sources re-offer
    /// a path-looking text block as text/uri-list.
    #[test]
    fn all_missing_uri_list_paths_fall_back_to_text() {
        let block = "/definitely/not/a/clip.jpg\n/definitely/not/a/screen.webp";
        let c = ContentProcessor::process(block, true).unwrap();
        assert_eq!(c.clip_type, ClipType::Text);
    }

    #[test]
    fn copied_path_with_trailing_space_is_preserved() {
        let dir = temp_dir("trailing_space");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("report ");
        std::fs::write(&path, b"x").unwrap();
        let raw = path.to_str().unwrap();
        let c = ContentProcessor::process(raw, true).unwrap();
        assert_eq!(c.clip_type, ClipType::FileText);
        assert_eq!(c.content, raw);
        assert!(!c.was_trimmed);
        assert!(!c.has_leading_whitespace);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unicode_line_separators_mark_multiline() {
        for s in ["a\rb", "a\u{2028}b", "a\u{2029}b"] {
            let c = ContentProcessor::process(s, false).unwrap();
            assert!(c.is_multiline, "for {s:?}");
        }
    }
}
