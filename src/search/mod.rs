mod alloc;
pub mod blast;
pub mod callees;
pub mod callers;
pub mod content;
pub mod deps;
pub mod facets;
pub mod glob;
pub mod grok;
pub mod merge;
pub(crate) mod paging;
pub(crate) mod projection;
pub mod rank;
pub mod siblings;
pub(crate) mod similarity;
pub mod strip;
pub mod symbol;
pub(crate) mod trace;
pub mod truncate;

mod bloom_walk;
mod callee_query;
pub mod scope;

use std::collections::HashSet;
use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::SystemTime;

use ignore::WalkBuilder;

use crate::cache::OutlineCache;
use crate::error::TilthError;
use crate::format;
use crate::read;
use crate::session::Session;
use crate::types::{estimate_tokens, FileType, Match, SearchResult};

use crate::format::rel;

// Directories that are always skipped — build artifacts, dependencies, VCS internals.
// Keep this list even when ignore files are disabled; it covers common
// high-volume directories that are rarely useful search targets.
pub(crate) const SKIP_DIRS: &[&str] = &[
    ".git",
    ".jj",
    ".hg",
    ".svn",
    "node_modules",
    "target",
    "dist",
    "build",
    "__pycache__",
    ".pycache",
    "vendor",
    ".next",
    ".nuxt",
    "coverage",
    ".cache",
    ".tox",
    ".venv",
    ".eggs",
    ".mypy_cache",
    ".ruff_cache",
    ".pytest_cache",
    ".turbo",
    ".parcel-cache",
    ".svelte-kit",
    "out",
    ".output",
    ".vercel",
    ".netlify",
    ".gradle",
    ".idea",
    ".scala-build",
    ".bloop",
    ".metals",
];

const EXPAND_FULL_FILE_THRESHOLD: u64 = 800;

/// Cap for inlined markdown section bodies in the default preview slot.
/// Long sections get a tail "… (N more lines — pass --expand to see the full
/// section)" so the user knows to expand for the rest.
const MARKDOWN_PREVIEW_MAX_LINES: usize = 40;

const GITIGNORE_OVERRIDE_UNSET: u8 = 0;
const GITIGNORE_OVERRIDE_DISABLED: u8 = 1;
const GITIGNORE_OVERRIDE_ENABLED: u8 = 2;
static GITIGNORE_OVERRIDE: AtomicU8 = AtomicU8::new(GITIGNORE_OVERRIDE_UNSET);

thread_local! {
    static CALL_GITIGNORE_OVERRIDE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

pub(crate) fn call_gitignore_override() -> Option<bool> {
    CALL_GITIGNORE_OVERRIDE.with(std::cell::Cell::get)
}

pub(crate) fn with_gitignore_override<T>(value: Option<bool>, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<bool>);
    impl Drop for Restore {
        fn drop(&mut self) {
            CALL_GITIGNORE_OVERRIDE.with(|current| current.set(self.0));
        }
    }
    let previous = CALL_GITIGNORE_OVERRIDE.with(|current| current.replace(value));
    let _restore = Restore(previous);
    f()
}

pub(crate) fn gitignore_config() -> (bool, &'static str) {
    if let Some(value) = CALL_GITIGNORE_OVERRIDE.with(std::cell::Cell::get) {
        return (value, "call");
    }

    match GITIGNORE_OVERRIDE.load(Ordering::Relaxed) {
        GITIGNORE_OVERRIDE_DISABLED => (false, "runtime"),
        GITIGNORE_OVERRIDE_ENABLED => (true, "runtime"),
        _ => (
            crate::config::Config::current().walk.respect_gitignore,
            "startup",
        ),
    }
}

/// Shared walker policy: searches files except known junk directories and
/// `.tilthignore` entries. Gitignore-style files are honored by default.
/// Parent `.tilthignore` files apply at every level above the scope.
/// The scope itself is an explicit traversal root: `--scope src/tmp` searches
/// that directory even if a parent `.gitignore` excludes `src/tmp/`; ignore
/// rules still filter entries beneath the scope.
/// Used by both the parallel search walker (`walker()`) and the sequential map
/// walker (`crate::map::generate`), which each apply their own final
/// `.max_depth()`/`.threads()` and `.build()`/`.build_parallel()`.
pub(crate) fn base_walk_builder(scope: &Path) -> WalkBuilder {
    base_walk_builder_with_gitignore(scope, gitignore_config().0)
}

fn base_walk_builder_with_gitignore(scope: &Path, respect_gitignore: bool) -> WalkBuilder {
    tilth_core::search::walk::base_walk_builder(
        scope,
        tilth_core::WalkConfig {
            respect_gitignore,
            ..crate::config::Config::current().walk
        },
    )
}

pub(crate) fn include_entry(entry: &ignore::DirEntry) -> bool {
    if entry
        .file_type()
        .is_some_and(|ft| ft.is_dir() || (ft.is_symlink() && entry.path().is_dir()))
    {
        if let Some(name) = entry.file_name().to_str() {
            return !SKIP_DIRS.contains(&name);
        }
    }
    true
}

/// Build a parallel directory walker over `.tilthignore`-filtered files except
/// known junk directories. Gitignore-style files are honored by default.
/// When `glob` is Some, applies a file-pattern filter (whitelist or negation).
/// With gitignore enabled, the glob cannot override ignore rules.
pub(crate) fn walker(scope: &Path, glob: Option<&str>) -> Result<ignore::WalkParallel, TilthError> {
    let metadata =
        fs::metadata(scope).map_err(|source| crate::error::scope_io_error(scope, source))?;
    if metadata.is_dir() {
        fs::read_dir(scope).map_err(|source| TilthError::IoError {
            path: scope.to_path_buf(),
            source,
        })?;
    }
    let threads = crate::config::Config::current()
        .walk
        .threads
        .map_or(0, std::num::NonZeroUsize::get);

    let respect_gitignore = gitignore_config().0;
    // Walk the parent for file scopes so explicit-root ignore bypasses cannot
    // defeat the additional glob filter. The predicate keeps only that file.
    let selected_file = metadata.is_file().then(|| scope.to_path_buf());
    let walk_root = if metadata.is_file() {
        scope.parent().unwrap_or_else(|| Path::new("."))
    } else {
        scope
    };
    let mut builder = base_walk_builder_with_gitignore(walk_root, respect_gitignore);
    builder.threads(threads);
    if let Some(file) = selected_file.clone() {
        let root = walk_root.to_path_buf();
        builder.filter_entry(move |entry| entry.path() == root || entry.path() == file);
    }

    if let Some(pattern) = glob {
        if !pattern.is_empty() {
            let mut overrides = ignore::overrides::OverrideBuilder::new(walk_root);
            overrides
                .add(pattern)
                .map_err(|e| TilthError::InvalidQuery {
                    query: pattern.to_string(),
                    reason: format!("invalid glob: {e}"),
                })?;
            let overrides = overrides.build().map_err(|e| TilthError::InvalidQuery {
                query: pattern.to_string(),
                reason: format!("invalid glob: {e}"),
            })?;
            if respect_gitignore || selected_file.is_some() {
                let root = walk_root.to_path_buf();
                // A glob narrows the walk without whitelisting ignored entries.
                builder.filter_entry(move |entry| {
                    include_entry(entry)
                        && selected_file
                            .as_ref()
                            .is_none_or(|file| entry.path() == root || entry.path() == file)
                        && !overrides
                            .matched(
                                entry.path(),
                                entry.file_type().is_some_and(|ft| ft.is_dir()),
                            )
                            .is_ignore()
                });
            } else {
                builder.overrides(overrides);
            }
        }
    }

    Ok(builder.build_parallel())
}

/// Parse `/pattern/` regex syntax. Returns (pattern, `is_regex`).
fn parse_pattern(query: &str) -> (&str, bool) {
    if query.starts_with('/') && query.ends_with('/') && query.len() > 2 {
        (&query[1..query.len() - 1], true)
    } else {
        (query, false)
    }
}

/// Does a file over the size limit hold a match of `check`? The walkers
/// skip such a file without parsing it, and this check is what lets the
/// result name it instead of leaving it out in silence. It streams the
/// file through [`tilth_core::source::file_holds`]. `check` comes from
/// [`size_check_matcher`], so it matches within a line, as the line search
/// does; a match longer than `REGEX_OVERLAP` across a window's cut is not
/// seen.
pub(crate) fn oversized_holds(path: &Path, check: &grep_regex::RegexMatcher) -> bool {
    use grep_matcher::Matcher as _;
    tilth_core::source::file_holds(path, REGEX_OVERLAP, |window, from| {
        let found = check.find_at(window, from).ok().flatten()?;
        Some(found.start()..found.end())
    })
}

/// The longest regex match the size check finds across a window's cut.
const REGEX_OVERLAP: usize = 64 << 10;

/// `pattern` as the size check runs it: over a window of many lines, with
/// `^` and `$` at each line's ends and no match across a newline, which is
/// how the line search reads it. `None` when the pattern needs a newline,
/// which no line holds.
pub(crate) fn size_check_matcher(pattern: &str) -> Option<grep_regex::RegexMatcher> {
    grep_regex::RegexMatcherBuilder::new()
        .multi_line(true)
        .line_terminator(Some(b'\n'))
        .build(pattern)
        .ok()
}

/// Add `path` to a walker's shared list.
pub(crate) fn record(list: &std::sync::Mutex<Vec<PathBuf>>, path: &Path) {
    list.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(path.to_path_buf());
}

/// A walker's shared list, taken and sorted so the output does not depend on
/// thread timing.
pub(crate) fn sorted(list: std::sync::Mutex<Vec<PathBuf>>) -> Vec<PathBuf> {
    let mut paths = list
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    paths.sort();
    paths
}

/// A result's header, by the one rule both renderers share.
fn result_header(result: &SearchResult) -> String {
    format::search_header(
        &result.query,
        &result.scope,
        result.matches.len(),
        result.total_found,
        result.definitions,
        result.usages,
        result.usages_by_qualified_text,
    )
}

/// The notes under a result: where else a qualified name is defined, and
/// the files the walk skipped for size although they hold what it looked
/// for. Empty when there is nothing to say.
fn skipped_large_note(result: &SearchResult) -> String {
    let mut note = other_owners_note(result);
    let held = names_phrase([result.skipped_for.as_str()]);
    if let Some(skipped) = skipped_files_note(&result.skipped_large, &held, &result.scope) {
        note.push_str("\n\n> ");
        note.push_str(&skipped);
    }
    note
}

/// The note for a qualified query whose owner holds no definition of the
/// name: where the name is defined instead. Empty when there is nothing to
/// say.
fn other_owners_note(result: &SearchResult) -> String {
    let (Some(owner), name) = tilth_core::search::scope::split_qualified(&result.query) else {
        return String::new();
    };
    // Only free definitions of the name: the qualifier is no type that holds
    // the wrong one (`res` in `res.send` is a variable), so there is no
    // owner to correct.
    if result.other_owners.iter().all(|o| o.owner.is_none()) {
        return String::new();
    }
    format!(
        "\n\n> No `{name}` is defined in `{owner}`. Definitions of `{name}`: {}",
        owner_candidates(&result.query, &result.other_owners, &result.scope)
    )
}

/// The definitions in `others`, each written as the qualified name the
/// query's own separator would give it, with its place: `A::run (m.rs:3)`,
/// or `run (m.rs:5)` for one at the top level. The first five are listed.
pub(crate) fn owner_candidates(
    query: &str,
    others: &[crate::types::OtherOwner],
    scope: &Path,
) -> String {
    const SHOWN: usize = 5;
    let name = tilth_core::search::scope::split_qualified(query).1;
    let sep = if query.ends_with(&format!("::{name}")) {
        "::"
    } else {
        "."
    };
    let listed = others.iter().map(|o| {
        let place = format!("{}:{}", rel(&o.path, scope), o.line);
        o.owner.as_ref().map_or_else(
            || format!("{name} ({place})"),
            |owner| format!("{owner}{sep}{name} ({place})"),
        )
    });
    format::capped_list(listed, SHOWN)
}

/// The sentence that names the files a walk skipped for size although they
/// contain `held`, relative to `scope`: "1 file over 500 KB contains `run`
/// and was not searched: big.rs". `None` when there are none. Each caller
/// sets the sentence in its own output.
pub(crate) fn skipped_files_note(skipped: &[PathBuf], held: &str, scope: &Path) -> Option<String> {
    const SHOWN: usize = 5;
    if skipped.is_empty() {
        return None;
    }
    let files = format::capped_list(skipped.iter().map(|p| rel(p, scope)), SHOWN);
    let (count, contains, was) = match skipped.len() {
        1 => ("1 file".to_string(), "contains", "was"),
        n => (format!("{n} files"), "contain", "were"),
    };
    Some(format!(
        "{count} over {} {contains} {held} and {was} not searched: {files}",
        tilth_core::source::max_file_size_label(),
    ))
}

/// `names`, sorted, as a phrase in backticks: "`a`", "`a` or `b`",
/// "`a`, `b` or `c`", and past three, "`a`, `b`, `c` or 2 other names".
pub(crate) fn names_phrase<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
    const SHOWN: usize = 3;
    let mut names: Vec<&str> = names.into_iter().collect();
    names.sort_unstable();
    names.dedup();
    let mut quoted: Vec<String> = names.iter().take(SHOWN).map(|n| format!("`{n}`")).collect();
    let last = match names.len().saturating_sub(SHOWN) {
        0 => quoted.pop(),
        1 => Some("1 other name".to_string()),
        others => Some(format!("{others} other names")),
    };
    match last {
        Some(last) if quoted.is_empty() => last,
        Some(last) => format!("{} or {last}", quoted.join(", ")),
        None => String::new(),
    }
}

/// Get `file_lines` estimate and mtime from metadata. One `stat()` per file.
pub(crate) fn file_metadata(path: &Path) -> (u32, SystemTime) {
    std::fs::metadata(path).map_or((0, SystemTime::UNIX_EPOCH), |meta| {
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let est_lines = (meta.len() / 40).max(1) as u32;
        (est_lines, mtime)
    })
}

/// Dispatch search by query type. `full` is the caller's `--full`, with the
/// same meaning here and in the five siblings below: it raises both the match
/// cap and the walker's early-quit thresholds, so the reported totals move as
/// well as the number of matches shown.
#[expect(
    clippy::too_many_arguments,
    reason = "by design: the compatibility API carries explicit selection and rendering context"
)]
pub fn search_symbol_expanded(
    query: &str,
    scope: &Path,
    cache: &OutlineCache,
    session: &Session,
    bloom: &crate::index::bloom::BloomFilterCache,
    expand: usize,
    context: Option<&Path>,
    glob: Option<&str>,
    full: bool,
    budget: Option<u64>,
) -> Result<String, TilthError> {
    let result = merge::symbol_raw_scopes(query, &[scope.to_path_buf()], context, glob, full)?;
    format_search_result(&result, cache, Some(session), bloom, expand, budget)
}

#[expect(
    clippy::too_many_arguments,
    reason = "by design: the compatibility API carries explicit selection and rendering context"
)]
pub fn search_multi_symbol_expanded(
    queries: &[&str],
    scope: &Path,
    cache: &OutlineCache,
    session: &Session,
    bloom: &crate::index::bloom::BloomFilterCache,
    expand: usize,
    context: Option<&Path>,
    glob: Option<&str>,
    full: bool,
    budget: Option<u64>,
) -> Result<String, TilthError> {
    // Shared expand budget: at least 1 slot per query, or explicit expand if higher.
    // expand=0 means no expansion at all.
    let mut expand_remaining = if expand == 0 {
        0
    } else {
        expand.max(queries.len())
    };
    let mut expanded_files = HashSet::new();
    let mut sections = Vec::with_capacity(queries.len());

    for query in queries {
        let result = merge::symbol_raw_scopes(query, &[scope.to_path_buf()], context, glob, full)?;
        let mut out = one_root_multi_symbol_header(&result);
        let mut segments: Vec<(i64, usize, usize)> = Vec::new();
        format_matches(
            &result.matches,
            &result.scope,
            cache,
            Some(session),
            bloom,
            &mut expand_remaining,
            &mut expanded_files,
            &mut out,
            &mut segments,
        );
        if result.total_found > result.matches.len() {
            let omitted = result.total_found - result.matches.len();
            let _ = write!(
                out,
                "\n\n... and {omitted} more matches. Narrow with scope."
            );
        }
        // budget.unwrap_or(DEFAULT_BUDGET): keeps the no-budget path byte-
        // identical to before this fix (see format_search_result's own comment).
        let budget_tokens = budget.unwrap_or(crate::budget::DEFAULT_BUDGET);
        let top_marker = if expand > 0 {
            expansion_fallback_marker(result.matches.first(), &result.scope)
        } else {
            None
        };
        out = fit_with_expansion_fallback(
            &out,
            &segments,
            budget_tokens,
            top_marker,
            false,
            true,
            |compact_budget| {
                let mut compact_out = one_root_multi_symbol_header(&result);
                let mut compact_segments = Vec::new();
                let mut no_expansion = 0usize;
                let mut compact_expanded_files = HashSet::new();
                format_matches(
                    &result.matches,
                    &result.scope,
                    cache,
                    Some(session),
                    bloom,
                    &mut no_expansion,
                    &mut compact_expanded_files,
                    &mut compact_out,
                    &mut compact_segments,
                );
                if result.total_found > result.matches.len() {
                    let omitted = result.total_found - result.matches.len();
                    let _ = write!(
                        compact_out,
                        "\n\n... {omitted} more matches. Narrow with scope."
                    );
                }
                Ok(crate::search::alloc::fit_to_budget(
                    &compact_out,
                    &compact_segments,
                    compact_budget,
                ))
            },
        )?;
        sections.push(out);
    }

    Ok(sections.join("\n\n---\n"))
}

