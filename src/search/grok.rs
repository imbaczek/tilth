//! Grok orchestrator: collapse the "search → expand → search-callers → read-context"
//! dance into one structured response. A1 ships target resolution; A2 assembles
//! callees/callers/siblings/tests; A3 will format.

#[path = "grok_paging.rs"]
mod paging;
pub(crate) use paging::{section_page, Section};

use crate::format::rel;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use tilth_core::shown;

use crate::error::TilthError;
use crate::index::bloom::BloomFilterCache;
use crate::lang::detect_file_type;
use crate::lang::outline::{get_outline_entries, get_qualified_entries};
use crate::search::callees::{extract_callee_names, resolve_callees, ResolvedCallee};
use crate::search::callers::{find_callers_batch_with_size_limit, CallerMatch};
use crate::search::search_symbol_raw;
use crate::types::{is_test_file, FileType, Lang, OutlineEntry, OutlineKind};

/// What grok resolved the user's target string to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTarget {
    pub name: String,
    pub path: PathBuf,
    pub start_line: u32,
    pub end_line: u32,
    pub kind: OutlineKind,
    pub signature: Option<String>,
    pub doc: Option<String>,
    /// Count of *other* matching definitions when resolving by name.
    /// 0 means unambiguous; >0 means the formatter should warn the agent.
    pub other_def_count: usize,
    /// Explains when resolution returned an enclosing symbol instead of the requested definition.
    pub resolution_note: Option<String>,
}

/// Parsed form of the target spec passed to grok.
#[derive(Debug, PartialEq, Eq)]
enum TargetSpec {
    Symbol(String),
    PathLine { path: PathBuf, line: u32 },
}

/// Parse a target spec string. `foo` → `Symbol`, `src/foo.rs:7` → `PathLine`.
///
/// Disambiguates `path:line` from `Box::new` by requiring:
///   1. The right side after the last `:` is purely digits, and
///   2. The left side contains `/` or `.` (path indicators).
///
/// `Type::method` survives because `::method` won't parse as a digit.
fn parse_target_spec(s: &str) -> TargetSpec {
    if let Some(idx) = s.rfind(':') {
        let (left, right) = s.split_at(idx);
        let right = &right[1..];
        if !right.is_empty()
            && right.bytes().all(|b| b.is_ascii_digit())
            && (left.contains('/') || left.contains('.'))
        {
            if let Ok(line) = right.parse::<u32>() {
                return TargetSpec::PathLine {
                    path: PathBuf::from(left),
                    line,
                };
            }
        }
    }
    TargetSpec::Symbol(s.to_string())
}

/// Resolve a target spec and return the loaded source plus its detected
/// language. Single file read; single outline parse downstream.
#[cfg(test)]
fn resolve_with_source(
    spec: &str,
    scope: &Path,
) -> Result<(ResolvedTarget, String, Lang), TilthError> {
    resolve_with_source_at_root(spec, scope, None)
}

fn resolve_with_source_at_root(
    spec: &str,
    scope: &Path,
    root: Option<&Path>,
) -> Result<(ResolvedTarget, String, Lang), TilthError> {
    resolve_source_mode(spec, scope, root, false)
}

fn resolve_source_mode(
    spec: &str,
    scope: &Path,
    root: Option<&Path>,
    exact_owner: bool,
) -> Result<(ResolvedTarget, String, Lang), TilthError> {
    match parse_target_spec(spec) {
        TargetSpec::Symbol(name) => resolve_by_name(&name, scope, exact_owner),
        TargetSpec::PathLine { path, line } => {
            let path = if path.is_absolute() {
                path
            } else {
                if root.is_some_and(|root| !root.is_absolute()) {
                    return Err(TilthError::InvalidQuery {
                        query: spec.to_string(),
                        reason: "root must be an absolute checkout directory".to_string(),
                    });
                }
                let scoped = scope.join(&path);
                if scoped.is_file() {
                    scoped
                } else {
                    root.map_or(scoped, |root| root.join(path))
                }
            };
            resolve_by_path_line(&path, line)
        }
    }
}

fn resolve_by_name(
    name: &str,
    scope: &Path,
    exact_owner: bool,
) -> Result<(ResolvedTarget, String, Lang), TilthError> {
    let bare = split_qualified(name);
    if bare != name && !bare.is_empty() {
        let prefix = name[..name.len() - bare.len() - 1].trim_end_matches(':');
        if let Some(resolved) = resolve_qualified_method(prefix, bare, scope, exact_owner)? {
            return Ok(resolved);
        }
        // Keep qualified method precedence in mixed-language checkouts. A Lisp
        // package-qualified symbol is tried when no such method exists.
        if name.contains(':') {
            if let Some(resolved) = resolve_def_by_query(name, scope)? {
                if resolved.2 == Lang::CommonLisp {
                    return Ok(resolved);
                }
            }
        }
    } else if let Some(resolved) = resolve_def_by_query(name, scope)? {
        return Ok(resolved);
    }
    Err(TilthError::NotFound {
        path: PathBuf::from(name),
        suggestion: None,
    })
}

/// Check the enclosing owner without capping candidates. A common
/// method name can have many unrelated definitions across the scope.
fn resolve_qualified_method(
    owner: &str,
    method: &str,
    scope: &Path,
    exact_owner: bool,
) -> Result<Option<(ResolvedTarget, String, Lang)>, TilthError> {
    let (mut definitions, _, _) =
        super::symbol::find_definitions(&format!("{owner}::{method}"), scope, None, usize::MAX)?;
    super::rank::sort(&mut definitions, method, scope, None);
    let mut seen = HashSet::new();
    let mut selected = None;
    let mut count: usize = 0;
    for definition in definitions {
        let FileType::Code(lang) = detect_file_type(&definition.path) else {
            continue;
        };
        if lang == Lang::CommonLisp {
            continue;
        }
        if !seen.insert(definition.path.clone()) {
            continue;
        }
        // Search already bounds candidate files to 1 MB. Qualify before
        // enforcing grok's target read cap: unrelated definitions must not
        // abort a valid request when TILTH_FULL_SIZE_CAP is lower than that.
        let Ok(content) = crate::read::source::text(&definition.path) else {
            continue;
        };
        let entries = if exact_owner {
            crate::lang::outline::qualified_declarations(&content, lang, owner, Some(method), true)
                .into_iter()
                .map(|(entry, _)| entry)
                .collect()
        } else {
            get_qualified_entries(&content, lang, owner, method)
        };
        if entries.is_empty() && definition.is_definition {
            let query = format!("{owner}::{method}");
            if let Ok(Some(result)) = resolve_def_by_query(&query, scope) {
                return Ok(Some(result));
            }
        }
        count += entries.len();
        if selected.is_none() {
            if let Some(entry) = entries.first() {
                let (content, lang) = read_code_file(&definition.path)?;
                selected = Some((target_from_entry(entry, definition.path, 0), content, lang));
            }
        }
    }
    if let Some((target, _, _)) = &mut selected {
        target.other_def_count = count.saturating_sub(1);
    }
    Ok(selected)
}

/// Split a qualified target into its bare trailing name.
///
/// `"Type::method"` → `"method"`, `"a::b::method"` → `"method"`,
/// `"Type.method"` → `"method"`, `"method"` → `"method"`.
fn split_qualified(name: &str) -> &str {
    name.rfind([':', '.']).map_or(name, |idx| &name[idx + 1..])
}

/// Search for `query` as a symbol and resolve its top-ranked definition to a
/// full target. Returns `None` when no definition matches `query` at all, so the
/// caller can retry with a different query.
fn resolve_def_by_query(
    query: &str,
    scope: &Path,
) -> Result<Option<(ResolvedTarget, String, Lang)>, TilthError> {
    // full=false keeps grok exactly as it was. It is not a free choice: `full`
    // also raises the definitions early-quit threshold (50 -> 300), so it
    // changes which definitions the walker collects and therefore which one
    // ranks first here. Grok's own caps come from `GrokCaps`.
    let result = search_symbol_raw(query, scope, None, false)?;
    let definitions: Vec<_> = result
        .matches
        .iter()
        .filter(|m| m.is_definition && m.def_weight > 30)
        .collect();
    let Some(top) = definitions.first() else {
        return Ok(None);
    };
    let other_def_count = result.code_definitions.saturating_sub(1);
    let (start, _end) = top.def_range.ok_or_else(|| TilthError::ParseError {
        path: top.path.clone(),
        reason: format!("definition match for `{query}` had no def_range"),
    })?;
    enrich_from_outline(top.path.clone(), start, query.to_string(), other_def_count).map(Some)
}

fn resolve_by_path_line(
    path: &Path,
    line: u32,
) -> Result<(ResolvedTarget, String, Lang), TilthError> {
    let (content, lang) = read_code_file(path)?;
    let entries = get_outline_entries(&content, lang);
    let decorated_method = crate::lang::treesitter::decorated_method_at_line(&content, lang, line);
    let entry = decorated_method
        .as_ref()
        .and_then(|(declaration_line, name)| {
            find_named_entry_at_line(&entries, *declaration_line, name)
        })
        .or_else(|| find_entry_at_line(&entries, line))
        .ok_or_else(|| TilthError::NotFound {
            path: path.to_path_buf(),
            suggestion: Some(format!("no definition encloses line {line}")),
        })?;
    let mut target = target_from_entry(entry, path.to_path_buf(), 0);
    if line != entry.start_line
        && matches!(
            entry.kind,
            OutlineKind::Class
                | OutlineKind::Struct
                | OutlineKind::Module
                | OutlineKind::Interface
                | OutlineKind::Export
        )
    {
        target.resolution_note = Some(format!(
            "no member definition encloses line {line}; showing enclosing {} `{}`",
            kind_label(entry.kind),
            entry.name
        ));
    }
    Ok((target, content, lang))
}

/// Read `path` and detect its language. Errors if the file isn't a code file —
/// grok requires source-level analysis, not a markdown / config / data file.
fn read_code_file(path: &Path) -> Result<(String, Lang), TilthError> {
    // Stat before judging the extension: a missing path must report
    // file-not-found, not "not a code file", whatever its suffix.
    let meta = fs::metadata(path).map_err(|e| TilthError::IoError {
        path: path.to_path_buf(),
        source: e,
    })?;
    let FileType::Code(lang) = detect_file_type(path) else {
        return Err(TilthError::InvalidQuery {
            query: shown::path(path).to_string(),
            reason: "not a code file — grok needs source code".to_string(),
        });
    };
    // The binary probe below only inspects the first 512B, so a clean head
    // followed by megabytes of garbage would still reach the lossy decode and
    // the outline parser. Refuse on size first, before reading any bytes.
    let cap = crate::read::full_read_size_cap();
    if meta.len() > cap {
        return Err(TilthError::InvalidQuery {
            query: shown::path(path).to_string(),
            reason: format!(
                "file too large for grok ({}B > {cap}B cap) — use tilth_search \"<symbol>\" for matches in this file",
                meta.len()
            ),
        });
    }
    let bytes = tilth_core::source::read(path).map_err(|e| TilthError::IoError {
        path: path.to_path_buf(),
        source: e,
    })?;
    // Match the read path: refuse binary content instead of letting a strict
    // UTF-8 decode surface a raw "stream did not contain valid UTF-8" error.
    if crate::lang::detection::is_binary(&bytes) {
        return Err(TilthError::InvalidQuery {
            query: shown::path(path).to_string(),
            reason: "binary or non-text file (null bytes in first 512B) — grok needs source; \
                     use tilth_search \"<symbol>\" for matches in this file"
                .to_string(),
        });
    }
    // Try the strict conversion first: it takes ownership of the buffer, so
    // the (near-universal) valid-UTF-8 case decodes without a second copy.
    let content = tilth_core::source::into_text(bytes).ok_or_else(|| TilthError::InvalidQuery {
        query: tilth_core::shown::path(&path).to_string(),
        reason: "binary file cannot be parsed".into(),
    })?;
    let lang = crate::lang::refine_lang(lang, path, &content);
    Ok((content, lang))
}

/// Read the file at `path`, find the outline entry that starts at `start_line`
/// (or the deepest entry enclosing it), and convert to `ResolvedTarget`.
fn enrich_from_outline(
    path: PathBuf,
    start_line: u32,
    name: String,
    other_def_count: usize,
) -> Result<(ResolvedTarget, String, Lang), TilthError> {
    // On the symbol route the user asked for `name`, not the path the search
    // resolved it to — a refusal must name their query, not our detour.
    let (content, lang) = read_code_file(&path).map_err(|e| match e {
        TilthError::InvalidQuery { reason, .. } => TilthError::InvalidQuery {
            query: name.clone(),
            reason,
        },
        other => other,
    })?;
    let entries = get_outline_entries(&content, lang);
    let lookup_name = if lang == Lang::CommonLisp {
        entries
            .iter()
            .find(|entry| crate::lang::commonlisp::names_equal(&entry.name, &name))
            .map_or(name.as_str(), |entry| entry.name.as_str())
    } else {
        split_qualified(&name)
    };
    let entry = find_named_entry_at_line(&entries, start_line, lookup_name)
        .or_else(|| find_by_start_line(&entries, start_line))
        .or_else(|| find_entry_at_line(&entries, start_line));
    let target = match entry {
        Some(e) => {
            let mut target = target_from_entry(e, path, other_def_count);
            let go_binding = lang == Lang::Go
                && matches!(e.kind, OutlineKind::Variable | OutlineKind::Constant)
                && e.name.split(',').any(|binding| binding.trim() == name);
            if go_binding {
                target.name.clone_from(&name);
            }
            if e.name != lookup_name && !go_binding {
                target.resolution_note = Some(format!(
                    "definition `{name}` is missing from the outline; showing enclosing {} `{}`",
                    kind_label(e.kind),
                    e.name
                ));
            }
            target
        }
        None => ResolvedTarget {
            name,
            path,
            start_line,
            end_line: start_line,
            kind: OutlineKind::Function,
            signature: None,
            doc: None,
            other_def_count,
            resolution_note: Some(
                "definition is missing from the outline; showing its start line only".to_string(),
            ),
        },
    };
    Ok((target, content, lang))
}

fn target_from_entry(
    entry: &OutlineEntry,
    path: PathBuf,
    other_def_count: usize,
) -> ResolvedTarget {
    ResolvedTarget {
        name: entry.name.clone(),
        path,
        start_line: entry.start_line,
        end_line: entry.end_line,
        kind: entry.kind,
        signature: entry.signature.clone(),
        doc: entry.doc.clone(),
        other_def_count,
        resolution_note: None,
    }
}

/// Walk the outline tree and return the deepest entry whose range contains `line`.
fn find_entry_at_line(entries: &[OutlineEntry], line: u32) -> Option<&OutlineEntry> {
    let mut best: Option<&OutlineEntry> = None;
    for e in entries {
        if line >= e.start_line && line <= e.end_line {
            if let Some(deeper) = find_entry_at_line(&e.children, line) {
                return Some(deeper);
            }
            best = Some(e);
        }
    }
    best
}

fn find_named_entry_at_line<'a>(
    entries: &'a [OutlineEntry],
    line: u32,
    name: &str,
) -> Option<&'a OutlineEntry> {
    for entry in entries {
        if entry.start_line <= line && line <= entry.end_line {
            // Preserve the selected declaration when its name and start match;
            // a same-named constructor may share the class's entire line range.
            if entry.start_line == line && entry.name == name {
                return Some(entry);
            }
            if let Some(child) = find_named_entry_at_line(&entry.children, line, name) {
                return Some(child);
            }
            if entry.name == name {
                return Some(entry);
            }
        }
    }
    None
}

