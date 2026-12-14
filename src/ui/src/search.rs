use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use slint::ComponentHandle;

/// Quiet period before a keystroke turns into a query. Each change arms a
/// one-shot timer; only the newest generation runs, so a fast typist issues one
/// query instead of one per character.
const SEARCH_DEBOUNCE: Duration = Duration::from_millis(120);

#[derive(Default)]
struct DebounceGeneration(AtomicU64);

impl DebounceGeneration {
    fn arm(&self) -> u64 {
        self.0.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn is_current(&self, generation: u64) -> bool {
        self.0.load(Ordering::Relaxed) == generation
    }
}

/// Remove the last word and any whitespace before it, mirroring what
/// Ctrl+Backspace does in Slint's own text input. Separated so it can be
/// tested without the window.
fn without_last_word(text: &str) -> String {
    let trimmed = text.trim_end();
    let cut = unicode_segmentation::UnicodeSegmentation::unicode_word_indices(trimmed)
        .map(|(offset, _)| offset)
        .next_back()
        .unwrap_or(0);
    trimmed[..cut].trim_end().to_string()
}

/// Parse an FTS5 match-context string with the `FTS_HL_OPEN` / `FTS_HL_CLOSE`
/// sentinels into a sequence of `MatchSpan` structs for inline highlighting.
///
/// E.g. `"foo <open>bar<close> baz"` →
///   `[("foo ", false), ("bar", true), (" baz", false)]`
pub fn parse_match_spans(context: &str) -> slint::ModelRc<crate::MatchSpan> {
    use cliptoo_core::db::queries::{FTS_HL_CLOSE, FTS_HL_OPEN};

    // FTS5 snippets preserve the original newlines, but the row renders on a
    // single line. Collapse all whitespace to single spaces (matching how
    // PreviewContent is built) so multi-line clips don't split across rows.
    let normalized = context.split_whitespace().collect::<Vec<_>>().join(" ");

    let mut spans: Vec<crate::MatchSpan> = Vec::new();
    let mut rest = normalized.as_str();
    while !rest.is_empty() {
        if let Some(hl_start) = rest.find(FTS_HL_OPEN) {
            if hl_start > 0 {
                spans.push(crate::MatchSpan {
                    text: rest[..hl_start].into(),
                    is_highlight: false,
                });
            }
            let after_open = &rest[hl_start + FTS_HL_OPEN.len()..];
            if let Some(hl_end) = after_open.find(FTS_HL_CLOSE) {
                spans.push(crate::MatchSpan {
                    text: after_open[..hl_end].into(),
                    is_highlight: true,
                });
                rest = &after_open[hl_end + FTS_HL_CLOSE.len()..];
            } else {
                // Unclosed opening sentinel — treat remainder as plain
                spans.push(crate::MatchSpan {
                    text: after_open.into(),
                    is_highlight: false,
                });
                break;
            }
        } else {
            spans.push(crate::MatchSpan {
                text: rest.into(),
                is_highlight: false,
            });
            break;
        }
    }
    slint::ModelRc::from(std::rc::Rc::new(slint::VecModel::from(spans)))
}

pub fn setup_search(
    ui: &crate::AppWindow,
    db: &Arc<cliptoo_core::db::DbPool>,
    dirs: &crate::app_dirs::AppDirs,
    tag_prefix: &str,
) {
    let search_db = db.clone();
    let search_ui = ui.as_weak();
    let search_td = dirs.thumbnails_dir.clone();
    let search_fd = dirs.favicons_dir.clone();
    let tag_prefix = tag_prefix.to_string();
    let search_generation = Arc::new(DebounceGeneration::default());
    ui.on_search_changed(move |query| {
        let db = search_db.clone();
        let ui = search_ui.clone();
        let td = search_td.clone();
        let fd = search_fd.clone();
        // Match highlighting in ClipItem only applies while a query is active.
        let current_filter = search_ui
            .upgrade()
            .map(|u| {
                u.set_is_searching(!query.is_empty());
                // Jump back to #1: the result set is about to change, and
                // leaving the list scrolled would hide the first matches.
                u.invoke_scroll_to_top();
                u.get_active_filter().to_string()
            })
            .unwrap_or_default();
        let pfx = tag_prefix.clone();
        let view = crate::helpers::ViewState {
            query: query.to_string(),
            filter: current_filter,
            loaded_rows: 0,
            reset_selection: true,
            reveal_selection: false,
        };
        // A newer keystroke invalidates this timer's work.
        let generation = search_generation.arm();
        let generation_cell = search_generation.clone();
        slint::Timer::single_shot(SEARCH_DEBOUNCE, move || {
            if !generation_cell.is_current(generation) {
                return;
            }
            tokio::spawn(async move {
                crate::helpers::refresh_clips(&db, &ui, &td, &fd, &view, &pfx).await;
            });
        });
    });

    let backspace_ui = ui.as_weak();
    ui.on_search_backspace(move || delete_search_text(&backspace_ui, without_last_grapheme));

    // Ctrl+Backspace from the app-level FocusScope (when the LineEdit isn't
    // focused). Deletes the trailing word, mirroring Slint's own LineEdit
    // word-boundary logic (prev_word_boundary via unicode_word_indices).
    let word_backspace_ui = ui.as_weak();
    ui.on_search_word_backspace(move || delete_search_text(&word_backspace_ui, without_last_word));
}

/// Remove the last item from the search text, then re-run the search. Shared by
/// Backspace and Ctrl+Backspace so both update the list the same way.
fn delete_search_text(ui: &slint::Weak<crate::AppWindow>, cut: fn(&str) -> String) {
    let ui = ui.clone();
    let _ = ui.upgrade_in_event_loop(move |ui| {
        let text = ui.get_search_text();
        if text.is_empty() {
            return;
        }
        let new_text = cut(text.as_str());
        ui.set_search_text(new_text.clone().into());
        ui.invoke_search_changed(new_text.into());
    });
}

/// Drop the last grapheme from `text`, so a multi-codepoint emoji is removed in
/// one keypress.
fn without_last_grapheme(text: &str) -> String {
    let mut graphemes = unicode_segmentation::UnicodeSegmentation::graphemes(text, true);
    graphemes.next_back();
    graphemes.collect()
}

pub fn setup_filter(
    ui: &crate::AppWindow,
    db: &Arc<cliptoo_core::db::DbPool>,
    dirs: &crate::app_dirs::AppDirs,
    tag_prefix: &str,
) {
    let filter_db = db.clone();
    let filter_ui = ui.as_weak();
    let filter_td = dirs.thumbnails_dir.clone();
    let filter_fd = dirs.favicons_dir.clone();
    let tag_prefix = tag_prefix.to_string();
    ui.on_filter_changed(move |filter| {
        let db = filter_db.clone();
        let ui = filter_ui.clone();
        let td = filter_td.clone();
        let fd = filter_fd.clone();
        let pfx = tag_prefix.clone();
        // A filter change clears the search text, so FTS highlighting is off,
        // and the new result starts at the first row.
        if let Some(u) = filter_ui.upgrade() {
            u.set_is_searching(false);
            u.set_search_text("".into());
            u.invoke_scroll_to_top();
        }
        let view = crate::helpers::ViewState {
            query: String::new(),
            filter: filter.to_string(),
            loaded_rows: 0,
            reset_selection: true,
            reveal_selection: false,
        };
        tokio::spawn(async move {
            crate::helpers::refresh_clips(&db, &ui, &td, &fd, &view, &pfx).await;
        });
    });
}

#[cfg(test)]
mod tests {
    use super::{DebounceGeneration, parse_match_spans, without_last_grapheme, without_last_word};
    use cliptoo_core::db::queries::{FTS_HL_CLOSE, FTS_HL_OPEN};
    use slint::Model;

