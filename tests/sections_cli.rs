use std::process::Command;

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "by design: fixture helpers fail immediately on setup errors and validate command output as UTF-8"
)]
fn repeated_sections_work_for_shorthand_and_read_commands() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sample.txt");
    std::fs::write(&path, "alpha\nbravo\ncharlie\ndelta\necho\n").unwrap();
    for args in [
        vec!["sample.txt", "--section", "4-5", "--section", "1-2"],
        vec!["read", "sample.txt", "--section", "4-5", "--section", "1-2"],
        vec![
            "--section",
            "4-5",
            "search",
            "sample.txt",
            "--section",
            "1-2",
        ],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_tilth"))
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let out = String::from_utf8(output.stdout).unwrap();
        assert!(
            out.find("delta").unwrap() < out.find("alpha").unwrap(),
            "{out}"
        );
        assert!(!out.contains("charlie"), "{out}");
    }
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "by design: fixture helpers fail immediately on setup errors and validate command output as UTF-8"
)]
fn repeated_sections_page_and_reject_excess() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("sample.txt"),
        "alpha\nbravo\ncharlie\ndelta\n",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_tilth"))
        .current_dir(dir.path())
        .args([
            "sample.txt",
            "--section",
            "1-2",
            "--section",
            "4-4",
            "--offset",
            "1",
            "--limit",
            "1",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let out = String::from_utf8(output.stdout).unwrap();
    assert!(
        out.contains("bravo") && !out.contains("alpha") && !out.contains("delta"),
        "{out}"
    );
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tilth"));
    cmd.current_dir(dir.path()).arg("sample.txt");
    for _ in 0..21 {
        cmd.args(["--section", "1-1"]);
    }
    assert!(!cmd.output().unwrap().status.success());
}

#[test]
fn empty_file_rejects_invalid_section_selectors() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("empty.md"), "").unwrap();
    for args in [
        &["read", "empty.md", "--section", "0-5"][..],
        &["read", "empty.md", "--section", "+0-5"],
        &["read", "empty.md", "--section", "Title", "--section", "5-4"],
        &["read", "empty.md", "--section", "toc:0"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_tilth"))
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success(), "{args:?}");
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains(args[args.len() - 1]), "{error}");
    }
}