/// Walk the outline tree and return the first entry whose `start_line == line`.
fn find_by_start_line(entries: &[OutlineEntry], line: u32) -> Option<&OutlineEntry> {
    for e in entries {
        if e.start_line == line {
            return Some(e);
        }
        if let Some(child) = find_by_start_line(&e.children, line) {
            return Some(child);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Body-dedup constants.
// ---------------------------------------------------------------------------

/// Skip dedup for bodies at or below this line count. A small body is already
/// cheap; degrading it to a pointer saves no meaningful tokens and loses
/// signal the agent might need.
const BODY_DEGRADE_THRESHOLD: usize = 15;

/// Maximum body line count for the wrapper to qualify for thin-wrapper
/// auto-expansion. Bodies at or below this count are considered delegating
/// wrappers rather than substantive implementations.
const WRAPPER_MAX_BODY_LINES: usize = 10;

/// Number of body lines to keep after the signature when degrading. Enough
/// to anchor the agent's mental model; few enough to actually save tokens.
const BODY_PREVIEW_LINES: usize = 3;

/// Read a thin-wrapper's single delegate callee for inline expansion.
///
/// Reuses the already-loaded `target_content` when the callee lives in the
/// target's own file. For a cross-file callee it reads the file, but only when
/// it is at or below `cap` bytes — a delegating wrapper should point at an
/// ordinary function, not pull a huge or generated file into the bundle. Returns
/// `None` on an oversized, missing, or unreadable file (expansion is silently
/// skipped). `cap` is a parameter so the bound is exercisable in tests.
fn read_delegate_content(
    callee_file: &Path,
    target_path: &Path,
    target_content: &str,
    cap: u64,
) -> Option<String> {
    if callee_file == target_path {
        Some(target_content.to_string())
    } else if std::fs::metadata(callee_file).is_ok_and(|m| m.len() <= cap) {
        crate::read::source::text(callee_file).ok()
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// A2: bundle assembly
// ---------------------------------------------------------------------------

/// Per-section truncation caps. Defaults are strict — the point is to save context.
#[derive(Debug, Clone, Copy)]
#[expect(
    clippy::struct_field_names,
    reason = "by design: this explicit conversion preserves the existing output contract"
)]
pub struct GrokCaps {
    pub max_callees: usize,
    pub max_callers: usize,
    pub max_siblings: usize,
    pub max_tests: usize,
    /// Maximum lines of the target's own body to inline. Longer bodies are
    /// elided in the middle. Set to 0 to suppress the body entirely.
    pub max_body_lines: usize,
}

impl Default for GrokCaps {
    fn default() -> Self {
        Self {
            max_callees: 5,
            max_callers: 5,
            max_siblings: 8,
            max_tests: 8,
            max_body_lines: 60,
        }
    }
}

impl GrokCaps {
    /// `--full` caps — wider, but still bounded.
    #[must_use]
    pub fn full() -> Self {
        Self {
            max_callees: 30,
            max_callers: 50,
            max_siblings: 30,
            max_tests: 30,
            max_body_lines: 200,
        }
    }
}

/// A sibling definition (peer method on the same parent, or peer top-level def
/// in the same file). Signature only — never the body.
#[derive(Debug, Clone)]
pub struct SiblingEntry {
    pub name: String,
    pub kind: OutlineKind,
    pub start_line: u32,
    pub end_line: u32,
    pub signature: Option<String>,
}

/// A reference to the target from a test file. `test_name` comes from the
/// enclosing function the call appears in (already populated by the callers walk).
#[derive(Debug, Clone)]
pub struct TestMatch {
    pub path: PathBuf,
    pub line: u32,
    pub test_name: String,
}

/// The assembled grok bundle. `total_*` fields are pre-truncation counts so the
/// formatter can render "shown N of M" headings.
#[derive(Debug)]
pub struct GrokResult {
    pub target: ResolvedTarget,
    /// The target's own source body, sliced from the file. Empty when the
    /// body span is degenerate (`start_line > end_line`) or when the target
    /// resolution didn't surface a real outline entry. Stored as a string
    /// so the formatter can wrap it in a fenced block without re-reading.
    pub body: String,
    pub callees_internal: Vec<ResolvedCallee>,
    pub callees_external: Vec<String>,
    pub(crate) oversized_callee_imports: Vec<PathBuf>,
    pub callers: Vec<CallerMatch>,
    pub siblings: Vec<SiblingEntry>,
    pub tests: Vec<TestMatch>,
    pub total_callees_internal: usize,
    pub total_callees_external: usize,
    pub total_callers: usize,
    pub total_siblings: usize,
    pub total_tests: usize,
    /// When the target is a thin wrapper (small body delegating to exactly one
    /// internal callee with no external callees), this holds that callee and
    /// its sliced body so the formatter can render it inline. `None` otherwise.
    pub delegate_body: Option<(ResolvedCallee, String)>,
}

/// Top-level entry: resolve the spec, then gather the structural neighborhood.
///
/// Performs a single read of the target file (via `resolve_with_source`), reuses
/// that content for both outline + callee extraction. The callers walk and the
/// callees walk happen against the live filesystem — they each carry their own
/// TOCTOU window, but stitching them into one bundle is bounded by the call
/// duration and acceptable for an interactive code-intelligence tool.
#[cfg(test)]
pub fn grok(
    target_spec: &str,
    scope: &Path,
    bloom: &BloomFilterCache,
    session: &crate::session::Session,
    caps: GrokCaps,
) -> Result<GrokResult, TilthError> {
    grok_with_root(target_spec, scope, bloom, session, caps, None)
}

/// Resolve a scope-relative target first, then fall back to the caller's
/// checkout root. The caller scan still uses only `scope`.
pub(crate) fn grok_with_root(
    target_spec: &str,
    scope: &Path,
    bloom: &BloomFilterCache,
    session: &crate::session::Session,
    caps: GrokCaps,
    root: Option<&Path>,
) -> Result<GrokResult, TilthError> {
    grok_collect(target_spec, scope, bloom, session, caps, root, None)
}

#[expect(
    clippy::too_many_lines,
    reason = "by design: keep the ordered analysis or rendering pipeline together so its state and output contract remain explicit"
)]
fn grok_collect(
    target_spec: &str,
    scope: &Path,
    bloom: &BloomFilterCache,
    session: &crate::session::Session,
    caps: GrokCaps,
    root: Option<&Path>,
    section: Option<Section>,
) -> Result<GrokResult, TilthError> {
    let (target, content, lang) = if section.is_some() {
        resolve_source_mode(target_spec, scope, root, true)?
    } else {
        resolve_with_source_at_root(target_spec, scope, root)?
    };
    let entries = get_outline_entries(&content, lang);
    let section_owner = section
        .filter(|_| lang != Lang::CommonLisp)
        .and_then(|_| paging::qualified_owner(target_spec));

    let canonical_target = target
        .path
        .canonicalize()
        .unwrap_or_else(|_| target.path.clone());
    let (resolved, externals, oversized_callee_imports) =
        if section.is_none() || section == Some(Section::Callees) {
            // --- Callees -----------------------------------------------------------
            let span = section_owner.as_deref().and_then(|owner| {
                crate::lang::outline::qualified_declarations(
                    &content,
                    lang,
                    owner,
                    Some(&target.name),
                    true,
                )
                .into_iter()
                .find(|(entry, _)| {
                    entry.start_line == target.start_line && entry.signature == target.signature
                })
                .map(|(_, span)| span)
            });
            let callee_names = if let Some(span) = span {
                super::callees::extract_callee_names_in_span(&content, lang, &span)
            } else {
                extract_callee_names(&content, lang, Some((target.start_line, target.end_line)))
            };
            let resolved = resolve_callees(&callee_names, &target.path, &content, bloom);

            let resolved_names: HashSet<&str> = resolved.iter().map(|c| c.name.as_str()).collect();
            let externals: Vec<String> = callee_names
                .iter()
                .filter(|n| !resolved_names.contains(n.as_str()))
                .cloned()
                .collect();

            let oversized_imports = oversized_imports_holding(&target.path, &content, &externals);

            // The target's own definition is already shown above the relationships.
            let resolved: Vec<ResolvedCallee> = resolved
                .into_iter()
                .filter(|c| !is_self_definition(c, &canonical_target, &target))
                .collect();

            (resolved, externals, oversized_imports)
        } else {
            (Vec::new(), Vec::new(), Vec::new())
        };

    let total_callees_internal = resolved.len();
    let total_callees_external = externals.len();

    // Capture the sole internal callee before the caps below truncate `resolved`,
    // so thin-wrapper expansion stays correct independent of `caps.max_callees`
    // (which could be 0). `Some` here iff there is exactly one internal callee.
    let lone_internal_callee: Option<ResolvedCallee> = if total_callees_internal == 1 {
        resolved.first().cloned()
    } else {
        None
    };

    // --- Callers + tests (one walk, partitioned by is_test_file) ----------
    let (mut prod_callers, mut test_callers): (Vec<_>, Vec<_>) = if section.is_none()
        || matches!(section, Some(Section::Callers | Section::Tests))
    {
        let symbols: HashSet<String> = std::iter::once(target.name.clone()).collect();
        let physical_scope = scope.canonicalize().unwrap_or_else(|_| scope.to_path_buf());
        let scope = physical_scope.as_path();
        let ts_owner = if matches!(lang, Lang::TypeScript | Lang::Tsx | Lang::JavaScript) {
            section_owner
                .as_deref()
                .map(split_qualified)
                .or_else(|| enclosing_class_name(&entries, target.start_line))
        } else {
            None
        };
        let ts_importers = if matches!(lang, Lang::TypeScript | Lang::Tsx | Lang::JavaScript) {
            Some(if ts_owner.is_some() {
                super::deps::find_transitive_importers(&canonical_target, scope)?
            } else {
                super::deps::find_importers(&canonical_target, scope)?
            })
        } else {
            None
        };
        let raw_callers = if let Some(importers) = &ts_importers {
            let mut candidates = importers.clone();
            candidates.insert(canonical_target.clone());
            super::callers::find_callers_in_files(&candidates, scope, &symbols)
        } else {
            // Collect before filtering, partitioning and sorting. A raw-match or
            // file-size cap can hide real callers and make the totals misleading.
            find_callers_batch_with_size_limit(&symbols, scope, bloom, None, usize::MAX, u64::MAX)?
                .0
        };
        let mut ts_aliases: HashMap<PathBuf, HashSet<String>> = HashMap::new();
        if let Some(owner) = ts_owner {
            let mut resolver =
                TsExportResolver::new(&canonical_target, owner, &content, lang, &target.name);
            let receivers: Vec<String> = raw_callers
                .iter()
                .filter_map(|(_, c)| c.receiver.clone())
                .collect();
            for (_, caller) in &raw_callers {
                ts_aliases.entry(caller.path.clone()).or_insert_with(|| {
                    ts_owner_aliases(
                        &caller.path,
                        &caller.content,
                        &target.name,
                        &mut resolver,
                        &receivers,
                    )
                });
            }
        }

        raw_callers
            .into_iter()
            .map(|(_, m)| m)
            .filter(|m| {
                ts_importers.as_ref().is_none_or(|importers| {
                    m.path == canonical_target || importers.contains(&m.path)
                })
            })
            .filter(|m| {
                ts_owner.is_none_or(|_| {
                    ts_aliases
                        .get(&m.path)
                        .is_some_and(|aliases| ts_receiver_matches(m, &target, aliases))
                })
            })
            .filter(|m| !is_recursive_call_site(m, &canonical_target, &target))
            .partition::<Vec<_>, _>(|m| !is_test_file(&m.path) && !m.in_test)
    } else {
        (Vec::new(), Vec::new())
    };
    // The shared walk is necessary to classify sites, but retain only the requested partition.
    if section == Some(Section::Callers) {
        test_callers.clear();
    }
    if section == Some(Section::Tests) {
        prod_callers.clear();
    }
    let total_callers = prod_callers.len();
    let total_tests = test_callers.len();

    // --- Siblings ----------------------------------------------------------
    let siblings_all = if section.is_none() || section == Some(Section::Siblings) {
        if section.is_some() {
            paging::section_siblings(&entries, &target, section_owner.as_deref(), &content, lang)
        } else {
            collect_siblings(&entries, &target)
        }
    } else {
        Vec::new()
    };
    let total_siblings = siblings_all.len();

    // --- Apply caps --------------------------------------------------------
    let mut callees_internal = resolved;
    callees_internal.truncate(caps.max_callees);

    let mut callees_external = externals;
    callees_external.truncate(caps.max_callees);

    let mut callers = prod_callers;
    callers.sort_by(|a, b| {
        (&a.path, a.line, &a.calling_function, &a.receiver).cmp(&(
            &b.path,
            b.line,
            &b.calling_function,
            &b.receiver,
        ))
    });
    callers.truncate(caps.max_callers);

    let mut siblings = siblings_all;
    siblings.truncate(caps.max_siblings);

    let mut tests: Vec<TestMatch> = test_callers
        .into_iter()
        .map(|m| TestMatch {
            path: m.path,
            line: m.line,
            test_name: m.calling_function,
        })
        .collect();
    tests.sort_by(|a, b| (&a.path, a.line, &a.test_name).cmp(&(&b.path, b.line, &b.test_name)));
    tests.truncate(caps.max_tests);

    // Slice the body only once the fallible work above has succeeded: the
    // slice claims the session's dedup slot for this target, and a claim made
    // before a `?` would mark a body that the caller never received.
    let body = if section.is_none() {
        body_with_dedup(&target, &content, session, caps.max_body_lines)
    } else {
        String::new()
    };

    // Record this expansion so a same-session repeat-grok of the same target
    // degrades to a preview rather than re-inlining the full body. Bodies at
    // or below the degrade threshold never reach the claim inside
    // `body_with_dedup`, so this is what marks them for `tilth_search`'s own
    // dedup. Silently skipped on metadata failure — the next call will just
    // re-inline normally.
    if section.is_none() {
        if let Ok(mtime) = std::fs::metadata(&target.path).and_then(|md| md.modified()) {
            session.record_expand(&target.path, target.start_line, mtime);
        }
    }

    // --- Thin-wrapper auto-expansion --------------------------------------
    // Predicate: the target's definition span is short (≤ WRAPPER_MAX_BODY_LINES),
    // there is exactly one resolved internal callee (pre-cap total), and
    // there are zero external callees. When this fires, slice the single
    // callee's body and attach it to the result for the formatter to render.
    // Measure the true definition span, not `body` — `body` may be a dedup-degraded
    // preview on a re-grok, which would otherwise make a large function look thin.
    let delegate_body = if section.is_none()
        && target.start_line > 0
        && (target.end_line.saturating_sub(target.start_line) as usize + 1)
            <= WRAPPER_MAX_BODY_LINES
        && total_callees_internal == 1
        && total_callees_external == 0
    {
        // `lone_internal_callee` is the pre-cap single callee, so it is `Some`
        // here whatever `caps.max_callees` is. The `start_line > 0` guard skips a
        // degenerate/unresolved target (line numbers are 1-based; 0 means
        // unresolved), mirroring `slice_body`.
        lone_internal_callee.as_ref().and_then(|callee| {
            let callee_content = read_delegate_content(
                &callee.file,
                &target.path,
                &content,
                super::bloom_walk::MAX_FILE_SIZE,
            );
            callee_content.map(|cc| {
                // Build a minimal ResolvedTarget so body_with_dedup can handle dedup.
                let callee_target = ResolvedTarget {
                    name: callee.name.clone(),
                    path: callee.file.clone(),
                    start_line: callee.start_line,
                    end_line: callee.end_line,
                    kind: OutlineKind::Function,
                    signature: callee.signature.clone(),
                    doc: None,
                    other_def_count: 0,
                    resolution_note: None,
                };
                let sliced = body_with_dedup(&callee_target, &cc, session, caps.max_body_lines);
                // Record the callee expansion so repeat-grok of the callee
                // degrades correctly (same protocol as the target recording above).
                if let Ok(mtime) = std::fs::metadata(&callee.file).and_then(|md| md.modified()) {
                    session.record_expand(&callee.file, callee.start_line, mtime);
                }
                (callee.clone(), sliced)
            })
        })
    } else {
        None
    };

    Ok(GrokResult {
        target,
        body,
        callees_internal,
        callees_external,
        oversized_callee_imports,
        callers,
        siblings,
        tests,
        total_callees_internal,
        total_callees_external,
        total_callers,
        total_siblings,
        total_tests,
        delegate_body,
    })
}

fn enclosing_class_name(entries: &[OutlineEntry], line: u32) -> Option<&str> {
    for entry in entries {
        if entry.start_line <= line && line <= entry.end_line {
            if let Some(nested) = enclosing_class_name(&entry.children, line) {
                return Some(nested);
            }
            if entry.kind == OutlineKind::Class {
                return Some(&entry.name);
            }
        }
    }
    None
}

struct TsExportResolver {
    target: PathBuf,
    owner: String,
    method: String,
    target_default: bool,
    cache: HashMap<(PathBuf, String), bool>,
}

impl TsExportResolver {
    fn new(target: &Path, owner: &str, content: &str, lang: Lang, method: &str) -> Self {
        let mut target_default = false;
        if let Some(grammar) = crate::lang::outline::outline_language(lang) {
            let mut parser = tree_sitter::Parser::new();
            if parser.set_language(&grammar).is_ok() {
                if let Some(tree) = parser.parse(content, None) {
                    let mut cursor = tree.root_node().walk();
                    for statement in tree.root_node().named_children(&mut cursor) {
                        if statement.kind() != "export_statement" {
                            continue;
                        }
                        let Ok(text) = statement.utf8_text(content.as_bytes()) else {
                            continue;
                        };
                        if !text.contains("default") {
                            continue;
                        }
                        target_default |= crate::read::imports::js_export_bindings(text)
                            .iter()
                            .any(|(local, public)| local == owner && public == "default");
                        let mut child_cursor = statement.walk();
                        target_default |=
                            statement.named_children(&mut child_cursor).any(|child| {
                                matches!(
                                    child.kind(),
                                    "class_declaration" | "abstract_class_declaration" | "class"
                                ) && child
                                    .child_by_field_name("name")
                                    .and_then(|name| name.utf8_text(content.as_bytes()).ok())
                                    == Some(owner)
                            });
                        target_default |=
                            text.trim().starts_with(&format!("export default {owner}"));
                    }
                }
            }
        }
        Self {
            target: target.to_path_buf(),
            owner: owner.to_string(),
            method: method.to_string(),
            target_default,
            cache: HashMap::new(),
        }
    }

    fn resolves(&mut self, module: &Path, exported: &str) -> bool {
        self.resolve_inner(module, exported, &mut HashSet::new(), 0)
    }

    fn resolve_inner(
        &mut self,
        module: &Path,
        exported: &str,
        visiting: &mut HashSet<(PathBuf, String)>,
        depth: usize,
    ) -> bool {
        if module == self.target
            && (exported == self.owner || (exported == "default" && self.target_default))
        {
            return true;
        }
        if depth >= 16 {
            return false;
        }
        let key = (module.to_path_buf(), exported.to_string());
        if let Some(cached) = self.cache.get(&key) {
            return *cached;
        }
        if !visiting.insert(key.clone()) {
            return false;
        }
        let result = self.reexports_as(module, exported, visiting, depth);
        visiting.remove(&key);
        self.cache.insert(key, result);
        result
    }

    #[expect(
        clippy::too_many_lines,
        reason = "by design: keep the ordered analysis or rendering pipeline together so its state and output contract remain explicit"
    )]
    fn reexports_as(
        &mut self,
        module: &Path,
        exported: &str,
        visiting: &mut HashSet<(PathBuf, String)>,
        depth: usize,
    ) -> bool {
        let FileType::Code(lang) = detect_file_type(module) else {
            return false;
        };
        let Ok(content) = crate::read::source::text(module) else {
            return false;
        };
        let Some(grammar) = crate::lang::outline::outline_language(lang) else {
            return false;
        };
        let mut parser = tree_sitter::Parser::new();
        if parser.set_language(&grammar).is_err() {
            return false;
        }
        let Some(tree) = parser.parse(&content, None) else {
            return false;
        };

        let mut imports = HashMap::new();
        let mut cursor = tree.root_node().walk();
        for statement in tree.root_node().named_children(&mut cursor) {
            if statement.kind() != "import_statement" {
                continue;
            }
            let Some(source) = statement.child_by_field_name("source") else {
                continue;
            };
            let Ok(source) = source.utf8_text(content.as_bytes()) else {
                continue;
            };
            let Some(imported) = crate::read::imports::resolve_import_source(
                module,
                source.trim_matches(['\'', '"']),
                lang,
            ) else {
                continue;
            };
            let Ok(text) = statement.utf8_text(content.as_bytes()) else {
                continue;
            };
            for (local, symbol) in crate::read::imports::js_import_bindings(text) {
                imports.insert(local, (imported.clone(), symbol));
            }
        }

        let mut star_sources = Vec::new();
        let mut cursor = tree.root_node().walk();
        for statement in tree.root_node().named_children(&mut cursor) {
            if statement.kind() != "export_statement" {
                continue;
            }
            let Ok(text) = statement.utf8_text(content.as_bytes()) else {
                continue;
            };
            let source = statement
                .child_by_field_name("source")
                .and_then(|source| source.utf8_text(content.as_bytes()).ok())
                .and_then(|source| {
                    crate::read::imports::resolve_import_source(
                        module,
                        source.trim_matches(['\'', '"']),
                        lang,
                    )
                });
            if let Some(imported) = source.as_ref() {
                if text.trim_start().starts_with("export * from") {
                    star_sources.push(imported.clone());
                    continue;
                }
                if let Some(namespace) = text.trim_start().strip_prefix("export * as ") {
                    if let Some(namespace) = namespace.split_whitespace().next() {
                        if let Some(symbol) = exported.strip_prefix(&format!("{namespace}.")) {
                            return self.resolve_inner(imported, symbol, visiting, depth + 1);
                        }
                        if exported == namespace {
                            return false;
                        }
                    }
                }
            }
            for (local, public) in crate::read::imports::js_export_bindings(text) {
                if public == exported {
                    return if let Some(imported) = source.as_ref() {
                        self.resolve_inner(imported, &local, visiting, depth + 1)
                    } else if let Some((imported, symbol)) = imports.get(&local) {
                        self.resolve_inner(imported, symbol, visiting, depth + 1)
                    } else {
                        self.local_instance_matches(
                            module,
                            tree.root_node(),
                            &local,
                            content.as_bytes(),
                            &imports,
                            visiting,
                            depth,
                        )
                    };
                }
                if let Some(symbol) = exported.strip_prefix(&format!("{public}.")) {
                    if let Some((imported, imported_name)) = imports.get(&local) {
                        if imported_name == "*" {
                            return self.resolve_inner(imported, symbol, visiting, depth + 1);
                        }
                    }
                }
            }
            if source.is_none() {
                if self.local_instance_matches(
                    module,
                    statement,
                    exported,
                    content.as_bytes(),
                    &imports,
                    visiting,
                    depth,
                ) {
                    return true;
                }
                let mut children = statement.walk();
                for child in statement.named_children(&mut children) {
                    if matches!(
                        child.kind(),
                        "class_declaration" | "abstract_class_declaration" | "function_declaration"
                    ) && child
                        .child_by_field_name("name")
                        .and_then(|name| name.utf8_text(content.as_bytes()).ok())
                        == Some(exported)
                    {
                        return false;
                    }
                }
            }
        }
        exported != "default"
            && star_sources
                .iter()
                .any(|source| self.resolve_inner(source, exported, visiting, depth + 1))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "by design: the compatibility API carries explicit selection and rendering context"
    )]
    fn local_instance_matches(
        &mut self,
        module: &Path,
        root: tree_sitter::Node,
        name: &str,
        bytes: &[u8],
        imports: &HashMap<String, (PathBuf, String)>,
        visiting: &mut HashSet<(PathBuf, String)>,
        depth: usize,
    ) -> bool {
        fn find<'a>(
            node: tree_sitter::Node<'a>,
            name: &str,
            bytes: &[u8],
        ) -> Option<tree_sitter::Node<'a>> {
            if name == "default" && node.kind() == "export_statement" {
                if let Some(value) = node
                    .child_by_field_name("value")
                    .filter(|value| value.kind() == "new_expression")
                {
                    return Some(value);
                }
            }
            if node.kind() == "variable_declarator"
                && node
                    .child_by_field_name("name")
                    .and_then(|n| n.utf8_text(bytes).ok())
                    == Some(name)
            {
                return Some(node);
            }
            if !matches!(
                node.kind(),
                "program" | "export_statement" | "lexical_declaration" | "variable_declaration"
            ) {
                return None;
            }
            let mut cursor = node.walk();
            let found = node
                .named_children(&mut cursor)
                .find_map(|child| find(child, name, bytes));
            found
        }
        let Some(binding) = find(root, name, bytes) else {
            return false;
        };
        let mut cursor = binding.walk();
        let annotation = binding
            .named_children(&mut cursor)
            .find(|n| n.kind() == "type_annotation")
            .and_then(|n| n.named_child(0));
        let ty = if binding.kind() == "new_expression" {
            binding
                .child_by_field_name("constructor")
                .and_then(|n| n.utf8_text(bytes).ok())
        } else if let Some(annotation) = annotation {
            // A union or structural type does not establish one receiver class.
            let node = if annotation.kind() == "generic_type" {
                annotation.child_by_field_name("name").unwrap_or(annotation)
            } else {
                annotation
            };
            if !matches!(
                node.kind(),
                "type_identifier" | "nested_type_identifier" | "identifier"
            ) {
                return false;
            }
            node.utf8_text(bytes).ok()
        } else {
            binding
                .child_by_field_name("value")
                .filter(|n| n.kind() == "new_expression")
                .and_then(|n| n.child_by_field_name("constructor"))
                .and_then(|n| n.utf8_text(bytes).ok())
        };
        let Some(ty) = ty else {
            return false;
        };
        self.type_matches_in_module(module, binding, ty, bytes, imports, visiting, depth)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "by design: the compatibility API carries explicit selection and rendering context"
    )]
    fn type_matches_in_module(
        &mut self,
        module: &Path,
        binding: tree_sitter::Node,
        ty: &str,
        bytes: &[u8],
        imports: &HashMap<String, (PathBuf, String)>,
        visiting: &mut HashSet<(PathBuf, String)>,
        depth: usize,
    ) -> bool {
        if depth >= 16 {
            return false;
        }
        if let Some(local) = ts_local_binding(binding, ty, bytes) {
            if !matches!(
                local.kind(),
                "class_declaration" | "abstract_class_declaration" | "class"
            ) {
                return false;
            }
            let name = local
                .child_by_field_name("name")
                .and_then(|n| n.utf8_text(bytes).ok());
            if module == self.target && name == Some(self.owner.as_str()) {
                return true;
            }
            let mut subclasses = Vec::new();
            collect_ts_subclasses(local, bytes, &self.method, &mut subclasses);
            let Some((_, base)) = subclasses
                .iter()
                .find(|(class_name, _)| Some(class_name.as_str()) == name)
            else {
                return false;
            };
            return self.type_matches_in_module(
                module,
                local,
                base,
                bytes,
                imports,
                visiting,
                depth + 1,
            );
        }
        let (base, member) = ty.split_once('.').unwrap_or((ty, ""));
        let Some((imported, symbol)) = imports.get(base) else {
            return false;
        };
        let symbol = if symbol == "*" {
            member.to_string()
        } else if member.is_empty() {
            symbol.clone()
        } else {
            format!("{symbol}.{member}")
        };
        self.resolve_inner(imported, &symbol, visiting, depth + 1)
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "by design: keep the ordered analysis or rendering pipeline together so its state and output contract remain explicit"
)]
fn ts_owner_aliases(
    path: &Path,
    content: &str,
    method: &str,
    resolver: &mut TsExportResolver,
    receivers: &[String],
) -> HashSet<String> {
    let mut aliases = HashSet::new();
    if path == resolver.target {
        aliases.insert(resolver.owner.clone());
    }
    let FileType::Code(lang) = detect_file_type(path) else {
        return aliases;
    };
    let Some(grammar) = crate::lang::outline::outline_language(lang) else {
        return aliases;
    };
    let mut parser = tree_sitter::Parser::new();
    if parser.set_language(&grammar).is_err() {
        return aliases;
    }
    let Some(tree) = parser.parse(content, None) else {
        return aliases;
    };
    let mut cursor = tree.root_node().walk();
    for statement in tree.root_node().named_children(&mut cursor) {
        if statement.kind() != "import_statement" {
            continue;
        }
        let Some(source) = statement.child_by_field_name("source") else {
            continue;
        };
        let Ok(source) = source.utf8_text(content.as_bytes()) else {
            continue;
        };
        let source = source.trim_matches(['\'', '"']);
        let Some(imported_path) = crate::read::imports::resolve_import_source(path, source, lang)
        else {
            continue;
        };
        let Ok(statement_text) = statement.utf8_text(content.as_bytes()) else {
            continue;
        };
        if let (Some(start), Some(end)) = (statement_text.find('{'), statement_text.find('}')) {
            for entry in statement_text[start + 1..end].split(',') {
                let entry = entry
                    .trim()
                    .strip_prefix("type ")
                    .unwrap_or_else(|| entry.trim());
                let mut words = entry.split_whitespace();
                let Some(imported_name) = words.next() else {
                    continue;
                };
                let local_name = if words.next() == Some("as") {
                    words.next().unwrap_or(imported_name)
                } else {
                    imported_name
                };
                if resolver.resolves(&imported_path, imported_name) {
                    aliases.insert(local_name.to_string());
                }
                for receiver in receivers {
                    if let Some(member) = receiver.strip_prefix(&format!("{local_name}.")) {
                        if resolver.resolves(&imported_path, &format!("{imported_name}.{member}")) {
                            aliases.insert(receiver.clone());
                        }
                    }
                }
                let member = format!("{imported_name}.{}", resolver.owner);
                if resolver.resolves(&imported_path, &member) {
                    aliases.insert(format!("{local_name}.{}", resolver.owner));
                }
            }
        }

        let clause = statement_text
            .trim_start()
            .strip_prefix("import")
            .unwrap_or(statement_text)
            .trim_start();
        let clause = clause.strip_prefix("type ").unwrap_or(clause);
        let namespace_clause = if clause.starts_with('*') {
            clause
        } else {
            clause
                .split_once(',')
                .map_or(clause, |(_, rest)| rest.trim_start())
        };
        if let Some(namespace) = namespace_clause.strip_prefix("* as ") {
            if let Some(namespace) = namespace.split_whitespace().next() {
                for receiver in receivers {
                    if let Some(symbol) = receiver.strip_prefix(&format!("{namespace}.")) {
                        if resolver.resolves(&imported_path, symbol) {
                            aliases.insert(receiver.clone());
                        }
                    }
                }
                let owner = resolver.owner.clone();
                if resolver.resolves(&imported_path, &owner) {
                    aliases.insert(format!("{namespace}.{owner}"));
                }
            }
        }
        if let Some(default_name) = clause.split(|c: char| c.is_whitespace() || c == ',').next() {
            if !default_name.is_empty()
                && !matches!(default_name, "{" | "*" | "from")
                && resolver.resolves(&imported_path, "default")
            {
                aliases.insert(default_name.to_string());
            }
        }
    }
    // Add local subclasses only when they inherit this method without overriding it.
    let mut classes = Vec::new();
    collect_ts_subclasses(tree.root_node(), content.as_bytes(), method, &mut classes);
    loop {
        let mut changed = false;
        for (name, base) in &classes {
            if aliases.contains(base) {
                changed |= aliases.insert(name.clone());
            }
        }
        if !changed {
            break;
        }
    }
    aliases
}

