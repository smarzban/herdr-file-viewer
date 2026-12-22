//! Fuzzy Matcher — case-insensitive subsequence search with fzf-style scoring.
//!
//! Provides [`match_and_rank`] to filter a list of root-relative path strings and return
//! the indices of those that match a query, ordered best-first (AC-3, AC-4, AC-6, AC-N3).
//! Pure function; no I/O; std only (zero external dependencies, zero `unsafe`).

use std::cmp::Reverse;
use std::collections::BTreeMap;

// fzf v2-style scoring constants (path-oriented word boundaries).
const SCORE_MATCH: i32 = 16;
const SCORE_GAP_START: i32 = -3;
const SCORE_GAP_EXTENSION: i32 = -1;
const BONUS_BOUNDARY: i32 = 8;
const BONUS_BOUNDARY_DELIMITER: i32 = 9;
const BONUS_BOUNDARY_WHITE: i32 = 10;
const BONUS_CAMEL123: i32 = 7;
const BONUS_CONSECUTIVE: i32 = 4;
const BONUS_FIRST_CHAR_MULTIPLIER: i32 = 2;

/// Sentinel lower than any reachable score even after thousands of gap extensions.
const NEG_INF: i32 = i32::MIN / 4;

/// Maximum DP work (`window_len * needle_len`) per candidate before falling back to linear-time
/// greedy window scoring, keeping worst-case time bounded on adversarial path lengths.
const MAX_DP_CELLS: usize = 65_536;

/// Returns the indices of `candidates` for which `query` is a case-insensitive subsequence
/// of the candidate's full path, ordered best-first. Case folding covers ASCII and single-char
/// Unicode lowercase folds (`É` matches `é`, `ẞ` matches `ß`).
///
/// An empty `query` returns an empty `Vec` immediately (AC-2 backing).
///
/// # Scoring (AC-4)
///
/// A match whose query chars all land inside the basename (the part after the last `/`)
/// always outranks a match that needs directory characters. Inside each of those two tiers,
/// fzf-style scoring decides: consecutive characters and word-start boundaries (`/`, `_`,
/// `-`, `.`, whitespace, camelCase) rank higher. Equal scores fall back to the shorter path,
/// then to the original slice position.
pub fn match_and_rank(query: &str, candidates: &[String]) -> Vec<usize> {
    match_and_rank_cancellable(query, candidates, || false).unwrap_or_default()
}

/// The worker can abandon an obsolete query without finishing a full scan. `None` means
/// cancellation, never an empty result for a query that completed.
pub(crate) fn match_and_rank_cancellable(
    query: &str,
    candidates: &[String],
    cancelled: impl Fn() -> bool,
) -> Option<Vec<usize>> {
    if query.is_empty() {
        return Some(Vec::new());
    }

    let mut scorer = Scorer::new(query);
    // Group by rank key instead of comparison-sorting millions of (index, key) pairs.
    // Appending in traversal order preserves stable ties, and every phase remains cancellable.
    let mut groups: BTreeMap<RankKey, Vec<usize>> = BTreeMap::new();
    let mut total = 0;
    for (idx, path) in candidates.iter().enumerate() {
        if idx % 64 == 0 && cancelled() {
            return None;
        }
        if let Some(key) = scorer.rank_key(path) {
            groups.entry(key).or_default().push(idx);
            total += 1;
        }
    }
    if cancelled() {
        return None;
    }

    let mut ranked = Vec::with_capacity(total);
    for group in groups.into_values() {
        for chunk in group.chunks(64) {
            if cancelled() {
                return None;
            }
            ranked.extend_from_slice(chunk);
        }
    }
    Some(ranked)
}

/// Sort key, smallest first: directory-only tier, then higher fzf-style score, then shorter path.
type RankKey = (bool, Reverse<i32>, usize);

