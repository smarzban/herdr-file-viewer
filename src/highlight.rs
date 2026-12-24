//! Match Highlighter — overlay highlight styling onto content-pane spans (AC-9, AC-11).
//!
//! `apply` re-segments each `Line`'s spans at match boundaries and patches highlight
//! styles onto the sub-spans that fall within a match's `[start, end)` byte range.
//! The current match (`matches[current]`) gets a visually distinct style.
//!
//! Invariants upheld:
//! - **Pure & read-only**: allocates a new `Vec<Line>`; never mutates the input.
//! - **Zero new Cargo deps**: ratatui + std only.
//! - **Skip, never panic**: stale or out-of-range matches are dropped silently.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::search::Match;
use crate::text_layout::widen_to_graphemes;
use std::ops::Range;

// ── public style constants ────────────────────────────────────────────────────

/// Style applied to every non-current highlighted match (black text on cyan).
pub const HIGHLIGHT: Style = Style::new().fg(Color::Black).bg(Color::Cyan);

/// Style applied to the **current** match — visually distinct from `HIGHLIGHT` AND distinguishable
/// with color stripped: `REVERSED` inverts whatever the terminal theme is (so the active
/// position still reads on a non-default palette or to a colorblind user) and `BOLD` adds a weight
/// cue on top. Previously this was `Black` on `Yellow` — color-only, so a non-default theme or a
/// colorblind user could lose the "which match am I on" signal entirely. `REVERSED` is theme-relative:
/// it never picks a hardcoded fg/bg that could clash with the theme.
pub const CURRENT_HIGHLIGHT: Style = Style::new()
    .add_modifier(Modifier::REVERSED)
    .add_modifier(Modifier::BOLD);

// ── public API ────────────────────────────────────────────────────────────────