#[expect(
    clippy::too_many_arguments,
    reason = "by design: the compatibility API carries explicit selection and rendering context"
)]
pub fn search_content_expanded(
    query: &str,
    scope: &Path,
    cache: &OutlineCache,
    session: &Session,
    expand: usize,
    context: Option<&Path>,
    glob: Option<&str>,
    full: bool,
    budget: Option<u64>,
) -> Result<String, TilthError> {
    let (pattern, is_regex) = parse_pattern(query);
    let result = if is_regex {
        merge::regex_raw_scopes(pattern, &[scope.to_path_buf()], context, glob, full)?
    } else {
        merge::content_raw_scopes(pattern, &[scope.to_path_buf()], context, glob, full)?
    };
    let bloom = crate::index::bloom::BloomFilterCache::new();
    format_search_result(&result, cache, Some(session), &bloom, expand, budget)
}

/// Expanded regex search — takes raw pattern, no slash wrapping needed.
/// Raw symbol search — returns structured result for programmatic inspection.
pub fn search_symbol_raw(
    query: &str,
    scope: &Path,
    glob: Option<&str>,
    full: bool,
) -> Result<SearchResult, TilthError> {
    symbol::search(query, scope, None, glob, full)
}

/// Raw symbol search over several explicit scopes, merged before display caps.
pub fn search_symbol_raw_scopes(
    query: &str,
    scopes: &[PathBuf],
    glob: Option<&str>,
    full: bool,
) -> Result<SearchResult, TilthError> {
    merge::symbol_raw_scopes(query, scopes, None, glob, full)
}

/// Raw content search — returns structured result for programmatic inspection.
/// Raw regex search — returns structured result for programmatic inspection.
fn search_content_raw_scopes_with_context(
    query: &str,
    scopes: &[PathBuf],
    context: Option<&Path>,
    glob: Option<&str>,
    full: bool,
) -> Result<SearchResult, TilthError> {
    merge::content_raw_scopes(query, scopes, context, glob, full)
}

pub fn search_content_raw_scopes(
    query: &str,
    scopes: &[PathBuf],
    glob: Option<&str>,
    full: bool,
) -> Result<SearchResult, TilthError> {
    search_content_raw_scopes_with_context(query, scopes, None, glob, full)
}

fn search_regex_raw_scopes_with_context(
    pattern: &str,
    scopes: &[PathBuf],
    context: Option<&Path>,
    glob: Option<&str>,
    full: bool,
) -> Result<SearchResult, TilthError> {
    merge::regex_raw_scopes(pattern, scopes, context, glob, full)
}

pub fn search_regex_raw_scopes(
    pattern: &str,
    scopes: &[PathBuf],
    glob: Option<&str>,
    full: bool,
) -> Result<SearchResult, TilthError> {
    search_regex_raw_scopes_with_context(pattern, scopes, None, glob, full)
}

/// Format a raw search result (symbol or content — both use the same pipeline).
pub fn format_raw_result(
    result: &SearchResult,
    cache: &OutlineCache,
) -> Result<String, TilthError> {
    let bloom = crate::index::bloom::BloomFilterCache::new();
    format_search_result(result, cache, None, &bloom, 0, None)
}

pub fn format_raw_result_scopes(
    result: &SearchResult,
    scopes: &[PathBuf],
    cache: &OutlineCache,
) -> Result<String, TilthError> {
    let bloom = crate::index::bloom::BloomFilterCache::new();
    format_search_result_scopes(result, scopes, cache, None, &bloom, 0, None)
}

#[expect(
    clippy::too_many_arguments,
    reason = "by design: the compatibility API carries explicit selection and rendering context"
)]
pub fn search_symbol_scopes_expanded(
    query: &str,
    scopes: &[PathBuf],
    cache: &OutlineCache,
    session: &Session,
    bloom: &crate::index::bloom::BloomFilterCache,
    expand: usize,
    context: Option<&Path>,
    glob: Option<&str>,
    full: bool,
    budget: Option<u64>,
) -> Result<String, TilthError> {
    let result = merge::symbol_raw_scopes(query, scopes, context, glob, full)?;
    format_search_result_scopes(&result, scopes, cache, Some(session), bloom, expand, budget)
}

#[expect(
    clippy::too_many_arguments,
    reason = "by design: the compatibility API carries explicit selection and rendering context"
)]
pub fn search_multi_symbol_scopes_expanded(
    queries: &[&str],
    scopes: &[PathBuf],
    cache: &OutlineCache,
    session: &Session,
    bloom: &crate::index::bloom::BloomFilterCache,
    expand: usize,
    context: Option<&Path>,
    glob: Option<&str>,
    full: bool,
    budget: Option<u64>,
) -> Result<String, TilthError> {
    let results = queries
        .iter()
        .map(|query| merge::symbol_raw_scopes(query, scopes, context, glob, full))
        .collect::<Result<Vec<_>, _>>()?;
    format_multi_symbol_scope_results(&results, scopes, cache, session, bloom, expand, budget)
}

#[expect(
    clippy::too_many_lines,
    reason = "by design: keep the ordered analysis or rendering pipeline together so its state and output contract remain explicit"
)]
fn format_multi_symbol_scope_results(
    results: &[SearchResult],
    scopes: &[PathBuf],
    cache: &OutlineCache,
    session: &Session,
    bloom: &crate::index::bloom::BloomFilterCache,
    expand: usize,
    budget: Option<u64>,
) -> Result<String, TilthError> {
    let effective_scopes = merge::minimal_scopes(scopes);
    let scopes = effective_scopes.as_slice();
    let mut expand_remaining = if expand == 0 {
        0
    } else {
        expand.max(results.len())
    };
    let mut expanded_files = HashSet::new();
    let mut sections = Vec::with_capacity(results.len());
    let mut scope_errors: Vec<(PathBuf, String)> = Vec::new();

    for result in results {
        for failure in &result.scope_errors {
            if !scope_errors
                .iter()
                .any(|(scope, _)| scope == &failure.scope)
            {
                scope_errors.push((failure.scope.clone(), failure.error.to_string()));
            }
        }
        let mut out = if scopes.len() == 1 {
            one_root_multi_symbol_header(result)
        } else {
            search_header_for_scopes(result, scopes)
        };
        if scopes.len() > 1
            && matches!(
                result.count_estimate,
                crate::types::CountEstimate::Observed { .. }
            )
        {
            out = out.replacen(
                &format!("{} matches", result.total_found),
                &format!("at least {} matches", result.total_found),
                1,
            );
        }
        let mut segments = Vec::new();
        format_matches(
            &result.matches,
            &result.scope,
            cache,
            Some(session),
            bloom,
            &mut expand_remaining,
            &mut expanded_files,
            &mut out,
            &mut segments,
        );
        if result.total_found > result.matches.len() {
            let omitted = result.total_found - result.matches.len();
            let _ = write!(
                out,
                "\n\n... and {omitted} more matches. Narrow with {}.",
                if scopes.len() == 1 { "scope" } else { "scopes" }
            );
        }
        let budget_tokens = budget.unwrap_or(crate::budget::DEFAULT_BUDGET);
        let top_marker = if expand > 0 {
            expansion_fallback_marker(result.matches.first(), &result.scope)
        } else {
            None
        };
        let out = fit_with_expansion_fallback(
            &out,
            &segments,
            budget_tokens,
            top_marker,
            false,
            true,
            |compact_budget| {
                let mut compact_out = if scopes.len() == 1 {
                    one_root_multi_symbol_header(result)
                } else {
                    search_header_for_scopes(result, scopes)
                };
                if scopes.len() == 1
                    && matches!(
                        result.count_estimate,
                        crate::types::CountEstimate::Observed { .. }
                    )
                {
                    compact_out = compact_out.replacen(
                        &format!("{} matches", result.total_found),
                        &format!("at least {} matches", result.total_found),
                        1,
                    );
                }
                let mut compact_segments = Vec::new();
                let mut no_expansion = 0usize;
                let mut compact_expanded_files = HashSet::new();
                format_matches(
                    &result.matches,
                    &result.scope,
                    cache,
                    Some(session),
                    bloom,
                    &mut no_expansion,
                    &mut compact_expanded_files,
                    &mut compact_out,
                    &mut compact_segments,
                );
                if result.total_found > result.matches.len() {
                    let omitted = result.total_found - result.matches.len();
                    let _ = write!(
                        compact_out,
                        "\n\n... {omitted} more matches. Narrow with {}.",
                        if scopes.len() == 1 { "scope" } else { "scopes" }
                    );
                }
                Ok(crate::search::alloc::fit_to_budget(
                    &compact_out,
                    &compact_segments,
                    compact_budget,
                ))
            },
        )?;
        sections.push(out);
    }
    let joined = sections.join("\n\n---\n");
    if scope_errors.is_empty() {
        return Ok(joined);
    }
    let mut prelude = String::from("# Search: multiple symbols\n\n## Scope errors\n");
    for (scope, error) in scope_errors {
        let _ = writeln!(prelude, "- {}: {error}", tilth_core::shown::path(&scope));
    }
    Ok(format!("{}\n\n{joined}", prelude.trim_end()))
}

fn one_root_multi_symbol_header(result: &SearchResult) -> String {
    let mut header = result_header(result);
    if matches!(
        result.count_estimate,
        crate::types::CountEstimate::Observed { .. }
    ) {
        header = header.replacen(
            &format!(
                "{} {}",
                result.total_found,
                format::noun(result.total_found, "match", "matches")
            ),
            &format!(
                "at least {} {}",
                result.total_found,
                format::noun(result.total_found, "match", "matches")
            ),
            1,
        );
    }
    header
}

#[expect(
    clippy::too_many_arguments,
    reason = "by design: the compatibility API carries explicit selection and rendering context"
)]
pub fn search_content_scopes_expanded(
    query: &str,
    scopes: &[PathBuf],
    cache: &OutlineCache,
    session: &Session,
    expand: usize,
    context: Option<&Path>,
    glob: Option<&str>,
    full: bool,
    budget: Option<u64>,
) -> Result<String, TilthError> {
    let result = search_content_raw_scopes_with_context(query, scopes, context, glob, full)?;
    let bloom = crate::index::bloom::BloomFilterCache::new();
    format_search_result_scopes(
        &result,
        scopes,
        cache,
        Some(session),
        &bloom,
        expand,
        budget,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "by design: the compatibility API carries explicit selection and rendering context"
)]
pub fn search_regex_scopes_expanded(
    pattern: &str,
    scopes: &[PathBuf],
    cache: &OutlineCache,
    session: &Session,
    expand: usize,
    context: Option<&Path>,
    glob: Option<&str>,
    full: bool,
    budget: Option<u64>,
) -> Result<String, TilthError> {
    let result = search_regex_raw_scopes_with_context(pattern, scopes, context, glob, full)?;
    let bloom = crate::index::bloom::BloomFilterCache::new();
    format_search_result_scopes(
        &result,
        scopes,
        cache,
        Some(session),
        &bloom,
        expand,
        budget,
    )
}

fn search_header_for_scopes(result: &SearchResult, scopes: &[PathBuf]) -> String {
    let mut scope_list = scopes
        .iter()
        .take(5)
        .map(|scope| {
            let canonical = scope.canonicalize().unwrap_or_else(|_| scope.clone());
            let count = result
                .scope_counts
                .iter()
                .find(|(path, _)| {
                    path == scope
                        || path.canonicalize().unwrap_or_else(|_| path.clone()) == canonical
                })
                .map_or_else(|| "error".to_string(), |(_, count)| count.to_string());
            format!("{} ({count})", tilth_core::shown::path(&scope))
        })
        .collect::<Vec<_>>()
        .join(", ");
    if scopes.len() > 5 {
        let _ = write!(scope_list, ", … ({} scopes total)", scopes.len());
    }
    let parts = match (result.definitions, result.usages) {
        (0, _) => format!("{} matches", result.total_found),
        (definitions, usages) => format!(
            "{} matches ({definitions} definitions, {usages} usages)",
            result.total_found
        ),
    };
    format::with_qualified_usage_note(
        format!(
            "# Search: \"{}\" in scopes [{}] — {parts}",
            result.query, scope_list
        ),
        &result.query,
        result.definitions,
        result.usages_by_qualified_text,
    )
}

pub fn search_glob(pattern: &str, scope: &Path) -> Result<String, TilthError> {
    let result = glob::search(pattern, scope)?;
    format_glob_result(&result, scope)
}

/// Render the count for a facet section heading. Returns the bare displayed
/// count when nothing was hidden (`shown == total`), or `displayed/total`
/// when the cap dropped some entries — so a reader sees at a glance whether
/// the facet was truncated.
fn count_label(shown: usize, total: usize) -> String {
    if shown >= total {
        format!("{shown}")
    } else {
        format!("{shown}/{total}")
    }
}

/// Emit a per-facet hidden-count tail line after a truncated facet's entries.
/// Wording mirrors the linear-path global tail so a reader sees a single
/// consistent shape — only the noun changes per facet kind.
fn write_hidden_tail(out: &mut String, shown: usize, total: usize, kind: &str) {
    if shown < total {
        let hidden = total - shown;
        let _ = write!(out, "\n\n... and {hidden} more {kind}. Narrow with scope.");
    }
}

fn write_hidden_only_facet(out: &mut String, title: &str, total: usize, kind: &str) {
    let _ = write!(out, "\n\n## {title} (0/{total})");
    write_hidden_tail(out, 0, total, kind);
}

fn hidden_beyond_facets(result: &SearchResult) -> usize {
    let totals = &result.facet_totals;
    result.total_found.saturating_sub(
        totals.definitions
            + totals.implementations
            + totals.tests
            + totals.usages_local
            + totals.usages_cross,
    )
}

/// Format match entries with optional expansion.
/// Groups consecutive usage matches in the same enclosing function to reduce token noise.
/// Shared expand state enables cross-query dedup in multi-symbol search.
#[expect(
    clippy::too_many_arguments,
    reason = "by design: the compatibility API carries explicit selection and rendering context"
)]
fn format_matches(
    matches: &[Match],
    scope: &Path,
    cache: &OutlineCache,
    session: Option<&Session>,
    bloom: &crate::index::bloom::BloomFilterCache,
    expand_remaining: &mut usize,
    expanded_files: &mut HashSet<PathBuf>,
    out: &mut String,
    segments: &mut Vec<(i64, usize, usize)>,
) {
    // Multi-file: one expand per unique file. Single-file: sequential per-match.
    // expanded_files may contain entries from prior queries (cross-query dedup).
    let multi_file = matches
        .first()
        .is_some_and(|first| matches.iter().any(|m| m.path != first.path));

    // Group consecutive non-definition matches by (path, enclosing_outline_idx).
    // Definitions are never grouped — they need individual expand with callees/siblings.
    let groups = group_matches(matches, cache);

    for group in &groups {
        if group.len() == 1 {
            // Single match — format as before
            let start = out.len();
            format_single_match(
                group[0],
                scope,
                cache,
                session,
                bloom,
                expand_remaining,
                expanded_files,
                multi_file,
                out,
            );
            segments.push((i64::from(group[0].def_weight), start, out.len()));
        } else {
            // Multiple usages collapsed into one entry
            let start = out.len();
            format_grouped_usages(group, scope, cache, out);
            let value = group
                .iter()
                .map(|m| i64::from(m.def_weight))
                .max()
                .unwrap_or(0);
            segments.push((value, start, out.len()));
        }
    }
}

