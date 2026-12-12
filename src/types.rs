use std::path::PathBuf;
use std::time::SystemTime;

/// Maximum size of a source file admitted to search and cached parsing.
pub(crate) const MAX_SOURCE_FILE_SIZE: u64 = 1_000_000;

/// What kind of query the user issued.
#[derive(Debug, Clone)]
pub enum QueryType {
    FilePath(PathBuf),
    Glob(String),
    Symbol(String),
    /// Broad concept query — single lowercase word or multi-word phrase
    /// that likely refers to a feature/module/flow rather than an exact symbol.
    Concept(String),
    Content(String),
    /// Slash-wrapped regex: `/pattern/` → regex content search.
    Regex(String),
    /// Path-like query that didn't resolve — try symbol, then content.
    Fallthrough(String),
}

pub use tilth_core::types::{FileType, Lang, OutlineEntry, OutlineKind};

/// What the output contains — shown in the header bracket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewMode {
    Full,
    Outline,
    Signature,
    Keys,
    Empty,
    Generated,
    Minified,
    Section,
    Stripped,
}

impl std::fmt::Display for ViewMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Full => write!(f, "full"),
            Self::Outline => write!(f, "outline"),
            Self::Signature => write!(f, "signature"),
            Self::Keys => write!(f, "keys"),
            Self::Empty => write!(f, "empty"),
            Self::Generated => write!(f, "generated — skipped"),
            Self::Minified => write!(f, "minified — skipped"),
            Self::Section => write!(f, "section"),
            Self::Stripped => write!(f, "stripped"),
        }
    }
}

/// A single search match, carrying enough context for ranking and display.
#[derive(Debug, Clone)]
pub struct Match {
    pub path: PathBuf,
    pub line: u32,
    pub text: String,
    pub is_definition: bool,
    pub exact: bool,
    pub file_lines: u32,
    pub mtime: SystemTime,
    /// Line range of the enclosing definition node (for expand).
    /// Populated by tree-sitter for definitions; None for usages.
    pub def_range: Option<(u32, u32)>,
    /// The defined symbol name (populated from AST during definition detection).
    pub def_name: Option<String>,
    /// Semantic weight for definition kinds. 0 for usages.
    pub def_weight: u16,
    /// The definition is a Markdown heading, independent of the displayed path.
    pub is_markdown_heading: bool,
    /// For impl/implements matches: the trait or interface being implemented.
    /// None for primary definitions and plain usages.
    pub impl_target: Option<String>,
}

/// Assembled search results before formatting.
#[derive(Debug)]
pub struct SearchResult {
    pub code_definitions: usize,
    pub skipped_large: Vec<PathBuf>,
    pub skipped_for: String,
    pub other_owners: Vec<OtherOwner>,
    pub query: String,
    pub scope: PathBuf,
    pub matches: Vec<Match>,
    pub total_found: usize,
    pub definitions: usize,
    pub usages: usize,
    /// The usages are the lines that spell a qualified symbol query's text
    /// (`Engine::run`), so a call of its bare name through a receiver
    /// (`e.run()`) is not among them. False for a bare query and for content
    /// search, whose usages are every line that holds the query.
    pub usages_by_qualified_text: bool,
    /// Pre-cap subfacet counts. Computed in `symbol::search` by faceting the
    /// merged set before truncation; used by the renderer to print
    /// `displayed/total` headings and the per-facet hidden-count tail line.
    pub facet_totals: FacetTotals,
    /// Matches found in each explicit scope before the display cap.
    pub scope_counts: Vec<(PathBuf, usize)>,
    /// Completeness of the requested aggregate. A failed scope or skipped
    /// eligible symbol work makes `total_found` a lower bound.
    pub count_estimate: CountEstimate,
    pub scope_errors: Vec<ScopeError>,
    /// Complete per-physical-file counts for Content and Regex searches.
    pub file_ledger: Option<std::collections::HashMap<PathBuf, FileTotals>>,
    /// Every lexical path admitted for a physical file in this root.
    /// Alias rows may be suppressed before candidate retention, but their
    /// actual ranking observations still contribute during reduction.
    pub alias_paths: std::collections::HashMap<(PathBuf, bool), Vec<PathBuf>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CountEstimate {
    Exact(usize),
    Observed { count: usize },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FileTotals {
    pub hits: usize,
    pub tests: usize,
}

pub use tilth_core::types::ScopeError;

/// Pre-cap counts per subfacet. Defaults to all-zero for callers that don't
/// facet (`content::search`, `regex` paths) — the renderer renders a bare
/// count when displayed == total, so zero totals never surface a header.
#[derive(Debug, Default, Clone, Copy)]
pub struct FacetTotals {
    pub definitions: usize,
    pub implementations: usize,
    pub tests: usize,
    pub usages_local: usize,
    pub usages_cross: usize,
}

pub(crate) use tilth_core::types::is_test_file;

/// Tokens ≈ bytes / 4. Ceiling division, no float.
#[must_use]
pub fn estimate_tokens(byte_len: u64) -> u64 {
    byte_len.div_ceil(4)
}

/// UTF-8 safe string truncation. Never panics on multi-byte characters.
#[must_use]
pub fn truncate_str(s: &str, max: usize) -> &str {
    if s.len() <= max {
        s
    } else {
        &s[..s.floor_char_boundary(max)]
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct OtherOwner {
    pub path: PathBuf,
    pub line: u32,
    pub owner: Option<String>,
}
