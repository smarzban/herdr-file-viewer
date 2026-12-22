use herdr_file_viewer::fuzzy::match_and_rank;

// (a) AC-3: case-insensitive subsequence matching
#[test]
fn subsequence_match_is_case_insensitive() {
    let candidates = vec!["src/App.rs".to_string(), "README.md".to_string()];
    // "app" is a case-insensitive subsequence of "src/App.rs"
    let result = match_and_rank("app", &candidates);
    assert!(result.contains(&0), "app should match src/App.rs (index 0)");
    assert!(!result.contains(&1), "app should not match README.md");
}

#[test]
fn non_subsequence_does_not_match() {
    let candidates = vec!["src/main.rs".to_string()];
    // "xyz" is not a subsequence of "src/main.rs"
    let result = match_and_rank("xyz", &candidates);
    assert!(result.is_empty(), "xyz should not match src/main.rs");
}

// (b) AC-4: basename weighting — basename hit ranks before directory-only hit
#[test]
fn basename_hit_ranks_before_directory_only_hit() {
    // "src/app.rs": "app" matches the basename "app.rs" directly
    // "apple/x.rs": "app" matches via directory characters only
    let candidates = vec![
        "src/app.rs".to_string(), // index 0 — basename hit
        "apple/x.rs".to_string(), // index 1 — directory-only hit
    ];
    let result = match_and_rank("app", &candidates);
    assert_eq!(result.len(), 2, "both paths should match");
    assert_eq!(result[0], 0, "src/app.rs (basename hit) must rank first");
    assert_eq!(result[1], 1, "apple/x.rs (dir hit) must rank second");
}

#[test]
fn basename_hit_ranks_first_regardless_of_candidate_order() {
    // Same paths, reversed in the slice — ranking must still prefer the basename hit
    let candidates = vec![
        "apple/x.rs".to_string(), // index 0 — directory-only hit
        "src/app.rs".to_string(), // index 1 — basename hit
    ];
    let result = match_and_rank("app", &candidates);
    assert_eq!(result.len(), 2, "both paths should match");
    assert_eq!(result[0], 1, "src/app.rs (basename hit) must rank first");
    assert_eq!(result[1], 0, "apple/x.rs (dir hit) must rank second");
}

// (c) AC-2 backing: empty query → empty Vec
#[test]
fn empty_query_returns_empty_vec() {
    let candidates = vec!["src/main.rs".to_string(), "README.md".to_string()];
    let result = match_and_rank("", &candidates);
    assert!(result.is_empty(), "empty query must return empty Vec");
}

// (d) AC-6: query that matches nothing → empty Vec
#[test]
fn query_matching_nothing_returns_empty_vec() {
    let candidates = vec!["src/main.rs".to_string(), "Cargo.toml".to_string()];
    let result = match_and_rank("zzzzz", &candidates);
    assert!(result.is_empty(), "no-match query must return empty Vec");
}

// (e) AC-N3: a string in neither path is not matched
#[test]
fn string_in_neither_path_does_not_match() {
    let candidates = vec!["src/tree.rs".to_string(), "src/render.rs".to_string()];
    // "xyz" appears in neither path
    let result = match_and_rank("xyz", &candidates);
    assert!(
        result.is_empty(),
        "xyz is in neither path and must not match"
    );
}

// Additional: subsequence ordering — "apprs" matches "src/app.rs" (chars in order, not adjacent)
#[test]
fn non_adjacent_subsequence_matches() {
    let candidates = vec!["src/app.rs".to_string()];
    let result = match_and_rank("apprs", &candidates);
    assert_eq!(result, vec![0], "apprs is a subsequence of src/app.rs");
}

// Additional: deterministic ordering — same input always produces same output
#[test]
fn result_is_deterministic() {
    let candidates = vec!["src/app.rs".to_string(), "apple/x.rs".to_string()];
    let a = match_and_rank("app", &candidates);
    let b = match_and_rank("app", &candidates);
    assert_eq!(a, b, "result must be deterministic");
}

// fzf-style scoring: letters typed in a row outrank a shorter path whose letters are scattered.
#[test]
fn consecutive_letters_outrank_a_shorter_scattered_match() {
    let candidates = vec!["sweet.rs".to_string(), "settings.rs".to_string()];
    let result = match_and_rank("set", &candidates);
    assert_eq!(result, vec![1, 0], "settings.rs must rank above sweet.rs");
}

// fzf-style scoring: a word-start hit outranks a mid-word hit of the same length.
#[test]
fn word_start_letters_outrank_mid_word_letters() {
    let candidates = vec!["oxfvx.rs".to_string(), "file_view.rs".to_string()];
    let result = match_and_rank("fv", &candidates);
    assert_eq!(result, vec![1, 0], "file_view.rs must rank above oxfvx.rs");
}

// fzf-style scoring: camelCase word starts outrank scattered/mid-word hits, and word-start
// prefixes outrank embedded substrings (e.g. `src/config.rs` over `.editorconfig`).
#[test]
fn word_start_and_camel_case_outrank_mid_word_substrings() {
    let candidates = vec![".editorconfig".to_string(), "src/config.rs".to_string()];
    assert_eq!(
        match_and_rank("conf", &candidates),
        vec![1, 0],
        "src/config.rs must rank above .editorconfig"
    );

    let camel = vec!["oxfvx.rs".to_string(), "FileView.rs".to_string()];
    assert_eq!(
        match_and_rank("fv", &camel),
        vec![1, 0],
        "FileView.rs camelCase start must rank above oxfvx.rs"
    );
}

// Case folding covers non-ASCII letters too without normalizing accents (`a` never matches `ä`).
#[test]
fn non_ascii_letters_match_case_insensitively() {
    let candidates = vec!["docs/ÉTÉ.md".to_string(), "docs/äpfel.md".to_string()];
    assert_eq!(match_and_rank("été", &candidates), vec![0]);
    assert!(
        match_and_rank("a", &candidates).is_empty(),
        "normalization stays off: ASCII `a` must not match `ä`"
    );
}

// "settings" must put settings.json above a script whose path only scatters those letters.
#[test]
fn settings_query_ranks_settings_json_above_git_init_gate_script() {
    let candidates = vec![
        "hooks/tests/test_git_init_gate.sh".to_string(),
        "settings.json".to_string(),
        "hooks/settings.json".to_string(),
    ];
    let result = match_and_rank("settings", &candidates);
    assert_eq!(result, vec![1, 2, 0]);
}

// Equal scores break ties by shorter total path length, regardless of candidate order.
#[test]
fn equal_score_ties_break_by_shorter_path() {
    let candidates = vec![
        "deep/nested/dir/settings.json".to_string(),
        "a/settings.json".to_string(),
        "settings.json".to_string(),
    ];
    assert_eq!(
        match_and_rank("settings", &candidates),
        vec![2, 1, 0],
        "shorter path must win when basename scores are identical"
    );
}

// Distinct paths with identical tier, score, and path length keep their input order.
#[test]
fn equal_score_and_length_ties_preserve_input_order() {
    let candidates = vec!["beta/config.rs".to_string(), "alfa/config.rs".to_string()];
    assert_eq!(
        match_and_rank("conf", &candidates),
        vec![0, 1],
        "equal score and equal length must preserve input order"
    );
}
