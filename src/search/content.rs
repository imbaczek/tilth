use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use super::file_metadata;

use crate::error::TilthError;
use crate::search::rank;
use crate::types::{CountEstimate, FacetTotals, FileTotals, Match, SearchResult};
use grep_regex::RegexMatcher;
use grep_searcher::sinks::UTF8;
use grep_searcher::Searcher;

const MAX_MATCHES: usize = 10;
const FULL_MAX_MATCHES: usize = 100;
const COLLECTED_MATCH_FACTOR: usize = 3;
const MAX_SEARCH_FILE_SIZE: u64 = crate::types::MAX_SOURCE_FILE_SIZE;

/// Content search using ripgrep crates. Literal by default, regex if `is_regex`.
pub fn search(
    pattern: &str,
    scope: &Path,
    is_regex: bool,
    context: Option<&Path>,
    glob: Option<&str>,
    full: bool,
) -> Result<SearchResult, TilthError> {
    let mut result = search_collected(pattern, scope, is_regex, context, glob, full)?;
    result
        .matches
        .truncate(if full { FULL_MAX_MATCHES } else { MAX_MATCHES });
    Ok(result)
}

pub(super) fn search_collected(
    pattern: &str,
    scope: &Path,
    is_regex: bool,
    context: Option<&Path>,
    glob: Option<&str>,
    full: bool,
) -> Result<SearchResult, TilthError> {
    let display_cap = if full { FULL_MAX_MATCHES } else { MAX_MATCHES };
    let collection_cap = display_cap * COLLECTED_MATCH_FACTOR;
    search_capped(
        pattern,
        scope,
        is_regex,
        context,
        glob,
        collection_cap,
        collection_cap,
    )
}

/// The display cap and the per-file collection bound are the same number in
/// production. They are separate parameters so a test can raise one without
/// the other and show that the bound leaves the displayed set untouched.
pub(super) fn search_capped(
    pattern: &str,
    scope: &Path,
    is_regex: bool,
    context: Option<&Path>,
    glob: Option<&str>,
    max_matches: usize,
    per_file_cap: usize,
) -> Result<SearchResult, TilthError> {
    search_capped_with_visited(
        pattern,
        scope,
        is_regex,
        context,
        glob,
        max_matches,
        per_file_cap,
        None,
    )
}