    fn spans_to_strings(model: &slint::ModelRc<crate::MatchSpan>) -> Vec<(String, bool)> {
        let mut out = Vec::new();
        for i in 0..model.row_count() {
            let s = model.row_data(i).unwrap();
            out.push((s.text.to_string(), s.is_highlight));
        }
        out
    }

    #[test]
    fn parse_highlights_only_matches_not_ellipsis() {
        // A multi-line clip produces a long snippet with FTS5 ellipsis markers
        // at the elided edges. The markers must stay outside highlighted spans.
        let snippet = format!(
            "…{FTS_HL_OPEN}the{FTS_HL_CLOSE} quick brown fox jumps\nover the lazy dog\n…{FTS_HL_OPEN}These{FTS_HL_CLOSE} are separate…"
        );
        let spans = spans_to_strings(&parse_match_spans(&snippet));

        for (text, is_highlight) in &spans {
            if *is_highlight {
                assert!(
                    !text.contains('…'),
                    "highlighted span contains the FTS ellipsis: {text:?}"
                );
            }
        }
        assert_eq!(spans.len(), 5, "unexpected span layout: {spans:?}");
    }

    #[test]
    fn parse_single_line_snippet() {
        let snippet = format!("foo {FTS_HL_OPEN}bar{FTS_HL_CLOSE} baz");
        let spans = spans_to_strings(&parse_match_spans(&snippet));
        assert_eq!(
            spans,
            vec![
                ("foo ".to_string(), false),
                ("bar".to_string(), true),
                (" baz".to_string(), false),
            ]
        );
    }

    #[test]
    fn word_backspace_drops_the_word_and_its_leading_space() {
        assert_eq!(without_last_word("foo bar"), "foo");
        assert_eq!(without_last_word("foo bar   "), "foo");
        assert_eq!(without_last_word("word"), "");
        assert_eq!(without_last_word("   "), "");
        assert_eq!(without_last_word("foo bär"), "foo");
    }

    #[test]
    fn grapheme_backspace_removes_whole_emoji_cluster() {
        assert_eq!(without_last_grapheme("a👨‍👩‍👧‍👦"), "a");
        assert_eq!(without_last_grapheme("flag🇫🇷"), "flag");
        assert_eq!(without_last_grapheme("e\u{301}"), "");
        assert_eq!(without_last_grapheme(""), "");
    }

    #[test]
    fn only_the_newest_debounce_generation_is_current() {
        let generation = DebounceGeneration::default();
        let first = generation.arm();
        let second = generation.arm();
        assert!(!generation.is_current(first));
        assert!(generation.is_current(second));
    }

    #[test]
    fn parse_unclosed_highlight_sentinel_stays_plain() {
        let snippet = format!("foo {FTS_HL_OPEN}bar baz");
        let spans = spans_to_strings(&parse_match_spans(&snippet));
        assert_eq!(
            spans,
            vec![("foo ".to_string(), false), ("bar baz".to_string(), false),]
        );
    }
}