/// Single-character, idempotent Unicode case fold using `std` only.
///
/// Leaves multi-char expansions (such as U+0130 `İ` → `i` + combining dot) untouched so character
/// positions stay 1-to-1 and every folded character maps to itself (`fold_char(fold_char(c)) ==
/// fold_char(c)`). Normalization is intentionally off so `a` never matches `ä`.
fn fold_char(c: char) -> char {
    if c.is_ascii() {
        return c.to_ascii_lowercase();
    }
    let mut lc = c.to_lowercase();
    if lc.len() == 1 {
        lc.next().unwrap_or(c)
    } else {
        c
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CharClass {
    White,
    Delimiter,
    NonWord,
    Lower,
    Upper,
    Digit,
}

fn bonus_for(prev: Option<CharClass>, curr: CharClass) -> i32 {
    if !matches!(curr, CharClass::Lower | CharClass::Upper | CharClass::Digit) {
        return 0;
    }
    match prev {
        None | Some(CharClass::Delimiter) => BONUS_BOUNDARY_DELIMITER,
        Some(CharClass::White) => BONUS_BOUNDARY_WHITE,
        Some(CharClass::NonWord) => BONUS_BOUNDARY,
        Some(CharClass::Lower) if curr == CharClass::Upper => BONUS_CAMEL123,
        Some(CharClass::Lower | CharClass::Upper) if curr == CharClass::Digit => BONUS_CAMEL123,
        _ => 0,
    }
}

trait Token: Copy + Eq {
    fn folded(self) -> Self;
    fn class(self) -> CharClass;
}

impl Token for u8 {
    #[inline]
    fn folded(self) -> Self {
        self.to_ascii_lowercase()
    }

    #[inline]
    fn class(self) -> CharClass {
        match self {
            b'/' | b'\\' => CharClass::Delimiter,
            b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' => CharClass::White,
            b'a'..=b'z' => CharClass::Lower,
            b'A'..=b'Z' => CharClass::Upper,
            b'0'..=b'9' => CharClass::Digit,
            _ => CharClass::NonWord,
        }
    }
}

impl Token for char {
    #[inline]
    fn folded(self) -> Self {
        fold_char(self)
    }

    #[inline]
    fn class(self) -> CharClass {
        if self.is_ascii() {
            return (self as u8).class();
        }
        if self.is_whitespace() {
            CharClass::White
        } else if self.is_lowercase() {
            CharClass::Lower
        } else if self.is_uppercase() {
            CharClass::Upper
        } else if self.is_numeric() {
            CharClass::Digit
        } else if self.is_alphabetic() {
            CharClass::Lower
        } else {
            CharClass::NonWord
        }
    }
}

/// Reusable scratch buffers for scoring one query across all candidates without per-candidate
/// heap allocations.
struct Scorer {
    ascii_needle: Option<Vec<u8>>,
    char_needle: Vec<char>,
    haystack_chars: Vec<char>,
    first_pos: Vec<usize>,
    last_pos: Vec<usize>,
    bonuses: Vec<i32>,
    m_prev: Vec<i32>,
    c_prev: Vec<i32>,
    m_curr: Vec<i32>,
    c_curr: Vec<i32>,
}

impl Scorer {
    fn new(query: &str) -> Self {
        let ascii_needle = query
            .is_ascii()
            .then(|| query.bytes().map(|b| b.to_ascii_lowercase()).collect());
        let char_needle = query.chars().map(fold_char).collect();
        Self {
            ascii_needle,
            char_needle,
            haystack_chars: Vec::new(),
            first_pos: Vec::new(),
            last_pos: Vec::new(),
            bonuses: Vec::new(),
            m_prev: Vec::new(),
            c_prev: Vec::new(),
            m_curr: Vec::new(),
            c_curr: Vec::new(),
        }
    }

    /// `Some(key)` when the query is a case-insensitive subsequence of `path`.
    fn rank_key(&mut self, path: &str) -> Option<RankKey> {
        let basename = path.rfind('/').map_or(path, |i| &path[i + 1..]);
        // A basename match is already a full-path match, so skip scanning the directory prefix.
        let (directory_only, score) = match self.score_str(basename) {
            Some(score) => (false, score),
            None => (true, self.score_str(path)?),
        };
        Some((directory_only, Reverse(score), path.len()))
    }

    fn score_str(&mut self, text: &str) -> Option<i32> {
        // Use the zero-decoding byte path only when BOTH query and haystack are pure ASCII, so
        // non-ASCII characters that fold to ASCII (e.g. U+212A Kelvin sign → `k`) and multi-byte
        // UTF-8 gap lengths are always handled on true Unicode scalar indices.
        if text.is_ascii()
            && let Some(needle) = self.ascii_needle.take()
        {
            let score = self.score_slice(text.as_bytes(), &needle);
            self.ascii_needle = Some(needle);
            return score;
        }
        // Fast streaming rejection before copying chars into `haystack_chars`.
        if !is_char_subsequence(&self.char_needle, text) {
            return None;
        }
        self.haystack_chars.clear();
        self.haystack_chars.extend(text.chars());
        let haystack = std::mem::take(&mut self.haystack_chars);
        let needle = std::mem::take(&mut self.char_needle);
        let score = self.score_slice(&haystack, &needle);
        self.haystack_chars = haystack;
        self.char_needle = needle;
        score
    }

    /// Score `needle` (already case-folded) against `haystack` (original case preserved for
    /// camelCase bonuses). Returns `None` if `needle` is not a subsequence of `haystack`.
    fn score_slice<T: Token>(&mut self, haystack: &[T], needle: &[T]) -> Option<i32> {
        let n = needle.len();
        if n == 0 || n > haystack.len() {
            return None;
        }

        // Single-character fast path: no DP buffers needed.
        if n == 1 {
            let target = needle[0];
            let mut best: Option<i32> = None;
            let mut prev = None;
            for &ch in haystack {
                let curr = ch.class();
                if ch.folded() == target {
                    let s = SCORE_MATCH + bonus_for(prev, curr) * BONUS_FIRST_CHAR_MULTIPLIER;
                    best = Some(best.map_or(s, |b| b.max(s)));
                }
                prev = Some(curr);
            }
            return best;
        }

        // Forward prefilter: reject non-matches immediately and record earliest match positions.
        self.first_pos.clear();
        let mut ni = 0;
        for (j, &ch) in haystack.iter().enumerate() {
            if ch.folded() == needle[ni] {
                self.first_pos.push(j);
                ni += 1;
                if ni == n {
                    break;
                }
            }
        }
        if ni < n {
            return None;
        }

        // Backward scan: find latest valid match position for each needle character to bound the
        // DP window to `[first_pos[0]..=last_pos[n - 1]]`.
        self.last_pos.resize(n, 0);
        let win_start = self.first_pos[0];
        let mut rev_ni = n;
        for j in (win_start..haystack.len()).rev() {
            if haystack[j].folded() == needle[rev_ni - 1] {
                rev_ni -= 1;
                self.last_pos[rev_ni] = j;
                if rev_ni == 0 {
                    break;
                }
            }
        }
        let win_end = self.last_pos[n - 1];
        let win_len = win_end - win_start + 1;

        if win_len.saturating_mul(n) > MAX_DP_CELLS {
            return Some(self.score_greedy(haystack, needle));
        }

        let win = &haystack[win_start..=win_end];
        self.bonuses.clear();
        self.bonuses.reserve(win_len);
        let mut prev = win_start.checked_sub(1).map(|p| haystack[p].class());
        for &ch in win {
            let curr = ch.class();
            self.bonuses.push(bonus_for(prev, curr));
            prev = Some(curr);
        }

        // Row 0: match `needle[0]`.
        self.m_prev.resize(win_len, NEG_INF);
        self.m_prev.fill(NEG_INF);
        self.c_prev.resize(win_len, 0);
        self.c_prev.fill(0);
        let first_end = self.last_pos[0] - win_start;
        for (j, &ch) in win.iter().enumerate().take(first_end + 1) {
            if ch.folded() == needle[0] {
                let b = self.bonuses[j];
                self.m_prev[j] = SCORE_MATCH + b * BONUS_FIRST_CHAR_MULTIPLIER;
                self.c_prev[j] = b;
            }
        }

        // Rows 1..n: exact 1D Smith-Waterman DP (no 2D matrix required since we only need score).
        self.m_curr.resize(win_len, NEG_INF);
        self.c_curr.resize(win_len, 0);
        for (i, &target) in needle.iter().enumerate().skip(1) {
            self.m_curr.fill(NEG_INF);
            self.c_curr.fill(0);
            let prev_first = self.first_pos[i - 1] - win_start;
            let curr_first = self.first_pos[i] - win_start;
            let curr_last = self.last_pos[i] - win_start;
            let mut best_gap = NEG_INF;

            for (j, &ch) in win
                .iter()
                .enumerate()
                .take(curr_last + 1)
                .skip(prev_first + 1)
            {
                if j >= prev_first + 2 {
                    if best_gap > NEG_INF {
                        best_gap += SCORE_GAP_EXTENSION;
                    }
                    let cand = self.m_prev[j - 2];
                    if cand > NEG_INF {
                        best_gap = best_gap.max(cand + SCORE_GAP_START);
                    }
                }
                if j >= curr_first && ch.folded() == target {
                    let b = self.bonuses[j];
                    let mut best_score = NEG_INF;
                    let mut best_consec = 0;

                    let prev_adj = self.m_prev[j - 1];
                    if prev_adj > NEG_INF {
                        let run_bonus = self.c_prev[j - 1].max(BONUS_CONSECUTIVE).max(b);
                        best_score = prev_adj + SCORE_MATCH + run_bonus;
                        best_consec = run_bonus;
                    }
                    if best_gap > NEG_INF {
                        let gap_score = best_gap + SCORE_MATCH + b;
                        if gap_score > best_score {
                            best_score = gap_score;
                            best_consec = b;
                        }
                    }
                    self.m_curr[j] = best_score;
                    self.c_curr[j] = best_consec;
                }
            }
            std::mem::swap(&mut self.m_prev, &mut self.m_curr);
            std::mem::swap(&mut self.c_prev, &mut self.c_curr);
        }

        let last_first = self.first_pos[n - 1] - win_start;
        let last_end = self.last_pos[n - 1] - win_start;
        self.m_prev[last_first..=last_end]
            .iter()
            .copied()
            .max()
            .filter(|&s| s > NEG_INF)
    }

    /// Linear-time fallback for oversized `(window_len, needle_len)` pairs: tighten the greedy
    /// forward match backward from `first_pos[n - 1]` and evaluate the same scoring constants.
    fn score_greedy<T: Token>(&mut self, haystack: &[T], needle: &[T]) -> i32 {
        let n = needle.len();
        let end = self.first_pos[n - 1];
        let start = self.first_pos[0];
        self.last_pos.resize(n, 0);
        let mut ni = n;
        for j in (start..=end).rev() {
            if haystack[j].folded() == needle[ni - 1] {
                ni -= 1;
                self.last_pos[ni] = j;
                if ni == 0 {
                    break;
                }
            }
        }
        score_positions(haystack, &self.last_pos[..n])
    }
}

fn score_positions<T: Token>(haystack: &[T], positions: &[usize]) -> i32 {
    let mut score = 0i32;
    let mut consec_bonus = 0i32;
    let mut prev_pos: Option<usize> = None;
    for (i, &pos) in positions.iter().enumerate() {
        let prev_class = pos.checked_sub(1).map(|p| haystack[p].class());
        let b = bonus_for(prev_class, haystack[pos].class());
        if i == 0 {
            score = score.saturating_add(SCORE_MATCH + b * BONUS_FIRST_CHAR_MULTIPLIER);
            consec_bonus = b;
        } else if prev_pos == Some(pos - 1) {
            let run_bonus = consec_bonus.max(BONUS_CONSECUTIVE).max(b);
            score = score.saturating_add(SCORE_MATCH + run_bonus);
            consec_bonus = run_bonus;
        } else {
            let gap = i32::try_from(pos - prev_pos.unwrap() - 1).unwrap_or(i32::MAX);
            let penalty =
                SCORE_GAP_START.saturating_add((gap - 1).saturating_mul(SCORE_GAP_EXTENSION));
            score = score
                .saturating_add(penalty)
                .saturating_add(SCORE_MATCH + b);
            consec_bonus = b;
        }
        prev_pos = Some(pos);
    }
    score
}

fn is_char_subsequence(needle: &[char], haystack: &str) -> bool {
    let mut chars = haystack.chars();
    for &ch in needle {
        if !chars.any(|c| fold_char(c) == ch) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn a_superseded_match_stops_before_scanning_all_candidates() {
        let paths = vec!["src/module.rs".into(); 10_000];
        let checks = Cell::new(0);
        let result = match_and_rank_cancellable("m", &paths, || {
            checks.set(checks.get() + 1);
            checks.get() == 3
        });
        assert!(result.is_none());
        assert_eq!(checks.get(), 3);
    }

    #[test]
    fn fold_char_is_idempotent_for_every_unicode_scalar() {
        for c in '\0'..=char::MAX {
            let folded = fold_char(c);
            assert_eq!(
                fold_char(folded),
                folded,
                "fold_char must be idempotent for U+{:04X} ({c:?})",
                c as u32
            );
        }
    }

    #[test]
    fn lowercase_unicode_chars_always_match_themselves() {
        // Guards against the class of fold mismatch where a prefilter and scorer fold differently
        // on characters such as Greek final sigma (`ς`), micro sign (`µ`), or long s (`ſ`).
        for c in ['ς', 'µ', 'ſ', 'ß', 'é', 'ü', 'İ', 'σ', 'Ω', 'K'] {
            let path = format!("dir/{c}_file.rs");
            let query = c.to_string();
            assert_eq!(
                match_and_rank(&query, std::slice::from_ref(&path)),
                vec![0],
                "query {query:?} must match {path:?}"
            );
        }
        // Multi-char sequences containing tricky lowercase letters.
        assert_eq!(match_and_rank("πς", &["προς.rs".into()]), vec![0]);
        assert_eq!(match_and_rank("µg", &["µ-g.rs".into()]), vec![0]);
        assert_eq!(match_and_rank("µs", &["µs_data.rs".into()]), vec![0]);
        assert_eq!(match_and_rank("λόγος", &["λόγος_νέος.md".into()]), vec![0]);
        // AC-4 holds on non-ASCII basenames too.
        assert_eq!(
            match_and_rank("πς", &["πς/a.rs".into(), "dir/προς.rs".into()]),
            vec![1, 0],
            "basename hit must outrank directory-only hit on Greek final sigma"
        );
        // Kelvin sign (U+212A) folds to ASCII `k` consistently on ASCII query + non-ASCII path.
        assert_eq!(match_and_rank("k", &["dir/Kelvin.rs".into()]), vec![0]);
    }

    #[test]
    fn dp_score_matches_brute_force_optimal_alignment() {
        fn brute_force_best(haystack: &[char], needle: &[char]) -> Option<i32> {
            fn dfs(
                haystack: &[char],
                needle: &[char],
                ni: usize,
                start: usize,
                chosen: &mut Vec<usize>,
                best: &mut Option<i32>,
            ) {
                if ni == needle.len() {
                    let s = score_positions(haystack, chosen);
                    *best = Some(best.map_or(s, |b| b.max(s)));
                    return;
                }
                let remaining = needle.len() - ni - 1;
                for j in start..=(haystack.len() - 1 - remaining) {
                    if haystack[j].folded() == needle[ni] {
                        chosen.push(j);
                        dfs(haystack, needle, ni + 1, j + 1, chosen, best);
                        chosen.pop();
                    }
                }
            }
            if needle.is_empty() || needle.len() > haystack.len() {
                return None;
            }
            let mut best = None;
            let mut chosen = Vec::new();
            dfs(haystack, needle, 0, 0, &mut chosen, &mut best);
            best
        }

        let haystacks = [
            "asset_settings.rs",
            "a_b_ab.rs",
            "FileView_fv.rs",
            "foo/bar/baz",
            "x_y_z_xyz",
            "aa_a_aa",
            "v2_v20",
            "é_Été_é",
            "src/mod_m.rs",
        ];
        let queries = [
            "a", "set", "ab", "fv", "xyz", "aa", "v2", "été", "mm", "s/m", "rs", "z",
        ];

        for query in queries {
            let mut scorer = Scorer::new(query);
            let q_chars: Vec<char> = query.chars().map(fold_char).collect();
            for h in haystacks {
                let h_chars: Vec<char> = h.chars().collect();
                let expected = brute_force_best(&h_chars, &q_chars);
                let got = scorer.score_str(h);
                assert_eq!(got, expected, "query={query:?}, haystack={h:?}");
            }
        }
    }

    #[test]
    fn oversized_candidate_uses_greedy_fallback_without_panic() {
        // `win_len * n` exceeds `MAX_DP_CELLS` (2505 * 32 > 65_536), exercising `score_greedy`.
        let scattered = format!("{}t_x_x_x_x_n.rs", "a".repeat(2_500));
        let tight = format!("{}tn.rs", "a".repeat(2_500));
        let query = format!("{}tn", "a".repeat(30));
        assert!(tight.len() * query.len() > MAX_DP_CELLS);
        assert_eq!(match_and_rank(&query, &[scattered, tight]), vec![1, 0]);
    }

    #[test]
    fn fzf_ranking_keeps_the_character_matcher_tiers_and_stable_ties() {
        // Deliberately separate oracle for WHICH paths match and which tier they land in:
        // an allocating, char-based subsequence test over folded chars.
        fn subsequence(query: &[char], path: &str) -> bool {
            let folded: Vec<char> = path.chars().map(fold_char).collect();
            let mut at = 0;
            for c in query {
                while at < folded.len() && folded[at] != *c {
                    at += 1;
                }
                if at == folded.len() {
                    return false;
                }
                at += 1;
            }
            true
        }
        let parts = [
            "src",
            "Mód",
            "日本語",
            "module",
            "a_b",
            "🦀",
            "e\u{301}",
            "A",
            "\\x1b",
            "προς",
            "µs",
        ];
        let paths: Vec<String> = parts
            .iter()
            .flat_map(|a| parts.iter().map(move |b| format!("{a}/{b}.rs")))
            .collect();
        for query in [
            "", "m", "M", "sr", "modrs", "ó", "日", "🦀", "e\u{301}", "missing", "a_b", "R", "πς",
            "µs",
        ] {
            let folded: Vec<char> = query.chars().map(fold_char).collect();
            let tier = |path: &str| {
                let basename = path.rsplit('/').next().unwrap();
                !subsequence(&folded, basename)
            };
            let ranked = match_and_rank(query, &paths);

            let mut expected: Vec<usize> = (0..paths.len())
                .filter(|&i| !query.is_empty() && subsequence(&folded, &paths[i]))
                .collect();
            let mut got = ranked.clone();
            got.sort_unstable();
            expected.sort_unstable();
            assert_eq!(got, expected, "{query:?}: matched set");

            // AC-4: every basename hit comes before every directory-only hit.
            let tiers: Vec<bool> = ranked.iter().map(|&i| tier(&paths[i])).collect();
            assert!(tiers.is_sorted(), "{query:?}: tiers {tiers:?}");

            // Identical paths score identically, so they keep their input order.
            let mut dupes = paths.clone();
            dupes.extend(paths.iter().cloned());
            let order = match_and_rank(query, &dupes);
            for i in 0..paths.len() {
                let first = order.iter().position(|&x| x == i);
                let second = order.iter().position(|&x| x == i + paths.len());
                assert_eq!(first.is_some(), second.is_some());
                if let (Some(a), Some(b)) = (first, second) {
                    assert!(a < b, "{query:?}: duplicate of {i} ranked first");
                }
            }
        }
    }
}
