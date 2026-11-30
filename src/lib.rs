#![forbid(unsafe_code)]

pub(crate) mod budget;
pub use tilth_core::cache;
pub(crate) mod classify;
pub mod config;
pub mod diag;
pub mod diff;
pub(crate) mod edit;
pub(crate) mod edit_parse_check;
pub mod error;
pub(crate) mod format;
pub(crate) mod git;
pub use tilth_core::index;
pub mod install;
pub(crate) use tilth_core::lang;
mod listing;
pub mod map;
pub mod mcp;
#[doc(hidden)]
pub mod output;
pub mod overview;
pub(crate) mod read;
mod scope_suggestions;
pub(crate) mod search;
pub mod search_scopes;
pub(crate) mod session;
pub(crate) mod startup_overview;
pub(crate) mod timeout;
pub(crate) mod types;
pub(crate) mod util;

/// Re-exports for the fuzz harness. Not stable; do not depend on this.
/// Items here are only `pub` so `fuzz/fuzz_targets/*.rs` can reach them
/// without us widening the rest of the crate's pub(crate) surface.
#[doc(hidden)]
pub mod __fuzz {
    use std::collections::HashSet;
    use std::path::Path;

    pub use crate::read::outline::code::outline;
    pub use crate::types::Lang;

    /// Wrapper: `strip_noise` is `pub(crate)`, so we re-export via a function
    /// rather than `pub use` (which Rust forbids for less-visible items).
    #[must_use]
    pub fn strip_noise(content: &str, path: &Path, def_range: Option<(u32, u32)>) -> HashSet<u32> {
        crate::search::strip::strip_noise(content, path, def_range)
    }

    /// Wrapper: same pattern for `parse_unified_diff`.
    /// Returns unit because the fuzz target doesn't introspect the result.
    pub fn parse_unified_diff(raw: &str) {
        let _ = crate::diff::parse::parse_unified_diff(raw);
    }
}

use std::path::{Path, PathBuf};
use tilth_core::shown;

use cache::OutlineCache;
use classify::classify;
use error::TilthError;
use types::{QueryType, SearchResult};

#[must_use]
pub fn apply_output_budget(output: &str, budget_tokens: u64) -> String {
    budget::apply(output, budget_tokens)
}

/// Add approximate suggestions to an otherwise complete zero-hit CLI search.
/// This wrapper intentionally leaves raw searches and relationship tools exact.
#[expect(
    clippy::too_many_arguments,
    reason = "by design: the compatibility API carries explicit selection and rendering context"
)]
pub fn append_cli_similarity(
    result: Result<String, TilthError>,
    query: &str,
    scopes: &[PathBuf],
    glob: Option<&str>,
    args: &serde_json::Value,
    offset: i64,
    limit: usize,
    budget: Option<u64>,
) -> Result<String, TilthError> {
    let options = search::similarity::Options::from_args(args).map_err(|reason| {
        TilthError::InvalidQuery {
            query: query.into(),
            reason,
        }
    })?;
    if result.is_err() && !matches!(&result, Err(TilthError::NotFound { .. })) {
        return result;
    }
    if scopes.is_empty() {
        return result;
    }
    let kinds: Vec<_> = scopes.iter().map(|scope| classify(query, scope)).collect();
    if kinds.iter().any(|k| {
        matches!(
            k,
            QueryType::FilePath(_) | QueryType::Glob(_) | QueryType::Regex(_)
        )
    }) {
        return result;
    }
    let parts: Vec<_> = query
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    let multi = query.contains(',')
        && (2..=5).contains(&parts.len())
        && parts.iter().all(|part| classify::is_identifier(part));
    let kind = if multi {
        "symbol"
    } else {
        match &kinds[0] {
            QueryType::Symbol(_) => "symbol",
            QueryType::Content(_) => "content",
            QueryType::Concept(_) => "concept",
            QueryType::Fallthrough(_) => "fallthrough",
            _ => return result,
        }
    };
    let targets = if multi { parts } else { vec![query] };
    let page = listing::Page::new(offset, limit).map_err(|reason| TilthError::InvalidQuery {
        query: query.into(),
        reason,
    })?;
    let original_is_error = result.is_err();
    let base = result
        .as_ref()
        .cloned()
        .unwrap_or_else(|_| format!("# Search: {query:?} — 0 matches"));
    let out = search::similarity::append(
        base.clone(),
        &targets,
        kind,
        scopes,
        None,
        glob,
        options,
        page,
        budget,
        false,
        !original_is_error
            && !multi
            && !args
                .get("_similarity_page_requested")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
    );
    if original_is_error && out == base {
        result
    } else {
        Ok(out)
    }
}

/// What a caller that refuses a file-valued scope can offer instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileScopeHint {
    /// The caller takes a `glob` filter, so it can still reach one file.
    Glob,
    /// The caller has no per-file filter; only the directory can be offered.
    Directory,
}

/// Refuse a `scope` that names a file. One rule for the MCP tools and the CLI.
///
/// Scope only ever narrows a search. A file there used to widen it instead:
/// the MCP tools fell back to the whole root with a warning, and agents treat
/// a successful response as authoritative. `raw` is the scope as the caller
/// wrote it, so the suggested directory stays in the caller's frame (a
/// relative scope keeps resolving under the same `root`). `resolved` is the
/// path to inspect. A path that does not exist passes: callers decide how to
/// treat a missing directory.
pub fn refuse_file_scope(raw: &Path, resolved: &Path, hint: FileScopeHint) -> Result<(), String> {
    if !resolved.exists() || resolved.is_dir() {
        return Ok(());
    }
    let dir = match raw.parent() {
        Some(p) if !p.as_os_str().is_empty() => shown::path(p).to_string(),
        _ => ".".to_string(),
    };
    let name = raw.file_name().map_or_else(
        || shown::path(raw).to_string(),
        |n| shown::path(n).to_string(),
    );
    let fix = match hint {
        FileScopeHint::Glob => format!(
            "To search within one file, set scope to its directory (\"{dir}\") and glob to its name (\"{name}\")."
        ),
        FileScopeHint::Directory => format!("Set scope to its directory (\"{dir}\") instead."),
    };
    Err(format!(
        "scope \"{}\" is a file, and scope must be an existing directory. {fix}",
        shown::path(raw)
    ))
}

/// A hint for a `scope` that is not an existing directory, usually a typo.
/// One rule for the CLI, which refuses the scope, and the MCP tools, which
/// warn and fall back to `root`.
///
/// `raw` is the scope as the caller wrote it and `resolved` the path that
/// was checked, as in [`refuse_file_scope`]. The hint names up to three
/// existing directories whose name is close to the scope's last component,
/// found under the nearest existing parent and up to three levels below it,
/// so `src/serach` suggests `src/search` and `read` suggests `src/read`.
/// With nothing close, it names that nearest existing parent. Suggested
/// paths stay in the caller's frame: a relative scope gets relative paths.
/// The scan runs only when that parent lies inside `project` (the CLI's
/// working directory, or the MCP call's root) or inside a checkout, and
/// neither is the filesystem root or the home directory; anywhere else, the
/// hint names the parent alone.
#[must_use]
pub fn missing_scope_hint(raw: &Path, resolved: &Path, project: &Path) -> String {
    scope_hint(raw, resolved, project, home::home_dir().as_deref())
}

/// [`missing_scope_hint`] with the home directory given.
fn scope_hint(raw: &Path, resolved: &Path, project: &Path, home: Option<&Path>) -> String {
    let Some(wanted) = resolved
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
    else {
        return String::new();
    };
    // A relative path's last parent is "", which names the current directory.
    let dir_or_cwd = |p: &Path| -> PathBuf {
        if p.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            p.to_path_buf()
        }
    };
    let mut base = resolved;
    let mut raw_base = raw;
    while !dir_or_cwd(base).is_dir() {
        let (Some(parent), Some(raw_parent)) = (base.parent(), raw_base.parent()) else {
            return String::new();
        };
        base = parent;
        raw_base = raw_parent;
    }
    let base = dir_or_cwd(base);

    // Scan for close names only inside a project: the caller's own, or the
    // checkout the scope points into. Anywhere else the nearest parent can
    // be `/` or a mount point, where listing directories is slow or, on a
    // stale network mount, blocks. A desktop MCP server often runs in `/`
    // or the home directory, which hold every path, so neither counts.
    let home = home.and_then(|h| h.canonicalize().ok());
    let scannable = |frame: &Path| frame.parent().is_some() && home.as_deref() != Some(frame);
    let in_project = base.canonicalize().is_ok_and(|base| {
        project
            .canonicalize()
            .is_ok_and(|project| scannable(&project) && base.starts_with(project))
            || in_a_checkout(&base, scannable)
    });
    let close = if in_project {
        close_directories(&base, &wanted)
    } else {
        Vec::new()
    };
    if close.is_empty() {
        return format!(
            "The nearest existing directory is \"{}\".",
            shown::path(&dir_or_cwd(raw_base))
        );
    }
    let named: Vec<String> = close
        .iter()
        .map(|rel| format!("\"{}\"", shown::path(&raw_base.join(rel))))
        .collect();
    format!("Did you mean {}?", named.join(" or "))
}