/// Search each physical file once across scopes, before counting or capping hits.
#[expect(
    clippy::too_many_arguments,
    reason = "by design: the compatibility API carries explicit selection and rendering context"
)]
#[expect(
    clippy::too_many_lines,
    reason = "by design: keep the ordered analysis or rendering pipeline together so its state and output contract remain explicit"
)]
fn search_capped_with_visited(
    pattern: &str,
    scope: &Path,
    is_regex: bool,
    context: Option<&Path>,
    glob: Option<&str>,
    max_matches: usize,
    per_file_cap: usize,
    visited: Option<&Mutex<HashSet<PathBuf>>>,
) -> Result<SearchResult, TilthError> {
    let matcher = if is_regex {
        RegexMatcher::new(pattern)
    } else {
        RegexMatcher::new(&regex_syntax::escape(pattern))
    }
    .map_err(|e| TilthError::InvalidQuery {
        query: pattern.to_string(),
        reason: e.to_string(),
    })?;

    let size_pattern = if is_regex {
        pattern.to_owned()
    } else {
        regex_syntax::escape(pattern)
    };
    let check = super::size_check_matcher(&size_pattern);
    let skipped_large = Mutex::new(Vec::new());
    let matches: Mutex<Vec<Match>> = Mutex::new(Vec::new());
    let local_visited = Mutex::new(HashSet::new());
    let visited = visited.unwrap_or(&local_visited);
    let observed_paths: Mutex<HashMap<PathBuf, Vec<PathBuf>>> = Mutex::new(HashMap::new());
    let file_ledger: Mutex<HashMap<PathBuf, FileTotals>> = Mutex::new(HashMap::new());
    // Relaxed is correct: walker.run() joins all threads before we read the final value.
    let total_found = AtomicUsize::new(0);
    let tests_found = AtomicUsize::new(0);

    let walker = super::walker(scope, glob)?;

    walker.run(|| {
        let matcher = &matcher;
        let matches = &matches;
        let total_found = &total_found;
        let tests_found = &tests_found;
        let file_ledger = &file_ledger;
        let observed_paths = &observed_paths;
        let skipped_large = &skipped_large;
        let check = check.as_ref();

        Box::new(move |entry| {
            let Ok(entry) = entry else {
                return ignore::WalkState::Continue;
            };

            if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                return ignore::WalkState::Continue;
            }

            let path = entry.path();

            // Skip files that look minified by filename — `.min.js`, `app-min.css`.
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(crate::lang::detection::is_minified_by_name)
            {
                return ignore::WalkState::Continue;
            }

            // Skip oversized files — tree-sitter and ripgrep shouldn't spend time on minified bundles
            let file_size = match std::fs::metadata(path) {
                Ok(meta) => {
                    if meta.len() > MAX_SEARCH_FILE_SIZE {
                        if check.is_some_and(|check| super::oversized_holds(path, check)) {
                            super::record(skipped_large, path);
                        }
                        return ignore::WalkState::Continue;
                    }
                    meta.len()
                }
                Err(_) => 0,
            };

            // Read the file once. Use `search_slice` instead of `search_path`
            // so the minified-check (when triggered) and the actual search
            // share a single kernel read — no double I/O, no TOCTOU window
            // between the heuristic and the search.
            let Ok(bytes) = tilth_core::source::read(path) else {
                return ignore::WalkState::Continue;
            };

            let Some(text) = tilth_core::source::into_text(bytes) else {
                return ignore::WalkState::Continue;
            };
            let bytes = tilth_core::source::strip_bom(&text).as_bytes();

            // Catch unmarked minified bundles above the content-check threshold.
            if file_size >= crate::lang::detection::MINIFIED_CHECK_THRESHOLD
                && crate::lang::detection::is_minified_by_content(bytes)
            {
                return ignore::WalkState::Continue;
            }

            let (file_lines, mtime) = file_metadata(path);

            // Deduplicate only files admitted by this scope's glob/ignore rules
            // and the content filters above, before counting or capping hits.
            let identity = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
            {
                let mut paths = observed_paths
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let aliases = paths.entry(identity.clone()).or_default();
                if !aliases.iter().any(|observed| observed == path) {
                    aliases.push(path.to_path_buf());
                }
            }
            if !visited
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(identity.clone())
            {
                return ignore::WalkState::Continue;
            }

            let mut file_matches = Vec::new();
            let mut searcher = Searcher::new();

            let _ = searcher.search_slice(
                matcher,
                bytes,
                UTF8(|line_num, line| {
                    file_matches.push(Match {
                        path: path.to_path_buf(),
                        line: line_num as u32,
                        text: line.trim_end().to_string(),
                        is_definition: false,
                        exact: false,
                        file_lines,
                        mtime,
                        def_range: None,
                        def_name: None,
                        def_weight: 0,
                        is_markdown_heading: false,
                        impl_target: None,
                    });
                    Ok(true)
                }),
            );

            if !file_matches.is_empty() {
                let file_tests = file_matches
                    .iter()
                    .filter(|m| {
                        let mut canonical = (*m).clone();
                        canonical.path.clone_from(&identity);
                        super::facets::is_test_match(&canonical)
                    })
                    .count();
                file_ledger
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(
                        identity,
                        FileTotals {
                            hits: file_matches.len(),
                            tests: file_tests,
                        },
                    );
                total_found.fetch_add(file_matches.len(), Ordering::Relaxed);
                tests_found.fetch_add(file_tests, Ordering::Relaxed);
                // Carry only this file's own top `per_file_cap` forward. The
                // global top-N is always a subset of the per-file top-Ns under
                // the same comparator, so nothing displayed changes, while the
                // collected set stays bounded by files × cap rather than by the
                // hit count — which is what the early quit used to bound.
                rank::retain_top_k(&mut file_matches, pattern, scope, context, per_file_cap);
                let mut all = matches
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                all.extend(file_matches);
            }

            ignore::WalkState::Continue
        })
    });

    // The walk always completes, so `total` is the exact hit count and the
    // discovered set no longer depends on thread timing — quitting on a racy
    // shared counter made identical calls return different totals and silently
    // miss whole files. What bounds the work is the per-file cap above, which
    // is deterministic because it is decided inside one file.
    let total = total_found.load(Ordering::Relaxed);
    let mut all_matches = matches
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let observed_paths = observed_paths
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for m in &mut all_matches {
        let identity = m.path.canonicalize().unwrap_or_else(|_| m.path.clone());
        if let Some(paths) = observed_paths.get(&identity) {
            if let Some(path) = paths
                .iter()
                .min_by(|a, b| compare_observed_paths(a, b, &identity))
            {
                m.path.clone_from(path);
            }
        }
    }

    rank::sort_with_alias_paths(&mut all_matches, pattern, scope, context, &observed_paths);
    // Content matches have no primary definition, so every non-test usage is
    // cross-package. Count both facets before either collection cap is applied.
    let tests = tests_found.load(Ordering::Relaxed);
    let facet_totals = FacetTotals {
        definitions: 0,
        implementations: 0,
        tests,
        usages_local: 0,
        usages_cross: total - tests,
    };
    all_matches.truncate(max_matches);

    Ok(SearchResult {
        code_definitions: 0,
        skipped_large: super::sorted(skipped_large),
        skipped_for: pattern.to_owned(),
        other_owners: Vec::new(),

        query: pattern.to_string(),
        scope: scope.to_path_buf(),
        matches: all_matches,
        total_found: total,
        definitions: 0,
        usages: total,
        usages_by_qualified_text: false,
        facet_totals,
        scope_counts: Vec::new(),
        count_estimate: CountEstimate::Exact(total),
        scope_errors: Vec::new(),
        file_ledger: Some(
            file_ledger
                .into_inner()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        ),
        alias_paths: observed_paths
            .into_iter()
            .map(|(physical, paths)| ((physical, false), paths))
            .collect(),
    })
}