fn collect_ts_subclasses(
    node: tree_sitter::Node,
    bytes: &[u8],
    method: &str,
    classes: &mut Vec<(String, String)>,
) {
    if matches!(
        node.kind(),
        "class_declaration" | "abstract_class_declaration" | "class"
    ) {
        let name = node
            .child_by_field_name("name")
            .and_then(|n| n.utf8_text(bytes).ok());
        let mut cursor = node.walk();
        let heritage = node
            .named_children(&mut cursor)
            .find(|n| n.kind() == "class_heritage");
        let base = heritage.and_then(|n| {
            let mut cursor = n.walk();
            let base = n
                .named_children(&mut cursor)
                .find(|n| n.kind() == "extends_clause")
                .and_then(|n| n.utf8_text(bytes).ok())
                .and_then(|s| s.trim().strip_prefix("extends"))
                .map(str::trim)
                .map(|s| {
                    s.split(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '$' | '.')))
                        .next()
                        .unwrap_or("")
                });
            base
        });
        let overrides = node.child_by_field_name("body").is_some_and(|body| {
            let mut cursor = body.walk();
            let overrides = body.named_children(&mut cursor).any(|n| {
                n.child_by_field_name("name")
                    .and_then(|n| n.utf8_text(bytes).ok())
                    == Some(method)
            });
            overrides
        });
        if let (Some(name), Some(base)) = (name, base) {
            if !overrides && !base.is_empty() {
                classes.push((name.to_string(), base.to_string()));
            }
        }
    }
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        collect_ts_subclasses(child, bytes, method, classes);
    }
}

fn ts_receiver_matches(
    caller: &CallerMatch,
    target: &ResolvedTarget,
    aliases: &HashSet<String>,
) -> bool {
    let Some(receiver) = caller.receiver.as_deref() else {
        return false;
    };
    if receiver == "this" {
        return ts_this_matches(caller, target, aliases);
    }
    if let Some(ty) = caller.receiver_type.as_deref() {
        return ts_type_matches(caller, target, aliases, ty, caller.receiver_type_site);
    }
    ts_type_matches(caller, target, aliases, receiver, caller.receiver_site)
}

fn ts_type_matches(
    caller: &CallerMatch,
    target: &ResolvedTarget,
    aliases: &HashSet<String>,
    ty: &str,
    site: Option<usize>,
) -> bool {
    let Some(site) = site else {
        return false;
    };
    let FileType::Code(lang) = detect_file_type(&caller.path) else {
        return false;
    };
    let Some(grammar) = crate::lang::outline::outline_language(lang) else {
        return false;
    };
    let mut parser = tree_sitter::Parser::new();
    if parser.set_language(&grammar).is_err() {
        return false;
    }
    let Some(tree) = parser.parse(caller.content.as_str(), None) else {
        return false;
    };
    let Some(node) = tree.root_node().named_descendant_for_byte_range(site, site) else {
        return false;
    };
    let bytes = caller.content.as_bytes();
    if let Some(class) = ts_local_binding(node, ty, bytes) {
        let canonical = target
            .path
            .canonicalize()
            .unwrap_or_else(|_| target.path.clone());
        return ts_class_matches(class, bytes, caller.path == canonical, target, aliases, 0);
    }
    aliases.contains(ty)
}

fn ts_this_matches(
    caller: &CallerMatch,
    target: &ResolvedTarget,
    aliases: &HashSet<String>,
) -> bool {
    let FileType::Code(lang) = detect_file_type(&caller.path) else {
        return false;
    };
    let Some(grammar) = crate::lang::outline::outline_language(lang) else {
        return false;
    };
    let mut parser = tree_sitter::Parser::new();
    if parser.set_language(&grammar).is_err() {
        return false;
    }
    let Some(tree) = parser.parse(caller.content.as_str(), None) else {
        return false;
    };
    let Some((start, end)) = caller.enclosing_type_range else {
        return false;
    };
    let Some(class) = tree.root_node().named_descendant_for_byte_range(start, end) else {
        return false;
    };
    let canonical_target = target
        .path
        .canonicalize()
        .unwrap_or_else(|_| target.path.clone());
    ts_class_matches(
        class,
        caller.content.as_bytes(),
        caller.path == canonical_target,
        target,
        aliases,
        0,
    )
}

fn ts_class_matches(
    class: tree_sitter::Node,
    bytes: &[u8],
    in_target: bool,
    target: &ResolvedTarget,
    aliases: &HashSet<String>,
    depth: usize,
) -> bool {
    if !matches!(
        class.kind(),
        "class_declaration" | "abstract_class_declaration" | "class"
    ) {
        return false;
    }
    if depth >= 16 {
        return false;
    }
    if in_target
        && (class.start_position().row as u32) < target.start_line
        && target.end_line <= class.end_position().row as u32 + 1
    {
        return true;
    }
    let mut subclasses = Vec::new();
    collect_ts_subclasses(class, bytes, &target.name, &mut subclasses);
    let name = class
        .child_by_field_name("name")
        .and_then(|n| n.utf8_text(bytes).ok());
    let Some((_, base)) = subclasses.iter().find(|(n, _)| Some(n.as_str()) == name) else {
        return false;
    };
    if let Some(local) = ts_local_binding(class, base, bytes) {
        return ts_class_matches(local, bytes, in_target, target, aliases, depth + 1);
    }
    aliases.contains(base)
}

pub(crate) fn ts_local_binding<'a>(
    node: tree_sitter::Node<'a>,
    name: &str,
    bytes: &[u8],
) -> Option<tree_sitter::Node<'a>> {
    fn binding<'a>(
        node: tree_sitter::Node<'a>,
        name: &str,
        bytes: &[u8],
    ) -> Option<tree_sitter::Node<'a>> {
        if matches!(
            node.kind(),
            "class_declaration"
                | "abstract_class_declaration"
                | "class"
                | "function_declaration"
                | "variable_declarator"
        ) && node
            .child_by_field_name("name")
            .and_then(|n| n.utf8_text(bytes).ok())
            == Some(name)
        {
            return Some(node);
        }
        if matches!(
            node.kind(),
            "identifier" | "object_pattern" | "array_pattern" | "assignment_pattern"
        ) && node
            .parent()
            .is_some_and(|n| n.kind() == "formal_parameters")
            && crate::lang::walk::named_descendants(node).any(|n| {
                matches!(
                    n.kind(),
                    "identifier" | "shorthand_property_identifier_pattern"
                ) && n.utf8_text(bytes).ok() == Some(name)
            })
        {
            return Some(node);
        }
        if node.kind() == "variable_declarator" {
            if let Some(pattern) = node.child_by_field_name("name") {
                if matches!(pattern.kind(), "object_pattern" | "array_pattern")
                    && crate::lang::walk::named_descendants(pattern).any(|n| {
                        matches!(
                            n.kind(),
                            "identifier" | "shorthand_property_identifier_pattern"
                        ) && n.utf8_text(bytes).ok() == Some(name)
                    })
                {
                    return Some(node);
                }
            }
        }
        if matches!(node.kind(), "required_parameter" | "optional_parameter") {
            let parameter = node
                .utf8_text(bytes)
                .ok()?
                .split(':')
                .next()?
                .trim()
                .trim_end_matches('?');
            if parameter == name {
                return Some(node);
            }
        }
        if matches!(
            node.kind(),
            "export_statement"
                | "lexical_declaration"
                | "variable_declaration"
                | "formal_parameters"
        ) {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                if let Some(found) = binding(child, name, bytes) {
                    return Some(found);
                }
            }
        }
        None
    }
    let mut ancestor = node.parent();
    while let Some(scope) = ancestor {
        if matches!(
            scope.kind(),
            "program"
                | "statement_block"
                | "function_declaration"
                | "function_expression"
                | "generator_function"
                | "generator_function_declaration"
                | "method_definition"
                | "arrow_function"
        ) {
            let mut cursor = scope.walk();
            for child in scope.named_children(&mut cursor) {
                if let Some(found) = binding(child, name.split('.').next().unwrap_or(name), bytes) {
                    return Some(found);
                }
            }
        }
        ancestor = scope.parent();
    }
    None
}

/// Slice the target's source body out of `content`. Caps at `max_lines` total
/// — when the body is longer, keeps the first 2/3 and last 1/3, separated by
/// an elided-line marker. Returns "" on degenerate ranges or `max_lines == 0`
/// (used by callers that want to suppress the body section entirely).
/// Return either the full body slice (un-degraded) or a degraded preview
/// when the body was already shown in this session AND the file is unchanged.
///
/// Degraded format:
///   <full body line 1>           ← the signature line is part of the body slice
///   <up to BODY_PREVIEW_LINES more lines>
///   // [{N}-line body shown earlier — {path}:{line}]
///
/// Skips degradation when the body is at or below `BODY_DEGRADE_THRESHOLD` —
/// the original is already short, degrading saves no meaningful tokens.
/// Returns the un-degraded body whenever metadata lookup fails, the file's
/// mtime has changed since the recorded expansion, or this is the first time
/// we've seen this target. That's the safe fallback.
fn body_with_dedup(
    target: &ResolvedTarget,
    content: &str,
    session: &crate::session::Session,
    max_body_lines: usize,
) -> String {
    let full = slice_body(content, target.start_line, target.end_line, max_body_lines);
    let line_count = full.lines().count();
    if line_count <= BODY_DEGRADE_THRESHOLD {
        return full;
    }
    let Some(current_mtime) = std::fs::metadata(&target.path)
        .ok()
        .and_then(|md| md.modified().ok())
    else {
        return full;
    };
    if !session.claim_expand(&target.path, target.start_line, current_mtime) {
        return full;
    }
    let mut preview = String::new();
    for line in full.lines().take(BODY_PREVIEW_LINES + 1) {
        preview.push_str(line);
        preview.push('\n');
    }
    let _ = write!(
        preview,
        "// [{line_count}-line body shown earlier — {}:{}]",
        shown::path(&target.path),
        target.start_line
    );
    preview
}