/// Is `dir` inside a checkout: below a `scannable` directory that holds
/// `.git` or a package manifest?
fn in_a_checkout(dir: &Path, scannable: impl Fn(&Path) -> bool) -> bool {
    dir.ancestors()
        .any(|d| scannable(d) && d.join(".git").exists())
        || tilth_core::lang::package_root(dir).is_some_and(scannable)
}

/// Directories under `base` (relative to it) whose name is within a small
/// edit distance of `wanted`, one edit per three characters and at least
/// one, closest and shallowest first. The search goes three levels down and
/// stops after 2,000 directories, skips the walker's `SKIP_DIRS` and hidden
/// directories, and returns at most three names.
fn close_directories(base: &Path, wanted: &str) -> Vec<PathBuf> {
    /// Directories at depth 0 (`base`) to 2 are listed, so their children
    /// reach three levels below `base`.
    const MAX_DEPTH: usize = 3;
    const MAX_DIRS: usize = 2_000;
    let limit = (wanted.chars().count() / 3).max(1);
    let mut found: Vec<(usize, usize, PathBuf)> = Vec::new();
    let mut queue = std::collections::VecDeque::from([(PathBuf::new(), 0usize)]);
    let mut visited = 0;
    while let Some((rel, depth)) = queue.pop_front() {
        if depth >= MAX_DEPTH || visited >= MAX_DIRS {
            break;
        }
        let Ok(entries) = std::fs::read_dir(base.join(&rel)) else {
            continue;
        };
        let mut children: Vec<PathBuf> = entries
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .filter_map(|e| {
                let name = e.file_name().to_str()?.to_string();
                let skip = name.starts_with('.')
                    || tilth_core::search::walk::SKIP_DIRS.contains(&name.as_str());
                (!skip).then(|| rel.join(name))
            })
            .collect();
        children.sort();
        for child in children {
            visited += 1;
            let name = child
                .file_name()
                .map_or_else(String::new, |n| n.to_string_lossy().to_lowercase());
            // Optimal string alignment counts a swapped pair (`scr` for
            // `src`) as one edit, the most common typo in a path.
            let distance = strsim::osa_distance(wanted, &name);
            if distance <= limit {
                found.push((distance, depth, child.clone()));
            }
            queue.push_back((child, depth + 1));
        }
    }
    found.sort();
    found.into_iter().take(3).map(|(_, _, p)| p).collect()
}

/// Holds expanded search dependencies, allocated once.
/// Avoids scattered `Option<T>` + `unwrap()` throughout dispatch.
struct ExpandedCtx {
    session: session::Session,
    bloom: index::bloom::BloomFilterCache,
    expand: usize,
    /// Raises the search match cap (10 → 100) only for explicit `--full`.
    /// File display mode and the output destination do not select this cap.
    full_search: bool,
    /// Caller's real token budget, threaded into `fit_to_budget` so
    /// value-based match selection engages at the caller's actual cap
    /// instead of only above `DEFAULT_BUDGET`.
    budget: Option<u64>,
}

/// The single public API. Everything flows through here:
/// classify → match on query type → return formatted string.
pub fn run(
    query: &str,
    scope: &Path,
    section: Option<&str>,
    budget_tokens: Option<u64>,
    glob: Option<&str>,
    cache: &OutlineCache,
) -> Result<String, TilthError> {
    run_inner(
        query,
        scope,
        section,
        budget_tokens,
        false,
        0,
        glob,
        cache,
        false,
    )
}

/// Full variant forces full file output, bypassing smart views.
/// `cli_full` separately controls the search match cap. Library callers may ask
/// for full file display while retaining the default search cap. This is also
/// the path `--full --expand=0` takes, so explicit `--full` raises the cap even
/// without source expansion.
pub fn run_full(
    query: &str,
    scope: &Path,
    section: Option<&str>,
    budget_tokens: Option<u64>,
    glob: Option<&str>,
    cache: &OutlineCache,
    cli_full: bool,
) -> Result<String, TilthError> {
    run_inner(
        query,
        scope,
        section,
        budget_tokens,
        true,
        0,
        glob,
        cache,
        cli_full,
    )
}

/// Run with expanded search — inline source for top N matches.
/// `full` controls full-file display for `FilePath` queries. `cli_full` controls
/// the search match cap; the CLI derives both from explicit `--full`, regardless
/// of whether stdout is a terminal.
#[expect(
    clippy::too_many_arguments,
    reason = "by design: the compatibility API carries explicit selection and rendering context"
)]
pub fn run_expanded(
    query: &str,
    scope: &Path,
    section: Option<&str>,
    budget_tokens: Option<u64>,
    full: bool,
    expand: usize,
    glob: Option<&str>,
    cache: &OutlineCache,
    cli_full: bool,
) -> Result<String, TilthError> {
    run_inner(
        query,
        scope,
        section,
        budget_tokens,
        full,
        expand,
        glob,
        cache,
        cli_full,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "by design: the compatibility API carries explicit selection and rendering context"
)]
pub fn run_expanded_scopes(
    query: &str,
    scopes: &[PathBuf],
    section: Option<&str>,
    budget_tokens: Option<u64>,
    full: bool,
    expand: usize,
    glob: Option<&str>,
    cache: &OutlineCache,
    cli_full: bool,
) -> Result<String, TilthError> {
    run_expanded_scopes_with_listing(
        query,
        scopes,
        section,
        budget_tokens,
        full,
        expand,
        glob,
        cache,
        cli_full,
        None,
    )
}

/// Explain accepted paging arguments on a view that does not paginate.
#[must_use]
pub fn with_ignored_paging_notice(mut output: String) -> String {
    output.insert_str(
        0,
        "> offset and limit ignored: this view does not support pagination.\n\n",
    );
    output
}

/// Run queries with optional ranked search, directory or Markdown outline pagination.
/// Other views accept valid paging arguments and report that they are ignored.
#[expect(
    clippy::too_many_arguments,
    reason = "by design: the compatibility API carries explicit selection and rendering context"
)]
pub fn run_expanded_scopes_with_listing(
    query: &str,
    scopes: &[PathBuf],
    section: Option<&str>,
    budget_tokens: Option<u64>,
    full: bool,
    expand: usize,
    glob: Option<&str>,
    cache: &OutlineCache,
    cli_full: bool,
    listing_page: Option<(i64, Option<usize>)>,
) -> Result<String, TilthError> {
    run_expanded_scopes_with_sections(
        query,
        scopes,
        &section.into_iter().collect::<Vec<_>>(),
        budget_tokens,
        full,
        expand,
        glob,
        cache,
        cli_full,
        listing_page,
    )
}

/// Run a query with multiple file sections, in the order requested.
#[expect(
    clippy::too_many_arguments,
    reason = "by design: the compatibility API carries explicit selection and rendering context"
)]
pub fn run_expanded_scopes_with_sections(
    query: &str,
    scopes: &[PathBuf],
    sections: &[&str],
    budget_tokens: Option<u64>,
    full: bool,
    expand: usize,
    glob: Option<&str>,
    cache: &OutlineCache,
    cli_full: bool,
    listing_page: Option<(i64, Option<usize>)>,
) -> Result<String, TilthError> {
    if sections.len() > 20 {
        return Err(TilthError::InvalidQuery {
            query: query.into(),
            reason: "at most 20 sections are supported".into(),
        });
    }
    run_inner_scopes(
        query,
        scopes,
        sections,
        budget_tokens,
        full,
        expand,
        glob,
        cache,
        cli_full,
        listing_page,
    )
}

/// Find all callers of a symbol.
pub fn run_callers(
    target: &str,
    scope: &Path,
    expand: usize,
    budget_tokens: Option<u64>,
    glob: Option<&str>,
    full: bool,
) -> Result<String, TilthError> {
    let expand = if expand > 0 { expand } else { 2 };
    run_callers_paginated(target, scope, expand, budget_tokens, glob, full, (0, None))
}

/// Find a page of ranked direct callers. Pagination is independent of the
/// output budget; the offset is zero-based and the limit defaults to 10/100.
pub fn run_callers_paginated(
    target: &str,
    scope: &Path,
    expand: usize,
    budget_tokens: Option<u64>,
    glob: Option<&str>,
    full: bool,
    page: (i64, Option<usize>),
) -> Result<String, TilthError> {
    let bloom = index::bloom::BloomFilterCache::new();
    let output = search::callers::search_callers_page(
        target,
        scope,
        &bloom,
        expand,
        None,
        glob,
        (page.0, page.1.unwrap_or(if full { 100 } else { 10 }).max(1)),
    )?;
    match budget_tokens {
        Some(b) => Ok(apply_callers_output_budget(&output, b)),
        None => Ok(output),
    }
}

/// Cap caller output without advertising a next page past budget-hidden sites.
/// When the requested page cannot fit, retry the same offset with a smaller
/// limit rather than advancing to the originally requested page end.
#[must_use]
pub fn apply_callers_output_budget(output: &str, budget_tokens: u64) -> String {
    budget::apply(
        &prepare_callers_output_budget(output, budget_tokens),
        budget_tokens,
    )
}