/// Group consecutive non-definition matches by (path, enclosing outline entry).
/// Dedup key for definition matches: (path, line, `def_range`, `def_name`, `impl_target`).
type DefKey<'a> = (
    &'a Path,
    u32,
    Option<(u32, u32)>,
    Option<&'a str>,
    Option<&'a str>,
);

/// Returns a Vec of groups, where each group is a slice of matches.
/// Definitions and impl matches are always singleton groups.
fn group_matches<'a>(matches: &'a [Match], cache: &OutlineCache) -> Vec<Vec<&'a Match>> {
    let mut groups: Vec<Vec<&Match>> = Vec::new();
    let mut seen_defs: HashSet<DefKey<'_>> = HashSet::new();

    for m in matches {
        if m.is_definition || m.impl_target.is_some() {
            let key = (
                m.path.as_path(),
                m.line,
                m.def_range,
                m.def_name.as_deref(),
                m.impl_target.as_deref(),
            );
            if !seen_defs.insert(key) {
                continue;
            }
        }
        // Definitions and impls are never grouped
        if m.is_definition || m.impl_target.is_some() {
            groups.push(vec![m]);
            continue;
        }

        // For usages: try to merge with previous group if same (path, outline_idx)
        if let Some(last_group) = groups.last_mut() {
            let prev = last_group[0];
            // Only merge usages (previous must also be a usage in the same file)
            if !prev.is_definition
                && prev.impl_target.is_none()
                && prev.path == m.path
                && m.file_lines >= 50
            {
                let prev_scope = scope::enclosing_definition_at(&prev.path, prev.line, cache);
                let curr_scope = scope::enclosing_definition_at(&m.path, m.line, cache);
                if prev_scope
                    .as_ref()
                    .zip(curr_scope.as_ref())
                    .is_some_and(|(a, b)| a.byte_range == b.byte_range)
                {
                    last_group.push(m);
                    continue;
                }
            }
        }
        groups.push(vec![m]);
    }
    groups
}

/// Format a group of usages collapsed into a single entry.
fn format_grouped_usages(group: &[&Match], scope: &Path, cache: &OutlineCache, out: &mut String) {
    let first = group[0];
    let path_str = rel(&first.path, scope);

    // Build comma-separated line list, collapsing consecutive runs (e.g. 55,56,57 → 55-57)
    let lines: Vec<u32> = group.iter().map(|m| m.line).collect();
    let line_str = format_line_list(&lines);

    let scope_label = enclosing_scope_label(&first.path, first.line, cache);

    let _ = write!(out, "\n\n### {path_str}:{line_str} [{} usages", group.len());
    if let Some(ref label) = scope_label {
        let _ = write!(out, " in {label}");
    }
    out.push(']');

    // Show outline context once for the group
    if let Some(context) = outline_context_for_match(&first.path, first.line, cache) {
        out.push_str(&context);
    }
}

/// Format a comma-separated line list, collapsing consecutive runs.
/// e.g. [50, 55, 56, 57, 58, 63, 67] → "50,55-58,63,67"
fn format_line_list(lines: &[u32]) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let mut parts: Vec<String> = Vec::new();
    let mut run_start = lines[0];
    let mut run_end = lines[0];
    for &line in &lines[1..] {
        if line == run_end + 1 {
            run_end = line;
        } else {
            if run_end > run_start + 1 {
                parts.push(format!("{run_start}-{run_end}"));
            } else if run_end > run_start {
                parts.push(format!("{run_start},{run_end}"));
            } else {
                parts.push(format!("{run_start}"));
            }
            run_start = line;
            run_end = line;
        }
    }
    if run_end > run_start + 1 {
        parts.push(format!("{run_start}-{run_end}"));
    } else if run_end > run_start {
        parts.push(format!("{run_start},{run_end}"));
    } else {
        parts.push(format!("{run_start}"));
    }
    parts.join(",")
}

/// The symbol to feed query-aware truncation when expanding a match's body.
///
/// For `impl`/`implements` matches the user searched for the trait or interface,
/// which is held in `impl_target` — `def_name` is the rendered label
/// (`"impl Trait for Type"` / `"Type implements Trait"`) and never appears
/// verbatim in the body, so boosting on it is a no-op. For plain definitions
/// `impl_target` is `None` and the searched token is the symbol name in
/// `def_name`. Preferring `impl_target` routes the real query into the boost for
/// both shapes.
fn boost_query(m: &Match) -> Option<&str> {
    m.impl_target.as_deref().or(m.def_name.as_deref())
}