fn slice_body(content: &str, start_line: u32, end_line: u32, max_lines: usize) -> String {
    if start_line == 0 || end_line < start_line || max_lines == 0 {
        return String::new();
    }
    let start_idx = (start_line as usize).saturating_sub(1);
    let end_idx = end_line as usize;
    let lines: Vec<&str> = content
        .lines()
        .skip(start_idx)
        .take(end_idx.saturating_sub(start_idx))
        .collect();
    if lines.is_empty() {
        return String::new();
    }
    if lines.len() <= max_lines {
        return lines.join("\n");
    }
    let head_n = max_lines.saturating_mul(2) / 3;
    let tail_n = max_lines.saturating_sub(head_n);
    let elided = lines.len() - head_n - tail_n;
    let mut out = String::with_capacity(content.len() / 4);
    for line in &lines[..head_n] {
        out.push_str(line);
        out.push('\n');
    }
    let _ = writeln!(
        out,
        "... ({elided} lines elided — use tilth_read for full body)"
    );
    for line in &lines[lines.len() - tail_n..] {
        out.push_str(line);
        out.push('\n');
    }
    out.pop(); // strip trailing newline
    out
}

// ---------------------------------------------------------------------------
// A3: formatting
// ---------------------------------------------------------------------------

/// Render a `GrokResult` as compact markdown — the agent-facing output.
///
/// Sections are skipped when empty. Pre-truncation totals are surfaced in the
/// section heading when capping happened (e.g. `## callers (5 of 23)`).
#[must_use]
#[expect(
    clippy::too_many_lines,
    reason = "by design: keep the ordered analysis or rendering pipeline together so its state and output contract remain explicit"
)]
pub fn format_grok(result: &GrokResult, scope: &Path) -> String {
    let mut out = String::new();
    let target_rel = rel(&result.target.path, scope);

    // Header
    let _ = writeln!(
        out,
        "# grok: {} [{}:{}]",
        result.target.name, target_rel, result.target.start_line
    );

    if result.target.other_def_count > 0 {
        let (suffix, verb) = if result.target.other_def_count == 1 {
            ("", "matches")
        } else {
            ("s", "match")
        };
        let _ = writeln!(
            out,
            "\n> ambiguous: {} other definition{} {} this name — re-run with --scope to narrow",
            result.target.other_def_count, suffix, verb,
        );
    }

    if let Some(note) = &result.target.resolution_note {
        let _ = writeln!(out, "\n> {note}");
    }

    // Signature
    if let Some(sig) = &result.target.signature {
        out.push_str("\n## signature\n");
        out.push_str(sig);
        out.push('\n');
    }

    // Doc (1 line by default — caller can pass full doc if desired)
    if let Some(doc) = &result.target.doc {
        let first = doc.lines().next().unwrap_or("").trim();
        if !first.is_empty() {
            out.push_str("\n## doc\n");
            out.push_str(first);
            out.push('\n');
        }
    }

    // Body — the target's own source. Skipped when empty (degenerate range)
    // or when caps suppressed it.
    if !result.body.is_empty() {
        out.push_str("\n## body\n");
        out.push_str(&result.body);
        if !result.body.ends_with('\n') {
            out.push('\n');
        }
    }

    // Delegate body — rendered immediately after the wrapper's own body
    // when the thin-wrapper predicate fired during assembly.
    if let Some((callee, callee_body)) = &result.delegate_body {
        let callee_rel = rel(&callee.file, scope);
        let _ = writeln!(
            out,
            "\n## delegate body — {}:{}",
            callee_rel, callee.start_line
        );
        out.push_str(callee_body);
        if !callee_body.ends_with('\n') {
            out.push('\n');
        }
    }

    // Callees
    if !result.callees_internal.is_empty() || !result.callees_external.is_empty() {
        let internal_count = result.total_callees_internal;
        let external_count = result.total_callees_external;
        let _ = writeln!(
            out,
            "\n## callees ({internal_count} internal, {external_count} extern)"
        );
        // Group internal callees by file so the agent sees the cross-file
        // dependency structure at a glance. BTreeMap keeps file order stable.
        let mut by_file: std::collections::BTreeMap<&Path, Vec<&ResolvedCallee>> =
            std::collections::BTreeMap::new();
        for c in &result.callees_internal {
            by_file.entry(c.file.as_path()).or_default().push(c);
        }
        for (file, mut callees) in by_file {
            callees.sort_by_key(|c| c.start_line);
            let _ = writeln!(out, "  {}", rel(file, scope));
            for c in callees {
                let sig = c.signature.as_deref().unwrap_or("");
                let _ = writeln!(
                    out,
                    "    {:<20} [{}-{}]   {}",
                    c.name, c.start_line, c.end_line, sig
                );
            }
        }
        for ext in &result.callees_external {
            let _ = writeln!(out, "{ext:<20} extern");
        }
        write_oversized_callee_imports(&mut out, result, scope);
        let shown = result.callees_internal.len() + result.callees_external.len();
        let total = internal_count + external_count;
        if shown < total {
            let _ = writeln!(out, "... and {} more", total - shown);
        }
    }

    // Callers
    if !result.callers.is_empty() {
        let _ = writeln!(
            out,
            "\n## callers ({})",
            count_label(result.callers.len(), result.total_callers)
        );
        // Group callers by file — collapses the common case of multiple
        // call sites in the same file under one header.
        let mut by_file: std::collections::BTreeMap<&Path, Vec<&CallerMatch>> =
            std::collections::BTreeMap::new();
        for m in &result.callers {
            by_file.entry(m.path.as_path()).or_default().push(m);
        }
        for (file, mut callers) in by_file {
            callers.sort_by_key(|m| m.line);
            let _ = writeln!(out, "  {}", rel(file, scope));
            for m in callers {
                let _ = writeln!(out, "    [{}]   in {}()", m.line, m.calling_function);
            }
        }
        if result.callers.len() < result.total_callers {
            let _ = writeln!(
                out,
                "... and {} more",
                result.total_callers - result.callers.len()
            );
        }
    }

    // Siblings
    if !result.siblings.is_empty() {
        let _ = writeln!(out, "\n## siblings ({target_rel})");
        for s in &result.siblings {
            let label = s.signature.as_deref().unwrap_or_else(|| kind_label(s.kind));
            let _ = writeln!(
                out,
                "{:<24} [{}-{}]   {}",
                s.name, s.start_line, s.end_line, label
            );
        }
        if result.siblings.len() < result.total_siblings {
            let _ = writeln!(
                out,
                "... and {} more",
                result.total_siblings - result.siblings.len()
            );
        }
    }

    // Tests
    if !result.tests.is_empty() {
        let _ = writeln!(
            out,
            "\n## tests ({})",
            count_label(result.tests.len(), result.total_tests)
        );
        for t in &result.tests {
            let r = rel(&t.path, scope);
            let _ = writeln!(out, "{:<35} {}:{}", t.test_name, r, t.line);
        }
        if result.tests.len() < result.total_tests {
            let _ = writeln!(
                out,
                "... and {} more",
                result.total_tests - result.tests.len()
            );
        }
    }

    out
}

fn oversized_imports_holding(path: &Path, content: &str, names: &[String]) -> Vec<PathBuf> {
    if names.is_empty() {
        return Vec::new();
    }
    let words: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut paths: Vec<_> = tilth_core::imports::resolve_related_files_with_content(path, content)
        .into_iter()
        .filter(|path| tilth_core::search::callers::oversized_code_holding(path, &words))
        .collect();
    paths.sort();
    paths.dedup();
    paths
}

pub(super) fn write_oversized_callee_imports(out: &mut String, result: &GrokResult, scope: &Path) {
    let limit_kb = tilth_core::source::MAX_FILE_SIZE / 1000;
    for path in &result.oversized_callee_imports {
        let _ = writeln!(
            out,
            "> callees may be defined in {} (over {limit_kb} KB, not parsed)",
            rel(path, scope)
        );
    }
}

fn count_label(shown: usize, total: usize) -> String {
    if shown == total {
        total.to_string()
    } else {
        format!("{shown} of {total}")
    }
}

fn kind_label(kind: OutlineKind) -> &'static str {
    match kind {
        OutlineKind::Function => "fn",
        OutlineKind::Struct => "struct",
        OutlineKind::Class => "class",
        OutlineKind::Enum => "enum",
        OutlineKind::TypeAlias => "type",
        OutlineKind::Interface => "trait",
        OutlineKind::Constant => "const",
        OutlineKind::Variable | OutlineKind::ImmutableVariable => "var",
        _ => "",
    }
}

/// Is `callee` the target's own definition? (Recursive call resolved back to
/// the def we just looked up.) Same file + same start line uniquely identifies
/// the definition — function names alone aren't enough for languages that
/// allow overloading.
fn is_self_definition(
    callee: &ResolvedCallee,
    canonical_target: &Path,
    target: &ResolvedTarget,
) -> bool {
    callee.start_line == target.start_line
        && (callee.file == target.path
            || callee.file == canonical_target
            || callee
                .file
                .canonicalize()
                .is_ok_and(|path| path == canonical_target))
}

/// Is this caller match a recursive call from inside the target's own body?
/// Both the call site and the enclosing function must match the target.
fn is_recursive_call_site(
    m: &CallerMatch,
    canonical_target: &Path,
    target: &ResolvedTarget,
) -> bool {
    m.path == canonical_target
        && m.line >= target.start_line
        && m.line <= target.end_line
        && (m.calling_function == target.name
            || (split_qualified(&m.calling_function) == target.name
                && m.caller_range.is_some_and(|(start, end)| {
                    start >= target.start_line && end == target.end_line
                })))
}

