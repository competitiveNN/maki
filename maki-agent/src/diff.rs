//! Single source of truth for turning `(before, after)` file snapshots into
//! structured hunks and unified text. `ToolOutput::Diff` only stores the two
//! snapshots; display text, hunks, and syntax-aware rendering are all derived
//! from them, so they cannot drift out of sync with what was written to disk.

use std::fmt::Write;

use serde::{Deserialize, Serialize};
use similar::{ChangeTag, TextDiff};

const CONTEXT_LINES: usize = 3;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiffSpan {
    pub text: String,
    pub emphasized: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum DiffLine {
    Unchanged(String),
    Added(Vec<DiffSpan>),
    Removed(Vec<DiffSpan>),
}

/// A contiguous group of changes plus surrounding context. `before_start` and
/// `after_start` are 1-indexed and let the renderer position two highlighters
/// (one walking `before`, one walking `after`) so removed lines are highlighted
/// in the old file's parser state and added lines in the new file's.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiffHunk {
    pub before_start: usize,
    pub after_start: usize,
    pub lines: Vec<DiffLine>,
}

pub fn compute_hunks(before: &str, after: &str) -> Vec<DiffHunk> {
    let diff = TextDiff::from_lines(before, after);
    let mut hunks = Vec::new();

    for group in diff.grouped_ops(CONTEXT_LINES) {
        let Some(first) = group.first() else { continue };
        let before_start = first.old_range().start + 1;
        let after_start = first.new_range().start + 1;
        let mut lines = Vec::new();

        for op in &group {
            for change in diff.iter_inline_changes(op) {
                let spans: Vec<DiffSpan> = change
                    .iter_strings_lossy()
                    .map(|(emphasized, text)| DiffSpan {
                        text: text.trim_end_matches('\n').to_owned(),
                        emphasized,
                    })
                    .collect();
                lines.push(match change.tag() {
                    ChangeTag::Equal => {
                        DiffLine::Unchanged(spans.into_iter().map(|s| s.text).collect())
                    }
                    ChangeTag::Delete => DiffLine::Removed(spans),
                    ChangeTag::Insert => DiffLine::Added(spans),
                });
            }
        }

        hunks.push(DiffHunk {
            before_start,
            after_start,
            lines,
        });
    }

    hunks
}

pub fn unified_text(before: &str, after: &str, summary: &str, display_path: &str) -> String {
    let mut out = format!("{summary}\n--- {display_path}\n+++ {display_path}");
    let write_change = |out: &mut String, prefix: &str, spans: &[DiffSpan]| {
        let _ = write!(out, "\n{prefix}");
        for s in spans {
            out.push_str(&s.text);
        }
    };
    for hunk in compute_hunks(before, after) {
        out.push('\n');
        for dl in &hunk.lines {
            match dl {
                DiffLine::Unchanged(t) => {
                    let _ = write!(out, "\n  {t}");
                }
                DiffLine::Removed(spans) => write_change(&mut out, "- ", spans),
                DiffLine::Added(spans) => write_change(&mut out, "+ ", spans),
            }
        }
    }
    out
}

/// Bound on the snapshot pair kept for one diff (see [`excerpt_snapshots`]).
pub const MAX_SNAPSHOT_BYTES: usize = 8 * 1024;

/// Rebuild a `(before, after)` pair from its hunks alone: context and
/// removed lines for `before`, context and added lines for `after`.
/// Rendering derives only from hunks, so the excerpt renders the same
/// diff at a fraction of the bytes (the Lua restore path renders from
/// tool input and never needed the snapshots). Absolute line numbers
/// in the Rust fallback shift to excerpt offsets; acceptable there.
pub fn excerpt_snapshots(before: &str, after: &str, cap: usize) -> (String, String) {
    let hunks = compute_hunks(before, after);
    let mut b = String::new();
    let mut a = String::new();
    for hunk in &hunks {
        for line in &hunk.lines {
            match line {
                DiffLine::Unchanged(t) => {
                    b.push_str(t);
                    b.push('\n');
                    a.push_str(t);
                    a.push('\n');
                }
                DiffLine::Removed(spans) => {
                    for s in spans {
                        b.push_str(&s.text);
                    }
                    b.push('\n');
                }
                DiffLine::Added(spans) => {
                    for s in spans {
                        a.push_str(&s.text);
                    }
                    a.push('\n');
                }
            }
        }
    }
    truncate_pair(&mut b, &mut a, cap);
    (b, a)
}

/// Marker line closing a cut excerpt, so it never looks like the whole file.
const EXCERPT_MARKER: &str = "...\n";