/// Format a single match entry (unchanged from original behavior).
#[expect(
    clippy::too_many_arguments,
    reason = "by design: the compatibility API carries explicit selection and rendering context"
)]
#[expect(
    clippy::too_many_lines,
    reason = "by design: keep the ordered analysis or rendering pipeline together so its state and output contract remain explicit"
)]
fn format_single_match(
    m: &Match,
    scope: &Path,
    cache: &OutlineCache,
    session: Option<&Session>,
    bloom: &crate::index::bloom::BloomFilterCache,
    expand_remaining: &mut usize,
    expanded_files: &mut HashSet<PathBuf>,
    multi_file: bool,
    out: &mut String,
) {
    let kind = if m.impl_target.is_some() {
        "impl"
    } else if m.is_definition {
        "definition"
    } else {
        "usage"
    };

    // For usages, append the enclosing function/section if we can recover one.
    // Definitions and impls already are the named scope.
    let scope_suffix = if m.is_definition || m.impl_target.is_some() {
        String::new()
    } else {
        enclosing_scope_label(&m.path, m.line, cache)
            .map(|s| format!(" in {s}"))
            .unwrap_or_default()
    };

    // Show line range for definitions with def_range, otherwise just the line
    if m.is_definition {
        if let Some((start, end)) = m.def_range {
            let _ = write!(
                out,
                "\n\n### {}:{}-{} [{kind}]",
                rel(&m.path, scope),
                start,
                end
            );
        } else {
            let _ = write!(out, "\n\n### {}:{} [{kind}]", rel(&m.path, scope), m.line);
        }
    } else {
        let _ = write!(
            out,
            "\n\n### {}:{} [{kind}{scope_suffix}]",
            rel(&m.path, scope),
            m.line
        );
    }

    // For a documentation heading, the heading text alone is
    // just the query, so the default preview slot would carry no information.
    // Inline the section body directly. Bypasses the --expand budget — this
    // is a fixed-cost preview, not the on-demand expand — and short-circuits
    // the rest of the function (no callees / siblings etc. apply to a
    // markdown section). On any read failure or empty body, fall through to
    // the existing outline / single-line preview branches.
    if m.is_markdown_heading {
        if let Some((heading_line_1, section_end_1)) = m.def_range {
            if let Ok(content) = crate::read::source::text(&m.path) {
                let lines: Vec<&str> = content.lines().collect();
                // def_range is `(heading_line, section_end)` in 1-indexed
                // inclusive form (see `find_defs_markdown_buf`). The body
                // starts at the line *after* the heading. In 0-indexed
                // half-open form: `[heading_line_1 .. section_end_1)`.
                let body_start = heading_line_1 as usize;
                let body_end = (section_end_1 as usize).min(lines.len());
                if body_start < body_end {
                    let total_body_lines = body_end - body_start;
                    let take_n = total_body_lines.min(MARKDOWN_PREVIEW_MAX_LINES);
                    out.push('\n');
                    for line in &lines[body_start..body_start + take_n] {
                        out.push_str(line);
                        out.push('\n');
                    }
                    if total_body_lines > take_n {
                        let truncated = total_body_lines - take_n;
                        let _ = write!(
                            out,
                            "… ({truncated} more lines — pass --expand to see the full section)"
                        );
                    }
                    return;
                }
            }
        }
    }

    // Check session dedup for definitions with def_range. The mtime
    // check ensures a post-edit search re-inlines the body rather than
    // pointing at stale line numbers.
    let current_mtime = std::fs::metadata(&m.path)
        .ok()
        .and_then(|md| md.modified().ok());
    let deduped = m.is_definition
        && m.def_range.is_some()
        && session
            .is_some_and(|s| current_mtime.is_some_and(|t| s.is_expanded(&m.path, m.line, t)));
    // expand_match always prints a range containing m.line (def_range starts
    // at m.line for definitions; the ±10 fallback for def_range: None / usages
    // trivially contains it), so the raw "-> [line] text" preview would
    // reprint m.text byte-for-byte inside the fence below. Only the
    // structural outline_context (neighboring entries' signatures, not the
    // matched line's own source) survives alongside an expansion.
    let fence_will_follow =
        *expand_remaining > 0 && !deduped && !(multi_file && expanded_files.contains(&m.path));

    // Skip outline for small files — the expanded code speaks for itself
    if m.file_lines < 50 {
        if !fence_will_follow {
            let _ = write!(out, "\n-> [{}]   {}", m.line, m.text);
        }
    } else if let Some(context) =
        outline_context_for_definition(&m.path, m.line, m.def_name.as_deref(), cache)
    {
        out.push_str(&context);
    } else if !fence_will_follow {
        let _ = write!(out, "\n-> [{}]   {}", m.line, m.text);
    }

    if *expand_remaining > 0 {
        if deduped {
            if let Some((start, end)) = m.def_range {
                let _ = write!(
                    out,
                    "\n\n[shown earlier] {}:{}-{} {}",
                    rel(&m.path, scope),
                    start,
                    end,
                    m.text
                );
            }
        } else {
            let skip = multi_file && expanded_files.contains(&m.path);
            if !skip {
                if let Some((code, content)) = expand_match(m, scope) {
                    if m.is_definition && m.def_range.is_some() {
                        if let (Some(s), Some(t)) = (session, current_mtime) {
                            s.record_expand(&m.path, m.line, t);
                        }
                    }

                    let file_type = crate::lang::detect_file_type(&m.path);
                    let mut skip_lines = strip::strip_noise(&content, &m.path, m.def_range);

                    if let Some((def_start, def_end)) = m.def_range {
                        if let crate::types::FileType::Code(_) = file_type {
                            if let Some(keep) = truncate::select_diverse_lines(
                                &content,
                                def_start,
                                def_end,
                                boost_query(m),
                            ) {
                                let keep_set: HashSet<u32> = keep.into_iter().collect();
                                for ln in def_start..=def_end {
                                    if !keep_set.contains(&ln) {
                                        skip_lines.insert(ln);
                                    }
                                }
                            }
                        }
                    }

                    let stripped_code = if skip_lines.is_empty() {
                        code
                    } else {
                        filter_code_lines(&code, &skip_lines)
                    };

                    out.push('\n');
                    out.push_str(&stripped_code);

                    if m.is_definition && m.def_range.is_some() {
                        if let crate::types::FileType::Code(lang) = file_type {
                            let callee_names = tilth_core::search::callees::extract_callee_names(
                                &content,
                                lang,
                                m.def_range,
                            );
                            if !callee_names.is_empty() {
                                let first_hop = tilth_core::search::callees::resolve_callees(
                                    &callee_names,
                                    &m.path,
                                    &content,
                                    bloom,
                                );
                                let mut shown: Vec<_> = first_hop
                                    .iter()
                                    .filter(|c| m.def_name.as_ref() != Some(&c.name))
                                    .cloned()
                                    .collect();
                                let total = shown.len();
                                if total > CALLS_SHOWN {
                                    shown.sort_by_key(|c| i32::from(c.file == m.path));
                                    shown.truncate(CALLS_SHOWN);
                                }
                                // The second hop only under the callees shown,
                                // so a hidden one spends none of the budget.
                                let nodes = tilth_core::search::callees::resolve_second_hops(
                                    shown,
                                    &first_hop,
                                    bloom,
                                    CHILDREN_SHOWN,
                                );

                                if !nodes.is_empty() {
                                    out.push_str("\n\n-- calls --");
                                    for n in &nodes {
                                        let c = &n.callee;
                                        let _ = write!(
                                            out,
                                            "\n  {}  {}:{}-{}",
                                            c.name,
                                            rel(&c.file, scope),
                                            c.start_line,
                                            c.end_line
                                        );
                                        if let Some(ref sig) = c.signature {
                                            let _ = write!(out, "  {sig}");
                                        }
                                        for child in &n.children {
                                            let _ = write!(
                                                out,
                                                "\n    -> {}  {}:{}-{}",
                                                child.name,
                                                rel(&child.file, scope),
                                                child.start_line,
                                                child.end_line
                                            );
                                            if let Some(ref sig) = child.signature {
                                                let _ = write!(out, "  {sig}");
                                            }
                                        }
                                        if let Some(more) =
                                            format::and_more(n.children_found, n.children.len())
                                        {
                                            let _ = write!(out, "\n    ... {more}");
                                        }
                                    }
                                    if let Some(more) = format::and_more(total, CALLS_SHOWN) {
                                        let _ = write!(out, "\n  ... {more}");
                                    }
                                }
                            }

                            if let Some(def_range) = m.def_range {
                                let entries =
                                    crate::lang::outline::get_outline_entries(&content, lang);
                                if let Some(parent) = siblings::find_parent_entry(&entries, m.line)
                                {
                                    let refs = siblings::extract_sibling_references(
                                        &content, lang, def_range,
                                    );
                                    if !refs.is_empty() {
                                        let filtered: Vec<String> =
                                            if let Some(ref name) = m.def_name {
                                                refs.into_iter().filter(|r| r != name).collect()
                                            } else {
                                                refs
                                            };

                                        let resolved =
                                            siblings::resolve_siblings(&filtered, &parent.children);
                                        if !resolved.is_empty() {
                                            out.push_str("\n\n-- siblings --");
                                            for s in resolved.iter().take(SIBLINGS_SHOWN) {
                                                let _ = write!(
                                                    out,
                                                    "\n  {}  {}:{}-{}  {}",
                                                    s.name,
                                                    rel(&m.path, scope),
                                                    s.start_line,
                                                    s.end_line,
                                                    s.signature,
                                                );
                                            }
                                            if let Some(more) =
                                                format::and_more(resolved.len(), SIBLINGS_SHOWN)
                                            {
                                                let _ = write!(out, "\n  ... {more}");
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }

                    *expand_remaining -= 1;
                    expanded_files.insert(m.path.clone());
                }
            }
        }
    }
}

/// Format a symbol/content search result.
/// When an outline cache is available, wraps each match in the file's outline context.
/// When `expand > 0`, the top N matches inline actual code (def body or ±10 lines).
/// When there are >5 matches, groups them into facets for easier navigation.
/// Prefer source languages over their compiled equivalents.
/// Higher value = more likely to be the original source.
fn source_priority(path: &Path) -> u8 {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "ts" | "tsx" => 10,
        "rs" | "go" | "py" | "rb" | "java" | "kt" | "scala" | "swift" | "c" | "cpp" | "h"
        | "cs" | "php" => 9,
        "js" | "jsx" | "mjs" | "cjs" => 7,
        _ => 3,
    }
}

/// Find a basename-matching candidate among already-collected search matches.
fn find_basename_candidate(matches: &[Match], query_lower: &str) -> Option<PathBuf> {
    let mut candidate: Option<&Path> = None;
    let mut best_priority: u8 = 0;

    for m in matches {
        let Some(stem) = m.path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if stem.to_ascii_lowercase() != query_lower {
            continue;
        }
        let ext = m.path.extension().and_then(|e| e.to_str()).unwrap_or("");
        let is_code = matches!(
            ext,
            "rs" | "ts"
                | "tsx"
                | "js"
                | "jsx"
                | "go"
                | "py"
                | "rb"
                | "java"
                | "c"
                | "cpp"
                | "h"
                | "cs"
                | "swift"
                | "kt"
                | "scala"
                | "php"
        );
        if !is_code {
            if candidate.is_none() {
                candidate = Some(&m.path);
            }
            continue;
        }
        let prio = source_priority(&m.path);
        if prio > best_priority {
            best_priority = prio;
            candidate = Some(&m.path);
        }
    }

    candidate.map(Path::to_path_buf)
}

/// Format a token count into a human-readable string (e.g. "~1.2k" or "~743").
pub(crate) fn format_token_count(tokens: u64) -> String {
    if tokens >= 1000 {
        format!("~{}.{}k", tokens / 1000, (tokens % 1000) / 100)
    } else {
        format!("~{tokens}")
    }
}

/// Fallback: lightweight directory walk to find a basename-matching file
/// when it didn't survive ranking/truncation in the match set.
fn find_basename_fallback(scope: &Path, query_lower: &str) -> Option<PathBuf> {
    let mut candidate: Option<PathBuf> = None;
    let mut best_priority: u8 = 0;

    let walker = base_walk_builder(scope).max_depth(Some(6)).build();

    for entry in walker.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if stem.to_ascii_lowercase() != *query_lower {
            continue;
        }
        let prio = source_priority(path);
        if prio > best_priority {
            best_priority = prio;
            candidate = Some(path.to_path_buf());
        }
    }

    candidate
}

/// When a file's basename (without extension) matches the query exactly,
/// return a compact outline of that file. Helps concept queries like `cli`
/// surface the file `cli.ts` with structural context instead of scattered text matches.
///
/// Scans the already-collected search results first (fast path), falls back to
/// a lightweight directory walk when the basename file didn't survive truncation.
fn basename_file_outline(
    query: &str,
    matches: &[Match],
    scope: &Path,
    cache: &OutlineCache,
) -> Option<String> {
    let query_lower = query.to_ascii_lowercase();

    // Only trigger for short single-word queries (concept/file-level intent)
    if query_lower.is_empty() || query.contains(' ') || query.contains("::") {
        return None;
    }

    // Find the best candidate among existing matches whose basename matches the query
    let matched_path = find_basename_candidate(matches, &query_lower)
        .or_else(|| find_basename_fallback(scope, &query_lower))?;

    // Read file and generate outline
    let content = crate::read::source::text(&matched_path).ok()?;
    let file_type = crate::lang::detect_file_type(&matched_path);
    let mtime = std::fs::metadata(&matched_path)
        .and_then(|m| m.modified())
        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);

    let outline = cache.get_or_compute(&matched_path, mtime, || {
        crate::read::outline::generate(&matched_path, file_type, &content, false)
    });

    if outline.trim().is_empty() {
        return None;
    }

    let rel_path = rel(&matched_path, scope);
    let line_count = content.lines().count();
    Some(format!(
        "## File overview: {rel_path} ({line_count} lines)\n{outline}"
    ))
}

fn format_search_result(
    result: &SearchResult,
    cache: &OutlineCache,
    session: Option<&Session>,
    bloom: &crate::index::bloom::BloomFilterCache,
    expand: usize,
    budget: Option<u64>,
) -> Result<String, TilthError> {
    format_search_result_impl(result, None, cache, session, bloom, expand, budget, true)
}

fn format_search_result_scopes(
    result: &SearchResult,
    scopes: &[PathBuf],
    cache: &OutlineCache,
    session: Option<&Session>,
    bloom: &crate::index::bloom::BloomFilterCache,
    expand: usize,
    budget: Option<u64>,
) -> Result<String, TilthError> {
    let effective_scopes = merge::minimal_scopes(scopes);
    format_search_result_impl(
        result,
        (effective_scopes.len() > 1).then_some(effective_scopes.as_slice()),
        cache,
        session,
        bloom,
        expand,
        budget,
        true,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "by design: the compatibility API carries explicit selection and rendering context"
)]
#[expect(
    clippy::too_many_lines,
    reason = "by design: keep the ordered analysis or rendering pipeline together so its state and output contract remain explicit"
)]
fn format_search_result_impl(
    result: &SearchResult,
    searched_scopes: Option<&[PathBuf]>,
    cache: &OutlineCache,
    session: Option<&Session>,
    bloom: &crate::index::bloom::BloomFilterCache,
    expand: usize,
    budget: Option<u64>,
    report_total: bool,
) -> Result<String, TilthError> {
    let mut header = searched_scopes.map_or_else(
        || result_header(result),
        |scopes| search_header_for_scopes(result, scopes),
    );
    if matches!(
        result.count_estimate,
        crate::types::CountEstimate::Observed { .. }
    ) {
        header = header.replacen(
            &format!(
                "{} {}",
                result.total_found,
                format::noun(result.total_found, "match", "matches")
            ),
            &format!(
                "at least {} {}",
                result.total_found,
                format::noun(result.total_found, "match", "matches")
            ),
            1,
        );
    }
    let mut out = header;
    out.push_str(&skipped_large_note(result));
    if !result.scope_errors.is_empty() {
        out.push_str("\n\n## Scope errors");
        for failure in &result.scope_errors {
            let _ = write!(
                out,
                "\n- {}: {}",
                tilth_core::shown::path(&failure.scope),
                failure.error
            );
        }
    }
    let mut expand_remaining = expand;
    let mut expanded_files = HashSet::new();
    let mut segments: Vec<(i64, usize, usize)> = Vec::new();

    // File-level retrieval: when a file basename matches the query exactly,
    // prepend a compact outline so the agent gets file-level context first.
    if let Some(file_outline) =
        basename_file_outline(&result.query, &result.matches, &result.scope, cache)
    {
        let _ = write!(out, "\n\n{file_outline}");
    }

    // Apply faceting when there are many matches (>5)
    if result.matches.len() > 5 || result.total_found > result.matches.len() {
        let faceted = facets::facet_matches(result.matches.clone(), &result.scope);
        let totals = &result.facet_totals;

        // Format each non-empty facet with section headers. After a truncated
        // facet's entries, emit a per-facet hidden-count line (`write_hidden_tail`)
        // so the reader sees which facet got cut. The global tail used to live
        // at the end of `format_search_result`; on the facet path we suppress
        // it to avoid double-counting hidden matches across two surfaces —
        // unless there are no per-facet totals to disclose (see below).
        if !faceted.definitions.is_empty() {
            let _ = write!(
                out,
                "\n\n## Definitions ({})",
                count_label(faceted.definitions.len(), totals.definitions)
            );
            format_matches(
                &faceted.definitions,
                &result.scope,
                cache,
                session,
                bloom,
                &mut expand_remaining,
                &mut expanded_files,
                &mut out,
                &mut segments,
            );
            write_hidden_tail(
                &mut out,
                faceted.definitions.len(),
                totals.definitions,
                "definitions",
            );
        } else if totals.definitions > 0 {
            write_hidden_only_facet(&mut out, "Definitions", totals.definitions, "definitions");
        }

        if !faceted.implementations.is_empty() {
            let _ = write!(
                out,
                "\n\n## Implementations ({})",
                count_label(faceted.implementations.len(), totals.implementations)
            );
            format_matches(
                &faceted.implementations,
                &result.scope,
                cache,
                session,
                bloom,
                &mut expand_remaining,
                &mut expanded_files,
                &mut out,
                &mut segments,
            );
            write_hidden_tail(
                &mut out,
                faceted.implementations.len(),
                totals.implementations,
                "implementations",
            );
        } else if totals.implementations > 0 {
            write_hidden_only_facet(
                &mut out,
                "Implementations",
                totals.implementations,
                "implementations",
            );
        }

        if !faceted.tests.is_empty() {
            let _ = write!(
                out,
                "\n\n## Tests ({})",
                count_label(faceted.tests.len(), totals.tests)
            );
            // Compact test format — one line per match, no expand budget consumed
            for m in &faceted.tests {
                let _ = write!(
                    out,
                    "\n  {}:{} — {}",
                    rel(&m.path, &result.scope),
                    m.line,
                    m.text.trim()
                );
            }
            write_hidden_tail(&mut out, faceted.tests.len(), totals.tests, "tests");
        } else if totals.tests > 0 {
            write_hidden_only_facet(&mut out, "Tests", totals.tests, "tests");
        }

        if !faceted.usages_local.is_empty() {
            let _ = write!(
                out,
                "\n\n## Usages — same package ({})",
                count_label(faceted.usages_local.len(), totals.usages_local)
            );
            format_matches(
                &faceted.usages_local,
                &result.scope,
                cache,
                session,
                bloom,
                &mut expand_remaining,
                &mut expanded_files,
                &mut out,
                &mut segments,
            );
            write_hidden_tail(
                &mut out,
                faceted.usages_local.len(),
                totals.usages_local,
                "usages",
            );
        } else if totals.usages_local > 0 {
            write_hidden_only_facet(
                &mut out,
                "Usages — same package",
                totals.usages_local,
                "usages",
            );
        }

        if !faceted.usages_cross.is_empty() {
            let _ = write!(
                out,
                "\n\n## Usages — other ({})",
                count_label(faceted.usages_cross.len(), totals.usages_cross)
            );
            format_matches(
                &faceted.usages_cross,
                &result.scope,
                cache,
                session,
                bloom,
                &mut expand_remaining,
                &mut expanded_files,
                &mut out,
                &mut segments,
            );
            write_hidden_tail(
                &mut out,
                faceted.usages_cross.len(),
                totals.usages_cross,
                "usages",
            );
        } else if totals.usages_cross > 0 {
            write_hidden_only_facet(&mut out, "Usages — other", totals.usages_cross, "usages");
        }

        // Content/regex results carry no per-facet totals (all-zero), so the
        // per-facet hidden tails above cannot disclose the display cap — emit
        // the global tail for them. Faceted symbol results disclose per-facet.
        let facet_totals_present = totals.definitions
            + totals.implementations
            + totals.tests
            + totals.usages_local
            + totals.usages_cross
            > 0;
        if !facet_totals_present && result.total_found > result.matches.len() {
            let omitted = result.total_found - result.matches.len();
            let _ = write!(
                out,
                "\n\n... and {omitted} more matches. Narrow with scope."
            );
        } else {
            let hidden = hidden_beyond_facets(result);
            if hidden > 0 {
                let _ = write!(
                    out,
                    "\n\n... and {hidden} additional matches beyond per-scope collection limits."
                );
            }
        }
    } else {
        // Linear display for ≤5 matches
        format_matches(
            &result.matches,
            &result.scope,
            cache,
            session,
            bloom,
            &mut expand_remaining,
            &mut expanded_files,
            &mut out,
            &mut segments,
        );

        // The faceted path emits a per-facet line for each truncated facet
        // above; printing both there would double-count the same hidden
        // matches.
        if result.total_found > result.matches.len() {
            let omitted = result.total_found - result.matches.len();
            let _ = write!(
                out,
                "\n\n... and {omitted} more matches. Narrow with scope."
            );
        }
    }

    // Apply value-based budget allocation before appending the token footer.
    // Under-budget: byte-identical. Over-budget: drops lowest-value match blocks.
    // budget.unwrap_or(DEFAULT_BUDGET) keeps the no-budget path byte-identical
    // to before this fix — DEFAULT_BUDGET remains the default, it is simply no
    // longer a hardcode that shadows a real caller-supplied budget.
    let budget_tokens = budget.unwrap_or(crate::budget::DEFAULT_BUDGET);
    out = fit_with_expansion_fallback(
        &out,
        &segments,
        budget_tokens,
        if expand > 0 {
            expansion_fallback_marker(result.matches.first(), &result.scope)
        } else {
            None
        },
        true,
        report_total,
        |compact_budget| {
            format_search_result_impl(
                result,
                searched_scopes,
                cache,
                session,
                bloom,
                0,
                Some(compact_budget),
                false,
            )
        },
    )?;

    let tokens = estimate_tokens(out.len() as u64);
    let token_str = format_token_count(tokens);
    let _ = write!(out, "\n\n({token_str} tokens)");

    Ok(out)
}

/// Inline the actual code for a match. Returns `(formatted_block, raw_content)`.
/// The raw content is returned so the caller can reuse it (e.g. for related-file hints)
/// without a redundant file read.
///
/// For definitions: use tree-sitter node range (`def_range`).
/// For usages: ±10 lines around the match.
fn expand_match(m: &Match, scope: &Path) -> Option<(String, String)> {
    let content = crate::read::source::text(&m.path).ok()?;
    let lines: Vec<&str> = content.lines().collect();
    let total = lines.len() as u32;

    let (mut start, end) = if estimate_tokens(content.len() as u64) < EXPAND_FULL_FILE_THRESHOLD {
        (1, total)
    } else {
        let (s, e) = m
            .def_range
            .unwrap_or_else(|| (m.line.saturating_sub(10), m.line.saturating_add(10)));
        (s.max(1), e.min(total))
    };

    // Skip leading import blocks in expanded definitions near top of file
    if m.is_definition && start <= 5 {
        let mut first_non_import = start;
        for i in start..=end {
            let idx = (i - 1) as usize;
            if idx >= lines.len() {
                break;
            }
            let trimmed = lines[idx].trim();
            let is_import = trimmed.starts_with("use ")
                || trimmed.starts_with("import ")
                || trimmed.starts_with("from ")
                || trimmed.starts_with("#include")
                || trimmed.starts_with("require(")
                || trimmed.starts_with("require ")
                || (trimmed.starts_with("const ") && trimmed.contains("= require("));

            if !is_import && !trimmed.is_empty() {
                first_non_import = i;
                break;
            }
        }
        // Guard: only skip if we found at least one non-import line
        if first_non_import > start && first_non_import <= end {
            start = first_non_import;
        }
    }

    let mut out = String::new();
    let _ = write!(out, "\n```{}:{}-{}", rel(&m.path, scope), start, end);

    // Track consecutive blank lines for collapsing
    let mut prev_blank = false;
    for i in start..=end {
        let idx = (i - 1) as usize;
        if idx < lines.len() {
            let line = lines[idx];
            let is_blank = line.trim().is_empty();

            // Skip consecutive blank lines (keep first, drop rest)
            if is_blank && prev_blank {
                continue;
            }

            let _ = write!(out, "\n{i:>4} | {line}");
            prev_blank = is_blank;
        }
    }
    out.push_str("\n```");
    Some((out, content))
}

/// Filter formatted code lines using a set of line numbers to skip.
/// Input is the fenced code block from `expand_match` (opening/closing fence lines
/// plus numbered content lines). Inserts gap markers for runs of >3 skipped lines.
fn filter_code_lines(code: &str, skip_lines: &HashSet<u32>) -> String {
    let mut kept: Vec<String> = Vec::new();
    let mut consecutive_skipped: u32 = 0;

    for segment in code.split('\n') {
        // Fence lines and the leading empty segment pass through unchanged
        if segment.starts_with("```") || segment.is_empty() {
            flush_gap_marker(&mut kept, &mut consecutive_skipped);
            kept.push(segment.to_owned());
            continue;
        }

        // Extract line number from formatted line: "  42 | content"
        let line_num = segment
            .find('|')
            .and_then(|pos| segment[..pos].trim().parse::<u32>().ok());

        if let Some(num) = line_num {
            if skip_lines.contains(&num) {
                consecutive_skipped += 1;
                continue;
            }
        }

        flush_gap_marker(&mut kept, &mut consecutive_skipped);
        kept.push(segment.to_owned());
    }

    kept.join("\n")
}

/// If >3 lines were skipped consecutively, push a gap marker and reset counter.
fn flush_gap_marker(kept: &mut Vec<String>, consecutive_skipped: &mut u32) {
    if *consecutive_skipped > 3 {
        kept.push(format!(
            "       ... ({} lines omitted)",
            *consecutive_skipped
        ));
    }
    *consecutive_skipped = 0;
}

/// Get cached outline string for a file. Returns None for non-code or huge files.
fn get_outline_str(path: &std::path::Path, cache: &OutlineCache) -> Option<std::sync::Arc<str>> {
    let file_type = crate::lang::detect_file_type(path);
    if !matches!(file_type, FileType::Code(_)) {
        return None;
    }
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
    if meta.len() > crate::types::MAX_SOURCE_FILE_SIZE {
        return None;
    }
    Some(cache.get_or_compute(path, mtime, || {
        let content = crate::read::source::text(path).unwrap_or_default();
        read::outline::generate(path, file_type, &content, false)
    }))
}

/// Build outline context around a match — ±2 entries around the enclosing one.
fn outline_context_for_match(
    path: &std::path::Path,
    match_line: u32,
    cache: &OutlineCache,
) -> Option<String> {
    outline_context_for_definition(path, match_line, None, cache)
}

fn outline_context_for_definition(
    path: &std::path::Path,
    match_line: u32,
    preferred_name: Option<&str>,
    cache: &OutlineCache,
) -> Option<String> {
    let outline_str = get_outline_str(path, cache)?;
    let outline_lines: Vec<&str> = outline_str.lines().collect();
    if outline_lines.is_empty() {
        return None;
    }

    let match_idx = outline_lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| {
            let (start, end) = extract_line_range(line)?;
            (start <= match_line && match_line <= end).then_some((
                preferred_name.is_some_and(|name| line.split_whitespace().nth(2) != Some(name)),
                end - start,
                // Definitions retain declaration order for same-named entries
                // (e.g. a class and its constructor). Usages prefer children.
                if preferred_name.is_some() {
                    index
                } else {
                    usize::MAX - index
                },
                index,
            ))
        })
        .min_by_key(|&(mismatch, span, order, _)| (mismatch, span, order))
        .map(|(_, _, _, index)| index)?;

    let start = match_idx.saturating_sub(2);
    let end = (match_idx + 3).min(outline_lines.len());

    let mut context = String::new();
    for (i, line) in outline_lines.iter().enumerate().take(end).skip(start) {
        if i == match_idx {
            let _ = write!(context, "\n-> {line}");
        } else {
            let _ = write!(context, "\n  {line}");
        }
    }
    Some(context)
}