/// Collect siblings of the target: peer methods if the target is a method,
/// otherwise peer top-level definitions in the same file.
///
/// Skips imports/exports (noise) and the target itself. Sorted by:
/// functions/methods first, then alphabetical.
fn collect_siblings(entries: &[OutlineEntry], target: &ResolvedTarget) -> Vec<SiblingEntry> {
    let parent = entries.iter().find(|e| {
        e.children
            .iter()
            .any(|c| c.start_line == target.start_line && c.name == target.name)
    });

    let candidates: Vec<&OutlineEntry> =
        parent.map_or_else(|| entries.iter().collect(), |p| p.children.iter().collect());

    let mut out: Vec<SiblingEntry> = candidates
        .into_iter()
        .filter(|e| !matches!(e.kind, OutlineKind::Import | OutlineKind::Export))
        .filter(|e| !(e.start_line == target.start_line && e.name == target.name))
        .map(|e| SiblingEntry {
            name: e.name.clone(),
            kind: e.kind,
            start_line: e.start_line,
            end_line: e.end_line,
            signature: e.signature.clone(),
        })
        .collect();

    out.sort_by(|a, b| {
        let a_fn = matches!(a.kind, OutlineKind::Function);
        let b_fn = matches!(b.kind, OutlineKind::Function);
        b_fn.cmp(&a_fn).then_with(|| a.name.cmp(&b.name))
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const ABSTRACT_CLASS_REPRO: &str = "export abstract class Abs {\n    public a(): number {\n        return 1;\n    }\n\n    private b(): number {\n        return this.a() + 1;\n    }\n}\n";

    #[test]
    fn abstract_class_methods_resolve_by_name_and_line() {
        for extension in ["ts", "tsx"] {
            for prefix in [
                "export abstract class",
                "abstract class",
                "export default abstract class",
            ] {
                let tmp = tempfile::tempdir().unwrap();
                let source = ABSTRACT_CLASS_REPRO.replace("export abstract class", prefix);
                let file = format!("abs.{extension}");
                write_fixture(tmp.path(), &file, &source);
                for (method, start, end) in [("a", 2, 4), ("b", 6, 8)] {
                    for spec in [
                        method.to_string(),
                        format!("Abs.{method}"),
                        format!("Abs::{method}"),
                        format!("{file}:{start}"),
                        format!("{file}:{}", start + 1),
                    ] {
                        let (target, _, _) = resolve_with_source(&spec, tmp.path()).unwrap();
                        assert_eq!(target.name, method, "{prefix}, {spec}");
                        assert_eq!(target.kind, OutlineKind::Function);
                        assert_eq!((target.start_line, target.end_line), (start, end));
                    }
                }
                let (class, _, _) = resolve_with_source("Abs", tmp.path()).unwrap();
                assert_eq!(class.name, "Abs");
                assert_eq!(class.kind, OutlineKind::Class);
                assert_eq!(class.other_def_count, 0);
            }
        }
    }

    #[test]
    fn abstract_method_signatures_resolve_as_members() {
        for extension in ["ts", "tsx"] {
            let tmp = tempfile::tempdir().unwrap();
            let file = format!("contract.{extension}");
            write_fixture(
                tmp.path(),
                &file,
                "export abstract class Contract {\n abstract compute(): number;\n}\n",
            );
            for spec in [
                "compute".to_string(),
                "Contract.compute".to_string(),
                format!("{file}:2"),
            ] {
                let (target, _, _) = resolve_with_source(&spec, tmp.path()).unwrap();
                assert_eq!(target.name, "compute");
                assert_eq!(target.kind, OutlineKind::Function);
                assert_eq!((target.start_line, target.end_line), (2, 2));
                assert!(target
                    .signature
                    .as_deref()
                    .unwrap()
                    .contains("compute(): number"));
            }
        }
    }

    #[test]
    fn qualified_methods_match_the_owner_before_search_caps() {
        let tmp = tempfile::tempdir().unwrap();
        let abs = write_fixture(tmp.path(), "abs.ts", ABSTRACT_CLASS_REPRO);
        let plain = write_fixture(
            tmp.path(),
            "plain.ts",
            &ABSTRACT_CLASS_REPRO.replace("abstract class Abs", "class Plain"),
        );
        // More unrelated definitions than the ordinary search's display and walk caps.
        let mut decoys = String::new();
        for i in 0..80 {
            writeln!(decoys, "export class Decoy{i} {{ a() {{}} b() {{}} }}").unwrap();
        }
        write_fixture(tmp.path(), "decoys.ts", &decoys);
        for (owner, path) in [("Abs", abs), ("Plain", plain)] {
            for (method, line) in [("a", 2), ("b", 6)] {
                let (target, _, _) =
                    resolve_with_source(&format!("{owner}.{method}"), tmp.path()).unwrap();
                assert_eq!(target.path, path);
                assert_eq!(target.name, method);
                assert_eq!(target.start_line, line);
                assert_eq!(target.other_def_count, 0);
            }
        }
        for spec in ["Missing.b", "Abs.missing", "Decoy.b"] {
            assert!(
                matches!(
                    resolve_with_source(spec, tmp.path()),
                    Err(TilthError::NotFound { .. })
                ),
                "{spec}"
            );
        }
    }

    #[test]
    fn qualified_rust_methods_match_the_impl_owner() {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(tmp.path(), "types.rs", "struct First;\nstruct Second;\nimpl First { fn same(&self) {} }\nimpl Second { fn same(&self) {} }\nfn same() {}\n");
        write_fixture(
            tmp.path(),
            "generic.rs",
            "struct Generic<T>(T);\nimpl<T> Generic<T> { fn same(&self) {} }\n",
        );
        for (owner, line) in [("First", 3), ("Second", 4), ("Generic", 2)] {
            let (target, _, _) =
                resolve_with_source(&format!("{owner}::same"), tmp.path()).unwrap();
            assert_eq!(target.name, "same");
            assert_eq!(target.start_line, line);
            assert_eq!(target.other_def_count, 0);
        }
        assert!(matches!(
            resolve_with_source("Missing::same", tmp.path()),
            Err(TilthError::NotFound { .. })
        ));
    }

    #[test]
    fn qualified_go_methods_match_value_pointer_and_generic_receivers() {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(tmp.path(), "types.go", "package example\ntype First struct{}\ntype Second struct{}\ntype Generic[T any] struct{}\nfunc (f First) Same() {}\nfunc (s *Second) Same() {}\nfunc (g *Generic[T]) Same() {}\nfunc Same() {}\n");
        for (owner, line) in [("First", 5), ("Second", 6), ("Generic", 7)] {
            let (target, _, _) = resolve_with_source(&format!("{owner}.Same"), tmp.path()).unwrap();
            assert_eq!(target.name, "Same");
            assert_eq!(target.start_line, line);
            assert_eq!(target.other_def_count, 0);
        }
        assert!(matches!(
            resolve_with_source("Missing.Same", tmp.path()),
            Err(TilthError::NotFound { .. })
        ));
    }

    #[test]
    fn qualified_methods_resolve_below_the_outline_depth_limit() {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(
            tmp.path(),
            "module.rs",
            "mod inner {\n struct Thing;\n impl Thing {\n  fn ping(&self) {}\n }\n}\n",
        );
        let (target, _, _) = resolve_with_source("Thing::ping", tmp.path()).unwrap();
        assert_eq!(target.name, "ping");
        assert_eq!((target.start_line, target.end_line), (4, 4));
        assert_eq!(target.other_def_count, 0);
        assert!(target.signature.as_deref().unwrap().contains("fn ping"));
        write_fixture(
            tmp.path(),
            "nested.ts",
            "class Outer { method() { class Inner { ping() { return 7; } } } }\n",
        );
        let (target, _, _) = resolve_with_source("Inner.ping", tmp.path()).unwrap();
        assert_eq!(target.name, "ping");
        assert!(target.signature.as_deref().unwrap().contains("ping()"));
        assert!(matches!(
            resolve_with_source("Outer.ping", tmp.path()),
            Err(TilthError::NotFound { .. })
        ));
    }

    #[test]
    fn qualified_methods_preserve_same_line_declaration_identity() {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(
            tmp.path(),
            "same.ts",
            "class First { foo() { return 1; } } class Second { foo() { return 2; } }\n",
        );
        for owner in ["First", "Second"] {
            let (target, _, _) = resolve_with_source(&format!("{owner}.foo"), tmp.path()).unwrap();
            assert_eq!(target.name, "foo");
            assert_eq!(target.other_def_count, 0);
        }
        write_fixture(tmp.path(), "same.go", "package example\ntype First struct{}\ntype Second struct{}\nfunc (f First) Same() {}; func (s Second) Same() {}\n");
        for (owner, signature) in [
            ("First", "func (f First) Same()"),
            ("Second", "func (s Second) Same()"),
        ] {
            let (target, _, _) = resolve_with_source(&format!("{owner}.Same"), tmp.path()).unwrap();
            assert_eq!(target.name, "Same");
            assert_eq!(target.other_def_count, 0);
            assert!(
                target.signature.as_deref().unwrap().contains(signature),
                "{target:?}"
            );
        }
    }

    #[test]
    fn qualified_elixir_functions_use_module_aliases_and_definition_names() {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(tmp.path(), "modules.ex", "defmodule Example do\n def foo(x), do: x\nend\ndefmodule Other do\n def foo(x), do: x + 1\nend\ndefmodule Named.Owner do\n def foo(x), do: x + 2\nend\n");
        for (owner, line) in [("Example", 2), ("Other", 5), ("Named.Owner", 8)] {
            let (target, _, _) = resolve_with_source(&format!("{owner}.foo"), tmp.path()).unwrap();
            assert_eq!(target.name, "foo");
            assert_eq!((target.start_line, target.end_line), (line, line));
            assert_eq!(target.other_def_count, 0);
            assert!(target.signature.as_deref().unwrap().contains("def foo(x)"));
        }
        assert!(matches!(
            resolve_with_source("Wrong.Owner.foo", tmp.path()),
            Err(TilthError::NotFound { .. })
        ));
    }

    #[test]
    fn grok_abstract_method_keeps_body_callees_and_callers() {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(tmp.path(), "abs.ts", ABSTRACT_CLASS_REPRO);
        write_fixture(tmp.path(), "consumer.ts", "import { Abs } from './abs';\nfunction use(value: Abs) { return value.a(); }\nclass Child extends Abs { relay() { return this.a(); } }\n");
        let result = grok(
            "Abs.a",
            tmp.path(),
            &BloomFilterCache::default(),
            &crate::session::Session::default(),
            GrokCaps::default(),
        )
        .unwrap();
        assert_eq!(result.target.name, "a");
        assert!(result.body.contains("return 1"));
        assert!(!result.body.contains("private b"));
        assert_eq!(result.total_callers, 3);
        for name in ["b", "use", "Child.relay"] {
            assert!(
                result
                    .callers
                    .iter()
                    .any(|caller| caller.calling_function == name),
                "missing {name}: {:?}",
                result.callers
            );
        }
        let result = grok(
            "Abs.b",
            tmp.path(),
            &BloomFilterCache::default(),
            &crate::session::Session::default(),
            GrokCaps::default(),
        )
        .unwrap();
        assert_eq!(result.target.name, "b");
        assert!(result.body.contains("this.a()"));
        assert!(result
            .callees_internal
            .iter()
            .any(|callee| callee.name == "a"));
    }

    #[test]
    fn grok_reports_enclosing_symbol_fallbacks() {
        let tmp = tempfile::tempdir().unwrap();
        let path = write_fixture(
            tmp.path(),
            "nested.ts",
            "class Container {\n method() {\n  function nested() {}\n }\n}\n",
        );
        let (target, _, _) = enrich_from_outline(path, 3, "nested".to_string(), 0).unwrap();
        assert_eq!(target.name, "method");
        assert!(target
            .resolution_note
            .as_deref()
            .unwrap()
            .contains("enclosing"));
        write_fixture(tmp.path(), "abs.ts", ABSTRACT_CLASS_REPRO);
        let result = grok(
            "abs.ts:5",
            tmp.path(),
            &BloomFilterCache::default(),
            &crate::session::Session::default(),
            GrokCaps::default(),
        )
        .unwrap();
        assert_eq!(result.target.name, "Abs");
        let output = format_grok(&result, tmp.path());
        assert!(
            output.contains("enclosing") && output.contains("line 5"),
            "{output}"
        );
    }

    #[test]
    fn target_root_fallback_preserves_scope_precedence_and_absolute_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let scope = root.join("nested");
        fs::create_dir(&scope).unwrap();
        write_fixture(root, "target.rs", "fn root_target() {}\n");
        write_fixture(&scope, "target.rs", "fn scoped_target() {}\n");
        let resolve = |spec: &str, root: Option<&Path>| {
            resolve_with_source_at_root(spec, &scope, root).unwrap().0
        };
        assert_eq!(resolve("target.rs:1", Some(root)).name, "scoped_target");
        assert_eq!(resolve("target.rs:1", None).name, "scoped_target");
        assert_eq!(resolve("scoped_target", Some(root)).name, "scoped_target");
        let absolute = format!("{}:1", root.join("target.rs").to_string_lossy());
        assert_eq!(resolve(&absolute, Some(root)).name, "root_target");
        let invalid =
            resolve_with_source_at_root("target.rs:1", &scope, Some(Path::new("relative")))
                .unwrap_err();
        assert!(
            invalid.to_string().contains("absolute checkout"),
            "{invalid}"
        );
        let missing = resolve_with_source_at_root("missing.rs:1", &scope, Some(root)).unwrap_err();
        assert!(
            missing
                .to_string()
                .contains(&tilth_core::shown::path(&root.join("missing.rs")).to_string()),
            "{missing}"
        );
    }

    #[test]
    fn named_class_resolution_keeps_same_named_equal_range_constructor_separate() {
        let tmp = tempfile::tempdir().unwrap();
        for source in [
            "class Example { public Example() {} }\n",
            "class Example { public Example() {\n work();\n} }\n",
        ] {
            write_fixture(tmp.path(), "example.cs", source);
            let (target, _, _) = resolve_with_source("Example", tmp.path()).unwrap();
            assert_eq!(target.name, "Example");
            assert_eq!(target.kind, OutlineKind::Class);
            assert!(target.signature.is_none());
        }
    }

    #[test]
    fn grok_method_decorator_lookup_excludes_decorator_calls_and_body() {
        let tmp = tempfile::tempdir().unwrap();
        let path = write_fixture(tmp.path(), "service.ts", "function Wrap(value: unknown) {}\nfunction makeDependency() {}\nfunction realWork() {}\nclass Service {\n @Wrap(makeDependency())\n method() { realWork(); }\n}\n");
        let result = grok(
            &format!("{}:5", path.to_string_lossy()),
            tmp.path(),
            &BloomFilterCache::default(),
            &crate::session::Session::default(),
            GrokCaps::default(),
        )
        .unwrap();
        assert_eq!(result.target.name, "method");
        assert_eq!(result.target.start_line, 6);
        assert!(result.body.contains("realWork"));
        assert!(!result.body.contains("Wrap"));
        assert_eq!(
            result
                .callees_internal
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            ["realWork"]
        );
        assert!(
            result.callees_external.is_empty(),
            "{:?}",
            result.callees_external
        );
    }

    #[test]
    fn ts_method_decorator_lines_resolve_to_the_method() {
        let tmp = tempfile::tempdir().unwrap();
        let path = write_fixture(tmp.path(), "service.ts", "@Injectable()\nexport class Service {\n  @First()\n  @Second({\n    name: 'method'\n  })\n  method() { return 1; }\n  next() {}\n}\n");
        for line in 3..=7 {
            let (target, _, _) = resolve_by_path_line(&path, line).unwrap();
            assert_eq!(target.name, "method", "line {line}");
            assert_eq!(target.kind, OutlineKind::Function);
            assert_eq!(target.start_line, 7);
            assert_eq!(target.end_line, 7);
        }
        let (class, _, _) = resolve_by_path_line(&path, 1).unwrap();
        assert_eq!(class.name, "Service");
        assert_eq!(class.kind, OutlineKind::Class);
        let (next, _, _) = resolve_by_path_line(&path, 8).unwrap();
        assert_eq!(next.name, "next");
    }

    #[test]
    fn decorated_ts_class_is_one_definition() {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(
            tmp.path(),
            "service.ts",
            "@Injectable()\nexport class Service { method() {} }\n",
        );
        let result = search_symbol_raw("Service", tmp.path(), None, false).unwrap();
        let definitions: Vec<_> = result
            .matches
            .iter()
            .filter(|m| m.is_definition && m.def_weight > 30)
            .collect();
        assert_eq!(definitions.len(), 1, "{definitions:?}");
        let (target, _, _) = resolve_with_source("Service", tmp.path()).unwrap();
        assert_eq!(target.other_def_count, 0);
    }

    #[test]
    fn decorated_class_variants_preserve_underlying_export_definitions() {
        for extension in ["ts", "tsx", "js"] {
            for source in [
                "@First()\n@Second()\nexport class Service { method() {} }\n",
                "@First()\nexport default class Service { method() {} }\n",
                "@First()\nclass Service { method() {} }\n",
            ] {
                let tmp = tempfile::tempdir().unwrap();
                write_fixture(tmp.path(), &format!("service.{extension}"), source);
                let result = search_symbol_raw("Service", tmp.path(), None, false).unwrap();
                assert_eq!(
                    result
                        .matches
                        .iter()
                        .filter(|m| m.is_definition && m.def_weight > 30)
                        .count(),
                    1,
                    "{extension}: {source}\n{result:?}"
                );
                let (target, _, _) = resolve_with_source("Service", tmp.path()).unwrap();
                assert_eq!(target.name, "Service");
                assert_eq!(target.kind, OutlineKind::Class);
                assert_eq!(target.other_def_count, 0);
                let path = tmp.path().join(format!("service.{extension}"));
                let (from_decorator, _, _) = resolve_by_path_line(&path, 1).unwrap();
                assert_eq!(from_decorator.name, "Service", "{extension}: {source}");
                assert_eq!(from_decorator.kind, OutlineKind::Class);
            }
        }
    }

    #[test]
    fn method_decorator_comments_do_not_capture_the_next_method() {
        for extension in ["ts", "tsx", "js"] {
            let tmp = tempfile::tempdir().unwrap();
            let path = write_fixture(tmp.path(), &format!("service.{extension}"), "class Service {\n @First()\n // comment between decorator and method\n @Second()\n /* method doc */\n method() {}\n next() {}\n}\n");
            for line in 2..=6 {
                let (target, _, _) = resolve_by_path_line(&path, line).unwrap();
                assert_eq!(target.name, "method", "{extension}, line {line}");
            }
            let (next, _, _) = resolve_by_path_line(&path, 7).unwrap();
            assert_eq!(next.name, "next");
            assert_eq!(next.start_line, 7);
        }
    }

    #[test]
    fn non_ts_grok_includes_oversized_caller_files() {
        let tmp = tempfile::tempdir().unwrap();
        let target = write_fixture(tmp.path(), "target.rs", "pub fn target() {}\n");
        write_fixture(
            tmp.path(),
            "large.rs",
            &format!(
                "/* {} */\nfn caller() {{ target(); }}\n",
                "x".repeat(510_000)
            ),
        );
        for caps in [GrokCaps::default(), GrokCaps::full()] {
            let result = grok(
                &format!("{}:1", target.to_string_lossy()),
                tmp.path(),
                &BloomFilterCache::default(),
                &crate::session::Session::default(),
                caps,
            )
            .unwrap();
            assert_eq!(result.total_callers, 1);
            assert_eq!(result.callers.len(), 1);
            assert!(result.callers[0].path.ends_with("large.rs"));
        }
    }

    #[test]
    fn non_ts_callers_are_collected_before_filtering_and_display_caps() {
        let tmp = tempfile::tempdir().unwrap();
        let mut source = String::from("pub fn target() {\n");
        for _ in 0..80 {
            source.push_str("target();\n");
        }
        source.push_str("}\n");
        let target = write_fixture(tmp.path(), "target.rs", &source);
        for i in 0..75 {
            write_fixture(
                tmp.path(),
                &format!("caller{i:02}.rs"),
                "fn caller() { target(); }\n",
            );
        }
        for i in 0..65 {
            write_fixture(
                tmp.path(),
                &format!("case{i:02}_test.rs"),
                "#[test]\nfn test_target() { target(); }\n",
            );
        }
        let spec = format!("{}:1", target.to_string_lossy());
        for caps in [GrokCaps::default(), GrokCaps::full()] {
            let result = grok(
                &spec,
                tmp.path(),
                &BloomFilterCache::default(),
                &crate::session::Session::default(),
                caps,
            )
            .unwrap();
            assert_eq!(result.total_callers, 75);
            assert_eq!(result.total_tests, 65);
            assert_eq!(result.callers.len(), caps.max_callers);
            assert_eq!(result.tests.len(), caps.max_tests);
            for (i, caller) in result.callers.iter().enumerate() {
                assert!(caller.path.ends_with(format!("caller{i:02}.rs")));
            }
            for (i, test) in result.tests.iter().enumerate() {
                assert!(test.path.ends_with(format!("case{i:02}_test.rs")));
            }
        }
    }

    fn make_entry(kind: OutlineKind, name: &str, start: u32, end: u32) -> OutlineEntry {
        OutlineEntry {
            local_name: None,
            kind,
            name: name.to_string(),
            start_line: start,
            end_line: end,
            signature: None,
            signature_end: None,
            children: Vec::new(),
            doc: None,
        }
    }

    // -- parse_target_spec -----------------------------------------------

    #[test]
    fn parse_spec_bare_symbol() {
        assert_eq!(
            parse_target_spec("parse_unified_diff"),
            TargetSpec::Symbol("parse_unified_diff".to_string())
        );
    }

    #[test]
    fn parse_spec_path_line() {
        assert_eq!(
            parse_target_spec("src/diff/parse.rs:7"),
            TargetSpec::PathLine {
                path: PathBuf::from("src/diff/parse.rs"),
                line: 7,
            }
        );
    }

    #[test]
    fn parse_spec_type_path_is_symbol() {
        // `Box::new` must not parse as path:line — the right side isn't numeric.
        assert_eq!(
            parse_target_spec("Box::new"),
            TargetSpec::Symbol("Box::new".to_string())
        );
    }

    #[test]
    fn parse_spec_numeric_suffix_without_path_separator_is_symbol() {
        // `Foo:42` with no slash or dot in the left side is treated as a symbol —
        // it's almost certainly a method call or unusual name, not a path.
        assert_eq!(
            parse_target_spec("Foo:42"),
            TargetSpec::Symbol("Foo:42".to_string())
        );
    }

    #[test]
    fn parse_spec_trailing_colon_no_digits_is_symbol() {
        assert_eq!(
            parse_target_spec("foo:"),
            TargetSpec::Symbol("foo:".to_string())
        );
    }

    #[test]
    fn parse_spec_dotted_path_line() {
        // No directory but contains `.` — still a path:line.
        assert_eq!(
            parse_target_spec("parse.rs:99"),
            TargetSpec::PathLine {
                path: PathBuf::from("parse.rs"),
                line: 99,
            }
        );
    }

    // -- split_qualified ---------------------------------------------------

    #[test]
    fn split_qualified_double_colon() {
        assert_eq!(split_qualified("Type::method"), "method");
    }

    #[test]
    fn split_qualified_dot() {
        assert_eq!(split_qualified("Type.method"), "method");
    }

    #[test]
    fn split_qualified_multi_segment_double_colon() {
        // Only the trailing segment matters — the retry is bounded to one hop.
        assert_eq!(split_qualified("a::b::method"), "method");
    }

    /// grok lists the callers of a name spelled with a trailing `!` or a
    /// non-ASCII letter, which the callers pre-filter once dropped (#375).
    #[test]
    fn grok_lists_the_callers_of_a_bang_or_non_ascii_name() {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(
            tmp.path(),
            "order.rb",
            "class Order\n  def persist!\n    true\n  end\nend\n\norder.persist!\n",
        );
        write_fixture(
            tmp.path(),
            "uni.py",
            "def größe():\n    return 1\n\ndef main():\n    return größe()\n",
        );
        for (spec, line) in [("persist!", 7), ("größe", 5)] {
            let bloom = BloomFilterCache::default();
            let session = crate::session::Session::default();
            let result = grok(spec, tmp.path(), &bloom, &session, GrokCaps::default())
                .unwrap_or_else(|e| panic!("{spec}: {e}"));
            let lines: Vec<u32> = result.callers.iter().map(|m| m.line).collect();
            assert_eq!(lines, [line], "{spec}");
        }
    }

    /// grok and search mark an expanded definition in the session under one
    /// line, so each shows the other's body as shown earlier. A definition
    /// whose annotations, decorators or return type sit above its name line
    /// was marked under two lines and inlined twice.
    #[test]
    fn split_qualified_no_separator_is_identity() {
        assert_eq!(split_qualified("method"), "method");
    }

    #[test]
    fn split_qualified_trailing_separator_yields_empty() {
        // `rfind` matches the last char in the string; the caller (`resolve_by_name`)
        // guards on `!bare.is_empty()` so this never triggers a second lookup.
        assert_eq!(split_qualified("Type::"), "");
        assert_eq!(split_qualified("Type."), "");
    }

    #[test]
    fn split_qualified_mixed_separators_uses_rightmost() {
        // `rfind` scans for either separator and takes the last match overall,
        // not the last match of a single separator kind.
        assert_eq!(split_qualified("a.b::method"), "method");
        assert_eq!(split_qualified("a::b.method"), "method");
    }

    #[test]
    fn split_qualified_non_ascii_byte_boundary_safe() {
        // The separator search is byte-based (`rfind` over `[':', '.']`, both
        // single-byte ASCII), so slicing at `idx + 1` always lands on a UTF-8
        // char boundary even when the segments themselves are multi-byte.
        assert_eq!(split_qualified("café::méthode"), "méthode");
        assert_eq!(split_qualified("类型.方法"), "方法");
        // No separator at all — identity, and no panic on multi-byte input.
        assert_eq!(split_qualified("メソッド"), "メソッド");
    }

    // -- find_entry_at_line ----------------------------------------------

    #[test]
    fn line_lookup_finds_top_level_entry() {
        let entries = vec![
            make_entry(OutlineKind::Function, "foo", 10, 20),
            make_entry(OutlineKind::Function, "bar", 30, 40),
        ];
        let hit = find_entry_at_line(&entries, 15).expect("expected entry at line 15");
        assert_eq!(hit.name, "foo");
    }

    #[test]
    fn line_lookup_prefers_deepest_match() {
        let mut class = make_entry(OutlineKind::Class, "MyClass", 1, 50);
        class
            .children
            .push(make_entry(OutlineKind::Function, "method", 10, 25));
        let entries = vec![class];
        let hit = find_entry_at_line(&entries, 12).expect("expected method match");
        assert_eq!(hit.name, "method", "should pick child over parent");
    }

    #[test]
    fn line_lookup_returns_parent_when_no_child_match() {
        let mut class = make_entry(OutlineKind::Class, "MyClass", 1, 50);
        class
            .children
            .push(make_entry(OutlineKind::Function, "method", 10, 25));
        let entries = vec![class];
        let hit = find_entry_at_line(&entries, 30).expect("expected class match");
        assert_eq!(hit.name, "MyClass");
    }

    #[test]
    fn line_lookup_miss_returns_none() {
        let entries = vec![make_entry(OutlineKind::Function, "foo", 10, 20)];
        assert!(find_entry_at_line(&entries, 100).is_none());
    }

    // -- find_by_start_line ----------------------------------------------

    #[test]
    fn start_line_lookup_matches_exact_start() {
        let mut class = make_entry(OutlineKind::Class, "Outer", 1, 50);
        class
            .children
            .push(make_entry(OutlineKind::Function, "inner", 10, 25));
        let entries = vec![class];
        let hit = find_by_start_line(&entries, 10).expect("expected inner");
        assert_eq!(hit.name, "inner");
    }

    #[test]
    fn start_line_lookup_no_match_returns_none() {
        let entries = vec![make_entry(OutlineKind::Function, "foo", 10, 20)];
        assert!(find_by_start_line(&entries, 11).is_none());
    }

    // -- resolve_by_path_line — integration via tempdir ------------------

    fn write_fixture(dir: &Path, rel: &str, body: &str) -> PathBuf {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut f = fs::File::create(&path).unwrap();
        f.write_all(body.as_bytes()).unwrap();
        path
    }

    #[test]
    fn grok_ts_barrel_and_inheritance_regressions() {
        for (barrel, client, expected) in [
            ("import { Service } from './service'; export { Service };", "import { Service } from './index'; new Service().create();", true),
            ("import { Service } from './service'; export default Service;", "import Service from './index'; new Service().create();", true),
            ("export * from './service'; export class Service { create() {} }", "import { Service } from './index'; new Service().create();", false),
            ("export * as svc from './service';", "import { svc } from './index'; new svc.Service().create();", true),
            ("import * as svc from './service'; export { svc };", "import { svc } from './index'; new svc.Service().create();", true),
            ("export { Service } from './service';", "import { Service as S } from './index'; class Sub extends S { run() { this.create(); } }", true),
            ("export { Service } from './service';", "import { Service as S } from './index'; class Sub extends S { create() {} run() { this.create(); } }", false),
            ("export { Service } from './service';", "import { Service as S } from './index'; class Sub extends S {} class Leaf extends Sub { run() { this.create(); } }", true),
            ("export { Service } from './service';", "import { Service } from './index'; function f() { class Service { create() {} run() { this.create(); } } new Service().run(); }", false),
            ("export { Service } from './service';", "import { Service } from './index'; function f() { class Service { create() {} } class Sub extends Service { run() { this.create(); } } }", false),
            ("export { Service } from './service';", "import { Service } from './index'; function f() { class Service { create() {} } const s = new Service(); s.create(); }", false),
            ("export { Service } from './service';", "import { Service } from './index'; function f() { class Service { static create() {} } Service.create(); }", false),
            ("export { Service } from './service';", "import { Service } from './index'; function f(Service: any) { const s = new Service(); s.create(); }", false),
            ("export { Service } from './service';", "import { Service } from './index'; function f() { const Service = Other; const s = new Service(); s.create(); }", false),
            ("export { Service } from './service';", "import { Service } from './index'; const s = new Service(); function f() { class Service {} s.create(); }", true),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let target = write_fixture(tmp.path(), "service.ts", "export class Service {\n create() {}\n}\n");
            write_fixture(tmp.path(), "index.ts", barrel);
            write_fixture(tmp.path(), "client.ts", client);
            let result = grok(
                &format!("{}:2", target.to_string_lossy()), tmp.path(),
                &BloomFilterCache::default(), &crate::session::Session::default(),
                GrokCaps::default(),
            ).unwrap();
            assert_eq!(result.callers.iter().any(|c| c.path.ends_with("client.ts")), expected, "{barrel}\n{client}");
        }
    }

    #[test]
    fn grok_ts_imported_singleton_callers() {
        for (singleton, barrel, client, expected) in [
            ("export const svc: Service = createLazyProxy(factory);", "export { svc } from './singleton';", "import { svc } from './index'; svc.create();", true),
            ("export const svc = new Service();", "export { svc as renamed } from './singleton';", "import { renamed as svc } from './index'; svc.create();", true),
            ("const svc: Service = createLazyProxy(factory); export { svc };", "export * from './singleton';", "import { svc } from './index'; svc.create();", true),
            ("const svc = new Service(); export default svc;", "export { default } from './singleton';", "import svc from './index'; svc.create();", true),
            ("export const svc: Service = createLazyProxy(factory);", "export * from './singleton';", "import * as api from './index'; api.svc.create();", true),
            ("export const svc: Service = createLazyProxy(factory);", "export * as api from './singleton';", "import { api } from './index'; api.svc.create();", true),
            ("export default new Service();", "export { default } from './singleton';", "import svc from './index'; svc.create();", true),
            ("class Specialized extends Service {} export const svc = new Specialized();", "export { svc } from './singleton';", "import { svc } from './index'; svc.create();", true),
            ("class Specialized extends Service { create() {} } export const svc = new Specialized();", "export { svc } from './singleton';", "import { svc } from './index'; svc.create();", false),
            ("class Specialized extends Service {} class Leaf extends Specialized {} export default new Leaf();", "export { default } from './singleton';", "import svc from './index'; svc.create();", true),
            ("class Specialized extends Service { create() {} } class Leaf extends Specialized {} export default new Leaf();", "export { default } from './singleton';", "import svc from './index'; svc.create();", false),
            ("class Specialized extends Other {} export const svc = new Specialized();", "export { svc } from './singleton';", "import { svc } from './index'; svc.create();", false),
            ("import type { Service as S } from './service'; export const svc: S = factory();", "export { svc } from './singleton';", "import { svc } from './index'; svc.create();", true),
            ("import * as types from './service'; export const svc: types.Service = factory();", "export { svc } from './singleton';", "import { svc } from './index'; svc.create();", true),
            ("export const svc: Service = createLazyProxy(factory);", "export { svc } from './singleton';", "import { svc } from './index'; function f(svc: Other) { svc.create(); }", false),
            ("export const svc: Service = createLazyProxy(factory);", "export { svc } from './singleton';", "import { svc } from './index'; function f() { const svc = new Other(); svc.create(); }", false),
            ("export const svc = new Other();", "export { svc } from './singleton';", "import { svc } from './index'; svc.create();", false),
            ("export const svc: Other = createLazyProxy(factory);", "export { svc } from './singleton';", "import { svc } from './index'; svc.create();", false),
            ("export const svc: Service | Other = factory();", "export { svc } from './singleton';", "import { svc } from './index'; svc.create();", false),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let target = write_fixture(tmp.path(), "service.ts", "export class Service {\n create() {}\n}\n");
            write_fixture(tmp.path(), "singleton.ts", &format!("import {{ Service }} from './service'; class Other {{ create() {{}} }}\n{singleton}"));
            write_fixture(tmp.path(), "index.ts", barrel);
            write_fixture(tmp.path(), "client.ts", &format!("class Other {{ create() {{}} }}\n{client}"));
            let result = grok(&format!("{}:2", target.to_string_lossy()), tmp.path(), &BloomFilterCache::default(), &crate::session::Session::default(), GrokCaps::default()).unwrap();
            assert_eq!(result.callers.iter().any(|c| c.path.ends_with("client.ts")), expected, "{singleton}\n{barrel}\n{client}");
        }
    }

    #[test]
    fn grok_ts_singleton_in_target_module_keeps_all_callers() {
        let tmp = tempfile::tempdir().unwrap();
        let target = write_fixture(
            tmp.path(),
            "service.ts",
            "export class Service {\n create() {}\n}\nexport const svc: Service = factory();\n",
        );
        write_fixture(
            tmp.path(),
            "index.ts",
            "export { svc as instance } from './service';\n",
        );
        for i in 0..18 {
            write_fixture(tmp.path(), &format!("client{i:02}.ts"), &format!("import {{ instance }} from './index';\nfunction caller{i}() {{ instance.create(); }}\n"));
        }
        let result = grok(
            &format!("{}:2", target.to_string_lossy()),
            tmp.path(),
            &BloomFilterCache::default(),
            &crate::session::Session::default(),
            GrokCaps {
                max_callers: 3,
                ..GrokCaps::default()
            },
        )
        .unwrap();
        assert_eq!(result.total_callers, 18);
        let filenames: Vec<_> = result
            .callers
            .iter()
            .map(|c| c.path.file_name().unwrap().to_str().unwrap())
            .collect();
        assert_eq!(filenames, ["client00.ts", "client01.ts", "client02.ts"]);
    }

    #[test]
    fn grok_ts_function_does_not_collect_unrelated_downstream_calls() {
        let tmp = tempfile::tempdir().unwrap();
        let target = write_fixture(tmp.path(), "service.ts", "export function create() {}\n");
        write_fixture(
            tmp.path(),
            "consumer.ts",
            "import { create } from './service'; export const unrelated = 1;\n",
        );
        write_fixture(
            tmp.path(),
            "client.ts",
            "import { unrelated } from './consumer'; function create() {} create();\n",
        );
        let result = grok(
            &format!("{}:1", target.to_string_lossy()),
            tmp.path(),
            &BloomFilterCache::default(),
            &crate::session::Session::default(),
            GrokCaps::default(),
        )
        .unwrap();
        assert_eq!(result.total_callers, 0);
    }

    #[test]
    fn grok_ts_singleton_follows_default_class_export_alias() {
        let tmp = tempfile::tempdir().unwrap();
        let target = write_fixture(
            tmp.path(),
            "service.ts",
            "class Service {\n create() {}\n}\nexport { Service as default };\n",
        );
        write_fixture(
            tmp.path(),
            "singleton.ts",
            "import Service from './service'; export const svc: Service = factory();\n",
        );
        write_fixture(
            tmp.path(),
            "client.ts",
            "import { svc } from './singleton'; svc.create();\n",
        );
        let result = grok(
            &format!("{}:2", target.to_string_lossy()),
            tmp.path(),
            &BloomFilterCache::default(),
            &crate::session::Session::default(),
            GrokCaps::default(),
        )
        .unwrap();
        assert_eq!(result.total_callers, 1);
        assert!(result.callers[0].path.ends_with("client.ts"));
    }

    #[test]
    fn grok_ts_method_follows_import_alias_and_lexical_shadowing() {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(
            tmp.path(),
            "tsconfig.json",
            r#"{"compilerOptions":{"paths":{"@svc/*":["src/*"]}}}"#,
        );
        let target = write_fixture(
            tmp.path(),
            "src/service.ts",
            "export class Service {\n  create() {}\n}\n",
        );
        write_fixture(
            tmp.path(),
            "src/index.ts",
            "export { Service } from './service';\n",
        );
        write_fixture(tmp.path(), "src/client.ts", "import { Service as S } from '@svc/index';\nclass Other { create() {} }\nconst service = new S();\nservice.create();\n{ const service = new Other(); service.create(); }\n");
        let bloom = BloomFilterCache::default();
        let session = crate::session::Session::default();
        let result = grok(
            &format!("{}:2", target.to_string_lossy()),
            tmp.path(),
            &bloom,
            &session,
            GrokCaps::default(),
        )
        .unwrap();
        let from_client: Vec<_> = result
            .callers
            .iter()
            .filter(|caller| caller.path.ends_with("client.ts"))
            .map(|caller| caller.line)
            .collect();
        assert_eq!(from_client, vec![4], "{from_client:?}");
    }

    #[test]
    fn grok_ts_method_follows_constructor_parameter_property() {
        let tmp = tempfile::tempdir().unwrap();
        let target = write_fixture(
            tmp.path(),
            "service.ts",
            "export class Service {\n  create() {}\n}\n",
        );
        write_fixture(tmp.path(), "client.ts",
            "import { Service } from './service';\nclass Client {\n  constructor(private service: Service) {}\n  run() { this.service.create(); }\n}\n");
        let bloom = BloomFilterCache::default();
        let session = crate::session::Session::default();
        let result = grok(
            &format!("{}:2", target.to_string_lossy()),
            tmp.path(),
            &bloom,
            &session,
            GrokCaps::default(),
        )
        .unwrap();
        assert!(result
            .callers
            .iter()
            .any(|caller| caller.path.ends_with("client.ts") && caller.line == 4));
    }

    #[test]
    fn grok_ts_function_expression_parameters_stay_in_their_scope() {
        for expression in [
            "function(service: Other) {}",
            "function*(service: Other) {}",
            "(service: Other) => {}",
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let target = write_fixture(
                tmp.path(),
                "service.ts",
                "export class Service {\n create() {}\n}\n",
            );
            write_fixture(tmp.path(), "client.ts", &format!("import {{ Service }} from './service';\nclass Other {{ create() {{}} }}\nconst service = new Service();\nconst callback = {expression};\nexport function execute() {{ service.create(); }}\n"));
            let result = grok(
                &format!("{}:2", target.to_string_lossy()),
                tmp.path(),
                &BloomFilterCache::default(),
                &crate::session::Session::default(),
                GrokCaps::default(),
            )
            .unwrap();
            assert_eq!(result.total_callers, 1, "{expression}");
            assert_eq!(result.callers[0].calling_function, "execute");
        }
    }

    #[test]
    fn grok_ts_combined_default_namespace_import_resolves_both_bindings() {
        let tmp = tempfile::tempdir().unwrap();
        let target = write_fixture(
            tmp.path(),
            "service.ts",
            "export default class Service {\n create() {}\n}\nexport { Service };\n",
        );
        write_fixture(tmp.path(), "client.ts", "import Default, * as ns from './service';\nexport function execute() { new ns.Service().create(); new Default().create(); }\n");
        let result = grok(
            &format!("{}:2", target.to_string_lossy()),
            tmp.path(),
            &BloomFilterCache::default(),
            &crate::session::Session::default(),
            GrokCaps::default(),
        )
        .unwrap();
        assert_eq!(result.total_callers, 2);
        assert!(result
            .callers
            .iter()
            .all(|caller| caller.calling_function == "execute"));
    }

    #[test]
    fn grok_js_commonjs_consumers_are_not_filtered_out() {
        let tmp = tempfile::tempdir().unwrap();
        let target = write_fixture(
            tmp.path(),
            "lib.js",
            "function run() {}\nmodule.exports = { run };\n",
        );
        write_fixture(
            tmp.path(),
            "direct.js",
            "const { run } = require('./lib');\nfunction execute() { run(); }\n",
        );
        write_fixture(
            tmp.path(),
            "index.js",
            "module.exports = require('./lib');\n",
        );
        write_fixture(
            tmp.path(),
            "indirect.js",
            "const { run } = require('./index');\nfunction execute() { run(); }\n",
        );
        let result = grok(
            &format!("{}:1", target.to_string_lossy()),
            tmp.path(),
            &BloomFilterCache::default(),
            &crate::session::Session::default(),
            GrokCaps::default(),
        )
        .unwrap();
        assert_eq!(result.total_callers, 2);
        assert!(result
            .callers
            .iter()
            .all(|caller| caller.calling_function == "execute"));
    }

    #[test]
    fn grok_ts_this_property_ignores_same_named_local() {
        let tmp = tempfile::tempdir().unwrap();
        let target = write_fixture(
            tmp.path(),
            "service.ts",
            "export class Service {\n create() {}\n}\n",
        );
        write_fixture(
            tmp.path(),
            "client.ts",
            "import { Service } from './service';\nclass Other { create() {} }\nclass Client {\n constructor(private service: Service) {}\n run() { const service = new Other(); this.service.create(); }\n}\n",
        );
        write_fixture(
            tmp.path(),
            "wrong.ts",
            "import { Service } from './service';\nclass Other { create() {} }\nclass Client {\n constructor(private service: Other) {}\n run() { const service = new Service(); this.service.create(); }\n}\n",
        );
        let result = grok(
            &format!("{}:2", target.to_string_lossy()),
            tmp.path(),
            &BloomFilterCache::default(),
            &crate::session::Session::default(),
            GrokCaps::default(),
        )
        .unwrap();
        assert!(result
            .callers
            .iter()
            .any(|caller| caller.path.ends_with("client.ts") && caller.line == 5));
        assert!(!result
            .callers
            .iter()
            .any(|caller| caller.path.ends_with("wrong.ts")));
    }

    #[test]
    fn grok_ts_method_follows_default_import() {
        let tmp = tempfile::tempdir().unwrap();
        let target = write_fixture(
            tmp.path(),
            "service.ts",
            "export default class Service {\n create() {}\n}\n",
        );
        write_fixture(
            tmp.path(),
            "client.ts",
            "import S from './service';\nconst service = new S();\nservice.create();\n",
        );
        let result = grok(
            &format!("{}:2", target.to_string_lossy()),
            tmp.path(),
            &BloomFilterCache::default(),
            &crate::session::Session::default(),
            GrokCaps::default(),
        )
        .unwrap();
        assert!(result
            .callers
            .iter()
            .any(|caller| caller.path.ends_with("client.ts") && caller.line == 3));
    }

    #[test]
    fn grok_ts_method_follows_namespace_import() {
        let tmp = tempfile::tempdir().unwrap();
        let target = write_fixture(
            tmp.path(),
            "service.ts",
            "export class Service {\n create() {}\n}\n",
        );
        write_fixture(
            tmp.path(),
            "client.ts",
            "import * as NS from './service';\nconst service = new NS.Service();\nservice.create();\n",
        );
        let result = grok(
            &format!("{}:2", target.to_string_lossy()),
            tmp.path(),
            &BloomFilterCache::default(),
            &crate::session::Session::default(),
            GrokCaps::default(),
        )
        .unwrap();
        assert!(result
            .callers
            .iter()
            .any(|caller| caller.path.ends_with("client.ts") && caller.line == 3));
    }

    #[test]
    fn grok_ts_method_rejects_other_export_with_same_name() {
        let tmp = tempfile::tempdir().unwrap();
        let target = write_fixture(
            tmp.path(),
            "service.ts",
            "export class Service {\n create() {}\n}\n",
        );
        write_fixture(
            tmp.path(),
            "other.ts",
            "export class Service {\n create() {}\n}\n",
        );
        write_fixture(
            tmp.path(),
            "index.ts",
            "export { Service as TargetService } from './service';\nexport { Service } from './other';\n",
        );
        write_fixture(
            tmp.path(),
            "client.ts",
            "import { Service } from './index';\nconst service = new Service();\nservice.create();\n",
        );
        let result = grok(
            &format!("{}:2", target.to_string_lossy()),
            tmp.path(),
            &BloomFilterCache::default(),
            &crate::session::Session::default(),
            GrokCaps::default(),
        )
        .unwrap();
        assert!(!result
            .callers
            .iter()
            .any(|caller| caller.path.ends_with("client.ts")));
    }

    #[test]
    fn grok_ts_method_excludes_unrelated_same_name_calls() {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(
            tmp.path(),
            "tsconfig.json",
            r#"{"compilerOptions":{"baseUrl":".","paths":{"@svc/*":["src/*"]}}}"#,
        );
        let target = write_fixture(
            tmp.path(),
            "src/service.ts",
            "export class Service {\n  create() {}\n}\n",
        );
        write_fixture(
            tmp.path(),
            "src/index.ts",
            "export { Service } from './service';\n",
        );
        write_fixture(tmp.path(), "src/real.ts",
            "import { Service } from '@svc/index';\nconst service = new Service();\nservice.create();\nconst other = new Other();\nother.create();\n");
        write_fixture(
            tmp.path(),
            "src/unrelated.ts",
            "class Other { create() {} }\nnew Other().create();\n",
        );
        let bloom = BloomFilterCache::default();
        let session = crate::session::Session::default();
        let result = grok(
            &format!("{}:2", target.to_string_lossy()),
            tmp.path(),
            &bloom,
            &session,
            GrokCaps::default(),
        )
        .unwrap();
        let paths: Vec<_> = result
            .callers
            .iter()
            .map(|caller| {
                caller
                    .path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .to_string()
            })
            .collect();
        assert!(paths.contains(&"real.ts".to_string()), "{paths:?}");
        assert!(!paths.contains(&"unrelated.ts".to_string()), "{paths:?}");
        assert_eq!(
            paths.iter().filter(|path| *path == "real.ts").count(),
            1,
            "{paths:?}"
        );
    }

    #[test]
    fn resolve_by_path_line_finds_enclosing_function() {
        let tmp = tempfile::tempdir().unwrap();
        let body = "fn alpha() {\n    let x = 1;\n}\n\nfn beta() {\n    let y = 2;\n}\n";
        let path = write_fixture(tmp.path(), "src/a.rs", body);

        let (target, content, lang) = resolve_by_path_line(&path, 2).unwrap();
        assert_eq!(target.name, "alpha");
        assert_eq!(target.kind, OutlineKind::Function);
        assert_eq!(target.start_line, 1);
        assert_eq!(target.other_def_count, 0);
        assert!(
            content.contains("fn alpha"),
            "content should be the file body"
        );
        assert_eq!(lang, Lang::Rust);
    }

    #[test]
    fn resolve_by_path_line_returns_not_found_outside_any_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let body = "fn alpha() {}\n";
        let path = write_fixture(tmp.path(), "src/a.rs", body);
        let err = resolve_by_path_line(&path, 99).unwrap_err();
        assert!(matches!(err, TilthError::NotFound { .. }));
    }

    #[test]
    fn resolve_by_path_line_rejects_non_code_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = write_fixture(tmp.path(), "notes.txt", "hello\n");
        let err = resolve_by_path_line(&path, 1).unwrap_err();
        assert!(matches!(err, TilthError::InvalidQuery { .. }));
    }

    #[test]
    fn resolve_by_path_line_missing_file_is_io_error() {
        // Missing-file wins over every content judgement — including for
        // non-code extensions, where a typo'd path must not be reported as
        // "not a code file".
        let tmp = tempfile::tempdir().unwrap();
        for missing in ["nope.rs", "nope.md"] {
            let path = tmp.path().join(missing);
            let err = resolve_by_path_line(&path, 1).unwrap_err();
            assert!(
                matches!(err, TilthError::IoError { .. }),
                "{missing}: expected IoError, got {err}"
            );
        }
    }

    #[test]
    fn resolve_by_path_line_refuses_binary_code_file_by_design() {
        // NUL bytes are valid UTF-8 — the old strict read grokked this file
        // happily, so this refusal is a deliberate change, not a bug fix.
        // Strict read_to_string doubled as an accidental DoS guard (garbage
        // is almost never valid UTF-8, so it errored instantly); decoding
        // lossily removes that guard (measured: 6.7s / 1.07GB peak RSS on a
        // 5MB garbage .rs). The binary probe and the size cap replace it
        // with explicit, recoverable refusals.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("tainted.rs");
        fs::write(&path, b"fn alpha() {}\n\x00\x01\x02").unwrap();
        let err = resolve_by_path_line(&path, 1).unwrap_err();
        match err {
            TilthError::InvalidQuery { reason, .. } => {
                assert_eq!(
                    reason,
                    "binary or non-text file (null bytes in first 512B) — grok needs source; \
                     use tilth_search \"<symbol>\" for matches in this file"
                );
            }
            other => panic!("expected InvalidQuery, got {other}"),
        }
    }

    #[test]
    fn resolve_by_path_line_reads_non_utf8_code_file_lossily() {
        // Invalid UTF-8, no null byte — the read path shows this as text, so
        // grok must outline it lossily rather than error.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("latin1.rs");
        fs::write(&path, b"fn alpha() {} // caf\xff\n").unwrap();
        let (target, _content, lang) = resolve_by_path_line(&path, 1).unwrap();
        assert_eq!(target.name, "alpha");
        assert_eq!(lang, Lang::Rust);
    }

    #[test]
    fn resolve_by_path_line_refuses_over_cap_code_file() {
        // The binary probe only inspects the first 512B, so a clean head
        // followed by megabytes of garbage slips past it into the lossy
        // decode and the outline parser. The size cap must refuse first.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("cleanhead_garbage.rs");
        let mut body = Vec::with_capacity(3_000_512);
        body.extend_from_slice(b"fn cleanhead_alpha() { let x = 1; }\n");
        body.resize(512, b'a');
        let mut state: u32 = 0x9e37_79b9;
        body.extend((0..3_000_000).map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        }));
        fs::write(&path, &body).unwrap();
        let err = resolve_by_path_line(&path, 1).unwrap_err();
        match err {
            TilthError::InvalidQuery { reason, .. } => {
                assert!(
                    reason.contains("too large"),
                    "expected size refusal: {reason}"
                );
                assert!(
                    reason.contains("tilth_search"),
                    "refusal must point at recovery: {reason}"
                );
            }
            other => panic!("expected InvalidQuery, got {other}"),
        }
    }

    // -- resolve_target — full spec dispatch -----------------------------

    #[test]
    fn resolve_target_dispatches_path_line() {
        let tmp = tempfile::tempdir().unwrap();
        let body = "fn one() {}\n\nfn two() {\n    let x = 1;\n}\n";
        write_fixture(tmp.path(), "src/a.rs", body);

        // Relative path is joined with scope.
        let (target, _, _) = resolve_with_source("src/a.rs:3", tmp.path()).unwrap();
        assert_eq!(target.name, "two");
    }

    #[test]
    fn resolve_by_name_refusal_names_the_query_not_the_path() {
        // The refusal fires inside enrich_from_outline after the symbol search
        // already resolved a path; the error must still name what the user
        // asked for, not the file the search walked to.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("tainted.rs");
        fs::write(&path, b"fn alpha() {}\n\x00\x01\x02").unwrap();
        let err = resolve_by_name("alpha", tmp.path(), false).unwrap_err();
        match err {
            TilthError::NotFound { path, .. } => assert_eq!(path, Path::new("alpha")),
            other => panic!("expected InvalidQuery, got {other}"),
        }
    }

    // -- collect_siblings ------------------------------------------------

    fn target_in_file(name: &str, start: u32, end: u32, path: &str) -> ResolvedTarget {
        ResolvedTarget {
            name: name.to_string(),
            path: PathBuf::from(path),
            start_line: start,
            end_line: end,
            kind: OutlineKind::Function,
            signature: None,
            doc: None,
            other_def_count: 0,
            resolution_note: None,
        }
    }

    #[test]
    fn siblings_top_level_skips_target_and_imports() {
        let entries = vec![
            make_entry(OutlineKind::Import, "std::fs", 1, 1),
            make_entry(OutlineKind::Function, "target", 5, 10),
            make_entry(OutlineKind::Function, "alpha", 12, 15),
            make_entry(OutlineKind::Function, "beta", 17, 20),
        ];
        let target = target_in_file("target", 5, 10, "src/a.rs");
        let sibs = collect_siblings(&entries, &target);
        let names: Vec<&str> = sibs.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["alpha", "beta"]);
    }

    #[test]
    fn siblings_methods_uses_parent_children() {
        let mut class = make_entry(OutlineKind::Class, "MyStruct", 1, 50);
        class
            .children
            .push(make_entry(OutlineKind::Function, "target", 5, 10));
        class
            .children
            .push(make_entry(OutlineKind::Function, "peer_a", 12, 15));
        class
            .children
            .push(make_entry(OutlineKind::Function, "peer_b", 17, 20));
        let entries = vec![
            class,
            make_entry(OutlineKind::Function, "unrelated_top_level", 60, 65),
        ];
        let target = target_in_file("target", 5, 10, "src/a.rs");
        let sibs = collect_siblings(&entries, &target);
        let names: Vec<&str> = sibs.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["peer_a", "peer_b"],
            "should pick parent children, not top-level"
        );
    }

    #[test]
    fn siblings_functions_before_fields() {
        let entries = vec![
            make_entry(OutlineKind::Function, "target", 5, 10),
            make_entry(OutlineKind::Variable, "field_a", 12, 12),
            make_entry(OutlineKind::Function, "peer", 14, 18),
        ];
        let target = target_in_file("target", 5, 10, "src/a.rs");
        let sibs = collect_siblings(&entries, &target);
        let kinds: Vec<&str> = sibs
            .iter()
            .map(|s| match s.kind {
                OutlineKind::Function => "fn",
                OutlineKind::Variable => "var",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, vec!["fn", "var"], "functions sort first");
    }

    // -- grok end-to-end integration ------------------------------------

    #[test]
    fn grok_assembles_callees_callers_siblings_tests() {
        let tmp = tempfile::tempdir().unwrap();

        // Target file: defines `target_fn` which calls a helper, plus one sibling.
        let lib = "\
pub fn helper() -> u32 { 1 }

pub fn sibling_fn() {}

pub fn target_fn() {
    let _ = helper();
}
";
        write_fixture(tmp.path(), "src/lib.rs", lib);

        // Caller file: calls target_fn from a prod function.
        let caller = "\
use crate::target_fn;

pub fn caller_fn() {
    target_fn();
}
";
        write_fixture(tmp.path(), "src/caller.rs", caller);

        // Test file: calls target_fn from a test function.
        let tests = "\
use crate::target_fn;

#[test]
fn test_calls_target() {
    target_fn();
}
";
        write_fixture(tmp.path(), "src/lib.test.rs", tests);

        let bloom = BloomFilterCache::default();
        let session = crate::session::Session::default();
        let result = grok(
            "target_fn",
            tmp.path(),
            &bloom,
            &session,
            GrokCaps::default(),
        )
        .unwrap();

        assert_eq!(result.target.name, "target_fn");
        assert_eq!(result.target.kind, OutlineKind::Function);

        let callee_names: Vec<&str> = result
            .callees_internal
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert!(
            callee_names.contains(&"helper"),
            "expected helper in callees, got {callee_names:?}"
        );

        let caller_names: Vec<&str> = result
            .callers
            .iter()
            .map(|c| c.calling_function.as_str())
            .collect();
        assert!(
            caller_names.contains(&"caller_fn"),
            "expected caller_fn in callers, got {caller_names:?}"
        );

        let sibling_names: Vec<&str> = result.siblings.iter().map(|s| s.name.as_str()).collect();
        assert!(
            sibling_names.contains(&"sibling_fn"),
            "expected sibling_fn in siblings, got {sibling_names:?}"
        );
        assert!(
            !sibling_names.contains(&"target_fn"),
            "target should not list itself as a sibling"
        );

        let test_names: Vec<&str> = result.tests.iter().map(|t| t.test_name.as_str()).collect();
        assert!(
            test_names.contains(&"test_calls_target"),
            "expected test_calls_target in tests, got {test_names:?}"
        );

        // Tests and callers must not overlap.
        let caller_paths: HashSet<&Path> =
            result.callers.iter().map(|c| c.path.as_path()).collect();
        for t in &result.tests {
            assert!(
                !caller_paths.contains(t.path.as_path()),
                "test file leaked into callers section"
            );
        }
    }

    /// Rust calls inside macro arguments are call sites. tree-sitter-rust parses
    /// a macro's arguments as an opaque `token_tree`, so `assert!(target_fn())`
    /// held no `call_expression` and the caller went unreported.
    #[test]
    fn grok_finds_rust_callers_inside_macro_arguments() {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(
            tmp.path(),
            "src/lib.rs",
            "pub fn target_fn() -> bool { true }\n",
        );
        let caller = "\
use crate::target_fn;

pub fn caller_fn() {
    assert!(target_fn());
}
";
        write_fixture(tmp.path(), "src/caller.rs", caller);

        let bloom = BloomFilterCache::default();
        let session = crate::session::Session::default();
        let result = grok(
            "target_fn",
            tmp.path(),
            &bloom,
            &session,
            GrokCaps::default(),
        )
        .unwrap();

        let caller_names: Vec<&str> = result
            .callers
            .iter()
            .map(|c| c.calling_function.as_str())
            .collect();
        assert_eq!(caller_names, ["caller_fn"]);
    }

    /// Rust tests live in `tests/` and in `#[test]` functions, not in
    /// `.test.`/`.spec.` files: both are tests, not callers.
    #[test]
    fn grok_counts_rust_test_dirs_and_test_functions_as_tests() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = "\
pub fn target_fn() -> u32 { 1 }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_calls_target() {
        let _ = target_fn();
    }
}
";
        write_fixture(tmp.path(), "src/lib.rs", lib);
        let integration = "\
use crate::target_fn;

