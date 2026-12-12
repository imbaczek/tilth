use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::SystemTime;

use super::file_metadata;
use crate::lang::elixir::is_elixir_definition;
use crate::lang::spec::{spec, DefinitionOps, DEFAULT_DEFS, DEFAULT_DEF_KINDS};
use crate::lang::treesitter::{
    extract_definition_name, extract_impl_trait, extract_impl_type, extract_implemented_interfaces,
    node_text_simple, NodeTextMode,
};

use crate::error::TilthError;
use crate::lang::detect_file_type;
use crate::lang::outline::{heading_text, outline_language, parse_markdown};
use crate::search::rank;
use crate::types::{CountEstimate, FacetTotals, FileType, Match, SearchResult};
use grep_regex::RegexMatcher;
use grep_searcher::sinks::UTF8;
use grep_searcher::Searcher;

type AliasPaths = HashMap<std::path::PathBuf, Vec<std::path::PathBuf>>;

const MAX_MATCHES: usize = 10;

/// Match-count cap when `--full` is set. Generous but bounded so a `tilth
/// foo --full` on a huge repo can't blow up output.
const FULL_MAX_MATCHES: usize = 100;

/// Called only after the walker has applied its eligibility filters.
fn stop_for_eligible_remainder(
    found: usize,
    threshold: usize,
    skipped_eligible: &AtomicBool,
) -> bool {
    if found < threshold {
        return false;
    }
    skipped_eligible.store(true, Ordering::Relaxed);
    true
}

fn symbol_count_estimate(total: usize, defs_skipped: bool, usages_skipped: bool) -> CountEstimate {
    if defs_skipped || usages_skipped {
        CountEstimate::Observed { count: total }
    } else {
        CountEstimate::Exact(total)
    }
}

fn usage_is_dominated_by_definition(usage: &Match, definitions: &[Match]) -> bool {
    let physical = usage
        .path
        .canonicalize()
        .unwrap_or_else(|_| usage.path.clone());
    definitions.iter().any(|definition| {
        definition.line == usage.line
            && definition
                .path
                .canonicalize()
                .unwrap_or_else(|_| definition.path.clone())
                == physical
    })
}

fn admit_physical_file(
    path: &Path,
    seen: &Mutex<HashSet<std::path::PathBuf>>,
    observed_paths: &Mutex<AliasPaths>,
) -> bool {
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
    seen.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(identity)
}

fn select_observed_paths(matches: &mut [Match], observed_paths: &AliasPaths) {
    for m in matches {
        let identity = m.path.canonicalize().unwrap_or_else(|_| m.path.clone());
        if let Some(paths) = observed_paths.get(&identity) {
            if let Some(path) = paths.iter().min_by(|a, b| {
                if super::content::preferred_path(a, b, &identity) {
                    std::cmp::Ordering::Less
                } else if super::content::preferred_path(b, a, &identity) {
                    std::cmp::Ordering::Greater
                } else {
                    std::cmp::Ordering::Equal
                }
            }) {
                m.path.clone_from(path);
            }
        }
    }
}

/// Display-side stratum: 0 = code def, 1 = doc-heading def, 2 = usage. Used
/// as a stable sort key after `rank::sort` so the `MAX_MATCHES` cap can't drop
/// real code defs in favor of markdown-heading defs of the same query.
pub(super) fn stratum_for_display(m: &Match) -> u8 {
    if m.is_definition {
        u8::from(m.is_markdown_heading)
    } else {
        2
    }
}

/// Symbol search: find definitions via tree-sitter, usages via ripgrep, concurrently.
/// Merge results, deduplicate, definitions first.
///
/// `full` controls the truncation cap and walker early-quit thresholds:
/// `false` (default) uses the tight defaults that keep agent token budgets
/// in check; `true` raises both caps so interactive `--full` callers see
/// every match instead of "... and N more matches."
pub fn search(
    query: &str,
    scope: &Path,
    context: Option<&Path>,
    glob: Option<&str>,
    full: bool,
) -> Result<SearchResult, TilthError> {
    let mut result = search_collected(query, scope, context, glob, full)?;
    result
        .matches
        .truncate(if full { FULL_MAX_MATCHES } else { MAX_MATCHES });
    Ok(result)
}

pub(super) fn search_collected(
    query: &str,
    scope: &Path,
    context: Option<&Path>,
    glob: Option<&str>,
    full: bool,
) -> Result<SearchResult, TilthError> {
    let _ = full;
    search_with_thresholds(query, scope, context, glob, usize::MAX, usize::MAX)
}

/// Paging must inspect every eligible file so ranking stays stable across pages.
pub(super) fn search_complete(
    query: &str,
    scope: &Path,
    context: Option<&Path>,
    glob: Option<&str>,
) -> Result<SearchResult, TilthError> {
    search_with_thresholds(query, scope, context, glob, usize::MAX, usize::MAX)
}

fn search_with_thresholds(
    query: &str,
    scope: &Path,
    context: Option<&Path>,
    glob: Option<&str>,
    def_threshold: usize,
    usage_threshold: usize,
) -> Result<SearchResult, TilthError> {
    // Compile regex once, share across both arms
    let is_word = |ch: Option<char>| ch.is_some_and(|c| c.is_alphanumeric() || c == '_');
    let start = if is_word(query.chars().next()) {
        r"\b"
    } else {
        ""
    };
    let end = if is_word(query.chars().last()) {
        r"\b"
    } else {
        ""
    };
    let word_pattern = format!("{start}{}{end}", regex_syntax::escape(query));
    let matcher = RegexMatcher::new(&word_pattern).map_err(|e| TilthError::InvalidQuery {
        query: query.to_string(),
        reason: e.to_string(),
    })?;

    let gitignore = super::call_gitignore_override();
    let (defs, usages) = rayon::join(
        || {
            super::with_gitignore_override(gitignore, || {
                find_definitions_metadata(query, scope, glob, def_threshold)
            })
        },
        || {
            super::with_gitignore_override(gitignore, || {
                find_usages(query, &matcher, scope, glob, usage_threshold)
            })
        },
    );

    let (defs, defs_skipped, definition_paths, mut other_owners, skipped_large) = defs?;
    other_owners.sort();
    other_owners.dedup();
    if !defs.is_empty() {
        other_owners.clear();
    }
    let (usages, usages_skipped, usage_paths) = usages?;
    let mut alias_paths: HashMap<(std::path::PathBuf, bool), Vec<std::path::PathBuf>> =
        definition_paths
            .into_iter()
            .map(|(physical, paths)| ((physical, true), paths))
            .collect();
    alias_paths.extend(
        usage_paths
            .into_iter()
            .map(|(physical, paths)| ((physical, false), paths)),
    );

    // Deduplicate: remove usage matches that overlap with definition matches.
    // Linear scan — max ~30 defs from EARLY_QUIT_THRESHOLD, no allocation needed.
    let mut merged: Vec<Match> = defs;
    let def_count = merged.len();

    for m in usages {
        let dominated = usage_is_dominated_by_definition(&m, &merged[..def_count]);
        if !dominated {
            merged.push(m);
        }
    }

    let total = merged.len();
    let usage_count = total - def_count;

    rank::sort(&mut merged, query, scope, context);

    // Keep code definitions ahead of documentation headings before capping.
    // The stable sort preserves relevance within each group.
    merged.sort_by_key(stratum_for_display);

    // Compute per-subfacet totals on the *pre-cap* set so the renderer can
    // print `displayed/total` headings + per-facet hidden-count lines.
    // `merged` is bounded by the early-quit thresholds (~80 entries), so the
    // clone is cheap. Faceting is pure / side-effect-free.
    let totals = {
        let snapshot = merged.clone();
        let f = super::facets::facet_matches(snapshot, scope);
        FacetTotals {
            definitions: f.definitions.len(),
            implementations: f.implementations.len(),
            tests: f.tests.len(),
            usages_local: f.usages_local.len(),
            usages_cross: f.usages_cross.len(),
        }
    };

    Ok(SearchResult {
        code_definitions: merged
            .iter()
            .filter(|m| stratum_for_display(m) == 0)
            .count(),
        skipped_large,
        skipped_for: split_qualified(query).1.to_owned(),
        other_owners,

        query: query.to_string(),
        scope: scope.to_path_buf(),
        matches: merged,
        total_found: total,
        definitions: def_count,
        usages: usage_count,
        usages_by_qualified_text: split_qualified(query).0.is_some(),
        facet_totals: totals,
        scope_counts: Vec::new(),
        count_estimate: symbol_count_estimate(total, defs_skipped, usages_skipped),
        scope_errors: Vec::new(),
        file_ledger: None,
        alias_paths,
    })
}

