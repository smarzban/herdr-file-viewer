//! Shared text helpers, neutral to the view/controller split.
//!
//! Row layout lives here (not on the Session Controller) so the Presenter can use it without
//! importing from the controller — the view layer must not depend on the orchestration layer. The
//! content pane's scroll clamp and mouse mapping (controller), its scrollbar and the help-overlay body
//! measurement (presenter) all go through [`RowMap`] / [`line_wrapped_rows`], so their wrapped-row
//! counts can never drift.
//! `sanitize_control` lives here for the same reason: the Presenter (every displayed string) and
//! the controller (the clipboard path) share one AC-27 neutralizer rather than two copies.

use ratatui::buffer::CellWidth;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use std::collections::VecDeque;
use std::ops::Range;
use std::sync::Arc;

/// The lines the line-select overlay marks (1-based, `start..=end` plus the marker). The overlay puts
/// one column before EVERY line: a glyph on these, a blank on the rest. ratatui breaks a row at a
/// blank and never at a glyph, so the same text can take a different number of rows in each case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarkedLines {
    pub marker: usize,
    pub start: usize,
    pub end: usize,
}

impl MarkedLines {
    fn lead(&self, line: usize) -> Lead {
        if line == self.marker || (self.start..=self.end).contains(&line) {
            Lead::Glyph
        } else {
            Lead::Blank
        }
    }
}

/// The overlay column drawn before a line's own text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lead {
    None,
    Blank,
    Glyph,
}

/// ratatui's `WordWrapper::process_input` for `Wrap{trim:false}`, reduced to where its rows break.
///
/// The `reflow` module is private, so it cannot be called. This keeps its state machine step for step
/// (including the parts that look odd, such as a wide glyph being allowed to overhang the last
/// column), because everything that has to find a row goes by it, and a count that differs from the
/// widget's by one lands on the wrong line.
/// `wrapped_rows_match_the_widget_for_any_mix_of_graphemes` holds it to the real widget.
struct RowBreaker {
    max: usize,
    /// Breaks made so far in the current line.
    breaks: usize,
    /// Whether anything is committed to the current row, which a zero-width grapheme can be.
    row_open: bool,
    row_width: usize,
    word_start: Option<usize>,
    word_width: usize,
    /// Whitespace waiting for the word after it, as `(char index, width)`.
    blanks: VecDeque<(usize, usize)>,
    blank_width: usize,
    after_word: bool,
}

impl RowBreaker {
    fn new(width: usize) -> Self {
        Self {
            max: width.max(1),
            breaks: 0,
            row_open: false,
            row_width: 0,
            word_start: None,
            word_width: 0,
            blanks: VecDeque::new(),
            blank_width: 0,
            after_word: false,
        }
    }

    /// Take the grapheme that starts at char `pos` and is `chars` long. Returns the char the next row
    /// starts at when this grapheme ends a row.
    fn push(&mut self, pos: usize, chars: usize, width: usize, blank: bool) -> Option<usize> {
        if width > self.max {
            return None;
        }
        let overflows = !self.row_open && self.word_width + self.blank_width + width > self.max;
        if (self.after_word && blank) || overflows {
            self.row_open |= !self.blanks.is_empty() || self.word_start.is_some();
            self.row_width += self.blank_width + self.word_width;
            self.blanks.clear();
            self.blank_width = 0;
            self.word_start = None;
            self.word_width = 0;
        }
        let mut next_row = None;
        let full = self.row_width >= self.max;
        if full || (width > 0 && self.row_width + self.blank_width + self.word_width >= self.max) {
            let mut remaining = self.max.saturating_sub(self.row_width);
            while let Some(&(_, w)) = self.blanks.front()
                && w <= remaining
            {
                remaining -= w;
                self.blank_width -= w;
                self.blanks.pop_front();
            }
            self.breaks += 1;
            self.row_open = false;
            self.row_width = 0;
            let dropped = blank && self.blanks.is_empty();
            next_row = Some(
                self.blanks
                    .front()
                    .map(|&(at, _)| at)
                    .or(self.word_start)
                    .unwrap_or(if dropped { pos + chars } else { pos }),
            );
            if dropped {
                return next_row;
            }
        }
        if blank {
            self.blank_width += width;
            self.blanks.push_back((pos, width));
        } else {
            self.word_start.get_or_insert(pos);
            self.word_width += width;
        }
        self.after_word = !blank;
        next_row
    }