#[test]
fn integration_calls_target() {
    let _ = target_fn();
}
";
        write_fixture(tmp.path(), "tests/target.rs", integration);

        let bloom = BloomFilterCache::default();
        let session = crate::session::Session::default();
        let result = grok(
            "target_fn",
            tmp.path(),
            &bloom,
            &session,
            GrokCaps::default(),
        )
        .unwrap();

        let mut test_names: Vec<&str> = result.tests.iter().map(|t| t.test_name.as_str()).collect();
        test_names.sort_unstable();
        let caller_names: Vec<&str> = result
            .callers
            .iter()
            .map(|c| c.calling_function.as_str())
            .collect();
        assert_eq!(
            (test_names, caller_names),
            (
                vec!["integration_calls_target", "tests.unit_calls_target"],
                vec![]
            )
        );
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "Windows prints relative paths with backslashes, #426"
    )]
    fn format_grok_renders_full_sections() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = "\
pub fn helper() -> u32 { 1 }
pub fn peer() {}

/// Doc line one.
/// Doc line two.
pub fn target() {
    let _ = helper();
}
";
        write_fixture(tmp.path(), "src/lib.rs", lib);
        let bloom = BloomFilterCache::default();
        let session = crate::session::Session::default();
        let result = grok("target", tmp.path(), &bloom, &session, GrokCaps::default()).unwrap();
        let rendered = format_grok(&result, tmp.path());

        assert!(
            rendered.starts_with("# grok: target [src/lib.rs:"),
            "actual: {rendered}"
        );
        assert!(rendered.contains("## signature"), "actual: {rendered}");
        assert!(rendered.contains("## callees"), "actual: {rendered}");
        assert!(rendered.contains("helper"), "actual: {rendered}");
        assert!(rendered.contains("## siblings"), "actual: {rendered}");
        assert!(rendered.contains("peer"), "actual: {rendered}");
        // No callers / tests in this fixture — sections must be omitted.
        assert!(!rendered.contains("## callers"), "actual: {rendered}");
        assert!(!rendered.contains("## tests"), "actual: {rendered}");
    }

    #[test]
    fn format_grok_marks_ambiguous_target() {
        let target = ResolvedTarget {
            name: "foo".into(),
            path: PathBuf::from("src/a.rs"),
            start_line: 5,
            end_line: 8,
            kind: OutlineKind::Function,
            signature: Some("fn foo()".into()),
            doc: None,
            other_def_count: 3,
            resolution_note: None,
        };
        let result = GrokResult {
            target,
            body: String::new(),
            callees_internal: Vec::new(),
            callees_external: Vec::new(),
            oversized_callee_imports: Vec::new(),
            callers: Vec::new(),
            siblings: Vec::new(),
            tests: Vec::new(),
            total_callees_internal: 0,
            total_callees_external: 0,
            total_callers: 0,
            total_siblings: 0,
            total_tests: 0,
            delegate_body: None,
        };
        let out = format_grok(&result, Path::new("."));
        assert!(out.contains("ambiguous: 3 other definitions match"));
    }

    #[test]
    fn format_grok_shows_truncation_tail() {
        let target = ResolvedTarget {
            name: "f".into(),
            path: PathBuf::from("src/a.rs"),
            start_line: 1,
            end_line: 2,
            kind: OutlineKind::Function,
            signature: None,
            doc: None,
            other_def_count: 0,
            resolution_note: None,
        };
        // Manually construct a result where callers count > total displayed.
        let result = GrokResult {
            target,
            body: String::new(),
            callees_internal: Vec::new(),
            callees_external: Vec::new(),
            oversized_callee_imports: Vec::new(),
            callers: Vec::new(),
            siblings: vec![SiblingEntry {
                name: "peer".into(),
                kind: OutlineKind::Function,
                start_line: 5,
                end_line: 8,
                signature: None,
            }],
            tests: Vec::new(),
            total_callees_internal: 0,
            total_callees_external: 0,
            total_callers: 0,
            total_siblings: 17,
            total_tests: 0,
            delegate_body: None,
        };
        let out = format_grok(&result, Path::new("."));
        assert!(out.contains("... and 16 more"));
    }

    // -- slice_body --------------------------------------------------------

    #[test]
    fn slice_body_returns_full_body_when_under_cap() {
        let content = "fn foo() {\n    let x = 1;\n    x + 1\n}\n";
        // start_line=1, end_line=4, cap=60 → full body
        let body = slice_body(content, 1, 4, 60);
        assert_eq!(body, "fn foo() {\n    let x = 1;\n    x + 1\n}");
    }

    #[test]
    fn slice_body_elides_long_bodies() {
        let lines: Vec<String> = (1..=30).map(|i| format!("line {i}")).collect();
        let content = lines.join("\n");
        let body = slice_body(&content, 1, 30, 9);
        // head_n = 9 * 2 / 3 = 6, tail_n = 3, elided = 30 - 6 - 3 = 21
        assert!(body.contains("line 1\n"));
        assert!(body.contains("line 6\n"));
        assert!(body.contains("21 lines elided"));
        assert!(body.contains("line 28\n"));
        assert!(body.contains("line 30"));
        assert!(!body.contains("line 7\n"), "head must stop at line 6");
        assert!(!body.contains("line 27\n"), "tail must start at line 28");
    }

    #[test]
    fn slice_body_handles_degenerate_range() {
        assert_eq!(slice_body("anything", 0, 5, 60), "");
        assert_eq!(slice_body("anything", 5, 3, 60), "");
    }

    #[test]
    fn slice_body_zero_cap_suppresses_body() {
        // max_lines=0 = caller wants to suppress the body section entirely.
        // Without this guard, the function would emit just the elision marker.
        assert_eq!(slice_body("a\nb\nc", 1, 3, 0), "");
    }

    #[test]
    fn slice_body_clamps_when_end_past_eof() {
        let content = "a\nb\nc";
        // Asking for lines 1..=10 against a 3-line file → should still return what exists.
        let body = slice_body(content, 1, 10, 60);
        assert_eq!(body, "a\nb\nc");
    }

    // -- grok body integration --------------------------------------------

    #[test]
    fn grok_includes_target_body() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = "\
pub fn target_fn() -> u32 {
    let x = 42;
    x + 1
}
";
        write_fixture(tmp.path(), "src/lib.rs", lib);
        let bloom = BloomFilterCache::default();
        let session = crate::session::Session::default();
        let result = grok(
            "target_fn",
            tmp.path(),
            &bloom,
            &session,
            GrokCaps::default(),
        )
        .unwrap();
        assert!(
            result.body.contains("let x = 42"),
            "body should contain target source, got {:?}",
            result.body
        );
        let rendered = format_grok(&result, tmp.path());
        assert!(
            rendered.contains("## body"),
            "format must surface body section"
        );
        assert!(rendered.contains("let x = 42"));
    }

    #[test]
    fn grok_caps_truncate_results() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = "\
pub fn target() {
    a(); b(); c(); d(); e(); f(); g(); h();
}

