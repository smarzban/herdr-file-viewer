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

    // Longer basename with consecutive "settings" outranks a shorter basename with scattered letters.
    let scattered_vs_run = vec![
        "sxet_tinxgs.rs".to_string(),
        "app_settings.json".to_string(),
    ];
    assert_eq!(
        match_and_rank("settings", &scattered_vs_run),
        vec![1, 0],
        "consecutive settings run must beat shorter scattered basename"
    );
}

// fzf-style scoring: each inner word-start bonus (`_`, `-`, `.`, camelCase, letter->digit, space,
// and `/`) independently beats an equal-length, equal-prefix, equal-gap mid-word match.
#[test]
fn word_start_bonuses_outrank_mid_word_matches() {
    // Separator boundaries (`_`, `-`, `.`) with identical prefix, gap, and length.
    for sep in ['_', '-', '.'] {
        let candidates = vec!["filexview.rs".to_string(), format!("file{sep}view.rs")];
        assert_eq!(
            match_and_rank("fv", &candidates),
            vec![1, 0],
            "separator {sep:?} boundary must outrank mid-word match"
        );
    }

    // camelCase boundary with identical prefix, gap, and length.
    assert_eq!(
        match_and_rank("fv", &["fileview.rs".into(), "fileView.rs".into()]),
        vec![1, 0],
        "camelCase word start must outrank lowercase mid-word match"
    );

    // Letter-to-digit boundary (`x2`) vs digit-to-digit (`12`) with identical prefix, gap, length.
    assert_eq!(
        match_and_rank("a2", &["a12.rs".into(), "ax2.rs".into()]),
        vec![1, 0],
        "letter->digit transition must outrank digit->digit"
    );

    // Whitespace boundary with identical prefix, gap, and length.
    assert_eq!(
        match_and_rank("fv", &["filexview.rs".into(), "file view.rs".into()]),
        vec![1, 0],
        "after-space word start must outrank mid-word match"
    );

    // Path delimiter (`/`) boundary in directory-only matches with identical prefix, gap, length.
    assert_eq!(
        match_and_rank("ac", &["axbc/z.rs".into(), "ax/c/z.rs".into()]),
        vec![1, 0],
        "after-slash segment start must outrank mid-segment match"
    );

    // Start-of-name prefix must beat both an embedded substring and an after-space match.
    assert_eq!(
        match_and_rank("conf", &[".editorconfig".into(), "src/config.rs".into()]),
        vec![1, 0],
        "src/config.rs must rank above .editorconfig"
    );
    assert_eq!(
        match_and_rank("report", &["Old report.md".into(), "report.md".into()]),
        vec![1, 0],
        "start-of-name prefix report.md must outrank after-space Old report.md"
    );
}

// Exact run-bonus DP tracking: a competing alignment with a stronger consecutive run bonus
// (`b` + `UILDer`) must not be discarded at `e` before overtaking on `r`.
#[test]
fn stronger_consecutive_run_bonus_overtakes_earlier_prefix_on_repeated_letters() {
    let candidates = vec!["buildxxxer.rs".to_string(), "buildUILDer.rs".to_string()];
    assert_eq!(
        match_and_rank("builder", &candidates),
        vec![1, 0],
        "buildUILDer.rs (166) must outrank buildxxxer.rs (165)"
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
