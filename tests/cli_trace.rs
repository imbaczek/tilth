use std::fmt::Write as _;
use std::process::Command;
#[expect(
    clippy::unwrap_used,
    reason = "by design: fixture helpers fail immediately on setup errors and validate command output as UTF-8"
)]
fn run(root: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_tilth"))
        .current_dir(root)
        .arg("trace")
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
fn text(out: std::process::Output) -> String {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}
#[test]
fn direct_chain_reverse_chain_cycles_and_depth_have_precise_claims() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("a.rs"),
        "fn start() { middle(); }\nfn middle() { end(); }\nfn end() { start(); }\n",
    )
    .unwrap();
    let out = text(run(dir.path(), &["start", "--to", "end", "--depth", "2"]));
    assert!(
        out.contains("Path found")
            && out.contains("call site a.rs:1")
            && out.contains("call site a.rs:2"),
        "{out}"
    );
    assert!(!out.contains("Results may be incomplete"), "{out}");
    let out = text(run(
        dir.path(),
        &[
            "end",
            "--to",
            "start",
            "--direction",
            "callers",
            "--depth",
            "2",
        ],
    ));
    assert!(out.contains("Path found"), "{out}");
    let out = text(run(dir.path(), &["start", "--to", "end", "--depth", "1"]));
    assert!(
        out.contains("No path found within depth 1") && !out.contains("Results may be incomplete"),
        "{out}"
    );
    let out = text(run(dir.path(), &["start", "--depth", "16"]));
    assert_eq!(out.matches("call site").count(), 3, "{out}");
}
#[test]
fn duplicate_names_do_not_fabricate_paths_and_missing_scopes_do_not_widen() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("a.rs"),
        "fn start() { duplicate(); }\nfn duplicate() {}\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("b.rs"), "fn duplicate() {}\n").unwrap();
    let out = text(run(dir.path(), &["start"]));
    assert!(
        out.contains("ambiguous call targets")
            && out.contains("duplicate")
            && !out.contains("call site"),
        "{out}"
    );
    let out = text(run(dir.path(), &["duplicate"]));
    assert!(out.contains("ambiguous (2 declarations)"), "{out}");
    assert!(!run(dir.path(), &["start", "--scope", "missing"])
        .status
        .success());
}
#[test]
fn lisp_direct_calls_quotes_local_bindings_and_dynamic_calls() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.lisp"),"(defun start () (MIDDLE))\n(defun middle () (|end,name|))\n(defun |end,name| () 42)\n(defun quoted () '(middle) #'middle (quote (middle)))\n(defun local () (flet ((middle () 1)) (middle)))\n(defun dynamic (fn) (funcall fn))\n").unwrap();
    let out = text(run(
        dir.path(),
        &["START", "--to", "|end,name|", "--depth", "2"],
    ));
    assert!(out.contains("Path found"), "{out}");
    let out = text(run(dir.path(), &["quoted"]));
    assert!(!out.contains("call site"), "{out}");
    let out = text(run(dir.path(), &["local"]));
    assert!(
        out.contains("lexically bound") && !out.contains("call site"),
        "{out}"
    );
    let out = text(run(dir.path(), &["dynamic"]));
    assert!(out.contains("dynamic Lisp invocation"), "{out}");
}
#[test]
fn generated_and_generic_lisp_calls_report_their_limits() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.lisp"),"(defmacro make-generated () `(defun generated () 1))\n(defun start () (generated))\n(defgeneric dispatch (x))\n(defmethod dispatch ((x number)) x)\n(defun caller (x) (dispatch x))\n").unwrap();
    let out = text(run(dir.path(), &["start"]));
    assert!(
        out.contains("unresolved calls")
            && out.contains("generated")
            && out.contains("Results may be incomplete"),
        "{out}"
    );
    let out = text(run(dir.path(), &["caller"]));
    assert!(
        out.contains("ambiguous call targets") && out.contains("dispatch"),
        "{out}"
    );
}
#[test]
#[expect(
    clippy::format_collect,
    reason = "by design: the fixture generator favors a readable source template over allocation tuning"
)]
fn output_budget_json_and_validation() {
    let dir = tempfile::tempdir().unwrap();
    let source = format!(
        "fn start() {{ {} }}\n{}",
        (0..20)
            .map(|i| format!("target{i}();"))
            .collect::<Vec<_>>()
            .join(" "),
        (0..20)
            .map(|i| format!("fn target{i}() {{}}\n"))
            .collect::<String>()
    );
    std::fs::write(dir.path().join("a.rs"), source).unwrap();
    let out = text(run(dir.path(), &["start", "--budget", "100"]));
    assert!(
        out.contains("Output incomplete") && out.len() < 500,
        "{out}"
    );
    let out = run(dir.path(), &["start", "--json"]);
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(value["output"]
        .as_str()
        .unwrap()
        .contains("Static syntactic calls"));
    for args in [
        vec!["start", "--depth", "0"],
        vec!["start", "--depth", "17"],
        vec!["start", "--direction", "bad"],
    ] {
        assert!(!run(dir.path(), &args).status.success(), "{args:?}");
    }
}

#[test]
fn rust_namespaces_callbacks_and_macro_names_do_not_fabricate_function_paths() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.rs"),"mod a { fn target() {} } mod b { fn start() { target(); } }\nfn callback() {}\nfn via_callback(callback: fn()) { callback(); }\nmacro_rules! same { () => {} }\nfn same() {}\nfn via_macro() { same!(); }\n").unwrap();
    for (from, to, reason) in [
        ("b::start", "a::target", "namespace"),
        ("via_callback", "callback", "lexically bound Rust"),
        ("via_macro", "same", "macro invocation"),
    ] {
        let out = text(run(dir.path(), &[from, "--to", to]));
        assert!(
            out.contains("No path found") && out.contains(reason) && !out.contains("call site"),
            "{out}"
        );
    }
}
#[test]
fn lisp_binding_lists_are_not_function_calls() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.lisp"),"(defun item () 1)\n(defun consume (x) x)\n(defun start (items) (dolist (item items) (consume item)))\n(defun values-test () (multiple-value-bind (item) (values 1) (consume item)))\n").unwrap();
    for from in ["start", "values-test"] {
        let out = text(run(dir.path(), &[from, "--to", "item"]));
        assert!(out.contains("No path found"), "{out}");
        assert!(!out.contains(" -> item "), "{out}");
    }
}

#[test]
fn rust_qualified_paths_and_pattern_shadowing_are_explicit() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.rs"),"mod a { fn start() { self::end(); } fn end() {} }\nfn outer() { crate::a::end(); }\nfn callback() {}\nfn pattern() { if let Some(callback)=None::<fn()> { callback(); } }\n").unwrap();
    for from in ["a::start", "outer"] {
        let out = text(run(dir.path(), &[from, "--to", "a::end"]));
        assert!(out.contains("Path found"), "{out}");
    }
    let out = text(run(dir.path(), &["pattern", "--to", "callback"]));
    assert!(
        out.contains("No path found") && out.contains("lexically bound Rust"),
        "{out}"
    );
}
#[test]
fn lisp_package_names_and_reader_conditionals_are_not_silent() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.lisp"),"(defun pkg:quote () 1)\n(defun start () (pkg:quote))\n(defun target () 2)\n(defun conditional () #+sbcl (target))\n").unwrap();
    let out = text(run(dir.path(), &["start", "--to", "pkg:quote"]));
    assert!(out.contains("Path found"), "{out}");
    let out = text(run(dir.path(), &["conditional", "--to", "target"]));
    assert!(out.contains("reader-conditional"), "{out}");
}

#[test]
fn rust_generic_calls_and_unsupported_dynamic_syntax_are_accounted_for() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("a.rs"),
        "fn target<T>() {}\nfn start() { target::<u32>(); }\nfn dynamic(f: fn()) { (f)(); }\n",
    )
    .unwrap();
    let out = text(run(dir.path(), &["start", "--to", "target"]));
    assert!(out.contains("Path found"), "{out}");
    let out = text(run(dir.path(), &["dynamic"]));
    assert!(
        out.contains("unsupported call expression") && out.contains("Results may be incomplete"),
        "{out}"
    );
}

#[test]
fn c_functions_and_pointer_declarators_are_named_and_traced() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.c"),"static int leaf(int x) { return x; }\nstatic int (*pick(void))(int) { return leaf; }\nstatic int start(void) { return leaf(1); }\n").unwrap();
    let out = text(run(dir.path(), &["start", "--to", "leaf"]));
    assert!(out.contains("Path found"), "{out}");
    let out = text(run(dir.path(), &["pick"]));
    assert!(out.contains("Start: pick"), "{out}");
}
#[test]
fn lisp_prog_bindings_case_keys_and_phase_limits_are_explicit() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.lisp"),"(defun item () 1)\n(defun start () (prog ((item 1)) (return item)))\n(defun choice (x) (case x ((item) 1)))\n(defun typed (x) (typecase x ((item) 1)))\n(defun loaded () (load-time-value (item)))\n").unwrap();
    for from in ["start", "choice", "typed"] {
        let out = text(run(dir.path(), &[from, "--to", "item"]));
        assert!(out.contains("No path found"), "{out}");
    }
    let out = text(run(dir.path(), &["loaded"]));
    assert!(out.contains("evaluation phase"), "{out}");
}
#[test]
fn rust_later_local_items_and_deferred_bodies_do_not_invent_runtime_calls() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.rs"),"fn target() {}\nfn local() { target(); fn target() {} }\nfn deferred() { let future=async { target(); }; }\n#[doc = \"cfg\"]\nfn clean() { target(); }\n").unwrap();
    for from in ["local", "deferred"] {
        let out = text(run(dir.path(), &[from, "--to", "target"]));
        assert!(
            out.contains("No path found") && out.contains("Results may be incomplete"),
            "{out}"
        );
    }
    let out = text(run(dir.path(), &["clean", "--to", "target"]));
    assert!(!out.contains("conditional compilation"), "{out}");
}

#[test]
fn a_proven_path_does_not_warn_about_unrelated_branches_or_languages() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("a.rs"),
        "fn start() { end(); unknown(); }\nfn end() {}\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("large.rs"), "x".repeat(500_001)).unwrap();
    let out = text(run(dir.path(), &["start", "--to", "end"]));
    assert!(
        out.contains("Path found") && !out.contains("Results may be incomplete"),
        "{out}"
    );
    let out = text(run(dir.path(), &["start"]));
    assert!(out.contains("unresolved calls"), "{out}");
}

#[test]
fn rust_binding_index_handles_large_blocks_and_receiver_names_separately() {
    let dir = tempfile::tempdir().unwrap();
    let mut source = String::from("fn target() {}\nfn stress() { target();\n");
    for i in 0..3000 {
        let _ = writeln!(source, "let target=||{{}}; let value{i}=0; target();");
    }
    source.push_str("}\nstruct A; impl A { fn target(&self) {} fn method(&self,target:fn()) { self.target(); } }\n");
    std::fs::write(dir.path().join("a.rs"), source).unwrap();
    let out = text(run(dir.path(), &["stress"]));
    assert_eq!(out.matches("call site").count(), 1, "{out}");
    let out = text(run(dir.path(), &["A::method"]));
    assert!(!out.contains("lexically bound Rust"), "{out}");
}

#[test]
#[ignore = "requires sibling postgres, sbcl and filebrowser source trees"]
fn neighboring_source_corpora_smoke() {
    let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let cases = [
        (
            "../postgres/src/backend/tcop",
            "PostgresMain",
            "exec_simple_query",
            "Path found",
        ),
        (
            "../postgres/src/lisp",
            "parse-statements",
            "parse-statement",
            "Path found",
        ),
        (
            "../sbcl/src/pcl",
            "update-dfun",
            "compute-discriminating-function",
            "ambiguous",
        ),
        (
            "../filebrowser/http",
            "NewHandler",
            "getStaticHandlers",
            "Path found",
        ),
        (
            "../filebrowser/frontend/src/api",
            "files.ts:68",
            "fetchURL",
            "Path found",
        ),
    ];
    for (scope, from, to, expected) in cases {
        let out = text(run(
            repo,
            &[from, "--to", to, "--scope", scope, "--budget", "1500"],
        ));
        assert!(out.contains(expected), "{scope}: {out}");
    }
}

#[test]
fn selected_cfg_paths_and_import_shadowing_cannot_be_clean_witnesses() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.rs"),"#[cfg(feature=\"x\")] fn end() {}\nfn start() { end(); }\nfn target() {}\nfn imported() { use other::target; target(); }\n").unwrap();
    let out = text(run(dir.path(), &["start", "--to", "end"]));
    assert!(out.contains("conditional compilation"), "{out}");
    let out = text(run(dir.path(), &["imported", "--to", "target"]));
    assert!(
        out.contains("No path found") && out.contains("lexically bound Rust"),
        "{out}"
    );
}

#[test]
fn uncaptured_c_function_pointer_syntax_is_not_silent() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("a.c"),
        "int start(int (*callback)(void)) { return (*callback)(); }\n",
    )
    .unwrap();
    let out = text(run(dir.path(), &["start"]));
    assert!(
        out.contains("call-like syntax") && out.contains("Results may be incomplete"),
        "{out}"
    );
}

#[test]
fn rust_self_methods_keep_receiver_uncertainty_but_find_the_path() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("a.rs"),
        "struct Foo; impl Foo { fn start(&self) { self.end(); } fn end(&self) {} }\n",
    )
    .unwrap();
    let out = text(run(dir.path(), &["Foo::start", "--to", "Foo::end"]));
    assert!(
        out.contains("Path found") && out.contains("receiver dispatch"),
        "{out}"
    );
}

#[test]
fn mixed_language_file_cap_keeps_lisp_and_reports_external_callees() {
    let dir = tempfile::tempdir().unwrap();
    let c = dir.path().join("a-c");
    let lisp = dir.path().join("z-lisp");
    std::fs::create_dir(&c).unwrap();
    std::fs::create_dir(&lisp).unwrap();
    for i in 0..2001 {
        std::fs::write(
            c.join(format!("{i:04}.c")),
            "int unrelated(void) { return external_c(); }\n",
        )
        .unwrap();
    }
    std::fs::write(
        lisp.join("backend.lisp"),
        "(defun set-backend-state (state) (sb-thread:condition-broadcast state))\n(defun caller () (set-backend-state :ready))\n",
    ).unwrap();
    let out = text(run(dir.path(), &["set-backend-state"]));
    assert!(out.contains("Start: set-backend-state"), "{out}");
    assert!(out.contains("source-file work limit"), "{out}");
    assert!(
        out.contains("unresolved calls") && out.contains("sb-thread:condition-broadcast"),
        "{out}"
    );
    assert!(out.contains("--direction callers"), "{out}");
    let out = text(run(
        dir.path(),
        &["set-backend-state", "--direction", "callers"],
    ));
    assert!(
        out.replace('\\', "/")
            .contains("caller  z-lisp/backend.lisp:2 -> set-backend-state"),
        "{out}"
    );
    assert!(!out.contains("external_c"), "{out}");
}

#[test]
fn unresolved_callees_are_visible_among_many_lisp_limitations() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("backend.lisp"),
        "(defun start () (external-op))\n(defun noise () (loop for x in xs collect (foo x)) (lambda () 1) ((computed) 1) (eval-when (:execute) (foo)) (setf (slot x) 1) (handler-case (foo) (error () (bar))) (flet ((local () 1)) (local)) \u{0060}(foo) #+sbcl (foo) (with-open-file (s p) (foo s)) (with-slots (x) obj (foo x)))\n"
    ).unwrap();
    let out = text(run(dir.path(), &["start"]));
    assert!(
        out.contains("unresolved calls") && out.contains("external-op"),
        "{out}"
    );
}

#[test]
fn typescript_receivers_disambiguate_this_super_static_and_instances() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("a.ts"),
        r"
class Base { method() {} static ping() {} }
class Other { method() {} static ping() {} }
class Child extends Base {
  method() { super.method(); }
  start() { this.method(); }
  static startStatic() { this.ping(); super.ping(); }
}
function instance() { const child = new Child(); child.method(); }
function typed(child: Child) { child.method(); }
function directStatic() { Child.ping(); }
",
    )
    .unwrap();
    for (from, to) in [
        ("Child::start", "Child::method"),
        ("Child::method", "Base::method"),
        ("Child::startStatic", "Base::ping"),
        ("instance", "Child::method"),
        ("typed", "Child::method"),
        ("directStatic", "Base::ping"),
    ] {
        let out = text(run(dir.path(), &[from, "--to", to, "--depth", "1"]));
        assert!(out.contains("Path found"), "{from} -> {to}: {out}");
    }
    let out = text(run(
        dir.path(),
        &["Child::method", "--direction", "callers", "--depth", "1"],
    ));
    assert!(
        out.contains("Child::start") && out.contains("instance") && out.contains("typed"),
        "{out}"
    );
}
#[test]
fn typescript_unknown_shadowed_and_wrong_dispatch_receivers_do_not_fabricate_edges() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("a.ts"),
        r"
class Target { method() {} static ping() {} }
function unknown(value: any) { value.method(); }
function shadowed(Target: any) { Target.ping(); }
function wrongStatic() { Target.method(); }
function wrongInstance() { const value = new Target(); value.ping(); }
class Nested { start() { function callback() { this.method(); } } method() {} }
",
    )
    .unwrap();
    for name in [
        "unknown",
        "shadowed",
        "wrongStatic",
        "wrongInstance",
        "callback",
    ] {
        let out = text(run(dir.path(), &[name, "--depth", "1"]));
        assert!(!out.contains("call site"), "{name}: {out}");
        assert!(out.contains("receiver"), "{name}: {out}");
    }
}
#[test]
fn typescript_import_aliases_namespace_and_reexports_resolve_within_scope() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("base.ts"),
        "export class Base { static ping() {} method() {} }\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("barrel.ts"),
        "export { Base as Renamed } from './base.js';\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("app.ts"),
        r"
import { Renamed as Alias } from './barrel.js';
import * as ns from './base.js';
function named() { Alias.ping(); }
function namespaced() { ns.Base.ping(); }
class Child extends Alias { start() { super.method(); } }
",
    )
    .unwrap();
    for (from, to) in [
        ("named", "Base::ping"),
        ("namespaced", "Base::ping"),
        ("Child::start", "Base::method"),
    ] {
        let out = text(run(dir.path(), &[from, "--to", to, "--depth", "1"]));
        assert!(out.contains("Path found"), "{from}: {out}");
    }
}

#[test]
fn javascript_shadowing_accessors_and_reassignments_are_not_method_edges() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("a.js"),
        r"
class Target { method() {} static ping() {} get factory() { return () => {}; } }
class Other { method() {} }
function shadowed(Target) { Target.ping(); }
function destructured({Target}) { Target.ping(); }
function reassigned() { let x = new Target(); x = new Other(); x.method(); }
function getter() { const x = new Target(); x.factory(); }
",
    )
    .unwrap();
    for name in ["shadowed", "destructured", "reassigned", "getter"] {
        let out = text(run(dir.path(), &[name, "--depth", "1"]));
        assert!(!out.contains("call site"), "{name}: {out}");
        assert!(out.contains("receiver"), "{name}: {out}");
    }
}
#[test]
fn typescript_union_receiver_does_not_pick_first_type() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.ts"), "class A { method() {} }\nclass B { method() {} }\nfunction start(value: A | B) { value.method(); }\n").unwrap();
    let out = text(run(dir.path(), &["start"]));
    assert!(
        !out.contains("call site") && out.contains("compound or dynamic"),
        "{out}"
    );
}

#[test]
fn destructuring_assignment_invalidates_receiver_inference() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.js"), "class A { method() {} }\nclass B { method() {} }\nfunction start() { let x = new A(); ({x} = {x: new B()}); x.method(); }\n").unwrap();
    let out = text(run(dir.path(), &["start"]));
    assert!(
        !out.contains("call site") && out.contains("reassigned"),
        "{out}"
    );
}

#[test]
fn export_stars_resolve_unique_classes_and_reject_namespace_or_conflicting_values() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("base.ts"),
        "export class Base { static ping() {} }\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("other.ts"), "export function Base() {}\n").unwrap();
    for (barrel, expected) in [
        ("export * from './base.js';", true),
        ("export * as ns from './base.js';", false),
        (
            "export * from './base.js'; export * from './other.js';",
            false,
        ),
    ] {
        std::fs::write(dir.path().join("barrel.ts"), barrel).unwrap();
        std::fs::write(
            dir.path().join("app.ts"),
            "import { Base } from './barrel.js';\nfunction start() { Base.ping(); }\n",
        )
        .unwrap();
        let out = text(run(
            dir.path(),
            &["start", "--to", "Base::ping", "--depth", "1"],
        ));
        assert_eq!(out.contains("Path found"), expected, "{barrel}: {out}");
    }
}

#[test]
fn typescript_callbacks_are_callers_without_registration_edges() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("a.ts"),
        r"
class Zone { static run() {} }
function register() {
  it('first', () => { Zone.run(); });
  it('second', function () { Zone.run(); });
}
const direct = () => { Zone.run(); };
function invoke() { direct(); }
",
    )
    .unwrap();
    let out = text(run(
        dir.path(),
        &["Zone::run", "--direction", "callers", "--depth", "1"],
    ));
    assert_eq!(out.matches("call site").count(), 3, "{out}");
    assert!(
        out.contains("it('first') callback")
            && out.contains("it('second') callback")
            && out.contains("direct"),
        "{out}"
    );
    let out = text(run(
        dir.path(),
        &["register", "--to", "Zone::run", "--depth", "4"],
    ));
    assert!(
        !out.contains("Path found") && !out.contains("call site"),
        "{out}"
    );
    let out = text(run(
        dir.path(),
        &["invoke", "--to", "Zone::run", "--depth", "2"],
    ));
    assert!(
        out.contains("Path found") && out.matches("call site").count() == 2,
        "{out}"
    );
}
#[test]
fn callback_this_is_lexical_only_in_arrows_and_same_line_callbacks_are_distinct() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.ts"), r"
class Target {
  method() {}
  register() { it('same', () => this.method()); it('same', () => this.method()); it('dynamic', function () { this.method(); }); }
}
").unwrap();
    let out = text(run(
        dir.path(),
        &["Target::method", "--direction", "callers", "--depth", "1"],
    ));
    assert_eq!(out.matches("call site").count(), 2, "{out}");
    assert!(out.contains("it('same') callback"), "{out}");
    let labels: std::collections::HashSet<_> = out
        .lines()
        .filter(|line| line.contains("-> Target::method"))
        .collect();
    assert_eq!(
        labels.len(),
        2,
        "same-line callbacks need distinct identities: {out}"
    );
    let out = text(run(
        dir.path(),
        &["Target::register", "--to", "Target::method", "--depth", "4"],
    ));
    assert!(!out.contains("Path found"), "{out}");
}

#[test]
fn callback_bindings_are_lexical_and_do_not_leak_to_other_functions() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("a.js"),
        r"
function target() {}
function local() { const cb = () => target(); cb(); }
function outside() { cb(); hidden(); }
const named = function hidden() { target(); };
function shadowed(cb) { cb(); }
",
    )
    .unwrap();
    for name in ["outside", "shadowed"] {
        let out = text(run(dir.path(), &[name, "--to", "target", "--depth", "3"]));
        assert!(
            !out.contains("Path found") && !out.contains("call site"),
            "{name}: {out}"
        );
    }
    let out = text(run(
        dir.path(),
        &["local", "--to", "target", "--depth", "2"],
    ));
    assert!(out.contains("Path found"), "{out}");
}

#[test]
fn callback_tdz_is_unresolved_and_duplicate_named_callbacks_have_distinct_labels() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("a.ts"),
        r"
function target() {}
function later() { cb(); const cb = () => target(); }
function blocks() { {const cb = () => target(); cb();} {const cb = () => target(); cb();} }
",
    )
    .unwrap();
    let out = text(run(
        dir.path(),
        &["later", "--to", "target", "--depth", "2"],
    ));
    assert!(
        !out.contains("Path found") && out.contains("declared later"),
        "{out}"
    );
    let out = text(run(
        dir.path(),
        &["target", "--direction", "callers", "--depth", "1"],
    ));
    let labels: std::collections::HashSet<_> = out
        .lines()
        .filter(|line| line.starts_with("blocks::cb") && line.contains("-> target"))
        .collect();
    assert_eq!(labels.len(), 2, "{out}");
}

#[test]
fn dotted_and_structural_selectors_choose_the_same_trace_declarations() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("a.ts"),
        "class A { start() { this.finish(); } finish() {} }\nclass B { start() {} finish() {} }\n",
    )
    .unwrap();
    for (from, to) in [
        ("A.start", "A.finish"),
        ("A::start", "A::finish"),
        ("A.start@1", "A::finish@1"),
        ("a.ts:1", "A.finish"),
    ] {
        let out = text(run(dir.path(), &[from, "--to", to, "--depth", "1"]));
        // file:line is deliberately ambiguous when multiple declarations share it.
        if from == "a.ts:1" {
            assert!(out.contains("ambiguous"), "{out}");
        } else {
            assert!(out.contains("Path found"), "{from}: {out}");
        }
    }
}

#[test]
fn javascript_unsupported_call_shapes_have_specific_diagnostics() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.js"), "function target() {}\nfunction start(object, key) { new Date(); object[key](); (() => target())(); }\n").unwrap();
    let out = text(run(dir.path(), &["start"]));
    assert!(
        out.contains("constructor calls are not traced")
            && out.contains("computed member calls are not resolved")
            && out.contains("immediately invoked"),
        "{out}"
    );
    assert!(!out.contains("call site"), "{out}");
}

#[test]
fn private_method_aliases_and_positive_path_limitations_are_preserved() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.ts"), "class Target { start(object: any, key: string) { this.#finish(); object[key](); (() => this.#finish())(); } #finish() {} }\n").unwrap();
    let out = text(run(
        dir.path(),
        &["Target.start", "--to", "Target.#finish", "--depth", "1"],
    ));
    assert!(
        out.contains("Path found")
            && out.contains("computed member")
            && out.contains("immediately invoked"),
        "{out}"
    );
    let out = Command::new(env!("CARGO_BIN_EXE_tilth"))
        .current_dir(dir.path())
        .args(["search", "Target.#finish", "--select", "signatures"])
        .output()
        .unwrap();
    let out = text(out);
    assert!(
        out.contains("definitions 1-1 of 1") && out.contains("#finish()"),
        "{out}"
    );
}

#[test]
fn object_literal_this_and_reassigned_class_bindings_do_not_inherit_outer_class_identity() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("a.js"),
        r"
class Outer { method() {} start() { const object = { invoke() { this.method(); } }; } }
class Target { static ping() {} }
function reassigned() { Target = other; Target.ping(); }
",
    )
    .unwrap();
    for name in ["Outer::start", "reassigned"] {
        let out = text(run(dir.path(), &[name, "--depth", "1"]));
        assert!(!out.contains("call site"), "{name}: {out}");
    }
}

#[test]
fn exported_function_wrappers_do_not_duplicate_callable_identity() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.ts"), "export async function start() { await finish(); }\nexport async function finish() {}\nexport default function defaultFn() { finish(); }\nexport function* generator() { finish(); }\nexport\nasync function multiline() { finish(); }\n").unwrap();
    for name in ["start", "defaultFn", "generator", "multiline@6", "a.ts:6"] {
        let out = text(run(dir.path(), &[name, "--to", "finish", "--depth", "1"]));
        assert!(
            out.contains("Path found") && out.matches("call site").count() == 1,
            "{name}: {out}"
        );
    }
    let out = text(run(
        dir.path(),
        &["finish", "--direction", "callers", "--depth", "1"],
    ));
    assert_eq!(out.matches("call site").count(), 4, "{out}");
}
