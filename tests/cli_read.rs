use std::fs;
use std::process::{Command, Output};

#[expect(
    clippy::unwrap_used,
    reason = "by design: fixture helpers fail immediately on setup errors and validate command output as UTF-8"
)]
fn read(root: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tilth"))
        .current_dir(root)
        .arg("read")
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
fn text(output: &Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout.clone()).unwrap()
}

#[test]
fn explicit_read_handles_extensionless_files_and_does_not_search_missing_paths() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("notes"), "unique text\n").unwrap();
    fs::write(root.path().join("other.rs"), "fn missing() {}\n").unwrap();
    assert!(text(&read(root.path(), &["notes"])).contains("unique text"));
    let missing = read(root.path(), &["missing"]);
    assert!(!missing.status.success());
    assert_eq!(missing.stdout, [] as [u8; 0]);
}

#[test]
fn modes_and_hash_anchors_match_mcp_views() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("sample.rs"),
        "// ordinary comment\n/// Documentation\nfn sample() {\n    dbg!(123);\n    let value = 123;\n}\n").unwrap();
    let signature = text(&read(root.path(), &["sample.rs", "--mode", "signature"]));
    assert!(signature.contains("fn sample()"), "{signature}");
    assert!(!signature.contains("let value"), "{signature}");
    let stripped = text(&read(root.path(), &["sample.rs", "--mode", "stripped"]));
    assert!(stripped.contains("Documentation"), "{stripped}");
    assert!(stripped.contains("let value"), "{stripped}");
    assert!(!stripped.contains("ordinary comment"), "{stripped}");
    assert!(!stripped.contains("dbg!"), "{stripped}");
    let full = text(&read(root.path(), &["sample.rs", "--full", "--edit"]));
    assert!(full.contains("ordinary comment"), "{full}");
    assert!(full.contains("1:"), "{full}");
}

#[test]
fn repeated_sections_preserve_order_and_reject_ambiguous_combinations() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("notes.md"), "one\ntwo\nthree\nfour\n").unwrap();
    let output = text(&read(
        root.path(),
        &["notes.md", "--section", "4-4", "--section", "1-1"],
    ));
    assert!(
        output.find("four").unwrap() < output.find("one").unwrap(),
        "{output}"
    );
    assert!(!output.contains("three"), "{output}");
    for args in [
        vec!["notes.md", "--section", "1-1", "--mode", "signature"],
        vec!["notes.md", "notes.md", "--section", "1-1"],
        vec!["notes.md", "--mode", "invalid"],
    ] {
        assert!(!read(root.path(), &args).status.success(), "{args:?}");
    }
}

#[test]
fn section_end_clamps_to_the_last_line() {
    let root = tempfile::tempdir().unwrap();
    for content in ["one\ntwo\n", "one\ntwo"] {
        fs::write(root.path().join("notes.txt"), content).unwrap();
        let clamped = text(&read(root.path(), &["notes.txt", "--section", "2-4"]));
        assert!(clamped.contains("Showing 2-2 (end of file)"), "{clamped}");
        assert!(clamped.contains("2  two"), "{clamped}");
        let exact = text(&read(root.path(), &["notes.txt", "--section", "2-2"]));
        assert!(!exact.contains("end of file"), "{exact}");
        assert!(!read(root.path(), &["notes.txt", "--section", "3-4"])
            .status
            .success());
    }
}

#[test]
fn section_pages_count_only_source_lines_after_clamping() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("notes.txt"), "one\ntwo\n").unwrap();
    for (offset, line) in [("0", "1  one"), ("1", "2  two")] {
        let output = text(&read(
            root.path(),
            &[
                "notes.txt",
                "--section",
                "1-3",
                "--limit",
                "1",
                "--offset",
                offset,
            ],
        ));
        assert!(output.contains("of 2 "), "{output}");
        assert!(output.contains(line), "{output}");
    }
}

#[test]
fn batches_report_file_errors_and_obey_shared_budget() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("one.txt"), "alpha\n".repeat(200)).unwrap();
    fs::write(root.path().join("two.txt"), "beta\n".repeat(200)).unwrap();
    let output = text(&read(root.path(), &["one.txt", "missing.txt", "two.txt"]));
    assert!(
        output.contains("alpha") && output.contains("beta") && output.contains("error:"),
        "{output}"
    );
    let bounded = text(&read(
        root.path(),
        &["one.txt", "two.txt", "--full", "--budget", "100"],
    ));
    assert!(bounded.len() < 1000, "{} bytes", bounded.len());
}

#[test]
fn root_anchors_paths_and_markdown_headings_work() {
    let root = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    fs::write(
        other.path().join("guide.md"),
        "# First\nalpha\n# Second\nbeta\n",
    )
    .unwrap();
    let output = text(&read(
        root.path(),
        &[
            "guide.md",
            "--root",
            other.path().to_str().unwrap(),
            "--section",
            "# Second",
        ],
    ));
    assert!(
        output.contains("beta") && !output.contains("alpha"),
        "{output}"
    );
}

#[test]
fn section_before_read_is_applied_and_combines_with_repeated_sections() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("notes.md"), "one\ntwo\nthree\nfour\n").unwrap();
    let run = |extra: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_tilth"))
            .current_dir(root.path())
            .args(["--section", "1-1", "read", "notes.md"])
            .args(extra)
            .output()
            .unwrap()
    };
    let single = text(&run(&[]));
    assert!(
        single.contains("one") && !single.contains("four"),
        "{single}"
    );
    let combined = text(&run(&["--section", "4-4"]));
    assert!(
        combined.find("one").unwrap() < combined.find("four").unwrap(),
        "{combined}"
    );
    assert!(!combined.contains("three"), "{combined}");
    assert!(!run(&["notes.md"]).status.success());
    assert!(!run(&["--mode", "signature"]).status.success());
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "by design: fixture helpers fail immediately on setup errors and validate command output as UTF-8"
)]
fn markdown_section_titles_report_ambiguity_and_accept_toc_addresses() {
    let root = tempfile::tempdir().unwrap();
    fs::write(
        root.path().join("guide.md"),
        "# First\n## Shared\nalpha\n# Second\n## Shared\nbeta\n## Unique\ngamma\n",
    )
    .unwrap();
    let plain = text(&read(root.path(), &["guide.md", "--section", "Unique"]));
    assert!(
        plain.contains("gamma") && !plain.contains("beta"),
        "{plain}"
    );
    // Cover the original implicit file-read CLI as well as explicit read.
    let ambiguous = Command::new(env!("CARGO_BIN_EXE_tilth"))
        .current_dir(root.path())
        .args(["guide.md", "--section", "Shared"])
        .output()
        .unwrap();
    assert_eq!(ambiguous.status.code(), Some(3));
    let error = String::from_utf8(ambiguous.stderr).unwrap();
    assert!(error.contains("toc:1.1  First > Shared"), "{error}");
    assert!(error.contains("toc:2.1  Second > Shared"), "{error}");
    let selected = text(&read(root.path(), &["guide.md", "--section", "toc:2.1"]));
    assert!(
        selected.contains("beta") && !selected.contains("alpha"),
        "{selected}"
    );
    let mixed = text(&read(
        root.path(),
        &[
            "guide.md",
            "--section",
            "1-1",
            "--section",
            "Unique",
            "--section",
            "toc:2.1",
        ],
    ));
    assert!(mixed.contains("─── lines 1-1 ───"), "{mixed}");
    assert!(
        mixed.find("gamma").unwrap() < mixed.find("beta").unwrap(),
        "{mixed}"
    );
}
