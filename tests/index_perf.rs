//! File Index + Fuzzy Matcher scaling guards (AC-21, AC-22).
//!
//! Instead of absolute ms budgets (which flake on a loaded CI runner and miss the thing that
//! matters — an O(n²) regression), these assert **relative scaling**: warm up once, then run
//! interleaved N / 2N pairs and assert `min(time(2N)) < 4.0 × min(time(N))` (roughly linear, with
//! slack for allocator/cache effects). Taking the minimum across interleaved pairs rejects
//! one-sided CI scheduler / antivirus jitter while still failing on a super-linear regression
//! (which is ≥4× slower on every sample). Modelled on the `render.rs` exemplar (`mul_f32(1.5)`).

mod common;

use common::TempDir;
use herdr_file_viewer::{fuzzy, index};
use std::fs;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// N for the scaling pair. 200 dirs × 100 files = 20,000 files; 2N = 400 × 100 = 40,000. Large
/// enough that the base timing is ~tens of ms (robust against scheduler jitter when the full
/// suite runs in parallel), cheap enough for the default lane.
const DIRS: usize = 200;
const FILES_PER_DIR: usize = 100;

/// Number of interleaved (N, 2N) measurement pairs after warmup. Noise is one-sided (preemption,
/// filesystem/AV spikes only add latency), so the minimum across 3 pairs recovers the true
/// scaling ratio without letting a single stall trip the assertion.
const SAMPLES: usize = 3;

/// Serialize the scaling tests in this binary so one test's CPU/disk burst cannot skew the other's
/// wall-clock ratio.
static TIMING_LOCK: Mutex<()> = Mutex::new(());

/// Slack factor: 2N work may take more than 2× wall-clock (allocator/cache effects, a second
/// copy in memory, scheduling jitter under parallel test load), but an O(n²) regression blows
/// well past this. 4.0× keeps the test stable on a loaded CI lane while still catching the
/// regressions that matter. Mirrors `mul_f32(1.5)` from `render.rs`.
const RATIO_SLACK: f32 = 4.0;

/// A minimum base time below which the ratio is meaningless (sub-millisecond timings are
/// dominated by scheduler noise). If the N-side timing is below this, the bound falls back to a
/// safe absolute floor so a jitter spike on the 2N side can't trip the ratio.
const MIN_BASE: Duration = Duration::from_millis(15);

/// `elapsed * factor`, the form used by the `render.rs` exemplar (`timeout.mul_f32(1.5)`).
fn scaled(elapsed: Duration, factor: f32) -> Duration {
    Duration::from_secs_f32(elapsed.as_secs_f32() * factor)
}

/// Measure `op_n` and `op_2n` after one warmup pass using [`SAMPLES`] interleaved pairs, returning
/// `(best_n, best_2n)` — the minimum duration observed for each size.
fn measure_pair<RN, R2N>(
    mut op_n: impl FnMut() -> RN,
    mut op_2n: impl FnMut() -> R2N,
) -> (Duration, Duration, RN, R2N) {
    // Warm up caches (OS dentries/inodes, allocator arenas) before sampling.
    let mut last_n = op_n();
    let mut last_2n = op_2n();

    let mut best_n = Duration::MAX;
    let mut best_2n = Duration::MAX;
    for i in 0..SAMPLES {
        if i % 2 == 0 {
            let t = Instant::now();
            last_n = op_n();
            best_n = best_n.min(t.elapsed());

            let t = Instant::now();
            last_2n = op_2n();
            best_2n = best_2n.min(t.elapsed());
        } else {
            let t = Instant::now();
            last_2n = op_2n();
            best_2n = best_2n.min(t.elapsed());

            let t = Instant::now();
            last_n = op_n();
            best_n = best_n.min(t.elapsed());
        }
    }
    (best_n, best_2n, last_n, last_2n)
}

/// Build a synthetic tree of `dirs × files_per_dir` files under `root`.
fn build_tree(root: &std::path::Path, dirs: usize, files_per_dir: usize) {
    for d in 0..dirs {
        let sub = root.join(format!("pkg{d:03}"));
        fs::create_dir_all(&sub).unwrap();
        for f in 0..files_per_dir {
            fs::write(sub.join(format!("module_{f:03}.rs")), "// placeholder").unwrap();
        }
    }
}

/// Build the matching candidate path list in memory for the pure fuzzy-matcher scaling test so it
/// does not churn 60,000 temp files on disk.
fn build_candidates(dirs: usize, files_per_dir: usize) -> Vec<String> {
    let mut out = Vec::with_capacity(dirs * files_per_dir);
    for d in 0..dirs {
        for f in 0..files_per_dir {
            out.push(format!("pkg{d:03}/module_{f:03}.rs"));
        }
    }
    out
}

/// `index::build` scales roughly linearly in the file count. Doubling the tree must not blow up
/// super-linearly. Guards the AC-21 open budget via a ratio, not an absolute ms.
#[test]
fn index_build_scales_linearly() {
    let _guard = TIMING_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let dir_n = TempDir::new();
    build_tree(dir_n.path(), DIRS, FILES_PER_DIR);

    let dir_2n = TempDir::new();
    build_tree(dir_2n.path(), DIRS * 2, FILES_PER_DIR);

    let (elapsed_n, elapsed_2n, candidates_n, candidates_2n) = measure_pair(
        || index::build(dir_n.path()),
        || index::build(dir_2n.path()),
    );

    // Sanity: the candidate count roughly doubled (dirs doubled, files_per_dir constant).
    let ratio = candidates_2n.len() as f32 / candidates_n.len().max(1) as f32;
    assert!(
        (1.8..=2.2).contains(&ratio),
        "expected ~2× candidates doubling the tree ({} → {}), got {ratio:.2}×",
        candidates_n.len(),
        candidates_2n.len()
    );

    let bound = scaled(elapsed_n.max(MIN_BASE), RATIO_SLACK);
    assert!(
        elapsed_2n < bound,
        "index::build did not scale linearly: {} files took {:?}, {} files took {:?} \
         (bound {:?})",
        candidates_n.len(),
        elapsed_n,
        candidates_2n.len(),
        elapsed_2n,
        bound,
    );
}

/// `fuzzy::match_and_rank` scales roughly linearly in the candidate count. Doubling the
/// candidates must not blow up super-linearly.
#[test]
fn fuzzy_match_scales_linearly() {
    let _guard = TIMING_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let candidates_n = build_candidates(DIRS, FILES_PER_DIR);
    let candidates_2n = build_candidates(DIRS * 2, FILES_PER_DIR);
    assert_eq!(candidates_n.len(), DIRS * FILES_PER_DIR);
    assert_eq!(candidates_2n.len(), DIRS * 2 * FILES_PER_DIR);

    // "mdrs" matches every `pkgNNN/module_NNN.rs` path, exercising full scoring and ranking (not
    // only the rejection prefilter).
    let (elapsed_n, elapsed_2n, matched_n, matched_2n) = measure_pair(
        || fuzzy::match_and_rank("mdrs", &candidates_n),
        || fuzzy::match_and_rank("mdrs", &candidates_2n),
    );
    assert_eq!(matched_n.len(), candidates_n.len());
    assert_eq!(matched_2n.len(), candidates_2n.len());

    let bound = scaled(elapsed_n.max(MIN_BASE), RATIO_SLACK);
    assert!(
        elapsed_2n < bound,
        "fuzzy::match_and_rank did not scale linearly: {} candidates took {:?}, \
         {} candidates took {:?} (bound {:?})",
        candidates_n.len(),
        elapsed_n,
        candidates_2n.len(),
        elapsed_2n,
        bound,
    );
}