/// Find definitions using tree-sitter structural detection.
/// For each file containing the query string, parse with tree-sitter and walk
/// definition nodes to see if any declare the queried symbol.
/// Falls back to keyword heuristic for files without grammars.
///
/// Single-read design: reads each file once, checks for symbol via
/// `memchr::memmem` (SIMD), then reuses the buffer for tree-sitter parsing.
/// Early termination: quits the parallel walker once enough defs are found.
#[expect(
    clippy::too_many_lines,
    reason = "by design: keep the ordered analysis or rendering pipeline together so its state and output contract remain explicit"
)]
#[expect(
    clippy::type_complexity,
    reason = "by design: return matches and their independent completeness, alias and owner metadata together"
)]
pub(super) fn find_definitions_metadata(
    query: &str,
    scope: &Path,
    glob: Option<&str>,
    early_quit_threshold: usize,
) -> Result<
    (
        Vec<Match>,
        bool,
        AliasPaths,
        Vec<OtherOwner>,
        Vec<std::path::PathBuf>,
    ),
    TilthError,
> {
    let matches: Mutex<Vec<Match>> = Mutex::new(Vec::new());
    // Relaxed is correct: walker.run() joins all threads before we read the final value.
    // Early-quit checks are approximate by design — one extra iteration is harmless.
    let found_count = AtomicUsize::new(0);
    let skipped_eligible = AtomicBool::new(false);
    let seen = Mutex::new(HashSet::new());
    let observed_paths = Mutex::new(HashMap::new());
    let needle = split_qualified(query).1.as_bytes();
    let skipped_large = Mutex::new(Vec::new());
    let other_owners = Mutex::new(Vec::new());

    let walker = super::walker(scope, glob)?;

    walker.run(|| {
        let matches = &matches;
        let found_count = &found_count;
        let skipped_eligible = &skipped_eligible;
        let seen = &seen;
        let observed_paths = &observed_paths;
        let skipped_large = &skipped_large;
        let other_owners = &other_owners;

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

            // Skip oversized files — avoid tree-sitter parsing multi-MB minified bundles
            let file_size = match std::fs::metadata(path) {
                Ok(meta) => {
                    if meta.len() > crate::types::MAX_SOURCE_FILE_SIZE {
                        if tilth_core::source::file_mentions(path, &[split_qualified(query).1]) {
                            skipped_large
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .push(path.to_owned());
                            skipped_eligible.store(true, Ordering::Relaxed);
                        }
                        return ignore::WalkState::Continue;
                    }
                    meta.len()
                }
                Err(_) => 0,
            };

            // Single read: read file once, use buffer for both check and parse
            let Ok(Some(content)) = tilth_core::source::read_source(path) else {
                return ignore::WalkState::Continue;
            };

            let file_type = tilth_core::lang::detect_file_type_with_content(path, &content);
            // Lisp reader case folding and escapes make a byte-exact prefilter unsafe.
            if file_type != FileType::Code(crate::types::Lang::CommonLisp)
                && memchr::memmem::find(content.as_bytes(), needle).is_none()
            {
                return ignore::WalkState::Continue;
            }

            // Catch unmarked minified bundles that slipped past the filename check.
            if file_size >= crate::lang::detection::MINIFIED_CHECK_THRESHOLD
                && crate::lang::detection::is_minified_by_content(content.as_bytes())
            {
                return ignore::WalkState::Continue;
            }
            if !admit_physical_file(path, seen, observed_paths) {
                return ignore::WalkState::Continue;
            }
            if stop_for_eligible_remainder(
                found_count.load(Ordering::Relaxed),
                early_quit_threshold,
                skipped_eligible,
            ) {
                return ignore::WalkState::Quit;
            }

            // Get file metadata once per file
            let (file_lines, mtime) = file_metadata(path);

            // Try tree-sitter structural detection
            let lang = match file_type {
                FileType::Code(l) => Some(l),
                _ => None,
            };

            let ts_language = lang.and_then(outline_language);

            let mut file_defs = ts_language.as_ref().map_or_else(Vec::new, |ts_lang| {
                let found = find_defs_treesitter_meta(
                    path, query, ts_lang, lang, &content, file_lines, mtime,
                );
                other_owners
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .extend(found.others);
                found.matches
            });

            // Per-file-type fallback dispatch. The semantics of "definition"
            // differ by file kind, so handle them separately:
            //
            // * Code without a tree-sitter grammar: keyword heuristic (looks
            //   for lines starting with `function`/`const`/`class`/etc.).
            // * Markdown / RST: heading-as-definition. A heading whose text
            //   contains the query (`## parseCitations` in a doc) marks that
            //   section AS being about the symbol — that is the documentation
            //   analogue of a code definition. Quoted code blocks inside
            //   docs are NOT treated as definitions; they're usages, because
            //   the keyword heuristic would false-positive on every snippet
            //   that quotes the real source. Headings have their own display
            //   group below code definitions.
            // * Structured data / tabular / log / other: no fallback.
            //   Mentions are config values, data, or noise — not definitions.
            //   (A future patch could treat top-level config keys matching
            //   the query as soft definitions, but that's ambiguous enough
            //   to skip for now.)
            if file_defs.is_empty() && ts_language.is_none() {
                file_defs = match file_type {
                    FileType::Code(_) => {
                        find_defs_heuristic_buf(path, query, &content, file_lines, mtime)
                    }
                    FileType::Markdown => {
                        find_defs_markdown_buf(path, query, &content, file_lines, mtime)
                    }
                    _ => Vec::new(),
                };
            }

            if !file_defs.is_empty() {
                found_count.fetch_add(file_defs.len(), Ordering::Relaxed);
                let mut all = matches
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                all.extend(file_defs);
            }

            ignore::WalkState::Continue
        })
    });

    let mut matches = matches
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let observed_paths = observed_paths
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    select_observed_paths(&mut matches, &observed_paths);
    Ok((
        matches,
        skipped_eligible.load(Ordering::Relaxed),
        observed_paths,
        other_owners
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        skipped_large
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    ))
}

