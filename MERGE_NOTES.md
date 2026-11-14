# Upstream integration

This merge incorporates `origin/main` through `c766a5b` (0.15.0).

## Integration choices

- Adopt the `tilth-core` workspace split. Shared language types, caches, parsing,
  import extraction, and low-level relationship queries belong to the core crate.
- Keep the fork's Common Lisp grammar and language support, exact declaration
  selectors, merged slices, conditional read tags, search projections and batches,
  file/glob scopes, pagination (including negative offsets), similarity and
  substring suggestions, directory previews, recursive overview, and call traces.
- Adopt upstream correctness fixes even when their output or behavior requires
  updating a fork fixture. Tests should exercise the feature or invariant, rather
  than freeze older wording or incidental parser representation.
- Remove the unadvertised `tilth_files` MCP alias. Use `tilth_list`.
- Prefer upstream documentation, adding the fork's extensions to it.
- Keep the fork's 1 MB source-analysis limit and default respect for Git ignore
  rules. Keep upstream's bounded caches and reporting for relevant skipped files.
- Prefer complete, deterministic search counts over the fork's unpaged early
  stopping. Pagination and output budgets still bound what is displayed.
- Keep literal scoped Git queries and bounded cross-scope move discovery (64
  candidate names/files), including explicit limit warnings in scoped logs.
- Keep upstream's compact diff signatures and token-based comparison. Exact read
  selectors continue to use source spans, independently of display signatures.
- Accept documentation separated from its declaration by one blank line, as
  upstream does; trailing comments and more detached blocks are excluded.
- Use upstream's binary/text policy and nonblocking special-file handling.
  Conditional read snapshots continue to pin request-local bytes; edit validation
  remains strict so invalid UTF-8 cannot be rewritten through lossy decoding.

## Validation

- `cargo test --workspace --no-fail-fast --quiet`: 1482 passed, 2 intentionally ignored; no failures. Includes the inclusive source-size boundary test.
- Latest scoped-log warning regression: 3 passed.
- `cargo clippy --workspace --all-targets -- -D warnings`: clean.
- `cargo fmt --all -- --check`: clean.
- `cargo package -p tilth-core --allow-dirty --locked`: packaged and verified independently, including the vendored Common Lisp grammar.
- Markdown lint and generated `AGENTS.md` consistency: clean.
- Independent `gpt-6.1-sol`, high reasoning review: clean after fixing all reported blockers.
