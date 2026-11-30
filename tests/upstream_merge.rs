//! Regressions at the boundaries between fork features and the upstream core.

use std::path::Path;
use std::process::Command;

#[expect(
    clippy::expect_used,
    reason = "by design: failure to launch the fixture command terminates the test"
)]
fn run(root: &Path, args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_tilth"))
        .current_dir(root)
        .args(args)
        .output()
        .expect("run fixture command");
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn compact_searches_keep_matches_after_invalid_utf8() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("latin1.txt"),
        b"find me caf\xe9\nfind me two\nfind me three\n",
    )
    .unwrap();
    let text = run(
        root.path(),
        &[
            "search", "--query", "find me", "--kind", "content", "--select", "count",
        ],
    );
    assert!(text.contains("3 matches"), "{text}");

    std::fs::write(
        root.path().join("lib.rs"),
        b"fn target() {}\n// target caf\xe9\nfn caller() { target(); }\n",
    )
    .unwrap();
    let text = run(
        root.path(),
        &[
            "search", "--query", "target", "--kind", "symbol", "--select", "count",
        ],
    );
    assert!(text.contains("3 matches"), "{text}");
}

#[test]
fn cpp_headers_are_refined_before_definition_projection() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("box.h"),
        "template <typename T> class Box { public: T get() { return T(); } };\n",
    )
    .unwrap();
    for name in ["Box", "get"] {
        let text = run(
            root.path(),
            &[
                "search",
                "--query",
                name,
                "--kind",
                "symbol",
                "--select",
                "definitions",
            ],
        );
        assert!(text.contains("box.h"), "{name}: {text}");
    }
}

#[test]
fn ruby_punctuation_names_keep_their_usages() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("model.rb"),
        "class Model\n  def save!\n  end\nend\nm.save!\n",
    )
    .unwrap();
    let text = run(
        root.path(),
        &[
            "search", "--query", "save!", "--kind", "symbol", "--select", "count",
        ],
    );
    assert!(text.contains("2 matches"), "{text}");
}

#[test]
fn qualified_projection_reports_other_owners() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("lib.rs"),
        "struct A; impl A { fn run() {} }\nstruct B; impl B { fn run() {} }\n",
    )
    .unwrap();
    let text = run(
        root.path(),
        &[
            "search",
            "--query",
            "Missing::run",
            "--kind",
            "symbol",
            "--select",
            "count",
        ],
    );
    assert!(text.contains("0 matches"), "{text}");
    assert!(text.contains("A::run") && text.contains("B::run"), "{text}");
}

#[test]
fn qualified_go_callers_find_bare_call_sites() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("main.go"),
        "package main\ntype Engine struct {}\nfunc (e *Engine) handle() {}\nfunc caller(e *Engine) { e.handle() }\n",
    )
    .unwrap();
    let text = run(root.path(), &["Engine.handle", "--callers"]);
    assert!(
        text.contains("main.go") && text.contains("caller"),
        "{text}"
    );
}

#[test]
fn signature_hashes_preserve_the_physical_bom() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("lib.rs"), "\u{feff}fn sample() {}\n").unwrap();
    let signature = run(root.path(), &["read", "lib.rs", "--mode", "signature"]);
    let edit = run(root.path(), &["read", "lib.rs", "--edit", "--full"]);
    let anchor = edit
        .lines()
        .find_map(|l| l.split_once('|').map(|(a, _)| a))
        .unwrap();
    assert!(
        signature
            .lines()
            .any(|l| l.starts_with(&format!("{anchor}|"))),
        "{signature}\n{edit}"
    );
}

#[test]
fn ts_dependencies_search_exported_aliases_and_skip_binary_importers() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("target.ts"),
        "function internal() {}\nexport { internal as external };\n",
    )
    .unwrap();
    std::fs::write(
        root.path().join("use.ts"),
        "import { external } from './target';\nexport function use() { external(); }\n",
    )
    .unwrap();
    std::fs::write(
        root.path().join("binary.ts"),
        b"\0import { external } from './target';\nexport function bad() { external(); }\n",
    )
    .unwrap();
    let output = run(root.path(), &["target.ts", "--deps"]);
    assert!(
        output.contains("external") && output.contains("use.ts:2"),
        "{output}"
    );
    assert!(!output.contains("binary.ts"), "{output}");
}

#[test]
fn grok_excludes_recursive_method_callers() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("walker.ts"),
        "class Walker {\n  walk(n: number): number {\n    return n ? this.walk(n - 1) : 0;\n  }\n}\nexport function start(w: Walker) { return w.walk(3); }\n",
    )
    .unwrap();
    let overview = run(root.path(), &["grok", "Walker.walk"]);
    assert!(overview.contains("## callers (1)"), "{overview}");
    for args in [
        &["grok", "Walker.walk"][..],
        &["grok", "Walker.walk", "--section", "callers"],
    ] {
        let out = run(root.path(), args);
        assert!(out.contains("in start()"), "{out}");
        assert!(!out.contains("in Walker.walk()"), "{out}");
    }
}

#[test]
fn grok_preserves_same_named_callers_nested_under_another_owner() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("main.ts"),
        "class A {\n  run(a: A) {\n    class B {\n      run() { a.run(a); }\n    }\n  }\n}\n",
    )
    .unwrap();
    let out = run(root.path(), &["grok", "A.run", "--section", "callers"]);
    assert!(out.contains("in B.run()"), "{out}");
}

#[test]
fn grok_names_oversized_imports_that_may_define_callees() {
    let root = tempfile::tempdir().unwrap();
    let padding = "// padding\n".repeat(tilth_core::source::MAX_FILE_SIZE as usize / 11 + 1);
    std::fs::write(
        root.path().join("big.js"),
        format!("export function bigHelper() {{}}\n{padding}"),
    )
    .unwrap();
    std::fs::write(root.path().join("unused.js"), &padding).unwrap();
    std::fs::write(
        root.path().join("main.js"),
        "import { bigHelper } from './big';\nimport './unused';\nexport function target() { bigHelper(); }\n",
    )
    .unwrap();
    for args in [
        &["grok", "target"][..],
        &["grok", "target", "--section", "callees"],
    ] {
        let out = run(root.path(), args);
        assert!(out.contains("callees may be defined in big.js"), "{out}");
        assert!(!out.contains("unused.js"), "{out}");
    }
}

#[test]
fn qualified_usage_note_survives_search_pagination_and_multiple_scopes() {
    let root = tempfile::tempdir().unwrap();
    let src = root.path().join("src");
    let tests = root.path().join("tests");
    std::fs::create_dir(&src).unwrap();
    std::fs::create_dir(&tests).unwrap();
    std::fs::write(
        src.join("engine.rs"),
        "struct Engine;\nimpl Engine { fn run(&self) {} }\nfn drive(e: Engine) { e.run(); }\n",
    )
    .unwrap();
    for args in [
        &["Engine::run", "--scope", "src"][..],
        &["Engine::run", "--scope", "src", "--limit", "1"],
        &["Engine::run", "--scope", "src", "--scope", "tests"],
    ] {
        let output = run(root.path(), args);
        assert!(output.contains("0 usages"), "{output}");
        assert!(output.contains("Usages match the text"), "{output}");
    }
}