/// Remove unsafe continuation hints before a caller response is budgeted.
/// The transport may adapt hint syntax before applying the final output cap.
pub(crate) fn prepare_callers_output_budget(output: &str, budget_tokens: u64) -> String {
    use std::fmt::Write as _;
    if types::estimate_tokens(output.len() as u64) <= budget_tokens {
        return output.to_owned();
    }
    let mut safe = String::new();
    for line in output.lines() {
        if line.starts_with("> Showing call sites ") {
            if let Some(offset) = line
                .split_once("(offset ")
                .and_then(|(_, rest)| rest.split_once(','))
                .map(|(offset, _)| offset)
            {
                let _ = writeln!(safe, "> Budget may truncate this page. Retry --offset {offset} with a smaller --limit before advancing.");
                continue;
            }
        }
        safe.push_str(line);
        safe.push('\n');
    }
    safe
}

/// Analyze blast-radius dependencies of a file.
pub fn run_deps(
    path: &Path,
    scope: &Path,
    budget_tokens: Option<u64>,
) -> Result<String, TilthError> {
    run_deps_with_options(path, scope, budget_tokens, false)
}

/// Analyze dependencies with optional full collection and display.
pub fn run_deps_with_options(
    path: &Path,
    scope: &Path,
    budget_tokens: Option<u64>,
    full: bool,
) -> Result<String, TilthError> {
    let bloom = index::bloom::BloomFilterCache::new();
    let result = search::deps::analyze_deps_with_options(path, scope, &bloom, full)?;
    let budget_usize = budget_tokens.map(|b| b as usize);
    Ok(search::deps::format_deps_with_options(
        &result,
        scope,
        budget_usize,
        full,
    ))
}

/// Grok a symbol: return def + doc + callees + callers + siblings + tests in one call.
///
/// `target_spec` accepts a bare symbol name (`parse_unified_diff`), a path:line
/// pair (`src/diff/parse.rs:7`), or a `Type::method` reference.
/// Relative target paths resolve within `scope` first, then the current
/// checkout directory. Caller discovery remains restricted to `scope`.
pub fn run_grok(target_spec: &str, scope: &Path, full: bool) -> Result<String, TilthError> {
    let bloom = index::bloom::BloomFilterCache::new();
    let session = session::Session::default();
    let caps = if full {
        search::grok::GrokCaps::full()
    } else {
        search::grok::GrokCaps::default()
    };
    let root = crate::config::launch_dir().ok();
    let result =
        search::grok::grok_with_root(target_spec, scope, &bloom, &session, caps, root.as_deref())?;
    Ok(search::grok::format_grok(&result, scope))
}