/// Tree-sitter structural definition detection.
/// Accepts pre-read content — no redundant file read.
fn find_defs_treesitter_meta(
    path: &Path,
    query: &str,
    ts_lang: &tree_sitter::Language,
    lang: Option<crate::types::Lang>,
    content: &str,
    file_lines: u32,
    mtime: SystemTime,
) -> FileDefs {
    let lines: Vec<&str> = content.lines().collect();
    if let Some(lang) = lang.filter(|lang| {
        matches!(
            lang,
            crate::types::Lang::TypeScript
                | crate::types::Lang::Tsx
                | crate::types::Lang::JavaScript
        )
    }) {
        if let Some((owner, name)) = crate::lang::declarations::qualified_parts(query) {
            let matches: Vec<Match> = crate::lang::outline::qualified_declarations(
                content,
                lang,
                owner,
                Some(name),
                true,
            )
            .into_iter()
            .map(|(entry, _)| Match {
                path: path.to_owned(),
                line: entry.start_line,
                text: lines
                    .get(entry.start_line as usize - 1)
                    .copied()
                    .unwrap_or("")
                    .trim_end()
                    .to_owned(),
                is_definition: true,
                exact: true,
                file_lines,
                mtime,
                def_range: Some((entry.start_line, entry.end_line)),
                def_name: Some(entry.name),
                def_weight: 80,
                is_markdown_heading: false,
                impl_target: None,
            })
            .collect();
            if !matches.is_empty() {
                return FileDefs {
                    matches,
                    others: Vec::new(),
                };
            }
        }
    }
    let mut parser = tree_sitter::Parser::new();
    if parser.set_language(ts_lang).is_err() {
        return FileDefs::default();
    }

    let Some(tree) = parser.parse(content, None) else {
        return FileDefs::default();
    };

    let root = tree.root_node();
    if lang == Some(crate::types::Lang::CommonLisp) {
        let matches = crate::lang::commonlisp::outline(root, &lines)
            .into_iter()
            .filter(|entry| crate::lang::commonlisp::names_equal(&entry.name, query))
            .map(|entry| Match {
                path: path.to_path_buf(),
                line: entry.start_line,
                text: lines
                    .get(entry.start_line as usize - 1)
                    .unwrap_or(&"")
                    .to_string(),
                is_definition: true,
                exact: true,
                file_lines,
                mtime,
                def_range: Some((entry.start_line, entry.end_line)),
                def_name: Some(entry.name),
                def_weight: 100,
                is_markdown_heading: false,
                impl_target: None,
            })
            .collect();
        return FileDefs {
            matches,
            others: Vec::new(),
        };
    }

    let (owner, name) = split_qualified(query);
    let wanted = Wanted { query, name, owner };
    let mut found = FileDefs::default();
    walk_for_definitions(
        root, None, wanted, path, &lines, file_lines, mtime, &mut found, lang, 0, None,
    );
    found
}

/// Recursively walk AST nodes looking for definitions of the queried symbol.
#[expect(
    clippy::too_many_arguments,
    reason = "by design: the compatibility API carries explicit selection and rendering context"
)]
#[expect(
    clippy::too_many_lines,
    reason = "by design: keep the ordered analysis or rendering pipeline together so its state and output contract remain explicit"
)]
fn walk_for_definitions(
    node: tree_sitter::Node,
    parent: Option<tree_sitter::Node>,
    wanted: Wanted,
    path: &Path,
    lines: &[&str],
    file_lines: u32,
    mtime: SystemTime,
    found: &mut FileDefs,
    lang: Option<tilth_core::types::Lang>,
    depth: usize,
    wrapper_start: Option<usize>,
) {
    if depth > 3 {
        return;
    }

    let kind = node.kind();

    // A wrapper is not a definition of its own: the declaration it wraps is,
    // at the same depth. An `export` or `declare` keyword shares the
    // declaration's line, and the range starts at it. A Python decorator is
    // beside the `def` inside its wrapper, so the range takes it in below.
    if WRAPPER_KINDS.contains(&kind) {
        let start = if kind == "decorated_definition" {
            wrapper_start
        } else {
            Some(wrapper_start.unwrap_or_else(|| node.start_position().row))
        };
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            walk_for_definitions(
                child,
                Some(node),
                wanted,
                path,
                lines,
                file_lines,
                mtime,
                found,
                lang,
                depth,
                start,
            );
        }
        return;
    }
    let end_row = node.end_position().row as u32 + 1;
    // A definition's range starts at its wrapper or at the decorators beside
    // it, whichever is first: an expanded result shows a route's decorator.
    let start_row = || {
        let own = wrapper_start.unwrap_or_else(|| node.start_position().row);
        decorators_start(node).map_or(own, |d| d.min(own)) as u32 + 1
    };

    // Definition kinds and name/weight ops come from the per-language spec. For
    // a known language these are `spec(lang).definition_kinds` / `.definitions`
    // (the shared defaults, except where a language such as Elixir or Go
    // carries its own); when `lang` is unknown we fall back to the shared
    // defaults.
    let (def_kinds, def_ops): (&[&str], &DefinitionOps) =
        lang.map_or((DEFAULT_DEF_KINDS, &DEFAULT_DEFS), |l| {
            let s = spec(l);
            (s.definition_kinds, &s.definitions)
        });

    let query = wanted.name;
    if def_kinds.contains(&kind) {
        // Check if this node defines the queried symbol
        if defines_name(node, lines, query, def_ops).is_some_and(|defined| {
            !is_local_binding(node, lines)
                && owned_as_wanted(node, &defined, lines, lang, wanted, path, found)
        }) {
            let row = name_row(node);
            let line_num = row as u32 + 1;
            let line_text = lines.get(row).unwrap_or(&"").trim_end();
            found.matches.push(Match {
                path: path.to_path_buf(),
                line: line_num,
                text: line_text.to_string(),
                is_definition: true,
                exact: true,
                file_lines,
                mtime,
                def_range: Some((start_row(), end_row)),
                def_name: Some(query.to_string()),
                def_weight: (def_ops.weight)(node, lines),
                is_markdown_heading: false,
                impl_target: None,
            });
        }

        // Impl/interface detection: surface `impl Trait for Type` and
        // `class X implements Interface` blocks when searching for the
        // trait/interface. A qualified query names a member, not a trait.
        let bare = wanted.owner.is_none();
        if bare && kind == "impl_item" {
            if let Some(trait_name) = extract_impl_trait(node, lines) {
                if trait_name == query {
                    let impl_type =
                        extract_impl_type(node, lines).unwrap_or_else(|| "<unknown>".to_string());
                    let line_num = node.start_position().row as u32 + 1;
                    let line_text = lines
                        .get(node.start_position().row)
                        .unwrap_or(&"")
                        .trim_end();
                    found.matches.push(Match {
                        path: path.to_path_buf(),
                        line: line_num,
                        text: line_text.to_string(),
                        is_definition: true,
                        exact: true,
                        file_lines,
                        mtime,
                        def_range: Some((start_row(), end_row)),
                        def_name: Some(format!("impl {query} for {impl_type}")),
                        def_weight: 80,
                        is_markdown_heading: false,
                        impl_target: Some(query.to_string()),
                    });
                }
            }
        } else if bare
            && matches!(
                kind,
                "class_declaration" | "class_definition" | "abstract_class_declaration"
            )
        {
            let interfaces = extract_implemented_interfaces(node, lines);
            if interfaces.iter().any(|i| i == query) {
                let class_name = extract_definition_name(node, lines)
                    .unwrap_or_else(|| "<anonymous>".to_string());
                let row = name_row(node);
                let line_num = row as u32 + 1;
                let line_text = lines.get(row).unwrap_or(&"").trim_end();
                found.matches.push(Match {
                    path: path.to_path_buf(),
                    line: line_num,
                    text: line_text.to_string(),
                    is_definition: true,
                    exact: true,
                    file_lines,
                    mtime,
                    def_range: Some((start_row(), end_row)),
                    def_name: Some(format!("{class_name} implements {query}")),
                    def_weight: 80,
                    is_markdown_heading: false,
                    impl_target: Some(query.to_string()),
                });
            }
        }
    } else if lang == Some(tilth_core::types::Lang::Elixir) && is_elixir_definition(node, lines) {
        // Elixir: definitions are `call` nodes — check separately. Name and
        // weight come from `spec(Elixir).definitions` via `def_ops`.
        if let Some(name) = (def_ops.extract_name)(node, lines) {
            if last_segment(&name) == query
                && owned_as_wanted(node, &name, lines, lang, wanted, path, found)
            {
                let line_num = node.start_position().row as u32 + 1;
                let line_text = lines
                    .get(node.start_position().row)
                    .unwrap_or(&"")
                    .trim_end();
                found.matches.push(Match {
                    path: path.to_path_buf(),
                    line: line_num,
                    text: line_text.to_string(),
                    is_definition: true,
                    exact: true,
                    file_lines,
                    mtime,
                    def_range: Some((
                        node.start_position().row as u32 + 1,
                        node.end_position().row as u32 + 1,
                    )),
                    def_name: Some(query.to_string()),
                    def_weight: (def_ops.weight)(node, lines),
                    is_markdown_heading: false,
                    impl_target: None,
                });
            }
        }
    }

    // Recurse into children (for nested definitions, class bodies, impl blocks,
    // etc.).
    let child_depth = if adds_nesting(node, parent, def_kinds.contains(&kind), lang, lines) {
        depth + 1
    } else {
        depth
    };
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        walk_for_definitions(
            child,
            Some(node),
            wanted,
            path,
            lines,
            file_lines,
            mtime,
            found,
            lang,
            child_depth,
            None,
        );
    }
}