pub(super) fn preferred_path(candidate: &Path, current: &Path, canonical: &Path) -> bool {
    if candidate == canonical {
        return current != canonical;
    }
    if current == canonical {
        return false;
    }
    let candidate = crate::search_scopes::absolute_path(candidate);
    let current = crate::search_scopes::absolute_path(current);
    let candidate = candidate.to_string_lossy();
    let current = current.to_string_lossy();
    (candidate.len(), candidate.as_ref()) < (current.len(), current.as_ref())
}

fn compare_observed_paths(a: &Path, b: &Path, canonical: &Path) -> std::cmp::Ordering {
    if preferred_path(a, b, canonical) {
        std::cmp::Ordering::Less
    } else if preferred_path(b, a, canonical) {
        std::cmp::Ordering::Greater
    } else {
        std::cmp::Ordering::Equal
    }
}

#[cfg(test)]
mod completeness_tests {
    use super::*;
    use std::fmt::Write;

    /// One needle per file, in more files than the old shared-counter quit
    /// could ever have read: it stopped at 30 counted hits, and at the default
    /// thread count (clamped to 6) at most ~36 files were ever opened. A large
    /// `TILTH_THREADS` raises that ceiling, so the margin here is deliberate.
    const FILES: usize = 60;

    fn fixture() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        for i in 0..FILES {
            std::fs::write(
                d.path().join(format!("f{i:02}.rs")),
                format!("fn f{i}() {{}}\n// needle_alpha marker line\n"),
            )
            .unwrap();
        }
        d
    }

    /// The walk must visit EVERY file before capping — quitting on a racy
    /// shared counter made the discovered SET thread-timing dependent:
    /// identical calls returned different totals and silently missed whole
    /// files while the result read as complete.
    #[test]
    fn content_search_totals_are_complete_and_deterministic() {
        let d = fixture();
        let r1 = search("needle_alpha", d.path(), false, None, None, false).unwrap();
        assert_eq!(
            r1.total_found, FILES,
            "must count the needle in ALL files, not quit mid-walk"
        );
        let first: Vec<_> = r1.matches.iter().map(|m| (&m.path, m.line)).collect();
        for _ in 0..4 {
            let r = search("needle_alpha", d.path(), false, None, None, false).unwrap();
            assert_eq!(
                r.total_found, r1.total_found,
                "totals must not vary run-to-run"
            );
            let shown: Vec<_> = r.matches.iter().map(|m| (&m.path, m.line)).collect();
            assert_eq!(
                shown, first,
                "the displayed match set must be identical run-to-run"
            );
        }
    }

    /// The per-file collection bound must be invisible in the result: at the
    /// production bound and at a raised one, the exact total and the displayed
    /// set are the same. Dropping the bound to one match per file shows it is
    /// live — and that the count is kept separately from the collection.
    #[test]
    fn per_file_cap_bounds_collection_without_changing_results() {
        let d = tempfile::tempdir().unwrap();
        let mut body = String::new();
        for i in 0..11 {
            let _ = writeln!(body, "// needle_gamma mentioned {i}");
        }
        // Highest-ranked line, and deliberately the LAST one: a "first k per
        // file" bound would drop exactly this match.
        body.push_str("pub fn needle_gamma() {}\n");
        std::fs::write(d.path().join("one.rs"), body).unwrap();

        let shown = |r: &SearchResult| -> Vec<(u32, String)> {
            r.matches.iter().map(|m| (m.line, m.text.clone())).collect()
        };
        let run =
            |cap| search_capped("needle_gamma", d.path(), false, None, None, 10, cap).unwrap();

        let bounded = run(10);
        let unbounded = run(usize::MAX);
        assert_eq!(
            bounded.total_found, 12,
            "the count must stay exact under the bound"
        );
        assert_eq!(unbounded.total_found, 12);
        assert_eq!(
            shown(&bounded),
            shown(&unbounded),
            "the bound must not change the displayed set"
        );
        assert_eq!(
            bounded.matches[0].line, 12,
            "the definition-shaped line outranks the comments above it"
        );

        let one_per_file = run(1);
        assert_eq!(
            one_per_file.matches.len(),
            1,
            "a per-file bound of 1 must bound what is collected"
        );
        assert_eq!(
            one_per_file.total_found, 12,
            "and the count must still be exact"
        );
    }
}