/// Retrieve a single Grok relationship section without expanding any source bodies.
pub fn run_grok_paginated(
    target: &str,
    scope: &Path,
    full: bool,
    section: Option<&str>,
    page: Option<(i64, Option<usize>)>,
    budget: Option<u64>,
) -> Result<String, TilthError> {
    let invalid = |reason| TilthError::InvalidQuery {
        query: target.into(),
        reason,
    };
    let page = page
        .map(listing::Page::from_tuple)
        .transpose()
        .map_err(invalid)?;
    let Some(section) = section else {
        if page.is_some() {
            return Err(invalid(
                "Grok offset/limit require a section: callers, callees, siblings, or tests".into(),
            ));
        }
        let output = run_grok(target, scope, full)?;
        return Ok(match budget {
            Some(budget) => crate::budget::apply(&output, budget),
            None => output,
        });
    };
    let section = search::grok::Section::parse(section).map_err(invalid)?;
    let page = page.unwrap_or(listing::Page::new(0, listing::DEFAULT_LIMIT).map_err(invalid)?);
    let root = crate::config::launch_dir().ok();
    search::grok::section_page(
        target,
        scope,
        &index::bloom::BloomFilterCache::new(),
        &session::Session::new(),
        root.as_deref(),
        section,
        page,
        budget,
        false,
        "",
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "by design: the compatibility API carries explicit selection and rendering context"
)]
fn run_inner(
    query: &str,
    scope: &Path,
    section: Option<&str>,
    budget_tokens: Option<u64>,
    full: bool,
    expand: usize,
    glob: Option<&str>,
    cache: &OutlineCache,
    cli_full: bool,
) -> Result<String, TilthError> {
    let scopes = [scope.to_path_buf()];
    run_inner_scopes(
        query,
        &scopes,
        &section.into_iter().collect::<Vec<_>>(),
        budget_tokens,
        full,
        expand,
        glob,
        cache,
        cli_full,
        None,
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
fn run_inner_scopes(
    query: &str,
    scopes: &[PathBuf],
    sections: &[&str],
    budget_tokens: Option<u64>,
    full: bool,
    expand: usize,
    glob: Option<&str>,
    cache: &OutlineCache,
    cli_full: bool,
    listing_page: Option<(i64, Option<usize>)>,
) -> Result<String, TilthError> {
    if scopes.is_empty() {
        return Err(TilthError::NotFound {
            path: PathBuf::from("."),
            suggestion: None,
        });
    }
    let mut seen_roots = std::collections::HashSet::new();
    let scopes: Vec<PathBuf> = scopes
        .iter()
        .filter(|scope| {
            seen_roots.insert(scope.canonicalize().unwrap_or_else(|_| (*scope).clone()))
        })
        .cloned()
        .collect();
    let scopes = scopes.as_slice();
    let mut classifications: Vec<_> = scopes.iter().map(|scope| classify(query, scope)).collect();
    let lisp_symbol = classifications
        .iter()
        .all(|kind| matches!(kind, QueryType::Glob(_) | QueryType::Content(_)))
        && lang::commonlisp::needs_symbol_probe(query)
        && lang::commonlisp::has_definition(query, scopes, glob);
    if lisp_symbol {
        // An exact path retains priority over an ambiguous Lisp symbol/glob.
        for (scope, kind) in scopes.iter().zip(&mut classifications) {
            let path = scope.join(query);
            if path.exists() {
                *kind = QueryType::FilePath(path);
            }
        }
    }
    let multi_scope = scopes.len() > 1;
    let has_file_path = classifications
        .iter()
        .any(|query_type| matches!(query_type, QueryType::FilePath(_)));
    let query_type = if multi_scope && has_file_path {
        QueryType::FilePath(PathBuf::from(query))
    } else {
        classifications[0].clone()
    };
    let query_type =
        if lisp_symbol && matches!(query_type, QueryType::Glob(_) | QueryType::Content(_)) {
            QueryType::Symbol(query.to_string())
        } else {
            query_type
        };
    if let Some((offset, limit)) = listing_page {
        listing::Page::new(offset, limit.unwrap_or(listing::DEFAULT_LIMIT)).map_err(|reason| {
            TilthError::InvalidQuery {
                query: query.into(),
                reason,
            }
        })?;
    }

    if let Some((offset, limit)) =
        listing_page.filter(|_| !matches!(query_type, QueryType::FilePath(_) | QueryType::Glob(_)))
    {
        let parts: Vec<_> = query
            .split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .collect();
        let all_identifiers = parts.iter().all(|part| classify::is_identifier(part));
        if parts.len() > 5 && all_identifiers {
            return Err(TilthError::InvalidQuery {
                query: query.into(),
                reason: "multi-symbol search supports 2-5 symbols".into(),
            });
        }
        let multi_symbol = query.contains(',') && (2..=5).contains(&parts.len()) && all_identifiers;
        let (text, kind) = if multi_symbol {
            (query, "symbol")
        } else {
            match &query_type {
                QueryType::Symbol(text) => (text.as_str(), "symbol"),
                QueryType::Content(text) => (text.as_str(), "content"),
                QueryType::Regex(text) => (text.as_str(), "regex"),
                QueryType::Concept(text) => (text.as_str(), "concept"),
                QueryType::Fallthrough(text) => (text.as_str(), "fallthrough"),
                _ => unreachable!("search query"),
            }
        };
        let page = listing::Page::new(offset, limit.unwrap_or(if cli_full { 100 } else { 10 }))
            .map_err(|reason| TilthError::InvalidQuery {
                query: query.into(),
                reason,
            })?;
        // Keep the CLI's existing expansion floor for comma-separated symbols.
        let expand = if multi_symbol && expand == 0 {
            2
        } else {
            expand
        };
        let session = session::Session::new();
        let bloom = index::bloom::BloomFilterCache::new();
        return search::paging::search(
            text,
            kind,
            scopes,
            None,
            glob,
            page,
            cache,
            &session,
            &bloom,
            expand,
            budget_tokens,
            false,
        );
    }
    let use_expanded =
        expand > 0 && !matches!(query_type, QueryType::FilePath(_) | QueryType::Glob(_));

    // Multi-symbol queries keep their own expansion floor, including with expand=0.
    if query.contains(',')
        && !matches!(
            query_type,
            QueryType::Regex(_) | QueryType::Glob(_) | QueryType::FilePath(_)
        )
    {
        let parts: Vec<&str> = query
            .split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .collect();
        let all_identifiers = parts.iter().all(|part| classify::is_identifier(part));
        if parts.len() > 5 && all_identifiers {
            return Err(TilthError::InvalidQuery {
                query: query.to_string(),
                reason: "multi-symbol search supports 2-5 symbols".to_string(),
            });
        }
        if (2..=5).contains(&parts.len()) && all_identifiers {
            let session = session::Session::new();
            let bloom = index::bloom::BloomFilterCache::new();
            let expand = if expand > 0 { expand } else { 2 };
            let output = search::search_multi_symbol_scopes_expanded(
                &parts,
                scopes,
                cache,
                &session,
                &bloom,
                expand,
                None,
                glob,
                cli_full,
                budget_tokens,
            )?;
            return match budget_tokens {
                Some(budget) => Ok(budget::apply(&output, budget)),
                None => Ok(output),
            };
        }
    }

    let output = match query_type {
        QueryType::FilePath(_) => {
            let is_paged_listing = listing_page.is_some()
                || classifications
                    .iter()
                    .any(|kind| matches!(kind,QueryType::FilePath(path) if path.is_dir()));
            let mut outputs = Vec::new();
            let mut failures = Vec::new();
            for (scope_index, (scope, scoped_query_type)) in
                scopes.iter().zip(classifications).enumerate()
            {
                if let Err(source) = std::fs::metadata(scope) {
                    failures.push(crate::types::ScopeError {
                        scope: scope.clone(),
                        error: crate::error::scope_io_error(scope, source),
                    });
                    continue;
                }
                if Path::new(query).is_absolute() && scope_index > 0 {
                    continue;
                }
                let QueryType::FilePath(path) = scoped_query_type else {
                    continue;
                };
                let read = if path.is_dir() {
                    if sections.is_empty() {
                        let (offset, limit) = listing_page.unwrap_or((0, None));
                        let page =
                            listing::Page::new(offset, limit.unwrap_or(listing::DEFAULT_LIMIT))
                                .map_err(|reason| TilthError::InvalidQuery {
                                    query: query.to_string(),
                                    reason,
                                })?;
                        read::list_directory(&path, page, false)
                    } else {
                        Err(TilthError::InvalidQuery {
                            query: query.to_string(),
                            reason: "section is not supported for directory listings".into(),
                        })
                    }
                } else if let Some(value) = listing_page {
                    let page = listing::Page::from_tuple(value).map_err(|reason| {
                        TilthError::InvalidQuery {
                            query: query.into(),
                            reason,
                        }
                    })?;
                    if sections.is_empty() {
                        read::read_file_page(&path, full, cache, false, page, false)
                    } else {
                        read::read_ranges_page(&path, sections, false, page, false)
                    }
                } else if sections.len() > 1 {
                    budget_tokens.map_or_else(
                        || read::read_ranges(&path, sections, false),
                        |budget| read::read_ranges_with_budget(&path, sections, false, budget),
                    )
                } else {
                    read_file_query(
                        &path,
                        scope,
                        sections.first().copied(),
                        full,
                        cache,
                        budget_tokens,
                    )
                };
                match read {
                    Ok(output) => {
                        if multi_scope {
                            let output = if is_paged_listing {
                                output
                            } else {
                                apply_budget(output, budget_tokens)
                            };
                            outputs.push(format!(
                                "# Scope: {}\n\n{output}",
                                tilth_core::shown::path(&scope)
                            ));
                        } else {
                            outputs.push(output);
                        }
                    }
                    Err(error) => failures.push(crate::types::ScopeError {
                        scope: scope.clone(),
                        error,
                    }),
                }
            }
            let output = finish_scoped_operations(
                query,
                &outputs,
                failures,
                if is_paged_listing {
                    None
                } else {
                    budget_tokens
                },
            )?;
            return Ok(if is_paged_listing {
                listing::finish(&output, budget_tokens)
            } else {
                output
            });
        }
        QueryType::Glob(pattern) => {
            let mut outputs = Vec::new();
            let mut failures = Vec::new();
            for scope in scopes {
                let result = if let Some(value) = listing_page {
                    let page = listing::Page::from_tuple(value).map_err(|reason| {
                        TilthError::InvalidQuery {
                            query: query.into(),
                            reason,
                        }
                    })?;
                    search::search_glob_page(&pattern, scope, page)
                } else {
                    search::search_glob(&pattern, scope)
                };
                match result {
                    Ok(output) => {
                        if multi_scope {
                            let output = if listing_page.is_some() {
                                output
                            } else {
                                apply_budget(output, budget_tokens)
                            };
                            outputs.push(format!(
                                "# Scope: {}\n\n{output}",
                                tilth_core::shown::path(&scope)
                            ));
                        } else {
                            outputs.push(output);
                        }
                    }
                    Err(error) => failures.push(crate::types::ScopeError {
                        scope: scope.clone(),
                        error,
                    }),
                }
            }
            let output = finish_scoped_operations(
                query,
                &outputs,
                failures,
                if listing_page.is_some() {
                    None
                } else {
                    budget_tokens
                },
            )?;
            return Ok(if listing_page.is_some() {
                listing::finish(&output, budget_tokens)
            } else {
                output
            });
        }
        _ if use_expanded => {
            let ctx = ExpandedCtx {
                session: session::Session::new(),
                bloom: index::bloom::BloomFilterCache::new(),
                expand,
                full_search: cli_full,
                budget: budget_tokens,
            };
            run_query_expanded(&query_type, scopes, cache, &ctx, glob)?
        }
        _ => run_query_basic(&query_type, scopes, cache, glob, cli_full)?,
    };

    // Expanded search already fits to budget; this preserves the no-op fast path.
    match budget_tokens {
        Some(budget) => Ok(budget::apply(&output, budget)),
        None => Ok(output),
    }
}

fn read_file_query(
    path: &Path,
    scope: &Path,
    section: Option<&str>,
    full: bool,
    cache: &OutlineCache,
    budget: Option<u64>,
) -> Result<String, TilthError> {
    let mut output = read::read_file_with_budget(path, section, full, cache, false, budget)?;
    if section.is_none() && !full && read::would_outline(path) {
        let related = read::imports::resolve_related_files(path);
        if !related.is_empty() {
            let hints: Vec<String> = related
                .iter()
                .filter_map(|path| path.strip_prefix(scope).ok().or(Some(path.as_path())))
                .map(|path| tilth_core::shown::path(&path).to_string())
                .collect();
            output.push_str("\n\n> Related: ");
            output.push_str(&hints.join(", "));
        }
    }
    Ok(output)
}

fn apply_budget(output: String, budget_tokens: Option<u64>) -> String {
    match budget_tokens {
        Some(budget) => budget::apply(&output, budget),
        None => output,
    }
}

#[expect(
    clippy::expect_used,
    reason = "by design: the branch verifies exactly one failure before popping it"
)]
fn finish_scoped_operations(
    query: &str,
    outputs: &[String],
    mut failures: Vec<crate::types::ScopeError>,
    budget_tokens: Option<u64>,
) -> Result<String, TilthError> {
    if outputs.is_empty() {
        return match failures.len() {
            0 => Err(TilthError::NotFound {
                path: PathBuf::from(query),
                suggestion: None,
            }),
            1 => Err(failures.pop().expect("one scope failure").error),
            _ => Err(TilthError::ScopedFailures { failures }),
        };
    }
    let joined = outputs.join("\n\n---\n");
    if failures.is_empty() {
        return Ok(apply_budget(joined, budget_tokens));
    }
    let mut prelude = format!("# Search: \"{query}\"\n\n## Scope errors\n");
    for failure in failures {
        use std::fmt::Write as _;
        let _ = writeln!(
            prelude,
            "- {}: {}",
            tilth_core::shown::path(&failure.scope),
            failure.error
        );
    }
    Ok(apply_budget(
        format!("{}\n\n{joined}", prelude.trim_end()),
        budget_tokens,
    ))
}

fn run_query_expanded(
    query_type: &QueryType,
    scopes: &[PathBuf],
    cache: &OutlineCache,
    ctx: &ExpandedCtx,
    glob: Option<&str>,
) -> Result<String, TilthError> {
    match query_type {
        QueryType::Symbol(name) => search::search_symbol_scopes_expanded(
            name,
            scopes,
            cache,
            &ctx.session,
            &ctx.bloom,
            ctx.expand,
            None,
            glob,
            ctx.full_search,
            ctx.budget,
        ),
        QueryType::Concept(text) if text.contains(' ') => search::search_content_scopes_expanded(
            text,
            scopes,
            cache,
            &ctx.session,
            ctx.expand,
            None,
            glob,
            ctx.full_search,
            ctx.budget,
        ),
        QueryType::Concept(text) | QueryType::Fallthrough(text) => {
            search::search_symbol_scopes_expanded(
                text,
                scopes,
                cache,
                &ctx.session,
                &ctx.bloom,
                ctx.expand,
                None,
                glob,
                ctx.full_search,
                ctx.budget,
            )
        }
        QueryType::Content(text) => search::search_content_scopes_expanded(
            text,
            scopes,
            cache,
            &ctx.session,
            ctx.expand,
            None,
            glob,
            ctx.full_search,
            ctx.budget,
        ),
        QueryType::Regex(pattern) => search::search_regex_scopes_expanded(
            pattern,
            scopes,
            cache,
            &ctx.session,
            ctx.expand,
            None,
            glob,
            ctx.full_search,
            ctx.budget,
        ),
        QueryType::FilePath(_) | QueryType::Glob(_) => {
            unreachable!("non-search query type in expanded path")
        }
    }
}