/// Whether definition `node` binds the name `query`. Most definitions bind
/// one name, which `extract_name` returns. A Go `const` or `var` spec can bind
/// several (`var a, b int`), each a named child under the `name` field, so
/// the later names are checked too.
fn defines_name(
    node: tree_sitter::Node,
    lines: &[&str],
    query: &str,
    ops: &DefinitionOps,
) -> Option<String> {
    let first = (ops.extract_name)(node, lines)?;
    if last_segment(&first) == query {
        return Some(first);
    }
    let text = |n: tree_sitter::Node| node_text_simple(n, lines, NodeTextMode::Full);
    // Every name a declaration binds: each `name` of Go's `var x, y`, and
    // each declarator of `const a = 1, b = 2` (JS, TS) or `const A = 1,
    // B = 2;` (PHP).
    let mut cursor = node.walk();
    let named = node
        .children_by_field_name("name", &mut cursor)
        .any(|n| n.is_named() && text(n) == query);
    let mut cursor = node.walk();
    let declared = node.named_children(&mut cursor).any(|n| {
        let name = match n.kind() {
            "variable_declarator" => n.child_by_field_name("name"),
            "const_element" => n.named_child(0),
            _ => None,
        };
        name.is_some_and(|n| text(n) == query)
    });
    (named || declared).then(|| query.to_string())
}

/// Keyword heuristic fallback for files without tree-sitter grammars.
/// Operates on pre-read buffer — no redundant file read.
fn find_defs_heuristic_buf(
    path: &Path,
    query: &str,
    content: &str,
    file_lines: u32,
    mtime: SystemTime,
) -> Vec<Match> {
    let mut defs = Vec::new();

    for (i, line) in content.lines().enumerate() {
        if line.contains(query) && is_definition_line(line) {
            defs.push(Match {
                path: path.to_path_buf(),
                line: (i + 1) as u32,
                text: line.trim_end().to_string(),
                is_definition: true,
                exact: true,
                file_lines,
                mtime,
                def_range: None,
                def_name: Some(query.to_string()),
                def_weight: 60,
                is_markdown_heading: false,
                impl_target: None,
            });
        }
    }

    defs
}

/// Find all usages via ripgrep (word-boundary matching).
/// Collects per-file, locks once per file (not per line).
/// Early termination once enough usages found.
#[expect(
    clippy::too_many_lines,
    reason = "by design: keep the ordered analysis or rendering pipeline together so its state and output contract remain explicit"
)]
fn find_usages(
    query: &str,
    matcher: &RegexMatcher,
    scope: &Path,
    glob: Option<&str>,
    early_quit_threshold: usize,
) -> Result<(Vec<Match>, bool, AliasPaths), TilthError> {
    let matches: Mutex<Vec<Match>> = Mutex::new(Vec::new());
    // Relaxed: same reasoning as find_definitions — approximate early-quit, joined before read
    let found_count = AtomicUsize::new(0);
    let skipped_eligible = AtomicBool::new(false);
    let seen = Mutex::new(HashSet::new());
    let observed_paths = Mutex::new(HashMap::new());

    let walker = super::walker(scope, glob)?;

    walker.run(|| {
        let matches = &matches;
        let found_count = &found_count;
        let skipped_eligible = &skipped_eligible;
        let seen = &seen;
        let observed_paths = &observed_paths;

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

            // Skip oversized files
            let file_size = match std::fs::metadata(path) {
                Ok(meta) => {
                    if meta.len() > crate::types::MAX_SOURCE_FILE_SIZE {
                        return ignore::WalkState::Continue;
                    }
                    meta.len()
                }
                Err(_) => 0,
            };

            // Read once and dispatch via `search_slice` so the minified
            // heuristic and the search share a single kernel read.
            let Ok(bytes) = tilth_core::source::read(path) else {
                return ignore::WalkState::Continue;
            };

            // Catch unmarked minified bundles above the content-check threshold — they
            // were not skipped by the filename check or the size cap above.
            if file_size >= crate::lang::detection::MINIFIED_CHECK_THRESHOLD
                && crate::lang::detection::is_minified_by_content(&bytes)
            {
                return ignore::WalkState::Continue;
            }
            if !admit_physical_file(path, seen, observed_paths) {
                return ignore::WalkState::Continue;
            }
            if stop_for_eligible_remainder(
                found_count.load(Ordering::Relaxed),
                early_quit_threshold,
                skipped_eligible,
            ) {
                return ignore::WalkState::Quit;
            }

            let (file_lines, mtime) = file_metadata(path);

            let Some(text) = tilth_core::source::into_text(bytes) else {
                return ignore::WalkState::Continue;
            };
            let bytes = tilth_core::source::strip_bom(&text).as_bytes();
            let mut file_matches = Vec::new();
            if detect_file_type(path) == FileType::Code(crate::types::Lang::CommonLisp) {
                {
                    let source = tilth_core::source::strip_bom(&text);
                    let lines: Vec<_> = source.lines().collect();
                    file_matches.extend(
                        crate::lang::commonlisp::usage_lines(source, query)
                            .into_iter()
                            .map(|row| Match {
                                path: path.to_path_buf(),
                                line: row as u32 + 1,
                                text: lines.get(row).unwrap_or(&"").trim_end().to_string(),
                                is_definition: false,
                                exact: true,
                                file_lines,
                                mtime,
                                def_range: None,
                                def_name: None,
                                def_weight: 0,
                                is_markdown_heading: false,
                                impl_target: None,
                            }),
                    );
                }
            } else {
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
                            exact: line.contains(query),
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
            }

            if !file_matches.is_empty() {
                found_count.fetch_add(file_matches.len(), Ordering::Relaxed);
                let mut all = matches
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                all.extend(file_matches);
            }

            ignore::WalkState::Continue
        })
    });

    let mut matches = matches
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let observed_paths = observed_paths
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    select_observed_paths(&mut matches, &observed_paths);
    Ok((
        matches,
        skipped_eligible.load(Ordering::Relaxed),
        observed_paths,
    ))
}

/// Markdown heading definition detector.
///
/// An ATX heading (`^#{1,6}\s+<text>`) in a `.md`/`.mdx`/`.rst` file is
/// treated as a soft definition of the section about <query> when <query>
/// appears in <text> as a whole identifier (flanked by non-word chars).
/// Setext headings, indented code blocks, and lines inside fenced code
/// blocks are filtered out by the tree-sitter-md parser before we see them.
///
/// Section span (`def_range`) covers the heading line through the last
/// non-blank line before the next same-or-higher-level heading, and is
/// computed from the enclosing `section` node's end position. Sub-headings
/// nest as child sections of the parent and don't terminate the parent.
///
/// Whole-identifier match (not substring-anywhere) prevents false positives
/// like query `func` matching heading `## refactoring guidelines`.
fn find_defs_markdown_buf(
    path: &Path,
    query: &str,
    content: &str,
    file_lines: u32,
    mtime: SystemTime,
) -> Vec<Match> {
    let Some(tree) = parse_markdown(content) else {
        return Vec::new();
    };
    let lines: Vec<&str> = content.lines().collect();
    let mut defs = Vec::new();
    walk_md_sections(
        tree.root_node(),
        &lines,
        query,
        path,
        file_lines,
        mtime,
        &mut defs,
    );
    defs
}