    /// Finish the line: how many rows it took. Leaves the breaker ready for the next line.
    fn finish(&mut self) -> usize {
        let open = self.row_open || !self.blanks.is_empty() || self.word_start.is_some();
        let rows = (self.breaks + usize::from(open)).max(1);
        self.breaks = 0;
        self.row_open = false;
        self.row_width = 0;
        self.word_start = None;
        self.word_width = 0;
        self.blanks.clear();
        self.blank_width = 0;
        self.after_word = false;
        rows
    }

    /// Run a whole line through the breaker, reporting the char each row after the first starts at.
    ///
    /// Char indices are those of the line with its control characters dropped but its tabs kept,
    /// which is the text a selection is mapped onto. ratatui draws neither.
    fn line(&mut self, line: &Line<'_>, lead: Lead, mut on_break: impl FnMut(usize)) -> usize {
        if lead != Lead::None
            && let Some(at) = self.push(0, 0, 1, lead == Lead::Blank)
        {
            on_break(at);
        }
        let mut pos = 0;
        for span in &line.spans {
            let text = span.content.as_ref();
            if text.is_ascii() {
                for byte in text.bytes() {
                    if !byte.is_ascii_control() {
                        if let Some(at) = self.push(pos, 1, 1, byte == b' ') {
                            on_break(at);
                        }
                        pos += 1;
                    } else if byte == b'\t' {
                        pos += 1;
                    }
                }
                continue;
            }
            for (index, part) in text.split('\t').enumerate() {
                pos += usize::from(index > 0);
                // Graphemes are taken per span, as ratatui takes them.
                for grapheme in Span::raw(part).styled_graphemes(Style::new()) {
                    let chars = grapheme.symbol.chars().count();
                    let width = grapheme.symbol.cell_width() as usize;
                    if let Some(at) = self.push(pos, chars, width, grapheme.is_whitespace()) {
                        on_break(at);
                    }
                    pos += chars;
                }
            }
        }
        self.finish()
    }

    /// The rows `line` takes. A line of ASCII that fits needs no walk, and most lines are one.
    fn rows(&mut self, line: &Line<'_>, lead: Lead) -> usize {
        let mut room = self.max.checked_sub(usize::from(lead != Lead::None));
        for span in &line.spans {
            room = room
                .filter(|_| span.content.is_ascii())
                .and_then(|left| left.checked_sub(span.content.len()));
        }
        if room.is_some() {
            return 1;
        }
        self.line(line, lead, |_| {})
    }
}