/// Dispatch basic search queries. Search result collection and formatting are
/// shared with expanded dispatch; only the search operation changes by mode.
fn run_query_basic(
    query_type: &QueryType,
    scopes: &[PathBuf],
    cache: &OutlineCache,
    glob: Option<&str>,
    full_search: bool,
) -> Result<String, TilthError> {
    match query_type {
        QueryType::Symbol(name) => {
            let result = search_symbol_raw_for_scopes(name, scopes, glob, full_search)?;
            format_raw_result_for_scopes(&result, scopes, cache)
        }
        QueryType::Concept(text) if text.contains(' ') => {
            multi_word_concept_search(text, scopes, cache, glob, full_search)
        }
        QueryType::Concept(text) => {
            single_query_search(text, scopes, cache, true, glob, full_search)
        }
        QueryType::Content(text) => {
            let result = search_content_raw_for_scopes(text, scopes, glob, full_search)?;
            format_raw_result_for_scopes(&result, scopes, cache)
        }
        QueryType::Regex(pattern) => {
            let result = search_regex_raw_for_scopes(pattern, scopes, glob, full_search)?;
            format_raw_result_for_scopes(&result, scopes, cache)
        }
        QueryType::Fallthrough(text) => {
            single_query_search(text, scopes, cache, false, glob, full_search)
        }
        QueryType::FilePath(_) | QueryType::Glob(_) => {
            unreachable!("non-search query type in basic path")
        }
    }
}

fn search_symbol_raw_for_scopes(
    query: &str,
    scopes: &[PathBuf],
    glob: Option<&str>,
    full_search: bool,
) -> Result<SearchResult, TilthError> {
    search::search_symbol_raw_scopes(query, scopes, glob, full_search)
}

fn search_content_raw_for_scopes(
    query: &str,
    scopes: &[PathBuf],
    glob: Option<&str>,
    full_search: bool,
) -> Result<SearchResult, TilthError> {
    search::search_content_raw_scopes(query, scopes, glob, full_search)
}

fn search_regex_raw_for_scopes(
    pattern: &str,
    scopes: &[PathBuf],
    glob: Option<&str>,
    full_search: bool,
) -> Result<SearchResult, TilthError> {
    search::search_regex_raw_scopes(pattern, scopes, glob, full_search)
}

fn format_raw_result_for_scopes(
    result: &SearchResult,
    scopes: &[PathBuf],
    cache: &OutlineCache,
) -> Result<String, TilthError> {
    search::format_raw_result_scopes(result, scopes, cache)
}

fn inherit_scope_failures(target: &mut SearchResult, source: &mut SearchResult) {
    target.skipped_large.append(&mut source.skipped_large);
    target.skipped_large.sort();
    target.skipped_large.dedup();
    if target.skipped_for.is_empty() {
        target.skipped_for.clone_from(&source.skipped_for);
    }
    target.other_owners.append(&mut source.other_owners);
    target.other_owners.sort();
    target.other_owners.dedup();
    for failure in source.scope_errors.drain(..) {
        if !target
            .scope_errors
            .iter()
            .any(|existing| existing.scope == failure.scope)
        {
            target.scope_errors.push(failure);
        }
    }
    if !target.scope_errors.is_empty() || !target.skipped_large.is_empty() {
        target.count_estimate = crate::types::CountEstimate::Observed {
            count: target.total_found,
        };
    }
}

/// Shared cascade for single-word Concept and Fallthrough queries.
fn single_query_search(
    text: &str,
    scopes: &[PathBuf],
    cache: &OutlineCache,
    prefer_definitions: bool,
    glob: Option<&str>,
    full_search: bool,
) -> Result<String, TilthError> {
    let mut symbol_result = search_symbol_raw_for_scopes(text, scopes, glob, full_search)?;
    let accept_symbol = if prefer_definitions {
        symbol_result.definitions > 0
    } else {
        symbol_result.total_found > 0
    };

    if accept_symbol {
        return format_raw_result_for_scopes(&symbol_result, scopes, cache);
    }

    let mut content_result = search_content_raw_for_scopes(text, scopes, glob, full_search)?;
    inherit_scope_failures(&mut content_result, &mut symbol_result);
    if content_result.total_found > 0 {
        return format_raw_result_for_scopes(&content_result, scopes, cache);
    }

    if prefer_definitions && symbol_result.total_found > 0 {
        inherit_scope_failures(&mut symbol_result, &mut content_result);
        return format_raw_result_for_scopes(&symbol_result, scopes, cache);
    }

    let path = scopes
        .first()
        .map_or_else(|| PathBuf::from(text), |scope| scope.join(text));
    let suggestion = if scopes.len() == 1 {
        read::suggest_similar_file(&scopes[0], text)
    } else {
        None
    };
    finish_concept_no_hit(&content_result, scopes, cache, path, suggestion)
}

/// Multi-word concept search: exact phrase first, then relaxed word proximity.
fn multi_word_concept_search(
    text: &str,
    scopes: &[PathBuf],
    cache: &OutlineCache,
    glob: Option<&str>,
    full_search: bool,
) -> Result<String, TilthError> {
    let mut content_result = search_content_raw_for_scopes(text, scopes, glob, full_search)?;
    content_result.query = text.to_string();
    if content_result.total_found > 0 {
        return format_raw_result_for_scopes(&content_result, scopes, cache);
    }

    let words: Vec<&str> = text.split_whitespace().collect();
    let relaxed = if words.len() == 2 {
        format!(
            "{}.*{}|{}.*{}",
            regex_syntax::escape(words[0]),
            regex_syntax::escape(words[1]),
            regex_syntax::escape(words[1]),
            regex_syntax::escape(words[0]),
        )
    } else {
        words
            .iter()
            .map(|word| regex_syntax::escape(word))
            .collect::<Vec<_>>()
            .join("|")
    };

    let mut relaxed_result = search_regex_raw_for_scopes(&relaxed, scopes, glob, full_search)?;
    inherit_scope_failures(&mut relaxed_result, &mut content_result);
    relaxed_result.query = text.to_string();
    if relaxed_result.total_found > 0 {
        return format_raw_result_for_scopes(&relaxed_result, scopes, cache);
    }

    let first_word = words.first().copied().unwrap_or(text);
    let path = scopes
        .first()
        .map_or_else(|| PathBuf::from(text), |scope| scope.join(text));
    let suggestion = if scopes.len() == 1 {
        read::suggest_similar_file(&scopes[0], first_word)
    } else {
        None
    };
    finish_concept_no_hit(&relaxed_result, scopes, cache, path, suggestion)
}

fn finish_concept_no_hit(
    result: &SearchResult,
    scopes: &[PathBuf],
    cache: &OutlineCache,
    path: PathBuf,
    suggestion: Option<String>,
) -> Result<String, TilthError> {
    if result.scope_errors.is_empty() {
        Err(TilthError::NotFound { path, suggestion })
    } else {
        format_raw_result_for_scopes(result, scopes, cache)
    }
}

/// Analyze all dependencies before selecting a page of complete dependency records.
pub fn run_deps_paginated(
    path: &Path,
    scope: &Path,
    budget: Option<u64>,
    full: bool,
    page: Option<(i64, Option<usize>)>,
) -> Result<String, TilthError> {
    let Some(value) = page else {
        return run_deps_with_options(path, scope, budget, full);
    };
    let page = listing::Page::from_tuple(value).map_err(|reason| TilthError::InvalidQuery {
        query: tilth_core::shown::path(&path).to_string(),
        reason,
    })?;
    let result = search::deps::analyze_deps_with_options(
        path,
        scope,
        &index::bloom::BloomFilterCache::new(),
        true,
    )?;
    Ok(listing::finish(
        &search::deps::format_deps_page(&result, scope, page, false),
        budget,
    ))
}

