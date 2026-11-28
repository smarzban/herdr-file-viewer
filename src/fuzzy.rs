//! Fuzzy Matcher — case-insensitive subsequence search, ranked by the fzf algorithm.
//!
//! Provides [`match_and_rank`] to filter a list of root-relative path strings and return
//! the indices of those that match a query, ordered best-first (AC-3, AC-4, AC-6, AC-N3).
//! Scoring delegates to `nucleo-matcher` (fzf's algorithm: bonuses for consecutive letters
//! and for word starts). Pure function; no I/O.

use std::cmp::Reverse;
use std::collections::BTreeMap;

use nucleo_matcher::chars::to_lower_case;
use nucleo_matcher::{Config, Matcher, Utf32Str};

/// Returns the indices of `candidates` for which `query` is a case-insensitive subsequence
/// of the candidate's full path, ordered best-first. Case folding is Unicode simple case
/// folding (`É` matches `é`).
///
/// An empty `query` returns an empty `Vec` immediately (AC-2 backing).
///
/// # Scoring (AC-4)
///
/// A match whose query chars all land inside the basename (the part after the last `/`)
/// always outranks a match that needs directory characters. Inside each of those two tiers
/// the fzf score decides: letters typed in a row and letters at a word start rank higher.
/// Equal scores fall back to the shorter path, then to the original slice position.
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
    // Appending in traversal order preserves stable ties, and every phase stays cancellable.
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

/// Sort key, smallest first: directory-only tier, then higher fzf score, then shorter path.
type RankKey = (bool, Reverse<u16>, usize);

/// One query's matcher state, reused across every candidate of that query.
struct Scorer {
    matcher: Matcher,
    /// The query case-folded, as nucleo expects a pre-folded needle.
    needle: String,
    needle_buf: Vec<char>,
    haystack_buf: Vec<char>,
}

impl Scorer {
    fn new(query: &str) -> Self {
        // Path bonuses: a `/` starts a word. Normalization stays off, so `a` never matches `ä`.
        let mut config = Config::DEFAULT.match_paths();
        config.ignore_case = true;
        config.normalize = false;
        Self {
            matcher: Matcher::new(config),
            needle: query.chars().map(to_lower_case).collect(),
            needle_buf: Vec::new(),
            haystack_buf: Vec::new(),
        }
    }

    /// `Some(key)` when the query is a case-insensitive subsequence of `path`.
    fn rank_key(&mut self, path: &str) -> Option<RankKey> {
        let basename = path.rfind('/').map_or(path, |i| &path[i + 1..]);
        // A basename match is already a full-path match, so it never scans the directories.
        let (directory_only, score) = match self.score(basename) {
            Some(score) => (false, score),
            None => (true, self.score(path)?),
        };
        Some((directory_only, Reverse(score), path.len()))
    }

    fn score(&mut self, text: &str) -> Option<u16> {
        // An ASCII haystack only matches an ASCII needle, so the needle takes the same encoding.
        let needle = Utf32Str::new(&self.needle, &mut self.needle_buf);
        // nucleo folds the haystack itself and keeps camelCase word-start bonuses.
        let haystack = Utf32Str::new(text, &mut self.haystack_buf);
        self.matcher.fuzzy_match(haystack, needle)
    }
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
    fn fzf_ranking_keeps_the_character_matcher_tiers_and_stable_ties() {
        // Deliberately separate oracle for WHICH paths match and which tier they land in:
        // an allocating, char-based subsequence test over lowercased chars.
        fn subsequence(query: &[char], path: &str) -> bool {
            let folded: Vec<char> = path.chars().map(to_lower_case).collect();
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
        ];
        let paths: Vec<String> = parts
            .iter()
            .flat_map(|a| parts.iter().map(move |b| format!("{a}/{b}.rs")))
            .collect();
        for query in [
            "", "m", "M", "sr", "modrs", "ó", "日", "🦀", "e\u{301}", "missing", "a_b", "R",
        ] {
            let folded: Vec<char> = query.chars().map(to_lower_case).collect();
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