fn walk_md_sections(
    node: tree_sitter::Node,
    lines: &[&str],
    query: &str,
    path: &Path,
    file_lines: u32,
    mtime: SystemTime,
    defs: &mut Vec<Match>,
) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match child.kind() {
            "section" => {
                emit_md_section_match(child, lines, query, path, file_lines, mtime, defs);
                walk_md_sections(child, lines, query, path, file_lines, mtime, defs);
            }
            // The parser owns these — no headings hide inside.
            "fenced_code_block" | "indented_code_block" | "html_block" => {}
            _ => walk_md_sections(child, lines, query, path, file_lines, mtime, defs),
        }
    }
}

fn emit_md_section_match(
    section: tree_sitter::Node,
    lines: &[&str],
    query: &str,
    path: &Path,
    file_lines: u32,
    mtime: SystemTime,
    defs: &mut Vec<Match>,
) {
    let mut cursor = section.walk();
    let Some(heading) = section
        .children(&mut cursor)
        .find(|c| c.kind() == "atx_heading")
    else {
        return;
    };
    let text = heading_text(heading, lines);
    if !contains_identifier(&text, query) {
        return;
    }
    let heading_line = (heading.start_position().row + 1) as u32;
    let raw_end = md_section_end_line(section);
    let section_end = trim_trailing_blank_lines(lines, heading_line, raw_end);
    let line_text = lines
        .get(heading.start_position().row)
        .copied()
        .unwrap_or("");
    defs.push(Match {
        path: path.to_path_buf(),
        line: heading_line,
        text: line_text.trim_end().to_string(),
        is_definition: true,
        exact: true,
        file_lines,
        mtime,
        // Populating def_range lets the renderer expand to the section
        // body — the markdown analogue of a code definition's body.
        def_range: Some((heading_line, section_end)),
        def_name: Some(query.to_string()),
        // Soft definition — code definitions are 60-80, usages 0. Sits
        // between them so docs headings outrank passing mentions but
        // never outrank the real source.
        def_weight: 30,
        is_markdown_heading: true,
        impl_target: None,
    });
}

/// 1-indexed inclusive last line of a tree-sitter section node.
fn md_section_end_line(section: tree_sitter::Node) -> u32 {
    let end = section.end_position();
    if end.column == 0 {
        end.row as u32
    } else {
        (end.row + 1) as u32
    }
}

fn trim_trailing_blank_lines(lines: &[&str], start: u32, end: u32) -> u32 {
    let mut e = end;
    while e > start
        && lines
            .get((e - 1) as usize)
            .is_some_and(|l| l.trim().is_empty())
    {
        e -= 1;
    }
    e
}

