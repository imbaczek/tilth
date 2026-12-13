use std::path::PathBuf;
use std::sync::Arc;

use serde_json::Value;

use crate::cache::OutlineCache;
use crate::index::bloom::BloomFilterCache;
use crate::session::Session;

use super::{apply_budget, resolve_scopes};

pub(in crate::mcp) fn tool_search(
    args: &Value,
    cache: &OutlineCache,
    session: &Session,
    bloom: &Arc<BloomFilterCache>,
) -> Result<String, String> {
    search_inner(args, cache, session, bloom)
        .map_err(|error| apply_budget(&error, args.get("budget").and_then(Value::as_u64)))
}

#[expect(
    clippy::too_many_lines,
    reason = "by design: keep the ordered analysis or rendering pipeline together so its state and output contract remain explicit"
)]
fn search_inner(
    args: &Value,
    cache: &OutlineCache,
    session: &Session,
    bloom: &Arc<BloomFilterCache>,
) -> Result<String, String> {
    let similarity = crate::search::similarity::Options::from_args(args)?;
    if args.get("queries").is_some() || args.get("select").is_some() {
        return projected_search(args, cache, session, true);
    }
    let query = args
        .get("query")
        .and_then(|v| v.as_str())
        .ok_or("missing required parameter: query")?;
    let root = args
        .get("root")
        .and_then(|v| v.as_str())
        .map(std::path::Path::new);
    let (scopes, scope_warning) = resolve_scopes(args, root)?;
    let scope_complete = scope_warning.is_none();
    let kind = args
        .get("kind")
        .and_then(|v| v.as_str())
        .unwrap_or("symbol");
    let expand = args
        .get("expand")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(2) as usize;
    let full = args.get("full").and_then(Value::as_bool).unwrap_or(false);
    let page_requested =
        kind != "callers" && (args.get("offset").is_some() || args.get("limit").is_some());
    let offset = crate::listing::Page::from_args(args)?.offset;
    let limit = caller_page_argument(args, "limit", if full { 100 } else { 10 }, 1)?;
    let context_path = search_context(args, root);
    let context = context_path.as_deref();
    let glob = args.get("glob").and_then(|v| v.as_str());
    let budget = args.get("budget").and_then(serde_json::Value::as_u64);

    if kind == "callers" && scopes.len() > 1 {
        return search_callers_scopes(args, query, &scopes, cache, session, bloom);
    }

    // A relative file query may exist in a later scope. Dispatch all such
    // queries through the shared reader before searching their text.
    if kind == "symbol"
        && scopes.len() > 1
        && !query.contains(',')
        && std::path::Path::new(query).is_relative()
        && scopes.iter().any(|scope| scope.join(query).is_file())
    {
        session.record_search(query);
        let listing_page = if page_requested {
            Some(crate::listing::Page::from_args(args)?)
        } else {
            None
        };
        let output = crate::run_expanded_scopes_with_listing(
            query,
            &scopes,
            None,
            budget,
            full,
            expand,
            glob,
            cache,
            full,
            listing_page.map(|page| (page.offset, Some(page.limit))),
        )
        .map_err(|e| e.to_string())?;
        let mut result = scope_warning.unwrap_or_default();
        result.push_str(&output);
        return Ok(if page_requested {
            crate::listing::finish(&read_mcp_navigation(&result), budget)
        } else {
            apply_budget(&result, budget)
        });
    }

    if page_requested && matches!(kind, "symbol" | "content" | "regex") {
        let page = crate::listing::Page::new(offset, limit)?;
        let output = crate::search::paging::search(
            query, kind, &scopes, context, glob, page, cache, session, bloom, expand, budget, true,
        )
        .map_err(|e| e.to_string())?;
        let result = format!("{}{output}", scope_warning.unwrap_or_default());
        // A scope warning can itself make a previously complete page exceed budget.
        let targets: Vec<_> = if kind == "symbol" {
            query
                .split(',')
                .map(str::trim)
                .filter(|q| !q.is_empty())
                .collect()
        } else {
            vec![query]
        };
        let result = if scope_complete {
            crate::search::similarity::append(
                result, &targets, kind, &scopes, context, glob, similarity, page, budget, true,
                false,
            )
        } else {
            result
        };
        return Ok(crate::search::paging::apply_final_budget(&result, budget));
    }

    let mut output = match kind {
        "symbol" => {
            let queries: Vec<&str> = query
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            match queries.len() {
                0 => return Err("missing required parameter: query".into()),
                1 => {
                    session.record_search(queries[0]);
                    if scopes.len() == 1 {
                        crate::search::search_symbol_expanded(
                            queries[0], &scopes[0], cache, session, bloom, expand, context, glob,
                            full, budget,
                        )
                    } else {
                        crate::search::search_symbol_scopes_expanded(
                            queries[0], &scopes, cache, session, bloom, expand, context, glob,
                            full, budget,
                        )
                    }
                }
                2..=5 => {
                    for q in &queries {
                        session.record_search(q);
                    }
                    if scopes.len() == 1 {
                        crate::search::search_multi_symbol_expanded(
                            &queries, &scopes[0], cache, session, bloom, expand, context, glob,
                            full, budget,
                        )
                    } else {
                        crate::search::search_multi_symbol_scopes_expanded(
                            &queries, &scopes, cache, session, bloom, expand, context, glob, full,
                            budget,
                        )
                    }
                }
                _ => {
                    return Err(format!(
                        "multi-symbol search limited to 5 queries (got {})",
                        queries.len()
                    ))
                }
            }
        }
        "content" => {
            session.record_search(query);
            if scopes.len() == 1 {
                crate::search::search_content_expanded(
                    query, &scopes[0], cache, session, expand, context, glob, full, budget,
                )
            } else {
                crate::search::search_content_scopes_expanded(
                    query, &scopes, cache, session, expand, context, glob, full, budget,
                )
            }
        }
        "regex" => {
            session.record_search(query);
            if scopes.len() == 1 {
                let result =
                    crate::search::content::search(query, &scopes[0], true, context, glob, full)
                        .map_err(|e| e.to_string())?;
                crate::search::format_raw_result(&result, cache)
            } else {
                crate::search::search_regex_scopes_expanded(
                    query, &scopes, cache, session, expand, context, glob, full, budget,
                )
            }
        }
        "callers" => {
            let targets: Vec<&str> = query
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            match targets.len() {
                0 => return Err("missing required parameter: query".into()),
                1 => {
                    session.record_search(targets[0]);
                    crate::search::callers::search_callers_page(
                        targets[0],
                        &scopes[0],
                        bloom,
                        expand,
                        context,
                        glob,
                        (offset, limit),
                    )
                }
                2..=5 => {
                    for t in &targets {
                        session.record_search(t);
                    }
                    crate::search::callers::search_callers_multi_page(
                        &targets,
                        &scopes[0],
                        bloom,
                        expand,
                        context,
                        glob,
                        (offset, limit),
                    )
                }
                _ => {
                    return Err(format!(
                        "multi-target callers search limited to 5 queries (got {})",
                        targets.len()
                    ))
                }
            }
        }
        _ => {
            return Err(format!(
                "unknown search kind: {kind}. Use: symbol, content, regex, callers"
            ))
        }
    }
    .map_err(|e| e.to_string())?;

    crate::search::similarity::strip_generated_token_footer(&mut output);
    let mut result = scope_warning.unwrap_or_default();
    if kind == "callers" {
        result.push_str(&output);
        let budget = budget.unwrap_or(crate::budget::DEFAULT_BUDGET);
        return Ok(finish_callers_response(&result, budget));
    }
    result.push_str(&output);
    let targets: Vec<_> = if kind == "symbol" {
        query
            .split(',')
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .collect()
    } else {
        vec![query]
    };
    let page = crate::listing::Page::new(offset, limit)?;
    let result = if scope_complete {
        crate::search::similarity::append(
            result, &targets, kind, &scopes, context, glob, similarity, page, budget, true, false,
        )
    } else {
        result
    };
    Ok(apply_budget(&result, budget))
}