fn a() {}
fn b() {}
fn c() {}
fn d() {}
fn e() {}
fn f() {}
fn g() {}
fn h() {}
";
        write_fixture(tmp.path(), "src/lib.rs", lib);

        let bloom = BloomFilterCache::default();
        let caps = GrokCaps {
            max_callees: 3,
            max_callers: 5,
            max_siblings: 2,
            max_tests: 8,
            max_body_lines: 60,
        };
        let session = crate::session::Session::default();
        let result = grok("target", tmp.path(), &bloom, &session, caps).unwrap();
        assert_eq!(result.callees_internal.len(), 3, "callees capped");
        assert_eq!(result.siblings.len(), 2, "siblings capped");
        assert!(
            result.total_callees_internal >= 8,
            "pre-cap total preserved"
        );
        assert!(result.total_siblings >= 8);
    }

    // ── GROK-DEDUP tests ───────────────────────────────────────────

    /// Source with a body big enough to trigger degradation (> `BODY_DEGRADE_THRESHOLD`).
    fn long_body_fixture(name: &str) -> String {
        let mut s = format!("pub fn {name}() {{\n");
        for i in 0..20 {
            let _ = writeln!(s, "    let v{i} = {i};");
        }
        s.push_str("}\n");
        s
    }

    #[test]
    fn grok_repeat_call_degrades_target_body() {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(tmp.path(), "src/lib.rs", &long_body_fixture("big"));
        let bloom = BloomFilterCache::default();
        let session = crate::session::Session::default();

        let r1 = grok("big", tmp.path(), &bloom, &session, GrokCaps::default()).unwrap();
        assert!(
            !r1.body.contains("shown earlier"),
            "first call must be full body"
        );

        let r2 = grok("big", tmp.path(), &bloom, &session, GrokCaps::default()).unwrap();
        assert!(
            r2.body.contains("shown earlier"),
            "second call must degrade"
        );
        // Degraded body should still anchor with the signature — first line preserved.
        assert!(r2.body.starts_with("pub fn big()"), "signature preserved");
    }

    /// Session dedup decides "already inlined?" and records the expansion
    /// under two separate lock acquisitions, with the whole callers/callees/
    /// tests pass in between. Two groks of the same target therefore both
    /// observe "not expanded" and both inline the full body — the dedup pays
    /// for itself only if the check and the record are one operation.
    #[test]
    fn concurrent_groks_of_one_target_inline_the_body_once() {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(tmp.path(), "src/lib.rs", &long_body_fixture("shared"));
        let bloom = BloomFilterCache::default();
        let session = crate::session::Session::default();
        let barrier = std::sync::Barrier::new(2);

        let (a, b) = std::thread::scope(|s| {
            let ta = s.spawn(|| {
                barrier.wait();
                grok("shared", tmp.path(), &bloom, &session, GrokCaps::default()).unwrap()
            });
            let tb = s.spawn(|| {
                barrier.wait();
                grok("shared", tmp.path(), &bloom, &session, GrokCaps::default()).unwrap()
            });
            (ta.join().unwrap(), tb.join().unwrap())
        });

        let degraded = [&a, &b]
            .iter()
            .filter(|r| r.body.contains("shown earlier"))
            .count();
        assert_eq!(
            degraded, 1,
            "exactly one of two concurrent groks may inline the full body"
        );
    }

    #[test]
    fn grok_short_body_not_degraded() {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(tmp.path(), "src/lib.rs", "pub fn tiny() { 1 }\n");
        let bloom = BloomFilterCache::default();
        let session = crate::session::Session::default();

        let r1 = grok("tiny", tmp.path(), &bloom, &session, GrokCaps::default()).unwrap();
        let r2 = grok("tiny", tmp.path(), &bloom, &session, GrokCaps::default()).unwrap();
        assert_eq!(r1.body, r2.body, "sub-threshold body should never degrade");
        assert!(!r2.body.contains("shown earlier"));
    }

    #[test]
    fn grok_stale_after_edit_re_inlines_full_body() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("src/lib.rs");
        write_fixture(tmp.path(), "src/lib.rs", &long_body_fixture("stale"));
        let bloom = BloomFilterCache::default();
        let session = crate::session::Session::default();

        let _ = grok("stale", tmp.path(), &bloom, &session, GrokCaps::default()).unwrap();

        // Bump mtime by overwriting (sleep 10ms to guarantee mtime tick on coarse FS).
        std::thread::sleep(std::time::Duration::from_millis(10));
        std::fs::write(&path, long_body_fixture("stale")).unwrap();

        let r2 = grok("stale", tmp.path(), &bloom, &session, GrokCaps::default()).unwrap();
        assert!(
            !r2.body.contains("shown earlier"),
            "post-edit re-grok must re-inline full body, got: {}",
            r2.body
        );
    }

    // ── GROK-GROUP tests ───────────────────────────────────────────

    #[test]
    #[cfg_attr(
        windows,
        ignore = "Windows prints relative paths with backslashes, #426"
    )]
    fn format_groups_callers_by_file() {
        // The fixture from existing tests already produces 1 caller in 1 file.
        // Verify the rendered output uses the grouped shape (file header + indented sites).
        let tmp = tempfile::tempdir().unwrap();
        let lib = r"
pub fn target() { let _ = 1; }
pub fn caller_a() { target(); }
pub fn caller_b() { target(); }
";
        write_fixture(tmp.path(), "src/lib.rs", lib);
        let bloom = BloomFilterCache::default();
        let session = crate::session::Session::default();
        let result = grok("target", tmp.path(), &bloom, &session, GrokCaps::default()).unwrap();
        let rendered = format_grok(&result, tmp.path());

        // File header appears once, then per-site lines are indented.
        let callers_block = rendered
            .split("## callers")
            .nth(1)
            .expect("## callers section missing");
        assert!(
            callers_block.contains("\n  src/lib.rs\n"),
            "expected file header in callers block: {callers_block}"
        );
        // Per-site lines render as `    [<line>]   in <fn>()`.
        assert!(
            callers_block.contains("in caller_a()"),
            "caller_a should appear: {callers_block}"
        );
        assert!(
            callers_block.contains("in caller_b()"),
            "caller_b should appear: {callers_block}"
        );
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "Windows prints relative paths with backslashes, #426"
    )]
    fn format_groups_callees_by_file() {
        // target_fn calls helper (same file) and peer (same file). Verify
        // the single file header collapses both callees under it.
        let tmp = tempfile::tempdir().unwrap();
        let lib = r"
pub fn helper() -> u32 { 1 }
pub fn peer() {}
pub fn target_fn() {
    let _ = helper();
    peer();
}
";
        write_fixture(tmp.path(), "src/lib.rs", lib);
        let bloom = BloomFilterCache::default();
        let session = crate::session::Session::default();
        let result = grok(
            "target_fn",
            tmp.path(),
            &bloom,
            &session,
            GrokCaps::default(),
        )
        .unwrap();
        let rendered = format_grok(&result, tmp.path());

        let callees_block = rendered
            .split("## callees")
            .nth(1)
            .expect("## callees section missing");
        // Both callees live under the same file header.
        let lib_pos = callees_block
            .find("\n  src/lib.rs\n")
            .expect("file header missing");
        let helper_pos = callees_block.find("helper").expect("helper missing");
        let peer_pos = callees_block.find("peer").expect("peer missing");
        assert!(lib_pos < helper_pos, "file header must precede helper");
        assert!(lib_pos < peer_pos, "file header must precede peer");
        // No second `src/lib.rs` header — the grouping collapsed them.
        let later = &callees_block[lib_pos + 1..];
        assert!(
            !later.contains("\n  src/lib.rs\n"),
            "file header should appear once, not duplicated"
        );
    }

    // ── THINWRAP tests ──────────────────────────────────────────────────

    #[test]
    fn read_delegate_content_caps_cross_file_reads() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target.rs");
        let callee = tmp.path().join("callee.rs");
        std::fs::write(&callee, "fn delegate() { real_work() }\n").unwrap();

        // Same file: reuse the passed-in content, no disk read of `target`
        // (which is never written here).
        let same = read_delegate_content(&target, &target, "TARGET BODY", 1000);
        assert_eq!(same.as_deref(), Some("TARGET BODY"));

        // Cross-file under the cap: read the callee file.
        let small = read_delegate_content(&callee, &target, "TARGET BODY", 1000);
        assert!(small.is_some_and(|c| c.contains("real_work")));

        // Cross-file over the cap: skipped (cap=5 < the 30-byte callee). Guards
        // against pulling a huge or generated file into the bundle.
        let capped = read_delegate_content(&callee, &target, "TARGET BODY", 5);
        assert!(capped.is_none(), "oversized callee file must not be read");

        // Missing cross-file: None, not a panic.
        let missing = tmp.path().join("nope.rs");
        assert!(
            read_delegate_content(&missing, &target, "TARGET BODY", 1000).is_none(),
            "missing callee file must yield None, not panic"
        );
    }

    /// A wrapper function: small body (≤10 lines) that calls exactly one
    /// internal function, with no external callees.
    #[test]
    fn thinwrap_wrapper_expands_delegate_body() {
        let tmp = tempfile::tempdir().unwrap();
        // `do_work` is the real implementation with its own distinct logic.
        // `wrapper` just delegates to it — a classic thin wrapper.
        let lib = r"pub fn do_work(x: u32) -> u32 {
    let step1 = x * 2;
    let step2 = step1 + 7;
    step2
}