/// Annotate a usage match with its enclosing scope: `"function foo"` /
/// `"class Bar"` for code (via tree-sitter), `"§Heading"` for markdown
/// (via line walk). Returns `None` for top-level matches and unsupported
/// file types — the formatter renders those without an `in …` suffix.
fn enclosing_scope_label(
    path: &std::path::Path,
    match_line: u32,
    cache: &OutlineCache,
) -> Option<String> {
    match crate::lang::detect_file_type(path) {
        FileType::Code(_) => {
            let s = scope::enclosing_definition_at(path, match_line, cache)?;
            Some(format!("{} {}", s.kind, s.name))
        }
        FileType::Markdown => markdown_enclosing_scope(path, match_line),
        _ => None,
    }
}

/// Find the deepest ATX-heading section that encloses `match_line`. Returns
/// the heading text prefixed with `§`. A `# foo` line inside a fenced or
/// indented code block is NOT a heading — the tree-sitter-md block grammar
/// owns that distinction, so we don't need our own fence pre-pass.
fn markdown_enclosing_scope(path: &std::path::Path, match_line: u32) -> Option<String> {
    if match_line == 0 {
        return None;
    }
    let content = crate::read::source::text(path).ok()?;
    let tree = crate::lang::outline::parse_markdown(&content)?;
    let lines: Vec<&str> = content.lines().collect();
    let mut best: Option<(tree_sitter::Node, u32)> = None;
    walk_md_for_enclosing(tree.root_node(), match_line, &mut best);
    let (heading, _) = best?;
    let text = crate::lang::outline::heading_text(heading, &lines);
    if text.is_empty() {
        return None;
    }
    let display: String = if text.chars().count() > 60 {
        let mut s: String = text.chars().take(57).collect();
        s.push_str("...");
        s
    } else {
        text
    };
    Some(format!("§{display}"))
}

fn walk_md_for_enclosing<'a>(
    node: tree_sitter::Node<'a>,
    match_line: u32,
    best: &mut Option<(tree_sitter::Node<'a>, u32)>,
) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() != "section" {
            continue;
        }
        let start = (child.start_position().row + 1) as u32;
        let end_excl = child.end_position();
        let end = if end_excl.column == 0 {
            end_excl.row as u32
        } else {
            (end_excl.row + 1) as u32
        };
        if match_line < start || match_line > end {
            continue;
        }
        // Section contains match_line. Record its heading if it has one,
        // then recurse to find a deeper section.
        let mut sec_cursor = child.walk();
        if let Some(heading) = child
            .children(&mut sec_cursor)
            .find(|c| c.kind() == "atx_heading")
        {
            // Update best to the *deepest* (largest start_line) match.
            match best {
                Some((_, prev_start)) if *prev_start >= start => {}
                _ => *best = Some((heading, start)),
            }
        }
        walk_md_for_enclosing(child, match_line, best);
    }
}

/// Extract (`start_line`, `end_line`) from an outline entry like "[20-115]" or "[16]".
fn extract_line_range(line: &str) -> Option<(u32, u32)> {
    let trimmed = line.trim();
    if !trimmed.starts_with('[') {
        return None;
    }
    let end = trimmed.find(']')?;
    let range_str = &trimmed[1..end];
    if let Some((a, b)) = range_str.split_once('-') {
        let start: u32 = a.trim().parse().ok()?;
        // Handle import ranges like "[1-]"
        let end: u32 = if b.trim().is_empty() {
            start
        } else {
            b.trim().parse().ok()?
        };
        Some((start, end))
    } else {
        let n: u32 = range_str.trim().parse().ok()?;
        Some((n, n))
    }
}

/// Format glob search results (file list with previews).
#[expect(
    clippy::unnecessary_wraps,
    reason = "by design: preserve the shared fallible rendering interface used by callers"
)]
fn format_glob_result(result: &glob::GlobResult, scope: &Path) -> Result<String, TilthError> {
    let header = format!(
        "# Glob: \"{}\" in {} — {} files",
        result.pattern,
        tilth_core::shown::path(&scope),
        result.files.len()
    );

    let mut out = header;
    for file in &result.files {
        let _ = write!(out, "\n  {}", rel(&file.path, scope));
        if let Some(ref preview) = file.preview {
            let _ = write!(out, "  ({preview})");
        }
    }

    if result.total_found > result.files.len() {
        let omitted = result.total_found - result.files.len();
        let _ = write!(out, "\n\n... and {omitted} more files. Narrow with scope.");
    }

    if result.files.is_empty() && !result.available_extensions.is_empty() {
        let _ = write!(
            out,
            "\n\nNo matches. Available extensions in scope: {}",
            result.available_extensions.join(", ")
        );
    }

    Ok(out)
}

fn expansion_fallback_marker(first: Option<&Match>, scope: &Path) -> Option<String> {
    let first = first?;
    if !first.is_definition {
        return None;
    }
    let (start, end) = first.def_range?;
    Some(format!(
        "{}:{start}-{end} [definition]",
        rel(&first.path, scope)
    ))
}

fn with_omitted_total(
    original_body: &str,
    mut fitted: String,
    budget_tokens: u64,
    report_total: bool,
) -> String {
    if !report_total || fitted == original_body {
        return fitted;
    }
    // Omission notes describe removed content; exclude their own bytes from the total.
    let diagnostic_bytes: usize = fitted
        .lines()
        .filter(|line| {
            line.starts_with("!! expansion omitted")
                || (line.starts_with("... ")
                    && line.contains("lower-value match(es) omitted to fit budget"))
        })
        .map(|line| line.len().saturating_add(1))
        .sum();
    let omitted_bytes = original_body
        .len()
        .saturating_add(diagnostic_bytes)
        .saturating_sub(fitted.len());
    if omitted_bytes == 0 {
        return fitted;
    }
    let omitted_tokens = estimate_tokens(omitted_bytes as u64);
    let _ = write!(
        fitted,
        "\n\n... total omitted: {omitted_tokens} tokens (budget: {budget_tokens})"
    );
    fitted
}

fn fit_with_expansion_fallback<F>(
    expanded_body: &str,
    expanded_segments: &[(i64, usize, usize)],
    budget_tokens: u64,
    top_marker: Option<String>,
    has_token_footer: bool,
    report_total: bool,
    compact: F,
) -> Result<String, TilthError>
where
    F: FnOnce(u64) -> Result<String, TilthError>,
{
    let expanded =
        crate::search::alloc::fit_to_budget(expanded_body, expanded_segments, budget_tokens);
    let Some(top_marker) = top_marker else {
        return Ok(with_omitted_total(
            expanded_body,
            expanded,
            budget_tokens,
            report_total,
        ));
    };
    if expanded.contains(&top_marker) {
        return Ok(with_omitted_total(
            expanded_body,
            expanded,
            budget_tokens,
            report_total,
        ));
    }

    // Reserve room for both notices before formatting the compact fallback.
    let max_omitted_tokens = estimate_tokens(expanded_body.len() as u64);
    let note_reserve = format!("\n!! expansion omitted (~{max_omitted_tokens} tokens; budget)");
    let total_reserve = if report_total {
        format!("\n\n... total omitted: {max_omitted_tokens} tokens (budget: {budget_tokens})")
    } else {
        String::new()
    };
    let compact_budget = budget_tokens.saturating_sub(estimate_tokens(
        (note_reserve.len() + total_reserve.len()) as u64,
    ));
    let compact_output = compact(compact_budget)?;
    let compact_body = if has_token_footer {
        let Some(footer_start) = compact_output
            .rfind("\n\n(")
            .filter(|&start| compact_output[start..].ends_with(" tokens)"))
        else {
            return Ok(with_omitted_total(
                expanded_body,
                expanded,
                budget_tokens,
                report_total,
            ));
        };
        &compact_output[..footer_start]
    } else {
        &compact_output[..]
    };

    let heading = format!("### {top_marker}");
    let Some(heading_start) = compact_body.find(&heading) else {
        return Ok(with_omitted_total(
            expanded_body,
            expanded,
            budget_tokens,
            report_total,
        ));
    };
    let after_heading = heading_start + heading.len();
    let match_end = compact_body[after_heading..]
        .find("\n\n")
        .map_or(compact_body.len(), |offset| after_heading + offset);
    let match_body = &compact_body[after_heading..match_end];
    let insert_at = match_body
        .find("\n-> [")
        .and_then(|arrow| {
            match_body[arrow..]
                .find("\n  [")
                .map(|next| after_heading + arrow + next)
        })
        .unwrap_or(match_end);
    let expanded_match_bytes = expanded_segments
        .iter()
        .find(|&&(_, start, end)| expanded_body[start..end].contains(&heading))
        .map_or(expanded_body.len(), |&(_, start, end)| end - start);
    let compact_match_bytes = match_end.saturating_sub(heading_start).saturating_add(2);
    let omitted_expansion_tokens =
        estimate_tokens(expanded_match_bytes.saturating_sub(compact_match_bytes) as u64);
    let note = format!("\n!! expansion omitted (~{omitted_expansion_tokens} tokens; budget)");
    let mut fallback = String::with_capacity(compact_body.len() + note.len());
    fallback.push_str(&compact_body[..insert_at]);
    fallback.push_str(&note);
    fallback.push_str(&compact_body[insert_at..]);
    if estimate_tokens((fallback.len() + total_reserve.len()) as u64) > budget_tokens {
        return Ok(with_omitted_total(
            expanded_body,
            expanded,
            budget_tokens,
            report_total,
        ));
    }
    Ok(with_omitted_total(
        expanded_body,
        fallback,
        budget_tokens,
        report_total,
    ))
}

pub(crate) fn search_glob_page(
    pattern: &str,
    scope: &Path,
    page: crate::listing::Page,
) -> Result<String, TilthError> {
    let result = glob::search_with_page(pattern, scope, Some(page))?;
    let mut output = format!(
        "# Glob: \"{pattern}\" in {}\n\n{}",
        tilth_core::shown::path(&scope),
        page.summary(result.total_found, "files")
    );
    if result.total_found == 0 && !result.available_extensions.is_empty() {
        let _ = write!(
            output,
            "\n\nNo matches. Available extensions in scope: {}",
            result.available_extensions.join(", ")
        );
    }
    for file in result.files {
        let _ = write!(output, "\n  {}", rel(&file.path, scope));
        if let Some(preview) = file.preview {
            let _ = write!(output, "  ({preview})");
        }
    }
    page.append_navigation(&mut output, result.total_found, false);
    Ok(output)
}