pub(in crate::mcp) fn projected_search(
    args: &Value,
    cache: &OutlineCache,
    session: &Session,
    mcp_navigation: bool,
) -> Result<String, String> {
    if args
        .get("expand")
        .and_then(Value::as_u64)
        .is_some_and(|n| n > 0)
    {
        return Err(
            "literal batches and projections do not expand source; omit expand or use expand=0"
                .into(),
        );
    }
    let queries = if let Some(value) = args.get("queries") {
        if args.get("query").is_some() {
            return Err("query and queries are mutually exclusive".into());
        }
        value
            .as_array()
            .ok_or("queries must be an array of strings")?
            .iter()
            .map(|q| {
                q.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| "queries must contain strings".to_string())
            })
            .collect::<Result<Vec<_>, _>>()?
    } else {
        let query = args
            .get("query")
            .and_then(Value::as_str)
            .ok_or("missing query or queries")?;
        if args.get("kind").and_then(Value::as_str).unwrap_or("symbol") == "symbol" {
            query.split(',').map(str::trim).map(str::to_owned).collect()
        } else {
            vec![query.to_owned()]
        }
    };
    let select = args
        .get("select")
        .map(|v| v.as_str().ok_or("select must be a string"))
        .transpose()?;
    let root = args
        .get("root")
        .and_then(Value::as_str)
        .map(std::path::Path::new);
    let (scopes, warning) = resolve_scopes(args, root)?;
    let similarity = crate::search::similarity::Options::from_args(args)?;
    let kind = args.get("kind").and_then(Value::as_str).unwrap_or("symbol");
    let full = args.get("full").and_then(Value::as_bool).unwrap_or(false);
    let page = crate::listing::Page::new(
        crate::listing::Page::from_args(args)?.offset,
        caller_page_argument(args, "limit", if full { 100 } else { 10 }, 1)?,
    )?;
    let budget = args.get("budget").and_then(Value::as_u64);
    let context_path = search_context(args, root);
    let context = context_path.as_deref();
    for query in &queries {
        session.record_search(query);
    }
    let output = crate::search::projection::run(
        &queries,
        kind,
        select,
        &scopes,
        context,
        args.get("glob").and_then(Value::as_str),
        page,
        budget,
        mcp_navigation,
        cache,
    )
    .map_err(|e| e.to_string())?;
    let output = if warning.is_none() {
        let targets: Vec<_> = queries.iter().map(String::as_str).collect();
        crate::search::similarity::append(
            output,
            &targets,
            kind,
            &scopes,
            context,
            args.get("glob").and_then(Value::as_str),
            similarity,
            page,
            budget,
            mcp_navigation,
            false,
        )
    } else {
        output
    };
    Ok(crate::listing::finish(
        &format!("{}{output}", warning.unwrap_or_default()),
        budget,
    ))
}

fn search_context(args: &Value, root: Option<&std::path::Path>) -> Option<PathBuf> {
    let context = std::path::Path::new(args.get("context")?.as_str()?);
    if context.is_absolute() {
        return Some(context.to_path_buf());
    }
    let base = root
        .filter(|root| root.is_absolute())
        .map(std::path::Path::to_path_buf)
        .or_else(|| crate::config::launch_dir().ok())?;
    Some(base.join(context))
}

fn search_callers_scopes(
    args: &Value,
    query: &str,
    scopes: &[PathBuf],
    cache: &OutlineCache,
    session: &Session,
    bloom: &Arc<BloomFilterCache>,
) -> Result<String, String> {
    let targets: Vec<_> = query
        .split(',')
        .map(str::trim)
        .filter(|target| !target.is_empty())
        .collect();
    if targets.is_empty() {
        return Err("missing required parameter: query".into());
    }
    if targets.len() > 5 {
        return Err(format!(
            "multi-target callers search limited to 5 queries (got {})",
            targets.len()
        ));
    }
    let mut outputs = Vec::new();
    let mut failures = Vec::new();
    let mut successes = 0;
    for scope in scopes {
        let mut scoped_args = args.clone();
        let object = scoped_args
            .as_object_mut()
            .ok_or("expected object arguments")?;
        object.remove("scopes");
        object.insert(
            "scope".into(),
            Value::String(scope.to_string_lossy().into_owned()),
        );
        // Apply a single response budget after combining per-scope pages.
        object.insert("budget".into(), Value::from(crate::budget::DEFAULT_BUDGET));
        let output = match search_inner(&scoped_args, cache, session, bloom) {
            Ok(output) => {
                successes += 1;
                output
            }
            Err(error) => {
                failures.push(error.clone());
                format!("scope error: {error}")
            }
        };
        outputs.push(format!(
            "## Scope: {}\n{output}",
            tilth_core::shown::path(&scope)
        ));
    }
    if successes == 0 {
        return Err(failures.join("\n"));
    }
    let output = format!(
        "Caller pagination applies independently to each scope.\n\n{}",
        outputs.join("\n\n")
    );
    let budget = args
        .get("budget")
        .and_then(Value::as_u64)
        .unwrap_or(crate::budget::DEFAULT_BUDGET);
    Ok(finish_callers_response(&output, budget))
}

fn finish_callers_response(output: &str, budget: u64) -> String {
    let formatted = caller_mcp_navigation(output);
    let safe = crate::prepare_callers_output_budget(&formatted, budget);
    crate::budget::apply(&caller_mcp_navigation(&safe), budget)
}