pub fn wrapper(x: u32) -> u32 {
    do_work(x)
}
";
        write_fixture(tmp.path(), "src/lib.rs", lib);
        let bloom = BloomFilterCache::default();
        let session = crate::session::Session::default();
        let result = grok("wrapper", tmp.path(), &bloom, &session, GrokCaps::default()).unwrap();

        // The delegate body field must be set.
        assert!(
            result.delegate_body.is_some(),
            "thin wrapper must produce delegate_body"
        );

        // The callee's implementation line must be present in the delegate body,
        // not just in the wrapper's own body (which only contains `do_work(x)`).
        let (_, delegate_text) = result.delegate_body.as_ref().unwrap();
        assert!(
            delegate_text.contains("step1 = x * 2"),
            "delegate body must contain callee implementation, got: {delegate_text:?}"
        );

        // The wrapper's own body does NOT contain `step1`.
        assert!(
            !result.body.contains("step1"),
            "wrapper body should not contain callee internals, got: {:?}",
            result.body
        );

        // format_grok must emit a `## delegate body` section between body and callees.
        let rendered = format_grok(&result, tmp.path());
        assert!(
            rendered.contains("## delegate body"),
            "formatted output must contain delegate body heading, got: {rendered}"
        );
        assert!(
            rendered.contains("step1 = x * 2"),
            "formatted output must contain callee implementation line, got: {rendered}"
        );
        // Delegate body section must appear before the callees section.
        let delegate_pos = rendered
            .find("## delegate body")
            .expect("## delegate body missing");
        let callees_pos = rendered.find("## callees").expect("## callees missing");
        assert!(
            delegate_pos < callees_pos,
            "delegate body must appear before callees section"
        );
    }

    /// A non-wrapper function: body > `WRAPPER_MAX_BODY_LINES`. Must NOT expand.
    #[test]
    fn thinwrap_non_wrapper_does_not_expand() {
        let tmp = tempfile::tempdir().unwrap();
        // Substantial function body (> 10 lines).
        let mut lib = String::from("pub fn helper() -> u32 { 42 }\n\npub fn big_fn() {\n");
        for i in 0..12u32 {
            let _ = writeln!(lib, "    let v{i} = {i};");
        }
        lib.push_str("    let _ = helper();\n}\n");
        write_fixture(tmp.path(), "src/lib.rs", &lib);
        let bloom = BloomFilterCache::default();
        let session = crate::session::Session::default();
        let result = grok("big_fn", tmp.path(), &bloom, &session, GrokCaps::default()).unwrap();

        // Body is large — no delegate expansion.
        assert!(
            result.delegate_body.is_none(),
            "large-body function must not produce delegate_body"
        );
        let rendered = format_grok(&result, tmp.path());
        assert!(
            !rendered.contains("## delegate body"),
            "large-body function must not render delegate body section"
        );
    }

    /// A function with multiple callees: must NOT expand even if body is short.
    #[test]
    fn thinwrap_multiple_callees_does_not_expand() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = r"pub fn a() -> u32 { 1 }
pub fn b() -> u32 { 2 }

pub fn multi(x: u32) -> u32 {
    a() + b()
}
";
        write_fixture(tmp.path(), "src/lib.rs", lib);
        let bloom = BloomFilterCache::default();
        let session = crate::session::Session::default();
        let result = grok("multi", tmp.path(), &bloom, &session, GrokCaps::default()).unwrap();

        assert!(
            result.delegate_body.is_none(),
            "multi-callee function must not produce delegate_body"
        );
        let rendered = format_grok(&result, tmp.path());
        assert!(
            !rendered.contains("## delegate body"),
            "multi-callee function must not render delegate body section"
        );
    }

    /// No recursion: a wrapper whose single callee is itself a thin wrapper
    /// must only expand ONE level — the immediate callee, not its callee too.
    #[test]
    fn thinwrap_no_recursion_one_level_only() {
        let tmp = tempfile::tempdir().unwrap();
        // inner_impl is the real work; mid delegates to inner_impl (a wrapper);
        // outer delegates to mid (another wrapper). We grok outer.
        // Only mid's body should appear in the delegate body — not inner_impl's.
        let lib = r"pub fn inner_impl(x: u32) -> u32 {
    let result = x * x + 1;
    result
}

pub fn mid(x: u32) -> u32 {
    inner_impl(x)
}

pub fn outer(x: u32) -> u32 {
    mid(x)
}
";
        write_fixture(tmp.path(), "src/lib.rs", lib);
        let bloom = BloomFilterCache::default();
        let session = crate::session::Session::default();
        let result = grok("outer", tmp.path(), &bloom, &session, GrokCaps::default()).unwrap();

        // Delegate body is set (outer is a thin wrapper around mid).
        assert!(
            result.delegate_body.is_some(),
            "outer is a thin wrapper — must produce delegate_body"
        );

        let (callee, delegate_text) = result.delegate_body.as_ref().unwrap();
        // The immediate callee is `mid`, not `inner_impl`.
        assert_eq!(
            callee.name, "mid",
            "delegate callee should be 'mid', got {:?}",
            callee.name
        );
        // mid's own body contains only the call to inner_impl.
        assert!(
            delegate_text.contains("inner_impl"),
            "mid's body must contain the inner_impl call, got: {delegate_text:?}"
        );
        // inner_impl's internals (`result = x * x + 1`) must NOT appear —
        // that would indicate two levels of expansion.
        assert!(
            !delegate_text.contains("x * x + 1"),
            "two-level expansion must not occur — inner_impl body must not appear, got: {delegate_text:?}"
        );
    }

    /// A large function (definition span > `WRAPPER_MAX_BODY_LINES`) that happens to
    /// call exactly one internal helper must NOT be treated as a wrapper — even on a
    /// re-grok where the body is dedup-degraded to a short preview. Guards against
    /// measuring the degradable body instead of the true definition span.
    #[test]
    fn thinwrap_large_single_call_fn_not_expanded_even_on_regrok() {
        let mut lib = String::from(
            "pub fn helper(x: u32) -> u32 { x + 1 }\n\npub fn biggish(x: u32) -> u32 {\n",
        );
        // 18 trivial bindings push the span past BODY_DEGRADE_THRESHOLD so the body
        // degrades on re-grok; the lone call is the single internal callee.
        for i in 0..18 {
            let _ = writeln!(lib, "    let v{i} = x;");
        }
        lib.push_str("    helper(v17)\n}\n");

        let tmp = tempfile::tempdir().unwrap();
        write_fixture(tmp.path(), "src/lib.rs", &lib);
        let bloom = BloomFilterCache::default();
        let session = crate::session::Session::default();

        let r1 = grok("biggish", tmp.path(), &bloom, &session, GrokCaps::default()).unwrap();
        assert!(
            r1.delegate_body.is_none(),
            "large fn must not expand on first grok"
        );

        // Re-grok: body is dedup-degraded to a short preview, but the definition
        // span is unchanged (> WRAPPER_MAX_BODY_LINES) so it must still not expand.
        let r2 = grok("biggish", tmp.path(), &bloom, &session, GrokCaps::default()).unwrap();
        assert!(
            r2.delegate_body.is_none(),
            "large fn must not expand on re-grok despite degraded body"
        );
    }

    #[test]
    fn type_method_regression_real_impl_block() {
        // Regression for commit 2f7c448 (fix #61): `Type::method` qualified targets
        // must resolve to the method itself, not return NotFound. The `start_line`
        // assertion confirms the resolver lands on the method inside the impl block.
        let tmp = tempfile::tempdir().unwrap();
        let body = "\
pub struct OutlineCache;

pub struct ParsedFile;

impl OutlineCache {
    pub fn new() -> Self {
        Self
    }

    pub fn get_or_parse(&self, _path: &str) -> Option<ParsedFile> {
        None
    }
}
";
        write_fixture(tmp.path(), "src/cache.rs", body);

        for spec in ["OutlineCache::get_or_parse", "OutlineCache.get_or_parse"] {
            let (target, _, _) = resolve_with_source(spec, tmp.path())
                .unwrap_or_else(|e| panic!("`{spec}` must resolve, got: {e}"));
            assert_eq!(
                target.name, "get_or_parse",
                "`{spec}` must resolve to method `get_or_parse`, not the qualified form"
            );
            // get_or_parse is the 10th line of the fixture (new() occupies lines 6-8);
            // assert the exact line so a wrong resolution to `new` or a stub would fail.
            assert_eq!(
                target.start_line, 10,
                "`{spec}` resolved to line {} — expected get_or_parse at line 10",
                target.start_line
            );
            assert_eq!(
                target.other_def_count, 0,
                "exactly one `get_or_parse` definition in the fixture"
            );
        }
    }

    /// Go package-level `type` and grouped `const` declarations resolve by
    /// name, each to its own spec's line, kind and siblings.
    #[test]
    fn go_multi_name_binding_resolves_without_enclosing_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bindings.go");
        std::fs::write(&path, "package p\nvar y, z = 1, 2\nconst A, B = 3, 4\n").unwrap();
        for (name, line) in [("y", 2), ("z", 2), ("A", 3), ("B", 3)] {
            let (target, _, _) =
                enrich_from_outline(path.clone(), line, name.to_string(), 0).unwrap();
            assert_eq!(target.name, name);
            assert_eq!(target.resolution_note, None);
        }
    }

    #[test]
    fn grok_resolves_go_type_and_grouped_const() {
        let tmp = tempfile::tempdir().unwrap();
        write_fixture(
            tmp.path(),
            "main.go",
            crate::lang::go::GO_DECLARATIONS_FIXTURE,
        );

        let bloom = BloomFilterCache::default();
        let session = crate::session::Session::default();
        for (name, kind, line) in [
            ("Server", OutlineKind::Struct, 9),
            ("StatusActive", OutlineKind::Constant, 4),
        ] {
            let result = grok(name, tmp.path(), &bloom, &session, GrokCaps::default())
                .unwrap_or_else(|e| panic!("grok {name} failed: {e}"));
            assert_eq!(result.target.name, name);
            assert_eq!(result.target.kind, kind, "{name} kind");
            assert_eq!(
                (result.target.start_line, result.target.end_line),
                (line, line),
                "{name} range"
            );
            let sibling_names: Vec<&str> =
                result.siblings.iter().map(|s| s.name.as_str()).collect();
            assert!(
                sibling_names.contains(&"NewServer"),
                "{name}: expected NewServer among siblings, got {sibling_names:?}"
            );
        }
    }
}