/// Apply a final output budget to an assembled set of independently paged scopes.
#[must_use]
pub fn finish_paged_output(output: &str, budget: Option<u64>) -> String {
    listing::finish(output, budget)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concept_phases_choose_definition_and_exact_phrase_across_roots() {
        let tmp = tempfile::tempdir().unwrap();
        let first = tmp.path().join("first");
        let second = tmp.path().join("second");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        std::fs::write(first.join("notes.txt"), "concept_priority_target\n").unwrap();
        std::fs::write(
            second.join("definition.rs"),
            "pub fn concept_priority_target() {}\n",
        )
        .unwrap();
        let scopes = [first.clone(), second.clone()];
        let output = single_query_search(
            "concept_priority_target",
            &scopes,
            &OutlineCache::new(),
            true,
            None,
            false,
        )
        .unwrap();
        assert!(output.contains("definition.rs"), "{output}");
        assert!(output.contains("definition"), "{output}");

        std::fs::write(first.join("exact.txt"), "exact precedence phrase\n").unwrap();
        std::fs::write(
            second.join("relaxed.txt"),
            "phrase before exact precedence\n",
        )
        .unwrap();
        let output = multi_word_concept_search(
            "exact precedence phrase",
            &scopes,
            &OutlineCache::new(),
            None,
            false,
        )
        .unwrap();
        assert!(output.contains("exact.txt"), "{output}");
        assert!(!output.contains("relaxed.txt"), "{output}");
    }

    #[test]
    fn comma_query_zero_expand_keeps_cli_library_floor() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("lib.rs"),
            "pub fn alpha() {}\npub fn beta() {}\n",
        )
        .unwrap();
        let out = run_expanded_scopes(
            "alpha,beta",
            &[tmp.path().to_path_buf()],
            None,
            None,
            false,
            0,
            None,
            &OutlineCache::new(),
            false,
        )
        .unwrap();
        assert!(out.contains("# Search: \"alpha\""), "{out}");
        assert!(out.contains("# Search: \"beta\""), "{out}");
        assert!(out.contains("```"), "{out}");
    }

    #[test]
    fn scoped_file_and_glob_reducer_preserves_failures() {
        let failed = PathBuf::from("/failed");
        let failure = || crate::types::ScopeError {
            scope: failed.clone(),
            error: TilthError::PermissionDenied {
                path: failed.clone(),
            },
        };
        let out = finish_scoped_operations(
            "target.rs",
            &["# Scope: /good\n\nfound".to_string()],
            vec![failure()],
            Some(80),
        )
        .unwrap();
        assert!(out.contains("## Scope errors"), "{out}");
        assert!(out.contains("/failed"), "{out}");
        assert!(out.contains("found"), "{out}");

        let error = finish_scoped_operations("target.rs", &[], vec![failure(), failure()], None)
            .unwrap_err();
        assert!(matches!(error, TilthError::ScopedFailures { .. }));
    }

    #[test]
    fn concept_phase_error_inheritance_keeps_typed_code_and_lower_bound() {
        let failed = PathBuf::from("/failed");
        let make_result = |query: &str, total_found: usize| SearchResult {
            code_definitions: 0,
            skipped_large: Vec::new(),
            skipped_for: String::new(),
            other_owners: Vec::new(),

            query: query.to_string(),
            scope: PathBuf::from("/"),
            matches: Vec::new(),
            total_found,
            definitions: 0,
            usages: total_found,
            usages_by_qualified_text: false,
            facet_totals: crate::types::FacetTotals::default(),
            scope_counts: Vec::new(),
            count_estimate: crate::types::CountEstimate::Exact(total_found),
            scope_errors: Vec::new(),
            file_ledger: None,
            alias_paths: std::collections::HashMap::new(),
        };
        let mut symbol = make_result("target", 0);
        symbol.scope_errors.push(crate::types::ScopeError {
            scope: failed.clone(),
            error: TilthError::PermissionDenied {
                path: failed.clone(),
            },
        });
        let mut content = make_result("target", 2);
        inherit_scope_failures(&mut content, &mut symbol);
        assert!(symbol.scope_errors.is_empty());
        assert_eq!(content.scope_errors.len(), 1);
        assert_eq!(content.scope_errors[0].scope, failed);
        assert_eq!(content.scope_errors[0].error.exit_code(), 4);
        assert_eq!(
            content.count_estimate,
            crate::types::CountEstimate::Observed { count: 2 }
        );
    }

    #[test]
    fn concept_no_hit_keeps_partial_scope_failure_instead_of_not_found() {
        let root = tempfile::tempdir().unwrap();
        let good = root.path().join("good");
        let failed = root.path().join("failed");
        let result = SearchResult {
            code_definitions: 0,
            skipped_large: Vec::new(),
            skipped_for: String::new(),
            other_owners: Vec::new(),

            query: "missing phrase".to_string(),
            scope: root.path().to_path_buf(),
            matches: Vec::new(),
            total_found: 0,
            definitions: 0,
            usages: 0,
            usages_by_qualified_text: false,
            facet_totals: crate::types::FacetTotals::default(),
            scope_counts: vec![(good.clone(), 0)],
            count_estimate: crate::types::CountEstimate::Observed { count: 0 },
            scope_errors: vec![crate::types::ScopeError {
                scope: failed.clone(),
                error: TilthError::PermissionDenied {
                    path: failed.clone(),
                },
            }],
            file_ledger: None,
            alias_paths: std::collections::HashMap::new(),
        };
        let out = finish_concept_no_hit(
            &result,
            &[good, failed],
            &OutlineCache::new(),
            PathBuf::from("missing phrase"),
            None,
        )
        .unwrap();
        assert!(out.contains("at least 0 matches"), "{out}");
        assert!(out.contains("## Scope errors"), "{out}");
        assert!(out.contains("[permission denied]"), "{out}");
    }

    /// Directories and missing paths pass; only an existing file is refused.
    /// A bare file name suggests "." so the hint never names an empty scope.
    #[test]
    fn refuse_file_scope_only_refuses_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("x.py");
        std::fs::write(&file, "").unwrap();
        let missing = dir.path().join("nope");

        assert!(refuse_file_scope(dir.path(), dir.path(), FileScopeHint::Glob).is_ok());
        assert!(refuse_file_scope(&missing, &missing, FileScopeHint::Glob).is_ok());

        let err = refuse_file_scope(Path::new("x.py"), &file, FileScopeHint::Directory)
            .expect_err("an existing file must be refused");
        assert_eq!(
            err,
            "scope \"x.py\" is a file, and scope must be an existing directory. \
             Set scope to its directory (\".\") instead."
        );
    }

    /// A checkout with `src/search`, `src/read` and `docs`.
    fn dir_tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        for d in ["src/search", "src/read", "docs"] {
            std::fs::create_dir_all(dir.path().join(d)).unwrap();
        }
        dir
    }

    /// A typo in the last component names the close sibling, in the frame
    /// the caller wrote the scope in.
    #[test]
    #[cfg_attr(
        windows,
        ignore = "Windows prints relative paths with backslashes, #426"
    )]
    fn missing_scope_hint_names_a_close_sibling() {
        let dir = dir_tree();
        let hint = missing_scope_hint(
            Path::new("src/serach"),
            &dir.path().join("src/serach"),
            dir.path(),
        );
        assert_eq!(hint, "Did you mean \"src/search\"?");
    }

    /// A directory given without its parent is found deeper in the tree.
    #[test]
    #[cfg_attr(
        windows,
        ignore = "Windows prints relative paths with backslashes, #426"
    )]
    fn missing_scope_hint_finds_the_name_deeper() {
        let dir = dir_tree();
        let hint = missing_scope_hint(Path::new("read"), &dir.path().join("read"), dir.path());
        assert_eq!(hint, "Did you mean \"src/read\"?");
    }

    /// With nothing close, the hint names the nearest directory that exists.
    #[test]
    fn missing_scope_hint_falls_back_to_the_nearest_parent() {
        let dir = dir_tree();
        let raw = dir.path().join("src/zzqqxx/deeper");
        let hint = missing_scope_hint(&raw, &raw, dir.path());
        let src = dir.path().join("src");
        assert_eq!(
            hint,
            format!(
                "The nearest existing directory is \"{}\".",
                shown::path(&src)
            )
        );
    }

    /// The close-name scan stays inside the project. A scope whose nearest
    /// existing parent is above it (`/`, `/Users`, a mount point) used to
    /// list up to 2,000 directories there, and a stale network mount can
    /// block that. Such a hint names the nearest directory and scans nothing.
    #[test]
    fn missing_scope_hint_does_not_scan_above_the_project() {
        let dir = tempfile::tempdir().expect("tempdir");
        for d in ["src/search", "docs"] {
            std::fs::create_dir_all(dir.path().join(d)).unwrap();
        }
        let project = dir.path().join("src");
        let raw = dir.path().join("dosc");
        let hint = missing_scope_hint(&raw, &raw, &project);
        assert_eq!(
            hint,
            format!(
                "The nearest existing directory is \"{}\".",
                shown::path(dir.path())
            )
        );
    }

    /// A frame of `/` or the home directory, the usual working directory of
    /// a desktop MCP server, holds every path, so it let the scan run
    /// anywhere. Such a frame grants no scan.
    #[test]
    fn missing_scope_hint_does_not_scan_from_a_frame_of_root_or_home() {
        let dir = dir_tree();
        let raw = dir.path().join("dosc");
        let nearest = format!(
            "The nearest existing directory is \"{}\".",
            shown::path(dir.path())
        );
        assert_eq!(missing_scope_hint(&raw, &raw, Path::new("/")), nearest);
        assert_eq!(
            scope_hint(&raw, &raw, dir.path(), Some(dir.path())),
            nearest
        );
        // A checkout at home is no project either.
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let elsewhere = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            scope_hint(&raw, &raw, elsewhere.path(), Some(dir.path())),
            nearest
        );
    }

    /// An absolute scope into another checkout still gets the close name.
    #[test]
    fn missing_scope_hint_scans_the_checkout_the_scope_points_into() {
        let dir = dir_tree();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let elsewhere = tempfile::tempdir().expect("tempdir");
        let raw = dir.path().join("dosc");
        let hint = missing_scope_hint(&raw, &raw, elsewhere.path());
        let docs = dir.path().join("docs");
        assert_eq!(hint, format!("Did you mean \"{}\"?", shown::path(&docs)));
    }

    /// 15 files, each carrying one instance of every query shape that reaches
    /// `run_inner` with `expand == 0`, so one fixture covers them all.
    fn fixture() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        for i in 0..15 {
            std::fs::write(
                dir.path().join(format!("file_{i:02}.rs")),
                "// tag 424242\n\
                 // 424242 marks widget, see src/widget.rs\n\
                 pub fn widget() {}\n\
                 pub fn WidgetThing() {}\n",
            )
            .expect("write fixture");
        }
        dir
    }

    /// Every query shape `run_inner` can dispatch with `expand == 0`, each
    /// labelled with the route it takes, so a dropped forwarding names itself
    /// in the failure message. "cascade" is `single_query_search`, reached
    /// from two different arms and accepting at two different stages;
    /// "phrase" is `multi_word_concept_search`, whose exact and relaxed
    /// stages call different raw searches; the multi-symbol branch leaves
    /// `run_query_basic` entirely.
    const UNEXPANDED_QUERIES: &[(&str, &str)] = &[
        ("WidgetThing", "Symbol arm -> search_symbol"),
        ("widget", "Concept arm -> cascade, symbol stage"),
        ("marks", "Concept arm -> cascade, content stage"),
        ("424242", "Content arm -> search_content"),
        ("/4242[0-9]{2}/", "Regex arm -> search_regex"),
        ("tag 424242", "phrase -> search_content_raw"),
        ("widget 424242", "phrase -> search_regex_raw"),
        ("src/widget.rs", "Fallthrough arm -> cascade"),
        ("widget,WidgetThing", "multi-symbol branch"),
    ];

    /// Every `# Search: ...` header count in the output. Each reports one
    /// result's `matches.len()` after the cap; multi-symbol emits one header
    /// per symbol, every other shape exactly one.
    fn header_match_counts(output: &str) -> Vec<usize> {
        let counts: Vec<usize> = output
            .lines()
            .filter(|line| line.starts_with("# Search:"))
            .map(|line| {
                let (_, tail) = line.rsplit_once("— ").expect("header count separator");
                tail.split_whitespace()
                    .next()
                    .expect("count token")
                    .parse()
                    .expect("numeric match count")
            })
            .collect();
        assert!(!counts.is_empty(), "no search header in output");
        counts
    }

    #[test]
    fn expanded_dispatch_routes_query_shapes_for_single_and_multiple_scopes() {
        let empty = tempfile::tempdir().unwrap();
        let populated = fixture();
        let scopes = [empty.path().to_path_buf(), populated.path().to_path_buf()];
        let cache = OutlineCache::new();
        let queries = [
            ("WidgetThing", "symbol", true),
            ("widget", "single-word concept", true),
            ("424242", "content", true),
            ("/4242[0-9]{2}/", "regex", true),
            ("tag 424242", "phrase concept", true),
            ("missing/widget.rs", "fallthrough", false),
        ];

        for &(query, route, has_matches) in &queries {
            if route == "fallthrough" {
                assert!(matches!(
                    classify(query, populated.path()),
                    QueryType::Fallthrough(_)
                ));
            }

            let single = run_expanded(
                query,
                populated.path(),
                None,
                None,
                false,
                1,
                Some("*.rs"),
                &cache,
                false,
            )
            .unwrap_or_else(|err| panic!("single-scope {route} query {query:?}: {err}"));
            let single_counts = header_match_counts(&single);
            assert_eq!(single_counts.len(), 1, "single-scope {route}: {single}");
            assert_eq!(
                single_counts[0] > 0,
                has_matches,
                "single-scope {route} query {query:?}: {single}"
            );
            assert_eq!(
                single.contains("```"),
                has_matches,
                "single-scope {route} query {query:?} should inline source iff it matches"
            );

            let multiple = run_expanded_scopes(
                query,
                &scopes,
                None,
                None,
                false,
                1,
                Some("*.rs"),
                &cache,
                false,
            )
            .unwrap_or_else(|err| panic!("multi-scope {route} query {query:?}: {err}"));
            let multiple_counts = header_match_counts(&multiple);
            assert_eq!(multiple_counts.len(), 1, "multi-scope {route}: {multiple}");
            assert_eq!(
                multiple_counts[0] > 0,
                has_matches,
                "multi-scope {route} query {query:?}: {multiple}"
            );
            assert_eq!(
                multiple.contains("```"),
                has_matches,
                "multi-scope {route} query {query:?} should inline source iff it matches"
            );
        }
    }

    /// Three fixture properties are load-bearing for the coverage above and
    /// easy to break by editing the file body. Pin them here so such an edit
    /// fails loudly instead of quietly collapsing three cascade stages into
    /// one.
    #[test]
    fn fixture_keeps_the_cascade_stages_apart() {
        let dir = fixture();
        let scope = dir.path();

        // "widget" is accepted at the symbol stage, so it never falls through.
        let widget =
            search::search_symbol_raw("widget", scope, None, false).expect("symbol search");
        assert!(widget.definitions > 0, "widget must have definitions");

        // "marks" has no definition but does have content hits, so it is the
        // only query that exercises the content stage of the cascade.
        let marks = search::search_symbol_raw("marks", scope, None, false).expect("symbol search");
        assert_eq!(marks.definitions, 0, "marks must have no definition");
        let marks_text =
            search::search_content_raw_scopes("marks", &[scope.to_path_buf()], None, false)
                .expect("content");
        assert!(marks_text.total_found > 0, "marks must have content hits");

        // "widget 424242" must not appear verbatim, or the multi-word search
        // stops at the exact-phrase stage and never reaches the relaxed regex.
        let phrase =
            search::search_content_raw_scopes("widget 424242", &[scope.to_path_buf()], None, false)
                .expect("content");
        assert_eq!(phrase.total_found, 0, "the phrase must not match verbatim");
    }

    /// `--full --expand=0` lands here: `expand == 0` keeps `run_inner` off the
    /// expanded dispatch, and every entry point it reaches instead used to
    /// receive a hardcoded `false`, handing back 10 of the up-to-100 matches
    /// `--full` had asked for.
    #[test]
    fn run_full_raises_match_cap_on_every_unexpanded_path() {
        let dir = fixture();
        let cache = OutlineCache::new();
        for &(query, path) in UNEXPANDED_QUERIES {
            let out = run_full(query, dir.path(), None, None, Some("*.rs"), &cache, true)
                .unwrap_or_else(|e| panic!("{path}: {query:?} failed: {e}"));
            for shown in header_match_counts(&out) {
                assert!(
                    shown > 10,
                    "{path}: {query:?} with --full --expand=0 showed {shown} matches, want >10"
                );
            }
        }
    }

    #[test]
    fn multi_scope_full_raises_unexpanded_match_cap() {
        let dir = fixture();
        let empty = tempfile::tempdir().unwrap();
        let cache = OutlineCache::new();
        let scopes = [dir.path().to_path_buf(), empty.path().to_path_buf()];
        for &(query, path) in UNEXPANDED_QUERIES {
            let out = run_expanded_scopes(
                query,
                &scopes,
                None,
                None,
                true,
                0,
                Some("*.rs"),
                &cache,
                true,
            )
            .unwrap_or_else(|e| panic!("{path}: {query:?} failed: {e}"));
            for shown in header_match_counts(&out) {
                assert!(shown > 10, "{path}: {query:?} showed only {shown} matches");
            }
        }
    }

    /// Forcing full file display through the library must not raise the search
    /// match cap unless `cli_full` is also set.
    #[test]
    fn run_full_keeps_default_cap_without_cli_full() {
        let dir = fixture();
        let cache = OutlineCache::new();
        for &(query, path) in UNEXPANDED_QUERIES {
            let out = run_full(query, dir.path(), None, None, Some("*.rs"), &cache, false)
                .unwrap_or_else(|e| panic!("{path}: {query:?} failed: {e}"));
            for shown in header_match_counts(&out) {
                assert!(
                shown <= 10,
                "{path}: {query:?} full file mode without cli_full showed {shown} matches, want at most 10"
            );
            }
        }
    }

    #[test]
    fn multi_scope_file_path_can_resolve_in_later_scope() {
        let tmp = tempfile::tempdir().unwrap();
        let empty = tmp.path().join("empty");
        let has_file = tmp.path().join("has_file");
        std::fs::create_dir_all(&empty).unwrap();
        std::fs::create_dir_all(&has_file).unwrap();
        std::fs::write(
            has_file.join("only_later.txt"),
            "content from the later scope\n",
        )
        .unwrap();
        std::fs::write(
            empty.join("noise.rs"),
            "fn unrelated() {\n    // only_later.txt should not be searched here\n}\n",
        )
        .unwrap();

        let cache = OutlineCache::new();
        let out = run_expanded_scopes(
            "only_later.txt",
            &[empty, has_file],
            None,
            None,
            false,
            0,
            None,
            &cache,
            false,
        )
        .expect("later-scope file path should be read");

        assert!(
            out.contains("content from the later scope"),
            "expected file contents from later scope, got: {out}"
        );
        assert!(
            !out.contains("noise.rs"),
            "missing-scope file path must not be reclassified as a search: {out}"
        );
    }

    #[test]
    fn multi_scope_file_path_keeps_later_success_when_earlier_read_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let first = tmp.path().join("first");
        let second = tmp.path().join("second");
        std::fs::create_dir_all(first.join("target.txt")).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        std::fs::write(second.join("target.txt"), "readable later-scope content\n").unwrap();

        let cache = OutlineCache::new();
        let out = run_expanded_scopes(
            "target.txt",
            &[first, second],
            None,
            None,
            false,
            0,
            None,
            &cache,
            false,
        )
        .expect("a failed file read in one scope should not discard another scope's result");

        assert!(out.contains("readable later-scope content"), "{out}");
    }

    #[test]
    fn multi_scope_glob_includes_matches_from_each_scope() {
        let tmp = tempfile::tempdir().unwrap();
        let first = tmp.path().join("first");
        let second = tmp.path().join("second");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        std::fs::write(first.join("first.txt"), "first scope\n").unwrap();
        std::fs::write(second.join("second.txt"), "second scope\n").unwrap();

        let cache = OutlineCache::new();
        let out = run_expanded_scopes(
            "*.txt",
            &[first.clone(), second.clone()],
            None,
            None,
            false,
            0,
            None,
            &cache,
            false,
        )
        .expect("glob results should be collected from both scopes");

        for (scope, file) in [(&first, "first.txt"), (&second, "second.txt")] {
            assert!(
                out.contains(&format!("# Scope: {}", tilth_core::shown::path(&scope)))
                    && out.contains(file),
                "missing glob output for {}: {out}",
                tilth_core::shown::path(&scope)
            );
        }
    }

    #[test]
    fn multi_scope_file_path_budgets_joined_output() {
        const BUDGET: u64 = 40;
        let tmp = tempfile::tempdir().unwrap();
        let first = tmp.path().join("first");
        let second = tmp.path().join("second");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        let content = "line contains enough text to consume budget\n".repeat(100);
        for scope in [&first, &second] {
            std::fs::write(scope.join("large.txt"), &content).unwrap();
        }

        let scopes = [first, second];
        let cache = OutlineCache::new();
        let per_scope_outputs = scopes
            .iter()
            .map(|scope| {
                let path = scope.join("large.txt");
                let output = read_file_query(&path, scope, None, true, &cache, None).unwrap();
                format!(
                    "# Scope: {}\n\n{}",
                    tilth_core::shown::path(&scope),
                    budget::apply(&output, BUDGET)
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n---\n");
        let expected = budget::apply(&per_scope_outputs, BUDGET);
        assert_ne!(
            per_scope_outputs, expected,
            "joined fixture should exceed the aggregate budget"
        );

        let actual = run_expanded_scopes(
            "large.txt",
            &scopes,
            None,
            Some(BUDGET),
            true,
            0,
            None,
            &cache,
            false,
        )
        .expect("multi-scope file path should succeed");

        assert_eq!(actual, expected);
    }

    #[test]
    fn multi_scope_absolute_file_path_is_read_once() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("only_once.txt");
        std::fs::write(&file, "absolute file content\n").unwrap();
        let first = tmp.path().join("first");
        let second = tmp.path().join("second");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();

        let cache = OutlineCache::new();
        let out = run_expanded_scopes(
            file.to_str().unwrap(),
            &[first, second],
            None,
            None,
            false,
            0,
            None,
            &cache,
            false,
        )
        .unwrap();
        assert_eq!(out.matches("absolute file content").count(), 1, "{out}");
    }

    #[test]
    fn multi_scope_relative_file_path_reads_each_root_specific_target() {
        let tmp = tempfile::tempdir().unwrap();
        let first = tmp.path().join("first");
        let second = tmp.path().join("second");
        std::fs::create_dir_all(first.join("src")).unwrap();
        std::fs::create_dir_all(second.join("src")).unwrap();
        std::fs::write(first.join("src/x.rs"), "first relative target\n").unwrap();
        std::fs::write(second.join("src/x.rs"), "second relative target\n").unwrap();

        let out = run_expanded_scopes(
            "src/x.rs",
            &[first.clone(), second.clone()],
            None,
            None,
            false,
            0,
            None,
            &OutlineCache::new(),
            false,
        )
        .expect("each scope should resolve its own relative file");

        assert!(out.contains("first relative target"), "{out}");
        assert!(out.contains("second relative target"), "{out}");
        assert!(
            out.contains(&format!("# Scope: {}", tilth_core::shown::path(&first))),
            "{out}"
        );
        assert!(
            out.contains(&format!("# Scope: {}", tilth_core::shown::path(&second))),
            "{out}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn multi_scope_duplicate_canonical_file_roots_read_once_and_keep_first_label() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let first = tmp.path().join("first");
        let alias = tmp.path().join("alias");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::write(first.join("same.txt"), "one physical file read\n").unwrap();
        symlink(&first, &alias).unwrap();

        let out = run_expanded_scopes(
            "same.txt",
            &[first.clone(), alias.clone()],
            None,
            None,
            false,
            0,
            None,
            &OutlineCache::new(),
            false,
        )
        .expect("duplicate canonical roots should succeed");

        assert_eq!(out.matches("one physical file read").count(), 1, "{out}");
        assert!(
            out.contains(&tilth_core::shown::path(&first).to_string()),
            "{out}"
        );
        assert!(!out.contains("# Scope:"), "{out}");
        assert!(
            !out.contains(&tilth_core::shown::path(&alias).to_string()),
            "{out}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn duplicate_canonical_glob_roots_use_single_root_presentation() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let first = tmp.path().join("first");
        let alias = tmp.path().join("alias");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::write(first.join("only.rs"), "pub fn only() {}\n").unwrap();
        symlink(&first, &alias).unwrap();
        let out = run_expanded_scopes(
            "*.rs",
            &[first, alias],
            None,
            None,
            false,
            0,
            None,
            &OutlineCache::new(),
            false,
        )
        .unwrap();
        assert!(out.contains("only.rs"), "{out}");
        assert!(!out.contains("# Scope:"), "{out}");
    }

    #[test]
    fn one_root_scope_entry_point_preserves_legacy_output() {
        let dir = fixture();
        let cache = OutlineCache::new();
        let direct = run_expanded(
            "424242",
            dir.path(),
            None,
            None,
            false,
            0,
            Some("*.rs"),
            &cache,
            false,
        )
        .expect("single-root search should succeed");
        let through_scopes = run_expanded_scopes(
            "424242",
            &[dir.path().to_path_buf()],
            None,
            None,
            false,
            0,
            Some("*.rs"),
            &cache,
            false,
        )
        .expect("one-element scope search should succeed");

        assert_eq!(through_scopes, direct);
    }

    #[test]
    fn multi_scope_multi_symbol_applies_budget_after_joining_sections() {
        let tmp = tempfile::tempdir().unwrap();
        let one = tmp.path().join("one");
        let two = tmp.path().join("two");
        std::fs::create_dir_all(&one).unwrap();
        std::fs::create_dir_all(&two).unwrap();
        std::fs::write(
            one.join("alpha.rs"),
            "pub fn alpha() {\n    let alpha_value = 1;\n}\n",
        )
        .unwrap();
        std::fs::write(
            two.join("beta.rs"),
            "pub fn beta() {\n    let beta_value = 2;\n}\n",
        )
        .unwrap();

        let cache = OutlineCache::new();
        let out = run_expanded_scopes(
            "alpha,beta",
            &[one, two],
            None,
            Some(80),
            false,
            2,
            None,
            &cache,
            false,
        )
        .expect("multi-symbol search should succeed");

        assert_eq!(
            out,
            budget::apply(&out, 80),
            "multi-symbol multi-scope output must be globally budgeted after sections are joined"
        );
    }

    #[test]
    fn multi_scope_multi_symbol_expands_two_symbols_with_two_fences_and_dedup_per_file() {
        let tmp = tempfile::tempdir().unwrap();
        let one = tmp.path().join("one");
        let two = tmp.path().join("two");
        std::fs::create_dir_all(&one).unwrap();
        std::fs::create_dir_all(&two).unwrap();
        let source =
            "pub fn alpha() {}\nfn use_alpha() { alpha(); }\npub fn beta() {}\nfn use_beta() { beta(); }\n";
        std::fs::write(one.join("lib.rs"), source).unwrap();
        std::fs::write(two.join("lib.rs"), source).unwrap();

        let cache = OutlineCache::new();
        let out = run_expanded_scopes(
            "alpha,beta",
            &[one.clone(), two.clone()],
            None,
            None,
            false,
            2,
            None,
            &cache,
            false,
        )
        .expect("multi-symbol search should succeed");

        let fences = out
            .lines()
            .filter(|line| line.starts_with("```") && *line != "```")
            .count();
        assert_eq!(
            fences, 2,
            "2 expand slots across 2 queries must yield 2 fences: {out}"
        );
        assert!(
            out.contains("alpha") && out.contains("beta"),
            "both symbol sections must be present: {out}"
        );

        let default_out = run_expanded_scopes(
            "alpha,beta",
            &[one, two],
            None,
            None,
            false,
            0,
            None,
            &cache,
            false,
        )
        .expect("default multi-symbol search should succeed");
        let default_fences = default_out
            .lines()
            .filter(|line| line.starts_with("```") && *line != "```")
            .count();
        assert_eq!(
            default_fences, 2,
            "CLI default coerces expand=0 to 2 — one fence per symbol section: \
             {default_out}"
        );
    }
}

#[cfg(test)]
mod merge_regressions;
