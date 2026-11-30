use std::path::PathBuf;
use std::sync::Arc;

use serde_json::Value;

use crate::index::bloom::BloomFilterCache;

use super::resolve_scope;

pub(in crate::mcp) fn tool_deps(
    args: &Value,
    bloom: &Arc<BloomFilterCache>,
) -> Result<String, String> {
    let page = crate::listing::Page::optional(args)?;
    let path_str = args
        .get("path")
        .and_then(|v| v.as_str())
        .ok_or("missing required parameter: path")?;
    let root = args
        .get("root")
        .and_then(|v| v.as_str())
        .map(std::path::Path::new);
    let path = super::resolve_read_path(&PathBuf::from(path_str), root)?;
    let (scope, scope_warning) = resolve_scope(args, root, crate::FileScopeHint::Directory)?;
    let budget = args
        .get("budget")
        .and_then(serde_json::Value::as_u64)
        .map(|b| b as usize);
    let full = args.get("full").and_then(Value::as_bool).unwrap_or(false);
    let deps_result = crate::search::deps::analyze_deps_with_options(
        &path,
        &scope,
        bloom,
        full || page.is_some(),
    )
    .map_err(|e| e.to_string())?;
    let mut output = scope_warning.unwrap_or_default();
    if let Some(page) = page {
        output.push_str(&crate::search::deps::format_deps_page(
            &deps_result,
            &scope,
            page,
            true,
        ));
        return Ok(crate::listing::finish(
            &output,
            budget.map(|value| value as u64),
        ));
    }
    output.push_str(&crate::search::deps::format_deps_with_options(
        &deps_result,
        &scope,
        budget,
        full,
    ));
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;

    #[test]
    fn full_argument_expands_local_dependency_preview() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("target.ts");
        let mut source = String::new();
        for i in 0..12 {
            std::fs::write(
                root.path().join(format!("dep{i:02}.ts")),
                "export const value = 1;\n",
            )
            .unwrap();
            writeln!(source, "import {{value as v{i}}} from './dep{i:02}';").unwrap();
        }
        std::fs::write(&target, source).unwrap();
        let preview = tool_deps(
            &serde_json::json!({"path": target, "scope": root.path()}),
            &bloom(),
        )
        .unwrap();
        let full = tool_deps(
            &serde_json::json!({"path": target, "scope": root.path(), "full": true}),
            &bloom(),
        )
        .unwrap();
        assert!(preview.contains("12 local"));
        assert!(!preview.contains("dep11.ts"));
        assert!(full.contains("dep11.ts"));
    }

    fn bloom() -> Arc<BloomFilterCache> {
        Arc::new(BloomFilterCache::new())
    }

    #[test]
    fn relative_path_no_root_errors() {
        // WHY: tilth_deps resolves its `path` arg through resolve_read_path. A
        // relative path with no absolute root silently resolved against the
        // frozen server cwd before this spec. The `?` on the path resolution must
        // propagate the refusal, naming the path and the root escape hatch.
        let args = serde_json::json!({ "path": "src/foo.rs" });
        let err = tool_deps(&args, &bloom()).unwrap_err();
        assert!(
            err.contains("src/foo.rs") && err.contains("root"),
            "relative deps path without root must refuse: {err}"
        );
    }

    #[test]
    fn absolute_path_omitted_scope_no_root_defaults_to_cwd() {
        // WHY: the require-root discipline fires ONLY when a caller EXPLICITLY
        // passes a relative path/scope without an absolute root. `scope` is
        // never required by tilth_deps — an absolute `path` with an omitted
        // `scope` must resolve scope to the server's default cwd (exactly as on
        // main), not refuse. This inverts the PR's original (too strict)
        // assertion, which broke the default flow (path-only tilth_deps calls).
        let tmp = tempfile::tempdir().unwrap();
        let abs = tmp.path().join("foo.rs");
        std::fs::write(&abs, "fn foo() {}\n").unwrap();
        let args = serde_json::json!({ "path": abs.to_str().unwrap() });
        let out = tool_deps(&args, &bloom())
            .expect("absolute path + omitted scope must default to cwd, not refuse");
        assert!(
            !out.contains("cannot be resolved"),
            "unexpected refusal: {out}"
        );
    }

    #[test]
    fn absolute_path_explicit_relative_scope_no_root_errors() {
        // An EXPLICITLY passed relative `scope` with no absolute root is
        // unresolvable (the server cannot see the caller's shell cwd) — this
        // must still refuse, even though `path` is absolute.
        let tmp = tempfile::tempdir().unwrap();
        let abs = tmp.path().join("foo.rs");
        std::fs::write(&abs, "fn foo() {}\n").unwrap();
        let args = serde_json::json!({
            "path": abs.to_str().unwrap(),
            "scope": "some/relative/dir",
        });
        let err = tool_deps(&args, &bloom()).unwrap_err();
        assert!(
            err.contains("relative scope") && err.contains("root"),
            "explicit relative scope without root must refuse: {err}"
        );
    }

    /// The output counts the dependents past the cap, and `full` lists
    /// them, as the CLI's `--full` does; the tool had no way to.
    #[test]
    fn full_lists_the_dependents_past_the_cap() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("lib.rs");
        std::fs::write(&target, "pub fn shared_helper() {}\n").unwrap();
        for i in 0..7 {
            let user = format!("fn user{i}() {{ shared_helper(); }}\n");
            std::fs::write(tmp.path().join(format!("user{i}.rs")), user).unwrap();
        }
        let rows = |out: &str| out.lines().filter(|l| l.starts_with("user")).count();
        let args = |full: bool| {
            serde_json::json!({
                "path": target, "full": full, "root": tmp.path()
            })
        };
        let capped = tool_deps(&args(false), &bloom()).unwrap();
        assert_eq!(rows(&capped), 5, "{capped}");
        assert!(capped.contains("... and 2 more by name only"), "{capped}");
        let full = tool_deps(&args(true), &bloom()).unwrap();
        assert_eq!(rows(&full), 7, "{full}");
        assert!(!full.contains("more by name only"), "{full}");
    }

    /// #195: a file passed as `scope` used to fall back to the whole root.
    #[test]
    fn file_scope_with_root_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("src")).unwrap();
        let abs = tmp.path().join("src/foo.rs");
        std::fs::write(&abs, "pub fn foo() {}\n").unwrap();
        let args = serde_json::json!({
            "path": abs.to_str().unwrap(),
            "scope": "src/foo.rs",
            "root": tmp.path().to_str().unwrap(),
        });
        let err = tool_deps(&args, &bloom())
            .expect_err("a file scope must be refused, not widened to root");
        assert!(
            err.contains("scope \"src/foo.rs\" is a file")
                && err.contains("scope to its directory (\"src\")"),
            "refusal must name the file and its directory: {err}"
        );
        assert!(
            !err.contains("glob"),
            "tilth_deps has no glob parameter to suggest: {err}"
        );
    }
}