/// Widen each of `ranges` (byte ranges of a line's text) to whole graphemes, as ratatui divides the
/// line's `spans` into them. An empty range marks nothing and stays empty.
///
/// An overlay splits a span where its range begins and ends, and ratatui divides every span on its
/// own. A cut inside an emoji that is made of several characters (a skin tone, a joined family) would
/// draw its parts side by side, wider than the whole, and the row would then break elsewhere than the
/// [`WrapIndex`] of the untouched line says.
pub(crate) fn widen_to_graphemes(spans: &[Span<'_>], ranges: &mut [Range<usize>]) {
    if spans.iter().all(|span| span.content.is_ascii()) {
        return;
    }
    let mut cuts: Vec<usize> = ranges.iter().flat_map(|r| [r.start, r.end]).collect();
    cuts.sort_unstable();
    let mut cuts = cuts.into_iter().peekable();
    // The graphemes that a cut would split, in order.
    let mut split: Vec<Range<usize>> = Vec::new();
    let mut span_start = 0;
    for span in spans {
        let text = span.content.as_ref();
        let mut at = 0;
        for grapheme in Span::raw(text).styled_graphemes(Style::new()) {
            if cuts.peek().is_none() {
                break;
            }
            // ratatui leaves control characters out, so the next grapheme can start further on.
            at += text[at..].find(grapheme.symbol).unwrap_or(0);
            let whole = span_start + at..span_start + at + grapheme.symbol.len();
            at += grapheme.symbol.len();
            while let Some(cut) = cuts.next_if(|&cut| cut < whole.end) {
                if cut > whole.start && split.last() != Some(&whole) {
                    split.push(whole.clone());
                }
            }
        }
        span_start += text.len();
    }
    let around = |cut: usize| {
        let next = split.partition_point(|whole| whole.end <= cut);
        split.get(next).filter(|whole| whole.start < cut)
    };
    for range in ranges.iter_mut().filter(|range| range.start < range.end) {
        range.start = around(range.start).map_or(range.start, |whole| whole.start);
        range.end = around(range.end).map_or(range.end, |whole| whole.end);
    }
}

/// Wrapped rows a single rendered [`Line`] occupies at `width` columns (at least 1). A plain
/// `ceil(width / columns)` is wrong both ways: words rarely pack flush to the column, and ratatui
/// drops the whitespace a row breaks at.
pub(crate) fn line_wrapped_rows(line: &Line, width: usize) -> usize {
    RowBreaker::new(width).rows(line, Lead::None)
}

/// Where every source line starts once its preview is wrapped at one width.
///
/// The scroll limits, the scrollbar, jumps to a line and mouse mapping all read this one value, so
/// they cannot disagree about where a row is.
#[derive(Debug, PartialEq, Eq)]
pub struct WrapIndex {
    width: usize,
    marked: Option<MarkedLines>,
    /// The display row each line starts at, then the total.
    starts: Vec<usize>,
}

impl WrapIndex {
    /// Wrap `lines` at `width` columns, as the line-select overlay draws them when `marked` is given.
    pub fn new(lines: &[Line<'_>], width: u16, marked: Option<MarkedLines>) -> Self {
        let width = usize::from(width).max(1);
        let mut breaker = RowBreaker::new(width);
        let mut starts = Vec::with_capacity(lines.len() + 1);
        let mut row = 0;
        starts.push(row);
        for (index, line) in lines.iter().enumerate() {
            let lead = marked.map_or(Lead::None, |marked| marked.lead(index + 1));
            row += breaker.rows(line, lead);
            starts.push(row);
        }
        Self {
            width,
            marked,
            starts,
        }
    }

    /// Whether this is the layout for `width` columns under `marked`.
    pub fn fits(&self, width: u16, marked: Option<MarkedLines>) -> bool {
        self.width == usize::from(width).max(1) && self.marked == marked
    }

    /// The char each display row of `line` starts at, where `line` is the 0-based line `index` of the
    /// preview. Row 0 starts at char 0, so the result is never empty.
    pub fn row_starts(&self, index: usize, line: &Line<'_>) -> Vec<usize> {
        let lead = self
            .marked
            .map_or(Lead::None, |marked| marked.lead(index + 1));
        row_starts(line, self.width, lead)
    }
}

fn row_starts(line: &Line<'_>, width: usize, lead: Lead) -> Vec<usize> {
    let mut starts = vec![0];
    let rows = RowBreaker::new(width).line(line, lead, |at| starts.push(at));
    // A break the line ended on has no row after it.
    starts.truncate(rows);
    starts
}

/// The display rows of a preview: one per source line, or as many as each line wraps to.
#[derive(Debug, Clone)]
pub enum RowMap {
    PerLine(usize),
    Wrapped(Arc<WrapIndex>),
}

impl RowMap {
    /// How many rows the preview takes.
    pub fn total(&self) -> usize {
        match self {
            Self::PerLine(lines) => *lines,
            Self::Wrapped(index) => index.starts.last().copied().unwrap_or(0),
        }
    }

    /// The wrapped layout, for handing to the Presenter; `None` when no line wraps.
    pub fn into_wrap_index(self) -> Option<Arc<WrapIndex>> {
        match self {
            Self::PerLine(_) => None,
            Self::Wrapped(index) => Some(index),
        }
    }

    /// The row 0-based `line` starts at; a line past the end starts after the last row.
    pub fn row_of(&self, line: usize) -> usize {
        match self {
            Self::PerLine(_) => line,
            Self::Wrapped(index) => index
                .starts
                .get(line)
                .copied()
                .unwrap_or_else(|| self.total()),
        }
    }

    /// The 0-based line shown at `row`, and which of its rows that is. A `row` past the end of a
    /// wrapped preview gives the line count.
    pub fn locate(&self, row: usize) -> (usize, usize) {
        match self {
            Self::PerLine(_) => (row, 0),
            Self::Wrapped(index) => {
                if row >= self.total() {
                    return (index.starts.len() - 1, 0);
                }
                let line = index.starts.partition_point(|&start| start <= row) - 1;
                (line, row - index.starts[line])
            }
        }
    }
}

/// Neutralize a string for display (a label/title) or for the clipboard: drop control characters
/// (C0, DEL, and C1 — `char::is_control`), so a repo-controlled file name carrying ESC/CSI bytes
/// cannot move the cursor, clear the screen, spoof the UI, or paste-inject once copied (AC-27,
/// defense-in-depth). ratatui's renderer also drops control graphemes, but the viewer's security
/// guarantee must not rest on that internal — and the clipboard path never touches a renderer at
/// all. Neutral to the view/controller split, so both layers share one definition.
pub(crate) fn sanitize_control(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}

/// Lines whose emoji and marks are made of several characters, for tests of what cuts a line up.
#[cfg(test)]
pub(crate) fn clustered_lines() -> Vec<Line<'static>> {
    [
        "a👍🏽 bc 👍🏽",
        "👩\u{200d}💻 ab👩\u{200d}💻",
        "❤\u{fe0f}a ⚠\u{fe0f}",
        "e\u{301}e\u{301} x",
        "🇩🇪🇫🇷 1\u{fe0f}\u{20e3}",
        "\t👍🏽\u{7}👍🏽",
        "汉字 plain",
    ]
    .into_iter()
    .flat_map(|text| {
        // Once as one span, once with a span boundary inside, where ratatui divides it anyway.
        let half = text.char_indices().nth(2).unwrap().0;
        let split = [text[..half].to_string(), text[half..].to_string()];
        [Line::raw(text), Line::from(split.map(Span::raw).to_vec())]
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        Lead, MarkedLines, RowMap, WrapIndex, line_wrapped_rows, row_starts, sanitize_control,
    };
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::text::{Line, Span, Text};
    use ratatui::widgets::{Paragraph, Widget, Wrap};
    use std::sync::Arc;

    fn wrap_row_starts(text: &str, width: usize) -> Vec<usize> {
        row_starts(&Line::raw(text), width, Lead::None)
    }

    fn wrapped_rows(text: &str, width: usize) -> usize {
        line_wrapped_rows(&Line::raw(text), width)
    }

    #[test]
    fn sanitize_control_strips_control_bytes_keeps_printable() {
        // ESC + CSI + C0 controls removed; the printable remainder (incl. unicode) survives.
        assert_eq!(
            sanitize_control("evil\u{1b}[2J\u{1b}[10;10Hpwned"),
            "evil[2J[10;10Hpwned"
        );
        assert_eq!(sanitize_control("a\u{07}\u{08}\rb\tc"), "abc");
        assert_eq!(sanitize_control("plain_name.rs"), "plain_name.rs");
        assert_eq!(sanitize_control("café—ok"), "café—ok");
        // C1 controls (U+0080..U+009F) are also dropped.
        assert_eq!(sanitize_control("x\u{0090}y"), "xy");
        // No control codepoint survives, ever.
        assert!(
            !sanitize_control("\u{1b}\u{07}\u{7f}\u{9b}z")
                .chars()
                .any(|c| c.is_control())
        );
    }

    #[test]
    fn wrap_row_starts_marks_word_and_char_breaks() {
        // Word wrap: four width-6 words in a 10-col pane pack one per row. Each break lands on
        // the next WORD's first char — the separator space stays behind on the ending row.
        // "aaaaaa aaaaaa aaaaaa aaaaaa": words start at chars 0, 7, 14, 21.
        assert_eq!(
            wrap_row_starts("aaaaaa aaaaaa aaaaaa aaaaaa", 10),
            vec![0, 7, 14, 21]
        );
        // A single over-long word breaks at full-row boundaries, like char wrapping.
        assert_eq!(wrap_row_starts(&"x".repeat(100), 25), vec![0, 25, 50, 75]);
        // Words that pack flush share one row; short/empty are a single row at 0.
        assert_eq!(wrap_row_starts("ab cd ef", 8), vec![0]);
        assert_eq!(wrap_row_starts("hello", 80), vec![0]);
        assert_eq!(wrap_row_starts("", 80), vec![0]);
        // A mixed line: a 50-char word, then a 40-char word at width 80 → the second word
        // doesn't fit (50+1+40 > 80) and starts row 1 at char 51 (index 50 is the space).
        let line = format!("{} {}", "a".repeat(50), "b".repeat(40));
        assert_eq!(wrap_row_starts(&line, 80), vec![0, 51]);
        // trim:false packs leading whitespace INTO the row: a 4-space indent + a 100-char word
        // at width 80 fills row 0 with the 4 spaces + 76 word chars, so row 1 begins at char 80
        // — NOT at 84 as a simulation that discards leading whitespace would claim. This is the
        // indented-code case that made wrapped selection land on the text below.
        let line = format!("    {}", "x".repeat(100));
        assert_eq!(wrap_row_starts(&line, 80), vec![0, 80]);
    }

    /// The port must agree with the REAL widget: render each corpus line through a ratatui
    /// `Paragraph` + `Wrap{trim:false}` (the exact configuration the content pane draws with)
    /// and check row-by-row that the buffer's text equals the slice `[starts[r], starts[r+1])`
    /// of the source — trailing-whitespace-insensitively, since break-dropped whitespace lives
    /// between a row's content and the next row's start, and the backend pads rows with spaces.
    /// This pins `wrap_row_starts` to ratatui's actual behavior, so a silent drift (a ratatui
    /// upgrade, a port bug) fails here instead of mis-mapping mouse selections.
    #[test]
    fn wrap_row_starts_match_a_real_ratatui_render() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use ratatui::widgets::{Paragraph, Wrap};

        let corpus: Vec<String> = vec![
            // bat-style gutter + indented code (the reported mis-selection case)
            format!("   1     let selected = tree.selected().map(|n| n.path.clone()); {}", "x".repeat(40)),
            // deep indentation + long tokens
            format!("        {}", "long_function_name(arg_one, arg_two, arg_three, arg_four);".repeat(3)),
            // prose with normal word lengths
            "The quick brown fox jumps over the lazy dog and keeps on running far past the fence line".to_string(),
            // multi-space interior runs
            format!("a  b   c    d     e {}", "word ".repeat(30)),
            // one giant unbroken word
            "y".repeat(250),
            // leading whitespace + giant word
            format!("      {}", "z".repeat(200)),
            // trailing whitespace
            format!("{}      ", "tail ".repeat(20)),
            // exact-fit rows
            format!("{} {}", "q".repeat(39), "r".repeat(40)),
            // two exact-width words joined by one space: the break DROPS the space, so the line
            // renders in 2 rows — fewer than ceil(81/40) = 3. The case that proved the char-wrap
            // floor wrong (it shifted wrapped code selections onto the line above).
            format!("{} {}", "x".repeat(40), "y".repeat(40)),
            // A CJK glyph fills the final two cells of row 0, so the following ASCII char starts
            // row 1 at char index 39, not the 40th character.
            format!("{}汉{}", "a".repeat(38), "b".repeat(40)),
        ];
        assert_eq!(
            wrap_row_starts(&format!("{}汉b", "a".repeat(38)), 40),
            vec![0, 39],
            "row starts remain char indices while wrap decisions use terminal cells"
        );
        assert_eq!(
            wrap_row_starts("汉字", 3),
            vec![0],
            "ratatui lets a wide glyph overhang the last column instead of wrapping it"
        );

        const W: u16 = 40; // a narrow pane exercises many breaks per line
        for text in &corpus {
            let starts = wrap_row_starts(text, W as usize);
            let chars: Vec<char> = text.chars().collect();

            // Render the same text through the real widget at the same width.
            let rows_needed = starts.len() as u16 + 2;
            let backend = TestBackend::new(W, rows_needed);
            let mut term = Terminal::new(backend).unwrap();
            term.draw(|f| {
                f.render_widget(
                    Paragraph::new(text.as_str()).wrap(Wrap { trim: false }),
                    f.area(),
                );
            })
            .unwrap();
            let buffer = term.backend().buffer().clone();

            for (r, &start) in starts.iter().enumerate() {
                let end = starts.get(r + 1).copied().unwrap_or(chars.len());
                let expected: String = chars[start..end].iter().collect();
                let rendered: String = (0..W)
                    .map(|x| {
                        buffer
                            .cell(ratatui::layout::Position::new(x, r as u16))
                            .unwrap()
                            .symbol()
                            .chars()
                            .next()
                            .unwrap_or(' ')
                    })
                    .collect();
                assert_eq!(
                    rendered.trim_end(),
                    expected.trim_end(),
                    "row {r} of {text:?} at width {W}: port says chars [{start}, {end}), widget drew {rendered:?}"
                );
            }
            // And no extra rendered rows beyond the port's count: the row past the last must be blank.
            let past: String = (0..W)
                .map(|x| {
                    buffer
                        .cell(ratatui::layout::Position::new(x, starts.len() as u16))
                        .unwrap()
                        .symbol()
                        .chars()
                        .next()
                        .unwrap_or(' ')
                })
                .collect();
            assert_eq!(
                past.trim_end(),
                "",
                "the widget drew more rows than the port counted for {text:?}"
            );
        }
    }

    #[test]
    fn wrapped_rows_counts_word_wrapping_not_just_char_wrapping() {
        // Four width-6 words in a 10-col pane pack one per row → 4 rows, even though the
        // 27-column line char-wraps to only 3. The scroll clamp must use the larger count.
        assert_eq!(wrapped_rows("aaaaaa aaaaaa aaaaaa aaaaaa", 10), 4);
        // A single over-long word is broken like char wrapping.
        assert_eq!(wrapped_rows(&"x".repeat(100), 25), 4);
        // Words that pack flush share rows.
        assert_eq!(wrapped_rows("ab cd ef", 8), 1); // "ab cd ef" = 8 cols, fits exactly
        // Short / empty are one row, and an unmeasured (zero) width is laid out as one column.
        assert_eq!(wrapped_rows("hello", 80), 1);
        assert_eq!(wrapped_rows("", 80), 1);
        assert_eq!(wrapped_rows("anything", 0), wrapped_rows("anything", 1));
    }

    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }
    }

    /// Wide, clustered, zero-width, breakable and control text, plus plain words.
    const UNITS: [&str; 18] = [
        "a",
        "bc",
        "word",
        " ",
        "   ",
        "-",
        "汉",
        "字",
        "e\u{301}",
        "\u{301}",
        "👩\u{200d}💻",
        "🇩🇪",
        "\u{200b}",
        "\u{a0}",
        "ｶﾞ",
        "\t",
        "\u{1b}",
        "é",
    ];

    fn random_line(rng: &mut Rng) -> Line<'static> {
        let spans = (0..rng.below(4)).map(|_| {
            let text: String = (0..rng.below(7))
                .map(|_| UNITS[rng.below(UNITS.len())])
                .collect();
            Span::raw(text)
        });
        Line::from(spans.collect::<Vec<_>>())
    }

    /// What the overlay draws: its own column, then the line.
    fn with_lead(line: &Line<'static>, lead: Lead) -> Line<'static> {
        let glyph = match lead {
            Lead::None => return line.clone(),
            Lead::Blank => " ",
            Lead::Glyph => "▶",
        };
        let mut drawn = line.clone();
        drawn.spans.insert(0, Span::raw(glyph));
        drawn
    }

    /// Render through the real widget, one string of non-blank symbols per row.
    fn drawn_rows(lines: Vec<Line<'static>>, width: u16, height: u16) -> Vec<String> {
        // Wider than the drawn area, because the widget lets a row with a wide glyph overhang it.
        let columns = width + 2;
        let mut buffer = Buffer::empty(Rect::new(0, 0, columns, height));
        Paragraph::new(Text::from(lines))
            .wrap(Wrap { trim: false })
            .render(Rect::new(0, 0, width, height), &mut buffer);
        (0..height)
            .map(|y| {
                (0..columns)
                    .map(|x| buffer[(x, y)].symbol())
                    .filter(|symbol| !symbol.trim().is_empty())
                    .collect()
            })
            .collect()
    }

    /// Every row count and row start must be the widget's own, for any mix of graphemes, span
    /// boundaries, widths and overlay columns.
    #[test]
    fn wrapped_rows_match_the_widget_for_any_mix_of_graphemes() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        for case in 0..20_000 {
            let line = random_line(&mut rng);
            let width = 1 + rng.below(12) as u16;
            let lead = [Lead::None, Lead::Blank, Lead::Glyph][rng.below(3)];
            let context = format!("case {case}: {line:?} at {width} behind {lead:?}");

            let starts = row_starts(&line, width as usize, lead);
            let drawn = drawn_rows(
                vec![with_lead(&line, lead), Line::raw("█")],
                width,
                starts.len() as u16 + 3,
            );
            assert_eq!(
                drawn.iter().position(|row| row.contains('█')),
                Some(starts.len()),
                "the next line must start where the count says: {context}"
            );

            let text: Vec<char> = line
                .spans
                .iter()
                .flat_map(|span| span.content.chars())
                .filter(|c| *c == '\t' || !c.is_control())
                .collect();
            if width == 1 {
                continue; // no wide glyph is drawn at all, so the rows' text is not comparable
            }
            // Blanks and zero-width marks may be dropped or drawn; every other char must be on the
            // row its index says.
            let visible = |c: &char| {
                !c.is_whitespace() && !matches!(c, '\u{301}' | '\u{200b}' | '\u{200d}' | '▶')
            };
            for (row, &start) in starts.iter().enumerate() {
                let end = starts.get(row + 1).copied().unwrap_or(text.len());
                assert_eq!(
                    drawn[row].chars().filter(visible).collect::<String>(),
                    text[start..end]
                        .iter()
                        .filter(|c| visible(c))
                        .collect::<String>(),
                    "row {row} of {context}"
                );
            }
        }
    }

    #[test]
    fn a_wrap_index_locates_every_row_of_every_line() {
        let mut rng = Rng(0x2545_f491_4f6c_dd1d);
        for _ in 0..500 {
            let lines: Vec<Line> = (0..rng.below(9)).map(|_| random_line(&mut rng)).collect();
            let width = 1 + rng.below(12) as u16;
            let marked = (rng.below(2) == 0).then(|| MarkedLines {
                marker: 1 + rng.below(9),
                start: 2,
                end: 1 + rng.below(6),
            });
            let index = Arc::new(WrapIndex::new(&lines, width, marked));
            assert!(index.fits(width, marked));
            assert!(!index.fits(width + 1, marked));
            let rows = RowMap::Wrapped(Arc::clone(&index));

            let mut row = 0;
            for (at, line) in lines.iter().enumerate() {
                assert_eq!(rows.row_of(at), row);
                for within in 0..index.row_starts(at, line).len() {
                    assert_eq!(rows.locate(row), (at, within));
                    row += 1;
                }
            }
            assert_eq!(rows.total(), row);
            assert_eq!(rows.row_of(lines.len()), row, "past the last line");
            assert_eq!(rows.locate(row), (lines.len(), 0), "past the last row");
            assert_eq!(rows.locate(row + 7), (lines.len(), 0));
        }
    }
}