/// Cut each side at a line boundary so the pair fits `cap` combined.
/// Keeps the head of both sides equally; an over-cap single line is
/// cut mid-line (the excerpt is display-only).
fn truncate_pair(before: &mut String, after: &mut String, cap: usize) {
    let total = before.len().saturating_add(after.len());
    if total <= cap {
        return;
    }
    let keep_each = (cap / 2).saturating_sub(EXCERPT_MARKER.len());
    for side in [before, after] {
        if side.len() <= keep_each {
            continue;
        }
        let mut cut = keep_each;
        while cut > 0 && !side.is_char_boundary(cut) {
            cut -= 1;
        }
        if let Some(nl) = side[..cut].rfind('\n') {
            cut = nl + 1;
        }
        side.truncate(cut);
        if keep_each >= EXCERPT_MARKER.len() {
            side.push_str(EXCERPT_MARKER);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line_text(line: &DiffLine) -> String {
        match line {
            DiffLine::Unchanged(s) => s.clone(),
            DiffLine::Added(spans) | DiffLine::Removed(spans) => {
                spans.iter().map(|s| s.text.as_str()).collect()
            }
        }
    }

    #[test]
    fn hunk_starts_are_one_indexed_and_lines_have_no_trailing_newline() {
        let before = "a\nb\nc\nd\nOLD\nf\ng\nh\ni\n";
        let after = "a\nb\nc\nd\nNEW\nf\ng\nh\ni\n";
        let hunks = compute_hunks(before, after);
        assert_eq!(hunks.len(), 1);
        assert_eq!((hunks[0].before_start, hunks[0].after_start), (2, 2));
        assert!(hunks[0].lines.iter().all(|l| !line_text(l).contains('\n')));
    }

    #[test]
    fn no_change_returns_empty() {
        let s = "a\nb\nc\n";
        assert!(compute_hunks(s, s).is_empty());
    }

    /// When an earlier insertion shifts subsequent line numbers, a later
    /// hunk's `after_start` must reflect the post-insertion line, not the
    /// original. The renderer relies on this to keep its AFTER walker aligned
    /// with the actual file coordinates. The two changes are placed far apart
    /// so they always land in distinct grouped hunks.
    #[test]
    fn after_start_tracks_post_insertion_line_numbers() {
        let mut before: Vec<String> = (1..=40).map(|i| i.to_string()).collect();
        let mut after = before.clone();
        after.insert(1, "INS".into());
        before[35] = "OLD".into();
        after[36] = "NEW".into();
        let hunks = compute_hunks(&before.join("\n"), &after.join("\n"));
        let last = hunks.last().expect("at least one hunk");
        assert_eq!(last.after_start, last.before_start + 1);
    }

    #[test]
    fn unified_text_renders_summary_header_and_all_line_kinds() {
        let before = "keep\nold\n";
        let after = "keep\nnew\n";
        let text = unified_text(before, after, "Edited foo", "src/main.rs");
        assert!(text.starts_with("Edited foo"));
        assert!(text.contains("--- src/main.rs"));
        assert!(text.contains("+++ src/main.rs"));
        assert!(text.contains("  keep"));
        assert!(text.contains("- old"));
        assert!(text.contains("+ new"));
    }

    #[test]
    fn excerpt_keeps_changed_lines_and_drops_unchanged_mass() {
        let before: Vec<String> = (0..20_000).map(|i| format!("line {i} filler")).collect();
        let mut after = before.clone();
        after[10_000] = "CHANGED".into();
        let (b, a) = excerpt_snapshots(&before.join("\n"), &after.join("\n"), MAX_SNAPSHOT_BYTES);
        assert!(b.len() + a.len() <= MAX_SNAPSHOT_BYTES);
        assert!(b.contains("line 9999 filler") && b.contains("line 10000 filler"));
        assert!(a.contains("line 9999 filler") && a.contains("CHANGED"));
        assert!(!b.contains("line 19999 filler"));
        let hunks = compute_hunks(&b, &a);
        assert_eq!(hunks.len(), 1);
    }

    #[test]
    fn excerpt_of_identical_snapshots_is_empty() {
        let big = "x\n".repeat(10_000);
        let (b, a) = excerpt_snapshots(&big, &big, MAX_SNAPSHOT_BYTES);
        assert!(b.is_empty() && a.is_empty());
    }

    #[test]
    fn excerpt_truncates_a_giant_change_to_the_cap() {
        let before = "old\n".repeat(5_000);
        let after = "new\n".repeat(5_000);
        let (b, a) = excerpt_snapshots(&before, &after, MAX_SNAPSHOT_BYTES);
        assert!(b.len() + a.len() <= MAX_SNAPSHOT_BYTES);
        // A cut side ends with the marker so it never reads as the whole file.
        assert!(b.ends_with(EXCERPT_MARKER) && a.ends_with(EXCERPT_MARKER));
    }

    #[test]
    fn excerpt_of_a_truncated_pair_re_excerpts_to_itself() {
        // Pruning is idempotent: a capped pair is at or under the cap, so
        // re-excerpting it (the load-time prune) changes nothing.
        let before = "old\n".repeat(5_000);
        let after = "new\n".repeat(5_000);
        let (b, a) = excerpt_snapshots(&before, &after, MAX_SNAPSHOT_BYTES);
        let (b2, a2) = excerpt_snapshots(&b, &a, MAX_SNAPSHOT_BYTES);
        assert_eq!((b2, a2), (b, a));
    }

    /// A tiny cap leaves no room for the marker after `cap / 2`; appending
    /// it anyway would push each side past its `keep_each` share and break
    /// the cap the caller promised.
    #[test]
    fn excerpt_stays_under_a_cap_too_small_for_the_marker() {
        let before = "a longer line\n".repeat(20);
        let after = "b longer line\n".repeat(20);
        let (b, a) = excerpt_snapshots(&before, &after, 4);
        assert!(b.len() + a.len() <= 4, "pair broke the tiny cap");
    }
}