/// True if `query` appears in `text` as a whole identifier — flanked by
/// non-word characters (anything outside `[A-Za-z0-9_]`) or string ends.
fn contains_identifier(text: &str, query: &str) -> bool {
    if query.is_empty() {
        return false;
    }
    text.match_indices(query).any(|(abs, _)| {
        let bytes = text.as_bytes();
        let before_ok = abs == 0 || !is_word_byte(bytes[abs - 1]);
        let end_pos = abs + query.len();
        let after_ok = end_pos == bytes.len() || !is_word_byte(bytes[end_pos]);
        before_ok && after_ok
    })
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Keyword heuristic fallback — only used when tree-sitter grammar unavailable.
fn is_definition_line(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with("fn ")
        || trimmed.starts_with("pub fn ")
        || trimmed.starts_with("pub(crate) fn ")
        || trimmed.starts_with("async fn ")
        || trimmed.starts_with("pub async fn ")
        || trimmed.starts_with("function ")
        || trimmed.starts_with("export function ")
        || trimmed.starts_with("export default function ")
        || trimmed.starts_with("export async function ")
        || trimmed.starts_with("async function ")
        || trimmed.starts_with("const ")
        || trimmed.starts_with("export const ")
        || trimmed.starts_with("let ")
        || trimmed.starts_with("export let ")
        || trimmed.starts_with("var ")
        || trimmed.starts_with("export var ")
        || trimmed.starts_with("class ")
        || trimmed.starts_with("export class ")
        || trimmed.starts_with("interface ")
        || trimmed.starts_with("export interface ")
        || trimmed.starts_with("type ")
        || trimmed.starts_with("export type ")
        || trimmed.starts_with("struct ")
        || trimmed.starts_with("pub struct ")
        || trimmed.starts_with("enum ")
        || trimmed.starts_with("pub enum ")
        || trimmed.starts_with("trait ")
        || trimmed.starts_with("pub trait ")
        || trimmed.starts_with("impl ")
        || trimmed.starts_with("def ")
        || trimmed.starts_with("async def ")
        || trimmed.starts_with("func ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::SystemTime;

    #[cfg(unix)]
    #[test]
    fn definition_suppresses_same_physical_line_through_different_alias() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let physical = tmp.path().join("source.rs");
        let alias = tmp.path().join("alias.rs");
        std::fs::write(&physical, "fn target() {}\n").unwrap();
        symlink(&physical, &alias).unwrap();
        let make_match = |path: PathBuf, is_definition: bool| Match {
            path,
            line: 1,
            text: "fn target() {}".to_string(),
            is_definition,
            exact: true,
            file_lines: 1,
            mtime: SystemTime::UNIX_EPOCH,
            def_range: is_definition.then_some((1, 1)),
            def_name: is_definition.then_some("target".to_string()),
            def_weight: if is_definition { 100 } else { 0 },
            is_markdown_heading: false,
            impl_target: None,
        };
        let definition = make_match(physical, true);
        let usage = make_match(alias, false);
        assert!(usage_is_dominated_by_definition(&usage, &[definition]));
    }

    #[test]
    fn coverage_marks_only_skipped_eligible_remainder() {
        let skipped = AtomicBool::new(false);
        for _ in 0..50 {
            assert!(!stop_for_eligible_remainder(49, 50, &skipped));
        }
        assert!(!skipped.load(Ordering::Relaxed));
        // Exhaustion immediately after the threshold remains complete. The
        // excluded-only remainder never reaches this callback.
        assert!(!skipped.load(Ordering::Relaxed));
        assert!(stop_for_eligible_remainder(50, 50, &skipped));
        assert!(skipped.load(Ordering::Relaxed));
        assert_eq!(
            symbol_count_estimate(50, false, false),
            CountEstimate::Exact(50)
        );
        assert_eq!(
            symbol_count_estimate(50, true, false),
            CountEstimate::Observed { count: 50 }
        );
        assert_eq!(
            symbol_count_estimate(50, false, true),
            CountEstimate::Observed { count: 50 }
        );
    }

    #[test]
    fn rust_definitions_detected() {
        let code = r#"pub fn hello(name: &str) -> String {
    format!("Hello, {}", name)
}

pub struct Foo {
    bar: i32,
}

pub(crate) fn dispatch_tool(tool: &str) -> Result<String, String> {
    match tool {
        "read" => Ok("read".to_string()),
        _ => Err("unknown".to_string()),
    }
}
"#;
        let ts_lang = crate::lang::outline::outline_language(crate::types::Lang::Rust).unwrap();

        let defs = find_defs_treesitter(
            std::path::Path::new("test.rs"),
            "hello",
            &ts_lang,
            Some(crate::types::Lang::Rust),
            code,
            15,
            SystemTime::now(),
        );
        assert!(!defs.is_empty(), "should find 'hello' definition");
        assert!(defs[0].is_definition);
        assert!(defs[0].def_range.is_some());

        let defs = find_defs_treesitter(
            std::path::Path::new("test.rs"),
            "Foo",
            &ts_lang,
            Some(crate::types::Lang::Rust),
            code,
            15,
            SystemTime::now(),
        );
        assert!(!defs.is_empty(), "should find 'Foo' definition");

        let defs = find_defs_treesitter(
            std::path::Path::new("test.rs"),
            "dispatch_tool",
            &ts_lang,
            Some(crate::types::Lang::Rust),
            code,
            15,
            SystemTime::now(),
        );
        assert!(!defs.is_empty(), "should find 'dispatch_tool' definition");
    }

    #[test]
    fn typescript_export_const_detected_as_definition() {
        let code = r#"export const UNTAGGED_REQUESTS_SQL = `SELECT foo FROM bar`;

export const anotherConst = 42;

const unexported = "hello";
"#;
        let ts_lang =
            crate::lang::outline::outline_language(crate::types::Lang::TypeScript).unwrap();
        let lines = code.lines().count() as u32;

        let defs = find_defs_treesitter(
            std::path::Path::new("test.ts"),
            "UNTAGGED_REQUESTS_SQL",
            &ts_lang,
            Some(crate::types::Lang::TypeScript),
            code,
            lines,
            SystemTime::now(),
        );
        assert!(
            !defs.is_empty(),
            "should find 'UNTAGGED_REQUESTS_SQL' definition"
        );
        assert!(defs[0].is_definition);
        assert!(defs[0].def_range.is_some());

        // Non-exported const also detected
        let defs = find_defs_treesitter(
            std::path::Path::new("test.ts"),
            "unexported",
            &ts_lang,
            Some(crate::types::Lang::TypeScript),
            code,
            lines,
            SystemTime::now(),
        );
        assert!(!defs.is_empty(), "should find 'unexported' definition");
        assert!(defs[0].is_definition);
    }

    /// Helper: search for an Elixir definition by name in a code snippet.
    fn elixir_find(code: &str, name: &str) -> Vec<Match> {
        let ts_lang = crate::lang::outline::outline_language(crate::types::Lang::Elixir).unwrap();
        let lines = code.lines().count() as u32;
        find_defs_treesitter(
            std::path::Path::new("test.ex"),
            name,
            &ts_lang,
            Some(crate::types::Lang::Elixir),
            code,
            lines,
            SystemTime::now(),
        )
    }

    #[test]
    fn elixir_definitions_detected() {
        let code = r#"defmodule MyApp.Greeter do
  @type t :: %{name: String.t()}

  def hello(name) do
    "Hello, #{name}!"
  end

  defp private_helper(x), do: x + 1

  defmacro my_macro(expr) do
    quote do: unquote(expr)
  end
end
"#;
        // Dotted module name
        let defs = elixir_find(code, "MyApp.Greeter");
        assert!(!defs.is_empty(), "should find 'MyApp.Greeter' module def");
        assert!(defs[0].is_definition);

        // Public function (block form with parens)
        assert!(
            !elixir_find(code, "hello").is_empty(),
            "should find 'hello'"
        );

        // Private function (keyword form: `, do:`)
        assert!(
            !elixir_find(code, "private_helper").is_empty(),
            "should find 'private_helper'"
        );

        // Macro
        assert!(
            !elixir_find(code, "my_macro").is_empty(),
            "should find 'my_macro'"
        );
    }

    #[test]
    fn elixir_guard_clause_definitions() {
        let code = r"defmodule Guards do
  def safe_div(a, b) when b != 0 do
    a / b
  end

  defp checked(x) when is_integer(x), do: x

  defguard is_positive(x) when x > 0
end
";
        // Guard clause with `when` — block form
        assert!(
            !elixir_find(code, "safe_div").is_empty(),
            "should find 'safe_div' with guard clause"
        );

        // Guard clause with `when` — keyword form
        assert!(
            !elixir_find(code, "checked").is_empty(),
            "should find 'checked' with guard clause"
        );

        // defguard
        assert!(
            !elixir_find(code, "is_positive").is_empty(),
            "should find 'is_positive' defguard"
        );
    }

    #[test]
    fn elixir_multi_clause_and_no_arg() {
        let code = r#"defmodule Dispatch do
  def handle(:ok), do: :success
  def handle(:error), do: :failure

  def version, do: "1.0"
end
"#;
        // Multi-clause: both clauses should be found
        let defs = elixir_find(code, "handle");
        assert!(
            defs.len() >= 2,
            "should find both 'handle' clauses, got {}: {defs:?}",
            defs.len()
        );

        // No-arg function (bare identifier, no parens)
        assert!(
            !elixir_find(code, "version").is_empty(),
            "should find no-arg 'version'"
        );
    }

    #[test]
    fn elixir_protocol_impl_exception() {
        let code = r"defprotocol Printable do
  @callback format(t) :: String.t()
  def to_string(data)
end

defimpl Printable, for: User do
  def to_string(user), do: user.name
end

defmodule MyError do
  defexception [:message, :code]
end
";
        // Protocol + defimpl: both indexed under the protocol name "Printable"
        let defs = elixir_find(code, "Printable");
        assert!(
            defs.len() >= 2,
            "should find both defprotocol and defimpl for 'Printable', got {}",
            defs.len()
        );

        // defexception
        assert!(
            !elixir_find(code, "defexception").is_empty(),
            "should find 'defexception'"
        );

        // Module containing exception
        assert!(
            !elixir_find(code, "MyError").is_empty(),
            "should find 'MyError' module"
        );
    }

    #[test]
    fn elixir_delegate_and_nested_modules() {
        let code = r"defmodule Outer do
  defdelegate count(list), to: Enum

  defmodule Inner do
    def nested_func, do: :ok
  end
end
";
        // defdelegate
        assert!(
            !elixir_find(code, "count").is_empty(),
            "should find 'count' defdelegate"
        );

        // Nested module
        assert!(
            !elixir_find(code, "Inner").is_empty(),
            "should find nested 'Inner' module"
        );
    }

    fn md_find(content: &str, query: &str) -> Vec<Match> {
        let lines = content.lines().count() as u32;
        find_defs_markdown_buf(
            std::path::Path::new("test.md"),
            query,
            content,
            lines,
            SystemTime::now(),
        )
    }

    #[test]
    fn markdown_heading_named_for_query_matches() {
        let content = "# Intro\n\n## parseCitations\n\nProse.\n";
        let defs = md_find(content, "parseCitations");
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].line, 3);
        assert!(defs[0].is_definition);
        assert_eq!(defs[0].def_weight, 30);
    }

    #[test]
    fn markdown_heading_levels_one_through_six() {
        for level in 1..=6 {
            let hashes = "#".repeat(level);
            let content = format!("{hashes} parseCitations\n");
            assert_eq!(md_find(&content, "parseCitations").len(), 1, "h{level}");
        }
        // h7 is not a heading
        assert!(md_find("####### parseCitations\n", "parseCitations").is_empty());
    }

    #[test]
    fn markdown_heading_without_query_does_not_match() {
        let content = "## Other section\n\n## Another heading\n";
        assert!(md_find(content, "parseCitations").is_empty());
    }

    #[test]
    fn markdown_substring_inside_word_does_not_match() {
        // query "func" must not match "function" — that's the maintainer's
        // word-boundary concern. Same for "factor" inside "refactoring".
        assert!(md_find("## function pointers\n", "func").is_empty());
        assert!(md_find("## refactoring guidelines\n", "factor").is_empty());
        assert!(md_find("## getCitationsBatch\n", "Citations").is_empty());
    }

    #[test]
    fn markdown_whole_word_in_phrase_matches() {
        // Whole-word match anywhere in the heading text is a definition —
        // a heading like `## How parseCitations works` IS naming the symbol.
        let defs = md_find("## How parseCitations works\n", "parseCitations");
        assert_eq!(defs.len(), 1);
    }

    #[test]
    fn markdown_query_with_hyphen_matches() {
        // Tracking-doc identifiers like `GUM-1732` must match. The hyphen
        // is part of the query; word-boundary check applies only at the ends.
        let defs = md_find("## GUM-1732: Cost attribution\n", "GUM-1732");
        assert_eq!(defs.len(), 1);
    }

    #[test]
    fn markdown_code_block_lines_do_not_match() {
        // Fenced code block — line is not an ATX heading, even though
        // the text contains `function parseCitations`.
        let content = "## Real heading\n\n```ts\nfunction parseCitations() {}\n```\n";
        let defs = md_find(content, "parseCitations");
        assert!(defs.is_empty(), "fenced-code mention is not a definition");

        // Indented code block (4+ space indent) — a `## ...` line indented
        // 4 spaces is a code block per CommonMark, not a heading.
        let content = "Intro.\n\n    ## parseCitations\n";
        assert!(
            md_find(content, "parseCitations").is_empty(),
            "4-space-indented `## foo` is a code block, not a heading"
        );
    }

    #[test]
    fn markdown_heading_with_up_to_three_space_indent_matches() {
        // 0-3 space indents are valid ATX headings per CommonMark.
        for indent in 0..=3 {
            let content = format!("{}## parseCitations\n", " ".repeat(indent));
            assert_eq!(
                md_find(&content, "parseCitations").len(),
                1,
                "indent {indent} should be a heading"
            );
        }
    }

    #[test]
    fn markdown_heading_with_trailing_hashes_matches() {
        // ATX allows optional trailing `#`s — strip them before matching.
        assert_eq!(md_find("## parseCitations ##\n", "parseCitations").len(), 1);
        assert_eq!(
            md_find("### parseCitations ###\n", "parseCitations").len(),
            1
        );
    }

    #[test]
    fn markdown_hashes_without_space_are_not_headings() {
        // `##foo` (no space after `#`s) is not a heading.
        assert!(md_find("##parseCitations\n", "parseCitations").is_empty());
    }

    #[test]
    fn markdown_section_span_runs_to_next_same_level_heading() {
        // `## parseCitations` body ends at the next `## ...` (same level).
        // The blank line on line 4 (between body and next heading) is
        // trimmed, so the span ends at line 3.
        let content = "\
## parseCitations

Body line.

## Other section

Unrelated.
";
        let defs = md_find(content, "parseCitations");
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].line, 1);
        assert_eq!(defs[0].def_range, Some((1, 3)));
    }

    #[test]
    fn markdown_section_span_runs_to_higher_level_heading() {
        // A `## ...` ends a sub-section under `### parseCitations` because
        // the outer heading is higher level (smaller hash count). The blank
        // line preceding `## Outer two` is trimmed.
        let content = "\
## Outer

### parseCitations

Body.

## Outer two
";
        let defs = md_find(content, "parseCitations");
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].line, 3);
        assert_eq!(defs[0].def_range, Some((3, 5)));
    }

    #[test]
    fn markdown_section_span_skips_deeper_subheadings() {
        // A `### ...` does NOT end the enclosing `## parseCitations`
        // section — only same-or-higher-level headings do.
        let content = "\
## parseCitations

Lead-in.

### Detail

Subprose.

## Next
";
        let defs = md_find(content, "parseCitations");
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].line, 1);
        assert_eq!(defs[0].def_range, Some((1, 7)));
    }

    #[test]
    fn markdown_section_span_runs_to_eof_when_no_following_heading() {
        let content = "\
## parseCitations

Body to end.
";
        let defs = md_find(content, "parseCitations");
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].line, 1);
        // Three content lines; trailing newline does not produce a 4th.
        assert_eq!(defs[0].def_range, Some((1, 3)));
    }

    #[test]
    fn markdown_section_span_handles_heading_with_no_body() {
        // Adjacent headings: span is just the heading line itself.
        let content = "\
## parseCitations
## Other
";
        let defs = md_find(content, "parseCitations");
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].line, 1);
        assert_eq!(defs[0].def_range, Some((1, 1)));
    }

    #[test]
    fn low_weight_code_definition_leads_matching_headings() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("definitions.js"),
            "export const fooBar = () => 1;\n",
        )
        .expect("write code");
        std::fs::write(
            dir.path().join("fooBar.md"),
            "## fooBar option\n\nExplanation.\n\n".repeat(12),
        )
        .expect("write docs");

        let result = search_complete("fooBar", dir.path(), None, None).expect("search");
        assert_eq!(result.definitions, 13);
        assert_eq!(result.code_definitions, 1);
        assert!(result.matches[0].path.ends_with("definitions.js"));
        assert!(result.matches[0].def_weight < 60);
    }

    #[test]
    fn stratify_for_display_keeps_code_defs_above_doc_defs() {
        // When the cap drops matches, real code defs must keep their slots
        // and doc-heading defs slide below them. Rank order within each
        // stratum is preserved by the stable sort.
        let mk = |path: &str, line: u32, weight: u16, is_definition: bool| Match {
            path: PathBuf::from(path),
            line,
            text: String::new(),
            is_definition,
            exact: false,
            file_lines: 100,
            mtime: SystemTime::now(),
            def_range: None,
            def_name: None,
            def_weight: weight,
            is_markdown_heading: [1, 3].contains(&line),
            impl_target: None,
        };

        // Pre-cap order (after rank::sort): doc def, code def, doc def, code def, usage.
        let mut matches = vec![
            mk("doc-alias.txt", 1, 30, true),
            mk("test.js", 2, 30, true),
            mk("test.rst", 3, 30, true),
            mk("test.rs", 4, 70, true),
            mk("test.rs", 5, 0, false),
        ];
        matches.sort_by_key(stratum_for_display);

        // Code defs first (stable order: line 2 before line 4),
        // then doc defs (line 1 before line 3), then the usage.
        let lines: Vec<u32> = matches.iter().map(|m| m.line).collect();
        assert_eq!(lines, vec![2, 4, 1, 3, 5]);

        // Truncate-to-2 should keep both code defs, drop both doc defs.
        matches.truncate(2);
        assert_eq!(matches[0].path, Path::new("test.js"));
        assert_eq!(matches[1].path, Path::new("test.rs"));
    }

    #[test]
    fn full_flag_raises_match_cap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let scope = dir.path();

        // Create 15 Rust files each defining WidelyUsedThing.
        for i in 0..15 {
            let path = scope.join(format!("file_{i:02}.rs"));
            std::fs::write(&path, "pub fn WidelyUsedThing() {}\n").expect("write");
        }

        let result_default =
            search("WidelyUsedThing", scope, None, None, false).expect("search default");
        let result_full = search("WidelyUsedThing", scope, None, None, true).expect("search full");

        // Default cap is 10 — should not exceed it.
        assert!(
            result_default.matches.len() <= 10,
            "default: expected ≤10 matches, got {}",
            result_default.matches.len()
        );
        // Full cap is 100 — all 15 definitions should be visible.
        assert!(
            result_full.matches.len() > 10,
            "full: expected >10 matches, got {}",
            result_full.matches.len()
        );
        // total_found is measured pre-truncation and should be equal.
        assert_eq!(
            result_default.total_found, result_full.total_found,
            "total_found must be the same regardless of full flag"
        );
    }

    /// Search the Go declarations fixture end to end and return every match
    /// on `line`.
    fn go_fixture_matches_on_line(query: &str, line: u32) -> Vec<Match> {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("main.go"),
            crate::lang::go::GO_DECLARATIONS_FIXTURE,
        )
        .expect("write fixture");
        let result = search(query, dir.path(), None, None, false).expect("search");
        result
            .matches
            .into_iter()
            .filter(|m| m.line == line)
            .collect()
    }

    #[test]
    fn go_type_and_grouped_const_are_definitions() {
        // `type Server struct` (line 9) and `StatusActive` inside the grouped
        // `const ( ... )` block (line 4) are definitions, each ranged to its
        // own spec, with no leftover usage match on the same line.
        for (query, line) in [("Server", 9), ("StatusActive", 4)] {
            let on_line = go_fixture_matches_on_line(query, line);
            assert_eq!(
                on_line.len(),
                1,
                "{query}: expected one match on line {line}, got {on_line:?}"
            );
            let m = &on_line[0];
            assert!(
                m.is_definition,
                "{query} on line {line} must be a definition"
            );
            assert_eq!(m.def_range, Some((line, line)), "{query} def_range");
        }
    }

    /// Find Go definitions of `name` in `code` with the tree-sitter walker.
    fn go_find(code: &str, name: &str) -> Vec<Match> {
        let ts_lang = crate::lang::outline::outline_language(crate::types::Lang::Go).unwrap();
        find_defs_treesitter(
            std::path::Path::new("main.go"),
            name,
            &ts_lang,
            Some(crate::types::Lang::Go),
            code,
            code.lines().count() as u32,
            SystemTime::now(),
        )
    }

    #[test]
    fn go_package_level_declarations_detected() {
        let code = crate::lang::go::GO_DECLARATIONS_FIXTURE;
        for (name, line) in [
            ("StatusInactive", 5),
            ("Version", 7),
            ("GlobalCounter", 8),
            ("NewServer", 10),
        ] {
            let defs = go_find(code, name);
            assert_eq!(
                defs.len(),
                1,
                "{name}: expected one definition, got {defs:?}"
            );
            assert_eq!(defs[0].line, line, "{name} definition line");
        }
    }

    #[test]
    fn go_multi_name_specs_define_every_name() {
        // `var y, z = 1, 2` and `const A, B = 1, 2` bind each name, and a
        // `type ( ... )` group defines each of its types.
        let code = "package p

const A, B = 1, 2

var (
\tx int
\ty, z = 1, 2
)

type (
\tID int
\tAlias = string
)
";
        for (name, line) in [
            ("A", 3),
            ("B", 3),
            ("x", 6),
            ("y", 7),
            ("z", 7),
            ("ID", 11),
            ("Alias", 12),
        ] {
            let defs = go_find(code, name);
            assert_eq!(
                defs.len(),
                1,
                "{name}: expected one definition, got {defs:?}"
            );
            assert_eq!(defs[0].line, line, "{name} definition line");
        }
    }

    #[test]
    fn go_function_literal_locals_are_not_package_definitions() {
        let source = "package p\nvar hook = func() {\nvar local = 1\nconst limit = 2\ntype pair struct{}\n_ = local\n}\n";
        for name in ["local", "limit", "pair"] {
            assert!(go_find(source, name).is_empty(), "{name}");
        }
        assert_eq!(go_find(source, "hook").len(), 1);
    }

    #[test]
    fn go_function_local_declarations_are_not_definitions() {
        // Only package-level declarations are definitions. A `var`, `const` or
        // `type` inside a function body is local to that function.
        let code = "package p

func run() {
\tvar local = 1
\tconst limit = 2
\ttype pair struct{}
\t_ = local
}
";
        for name in ["local", "limit", "pair"] {
            assert!(
                go_find(code, name).is_empty(),
                "{name} is function-local and must not be a definition"
            );
        }
        assert_eq!(go_find(code, "run").len(), 1, "run is a definition");
    }
}