/// File queries share the CLI reader, so adapt continuation patches before budgeting.
fn read_mcp_navigation(output: &str) -> String {
    output
        .lines()
        .map(|line| {
            if let Some(rest) = line.strip_prefix("> Next page: --offset ") {
                let parts: Vec<_> = rest.split_whitespace().collect();
                if let (Some(offset), Some(limit)) = (
                    parts.first().and_then(|value| value.parse::<usize>().ok()),
                    parts.get(2).and_then(|value| value.parse::<usize>().ok()),
                ) {
                    return format!(
                        "> Next page: {} (keep query, scopes and filters unchanged).",
                        serde_json::json!({"offset":offset,"limit":limit})
                    );
                }
            }
            line.to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Validate rather than silently ignoring malformed paging values.
fn caller_page_argument(
    args: &Value,
    name: &str,
    default: usize,
    minimum: usize,
) -> Result<usize, String> {
    let Some(value) = args.get(name) else {
        return Ok(default);
    };
    let value = value
        .as_u64()
        .and_then(|value| usize::try_from(value).ok())
        .ok_or_else(|| format!("{name} must be an integer >= {minimum} that fits this platform"))?;
    if value < minimum {
        return Err(format!("{name} must be an integer >= {minimum}"));
    }
    Ok(value)
}

/// Navigation is rendered once by callers; MCP exposes JSON argument syntax.
fn caller_mcp_navigation(output: &str) -> String {
    use std::fmt::Write as _;
    let mut result = String::new();
    for line in output.lines() {
        if line.starts_with("> Showing call sites ") {
            if let Some((prefix, rest)) = line.split_once("Next page: --offset ") {
                if let Some((offset, rest)) = rest.split_once(" --limit ") {
                    if let Some((limit, suffix)) = rest.split_once(' ') {
                        if let (Ok(offset), Ok(limit)) =
                            (offset.parse::<usize>(), limit.parse::<usize>())
                        {
                            result.push_str(prefix);
                            let _ = write!(
                                result,
                                "Next page: {} {suffix}",
                                serde_json::json!({"offset":offset,"limit":limit})
                            );
                            result.push('\n');
                            continue;
                        }
                    }
                }
            }
        } else if line.starts_with("> Budget may truncate this page. Retry --offset ") {
            if let Some((offset, _)) = line
                .strip_prefix("> Budget may truncate this page. Retry --offset ")
                .and_then(|rest| rest.split_once(' '))
            {
                if let Ok(offset) = offset.parse::<usize>() {
                    let _ = writeln!(result, "> Budget may truncate this page. Retry {} with a smaller limit before advancing.", serde_json::json!({"offset":offset}));
                    continue;
                }
            }
        }
        result.push_str(line);
        result.push('\n');
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caller_mcp_pages_cover_single_and_multiple_targets() {
        use std::fmt::Write as _;
        let root = tempfile::tempdir().unwrap();
        let source = (0..125).fold(String::new(), |mut source, i| {
            writeln!(source, "fn caller{i:03}() {{ hot(); cold(); }}").unwrap();
            source
        });
        std::fs::write(root.path().join("calls.rs"), source).unwrap();
        let cache = OutlineCache::new();
        let session = Session::new();
        let bloom = Arc::new(BloomFilterCache::new());
        for query in ["hot", "hot,cold"] {
            let run = |offset: usize, limit: Option<usize>| {
                let mut args = serde_json::json!({"query":query,"kind":"callers","scope":root.path(),"full":true,"expand":0,"offset":offset});
                if let Some(limit) = limit {
                    args["limit"] = limit.into();
                }
                tool_search(&args, &cache, &session, &bloom).unwrap()
            };
            let targets = if query.contains(',') { 2 } else { 1 };
            let first = run(0, None);
            let second = run(100, None);
            assert_eq!(first.matches("[caller:").count(), 100 * targets, "{first}");
            assert_eq!(second.matches("[caller:").count(), 25 * targets, "{second}");
            assert!(
                first.contains("\"offset\":100") && first.contains("\"limit\":100"),
                "{first}"
            );
            assert!(!first.contains("--offset"), "{first}");
            assert_eq!(
                second.matches("101-125 of 125").count(),
                targets,
                "{second}"
            );
            for i in 0..125 {
                let label = format!("[caller: caller{i:03}]");
                assert_eq!(
                    first.matches(&label).count() + second.matches(&label).count(),
                    targets,
                    "{label}"
                );
            }
            assert_eq!(run(120, Some(3)).matches("[caller:").count(), 3 * targets);
            assert!(!run(125, None).contains("[caller:"));
            assert!(!run(usize::MAX, Some(usize::MAX)).contains("[caller:"));
            assert_eq!(
                run(120, Some(usize::MAX)).matches("[caller:").count(),
                5 * targets
            );
        }
        let args = serde_json::json!({"query":"hot,cold,hot","kind":"callers","scope":root.path(),"offset":2,"limit":3,"expand":0});
        let output = tool_search(&args, &cache, &session, &bloom).unwrap();
        assert_eq!(output.matches("[caller:").count(), 6);
        assert_eq!(output.matches("3-5 of 125").count(), 2);
    }

    #[test]
    fn mcp_pagination_validates_arguments_for_every_search_kind() {
        let root = tempfile::tempdir().unwrap();
        let cache = OutlineCache::new();
        let session = Session::new();
        let bloom = Arc::new(BloomFilterCache::new());
        for (name, value) in [
            ("offset", serde_json::json!(1.5)),
            ("offset", serde_json::json!("1")),
            ("offset", Value::Null),
            ("limit", serde_json::json!(0)),
            ("limit", serde_json::json!(-1)),
            ("limit", serde_json::json!(1.5)),
            ("limit", serde_json::json!(true)),
            ("limit", Value::Null),
        ] {
            for kind in ["callers", "symbol", "content", "regex"] {
                let mut args = serde_json::json!({"query":"hot","kind":kind,"scope":root.path()});
                args[name] = value.clone();
                let error = tool_search(&args, &cache, &session, &bloom).unwrap_err();
                assert!(error.contains(name), "{error}");
            }
        }
        for kind in ["symbol", "content", "regex"] {
            for name in ["offset", "limit"] {
                let mut args = serde_json::json!({"query":"hot","kind":kind,"scope":root.path()});
                args[name] = 1.into();
                let output = tool_search(&args, &cache, &session, &bloom).unwrap();
                assert!(output.contains("Showing matches"), "{output}");
                assert!(!output.contains("offset and limit ignored"), "{output}");
            }
        }
    }

    #[test]
    fn caller_mcp_budget_retries_current_page_with_json_arguments() {
        use std::fmt::Write as _;
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("calls.rs"),
            (0..125).fold(String::new(), |mut source, i| {
                writeln!(source, "fn caller{i:03}() {{ hot(); cold(); }}").unwrap();
                source
            }),
        )
        .unwrap();
        let cache = OutlineCache::new();
        let session = Session::new();
        let bloom = Arc::new(BloomFilterCache::new());
        for query in ["hot", "hot,cold"] {
            let args = serde_json::json!({"query":query,"kind":"callers","scope":root.path(),"offset":10,"limit":100,"expand":0,"budget":150});
            let output = tool_search(&args, &cache, &session, &bloom).unwrap();
            assert!(
                output.contains("Retry") && output.contains("\"offset\":10"),
                "{output}"
            );
            assert!(
                !output.contains("Next page:") && !output.contains("--offset"),
                "{output}"
            );
            assert!(output.trim_end().len().div_ceil(4) <= 150, "{output}");
        }
    }

    #[test]
    fn caller_search_preserves_rare_targets_context_and_totals_before_display_caps() {
        use std::fmt::Write as _;
        let root = tempfile::tempdir().unwrap();
        for file in 0..25 {
            let mut source = String::new();
            for i in 0..25 {
                writeln!(source, "fn caller_{file}_{i}() {{ hot(); }}").unwrap();
            }
            std::fs::write(root.path().join(format!("part{file:02}.rs")), source).unwrap();
        }
        let preferred = root.path().join("zz_preferred.rs");
        std::fs::write(
            &preferred,
            format!("fn late() {{ hot(); cold(); }}\n//{}", "x".repeat(500_001)),
        )
        .unwrap();
        let cache = OutlineCache::new();
        let session = Session::new();
        let bloom = Arc::new(BloomFilterCache::new());
        for full in [false, true] {
            let args = serde_json::json!({"query": "hot,cold", "kind": "callers", "scope": root.path(), "context": preferred, "expand": 0, "full": full});
            let result = tool_search(&args, &cache, &session, &bloom).unwrap();
            assert!(
                result.contains("— 626 call sites") && result.contains("— 1 call site"),
                "{result}"
            );
            assert_eq!(
                result.matches("[caller:").count(),
                if full { 101 } else { 11 },
                "{result}"
            );
            assert!(
                result
                    .lines()
                    .find(|line| line.starts_with("## "))
                    .unwrap()
                    .contains("zz_preferred.rs:1 [caller: late]"),
                "{result}"
            );
            assert_eq!(
                tool_search(&args, &cache, &session, &bloom).unwrap(),
                result
            );
            let args = serde_json::json!({"query": "hot,cold", "kind": "callers", "scope": root.path(), "context": preferred, "expand": 0, "full": full, "glob": "zz_preferred.rs"});
            let result = tool_search(&args, &cache, &session, &bloom).unwrap();
            assert_eq!(result.matches("— 1 call site").count(), 2, "{result}");
            assert_eq!(result.matches("[caller:").count(), 2, "{result}");
            let args = serde_json::json!({"query": "hot", "kind": "callers", "scope": root.path(), "expand": 0, "full": full, "budget": 80});
            let limited = tool_search(&args, &cache, &session, &bloom).unwrap();
            assert!(
                limited.contains("— 626 call sites") && limited.contains("budget: 80"),
                "{limited}"
            );
        }
    }

    #[test]
    fn explicit_content_and_regex_search_named_file_text() {
        let tmp = tempfile::tempdir().unwrap();
        let first = tmp.path().join("first");
        let second = tmp.path().join("second");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        std::fs::write(first.join("foo.rs"), "pub fn from_file() {}\n").unwrap();
        std::fs::write(second.join("bar.rs"), "// foo.rs referenced here\n").unwrap();
        for (kind, query) in [("content", "foo.rs"), ("regex", "foo[.]rs")] {
            let args = serde_json::json!({
                "query": query, "kind": kind, "root": tmp.path(),
                "scopes": ["first", "second"]
            });
            let out = tool_search(
                &args,
                &OutlineCache::new(),
                &Session::new(),
                &Arc::new(BloomFilterCache::new()),
            )
            .unwrap();
            assert!(out.contains("bar.rs"), "{kind}: {out}");
        }
    }

    #[test]
    fn multi_scope_file_query_reads_file_without_searching_other_scope_text() {
        let tmp = tempfile::tempdir().unwrap();
        let first = tmp.path().join("first");
        let second = tmp.path().join("second");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        std::fs::write(first.join("foo.rs"), "pub fn from_file() {}\n").unwrap();
        std::fs::write(second.join("bar.rs"), "// foo.rs referenced here\n").unwrap();
        let args = serde_json::json!({
            "query": "foo.rs", "root": tmp.path(), "scopes": ["first", "second"]
        });
        let out = tool_search(
            &args,
            &OutlineCache::new(),
            &Session::new(),
            &Arc::new(BloomFilterCache::new()),
        )
        .unwrap();
        assert!(out.contains("from_file"), "{out}");
        assert!(!out.contains("referenced here"), "{out}");
    }

    #[test]
    fn missing_multi_scope_does_not_fall_back_to_root() {
        let tmp = tempfile::tempdir().unwrap();
        let valid = tmp.path().join("valid");
        std::fs::create_dir_all(&valid).unwrap();
        std::fs::write(valid.join("lib.rs"), "pub fn needle() {}\n").unwrap();
        std::fs::write(tmp.path().join("root.rs"), "pub fn needle() {}\n").unwrap();
        let args = serde_json::json!({
            "query": "needle", "root": tmp.path(), "scopes": ["valid", "missing"]
        });
        let out = tool_search(
            &args,
            &OutlineCache::new(),
            &Session::new(),
            &Arc::new(BloomFilterCache::new()),
        )
        .unwrap();
        assert!(out.contains("lib.rs"), "{out}");
        assert!(!out.contains("root.rs"), "{out}");
        assert!(out.contains("missing"), "{out}");
    }
    use crate::cache::OutlineCache;
    use crate::index::bloom::BloomFilterCache;
    use crate::session::Session;

    /// Regression: `kind=callers` with a comma query must search each target
    /// separately, not for a literal symbol named "alpha,beta". Before the
    /// comma-split arm this returned an empty no-callers message.
    #[test]
    fn callers_comma_query_finds_both_targets() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("lib.rs"),
            "fn alpha() {}\n\
             fn beta() {}\n\
             fn uses_alpha() { alpha(); }\n\
             fn uses_beta() { beta(); }\n",
        )
        .unwrap();

        let cache = OutlineCache::new();
        let session = Session::new();
        let bloom = std::sync::Arc::new(BloomFilterCache::new());
        let args = serde_json::json!({
            "query": "alpha,beta",
            "kind": "callers",
            "scope": tmp.path().to_str().unwrap(),
        });

        let out = tool_search(&args, &cache, &session, &bloom).unwrap();

        // Both targets must be reported with a real call site, not a single
        // literal "alpha,beta" lookup that finds nothing. Header uses the
        // unified single-target shape: `# Callers of "<target>" in <scope>`.
        assert!(
            out.contains("Callers of \"alpha\""),
            "missing alpha section: {out}"
        );
        assert!(
            out.contains("Callers of \"beta\""),
            "missing beta section: {out}"
        );
        assert!(
            out.contains("uses_alpha"),
            "alpha call site not found: {out}"
        );
        assert!(out.contains("uses_beta"), "beta call site not found: {out}");
        // The literal combined string must never be searched as one symbol.
        assert!(
            !out.contains("\"alpha,beta\""),
            "comma query was treated as a literal symbol: {out}"
        );
    }

    /// Regression for the duplicate-target render bug: query "alpha,alpha"
    /// must still report alpha's call site once, not render an empty
    /// no-callers section on the second occurrence after the first consumed
    /// the matched bucket.
    #[test]
    fn callers_duplicate_target_does_not_render_empty_section() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("lib.rs"),
            "fn alpha() {}\n\
             fn uses_alpha() { alpha(); }\n",
        )
        .unwrap();

        let cache = OutlineCache::new();
        let session = Session::new();
        let bloom = std::sync::Arc::new(BloomFilterCache::new());
        let args = serde_json::json!({
            "query": "alpha,alpha",
            "kind": "callers",
            "scope": tmp.path().to_str().unwrap(),
        });

        let out = tool_search(&args, &cache, &session, &bloom).unwrap();

        assert!(
            out.contains("uses_alpha"),
            "alpha call site not found: {out}"
        );
        // The duplicate must collapse to a single section: no no-callers
        // message should appear — that is what the second occurrence rendered
        // before the dedupe consumed the bucket on the first pass.
        assert!(
            !out.contains("no call sites") && !out.contains("no direct call sites"),
            "duplicate target rendered a false no-callers section: {out}"
        );
    }

    /// HIGH finding from PR review: the multi-target path must not silently
    /// drop the single-target path's "Adaptive 2nd-hop impact analysis".
    /// `alpha` is called by exactly `IMPACT_FANOUT_THRESHOLD`-or-fewer unique
    /// functions (one: `uses_alpha`), which are themselves called by
    /// `hop2_alpha` — so the 2-target search "alpha,beta" must show a 2nd-hop
    /// section for the alpha bucket, same as a lone `callers("alpha")` would.
    #[test]
    fn callers_multi_target_includes_second_hop_impact_per_bucket() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("lib.rs"),
            "fn alpha() {}\n\
             fn beta() {}\n\
             fn uses_alpha() { alpha(); }\n\
             fn hop2_alpha() { uses_alpha(); }\n\
             fn uses_beta() { beta(); }\n",
        )
        .unwrap();

        let cache = OutlineCache::new();
        let session = Session::new();
        let bloom = std::sync::Arc::new(BloomFilterCache::new());

        // Single-target baseline: what callers("alpha") alone produces.
        let single_args = serde_json::json!({
            "query": "alpha",
            "kind": "callers",
            "scope": tmp.path().to_str().unwrap(),
        });
        let single_out = tool_search(&single_args, &cache, &session, &bloom).unwrap();
        assert!(
            single_out.contains("impact (2nd hop)"),
            "single-target baseline should show 2nd-hop impact: {single_out}"
        );
        assert!(single_out.contains("hop2_alpha"));

        // Multi-target: "alpha,beta" must not omit what a lone "alpha" search
        // would show for the alpha bucket.
        let multi_args = serde_json::json!({
            "query": "alpha,beta",
            "kind": "callers",
            "scope": tmp.path().to_str().unwrap(),
        });
        let multi_out = tool_search(&multi_args, &cache, &session, &bloom).unwrap();
        assert!(
            multi_out.contains("impact (2nd hop)"),
            "multi-target alpha bucket dropped the 2nd-hop impact section: {multi_out}"
        );
        assert!(
            multi_out.contains("hop2_alpha"),
            "multi-target alpha bucket missing the hop-2 caller: {multi_out}"
        );
    }

    /// MED finding from PR review: single- and multi-target output must use
    /// the same header shape for the same target — the review found multi
    /// diverging into a `## callers of "foo"` / `### path:line` style while
    /// single used `# Callers of "foo" in <scope> — N call site(s)` /
    /// `## path:line`. A caller diffing single vs. one bucket of multi should
    /// see the identical shape (same target, same scope, same one hit).
    #[test]
    fn callers_multi_target_header_matches_single_target_shape() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("lib.rs"),
            "fn alpha() {}\n\
             fn beta() {}\n\
             fn uses_alpha() { alpha(); }\n\
             fn uses_beta() { beta(); }\n",
        )
        .unwrap();

        let cache = OutlineCache::new();
        let session = Session::new();
        let bloom = std::sync::Arc::new(BloomFilterCache::new());

        let single_args = serde_json::json!({
            "query": "alpha",
            "kind": "callers",
            "scope": tmp.path().to_str().unwrap(),
        });
        let single_out = tool_search(&single_args, &cache, &session, &bloom).unwrap();

        let multi_args = serde_json::json!({
            "query": "alpha,beta",
            "kind": "callers",
            "scope": tmp.path().to_str().unwrap(),
        });
        let multi_out = tool_search(&multi_args, &cache, &session, &bloom).unwrap();

        // Top-level bucket header: same "# Callers of ... — N call site(s)" shape.
        assert!(
            single_out.contains("# Callers of \"alpha\""),
            "single-target header shape missing: {single_out}"
        );
        assert!(
            multi_out.contains("# Callers of \"alpha\""),
            "multi-target alpha bucket must render the single-target header shape, \
             not a divergent '## callers of' shape: {multi_out}"
        );
        assert!(
            single_out.contains("1 call site"),
            "single-target count phrase missing: {single_out}"
        );
        assert!(
            multi_out.contains("1 call site"),
            "multi-target alpha bucket must render the same count phrase: {multi_out}"
        );

        // Call-site sub-header: same "## path:line [caller: name]" shape,
        // not multi's divergent "### path:line [caller: name]".
        assert!(
            single_out.contains("[caller: uses_alpha]"),
            "single-target caller label missing: {single_out}"
        );
        assert!(
            multi_out.contains("[caller: uses_alpha]"),
            "multi-target alpha bucket must render the same caller label: {multi_out}"
        );
        assert!(
            !multi_out.contains("### lib.rs"),
            "multi-target must use single-target's '##' sub-header level, not '###': {multi_out}"
        );
    }

    /// MED finding from PR review: `BATCH_EARLY_QUIT` (50 raw matches) is a
    /// walk-wide budget shared by every target in a batch search. The walker
    /// (`find_callers_batch`) checks this budget once per **file** visited
    /// (an `AtomicUsize` compared before each file read — see
    /// `src/search/callers.rs`'s `found_count.load(..) >= early_quit_threshold`
    /// gate), so it only starves later files, not later matches within one
    /// already-open file. To reproduce real starvation this test spreads 60
    /// `alpha` call sites across 60 separate files (one call site per file:
    /// `a_00.rs`..`a_59.rs`) — comfortably above the un-scaled 50-match
    /// walk-wide budget — and puts `beta`'s lone call site in a file that
    /// sorts after all of them (`z_beta.rs`). With an unscaled budget the
    /// walk can quit after visiting ~50 of the `a_*.rs` files, before
    /// `z_beta.rs` is ever read, starving beta entirely. Scaling the budget
    /// by target count (2x for 2 targets = 100) gives the walk enough
    /// headroom to reach `z_beta.rs`.
    #[test]
    fn callers_multi_target_later_target_not_starved_by_hit_rich_earlier_target() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("defs.rs"), "fn alpha() {}\nfn beta() {}\n").unwrap();
        for i in 0..60 {
            std::fs::write(
                tmp.path().join(format!("a_{i:02}.rs")),
                format!("fn uses_alpha_{i}() {{ alpha(); }}\n"),
            )
            .unwrap();
        }
        // Sorts after every "a_*.rs" file — only reached if the walk's
        // early-quit budget has enough headroom to visit all 61 prior files.
        std::fs::write(tmp.path().join("z_beta.rs"), "fn uses_beta() { beta(); }\n").unwrap();

        let cache = OutlineCache::new();
        let session = Session::new();
        let bloom = std::sync::Arc::new(BloomFilterCache::new());
        let args = serde_json::json!({
            "query": "alpha,beta",
            "kind": "callers",
            "scope": tmp.path().to_str().unwrap(),
        });

        let out = tool_search(&args, &cache, &session, &bloom).unwrap();

        assert!(
            out.contains("uses_beta"),
            "beta call site starved by alpha's hit-rich budget consumption \
             (early-quit budget was not scaled by target count): {out}"
        );
    }

    #[test]
    fn scopes_symbol_search_combines_results_without_scope_wrappers() {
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

        let cache = OutlineCache::new();
        let session = Session::new();
        let bloom = Arc::new(BloomFilterCache::new());
        let args = serde_json::json!({
            "query": "target",
            "kind": "symbol",
            "root": tmp.path().to_str().unwrap(),
            "scopes": ["earlier", "later"],
            "expand": 0,
        });

        let out = tool_search(&args, &cache, &session, &bloom).unwrap();

        assert!(
            !out.contains("# Scope:"),
            "combined search should not render per-scope wrappers: {out}"
        );
        let scope_header = format!(
            "in scopes [{} (1), {} (1)]",
            tilth_core::shown::path(&earlier.canonicalize().unwrap()),
            tilth_core::shown::path(&later.canonicalize().unwrap())
        );
        assert!(
            out.contains(&scope_header),
            "combined search should report the requested scopes: {out}"
        );
        let out = out.replace('\\', "/");
        let def_pos = out.find("later/lib.rs").expect("missing later definition");
        let usage_pos = out.find("earlier/usage.rs").expect("missing earlier usage");
        assert!(
            def_pos < usage_pos,
            "later-scope definition should rank before earlier usage: {out}"
        );
    }

    #[test]
    fn scopes_rejects_simultaneous_scope_and_scopes() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = OutlineCache::new();
        let session = Session::new();
        let bloom = Arc::new(BloomFilterCache::new());
        let args = serde_json::json!({
            "query": "target",
            "scope": tmp.path().to_str().unwrap(),
            "scopes": [tmp.path().to_str().unwrap()],
        });

        let err = tool_search(&args, &cache, &session, &bloom).unwrap_err();

        assert!(
            err.contains("scope") && err.contains("scopes"),
            "error should name conflicting fields: {err}"
        );
    }

    #[test]
    fn scopes_callers_search_each_scope() {
        let tmp = tempfile::tempdir().unwrap();
        for name in ["one", "two"] {
            std::fs::create_dir(tmp.path().join(name)).unwrap();
            std::fs::write(
                tmp.path().join(name).join("call.rs"),
                format!("fn {name}() {{ target(); }}\n"),
            )
            .unwrap();
        }
        let out = run_search(
            &serde_json::json!({"query":"target", "kind":"callers", "root":tmp.path(), "scopes":["one", "two"]}),
        );
        assert!(
            out.contains("[caller: one]") && out.contains("[caller: two]"),
            "{out}"
        );
        assert!(out.contains("independently to each scope"), "{out}");
    }

    #[test]
    fn scopes_multi_symbol_shares_expand_budget_across_queries() {
        let tmp = tempfile::tempdir().unwrap();
        let one = tmp.path().join("one");
        let two = tmp.path().join("two");
        std::fs::create_dir_all(&one).unwrap();
        std::fs::create_dir_all(&two).unwrap();
        let source = "pub fn alpha() {}\nfn use_alpha() { alpha(); }\npub fn beta() {}\nfn use_beta() { beta(); }\n";
        std::fs::write(one.join("lib.rs"), source).unwrap();
        std::fs::write(two.join("lib.rs"), source).unwrap();

        let cache = OutlineCache::new();
        let session = Session::new();
        let bloom = Arc::new(BloomFilterCache::new());
        let args = serde_json::json!({
            "query": "alpha,beta",
            "kind": "symbol",
            "root": tmp.path().to_str().unwrap(),
            "scopes": ["one", "two"],
            "expand": 1,
        });

        let out = tool_search(&args, &cache, &session, &bloom).unwrap();
        let expanded_blocks = out
            .lines()
            .filter(|line| line.starts_with("```") && *line != "```")
            .count();
        assert_eq!(
            expanded_blocks, 2,
            "expand slots should be shared across query sections: {out}"
        );
    }

    #[test]
    fn multi_symbol_zero_expand_keeps_mcp_adapter_policy() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("lib.rs"),
            "pub fn alpha() {}\npub fn beta() {}\n",
        )
        .unwrap();
        let args = serde_json::json!({
            "query": "alpha,beta",
            "kind": "symbol",
            "root": tmp.path().to_str().unwrap(),
            "expand": 0,
        });
        let out = tool_search(
            &args,
            &OutlineCache::new(),
            &Session::new(),
            &Arc::new(BloomFilterCache::new()),
        )
        .unwrap();
        assert!(out.contains("# Search: \"alpha\""), "{out}");
        assert!(out.contains("# Search: \"beta\""), "{out}");
        assert!(!out.contains("```"), "{out}");
    }

    #[test]
    fn one_root_regex_keeps_mcp_expansion() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("lib.rs"),
            "fn alpha42() {\n    println!(\"alpha42\");\n}\n",
        )
        .unwrap();
        let args = serde_json::json!({
            "query": "alpha[0-9]+",
            "kind": "regex",
            "root": tmp.path().to_str().unwrap(),
            "expand": 2,
            "scope": ".",
        });
        let out = tool_search(
            &args,
            &OutlineCache::new(),
            &Session::new(),
            &Arc::new(BloomFilterCache::new()),
        )
        .unwrap();
        assert!(out.contains("alpha42"), "{out}");
        assert!(out.contains("lib.rs:1"), "{out}");
        assert!(out.contains("lib.rs:2"), "{out}");
    }

    /// WHY: the require-root discipline fires ONLY when a caller EXPLICITLY
    /// passes a relative scope/path without an absolute root. A bare
    /// `tilth_search(query)` call with no scope is the default flow of every
    /// session and must keep working exactly as it does on main — refusing
    /// here would break every session's default search. This inverts the PR's
    /// original (too strict) assertion.
    ///
    /// Asserts only `is_ok()`, not the response body: the body is real search
    /// output over whatever tree the test runs in (including this very source
    /// file), so substring-matching it is not a reliable way to detect a
    /// require-root refusal. `resolve_scope`'s own unit tests in
    /// `mcp::tools::tests` already pin the exact refusal-vs-default-cwd
    /// behavior directly; this test only pins that `tool_search` propagates
    /// success through to its caller instead of swallowing it into an error.
    #[test]
    fn no_scope_no_root_defaults_to_cwd() {
        let cache = OutlineCache::new();
        let session = Session::new();
        let bloom = Arc::new(BloomFilterCache::new());
        let args = serde_json::json!({ "query": "anything_unlikely_to_match_zzz" });
        let result = tool_search(&args, &cache, &session, &bloom);
        assert!(
            result.is_ok(),
            "bare search must default to cwd, not refuse: {result:?}"
        );
    }

    #[test]
    fn multi_scope_file_arguments_combine_without_duplicate_matches() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("src")).unwrap();
        std::fs::write(root.path().join("src/file.rs"), "fn target() {}\n").unwrap();
        let out = run_search(
            &serde_json::json!({"query":"target", "root":root.path(), "scopes":["src", "src/file.rs"]}),
        );
        assert_eq!(out.matches("[definition]").count(), 1, "{out}");
    }

    /// An EXPLICITLY passed relative scope with no absolute root to anchor it
    /// is unresolvable (the server cannot see the caller's shell cwd) — this
    /// must still refuse.
    #[test]
    fn explicit_relative_scope_no_root_errors() {
        let cache = OutlineCache::new();
        let session = Session::new();
        let bloom = Arc::new(BloomFilterCache::new());
        let args = serde_json::json!({ "query": "anything", "scope": "some/relative/dir" });
        let err = tool_search(&args, &cache, &session, &bloom).unwrap_err();
        assert!(
            err.contains("relative scope") && err.contains("root"),
            "explicit relative scope without root must refuse: {err}"
        );
    }

    /// A checkout with the same symbol in two sibling files, so a search that
    /// widens past the file an agent named is visible in the output.
    fn two_file_checkout() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join("src/x.py"), "def needle():\n    pass\n").unwrap();
        std::fs::write(tmp.path().join("src/y.py"), "def needle():\n    pass\n").unwrap();
        tmp
    }

    #[test]
    fn relative_and_absolute_file_scopes_search_only_selected_file() {
        let tmp = two_file_checkout();
        for scope in [
            "src/x.py".to_string(),
            tmp.path().join("src/x.py").to_string_lossy().to_string(),
        ] {
            let out = run_search(
                &serde_json::json!({"query":"needle", "root":tmp.path(), "scope":scope}),
            );
            assert!(out.contains("### x.py:1-2"), "{out}");
            assert!(!out.contains("y.py"), "{out}");
        }
        let out =
            run_search(&serde_json::json!({"query":"needle", "scope":tmp.path().join("src/x.py")}));
        assert!(out.contains("### x.py:1-2"), "{out}");
    }

    /// The refusal's advice must actually work: scope at the directory plus
    /// glob at the name searches that one file and not its sibling.
    #[test]
    fn file_scope_hint_narrows_to_the_one_file() {
        let tmp = two_file_checkout();
        let out = run_search(&serde_json::json!({
            "query": "needle",
            "scope": "src",
            "glob": "x.py",
            "root": tmp.path().to_str().unwrap(),
        }));
        assert!(
            out.contains("x.py"),
            "the named file must be searched: {out}"
        );
        assert!(
            !out.contains("y.py"),
            "the sibling must stay out of a one-file search: {out}"
        );
    }

    #[test]
    fn missing_scope_does_not_widen_to_root() {
        let tmp = two_file_checkout();
        let err = tool_search(
            &serde_json::json!({"query":"needle", "root":tmp.path(), "scope":"no/such/dir"}),
            &OutlineCache::new(),
            &Session::new(),
            &Arc::new(BloomFilterCache::new()),
        )
        .unwrap_err();
        assert!(err.contains("not a valid directory"), "{err}");
        assert!(!err.contains("[definition]"), "{err}");
    }

    /// How many of the `n` numbered `<prefix>_NN.rs` fixture files the output
    /// names. Counting file names instead of a header phrase keeps these
    /// assertions independent of the header and facet wording.
    fn files_shown(out: &str, prefix: &str, n: usize) -> usize {
        (0..n)
            .filter(|i| out.contains(&format!("{prefix}_{i:02}.rs")))
            .count()
    }

    /// Write `n` files named `<prefix>_NN.rs`, one match per file, so a cap
    /// can be counted by how many of them the output names.
    fn spread(dir: &std::path::Path, prefix: &str, n: usize, body: impl Fn(usize) -> String) {
        for i in 0..n {
            std::fs::write(dir.join(format!("{prefix}_{i:02}.rs")), body(i)).unwrap();
        }
    }

    fn run_search(args: &Value) -> String {
        let cache = OutlineCache::new();
        let session = Session::new();
        let bloom = Arc::new(BloomFilterCache::new());
        tool_search(args, &cache, &session, &bloom).unwrap()
    }

    /// `full` must reach both symbol dispatches. The handler hard-coded
    /// `false` for every kind, so an agent could never see past the 10-match
    /// cap that `--full` already lifts on the CLI. The cap is per query, so a
    /// comma search must widen every section, not share one budget.
    #[test]
    fn full_raises_symbol_match_cap_per_query() {
        let tmp = tempfile::tempdir().unwrap();
        spread(tmp.path(), "syma", 15, |_| {
            "pub fn AlphaThing() {}\n".to_string()
        });
        spread(tmp.path(), "symb", 15, |_| {
            "pub fn BetaThing() {}\n".to_string()
        });

        // Single query.
        let mut args = serde_json::json!({
            "query": "AlphaThing",
            "scope": tmp.path().to_str().unwrap(),
        });
        let capped = run_search(&args);
        assert_eq!(
            files_shown(&capped, "syma", 15),
            10,
            "default must render exactly the 10-match cap: {capped}"
        );
        args["full"] = Value::Bool(true);
        let widened = run_search(&args);
        assert!(
            files_shown(&widened, "syma", 15) > 10,
            "full must raise the symbol cap past 10: {widened}"
        );

        // Comma query — a separate dispatch with its own `full` argument.
        let mut multi = serde_json::json!({
            "query": "AlphaThing,BetaThing",
            "scope": tmp.path().to_str().unwrap(),
        });
        let capped_multi = run_search(&multi);
        assert_eq!(
            (
                files_shown(&capped_multi, "syma", 15),
                files_shown(&capped_multi, "symb", 15)
            ),
            (10, 10),
            "default must cap each comma section at 10: {capped_multi}"
        );
        multi["full"] = Value::Bool(true);
        let widened_multi = run_search(&multi);
        assert!(
            files_shown(&widened_multi, "syma", 15) > 10
                && files_shown(&widened_multi, "symb", 15) > 10,
            "full must raise the cap in every comma section: {widened_multi}"
        );
    }

    /// Same for `kind=content`, which dispatches through
    /// `search_content_expanded`'s own `full` parameter.
    #[test]
    fn full_raises_content_match_cap() {
        let tmp = tempfile::tempdir().unwrap();
        spread(tmp.path(), "cnt", 15, |_| {
            "fn f() { let _ = ScatteredNeedle; }\n".to_string()
        });

        let mut args = serde_json::json!({
            "query": "ScatteredNeedle",
            "kind": "content",
            "scope": tmp.path().to_str().unwrap(),
        });

        let capped = run_search(&args);
        assert_eq!(
            files_shown(&capped, "cnt", 15),
            10,
            "default must render exactly the 10-match cap: {capped}"
        );

        args["full"] = Value::Bool(true);
        let widened = run_search(&args);
        assert!(
            files_shown(&widened, "cnt", 15) > 10,
            "full must raise the content cap past 10: {widened}"
        );
    }

    /// `kind=regex` shares `content::search` with `kind=content` but pins the
    /// pattern as a regex. The query below matches only under regex
    /// semantics, so this pins the `is_regex` argument as well as the `full`
    /// one — the two are adjacent bools at the same call.
    #[test]
    fn full_raises_regex_match_cap() {
        let tmp = tempfile::tempdir().unwrap();
        spread(tmp.path(), "rgx", 15, |_| {
            "fn f() { let _ = NeedleQ7; }\n".to_string()
        });

        let mut args = serde_json::json!({
            "query": "Needle[A-Z][0-9]",
            "kind": "regex",
            "scope": tmp.path().to_str().unwrap(),
        });

        let capped = run_search(&args);
        assert_eq!(
            files_shown(&capped, "rgx", 15),
            10,
            "default must render exactly the 10-match cap, and only a regex \
             match reaches 10 at all: {capped}"
        );

        args["full"] = Value::Bool(true);
        let widened = run_search(&args);
        assert!(
            files_shown(&widened, "rgx", 15) > 10,
            "full must raise the regex cap past 10: {widened}"
        );
    }

    /// Same for both `kind=callers` dispatches, whose cap and walk budget
    /// both key off `full`. As with symbol search the cap is per target.
    #[test]
    fn full_raises_callers_match_cap_per_target() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("defs.rs"), "fn alpha() {}\nfn beta() {}\n").unwrap();
        spread(tmp.path(), "cala", 15, |i| {
            format!("fn a_uses_{i:02}() {{ alpha(); }}\n")
        });
        spread(tmp.path(), "calb", 15, |i| {
            format!("fn b_uses_{i:02}() {{ beta(); }}\n")
        });

        // Single target.
        let mut args = serde_json::json!({
            "query": "alpha",
            "kind": "callers",
            "scope": tmp.path().to_str().unwrap(),
        });
        let capped = run_search(&args);
        assert_eq!(
            files_shown(&capped, "cala", 15),
            10,
            "default must render exactly the 10-call-site cap: {capped}"
        );
        args["full"] = Value::Bool(true);
        let widened = run_search(&args);
        assert!(
            files_shown(&widened, "cala", 15) > 10,
            "full must raise the callers cap past 10: {widened}"
        );

        // Comma query — a separate dispatch with its own `full` argument.
        let mut multi = serde_json::json!({
            "query": "alpha,beta",
            "kind": "callers",
            "scope": tmp.path().to_str().unwrap(),
        });
        let capped_multi = run_search(&multi);
        assert_eq!(
            (
                files_shown(&capped_multi, "cala", 15),
                files_shown(&capped_multi, "calb", 15)
            ),
            (10, 10),
            "default must cap each target bucket at 10: {capped_multi}"
        );
        multi["full"] = Value::Bool(true);
        let widened_multi = run_search(&multi);
        assert!(
            files_shown(&widened_multi, "cala", 15) > 10
                && files_shown(&widened_multi, "calb", 15) > 10,
            "full must raise the cap in every target bucket: {widened_multi}"
        );
    }

    /// The schema must advertise `full`, or no agent can reach the widened cap.
    #[test]
    fn tilth_search_schema_advertises_full() {
        let search = crate::mcp::tools::tool_definitions(false)
            .into_iter()
            .find(|t| t.get("name").and_then(Value::as_str) == Some("tilth_search"))
            .expect("tilth_search definition");
        assert_eq!(
            search.pointer("/inputSchema/properties/full/type"),
            Some(&Value::from("boolean")),
            "tilth_search must advertise a boolean `full`: {search}"
        );
    }
}

