use crate::lang::outline::get_outline_entries;
use crate::types::Lang;
mod signature_change_classification_regression_tests {
    use crate::diff::matching::{build_diff_symbols, match_symbols};
    use crate::diff::ChangeType;
    use crate::lang::outline::get_outline_entries;
    use crate::types::Lang;

    #[test]
    fn decorated_method_diff_keeps_full_ast_signature_and_token_comparison() {
        let old = "class Service {\n @First()\n @Second()\n method(value: string):\n One | Two { return value; }\n}\n";
        let new = "class Service {\n @First()\n @Second()\n method(value: string):\n | One\n | Two { return value; }\n}\n";
        let symbols = |source: &str| {
            build_diff_symbols(
                &get_outline_entries(source, Lang::TypeScript),
                source,
                Lang::TypeScript,
            )
        };
        let old_symbols = symbols(old);
        let method = old_symbols
            .iter()
            .find(|s| s.identity.name == "method")
            .unwrap();
        assert_eq!(method.entry.start_line, 4);
        let signature = method.entry.signature.as_deref().unwrap();
        assert!(signature.contains("One | Two"), "{signature}");
        assert!(!signature.contains("@First"), "{signature}");
        let formatted = match_symbols(&old_symbols, &symbols(new));
        assert!(
            formatted
                .iter()
                .filter(|c| c.qualified_name() == "Service::method")
                .all(|c| !matches!(c.change, ChangeType::SignatureChanged)),
            "{formatted:?}"
        );
        let changed = match_symbols(&old_symbols, &symbols(&new.replace("Two", "Three")));
        assert!(
            changed
                .iter()
                .any(|c| c.qualified_name() == "Service::method"
                    && matches!(c.change, ChangeType::SignatureChanged)),
            "{changed:?}"
        );
    }

    #[test]
    fn quoted_default_whitespace_is_classified_as_signature_change() {
        let old = "def f(value: str = \"a  b\"):\n    return value\n";
        let new = "def f(value: str = \"a b\"):\n    return value\n";
        let old_entries = get_outline_entries(old, Lang::Python);
        let new_entries = get_outline_entries(new, Lang::Python);
        let old_symbols = build_diff_symbols(&old_entries, old, Lang::Python);
        let new_symbols = build_diff_symbols(&new_entries, new, Lang::Python);

        let changes = match_symbols(&old_symbols, &new_symbols);
        assert_eq!(changes.len(), 1);
        assert!(
            matches!(changes[0].change, ChangeType::SignatureChanged),
            "{changes:?}"
        );
    }
}
#[test]
fn commonlisp_symbol_search_and_grok() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("forms.lisp"),
            "(sb-xc:defstruct thing slot)\n(defun pkg:hello-world (x) \"Hello.\" x)\n(defvar *state* nil)\n(defconstant +limit+ 10)\n").unwrap();
    for name in ["thing", "pkg:hello-world", "*state*", "+limit+"] {
        let result = crate::search::search_symbol_raw(name, root.path(), None, false).unwrap();
        assert_eq!(result.definitions, 1, "{name}: {result:?}");
    }
    let output = crate::run_grok("pkg:hello-world", root.path(), false).unwrap();
    assert!(output.contains("Hello."), "{output}");
    assert!(!output.contains("missing from the outline"), "{output}");
}
#[test]
fn commonlisp_diff_distinguishes_body_and_lambda_list_changes() {
    use crate::diff::{
        matching::{build_diff_symbols, match_symbols},
        ChangeType,
    };
    let symbols = |source: &str| {
        build_diff_symbols(
            &get_outline_entries(source, Lang::CommonLisp),
            source,
            Lang::CommonLisp,
        )
    };
    let old = symbols("(defun hello (x)\n  (+ x 1))\n");
    let body = match_symbols(&old, &symbols("(defun hello (x)\n  (+ x 2))\n"));
    assert_eq!(body.len(), 1);
    assert!(matches!(body[0].change, ChangeType::BodyChanged));
    let signature = match_symbols(&old, &symbols("(defun hello (x &optional y)\n  (+ x y))\n"));
    assert!(matches!(signature[0].change, ChangeType::SignatureChanged));
}