#[derive(Clone, Copy)]
struct Wanted<'a> {
    query: &'a str,
    name: &'a str,
    owner: Option<&'a str>,
}
#[derive(Default)]
struct FileDefs {
    matches: Vec<Match>,
    others: Vec<OtherOwner>,
}

fn adds_nesting(
    node: tree_sitter::Node,
    parent: Option<tree_sitter::Node>,
    defines: bool,
    lang: Option<tilth_core::types::Lang>,
    lines: &[&str],
) -> bool {
    let Some(parent) = parent else {
        return true;
    };
    let at_top = parent.parent().is_none();
    let free = (at_top && !defines)
        || is_or_body_of(node, Some(parent), NAMESPACE_KINDS)
        || is_or_body_of(node, Some(parent), PASS_THROUGH_KINDS)
        // Python's file root is a `module`, a type kind, but a root is no type.
        || (TYPE_KINDS.contains(&parent.kind()) && !at_top)
        || (lang == Some(tilth_core::types::Lang::Elixir)
            && is_elixir_container(node, Some(parent), lines));
    !free
}

fn owned_as_wanted(
    node: tree_sitter::Node,
    defined: &str,
    lines: &[&str],
    lang: Option<tilth_core::types::Lang>,
    wanted: Wanted,
    path: &Path,
    found: &mut FileDefs,
) -> bool {
    let Some(want) = wanted.owner else {
        return true;
    };
    let owner = lang.and_then(|l| definition_owner(node, lines, l));
    let js_path_matches = !matches!(
        lang,
        Some(
            crate::types::Lang::JavaScript
                | crate::types::Lang::TypeScript
                | crate::types::Lang::Tsx
        )
    ) || owner.is_none()
        || crate::lang::outline::declaration_owner_path_matches(
            node,
            lines,
            lang.unwrap_or(crate::types::Lang::JavaScript),
            crate::lang::declarations::qualified_parts(wanted.query)
                .map_or(want, |(owner, _)| owner),
        );
    if js_path_matches && names_definition(wanted.query, defined, owner.as_deref()) {
        return true;
    }
    if owner.is_none() && !defined.contains(['.', ':']) {
        let mut root = node;
        while let Some(parent) = root.parent() {
            root = parent;
        }
        if names_module(want, path, root, lines) {
            return true;
        }
    }
    found.others.push(OtherOwner {
        path: path.to_path_buf(),
        line: name_row(node) as u32 + 1,
        owner,
    });
    false
}