#[cfg(test)]
mod tolerant_paging_tests {
    use super::*;

    #[test]
    fn accepted_search_paging_keeps_results_and_budget() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("code.rs"), "pub fn hot() {}\n").unwrap();
        let cache = OutlineCache::new();
        let session = Session::new();
        let bloom = Arc::new(BloomFilterCache::new());
        for kind in ["symbol", "content", "regex"] {
            let output = tool_search(
                &serde_json::json!({
                    "root":root.path(), "query":"hot", "kind":kind,
                    "offset":0, "limit":1, "budget":200
                }),
                &cache,
                &session,
                &bloom,
            )
            .unwrap();
            assert!(
                output.contains("Showing matches 1-1 of 1") && output.contains("code.rs"),
                "{output}"
            );
            assert!(output.len() <= 200 * 4 + 1, "{output}");
        }
        for name in ["one", "two"] {
            std::fs::create_dir(root.path().join(name)).unwrap();
            std::fs::write(root.path().join(name).join("guide.md"), "# Root\nbody\n").unwrap();
        }
        let output = tool_search(
            &serde_json::json!({
                "root":root.path(), "scopes":["one","two"], "query":"guide.md", "limit":1
            }),
            &cache,
            &session,
            &bloom,
        )
        .unwrap();
        assert!(
            output.contains("Requested headings 1-1 of 1") && !output.contains("ignored"),
            "{output}"
        );
    }
}

