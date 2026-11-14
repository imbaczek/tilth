use std::fmt::Write as _;
use std::fs;
use std::process::{Command, Output};

#[expect(
    clippy::unwrap_used,
    reason = "by design: fixture helpers fail immediately on setup errors and validate command output as UTF-8"
)]
fn run(root: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tilth"))
        .current_dir(root)
        .args(args)
        .output()
        .unwrap()
}

#[expect(
    clippy::disallowed_methods,
    reason = "by design: fixture helpers fail immediately on setup errors and validate command output as UTF-8"
)]
#[expect(
    clippy::unwrap_used,
    reason = "by design: fixture helpers fail immediately on setup errors and validate command output as UTF-8"
)]
fn success(root: &std::path::Path, args: &[&str]) -> String {
    let output = run(root, args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[expect(
    clippy::unwrap_used,
    reason = "by design: fixture helpers fail immediately on setup errors and validate command output as UTF-8"
)]
fn fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let mut content = String::from("# Root\n");
    for i in 0..144 {
        writeln!(
            content,
            "## Heading {i}\n{}",
            "padding line with enough text\n".repeat(150)
        )
        .unwrap();
    }
    assert!(content.len() > 500_000);
    fs::write(dir.path().join("guide.md"), content).unwrap();
    dir
}

fn rows(output: &str) -> Vec<Vec<&str>> {
    output
        .lines()
        .filter(|line| line.starts_with('['))
        .map(|line| line.split_whitespace().collect())
        .collect()
}

#[test]
fn explicit_budget_replaces_fixed_large_file_outline_cap() {
    let dir = fixture();
    for prefix in [vec!["guide.md"], vec!["read", "guide.md"]] {
        let default = success(dir.path(), &prefix);
        assert_eq!(rows(&default).len(), 100);
        assert!(default.contains("--budget <tokens>"), "{default}");
        let mut args = prefix.clone();
        args.extend(["--budget", "20000"]);
        let roomy = success(dir.path(), &args);
        assert_eq!(rows(&roomy).len(), 145);
        assert!(roomy.contains("Heading 143"), "{roomy}");
        assert!(!roomy.contains("below the cap"), "{roomy}");
        let mut args = prefix;
        args.extend(["--budget", "400"]);
        let tight = success(dir.path(), &args);
        assert!(rows(&tight).len() < 100, "{tight}");
        assert!(tight.len() <= 400 * 4 + 1, "{tight}");
        assert!(tight.contains("--section toc:<TOC>"), "{tight}");
    }
}

#[test]
fn markdown_pages_are_disjoint_with_global_addresses() {
    let dir = fixture();
    for prefix in [
        vec!["guide.md"],
        vec!["search", "guide.md"],
        vec!["read", "guide.md"],
    ] {
        let mut first_args = prefix.clone();
        first_args.extend(["--offset", "0", "--limit", "80"]);
        let first = success(dir.path(), &first_args);
        let mut second_args = prefix.clone();
        second_args.extend(["--offset", "80", "--limit", "80"]);
        let second = success(dir.path(), &second_args);
        assert_eq!(rows(&first).len(), 80);
        assert_eq!(rows(&second).len(), 65);
        assert!(
            first.contains("Next page: --offset 80 --limit 80"),
            "{first}"
        );
        assert!(
            second.contains("Requested headings 81-145 of 145"),
            "{second}"
        );
        assert!(!second.contains("Next page:"), "{second}");
        let second_rows = rows(&second);
        assert_eq!(second_rows[0][1], "1.80");
        let selected = success(
            dir.path(),
            &["guide.md", "--section", "toc:1.80", "--budget", "2000"],
        );
        assert!(selected.contains("## Heading 79"), "{selected}");
        let mut beyond_args = prefix;
        beyond_args.extend(["--offset", "999999", "--limit", "2"]);
        let beyond = success(dir.path(), &beyond_args);
        assert!(beyond.contains("Requested headings 0 of 145"), "{beyond}");
        assert!(
            rows(&beyond).is_empty() && !beyond.contains("Next page:"),
            "{beyond}"
        );
    }
}

#[test]
fn budgeted_page_does_not_skip_headings_hidden_by_truncation() {
    let dir = fixture();
    for prefix in [vec!["guide.md"], vec!["read", "guide.md"]] {
        let mut args = prefix;
        args.extend(["--offset", "0", "--limit", "80", "--budget", "200"]);
        let output = success(dir.path(), &args);
        assert!(rows(&output).len() < 80, "{output}");
        assert!(!output.contains("Next page:"), "{output}");
        assert!(
            output.contains("retry the same offset with a smaller limit"),
            "{output}"
        );
        assert!(output.len() <= 200 * 4 + 1, "{output}");
    }
}

#[test]
fn markdown_content_views_page_source_and_selected_lines() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("guide.md"), "# Root\n## Child\nbody\n").unwrap();
    for prefix in [vec!["guide.md"], vec!["read", "guide.md"]] {
        for extra in [vec!["--full"], vec!["--section", "Child"]] {
            let mut args = prefix.clone();
            args.extend(extra);
            args.extend(["--offset", "999999", "--limit", "2"]);
            let output = success(dir.path(), &args);
            assert!(
                output.contains("Showing") && output.contains("0 of"),
                "{output}"
            );
            assert!(!output.contains("Next page:"), "{output}");
        }
    }
    assert!(!run(dir.path(), &["guide.md", "--limit", "0"])
        .status
        .success());
    let batch = success(
        dir.path(),
        &[
            "read", "guide.md", "guide.md", "--offset", "1", "--limit", "1",
        ],
    );
    assert_eq!(
        batch.matches("Requested headings 2-2 of 2").count(),
        2,
        "{batch}"
    );
}

#[test]
fn markdown_extension_and_small_file_pages_work() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("small.markdown"),
        "# Root\n## Child\nbody\n",
    )
    .unwrap();
    for args in [
        vec!["small.markdown", "--offset", "1", "--limit", "1"],
        vec!["read", "small.markdown", "--offset", "1", "--limit", "1"],
    ] {
        let output = success(dir.path(), &args);
        assert_eq!(rows(&output).len(), 1, "{output}");
        assert!(
            output.contains("[outline]") && output.contains("1.1"),
            "{output}"
        );
        assert!(output.contains("Requested headings 2-2 of 2"), "{output}");
    }
}

#[test]
fn markdown_paging_applies_per_scope_and_deduplicates_absolute_files() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["one", "two"] {
        fs::create_dir(dir.path().join(name)).unwrap();
        fs::write(
            dir.path().join(name).join("guide.md"),
            "# Root\n## Child\nbody\n",
        )
        .unwrap();
    }
    let path = dir.path().join("one/guide.md");
    let mut args = vec![
        "guide.md", "--scope", "one", "--scope", "two", "--limit", "1",
    ];
    let relative = success(dir.path(), &args);
    assert_eq!(
        relative.matches("Requested headings 1-1 of 2").count(),
        2,
        "{relative}"
    );
    assert_eq!(rows(&relative).len(), 2, "{relative}");
    args[0] = path.to_str().unwrap();
    let output = success(dir.path(), &args);
    assert_eq!(rows(&output).len(), 1, "{output}");
}