const CALLS_SHOWN: usize = 8;
const CHILDREN_SHOWN: usize = 15;
const SIBLINGS_SHOWN: usize = 6;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_size_limit_is_inclusive_for_search_and_cached_parsing() {
        let root = tempfile::tempdir().unwrap();
        let cache = OutlineCache::new();
        for (size, admitted) in [(1_000_000, true), (1_000_001, false)] {
            let path = root.path().join(format!("source_{size}.rs"));
            let mut source =
                String::from("pub fn size_gate_target() {}\nfn caller() { size_gate_target(); }\n");
            let padding = "// source padding\n";
            while source.len() + padding.len() <= size {
                source.push_str(padding);
            }
            source.push_str(&" ".repeat(size - source.len()));
            fs::write(&path, source).unwrap();

            let symbol = symbol::search("size_gate_target", &path, None, None, false).unwrap();
            let content =
                content::search("size_gate_target", &path, false, None, None, false).unwrap();
            assert_eq!(symbol.definitions > 0, admitted, "definition: {size}");
            assert_eq!(symbol.usages > 0, admitted, "usage: {size}");
            assert_eq!(content.total_found > 0, admitted, "content: {size}");
            let regex = content::search("size_gate_.*", &path, true, None, None, false).unwrap();
            assert_eq!(regex.total_found > 0, admitted, "regex: {size}");
            assert_eq!(
                get_outline_str(&path, &cache).is_some(),
                admitted,
                "outline: {size}"
            );
            assert_eq!(
                cache.get_or_parse(&path).is_some(),
                admitted,
                "cache: {size}"
            );
        }
    }

    #[test]
    fn definition_context_keeps_class_when_constructor_has_same_name_and_range() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("Example.cs");
        fs::write(
            &path,
            "class Example { public Example() {\n target();\n} }\n",
        )
        .unwrap();
        let cache = OutlineCache::new();
        let context = outline_context_for_definition(&path, 1, Some("Example"), &cache).unwrap();
        assert!(
            context
                .lines()
                .find(|line| line.starts_with("->"))
                .unwrap()
                .contains("class Example"),
            "{context}"
        );
        let usage = outline_context_for_match(&path, 2, &cache).unwrap();
        assert!(
            usage
                .lines()
                .find(|line| line.starts_with("->"))
                .unwrap()
                .contains("fn Example"),
            "{usage}"
        );
    }

    #[test]
    fn outline_context_equal_ranges_prefer_deeper_scope_and_named_definition() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("service.ts");
        fs::write(&path, "class Example { method() {\n target();\n} }\n").unwrap();
        let cache = OutlineCache::new();
        let usage = outline_context_for_match(&path, 2, &cache).unwrap();
        assert!(
            usage
                .lines()
                .find(|line| line.starts_with("->"))
                .unwrap()
                .contains("method"),
            "{usage}"
        );
        let class = outline_context_for_definition(&path, 1, Some("Example"), &cache).unwrap();
        assert!(
            class
                .lines()
                .find(|line| line.starts_with("->"))
                .unwrap()
                .contains("class Example"),
            "{class}"
        );
        let method = outline_context_for_definition(&path, 1, Some("method"), &cache).unwrap();
        assert!(
            method
                .lines()
                .find(|line| line.starts_with("->"))
                .unwrap()
                .contains("method"),
            "{method}"
        );
    }

    #[test]
    fn outline_context_marks_method_inside_large_class() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("service.ts");
        let source = format!(
            "class Service {{\n first() {{}}\n{} target() {{\n return 42;\n }}\n}}\n",
            "\n".repeat(60)
        );
        fs::write(&path, source).unwrap();
        let context = outline_context_for_match(&path, 63, &OutlineCache::new()).unwrap();
        let marked = context.lines().find(|line| line.starts_with("->")).unwrap();
        assert!(marked.contains("target"), "{context}");
        assert!(!marked.contains("class Service"), "{context}");
    }

    #[test]
    fn missing_requested_scope_is_error_and_successful_scope_is_lower_bound() {
        let root = tempfile::tempdir().unwrap();
        let good = root.path().join("good");
        let missing = root.path().join("missing");
        fs::create_dir(&good).unwrap();
        fs::write(good.join("hit.rs"), "a_unique_scope_marker\n").unwrap();

        let single = search_content_raw_scopes(
            "a_unique_scope_marker",
            std::slice::from_ref(&missing),
            None,
            false,
        );
        assert!(matches!(single, Err(TilthError::IoError { path, .. }) if path == missing));

        let other_missing = root.path().join("also_missing");
        let all_failed = search_content_raw_scopes(
            "a_unique_scope_marker",
            &[missing.clone(), other_missing],
            None,
            false,
        );
        assert!(
            matches!(all_failed, Err(TilthError::ScopedFailures { failures }) if failures.len() == 2)
        );
        assert!(matches!(
            search_symbol_raw("marker", &missing, None, false),
            Err(TilthError::IoError { .. })
        ));
        assert!(matches!(
            glob::search("*.rs", &missing),
            Err(TilthError::IoError { .. })
        ));

        let result = search_content_raw_scopes(
            "a_unique_scope_marker",
            &[good.clone(), missing.clone()],
            None,
            false,
        )
        .unwrap();
        assert_eq!(result.total_found, 1);
        assert!(matches!(
            result.count_estimate,
            crate::types::CountEstimate::Observed { count: 1 }
        ));
        assert_eq!(result.scope_errors.len(), 1);
        let out =
            format_raw_result_scopes(&result, &[good, missing], &OutlineCache::new()).unwrap();
        assert!(out.contains("at least 1 match"), "{out}");
        assert!(out.contains("## Scope errors"), "{out}");
    }

    #[test]
    fn repeated_root_uses_single_scope_presentation() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("hit.rs"), "a_unique_scope_marker\n").unwrap();
        let scopes = vec![root.path().to_path_buf(), root.path().to_path_buf()];
        let result =
            search_content_raw_scopes("a_unique_scope_marker", &scopes, None, false).unwrap();
        let out = format_raw_result_scopes(&result, &scopes, &OutlineCache::new()).unwrap();
        assert!(
            !out.starts_with("# Search: \"a_unique_scope_marker\" in scopes ["),
            "{out}"
        );
        assert!(
            out.starts_with("# Search: \"a_unique_scope_marker\" in "),
            "{out}"
        );
    }

    #[test]
    fn repeated_root_multi_symbol_uses_single_scope_presentation() {
        let root = tempfile::tempdir().unwrap();
        fs::write(
            root.path().join("hit.rs"),
            "pub fn alpha_target() {}\npub fn beta_target() {}\n",
        )
        .unwrap();
        let scopes = vec![root.path().to_path_buf(), root.path().to_path_buf()];
        let out = search_multi_symbol_scopes_expanded(
            &["alpha_target", "beta_target"],
            &scopes,
            &OutlineCache::new(),
            &Session::new(),
            &crate::index::bloom::BloomFilterCache::new(),
            0,
            None,
            None,
            false,
            Some(80),
        )
        .unwrap();
        assert!(!out.contains(" in scopes ["), "{out}");
        assert!(out.contains("# Search: \"alpha_target\" in "), "{out}");
        assert!(out.contains("# Search: \"beta_target\" in "), "{out}");
    }

    #[test]
    fn partial_result_displays_lower_bound_and_error_prelude() {
        let root = tempfile::tempdir().unwrap();
        let good = root.path().join("good");
        let failed = root.path().join("failed");
        let mut result = SearchResult {
            code_definitions: 0,
            skipped_large: Vec::new(),
            skipped_for: String::new(),
            other_owners: Vec::new(),

            query: "target".to_string(),
            scope: root.path().to_path_buf(),
            matches: Vec::new(),
            total_found: 2,
            definitions: 0,
            usages: 2,
            usages_by_qualified_text: false,
            facet_totals: crate::types::FacetTotals {
                usages_cross: 2,
                ..Default::default()
            },
            scope_counts: vec![(good.clone(), 2)],
            count_estimate: crate::types::CountEstimate::Observed { count: 2 },
            scope_errors: vec![crate::types::ScopeError {
                scope: failed.clone(),
                error: TilthError::PermissionDenied {
                    path: failed.clone(),
                },
            }],
            file_ledger: None,
            alias_paths: std::collections::HashMap::new(),
        };
        let out = format_raw_result_scopes(&result, &[good, failed], &OutlineCache::new()).unwrap();
        assert!(out.contains("at least 2 matches"), "{out}");
        assert!(out.contains("## Scope errors"), "{out}");
        assert!(out.contains("[permission denied]"), "{out}");
        result.scope_counts = vec![(PathBuf::from("."), 0)];
        let header =
            search_header_for_scopes(&result, &[PathBuf::from("."), PathBuf::from("/failed")]);
        assert!(header.contains(". (0)"), "{header}");
    }

    #[test]
    fn multi_symbol_sections_keep_one_error_per_failed_scope_through_final_budget() {
        let root = tempfile::tempdir().unwrap();
        let good = root.path().join("good");
        let failed = root.path().join("failed");
        let results: Vec<_> = ["alpha", "beta"]
            .into_iter()
            .map(|query| SearchResult {
                code_definitions: 0,
                skipped_large: Vec::new(),
                skipped_for: String::new(),
                other_owners: Vec::new(),

                query: query.to_string(),
                scope: root.path().to_path_buf(),
                matches: Vec::new(),
                total_found: 1,
                definitions: 0,
                usages: 1,
                usages_by_qualified_text: false,
                facet_totals: crate::types::FacetTotals {
                    usages_cross: 1,
                    ..Default::default()
                },
                scope_counts: vec![(good.clone(), 1)],
                count_estimate: crate::types::CountEstimate::Observed { count: 1 },
                scope_errors: vec![crate::types::ScopeError {
                    scope: failed.clone(),
                    error: TilthError::PermissionDenied {
                        path: failed.clone(),
                    },
                }],
                file_ledger: None,
                alias_paths: std::collections::HashMap::new(),
            })
            .collect();
        assert!(one_root_multi_symbol_header(&results[0]).contains("at least 1 match"));
        let out = format_multi_symbol_scope_results(
            &results,
            &[good, failed],
            &OutlineCache::new(),
            &Session::new(),
            &crate::index::bloom::BloomFilterCache::new(),
            0,
            Some(100),
        )
        .unwrap();
        assert_eq!(out.matches("- ").count(), 1, "{out}");
        assert!(out.contains("# Search: \"alpha\""), "{out}");
        assert!(out.contains("# Search: \"beta\""), "{out}");
        let budgeted = crate::budget::apply(&out, 30);
        assert!(budgeted.contains("## Scope errors") || budgeted == "... truncated");
        assert!(!budgeted.contains("- /failed: permission deni\n"));
    }
    use std::collections::HashSet;
    use std::sync::Mutex;

    /// Collect all file paths from a walker into a sorted Vec.
    fn walk_paths(scope: &Path, glob: Option<&str>) -> Vec<PathBuf> {
        let w = walker(scope, glob).expect("walker failed");
        collect_walk_paths(w)
    }

    fn walk_paths_with_gitignore(scope: &Path, respect_gitignore: bool) -> Vec<PathBuf> {
        let w = base_walk_builder_with_gitignore(scope, respect_gitignore).build_parallel();
        collect_walk_paths(w)
    }

    fn collect_walk_paths(w: ignore::WalkParallel) -> Vec<PathBuf> {
        let paths: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
        w.run(|| {
            let paths = &paths;
            Box::new(move |entry| {
                if let Ok(e) = entry {
                    if e.file_type().is_some_and(|ft| ft.is_file()) {
                        paths.lock().unwrap().push(e.into_path());
                    }
                }
                ignore::WalkState::Continue
            })
        });
        let mut v = paths.into_inner().unwrap();
        v.sort();
        v
    }

    fn extensions(paths: &[PathBuf]) -> HashSet<String> {
        paths
            .iter()
            .filter_map(|p| p.extension())
            .map(|e| e.to_string_lossy().to_string())
            .collect()
    }

    // ── walker unit tests ──

    #[test]
    fn walker_none_returns_all_file_types() {
        let scope = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let all = walk_paths(&scope, None);
        let exts = extensions(&all);
        assert!(exts.contains("rs"), "expected .rs files, got {exts:?}");
        assert_ne!(
            all.len(),
            0,
            "no files walked under {}",
            tilth_core::shown::path(&scope)
        );
    }

    #[test]
    fn walker_gitignore_setting_controls_ignored_files() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join(".git")).unwrap();
        std::fs::create_dir(tmp.path().join("ignored")).unwrap();
        std::fs::write(tmp.path().join(".gitignore"), "ignored/\n").unwrap();
        std::fs::write(tmp.path().join("visible.rs"), "fn visible() {}\n").unwrap();
        std::fs::write(
            tmp.path().join("ignored").join("hidden.rs"),
            "fn hidden() {}\n",
        )
        .unwrap();

        for enabled in [false, true] {
            let rels: HashSet<String> = walk_paths_with_gitignore(tmp.path(), enabled)
                .iter()
                .filter_map(|p| p.strip_prefix(tmp.path()).ok())
                .map(|p| p.to_string_lossy().to_string())
                .collect();
            assert!(
                rels.contains("visible.rs"),
                "visible file missing: {rels:?}"
            );
            assert_eq!(
                rels.contains(
                    &Path::new("ignored")
                        .join("hidden.rs")
                        .to_string_lossy()
                        .into_owned()
                ),
                !enabled,
                "unexpected gitignore behavior with enabled={enabled}: {rels:?}"
            );
        }
    }

    #[test]
    fn walker_respects_tilthignore_by_default() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("ignored")).unwrap();
        std::fs::write(tmp.path().join(".tilthignore"), "ignored/\n").unwrap();
        std::fs::write(tmp.path().join("visible.rs"), "fn visible() {}\n").unwrap();
        std::fs::write(
            tmp.path().join("ignored").join("hidden.rs"),
            "fn hidden() {}\n",
        )
        .unwrap();

        let paths = walk_paths_with_gitignore(tmp.path(), false);
        let rels: HashSet<String> = paths
            .iter()
            .filter_map(|p| p.strip_prefix(tmp.path()).ok())
            .map(|p| p.to_string_lossy().to_string())
            .collect();

        assert!(
            rels.contains("visible.rs"),
            "non-ignored file should be walked: {rels:?}"
        );
        assert!(
            !rels.contains("ignored/hidden.rs"),
            ".tilthignore file should not be walked: {rels:?}"
        );
    }

    #[test]
    fn walker_respects_parent_tilthignore_by_default() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let ignored = src.join("ignored");
        std::fs::create_dir_all(&ignored).unwrap();
        std::fs::write(tmp.path().join(".tilthignore"), "src/ignored/\n").unwrap();
        std::fs::write(src.join("visible.rs"), "fn visible() {}\n").unwrap();
        std::fs::write(ignored.join("hidden.rs"), "fn hidden() {}\n").unwrap();

        let paths = walk_paths_with_gitignore(&src, false);
        let rels: HashSet<String> = paths
            .iter()
            .filter_map(|p| p.strip_prefix(&src).ok())
            .map(|p| p.to_string_lossy().to_string())
            .collect();

        assert!(
            rels.contains("visible.rs"),
            "non-ignored file should be walked: {rels:?}"
        );
        assert!(
            !rels.contains("ignored/hidden.rs"),
            "parent .tilthignore file should not be walked: {rels:?}"
        );
    }

    #[test]
    fn walker_skips_vcs_internal_dirs() {
        // `.jj`/`.hg`/`.svn` are VCS internals like `.git` — never source.
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("real.rs"), "fn main() {}").unwrap();
        for vcs in [".jj", ".hg", ".svn"] {
            let dir = tmp.path().join(vcs);
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("store.rs"), "fn buried() {}").unwrap();
        }

        let names: Vec<String> = walk_paths(tmp.path(), None)
            .iter()
            .filter_map(|p| Some(p.file_name()?.to_str()?.to_string()))
            .collect();
        assert!(
            names.contains(&"real.rs".to_string()),
            "source file must be found: {names:?}"
        );
        assert!(
            !names.contains(&"store.rs".to_string()),
            "VCS-internal file leaked through the walker: {names:?}"
        );
    }

    #[test]
    fn walker_whitelist_filters_to_matching_extension() {
        let scope = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let filtered = walk_paths(&scope, Some("*.rs"));
        assert!(!filtered.is_empty(), "whitelist should find .rs files");
        for p in &filtered {
            assert_eq!(
                p.extension().and_then(|e| e.to_str()),
                Some("rs"),
                "non-.rs file leaked through whitelist: {}",
                tilth_core::shown::path(&p)
            );
        }
    }

    #[test]
    fn walker_negation_excludes_matching_extension() {
        let scope = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let without_rs = walk_paths(&scope, Some("!*.rs"));
        for p in &without_rs {
            assert_ne!(
                p.extension().and_then(|e| e.to_str()),
                Some("rs"),
                ".rs file leaked through negation: {}",
                tilth_core::shown::path(&p)
            );
        }
    }

    #[test]
    fn walker_empty_string_equals_none() {
        let scope = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let all = walk_paths(&scope, None);
        let empty = walk_paths(&scope, Some(""));
        assert_eq!(all.len(), empty.len(), "empty glob should behave like None");
    }

    #[test]
    fn walker_invalid_glob_returns_error() {
        let scope = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let result = walker(&scope, Some("[unclosed"));
        match result {
            Err(TilthError::InvalidQuery { query, reason }) => {
                assert_eq!(query, "[unclosed");
                assert!(
                    reason.contains("invalid glob"),
                    "reason should mention 'invalid glob': {reason}"
                );
            }
            Err(other) => panic!("expected InvalidQuery, got {other}"),
            Ok(_) => panic!("expected Err for invalid glob, got Ok"),
        }
    }

    #[test]
    fn walker_brace_expansion_matches_multiple_extensions() {
        let scope = Path::new(env!("CARGO_MANIFEST_DIR"));
        let filtered = walk_paths(scope, Some("*.{rs,toml}"));
        let exts = extensions(&filtered);
        assert!(
            exts.contains("rs"),
            "brace expansion should include .rs: {exts:?}"
        );
        assert!(
            exts.contains("toml"),
            "brace expansion should include .toml: {exts:?}"
        );
        for ext in &exts {
            assert!(
                ext == "rs" || ext == "toml",
                "unexpected extension leaked: {ext}"
            );
        }
    }

    #[test]
    fn walker_whitelist_fewer_than_unfiltered() {
        // Use project root (not src/) — project root has .toml, .md, .lock etc.
        // alongside .rs files, so *.rs is guaranteed to be a strict subset.
        let scope = Path::new(env!("CARGO_MANIFEST_DIR"));
        let all = walk_paths(scope, None);
        let rs_only = walk_paths(scope, Some("*.rs"));
        assert!(
            rs_only.len() < all.len(),
            "whitelist ({}) should find fewer files than unfiltered ({})",
            rs_only.len(),
            all.len()
        );
    }

    #[test]
    fn walker_path_pattern_restricts_directory() {
        let scope = Path::new(env!("CARGO_MANIFEST_DIR"));
        let filtered = walk_paths(scope, Some("src/**/*.rs"));
        assert!(!filtered.is_empty(), "path pattern should find files");
        let src_dir = scope.join("src");
        for p in &filtered {
            assert!(
                p.starts_with(&src_dir),
                "file outside src/ leaked: {}",
                tilth_core::shown::path(&p)
            );
        }
    }

    // ── end-to-end through search functions ──

    #[test]
    fn content_search_glob_restricts_results() {
        let scope = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let all =
            content::search("TilthError", &scope, false, None, None, false).expect("search failed");
        let rs_only = content::search("TilthError", &scope, false, None, Some("*.rs"), false)
            .expect("search with glob failed");
        let toml_only = content::search("TilthError", &scope, false, None, Some("*.toml"), false)
            .expect("search with toml glob failed");

        assert!(all.total_found > 0, "unfiltered should find TilthError");
        assert!(rs_only.total_found > 0, "*.rs should find TilthError");
        assert_eq!(
            toml_only.total_found, 0,
            "*.toml should not find TilthError in Rust source"
        );
        for m in &rs_only.matches {
            assert_eq!(
                m.path.extension().and_then(|e| e.to_str()),
                Some("rs"),
                "non-.rs match leaked: {}",
                tilth_core::shown::path(&m.path)
            );
        }
    }

    #[test]
    fn symbol_search_glob_restricts_results() {
        let scope = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let rs_result = symbol::search("walker", &scope, None, Some("*.rs"), false)
            .expect("symbol search failed");
        let toml_result = symbol::search("walker", &scope, None, Some("*.toml"), false)
            .expect("symbol search with toml failed");

        assert!(rs_result.total_found > 0, "*.rs should find 'walker'");
        assert_eq!(
            toml_result.total_found, 0,
            "*.toml should not find 'walker'"
        );
        for m in &rs_result.matches {
            assert_eq!(
                m.path.extension().and_then(|e| e.to_str()),
                Some("rs"),
                "non-.rs match in symbol search: {}",
                tilth_core::shown::path(&m.path)
            );
        }
    }

    #[test]
    fn combined_symbol_search_ranks_definition_in_later_scope_before_earlier_usage() {
        let tmp = tempfile::tempdir().unwrap();
        let earlier = tmp.path().join("earlier");
        let later = tmp.path().join("later");
        std::fs::create_dir_all(&earlier).unwrap();
        std::fs::create_dir_all(&later).unwrap();
        std::fs::write(
            earlier.join("usage.rs"),
            "fn first_scope_usage() {\n    target();\n}\n",
        )
        .unwrap();
        std::fs::write(later.join("lib.rs"), "pub fn target() {}\n").unwrap();

        let result = search_symbol_raw_scopes("target", &[earlier, later], None, false)
            .expect("combined search failed");

        assert_eq!(result.total_found, 2, "unexpected matches: {result:#?}");
        assert_eq!(result.definitions, 1);
        assert_eq!(result.usages, 1);
        let first = result.matches.first().expect("missing first match");
        assert!(
            first.is_definition,
            "later-scope definition should outrank earlier usage: {result:#?}"
        );
        assert!(
            first.path.ends_with("later/lib.rs"),
            "first match should come from later scope: {}",
            tilth_core::shown::path(&first.path)
        );
    }

    #[test]
    fn callers_search_glob_restricts_results() {
        let scope = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let single: std::collections::HashSet<String> =
            std::iter::once("walker".to_string()).collect();
        let rs_callers = callers::find_callers_batch(
            &single,
            &scope,
            &bloom,
            Some("*.rs"),
            callers::BATCH_EARLY_QUIT,
        )
        .expect("callers failed");
        let toml_callers = callers::find_callers_batch(
            &single,
            &scope,
            &bloom,
            Some("*.toml"),
            callers::BATCH_EARLY_QUIT,
        )
        .expect("callers toml failed");

        assert!(
            !rs_callers.is_empty(),
            "*.rs should find callers of 'walker'"
        );
        assert!(
            toml_callers.is_empty(),
            "*.toml should not find callers of 'walker'"
        );
        for (_, c) in &rs_callers {
            assert_eq!(
                c.path.extension().and_then(|e| e.to_str()),
                Some("rs"),
                "non-.rs caller leaked: {}",
                tilth_core::shown::path(&c.path)
            );
        }
    }

    #[test]
    fn walker_follows_symlinked_file() {
        let tmp = tempfile::tempdir().unwrap();
        let real_dir = tmp.path().join("real");
        std::fs::create_dir(&real_dir).unwrap();
        std::fs::write(real_dir.join("hello.rs"), "fn main() {}").unwrap();

        let link_dir = tmp.path().join("linked");
        std::fs::create_dir(&link_dir).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(real_dir.join("hello.rs"), link_dir.join("hello.rs")).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(real_dir.join("hello.rs"), link_dir.join("hello.rs"))
            .unwrap();

        let paths = walk_paths(tmp.path(), None);
        let names: Vec<&str> = paths
            .iter()
            .filter_map(|p| p.file_name()?.to_str())
            .collect();
        // Should find hello.rs twice: once in real/, once via the symlink in linked/
        assert_eq!(
            names.iter().filter(|n| **n == "hello.rs").count(),
            2,
            "expected hello.rs from both real and symlinked dirs, got: {names:?}"
        );
    }

    #[test]
    fn walker_follows_symlinked_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let real_dir = tmp.path().join("real_pkg");
        std::fs::create_dir(&real_dir).unwrap();
        std::fs::write(real_dir.join("lib.rs"), "pub fn add() {}").unwrap();
        std::fs::write(real_dir.join("util.rs"), "pub fn helper() {}").unwrap();

        // Symlink the entire directory
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real_dir, tmp.path().join("deps_link")).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(&real_dir, tmp.path().join("deps_link")).unwrap();

        let paths = walk_paths(tmp.path(), None);
        let link_files: Vec<_> = paths
            .iter()
            .filter(|p| p.starts_with(tmp.path().join("deps_link")))
            .collect();
        assert_eq!(
            link_files.len(),
            2,
            "expected 2 files via symlinked directory, got: {link_files:?}"
        );
    }

    #[test]
    fn walker_survives_symlink_cycle() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("real.rs"), "fn main() {}").unwrap();

        // Create a symlink cycle: loop -> .
        #[cfg(unix)]
        std::os::unix::fs::symlink(tmp.path(), tmp.path().join("loop")).unwrap();

        // Should complete without hanging — ignore crate detects the cycle via inode tracking
        let paths = walk_paths(tmp.path(), None);
        let names: Vec<&str> = paths
            .iter()
            .filter_map(|p| p.file_name()?.to_str())
            .collect();
        assert!(
            names.contains(&"real.rs"),
            "should find real.rs despite cycle: {names:?}"
        );
    }

    #[test]
    fn content_search_finds_symbol_through_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let real_dir = tmp.path().join("real");
        std::fs::create_dir(&real_dir).unwrap();
        std::fs::write(
            real_dir.join("api.rs"),
            "pub fn unique_symlink_test_symbol() {}",
        )
        .unwrap();

        // Symlink the directory into the search scope
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real_dir, tmp.path().join("linked")).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(&real_dir, tmp.path().join("linked")).unwrap();

        let result = content::search(
            "unique_symlink_test_symbol",
            tmp.path(),
            false,
            None,
            None,
            false,
        )
        .unwrap();
        // Should find the symbol in both real/api.rs and linked/api.rs
        assert!(
            result.total_found == 1,
            "expected symbol found via both real and symlinked paths, got {}",
            result.total_found
        );
    }

    // ── enclosing_scope_label / markdown tests ──

    #[test]
    fn scope_label_code_combines_kind_and_name() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.ts");
        std::fs::write(&p, "class Foo {\n  bar() {\n    const x = 1;\n  }\n}\n").unwrap();
        let cache = OutlineCache::new();
        let label = enclosing_scope_label(&p, 3, &cache).unwrap();
        assert_eq!(label, "function Foo.bar");
    }

    #[test]
    fn scope_label_markdown_returns_section() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.md");
        std::fs::write(
            &p,
            "# Top\n\n## Cost Accounting\n\nsome text\n\nmore text\n",
        )
        .unwrap();
        let cache = OutlineCache::new();
        let label = enclosing_scope_label(&p, 7, &cache).unwrap();
        assert_eq!(label, "§Cost Accounting");
    }

    #[test]
    fn markdown_scope_truncates_long_headings() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.md");
        let long = "x".repeat(80);
        std::fs::write(&p, format!("## {long}\n\nbody\n")).unwrap();
        let label = markdown_enclosing_scope(&p, 3).unwrap();
        // 60-char window means 57 chars + "..." (display starts after the "§").
        assert!(label.starts_with("§"));
        assert!(label.ends_with("..."));
        assert_eq!(label.chars().count(), 1 + 57 + 3);
    }

    #[test]
    fn markdown_scope_returns_none_before_first_heading() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.md");
        std::fs::write(&p, "preamble line one\npreamble line two\n").unwrap();
        assert!(markdown_enclosing_scope(&p, 2).is_none());
    }

    /// `#`-prefixed lines inside fenced code blocks are NOT headings, so they
    /// must not become the enclosing scope label of usages on adjacent lines.
    /// Pre-fix this returned `§...` derived from a Python comment inside the
    /// fence; post-fix the AST owns the distinction.
    #[test]
    fn markdown_scope_skips_hashes_inside_fenced_code() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.md");
        std::fs::write(
            &p,
            "## Outer\n\nbefore fence\n\n```python\n# fake heading\nx = 1\n```\n\nafter fence\n",
        )
        .unwrap();
        // Line 7 (`x = 1`) is inside the fence; the only real heading is `## Outer`.
        let label = markdown_enclosing_scope(&p, 7).unwrap();
        assert_eq!(label, "§Outer");
    }

    /// `CommonMark` §4.6.1 caps ATX headings at 6 leading `#`s. 7+ hashes is
    /// raw text, not a heading, and must not surface as the enclosing scope.
    /// Pre-AST migration the regex matched `#######` and produced a bogus
    /// `§# Fake Heading 7` label.
    #[test]
    fn markdown_scope_rejects_seven_hash_atx_heading() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.md");
        std::fs::write(
            &p,
            "## Real Heading\n\nbody line\n\n####### Fake Heading 7\n\ntrailing line\n",
        )
        .unwrap();
        // Line 5 is the 7-hash line; line 7 is the line after.
        // Both should resolve to the only real heading, "Real Heading".
        assert_eq!(
            markdown_enclosing_scope(&p, 5),
            Some("§Real Heading".to_string())
        );
        assert_eq!(
            markdown_enclosing_scope(&p, 7),
            Some("§Real Heading".to_string())
        );
    }

    /// `CommonMark` §4.6.1 requires whitespace after the leading `#`s. `##NoSpace`
    /// is paragraph text, not a heading. Pre-AST migration the regex accepted
    /// it and produced `§NoSpace`.
    #[test]
    fn markdown_scope_rejects_no_space_atx_heading() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.md");
        std::fs::write(&p, "## Real Heading\n\n##NoSpace\n\ntrailing line\n").unwrap();
        // Line 3 is the no-space candidate; both line 3 and line 5 must
        // resolve to the only real heading.
        assert_eq!(
            markdown_enclosing_scope(&p, 3),
            Some("§Real Heading".to_string())
        );
        assert_eq!(
            markdown_enclosing_scope(&p, 5),
            Some("§Real Heading".to_string())
        );
    }

    #[test]
    fn format_single_match_renders_usage_scope_suffix() {
        use crate::types::Match;

        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.ts");
        std::fs::write(&p, "class Foo {\n  bar() {\n    const x = 1;\n  }\n}\n").unwrap();

        let m = Match {
            path: p,
            line: 3,
            text: "    const x = 1;".to_string(),
            is_definition: false,
            exact: false,
            file_lines: 5,
            mtime: SystemTime::now(),
            def_range: None,
            def_name: None,
            def_weight: 0,
            is_markdown_heading: false,
            impl_target: None,
        };
        let cache = OutlineCache::new();
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let mut expand_remaining = 0usize;
        let mut expanded_files: HashSet<PathBuf> = HashSet::new();
        let mut out = String::new();

        format_single_match(
            &m,
            tmp.path(),
            &cache,
            None,
            &bloom,
            &mut expand_remaining,
            &mut expanded_files,
            false,
            &mut out,
        );

        assert!(
            out.contains("[usage in function Foo.bar]"),
            "expected scope suffix in output, got: {out}"
        );
    }

    #[test]
    fn grouped_usages_keep_method_and_callback_scopes_separate() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("a.ts");
        let body = "class Foo {\n  first() {\n    target();\n    target();\n  }\n  second() {\n    target();\n    target();\n  }\n}\ndescribe('suite', () => {\n  it('one', () => {\n    target();\n    target();\n  });\n  it('two', () => {\n    target();\n    target();\n  });\n});\n";
        std::fs::write(&path, format!("{body}{}", "\n".repeat(50))).unwrap();
        let matches: Vec<Match> = [3, 4, 7, 8, 13, 14, 17, 18]
            .into_iter()
            .map(|line| Match {
                path: path.clone(),
                line,
                text: "target();".to_string(),
                is_definition: false,
                exact: false,
                file_lines: 70,
                mtime: SystemTime::now(),
                def_range: None,
                def_name: None,
                def_weight: 0,
                is_markdown_heading: false,
                impl_target: None,
            })
            .collect();
        let cache = OutlineCache::new();
        let groups = group_matches(&matches, &cache);
        assert_eq!(groups.len(), 4);
        assert!(groups.iter().all(|g| g.len() == 2));
        let mut output = String::new();
        for group in &groups {
            format_grouped_usages(group, tmp.path(), &cache, &mut output);
        }
        for label in [
            "function Foo.first",
            "function Foo.second",
            "function it('one') callback",
            "function it('two') callback",
        ] {
            assert!(
                output.contains(&format!("[2 usages in {label}]")),
                "{output}"
            );
        }
    }

    #[test]
    fn format_single_match_does_not_duplicate_expanded_line() {
        use crate::types::Match;

        // Small file (<50 lines) with no doc comment above the definition —
        // the outline-context preview at line 627 prints `m.text` verbatim,
        // and expand_match's whole-file expansion (small files expand fully,
        // see EXPAND_FULL_FILE_THRESHOLD) includes that same source line
        // again in the fence right below it.
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("small.rs");
        let src = "pub struct Thing;\n\nimpl Thing {\n    pub fn exit_code(&self) -> i32 {\n        0\n    }\n}\n";
        std::fs::write(&p, src).unwrap();

        let m = Match {
            path: p,
            line: 4,
            text: "    pub fn exit_code(&self) -> i32 {".to_string(),
            is_definition: true,
            exact: true,
            file_lines: 7,
            mtime: SystemTime::now(),
            def_range: Some((4, 6)),
            def_name: Some("exit_code".to_string()),
            def_weight: 100,
            is_markdown_heading: false,
            impl_target: None,
        };
        let cache = OutlineCache::new();
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let mut expand_remaining = 1usize;
        let mut expanded_files: HashSet<PathBuf> = HashSet::new();
        let mut out = String::new();

        format_single_match(
            &m,
            tmp.path(),
            &cache,
            None,
            &bloom,
            &mut expand_remaining,
            &mut expanded_files,
            false,
            &mut out,
        );

        let needle = "pub fn exit_code(&self) -> i32 {";
        let occurrences = out.matches(needle).count();
        assert_eq!(
            occurrences, 1,
            "expanded line must appear exactly once, got {occurrences} in: {out}"
        );
    }

    #[test]
    fn boost_query_routes_impl_target_into_truncation() {
        use crate::types::Match;

        let base = Match {
            path: PathBuf::from("x.rs"),
            line: 1,
            text: String::new(),
            is_definition: true,
            exact: true,
            file_lines: 200,
            mtime: SystemTime::now(),
            def_range: Some((1, 200)),
            def_name: None,
            def_weight: 0,
            is_markdown_heading: false,
            impl_target: None,
        };

        // Plain definition: the searched token is the symbol name in def_name.
        let plain = Match {
            def_name: Some("handle_request".to_string()),
            ..base.clone()
        };
        assert_eq!(boost_query(&plain), Some("handle_request"));

        // impl match: def_name is the rendered label ("impl Iterator for Counter")
        // which never appears in the body — the searched trait lives in
        // impl_target. Regression guard for the dead-boost bug where def_name was
        // passed and the boost matched nothing.
        let impl_match = Match {
            def_name: Some("impl Iterator for Counter".to_string()),
            impl_target: Some("Iterator".to_string()),
            ..base.clone()
        };
        assert_eq!(boost_query(&impl_match), Some("Iterator"));

        // No names: no boost.
        assert_eq!(boost_query(&base), None);
    }

    #[test]
    fn write_hidden_tail_emits_only_when_truncated() {
        let mut out = String::new();
        write_hidden_tail(&mut out, 3, 3, "definitions");
        assert!(out.is_empty(), "no truncation → no tail line, got {out:?}");

        let mut out = String::new();
        write_hidden_tail(&mut out, 10, 14, "definitions");
        assert_eq!(out, "\n\n... and 4 more definitions. Narrow with scope.");

        let mut out = String::new();
        write_hidden_tail(&mut out, 3, 27, "usages");
        assert_eq!(out, "\n\n... and 24 more usages. Narrow with scope.");
    }

    #[test]
    fn count_label_renders_displayed_over_total_only_when_truncated() {
        // No truncation — bare count.
        assert_eq!(count_label(3, 3), "3");
        // Defensive: shown > total (shouldn't happen in practice) — bare count.
        assert_eq!(count_label(4, 3), "4");
        // Truncated — displayed/total form.
        assert_eq!(count_label(10, 14), "10/14");
        // Zero / zero — still bare (no header is emitted at zero anyway).
        assert_eq!(count_label(0, 0), "0");
    }

    #[test]
    fn content_and_regex_hidden_counts_exclude_displayed_matches() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = OutlineCache::new();
        for count in [5usize, 6, 15] {
            std::fs::write(tmp.path().join("data.txt"), "123\n".repeat(count)).unwrap();
            for is_regex in [false, true] {
                let result =
                    content::search("123", tmp.path(), is_regex, None, None, false).unwrap();
                assert_eq!(result.total_found, count);
                assert_eq!(result.matches.len(), count.min(10));
                assert_eq!(
                    hidden_beyond_facets(&result),
                    0,
                    "is_regex={is_regex}, total={}, displayed={}, facets={:?}",
                    result.total_found,
                    result.matches.len(),
                    result.facet_totals,
                );
                let output = format_raw_result(&result, &cache).unwrap();
                if count > 10 {
                    assert!(
                        output.contains(format!("{} more usages", count - 10).as_str()),
                        "{output}"
                    );
                    assert!(!output.contains("additional matches"), "{output}");
                } else {
                    assert!(
                        !output.contains("more usages") && !output.contains("additional matches"),
                        "{output}"
                    );
                }
            }
        }
    }

    #[test]
    fn hidden_beyond_facets_reports_uncategorized_collected_cap_hits() {
        let result = SearchResult {
            code_definitions: 0,
            skipped_large: Vec::new(),
            skipped_for: String::new(),
            other_owners: Vec::new(),

            query: "target".to_string(),
            scope: PathBuf::from("."),
            matches: Vec::new(),
            total_found: 120,
            definitions: 0,
            usages: 120,
            usages_by_qualified_text: false,
            facet_totals: crate::types::FacetTotals {
                usages_local: 40,
                usages_cross: 60,
                ..Default::default()
            },
            scope_counts: Vec::new(),
            count_estimate: crate::types::CountEstimate::Exact(120),
            scope_errors: Vec::new(),
            file_ledger: None,
            alias_paths: std::collections::HashMap::new(),
        };

        assert_eq!(hidden_beyond_facets(&result), 20);
    }

    #[test]
    fn multi_scope_output_shows_scope_counts_and_hidden_only_facets() {
        let root = tempfile::tempdir().unwrap();
        let one = root.path().join("one");
        let two = root.path().join("two");
        let result = SearchResult {
            code_definitions: 0,
            skipped_large: Vec::new(),
            skipped_for: String::new(),
            other_owners: Vec::new(),

            query: "target".to_string(),
            scope: root.path().to_path_buf(),
            matches: Vec::new(),
            total_found: 3,
            definitions: 0,
            usages: 3,
            usages_by_qualified_text: false,
            facet_totals: crate::types::FacetTotals {
                tests: 3,
                ..Default::default()
            },
            scope_counts: vec![(one.clone(), 2), (two.clone(), 1)],
            count_estimate: crate::types::CountEstimate::Exact(3),
            scope_errors: Vec::new(),
            file_ledger: None,
            alias_paths: std::collections::HashMap::new(),
        };
        let out = format_raw_result_scopes(&result, &[one, two], &OutlineCache::new()).unwrap();
        assert!(out.contains("one (2)"), "{out}");
        assert!(out.contains("two (1)"), "{out}");
        assert!(out.contains("## Tests (0/3)"), "{out}");
        assert!(out.contains("more tests"), "{out}");
    }

    #[test]
    fn format_single_match_inlines_markdown_section_after_path_rewrite() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("notes.md");
        std::fs::write(
            &p,
            "# Top\n\n## Session 50\n\nFirst paragraph.\n\nSecond line.\n\n## Other\n\nUnrelated.\n",
        )
        .unwrap();

        let mut result = symbol::search_complete("Session", tmp.path(), None, None).unwrap();
        let mut m = result.matches.remove(0);
        // Alias resolution can choose a display path with a different extension.
        let displayed_path = tmp.path().join("notes.txt");
        std::fs::rename(p, &displayed_path).unwrap();
        m.path = displayed_path;
        let cache = OutlineCache::new();
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let mut expand_remaining = 0usize;
        let mut expanded_files: HashSet<PathBuf> = HashSet::new();
        let mut out = String::new();

        format_single_match(
            &m,
            tmp.path(),
            &cache,
            None,
            &bloom,
            &mut expand_remaining,
            &mut expanded_files,
            false,
            &mut out,
        );

        assert!(
            out.contains("First paragraph."),
            "section body must be inlined, got: {out:?}"
        );
        assert!(
            out.contains("Second line."),
            "section body must include later body lines, got: {out:?}"
        );
        assert!(
            !out.contains("Unrelated."),
            "must stop at section_end, got: {out:?}"
        );
    }

    #[test]
    fn format_single_match_caps_long_markdown_section() {
        use crate::types::Match;

        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("long.md");
        // Heading on line 1, then 60 body lines.
        let mut content = String::from("## Big Section\n");
        for i in 0..60 {
            let _ = writeln!(content, "body line {i}");
        }
        std::fs::write(&p, &content).unwrap();

        let m = Match {
            path: p,
            line: 1,
            text: "## Big Section".to_string(),
            is_definition: true,
            exact: true,
            file_lines: 61,
            mtime: SystemTime::now(),
            def_range: Some((1, 61)),
            def_name: Some("Big Section".to_string()),
            def_weight: 30,
            is_markdown_heading: true,
            impl_target: None,
        };
        let cache = OutlineCache::new();
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let mut expand_remaining = 0usize;
        let mut expanded_files: HashSet<PathBuf> = HashSet::new();
        let mut out = String::new();

        format_single_match(
            &m,
            tmp.path(),
            &cache,
            None,
            &bloom,
            &mut expand_remaining,
            &mut expanded_files,
            false,
            &mut out,
        );

        // Cap is 40 lines; expect 60 - 40 = 20 truncated.
        assert!(
            out.contains("body line 0"),
            "first body line must appear, got: {out:?}"
        );
        assert!(
            out.contains("body line 39"),
            "last kept body line must appear, got: {out:?}"
        );
        assert!(
            !out.contains("body line 40"),
            "body line beyond cap must be trimmed, got: {out:?}"
        );
        assert!(
            out.contains("20 more lines"),
            "must signal truncated lines, got: {out:?}"
        );
        assert!(
            out.contains("--expand"),
            "tail must point to --expand for full section, got: {out:?}"
        );
    }

    /// 99c4a3d's docstring is explicit: the markdown-section preview is a
    /// fixed-cost short-circuit that bypasses the --expand budget. This pins
    /// that intent — passing a non-zero `expand_remaining` must NOT cause
    /// the renderer to skip the cap. Without this guard, a future refactor
    /// could "fix" the short-circuit by routing through expand and turn
    /// every markdown-heading match into a multi-hundred-line preview.
    #[test]
    fn format_single_match_markdown_cap_bypasses_expand_budget() {
        use crate::types::Match;

        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("long.md");
        let mut content = String::from("## Big Section\n");
        for i in 0..60 {
            let _ = writeln!(content, "body line {i}");
        }
        std::fs::write(&p, &content).unwrap();

        let m = Match {
            path: p,
            line: 1,
            text: "## Big Section".to_string(),
            is_definition: true,
            exact: true,
            file_lines: 61,
            mtime: SystemTime::now(),
            def_range: Some((1, 61)),
            def_name: Some("Big Section".to_string()),
            def_weight: 30,
            is_markdown_heading: true,
            impl_target: None,
        };
        let cache = OutlineCache::new();
        let bloom = crate::index::bloom::BloomFilterCache::new();
        // Non-zero expand budget — should NOT change the cap behavior.
        let mut expand_remaining = 5usize;
        let mut expanded_files: HashSet<PathBuf> = HashSet::new();
        let mut out = String::new();

        format_single_match(
            &m,
            tmp.path(),
            &cache,
            None,
            &bloom,
            &mut expand_remaining,
            &mut expanded_files,
            false,
            &mut out,
        );

        // Body lines beyond the cap must still be trimmed.
        assert!(
            !out.contains("body line 40"),
            "cap must apply even with non-zero expand budget, got: {out:?}"
        );
        assert!(
            out.contains("20 more lines"),
            "tail must still report truncated lines, got: {out:?}"
        );
        // Budget must be untouched — short-circuit returns before consuming it.
        assert_eq!(
            expand_remaining, 5,
            "markdown short-circuit must not consume expand budget"
        );
    }

    /// Worst-case bound: with `MAX_MATCHES` = 10 markdown-heading defs each
    /// hitting the 40-line preview cap, total inlined preview content is at
    /// most 10 × 40 = 400 lines. This pins the bound by exercising the cap
    /// and asserting the truncation shape, so a future bump of either
    /// constant can't silently inflate worst-case output without updating
    /// the test.
    #[test]
    fn markdown_preview_cap_constant_unchanged() {
        // Pin both constants — if either changes, this assertion fails and
        // the test author has to consider the worst-case product (currently
        // 10 * 40 = 400 lines extra in default preview, on top of the
        // outline context per match).
        assert_eq!(
            MARKDOWN_PREVIEW_MAX_LINES, 40,
            "if you change MARKDOWN_PREVIEW_MAX_LINES, also re-evaluate the \
             MAX_MATCHES * MARKDOWN_PREVIEW_MAX_LINES worst-case bound \
             (currently 10 * 40 = 400 lines per search response)"
        );
    }

    #[test]
    fn format_grouped_usages_emits_h3_heading() {
        use crate::types::Match;

        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.ts");
        std::fs::write(
            &p,
            "function host() {\n  doThing();\n  doThing();\n  doThing();\n}\n",
        )
        .unwrap();

        let mk = |line: u32| Match {
            path: p.clone(),
            line,
            text: "  doThing();".to_string(),
            is_definition: false,
            exact: false,
            file_lines: 5,
            mtime: SystemTime::now(),
            def_range: None,
            def_name: None,
            def_weight: 0,
            is_markdown_heading: false,
            impl_target: None,
        };
        let m1 = mk(2);
        let m2 = mk(3);
        let m3 = mk(4);
        let group: Vec<&Match> = vec![&m1, &m2, &m3];
        let cache = OutlineCache::new();
        let mut out = String::new();
        format_grouped_usages(&group, tmp.path(), &cache, &mut out);

        assert!(
            out.starts_with("\n\n### "),
            "grouped-usage heading must be H3, got: {out:?}"
        );
        assert!(
            !out.starts_with("\n\n## "),
            "grouped-usage heading must not be H2, got: {out:?}"
        );
    }

    // Verify that format_matches records segment byte ranges correctly.
    // Each push must cover non-empty, non-overlapping ranges that index into `out`.
    #[test]
    fn format_matches_segments_record_correct_byte_ranges() {
        use crate::index::bloom::BloomFilterCache;
        use crate::types::Match;

        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.rs");
        std::fs::write(&p, "fn alpha() {}\nfn beta() {}\nfn gamma() {}\n").unwrap();

        let mk = |line: u32, weight: u16, name: &str| Match {
            path: p.clone(),
            line,
            text: format!("fn {name}()"),
            is_definition: true,
            exact: true,
            file_lines: 3,
            mtime: SystemTime::now(),
            def_range: Some((line, line)),
            def_name: Some(name.to_string()),
            def_weight: weight,
            is_markdown_heading: false,
            impl_target: None,
        };

        let matches = vec![mk(1, 30, "alpha"), mk(2, 10, "beta"), mk(3, 50, "gamma")];
        let cache = OutlineCache::new();
        let bloom = BloomFilterCache::new();
        let mut out = String::from("HEADER");
        let mut segments: Vec<(i64, usize, usize)> = Vec::new();
        let mut expand_remaining = 0usize;
        let mut expanded_files = HashSet::new();

        format_matches(
            &matches,
            tmp.path(),
            &cache,
            None,
            &bloom,
            &mut expand_remaining,
            &mut expanded_files,
            &mut out,
            &mut segments,
        );

        // One segment per match (all singletons — definitions are never grouped).
        assert_eq!(segments.len(), 3, "expected one segment per match");

        // Values must match def_weight casts.
        assert_eq!(segments[0].0, 30i64);
        assert_eq!(segments[1].0, 10i64);
        assert_eq!(segments[2].0, 50i64);

        // Ranges must be valid, non-empty, and non-overlapping.
        let mut cursor = "HEADER".len();
        for (i, &(_, start, end)) in segments.iter().enumerate() {
            assert!(start >= cursor, "segment {i} start < cursor");
            assert!(end > start, "segment {i} is empty");
            assert!(end <= out.len(), "segment {i} end out of bounds");
            // Slice must not panic (validates char-boundary alignment).
            let _ = &out[start..end];
            cursor = end;
        }
    }

    /// Regression for the hardcoded-`DEFAULT_BUDGET` bug: `fit_to_budget` must
    /// receive the caller's real `budget` instead of always being called with
    /// `crate::budget::DEFAULT_BUDGET` (`24_000`). Fixture: one real definition
    /// (`budget_probe_target`, high `def_weight`) plus a usage in a file named
    /// after the query, so `rank::sort`'s `basename_boost` (+500) renders the
    /// usage FIRST despite it being lower-value — this decouples render order
    /// from value order exactly like the audit's live repro. At a small
    /// explicit budget, the positional tail-cut (`budget::apply`) keeps
    /// whatever rendered first (the low-value usage) and severs the
    /// definition; value-based selection (`fit_to_budget`) keeps the
    /// definition (highest value) and drops the usage instead.
    #[test]
    fn search_symbol_expanded_threads_real_budget_into_value_selection() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("definition.rs"),
            "pub fn budget_probe_target() {\n    let _ = 1;\n}\n",
        )
        .unwrap();
        // File stem == query triggers basename_boost(+500), outscoring the
        // definition's own boosts (def_weight*10 + definition_name_boost) so
        // this usage renders FIRST in the linear (<=5 match) format path.
        // Padded with filler lines so its expanded block is large enough that
        // budget 400 must drop ONE of the two blocks — proving which one a
        // real budget drops (positional: whichever renders last; value-based:
        // the lower-value one, regardless of render order).
        let mut usage_body = String::from("fn calls_it() {\n    budget_probe_target();\n");
        for i in 0..60 {
            let _ = writeln!(usage_body, "    let filler_{i} = {i};");
        }
        usage_body.push_str("}\n");
        std::fs::write(tmp.path().join("budget_probe_target.rs"), &usage_body).unwrap();

        let cache = OutlineCache::new();
        let session = Session::new();
        let bloom = crate::index::bloom::BloomFilterCache::new();

        let out = search_symbol_expanded(
            "budget_probe_target",
            tmp.path(),
            &cache,
            &session,
            &bloom,
            2,
            None,
            None,
            false,
            Some(400),
        )
        .unwrap();

        assert!(
            out.contains("fn budget_probe_target"),
            "value-based selection must keep the highest-value block (the \
             definition) even though it rendered last: {out}"
        );
        assert!(
            out.contains("lower-value match(es) omitted to fit budget"),
            "must show fit_to_budget's value-based omission marker, not \
             budget::apply's positional \"... truncated\" marker: {out}"
        );
        assert!(
            !out.contains("... truncated ("),
            "positional tail-cut marker must not appear — the real budget \
             was supposed to reach fit_to_budget directly: {out}"
        );
    }

    /// Regression guard: omitting the budget (`None`) must produce byte-
    /// identical output to before this fix — `DEFAULT_BUDGET` remains the
    /// default, it is simply no longer a hardcode that shadows a real
    /// caller-supplied budget.
    #[test]
    fn search_symbol_expanded_no_budget_matches_default_budget_output() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("definition.rs"),
            "pub fn budget_probe_target() {\n    let _ = 1;\n}\n",
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("budget_probe_target.rs"),
            "fn calls_it() {\n    budget_probe_target();\n}\n",
        )
        .unwrap();

        let cache = OutlineCache::new();
        let session = Session::new();
        let bloom = crate::index::bloom::BloomFilterCache::new();

        let with_none = search_symbol_expanded(
            "budget_probe_target",
            tmp.path(),
            &cache,
            &session,
            &bloom,
            2,
            None,
            None,
            false,
            None,
        )
        .unwrap();

        let session2 = Session::new();
        let with_explicit_default = search_symbol_expanded(
            "budget_probe_target",
            tmp.path(),
            &cache,
            &session2,
            &bloom,
            2,
            None,
            None,
            false,
            Some(crate::budget::DEFAULT_BUDGET),
        )
        .unwrap();

        assert_eq!(
            with_none, with_explicit_default,
            "omitting budget must be identical to explicitly passing DEFAULT_BUDGET"
        );
    }

    /// Content/regex results carry no per-facet totals, so on the faceted
    /// path (>5 matches) neither the facet headings nor their per-facet
    /// hidden tails can disclose the display cap. 15 hits must render as
    /// "10 of 15 matches" plus the global tail — not a bare "10" that reads
    /// as the whole truth.
    #[test]
    fn content_search_discloses_the_display_cap() {
        let tmp = tempfile::tempdir().unwrap();
        for name in ["a.rs", "b.rs", "c.rs"] {
            let mut body = String::new();
            for i in 0..5 {
                let _ = writeln!(body, "let v{i} = needle_alpha;");
            }
            std::fs::write(tmp.path().join(name), body).unwrap();
        }

        let out = search_content_expanded(
            "needle_alpha",
            tmp.path(),
            &OutlineCache::new(),
            &Session::new(),
            0,
            None,
            None,
            false,
            None,
        )
        .unwrap();

        assert!(
            out.contains("10 of 15 matches"),
            "header must disclose the display cap: {out}"
        );
        assert!(
            out.contains("... and 5 more usages"),
            "faceted content results must disclose the per-facet display cap: {out}"
        );
    }
    /// Two things the disclosure must get right on the SYMBOL path, which
    /// carries real per-facet totals: every per-query section header states its
    /// own cap (including the multi-symbol one), and the global "more matches"
    /// tail stays off — a symbol facet already says "more usages", and printing
    /// both would count the same hidden matches twice.
    #[test]
    fn capped_symbol_results_disclose_in_the_header_and_never_globally() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("def.rs"), "pub fn alpha_target() {}\n").unwrap();
        for i in 0..14 {
            std::fs::write(
                tmp.path().join(format!("c{i:02}.rs")),
                format!("fn caller{i}() {{\n    alpha_target();\n}}\n"),
            )
            .unwrap();
        }

        let cache = OutlineCache::new();
        let session = Session::new();
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let single = search_symbol_expanded(
            "alpha_target",
            tmp.path(),
            &cache,
            &session,
            &bloom,
            0,
            None,
            None,
            false,
            None,
        )
        .unwrap();

        assert!(
            single.contains("10 of 15 matches"),
            "capped symbol header must disclose the cap: {single}"
        );
        assert!(
            single.contains("more usages. Narrow with scope."),
            "the truncated facet must still carry its own tail: {single}"
        );
        assert!(
            !single.contains("more matches."),
            "the global tail belongs to content/regex results only: {single}"
        );

        let session = Session::new();
        let multi = search_multi_symbol_expanded(
            &["alpha_target"],
            tmp.path(),
            &cache,
            &session,
            &bloom,
            0,
            None,
            None,
            false,
            None,
        )
        .unwrap();
        assert!(
            multi.contains("10 of 15 matches"),
            "each multi-symbol section header must disclose its own cap: {multi}"
        );
    }
}