#[cfg(test)]
mod ranked_pagination_tests {
    use super::*;

    fn run(root: &std::path::Path, extra: Value) -> String {
        let mut args = serde_json::json!({"root":root,"query":"needle","expand":0,"budget":20000});
        let Value::Object(extra) = extra else {
            panic!("test arguments must be an object")
        };
        args.as_object_mut().unwrap().extend(extra);
        tool_search(
            &args,
            &OutlineCache::new(),
            &Session::new(),
            &Arc::new(BloomFilterCache::new()),
        )
        .unwrap()
    }

    #[test]
    fn all_kinds_cover_ranked_union_beyond_old_caps_without_overlap() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("nested")).unwrap();
        for i in (0..137).rev() {
            std::fs::write(
                root.path().join("nested").join(format!("unit{i:03}.rs")),
                "pub fn needle() {}\n",
            )
            .unwrap();
        }
        for kind in ["symbol", "content", "regex"] {
            let mut pages = Vec::new();
            for offset in (0..137).step_by(17) {
                let output = run(
                    root.path(),
                    serde_json::json!({"kind":kind,"scopes":[".","nested"],"offset":offset,"limit":17}),
                );
                assert!(output.contains("of 137"), "{output}");
                if offset + 17 < 137 {
                    assert!(
                        output.contains(&format!(r#""offset":{}"#, offset + 17)),
                        "{output}"
                    );
                    assert!(!output.contains("--offset"), "{output}");
                    assert!(output.contains(&format!(r#""kind":"{kind}""#)), "{output}");
                } else {
                    assert!(!output.contains("Next page:"), "{output}");
                }
                assert!(!output.contains("ignored"), "{output}");
                pages.push(output);
            }
            let joined = pages.join("\n");
            for i in 0..137 {
                assert_eq!(
                    joined.matches(&format!("unit{i:03}.rs:")).count(),
                    1,
                    "{kind}: unit{i:03}"
                );
            }
            let beyond = run(
                root.path(),
                serde_json::json!({"kind":kind,"offset":usize::MAX,"limit":1}),
            );
            assert!(
                beyond.contains("Showing matches 0 of 137") && !beyond.contains("unit000.rs:"),
                "{beyond}"
            );
            let repeat = run(
                root.path(),
                serde_json::json!({"kind":kind,"scopes":["nested","."],"offset":17,"limit":17}),
            );
            for i in 0..137 {
                let label = format!("unit{i:03}.rs:");
                assert_eq!(
                    repeat.contains(&label),
                    pages[1].contains(&label),
                    "{kind}: {label}"
                );
            }
            let tight = run(
                root.path(),
                serde_json::json!({"kind":kind,"offset":0,"limit":137,"budget":150}),
            );
            assert!(
                !tight.contains("Next page:") && !tight.contains("End of listing."),
                "{tight}"
            );
            assert!(
                tight.contains("retry the same offset with a smaller limit"),
                "{tight}"
            );
            let full_default = run(
                root.path(),
                serde_json::json!({"kind":kind,"full":true,"offset":0}),
            );
            assert!(
                full_default.contains("Showing matches 1-100 of 137"),
                "{full_default}"
            );
            let default = run(root.path(), serde_json::json!({"kind":kind,"offset":0}));
            assert!(default.contains("Showing matches 1-10 of 137"), "{default}");
            let explicit = run(
                root.path(),
                serde_json::json!({"kind":kind,"full":true,"offset":0,"limit":120}),
            );
            assert!(
                explicit.contains("Showing matches 1-120 of 137"),
                "{explicit}"
            );
        }
    }

    #[test]
    fn multi_target_pages_and_partial_scope_errors_keep_navigation_safe() {
        let root = tempfile::tempdir().unwrap();
        for i in 0..12 {
            std::fs::write(
                root.path().join(format!("unit{i:03}.rs")),
                "pub fn needle() {}\npub fn other() {}\n",
            )
            .unwrap();
        }
        let output = run(
            root.path(),
            serde_json::json!({"query":"needle,other","offset":5,"limit":3}),
        );
        assert_eq!(
            output.matches("Showing matches 6-8 of 12").count(),
            2,
            "{output}"
        );
        assert!(
            output.contains(r#""query":"needle""#) && output.contains(r#""query":"other""#),
            "{output}"
        );
        let partial = run(
            root.path(),
            serde_json::json!({"scopes":[".","missing"],"offset":2,"limit":3}),
        );
        assert!(
            partial.contains("## Scope errors") && partial.contains("missing"),
            "{partial}"
        );
        assert!(partial.contains("at least 12 matches"), "{partial}");
        assert!(partial.contains("Pagination is incomplete"), "{partial}");
        assert!(
            !partial.contains("Next page:") && !partial.contains("End of listing."),
            "{partial}"
        );
        let last_partial = run(
            root.path(),
            serde_json::json!({"scopes":[".","missing"],"offset":10,"limit":3}),
        );
        assert!(
            !last_partial.contains("Next page:") && !last_partial.contains("End of listing."),
            "{last_partial}"
        );
        let tight = run(
            root.path(),
            serde_json::json!({"query":"needle,other","offset":0,"limit":12,"budget":150}),
        );
        assert!(
            !tight.contains("Next page:") && !tight.contains("End of listing."),
            "{tight}"
        );
    }
}

#[cfg(test)]
mod caller_scope_error_tests {
    use super::*;
    use std::fmt::Write as _;
    #[test]
    fn combined_callers_budget_uses_mcp_navigation() {
        let root = tempfile::tempdir().unwrap();
        let mut body = String::new();
        for i in 0..20 {
            writeln!(body, "fn caller_{i}() {{ target(); }}").unwrap();
        }
        for file in ["one.rs", "two.rs"] {
            std::fs::write(root.path().join(file), &body).unwrap();
        }
        let out = tool_search(&serde_json::json!({"query":"target", "kind":"callers", "root":root.path(), "scope":"*.rs", "limit":2, "budget":100}),
            &OutlineCache::new(), &Session::new(), &Arc::new(BloomFilterCache::new())).unwrap();
        assert!(!out.contains("--offset"), "{out}");
        assert!(out.len().div_ceil(4) <= 100, "{out}");
    }

    #[test]
    fn multi_scope_callers_keep_error_status_and_validate_paging() {
        let root = tempfile::tempdir().unwrap();
        for extra in [
            serde_json::json!({"query":"a,b,c,d,e,f"}),
            serde_json::json!({"query":"target", "limit":0}),
            serde_json::json!({"query":"target"}),
        ] {
            let mut args = serde_json::json!({"kind":"callers", "root":root.path(), "scopes":["missing-one", "missing-two"]});
            args.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            assert!(tool_search(
                &args,
                &OutlineCache::new(),
                &Session::new(),
                &Arc::new(BloomFilterCache::new())
            )
            .is_err());
        }
        std::fs::write(root.path().join("hit.rs"), "fn caller() { target(); }\n").unwrap();
        let out = tool_search(&serde_json::json!({"query":"target", "kind":"callers", "root":root.path(), "scopes":["missing", "hit.rs"]}),
            &OutlineCache::new(), &Session::new(), &Arc::new(BloomFilterCache::new())).unwrap();
        assert!(
            out.contains("scope error:") && out.contains("[caller: caller]"),
            "{out}"
        );
    }
}

#[cfg(test)]
mod projection_tests {
    use super::*;
    #[test]
    fn literal_batches_validate_inputs_and_project_with_shared_budget() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("a.rs"),
            "fn alpha() {}\nfn beta() { alpha(); }\n// alpha,beta\n",
        )
        .unwrap();
        let run = |extra: Value| {
            let mut args = serde_json::json!({"root":root.path()});
            args.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            tool_search(
                &args,
                &OutlineCache::new(),
                &Session::new(),
                &Arc::new(BloomFilterCache::new()),
            )
        };
        let out =
            run(serde_json::json!({"queries":["alpha,beta"],"kind":"content","select":"count"}))
                .unwrap();
        assert!(out.contains("1 matches"), "{out}");
        for args in [
            serde_json::json!({"query":"alpha","queries":["beta"]}),
            serde_json::json!({"queries":[]}),
            serde_json::json!({"queries":[false]}),
            serde_json::json!({"queries":["alpha"],"select":"wat"}),
            serde_json::json!({"queries":["alpha"],"kind":"callers"}),
            serde_json::json!({"queries":["alpha"],"expand":2}),
        ] {
            assert!(run(args.clone()).is_err(), "{args}");
        }
        let out =
            run(serde_json::json!({"queries":["alpha","beta"],"select":"definitions","budget":50}))
                .unwrap();
        assert!(!out.contains("> Next page:"), "{out}");
    }
}

#[cfg(test)]
mod similarity_integration_tests {
    use super::*;
    use serde_json::json;

    fn search(args: &Value) -> Result<String, String> {
        tool_search(
            args,
            &OutlineCache::new(),
            &Session::new(),
            &Arc::new(BloomFilterCache::new()),
        )
    }
    fn fixture() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "fn search_collected() {}\nfn caller() { search_collected(); }\n// the little brown fox sleeps\n").unwrap();
        dir
    }

    #[test]
    fn substring_summary_works_with_projection_and_budget() {
        let dir = fixture();
        let out = search(&json!({"root": dir.path(), "query": "search_collect", "select": "count", "similarity_max_files": 1})).unwrap();
        assert!(
            out.contains("0 matches")
                && out.contains("# Substring matches")
                && out.contains("search_collected  2 matching lines"),
            "{out}"
        );
        let limited =
            search(&json!({"root": dir.path(), "query": "search_collect", "budget": 20})).unwrap();
        assert!(
            crate::types::estimate_tokens(limited.len() as u64) <= 20,
            "{limited}"
        );
        let no_substring =
            search(&json!({"root": dir.path(), "query": "unrelated_needle"})).unwrap();
        assert!(
            !no_substring.contains("# Substring matches"),
            "{no_substring}"
        );
    }

    #[test]
    fn zero_hit_symbol_pages_are_labeled_and_ranked() {
        let dir = fixture();
        let args = json!({"root":dir.path(), "query":"serach_collected", "expand":5, "offset":0, "limit":1});
        let first = search(&args).unwrap();
        assert!(
            first.contains("# Similar suggestions")
                && !first.contains("WARNING:")
                && !first.contains("do not follow")
                && first.contains("similarity 0.938"),
            "{first}"
        );
        assert!(
            first.contains("suggestions 1-1 of 2") && first.contains("Next page"),
            "{first}"
        );
        assert!(
            !first.contains("-- calls --") && !first.contains("-- siblings --"),
            "{first}"
        );
        let mut next = args.clone();
        next["offset"] = json!(1);
        let second = search(&next).unwrap();
        assert!(second.contains("suggestions 2-2 of 2"), "{second}");
        assert!(
            first.contains("a.rs:1") && second.contains("a.rs:2"),
            "{first}\n{second}"
        );
        let mut high = args;
        high["similarity_threshold"] = json!(0.99);
        assert!(!search(&high).unwrap().contains("Similar suggestions"));
    }

    #[test]
    fn exact_in_any_scope_and_empty_exact_page_suppress_suggestions() {
        let dir = fixture();
        let second = tempfile::tempdir().unwrap();
        std::fs::write(second.path().join("b.rs"), "fn serach_collected() {}\n").unwrap();
        let out = search(&json!({"root":dir.path(), "scopes":[dir.path(), second.path()], "query":"serach_collected", "offset":100, "limit":1})).unwrap();
        assert!(!out.contains("Similar suggestions"), "{out}");
        assert!(out.contains("0 of") || out.contains("matches 0"), "{out}");
    }

    #[test]
    fn literal_regex_projections_and_batches_keep_their_semantics() {
        let dir = fixture();
        let content =
            search(&json!({"root":dir.path(), "query":"little brown box", "kind":"content"}))
                .unwrap();
        assert!(
            content.contains("# Similar suggestions") && content.contains("little brown fox"),
            "{content}"
        );
        for kind in ["regex", "content"] {
            let regex =
                search(&json!({"root":dir.path(), "query":"/serach_collecte./", "kind":kind}))
                    .unwrap();
            assert!(!regex.contains("Similar suggestions"), "{regex}");
        }
        let projection =
            search(&json!({"root":dir.path(), "query":"serach_collected", "select":"count"}))
                .unwrap();
        assert!(
            projection.contains("0 matches") && projection.contains("# Similar suggestions"),
            "{projection}"
        );
        let batch = search(&json!({"root":dir.path(), "queries":["search_collected","serach_collected"], "expand":0})).unwrap();
        assert_eq!(batch.matches("# Similar suggestions").count(), 1, "{batch}");
        assert!(
            batch.contains("# Similar suggestions for \"serach_collected\""),
            "{batch}"
        );
    }

    #[test]
    fn binary_files_do_not_hide_text_suggestions() {
        let dir = fixture();
        std::fs::write(dir.path().join("image.png"), [137, 80, 78, 71, 255, 0]).unwrap();
        let out = search(&json!({"root":dir.path(),"query":"serach_collected"})).unwrap();
        assert!(
            out.contains("Similar suggestions") && out.contains("search_collected"),
            "{out}"
        );
    }

    #[test]
    fn per_call_limits_and_partial_scope_errors_do_not_leak_suggestions() {
        let dir = fixture();
        std::fs::write(dir.path().join("b.txt"), "extra\n").unwrap();
        let strict =
            search(&json!({"root":dir.path(),"query":"serach_collected","similarity_max_files":1}))
                .unwrap();
        assert!(!strict.contains("Similar suggestions"), "{strict}");
        let relaxed =
            search(&json!({"root":dir.path(),"query":"serach_collected","similarity_max_files":2}))
                .unwrap();
        assert!(relaxed.contains("Similar suggestions"), "{relaxed}");
        let too_small =
            search(&json!({"root":dir.path(),"query":"serach_collected","similarity_max_bytes":1}))
                .unwrap();
        assert!(!too_small.contains("Similar suggestions"), "{too_small}");
        let enough = search(
            &json!({"root":dir.path(),"query":"serach_collected","similarity_max_bytes":1000}),
        )
        .unwrap();
        assert!(enough.contains("Similar suggestions"), "{enough}");
        let filtered = search(&json!({"root":dir.path(),"query":"serach_collected","glob":"*.rs","similarity_max_files":1})).unwrap();
        assert!(filtered.contains("Similar suggestions"), "{filtered}");
        let partial = search(
            &json!({"root":dir.path(),"scopes":[dir.path(),dir.path().join("missing")],"query":"serach_collected"}),
        );
        if let Ok(out) = partial {
            assert!(!out.contains("Similar suggestions"), "{out}");
        }
        assert!(
            search(&json!({"root":dir.path(),"query":"anything","similarity_threshold":1.2}))
                .is_err()
        );
    }
}

