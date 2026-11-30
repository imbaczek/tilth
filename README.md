# tilth

[![OpenSSF Scorecard](https://api.scorecard.dev/projects/github.com/jahala/tilth/badge)](https://scorecard.dev/viewer/?uri=github.com/jahala/tilth)

**Smart code reading for humans and AI agents.** tilth parses your code with tree-sitter and answers questions that text search can't. It shows where a symbol is defined, who calls it, what it calls, what depends on a file, and what changed at function level.

tilth is one binary. It works as a command-line tool and as an MCP server, which is how most agent hosts connect to tools. It builds no index and needs no setup.

```
$ tilth fastapi/dependencies/utils.py
# fastapi/dependencies/utils.py (1026 lines, ~9.6k tokens)

[1-]   imports: dataclasses, inspect, sys
[86-110]     fn ensure_multipart_is_installed
           def ensure_multipart_is_installed() -> None
[113-125]    fn get_parameterless_sub_dependant
           def get_parameterless_sub_dependant(*, depends: params.Depends, path: str) -> Dependant
[128-179]    fn get_flat_dependant
           def get_flat_dependant(
...
[203-215]    fn _get_signature
           def _get_signature(call: Callable[..., Any]) -> inspect.Signature
[218-232]    fn get_typed_signature
           def get_typed_signature(call: Callable[..., Any]) -> inspect.Signature
...
```

Small files come back whole. Large files come back as an outline with line ranges. Ask for the part you need with `--section`:

```bash
tilth fastapi/dependencies/utils.py --section 218-232
tilth docs/guide.md --section "## Installation"
```

The examples in this README are real output from the [FastAPI](https://github.com/fastapi/fastapi) and [Gin](https://github.com/gin-gonic/gin) repositories. Lines marked `...` are cut for length.

## Search finds definitions first

````
$ tilth get_typed_signature --scope fastapi --expand=1
# Search: "get_typed_signature" in fastapi — 2 matches (1 definition, 1 usage)

### dependencies/utils.py:218-232 [definition]
  [203-215]    fn _get_signature
             def _get_signature(call: Callable[..., Any]) -> inspect.Signature
-> [218-232]    fn get_typed_signature
             def get_typed_signature(call: Callable[..., Any]) -> inspect.Signature
  [235-241]    fn get_typed_annotation

```dependencies/utils.py:218-232
 218 | def get_typed_signature(call: Callable[..., Any]) -> inspect.Signature:
 219 |     signature = _get_signature(call)
 220 |     unwrapped = inspect.unwrap(call)
 ...
 232 |     return typed_signature
```

-- calls --
  _get_signature  dependencies/utils.py:203-215  def _get_signature(call: Callable[..., Any]) -> inspect.Signature
  get_typed_annotation  dependencies/utils.py:235-241  def get_typed_annotation(annotation: Any, globalns: dict[str, Any]) -> Any

### dependencies/utils.py:277 [usage in function get_dependant]
  [244-253]    fn get_typed_return_annotation
             def get_typed_return_annotation(call: Callable[..., Any]) -> Any
-> [256-328]    fn get_dependant
             def get_dependant(
  [331-352]    fn add_non_field_param_to_dependency

(~439 tokens)
````

tilth uses the syntax tree to tell a definition from a mention, and it lists definitions first. Each match is shown with the symbols around it, so you can see where you are without reading the file.

An expanded definition ends with a `-- calls --` footer. It lists the functions the definition calls, each with its file, line range and signature. An agent can follow a call chain from there without searching again.

A qualified name such as `Engine::handleHTTPRequest` or `Context.reset` finds the definition that type holds, in search and in grok. A qualifier that names a module or package (`gin.New`, `crate::search::symbol::search`) finds the function at the top level of that module, and `Self::new`, `self.run` or `this.handle` find the name in whichever type holds it. Its usages are the lines that spell the qualified name, and the header says so: a call through a receiver, such as `e.run()`, is found by `--callers`.

When a search finds more than it shows, the header says so, for example `10 of 43 matches`. The total counts every match in scope, and the same search gives the same answer every time. Add `--full` to raise the limit from 10 to 100.

### Expanded search

On the command line, search returns compact results. `--expand` adds the source of the top matches:

```bash
tilth ServeHTTP --scope . --expand       # top 2
tilth ServeHTTP --scope . --expand=5     # top 5
```

In MCP mode, `expand` defaults to 2.

### Multi-symbol search

Look up several symbols in one call:

```bash
tilth "ServeHTTP, HandlersChain, Next" --scope .
```

Each symbol gets its own block of results. The expand budget is shared across them, with at least one expansion per symbol.

### Callers

Find every call site of a symbol. tilth matches calls on the syntax tree, so comments and strings that mention the name are left out.

```
$ tilth isTrustedProxy --callers --scope .
# Callers of "isTrustedProxy" in ~/gin — 5 call sites

## context.go:1011 [caller: Context.ClientIP]
-> trusted = c.engine.isTrustedProxy(remoteIP)
...
## gin.go:496 [caller: Engine.validateHeader]
-> if (i == 0) || (!engine.isTrustedProxy(ip)) {
```

Each call site is labelled with the function it sits in, qualified by its type. A label can be passed back as the target: `--callers Engine.validateHeader` finds the calls of `validateHeader`, and says that the receiver's type is not checked. When there are more than 10 call sites, the header says `10 of N call sites` and a last line counts the rest. `--full` raises the limit to 100.

In MCP mode, use `kind: "callers"` on `tilth_search`.

### File dependencies

See what a file uses and what uses it. This is worth a look before you rename or remove an export.

```
$ tilth recovery.go --deps
# Deps: recovery.go — 5 local, 1 external, 3 dependents

## Uses (local)
context.go                     Abort, AbortWithStatus, Error, Next
debug.go                       IsDebugging
fs.go                          Open
gin.go                         New
routergroup.go                 handle

## Uses (external)
github.com/gin-gonic/gin/internal/bytesconv

## Used by
gin.go:239                     Default              → Recovery (same package)

## Used by (tests)
benchmarks_test.go:22          BenchmarkRecoveryMiddleware → Recovery (same package)
benchmarks_test.go:36          BenchmarkManyHandlers → Recovery
recovery_test.go:22            TestPanicClean       → RecoveryWithWriter (same package)
...
```

"Used by" lists the files that call the file's names, and the files that import it without a call (`imports it`), also through a re-exporting `index.ts` or `__init__.py` (`imports it through …`). The dependents an import confirms come first, marked `imports it` on their first row, together with the files in the file's package, which reach it without an import (`same package`: a Go file of its directory with the same `package` clause, or a Java, Kotlin or Scala file that declares the same package). Then come the dependents found by a call alone, marked `by name`, since such a call may reach another function of the same name. It lists the first 15 confirmed dependents and the first 5 found by name, and counts the rest. Where no import tilth resolves can name the file, it lists every dependent found by name, since nothing tells them from real ones: in Go, Java, Kotlin, Scala, Ruby, PHP, C#, Swift and Elixir, and for a C or C++ source file, which an include never names. `--full` lists them all, and so does `full` on `tilth_deps`. The header counts the dependents found by name (`3 dependents, 1 of them by name only`), and the note under it stays under any budget.

In MCP mode, use the `tilth_deps` tool.

### Grok a symbol

`grok` returns everything about one symbol in a single call: signature, doc comment, body, callees, callers, siblings and tests.

```
$ tilth grok get_typed_signature --scope fastapi
# grok: get_typed_signature [dependencies/utils.py:218]

## signature
def get_typed_signature(call: Callable[..., Any]) -> inspect.Signature

## body
...

## callees (2 internal, 5 extern)
  dependencies/utils.py
    _get_signature       [203-215]   def _get_signature(call: Callable[..., Any]) -> inspect.Signature
    get_typed_annotation [235-241]   def get_typed_annotation(annotation: Any, globalns: dict[str, Any]) -> Any
...

## callers (1)
  dependencies/utils.py
    [277]   in get_dependant()
```

In MCP mode, use the `tilth_grok` tool.

### Session memory

In MCP mode, a definition that was already expanded comes back as `[shown earlier]` in later searches. The agent does not receive the same body twice.

## Structural diff

```
$ tilth diff HEAD~1
# Diff: HEAD~1 — 10 files, 10 modified, 9 added (~447 tokens)
...
## binding/bson.go (3 symbols)
  [+]      Name                                     L16  (new, 3 lines)
  [+]      Bind                                     L20  (new, 7 lines)
  [+]      BindBody                                 L28  (new, 3 lines)

## context.go (3 symbols)
  [~]      <const>                                  L31  (body, 13→14 lines)
  [~]      Negotiate                                L1357  (body, 30→34 lines)
  [+]      BSON                                     L1242
...
```

The diff reports changes per function: what was added, what was removed, and whether a signature or only a body changed. Narrow it with `--scope`, or summarise a range of commits with `--log`.

## Why

I built tilth after watching AI agents make 6 tool calls to find one function: glob, read, "too big", grep, read again, read another file.

An agent with grep can find where a piece of text appears. To find out who calls a function, it has to read files and work out the answer, and that answer can be wrong without anyone noticing. tilth parses the code and computes the answer. The outline shows what is in a file, search shows where things are defined, and `--section` returns the lines you asked for.

## What it doesn't do

- tilth parses syntax. It does not resolve types.
- Callers and dependencies are matched by name. tilth cannot tell apart two functions with the same name in different modules, and it cannot follow dynamic dispatch.
- A language without a tree-sitter grammar in tilth gets text search and plain file reading only.

## Install

```bash
cargo install tilth --locked
# or
npm install -g tilth
```

Prebuilt binaries for macOS (arm64, x86_64), Linux (arm64, x86_64) and Windows (x86_64) are on the [releases page](https://github.com/jahala/tilth/releases).

### MCP server

```bash
tilth install claude-code      # ~/.claude.json
tilth install cursor           # ~/.cursor/mcp.json
tilth install windsurf         # ~/.codeium/windsurf/mcp_config.json
tilth install vscode           # .vscode/mcp.json (project scope)
tilth install claude-desktop
tilth install opencode         # ~/.config/opencode/opencode.json
tilth install gemini           # ~/.gemini/settings.json
tilth install codex            # ~/.codex/config.toml
tilth install amp              # ~/.config/amp/settings.json
tilth install droid            # ~/.factory/mcp.json
tilth install antigravity      # ~/.gemini/antigravity/mcp_config.json
tilth install antigravity-cli  # ~/.gemini/config/mcp_config.json
tilth install zed              # ~/.config/zed/settings.json
tilth install copilot-cli      # ~/.copilot/mcp-config.json
tilth install augment          # ~/.augment/settings.json
tilth install kiro             # ~/.kiro/settings/mcp.json
tilth install kilo-code        # VS Code globalStorage (extension)
tilth install cline            # VS Code globalStorage (extension)
tilth install roo-code         # VS Code globalStorage (extension)
tilth install trae             # .trae/mcp.json (project scope)
tilth install qwen-code        # ~/.qwen/settings.json
tilth install crush            # ~/.config/crush/crush.json
tilth install pi               # ~/.pi/agent/mcp.json
```

Add `--edit` to turn on hash-anchored file editing (see [Edit mode](#edit-mode)):

```bash
tilth install claude-code --edit
```

For an MCP client that is not in the list, the server entry is the same everywhere. Only the config file location and the top-level key vary (`mcpServers` for most hosts, `amp.mcpServers` for Amp, TOML syntax for Codex):

```json
{
  "mcpServers": {
    "tilth": {
      "command": "tilth",
      "args": ["--mcp"]
    }
  }
}
```

For edit mode, use `"args": ["--mcp", "--edit"]`.

You can also call tilth from a shell. See [AGENTS.md](./AGENTS.md) for the MCP agent prompt, or [skills/SKILL.md](./skills/SKILL.md) for a Claude Code skill.

### Smaller models

Smaller models sometimes reach for their built-in Bash and Grep tools even when tilth is available. To make tilth the only route, turn off the tools it overlaps with:

```bash
claude --disallowedTools "Bash,Grep,Glob"
```

## How it decides what to show

| Input | Behaviour |
|-------|-----------|
| 0 bytes | `[empty]` |
| Binary | `[skipped]` with mime type |
| Generated (lockfiles, .min.js) | `[generated]` |
| Up to ~6,000 tokens | Full content with line numbers |
| Over ~6,000 tokens | Structural outline with line ranges |

The rule counts tokens, so a 1-line minified bundle gets outlined and a 120-line module prints whole.

When the output is piped to another program, the command-line tool prints the full file, the way `cat` would. MCP reads and terminal reads follow the table.

## Edit mode

Install with `--edit` to add `tilth_write` and switch `tilth_read` to hashline output:

```
42:a3f|  let x = compute();
43:f1b|  return x;
```

`tilth_write` takes one or more files in a single call. Each file uses one of three modes: `hash` (the default, which replaces lines at the hash anchors shown above), `overwrite` (the whole file, and create-only unless `overwrite: true`), and `append`. In hash mode the anchors must match the last read. If the file changed in the meantime, the hashes no longer match, and tilth rejects the edit and shows the current content:

```json
{
  "files": [
    {
      "path": "src/auth.ts",
      "edits": [
        { "start": "42:a3f", "content": "  let x = recompute();" },
        { "start": "44:b2c", "end": "46:e1d", "content": "" }
      ]
    }
  ]
}
```

Large files still come back as an outline first. Use `section` to get hashlined content for the part you need.

Inspired by [The Harness Problem](https://blog.can.ac/2026/02/12/the-harness-problem/).

## Usage

```bash
tilth <path>                      # read file (outline if large)
tilth <path> --section 45-89      # exact line range
tilth <path> --section "## Foo"   # markdown heading
tilth <path> --full               # force full content
tilth <symbol> --scope <dir>      # definitions + usages
tilth <symbol> --expand=5         # inline source for top 5 matches
tilth <symbol> --full             # up to 100 matches instead of 10
tilth <symbol> --callers          # find call sites (structural)
tilth grok <symbol>               # everything about one symbol
tilth <path> --deps               # what a file uses, and what uses it
tilth "TODO: fix" --scope <dir>   # content search
tilth "/<regex>/" --scope <dir>   # regex search
tilth "*.test.ts" --scope <dir>   # glob files
tilth diff HEAD~1                 # structural diff (function-level)
tilth --map --scope <dir>         # codebase skeleton (CLI only)
```

`--map` is a command-line feature only. It is not offered as an MCP tool, because in testing agents called it far more often than it helped.

## Speed

Median of 15 runs of the release build (main after v0.10.1) on an Apple M5 Pro. Each time includes process startup. MCP mode pays startup once.

| Operation | Gin (130 files) | FastAPI (2,700 files) |
|-----------|-----------------|-----------------------|
| File read | 3 ms | 3 ms |
| Glob | 5 ms | 9 ms |
| Callers | 13 ms | 64 ms |
| Deps | 17 ms | 28 ms |
| Symbol search | 20 ms | 77 ms |
| Content search | 37 ms | 80 ms |
| Grok | 37 ms | 91 ms |
| Map | 52 ms | 184 ms |

Search walks the whole tree, so time grows with the size of the repository.

## What's inside

tilth is about 35,000 lines of Rust with no runtime dependencies.

- **tree-sitter** parses 18 languages: Rust, TypeScript, TSX, JavaScript, Python, Go, Java, Scala, C, C++, Ruby, PHP, C#, Swift, Kotlin, Elixir, Bash and Common Lisp. tilth uses it for definitions, callees, callers and outlines. Dockerfile and Make files are recognised but not parsed.
- **ripgrep's crates** (`grep-regex`, `grep-searcher`) run content search.
- The **ignore** crate walks directories in parallel. By default tilth honors Git ignore rules and skips common build and dependency folders such as `node_modules`, `target` and `.venv`.
- To bypass `.gitignore`, `.ignore` and Git exclude rules, set `TILTH_RESPECT_GITIGNORE=0` before starting tilth, or pass `--no-respect-gitignore` on the CLI. `--respect-gitignore` explicitly restores the default. Over MCP, `tilth_search` and `tilth_list` take `gitignore: true` or `false` to choose for a single call.
- A `.tilthignore` file uses the `.gitignore` syntax and is always honored, whatever the gitignore setting. It applies to its own directory and everything below, also when the search scope starts deeper. Use it for folders tilth should never search.
- **DashMap** holds the outline cache, which is invalidated when a file's modified time changes.

Definitions and usages are searched in parallel through `rayon::join`. Callees are resolved when a definition is expanded. tilth extracts the callee names with tree-sitter queries and looks them up in the file's own outline and in the files it imports. The callers query runs the same patterns in reverse across the codebase, with a `memchr` pre-filter to skip files that cannot match.

tilth makes no network calls, so your code stays on your machine.

## A note on benchmarks

Earlier versions of this README carried a cost benchmark. It was measured on v0.5.0 with early-2026 models, and it no longer describes the tool or the models people use today. We have retired it and have not replaced it, so tilth makes no cost claim. The harness and its task definitions are preserved under the `benchmark-archive` tag.

## Name

**tilth** is the state of soil that has been prepared for planting. Your codebase is the soil, and tilth gives it structure so you can find where to dig.

## Support

[!["Buy Me A Coffee"](https://www.buymeacoffee.com/assets/img/custom_images/orange_img.png)](https://buymeacoffee.com/jahala)


## Fork extensions

This fork keeps the upstream CLI and MCP tools and adds the following interfaces.

| Feature | CLI example | MCP arguments |
| --- | --- | --- |
| Explicit reads | `tilth read src/main.rs` | `tilth_read` with `path` |
| Exact declarations | `tilth read src/main.rs --symbol main` | `symbols: ["main"]` |
| Merged source slices | `tilth read --slice src/main.rs:1-20 --slice src/main.rs:15-40` | `slices: [{path: "src/main.rs", sections: ["1-20", "15-40"]}]` |
| Literal query batches | `tilth search --query alpha --query beta --kind symbol` | `queries: ["alpha", "beta"]` |
| Compact projections | `tilth search --query alpha --kind symbol --select signatures` | `select: "files"`, `"definitions"`, `"signatures"`, or `"count"` |
| Call traces | `tilth trace start --to finish --depth 5 --scope src` | `tilth_trace` with `from`, optional `to`, `direction`, and `depth` |
| Multiple scopes | `tilth alpha --scope src --scope tests` | `scope` or `scopes` |
| Pagination | `tilth alpha --offset -10 --limit 10` | `offset` and `limit` |
| Recursive overview | `tilth overview -r` | CLI only |

Search scopes may be directories, files, or quoted globs. List, deps, grok, trace,
map, and MCP startup require directory scopes; diff accepts files and directories.
A relative MCP path or explicit scope requires an absolute `root`. With multiple
scopes, a relative query that names an existing file reads that file instead of
searching its name in the other scopes.

Exact reads accept qualified names or `name@line` when a name is ambiguous. Repeat
`--symbol` or use MCP `symbols` for a batch. Source slices merge overlapping or
adjacent ranges per physical file. Repeated `--section` instead preserves the
requested order, including overlaps. Markdown sections accept exact heading
names, an optional heading level, or stable-in-the-current-view `toc:1.2` addresses.

Pagination covers searches, reads, lists, deps, grok sections, diff views, and maps.
Negative offsets count from the end. The entry unit depends on the view: matches,
files, declarations, headings, source lines, dependency records, changed symbols,
or commits. Continuation hints preserve the current filters. A token budget can
shorten a page; retry that offset with a larger budget before continuing.

A complete zero-hit symbol or literal search can suggest similar content and
filenames. Symbol searches also report substring locations and related names.
Suggestions are labeled and are not definitions or automatic trace targets.
`--similarity-threshold`, `--similarity-max-files`, and `--similarity-max-bytes`
control the bounded fallback. Their MCP spellings use underscores.

MCP reads support opt-in view tags: `tag: "always"` issues a tag, and a later
`if_tag` can return `View unchanged`. Tags describe the final budgeted view, not
unseen file bytes. `tag: "auto"` is experimental; omitting tag options produces
ordinary reads. Conditional reads pin request-local input bytes, up to 64 MiB
across a batch, and do not issue successful tags for incomplete reads.

Common Lisp (`.lisp`, `.lsp`, `.cl`, `.asd`) uses the fork's patched vendored
parser. Definitions, reader case, package-qualified names, comments, outlines,
and structural diffs retain their Lisp-specific handling. Static call tracing
reports its language and resolution limitations explicitly; indirect dispatch
and runtime behavior cannot be inferred from a missing static path.

Directory reads include a short README preview and bounded child-directory
counts. The recursive overview visits deeper source directories with stable
pagination. These summaries honor the same ignore rules as searches.

## Bounded call traces

```bash
tilth trace parse_unified_diff --to parse_hunk_header --depth 5 --scope src/diff
tilth trace parse_hunk_header --direction callers --depth 3 --scope src/diff --budget 2000
```

`trace` builds a stateless graph of static syntactic calls within one directory
scope. It returns a shortest discovered path to `--to`, or a bounded neighborhood
without it. Endpoints accept function names, qualified names, `name@line`, or
scope-relative `file:line`. Ambiguity returns candidates rather than picking one.
For JavaScript and TypeScript, `Class.method` and `Class::method` are equivalent
trace selectors and both find owner-qualified definitions in symbol search,
including signature projections. Owner filtering happens before search paging.

MCP exposes `tilth_trace` with `from`, optional `to`, `direction`, `depth`, `scope`,
`root`, and `budget`. Depth is 1–16 (default 2).

Edges cite source call sites and are resolved by name, not by executing a program
or running its compiler. A missing path means **no path found within the requested
depth**, not unreachable. Receiver dispatch, import aliases, external Rust module
layouts, generated definitions, callbacks, generic method combination, macros,
reader conditionals, package shadowing of unqualified Lisp operators, and evaluation
phases can leave gaps or heuristic bindings.
HTML/Vue template bindings, HTTP routes and cross-language runtime bridges are
not inferred. Use content projections and batch slices for those sources.

JavaScript/TypeScript member calls retain their receiver. `this` uses lexical class
context (arrows inherit it; ordinary functions do not), `super` starts at the base
class, and class calls select static members. Simple constructed/annotated locals,
class fields and constructor parameter properties provide instance-type evidence.
Local imports, aliases and unambiguous re-exports can establish class identity when
their source files are in scope. Unknown receivers, reassigned bindings, compound
types, accessors and incompatible static/instance targets do not fall back to an
unrelated method with the same name. Runtime overrides remain heuristic.

Callback bodies have separate, location-distinct trace identities and appear in
reverse traces. Registration does not create an invocation edge into the callback.
Named local callables require lexical binding evidence. Constructor calls,
computed member calls and unsupported immediate/dynamic invocations report their
own limitations. Receiver module lookup is bounded to 256 steps per call and
inheritance/import traversal to 16 levels. Package imports whose local source
cannot be established (including workspace packages without applicable path
aliases) remain unresolved.

Observed limitations appear ahead of results. A clean, same-file Rust path can
suppress warnings about unrelated files; path-local parse/binding concerns and
hard work limits remain visible. Completing the requested depth alone is normal
and does not trigger a warning. The output budget is independent of scan limits:
100,000 visited directory entries, 2,000 source files, 64 MiB of source, 30,000
functions, 50,000 call sites, and 1 MB per parsed file. Narrow the scope when a
limit prevents a useful result.

### Manual trace checks

These smoke checks record the results from the source trees used before the
merge. Line numbers can shift in newer checkouts.

| Source | Request (with `tilth trace`) | Observed result |
| --- | --- | --- |
| Postgres C | `PostgresMain --to exec_simple_query --scope ../postgres/src/backend/tcop` | Path found at `postgres.c:4943`; C bindings and parser limitations reported. |
| Postgres Lisp | `parse-statements --to parse-statement --scope ../postgres/src/lisp` | Direct call at `backend/parser/gram.lisp:98`; macro/LOOP and unresolved-call limitations reported. |
| SBCL Lisp | `update-dfun --to compute-discriminating-function --scope ../sbcl/src/pcl` | Destination ambiguous: generic declaration plus primary and `:around` methods; no invented method chain. |
| Filebrowser Go | `NewHandler --to getStaticHandlers --scope ../filebrowser/http` | Direct call at `http.go:36`; receiver/callback and by-name limitations reported. |
| Filebrowser TypeScript | `remove --scope ../filebrowser/frontend/src/api` | Three declarations reported, requiring disambiguation. |
| Filebrowser TypeScript | `files.ts:68 --to fetchURL --scope ../filebrowser/frontend/src/api` | `remove → resourceAction → fetchURL`, with sites `files.ts:69` and `files.ts:63`. |
| Filebrowser TypeScript | `post --to upload --scope ../filebrowser/frontend/src/api` | No path: aliased `postTus` is not resolved to `upload`; heuristic/unresolved-call warnings retained. |

Also checked `--select signatures` and `read --symbol` on Postgres C and Filebrowser
Go, `--select files --kind content --query '@click'` on Vue files, and mixed
HTML/Vue `read --slice` requests. Vue symbol reads explicitly report unsupported
indexing. The SBCL definition-indexing corpus audit measures definition coverage;
it does not establish call-edge or trace recall.

## License

MIT