/// Re-segment `lines` at match boundaries and overlay highlight styles.
///
/// For each line in `lines`:
/// - If no match targets that line, the line is cloned unchanged.
/// - Otherwise the line's spans are split at every match `[start, end)` byte
///   boundary and the resulting sub-spans inside a match get the highlight style
///   patched onto the original span style. Sub-spans inside `matches[current]`
///   get `CURRENT_HIGHLIGHT`; all other matched sub-spans get `HIGHLIGHT`.
///
/// A match that begins or ends inside a grapheme is widened to all of it.
///
/// Out-of-range matches (line index beyond `lines.len()`, byte range past the
/// line's plain-text length, or a range not on a UTF-8 char boundary) are
/// silently skipped.
pub fn apply(lines: &[Line<'static>], matches: &[Match], current: usize) -> Vec<Line<'static>> {
    // Group matches by line in a single O(total_matches) pass, recording each
    // match's global index so we can identify the current match in O(1).
    let mut by_line: Vec<Vec<(usize, &Match)>> = vec![Vec::new(); lines.len()];
    for (global_idx, m) in matches.iter().enumerate() {
        if m.line < lines.len() {
            by_line[m.line].push((global_idx, m));
        }
    }

    lines
        .iter()
        .enumerate()
        .map(|(line_idx, line)| {
            let line_matches = &by_line[line_idx];

            if line_matches.is_empty() {
                return line.clone();
            }

            // Reconstruct the plain text ONCE per line for boundary validation.
            let plain: String = {
                let cap: usize = line.spans.iter().map(|s| s.content.len()).sum();
                let mut s = String::with_capacity(cap);
                for span in &line.spans {
                    s.push_str(&span.content);
                }
                s
            };

            // Validate each match using the pre-built plain text; drop silently
            // if out-of-range or not on a UTF-8 char boundary.
            let (is_current, mut ranges): (Vec<bool>, Vec<Range<usize>>) = line_matches
                .iter()
                .filter_map(|&(global_idx, m)| {
                    validate_match_plain(&plain, m).map(|(s, e)| (global_idx == current, s..e))
                })
                .unzip();

            if ranges.is_empty() {
                return line.clone();
            }

            // A match on part of an emoji marks all of it: cut in two it would take other columns.
            widen_to_graphemes(&line.spans, &mut ranges);
            let validated: Vec<(usize, usize, bool)> = ranges
                .into_iter()
                .zip(is_current)
                .map(|(range, is_current)| (range.start, range.end, is_current))
                .collect();

            // Re-segment the spans.
            let new_spans = resegment(&line.spans, &sorted_disjoint(validated));
            Line {
                spans: new_spans,
                style: line.style,
                alignment: line.alignment,
            }
        })
        .collect()
}

// ── internals ─────────────────────────────────────────────────────────────────

/// Validate a match against the pre-built plain text of a line.
///
/// Accepts the line's already-concatenated plain text (built once per line in
/// `apply`) so validation costs O(1) per match instead of O(spans) per match.
/// Returns `Some((start, end))` if the match is usable, `None` to skip.
fn validate_match_plain(plain: &str, m: &Match) -> Option<(usize, usize)> {
    if m.start > m.end || m.end > plain.len() {
        return None;
    }
    if m.start == m.end {
        // Zero-length match — nothing to highlight, skip.
        return None;
    }
    if !plain.is_char_boundary(m.start) || !plain.is_char_boundary(m.end) {
        return None;
    }
    Some((m.start, m.end))
}

/// Split `spans` at the edges of `intervals` and patch the highlight styles onto the covered parts.
///
/// One forward pass: `intervals` are sorted and disjoint, so the next one that can matter never lies
/// behind the byte cursor, and the cost is O(spans + intervals) however many share the line.
fn resegment(spans: &[Span<'static>], intervals: &[(usize, usize, bool)]) -> Vec<Span<'static>> {
    let mut result: Vec<Span<'static>> = Vec::with_capacity(spans.len() + intervals.len() * 2);
    let mut pending = intervals.iter().copied().peekable();
    let mut pos: usize = 0; // global byte offset in the plain text

    for span in spans {
        let text = span.content.as_ref();
        let lo = pos;
        let hi = lo + text.len();
        loop {
            // An empty span drops nothing: it takes the style of a match it lies in or touches.
            while pos < hi && pending.next_if(|&(_, end, _)| end <= pos).is_some() {}
            let (cut, style) = match pending.peek() {
                Some(&(start, end, is_current)) if start <= pos => {
                    let highlight = if is_current {
                        CURRENT_HIGHLIGHT
                    } else {
                        HIGHLIGHT
                    };
                    (end.min(hi), span.style.patch(highlight))
                }
                Some(&(start, ..)) => (start.min(hi), span.style),
                None => (hi, span.style),
            };
            let content = if pos == lo && cut == hi {
                span.content.clone()
            } else {
                std::borrow::Cow::Owned(text[pos - lo..cut - lo].to_owned())
            };
            result.push(Span { content, style });
            pos = cut;
            if pos == hi {
                break;
            }
        }
    }

    result
}

/// Sort `intervals` by start and trim them so that no two overlap.
/// [`find_matches`](crate::search::find_matches) returns them in this form, but two can widen to the
/// same grapheme. The current one must still show then; otherwise the earlier one wins.
fn sorted_disjoint(mut intervals: Vec<(usize, usize, bool)>) -> Vec<(usize, usize, bool)> {
    intervals.sort_by_key(|&(start, end, _)| (start, end));
    let mut disjoint: Vec<(usize, usize, bool)> = Vec::with_capacity(intervals.len());
    for (mut start, end, is_current) in intervals {
        while let Some(last) = disjoint.last_mut()
            && last.1 > start
        {
            if !is_current {
                start = last.1;
                break;
            }
            last.1 = start;
            if last.0 >= last.1 {
                disjoint.pop();
            }
        }
        if start < end {
            disjoint.push((start, end, is_current));
        }
    }
    disjoint
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text_layout::{clustered_lines, line_wrapped_rows};

    fn m(line: usize, start: usize, end: usize) -> Match {
        Match { line, start, end }
    }

    /// The row map is made from the line as it is. A match that cut an emoji in two would draw it
    /// wider and move every row below, so it marks the whole emoji: the line takes the same rows, and
    /// everything that matched is marked.
    #[test]
    fn a_match_on_part_of_an_emoji_does_not_change_the_rows_of_its_line() {
        for line in clustered_lines() {
            let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
            let edges: Vec<usize> = (0..=text.len())
                .filter(|&at| text.is_char_boundary(at))
                .collect();
            for (i, &start) in edges.iter().enumerate() {
                for &end in &edges[i + 1..] {
                    let found = m(0, start, end);
                    let marked = apply(std::slice::from_ref(&line), &[found], 0).remove(0);
                    let context = format!("{line:?} at {start}..{end}");
                    for width in 1..14 {
                        assert_eq!(
                            line_wrapped_rows(&marked, width),
                            line_wrapped_rows(&line, width),
                            "{context}, {width} columns"
                        );
                    }
                    // What ratatui draws as one is marked exactly when a part of it matched.
                    let marks = |byte: usize| {
                        let mut ends = marked.spans.iter().scan(0, |end, span| {
                            *end += span.content.len();
                            Some((*end, span.style == CURRENT_HIGHLIGHT))
                        });
                        ends.find(|&(end, _)| byte < end)
                            .expect("no text is lost")
                            .1
                    };
                    let mut span_start = 0;
                    for span in &line.spans {
                        let mut at = span_start;
                        for grapheme in span.styled_graphemes(Style::new()) {
                            at += text[at..].find(grapheme.symbol).unwrap();
                            let next = at + grapheme.symbol.len();
                            let matched = at < end && next > start;
                            assert_eq!(marks(at), matched, "{context}: {grapheme:?}");
                            assert_eq!(marks(next - 1), matched, "{context}: {grapheme:?}");
                            at = next;
                        }
                        span_start += span.content.len();
                    }
                }
            }
        }
    }

    /// The parts of one emoji can match separately and then mark the same cells.
    #[test]
    fn the_current_match_shows_when_another_marks_the_same_emoji() {
        let line = Line::raw("🇩🇩");
        let halves = [m(0, 0, 4), m(0, 4, 8)];
        for current in 0..2 {
            let marked = apply(std::slice::from_ref(&line), &halves, current);
            assert_eq!(marked[0].spans.len(), 1);
            assert_eq!(marked[0].spans[0].style, CURRENT_HIGHLIGHT, "{current}");
        }
    }
}