#[cfg(test)]
mod filename_similarity_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn mcp_suggests_filenames_without_source_and_excludes_regex() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("catalog_digest.py"),
            "SECRET_SOURCE_MARKER\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("other.txt"), "padding\n").unwrap();
        let search = |args: Value| {
            tool_search(
                &args,
                &OutlineCache::new(),
                &Session::new(),
                &Arc::new(BloomFilterCache::new()),
            )
            .unwrap()
        };
        let out = search(
            json!({"root":dir.path(), "query":"catalog_digests", "similarity_max_files":1, "expand":10}),
        );
        assert!(
            out.contains("[filename]") && out.contains("catalog_digest.py"),
            "{out}"
        );
        assert!(
            !out.contains("SECRET_SOURCE_MARKER") && !out.contains("-- calls --"),
            "{out}"
        );
        let regex = search(json!({"root":dir.path(), "query":"catalog_digests", "kind":"regex"}));
        assert!(!regex.contains("[filename]"), "{regex}");
    }
}

#[cfg(test)]
mod similarity_footer_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn mcp_search_omits_token_footer_from_results_and_suggestions() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("a.rs"),
            "fn search_collected() {}\nfn caller() { search_collected(); }\n",
        )
        .unwrap();
        let run = |extra: Value| {
            let mut args = json!({"root":dir.path(),"query":"serach_collected"});
            args.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            tool_search(
                &args,
                &OutlineCache::new(),
                &Session::new(),
                &Arc::new(BloomFilterCache::new()),
            )
            .unwrap()
        };
        for extra in [
            json!({}),
            json!({"offset":0,"limit":1}),
            json!({"select":"count"}),
            json!({"budget":60}),
            json!({"query":"search_collected"}),
            json!({"query":"search_collected","kind":"callers"}),
            json!({"query":"search_collected,caller","kind":"callers"}),
        ] {
            let output = run(extra);
            assert!(!output.contains(" tokens)"), "{output}");
            assert!(!output.contains("End of listing."), "{output}");
            if output.contains("Page or navigation omitted") {
                assert!(!output.contains("Next page:"), "{output}");
            }
        }
    }
}

#[cfg(test)]
mod context_tests {
    use super::*;

    #[test]
    fn relative_context_ranks_within_the_explicit_root() {
        let root = tempfile::tempdir().unwrap();
        for directory in ["a", "b"] {
            let path = root.path().join(directory);
            std::fs::create_dir(&path).unwrap();
            std::fs::write(path.join("m.rs"), "fn needle_context() {}\n").unwrap();
        }
        for compact in [false, true] {
            let mut args = serde_json::json!({
                "query": "needle_context",
                "root": root.path(),
                "context": "b/m.rs",
                "expand": 0,
                "limit": 1
            });
            if compact {
                args["select"] = serde_json::json!("definitions");
            }
            let out = tool_search(
                &args,
                &OutlineCache::new(),
                &Session::new(),
                &Arc::new(BloomFilterCache::new()),
            )
            .unwrap();
            let out = out.replace('\\', "/");
            assert!(out.contains("b/m.rs"), "{out}");
            assert!(!out.contains("a/m.rs"), "{out}");
        }
    }
}