fn name_row(node: tree_sitter::Node) -> usize {
    ["name", "identifier", "declarator"]
        .iter()
        .find_map(|field| node.child_by_field_name(field))
        .map_or_else(|| node.start_position().row, |n| n.start_position().row)
}

fn last_segment(name: &str) -> &str {
    split_qualified(name).1
}

use crate::types::OtherOwner;
use tilth_core::lang::elixir::is_elixir_container;
use tilth_core::lang::treesitter::{
    decorators_start, is_local_binding, is_or_body_of, NAMESPACE_KINDS, PASS_THROUGH_KINDS,
    TYPE_KINDS, WRAPPER_KINDS,
};
use tilth_core::search::scope::{
    definition_owner, names_definition, names_module, split_qualified,
};

pub(super) fn find_definitions(
    query: &str,
    scope: &Path,
    glob: Option<&str>,
    early_quit_threshold: usize,
) -> Result<(Vec<Match>, bool, AliasPaths), TilthError> {
    find_definitions_metadata(query, scope, glob, early_quit_threshold)
        .map(|(found, partial, paths, _, _)| (found, partial, paths))
}

#[cfg(test)]
fn find_defs_treesitter(
    path: &Path,
    query: &str,
    ts_lang: &tree_sitter::Language,
    lang: Option<crate::types::Lang>,
    content: &str,
    file_lines: u32,
    mtime: SystemTime,
) -> Vec<Match> {
    find_defs_treesitter_meta(path, query, ts_lang, lang, content, file_lines, mtime).matches
}
