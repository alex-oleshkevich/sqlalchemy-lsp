# E01 — Architecture

> **Status:** Approved
>
> **Version:** 0.3   ·   **Last updated:** 2026-12-01
>
> **Purpose:** The system shape: one Rust binary, a two-pass index over Python source and Alembic migrations, and pure-function features. Read this before any feature spec.
>
> **Depends on:** [constitution](../constitution.md)   ·   **Related:** [E07-data-model](E07-data-model.md), [E30-extraction-and-indexing](E30-extraction-and-indexing.md), [E03-tech-stack](E03-tech-stack.md), [E17-testing](E17-testing.md)

> Requirement tag: **ARCH**

---

## 1. Purpose & Scope

This spec defines how the server is put together: its process model, the two-pass indexing pipeline, how SQLAlchemy and Alembic files are detected and parsed, how the index stays in sync with disk, and how LSP features read the result. Feature specs assume everything here.

This spec covers:

- The process model — one binary, stdio only, `lsp` and `check` sharing one pipeline.
- The two-pass pipeline — per-file extraction, then a debounced workspace relink.
- File detection — indicator-gated scanning, with force-parse on open.
- Pure-function feature dispatch and the no-stale-data guarantee.
- Diagnostic rule modules — per-family rule functions (F01, F02, F13) run from pass 2, filtered by config and `# noqa`.
- Protocol conduct — ordering, encoding, diagnostics, progress, refresh, file watching, and lazy code-action resolution.
- Measurable performance budgets, tested against the `large-workspace` fixture.

## 2. Non-Goals / Out of Scope

- The concrete index and fact types — owned by [E07-data-model](E07-data-model.md).
- The tree-sitter extraction rules and reference resolution — owned by [E30-extraction-and-indexing](E30-extraction-and-indexing.md).
- What each feature does with the index — owned by the `F##` specs.
- The full error/resilience contract (partial input, `ERROR`-node tolerance, null-on-failure handlers) — summarized here, detailed in [E16-conventions](E16-conventions.md).
- Config resolution and auto-discovery — owned by [E15-app-config](E15-app-config.md).
- Test harness and fixture details — owned by [E17-testing](E17-testing.md) and [E29-e2e-testing](E29-e2e-testing.md).

## 3. Background & Rationale

The shape — an LSP framework crate, tree-sitter parsing, a concurrent-map index — is the one production Rust language servers converge on, and we adopt it wholesale from babel-lsp ([ADR-001](../decisions/ADR-001-adopt-babel-lsp-architecture.md)).

What's specific to SQLAlchemy is that a model's meaning is split across files. A `relationship("Post", back_populates="author")` on `User` in `models/user.py` is only half the story. The other half — `Post`'s table, its `author` relationship, the `posts.author_id` foreign key — lives in `models/post.py`. Per-file extraction alone can't answer "does this `back_populates` point at a real reverse relationship?" or "does this `ForeignKey("users.id")` name a real column?" So a workspace-level linking step, which joins each file's facts against a shared index, becomes the heart of the design.

Alembic adds a second cross-file graph: a migration's `down_revision` names its parent, and the chain of these forms the history. The same two-pass shape serves both — extract per file, then resolve references across the workspace.

## 4. Concepts & Definitions

Fact, Pass 1 / Pass 2, workspace index, and generation counter are canonical in the [glossary](../glossary.md). Two terms matter most here:

- **Debounce window** — the short delay after a change before Pass 2 re-runs, so a burst of keystrokes triggers one relink, not twenty. Fixed at ~300 ms ([ADR-006](../decisions/ADR-006-debounce-and-generation-counter.md)).
- **Generation counter** — the monotonic workspace counter that stops a stale Pass 2 from publishing after a newer edit has landed. (Canonical definition in [glossary](../glossary.md).)

## 5. Detailed Specification

### 5.1 Process model

The server is one binary speaking LSP over stdio; that's the whole deployment story.

**REQ-ARCH-01 — Single static binary, stdio only.**

The server ships as one Rust binary with no runtime dependencies. The `lsp` subcommand speaks JSON-RPC over stdio — the one transport v1 ships ([ADR-005](../decisions/ADR-005-stdio-only-transport.md)). Bare `sqlalchemy-lsp` with no subcommand is shorthand for `lsp --stdio`.

The `check`, `schema`, and `stats` subcommands reuse the *same* pipeline headless — the full CLI surface is [F14](../features/F14-cli-linter.md). This is the "one engine, two front-ends" engineering principle: the editor server and `check` run the same extraction and the same diagnostics engine, so they can never disagree (CLI/server parity, [E17](E17-testing.md)). `tower-lsp-server` handles the framing ([E03](E03-tech-stack.md)); all request handlers live in one `impl LanguageServer for Backend`.

> **Note:** Remote transports are deferred (see [ADR-005](../decisions/ADR-005-stdio-only-transport.md)). `tower-lsp-server` could serve over a TCP socket, and a real HTTP transport would need a custom wrapper, but neither is built in v1 — stdio reaches every first-class editor (Zed, Helix, Neovim, VS Code).

**REQ-ARCH-02 — Static analysis only.**

The server never executes user code, never imports user modules, and never instantiates `MetaData` to discover models (constitution P1). tree-sitter parses Python source; every fact derives from the syntax tree. A broken or half-typed file is therefore always safe to analyze, and the schema command and all diagnostics work without ever running the user's app.

### 5.2 The two-pass pipeline

Everything the server knows flows through two passes: extract facts per file, then resolve references across files into the workspace index.

**REQ-ARCH-03 — Pass 1 runs per file, on every change.**

On `didOpen`, `didChange`, `didSave`, and during the initial workspace scan, the changed file is parsed and its facts extracted ([E30](E30-extraction-and-indexing.md)). For a model file that means its models, columns, relationships, and table-args; for a migration file that means its `revision`, `down_revision`, and `op.*` calls ([E07](E07-data-model.md)). The file's old facts are replaced atomically — Pass 1 touches only that one file.

Text sync is `TextDocumentSyncKind::INCREMENTAL`. Incoming edits are applied to the stored source through the single offset/encoding module (REQ-ARCH-10), then the file is fully re-parsed — a single-file parse fits the budget. Feeding edits to `Tree::edit` for an incremental reparse is recorded as a later optimization, not built now.

**REQ-ARCH-04 — Pass 2 rebuilds the workspace index, debounced.**

After any Pass 1 change, a debounced Pass 2 rebuilds the workspace index from the current facts: it keys every model by class name and table name, every column by its owning model, and every migration by its revision id, then re-resolves all cross-file references against the rebuilt tables ([E07](E07-data-model.md), [E30](E30-extraction-and-indexing.md)). Pass 2 is a pure in-memory walk over facts — it re-parses nothing.

A **generation counter** keeps the passes from racing ([ADR-006](../decisions/ADR-006-debounce-and-generation-counter.md)). Every Pass 1 change bumps the workspace generation. Pass 2 records the generation it started from and discards its result if the counter moved before it published, then reschedules. A published snapshot therefore always reflects one consistent set of facts.

Pass 2's link and diagnostic computation runs on a blocking thread and checks the generation between files, abandoning itself the moment it is superseded; the generation is checked again before each publish. Pass 2 builds one URI → diagnostics map (model-file rules and Alembic rules merged, per-path config overrides and `# noqa`/W901 applied) and publishes each URI exactly once, and only when its diagnostics differ from the last published set. Pass 1 forgets the edited file's stored diagnostics (their ranges describe the previous text) instead of republishing them, so pass 2 always republishes that file.

The debounce window is a fixed ~300 ms — the conventional LSP debounce. A burst of keystrokes collapses into a single relink rather than one per character.

**REQ-ARCH-05 — No stale data: facts and references re-resolve on every event.**

This is the guarantee that ties Pass 1 and Pass 2 together. Every edit, save, or watcher event re-extracts the file and atomically replaces its facts, then rebuilds the model, table, and revision indexes. A delete purges the file's facts and clears its diagnostics (REQ-ARCH-11).

Memory follows from this rule: only files open in the editor keep a parse tree; every other file's facts are extracted in pass 1 and the tree is dropped (`WorkspaceState::tree_for` reparses the stored source on demand for the rare closed-file consumer). Per-URI pass-1 locks are removed when their file is purged or closed and no task holds the lock.

Cross-file references re-resolve against the rebuilt index, never against cached results. A `ForeignKey("users.id")` in `Post` re-resolves to `User.id`; a `back_populates="posts"` on `Post.author` re-resolves to `User.posts`; a migration's `down_revision` re-resolves to its parent. So renaming or removing `User` never leaves a dangling target in hover, completion, or a diagnostic. An [E29](E29-e2e-testing.md) journey pins this: edit a model in file A, and a diagnostic in file B updates without reopening file B.

### 5.3 File detection

A workspace scan must not parse every Python file in a large monorepo, so cheap indicators gate the parse.

**REQ-ARCH-06 — Indicator-gated scanning, force-parse on open.**

During the workspace scan, a Python file is parsed only if it contains a SQLAlchemy or Alembic indicator substring — namely `from sqlalchemy`, `import sqlalchemy`, `Mapped[`, `mapped_column`, or `DeclarativeBase`; for migrations, `from alembic` or `import alembic` (the implemented set in `parsing/python.rs`; [E30](E30-extraction-and-indexing.md) owns it) A file may match SQLAlchemy indicators, Alembic indicators, or both; the server processes each match independently, so a file that is both a model and a migration is handled as both.

On `didOpen`, `didChange`, and `didSave`, a file is parsed unconditionally. That way features still work in a file that uses an aliased base class or an unusual import the scan-time indicators missed. The scan is a fast filter, not the final word.

`pyproject.toml`, `sqlalchemy-lsp.toml`, and `alembic.ini` are watched too; a change re-runs config resolution ([E15](E15-app-config.md)) and triggers Pass 2.

### 5.4 Feature dispatch

**REQ-ARCH-07 — Features are pure functions.**

Every LSP capability is a function in `src/features/` taking the shared state plus the request's URI and position, returning the LSP response type. A feature reads one consistent index snapshot and answers from it. Features hold no state and take no locks beyond `DashMap`'s per-entry reads, so concurrent requests just work, and features never call each other (constitution: dependencies flow downward).

### 5.5 Resilience

**REQ-ARCH-08 — Partial input degrades, never breaks.**

Extractors walk whatever tree tree-sitter produced — `ERROR` nodes and all — and return the facts they can find (constitution P3). A relationship target that isn't a literal or a known model is stored unresolved and excluded from lookups rather than guessed at (P4). A request handler that hits a bug returns an empty or null LSP response, never a crash.

This is the summary; the full error and resilience contract — the `ERROR`-node tolerance rules, the null-on-failure handler pattern, and the never-log-to-stdout rule — lives in [E16-conventions](E16-conventions.md).

### 5.6 Protocol conduct

These are the rules from the LSP spec and hard-won ecosystem experience that the implementation honors from day one — each cheap to build in, expensive to retrofit.

**REQ-ARCH-09 — Document notifications apply in order; parsing never blocks the runtime.**

`tower-lsp-server` runs handlers concurrently, and a spawned task per notification can run a burst out of order and corrupt the stored source. So the **text edit itself is applied synchronously in the handler**, before any `.await` or spawn: handlers start in arrival order, so `didOpen`/`didChange`/`didSave` mutate the stored source strictly in the order the client sent them (the whole edit is one atomic map-entry update). Only Pass 1 is spawned; it takes a per-URI lock, re-reads the *latest* stored text, and parses that. A stale Pass 1 recomputing the newest text is harmless, and the last task to run has seen every edit applied before it started. Unrelated documents and read requests proceed concurrently. CPU-bound work — parsing and the index rebuild — runs under `tokio::task::spawn_blocking`, never directly in an async handler. A panic in a request handler is caught, logged to stderr, and answered with a null/empty reply — the server stays up.

Because Pass 1 is spawned, a request can arrive before the facts of the edit before it exist (an editor pulls diagnostics, asks for hover or completion, the moment it sends `didChange`). Every request reading one document first waits until Pass 1 covers every edit of that document stored before the request; a per-document `textDocument/diagnostic` for a file re-extracted since the last relink also waits for that relink. The wait is bounded (3 s); past it the request answers from what is there. Without it the request reads facts of the old text and converts their byte columns against the new text: shifted ranges, `null` answers, stale findings. `workspace/diagnostic` keeps answering from the last settled map (REQ-ARCH-17).

**REQ-ARCH-10 — Position encoding is negotiated, preferring UTF-8.**

The server advertises `positionEncoding: "utf-8"` when the client offers it (LSP 3.17) and falls back to the mandatory UTF-16 — surrogate pairs included — otherwise. This matters here because models, columns, and docstrings carry multi-byte identifiers, so an off-by-encoding range lands a squiggle mid-character. Features work in UTF-8 byte columns internally; the server converts **at the protocol boundary** with the text of the file each position belongs to: every incoming `Position`/`Range` (hover, completion, signature help, definition, references, rename, code action, inlay hint) becomes a byte column, and every outgoing range (hover, locations — including those in other files — workspace edits, code-action diagnostics, inlay-hint positions, pushed and pulled diagnostics) is converted to the negotiated encoding. With UTF-8 negotiated the conversion is the identity. An incremental edit whose end column lies past the end of its line is clamped to the line end; it never reaches into the next line. All offset conversion goes through one utility module (`util/positions`); [E17](E17-testing.md) pins the edge cases with the `non-ascii` fixture.

**REQ-ARCH-11 — Both push and pull diagnostics; publish every change, including to empty.**

The server publishes diagnostics after each relink (`textDocument/publishDiagnostics`) *and* advertises the pull model — per-document (`textDocument/diagnostic`) and workspace-wide (`workspace/diagnostic`, [REQ-ARCH-17](#58-workspace-pull-diagnostics)) — for clients that prefer it. Diagnostics are workspace-scoped: closing a file clears nothing, and a finding disappears only when a relink removes it or the file is deleted.

Two edges are easy to get wrong, so they are spelled out. A file whose findings vanished gets an explicit **empty publish**, or stale squiggles linger. And a newly opened file **always** receives a publish, possibly empty — the "the server looked at this file" signal the [E29](E29-e2e-testing.md) harness waits on.

**REQ-ARCH-12 — The workspace scan never blocks `initialize`.**

`initialize` returns immediately; the workspace scan and first index build run in the background after `initialized`. When the client advertises `window.workDoneProgress`, the server creates a token (`window/workDoneProgress/create`) and reports the scan with `$/progress` `begin` (0 %), `report` (whole-percent steps with a `done/total files` message) and `end`; otherwise it scans silently. Requests arriving mid-scan answer from whatever is indexed so far.

**REQ-ARCH-13 — Derived UI is refreshed after each relink.**

When a relink changes the index, any editor UI derived from it can be stale until the editor re-pulls. When the client advertises support, the server fires `inlayHint/refresh` after each relink so editors re-pull the FK, relationship, column-name, and migration-model hints ([F10](../features/F10-inlay-hints.md)), `workspace/codeLens/refresh` (when `workspace.codeLens.refreshSupport` is set) so code lenses re-resolve their counts ([F18](../features/F18-code-lens.md)), and `workspace/diagnostic/refresh` (when `workspace.diagnostics.refreshSupport` is set) so pull-diagnostic clients re-pull after Pass 2 changes findings. Push remains the server's primary model; both stay advertised. The server reparses nothing to do this — it only nudges the client to ask again. Document links have no refresh request in LSP 3.17 and are recomputed on each request ([F19](../features/F19-document-links.md)).

**REQ-ARCH-14 — The index follows the disk: file watching is mandatory.**

Migrations and models are edited outside the editor — by `alembic revision`, by a teammate's commit, by a search-and-replace — so the index must track disk. The server registers `workspace/didChangeWatchedFiles` dynamically when the client supports it, and otherwise falls back to native watching (the `notify` crate) over every workspace folder for the same set. The native watcher watches each folder's non-hidden top-level directories recursively (a `.venv` must not exhaust inotify watches) and picks up directories created later; events are debounced (200 ms bursts coalesce), existence at flush time decides *changed* vs *deleted* (so renames need no special case), and the result goes through the identical handler as `didChangeWatchedFiles`. The watched set: the Python source globs, the migration directory, and the config files (`pyproject.toml`, `sqlalchemy-lsp.toml`, `alembic.ini`). Config-file events only reload config and relink; they are never parsed as Python. A `.py` event is admitted by the same rules as the startup scan (inside a workspace folder, not under a hidden or cache directory, SQLAlchemy/Alembic indicators present) unless the file is open; a file that stops matching is dropped from the index. A deletion event removes the file — or, for a directory, every indexed file beneath it. `didClose` re-syncs the file from disk (or drops it when it no longer exists or lies outside every workspace folder) so unsaved text does not linger. Every workspace folder given to `initialize` is indexed, `workspace/didChangeWorkspaceFolders` adds and removes folders (removal purges the files beneath them), and workspace config is read from the first folder. The server advertises `save` in text-document sync (without text); a `didSave` whose text matches the stored source does no work.

The handler keeps the index honest, with **open-buffer-overlay precedence** as the key rule:

- **Created** → Pass 1 on the new file; relink.
- **Changed**, for a file *not* open in the editor → re-extract from disk; relink.
- **Changed**, for a file *open* in the editor → ignore the watcher event. The editor's `didChange` buffer is the truth (the unsaved overlay), so a disk event must never clobber unsaved edits.
- **Deleted** → drop the file's facts; relink. Its models, columns, and revisions vanish from every index, and its diagnostics clear per REQ-ARCH-11.

Renames arrive as delete + create and need no special handling. Config-file changes trigger config re-resolution before the relink.

**REQ-ARCH-15 — Code actions resolve lazily; the edit is computed only when chosen.**

A single line of source can carry several fixable diagnostics, and a large file can carry hundreds. Computing the full `WorkspaceEdit` for every fix up front — for actions the user will mostly never click — burns the budget for nothing. So the server splits the work in two, the way the LSP code-action lifecycle is designed for.

The server advertises `codeActionProvider.resolveProvider = true`. A `textDocument/codeAction` request then returns only lightweight metadata for each action: its `title`, its `kind`, and the `diagnostic` it fixes. The heavy part — the actual `WorkspaceEdit` — is left empty. Building that edit is deferred to `codeAction/resolve`, which the client sends only for the one action the user actually selects.

The effect is that listing the fixes on a line is cheap, and we compute exactly one edit per accepted fix instead of one per offered fix. The fixes themselves — what each one rewrites — are owned by [F11](../features/F11-code-actions.md); the Diff preview that shows a fix before it is applied is described in [E16](E16-conventions.md).

### 5.7 Diagnostic rule modules

Features are pure functions (REQ-ARCH-07), but diagnostics are special: many rules need to see the same file, and each rule family is a plain module that scans what it needs from the parsed facts and the workspace index. There is no shared tree walk and no signal queue; each family returns its findings directly as a list of diagnostics.

**REQ-ARCH-16 — Diagnostics are produced by rule-family modules, invoked per file from pass 2, then filtered by config.**

The diagnostic rules live in three modules, each owning one family of codes:

- `src/features/f01.rs` — F01 ORM correctness rules (`check_file`), per [F01](../features/F01-orm-correctness-diagnostics.md).
- `src/features/f02.rs` and `src/features/f02_modern.rs` — F02 best-practice lints (`check_file`), per [F02](../features/F02-best-practice-lints.md).
- `src/features/alembic_diag.rs` — F13 Alembic migration diagnostics (`compute_head_set`, `check_migration`).

`pipeline::compute_pass2` drives them. For every file that defines models, it runs the F01 and F02 rules over the models and the rebuilt index; for every migration file, it runs the Alembic rules against the computed head set. The LSP server calls this on a blocking thread, and the `check` CLI (`src/cli/check.rs`) calls the same rule functions through `pipeline::build_workspace_index`, so both surfaces produce the same findings. Rules are read-only over `WorkspaceState`; the relink's cross-file checks (REQ-ARCH-03, REQ-ARCH-04) are these same calls run against the rebuilt index.

After a file's rule output is collected, it is filtered in one place: `config::Config::diagnostics_for` selects the per-path settings, `filter_diagnostics` applies enable/disable and default-off codes, and `apply_noqa_with_config` drops findings covered by a `# noqa` comment. The filtered result is the file's published diagnostics.

Each rule's definition, its metadata, and its stable code live in the diagnostic catalogs ([F01](../features/F01-orm-correctness-diagnostics.md), [F02](../features/F02-best-practice-lints.md)) and the central code registry ([E15](E15-app-config.md)); the diagnostic model those findings conform to is owned by [E16](E16-conventions.md).

### 5.8 Workspace pull diagnostics

Per-document pull answers "what is wrong in this file I have open". Some clients (and editors that list problems for the whole project) also ask for **every file at once** and want only what changed since they last asked. The server answers that from findings it has already computed.

**REQ-ARCH-17 — `workspace/diagnostic` returns one report per indexed file, with unchanged reports for known `resultId`s, coexisting with push.**

The server advertises `diagnosticProvider: { identifier: "sqlalchemy-lsp", interFileDependencies: true, workspaceDiagnostics: true }`; the per-document `textDocument/diagnostic` of [REQ-ARCH-11](#56-protocol-conduct) shares this identifier. Behavior:

- **Source of truth.** The report reads the same per-URI diagnostic map that push publishes (the merged model + Alembic map, [REQ-ARCH-04](#52-the-two-pass-pipeline)), after config, `# noqa`, and severity resolution — so push, per-document pull, and workspace pull never disagree on content or order. Nothing is re-parsed and no rule is re-run to answer a request.
- **Which files.** Every URI in the index (`file_models`, `migration_files`, `file_facts`) inside a workspace folder, plus every open buffer. A file with no findings still gets a full report with empty `items` the first time (the "looked at this file" signal, as in REQ-ARCH-11), and thereafter only when its result changed.
- **`resultId`.** A stable string per URI: a hash over the file's resolved diagnostic list (code, severity, range, message, related advice) and the config epoch — **not** the pass-2 generation. A relink that leaves a file's findings identical therefore leaves its `resultId` unchanged. The per-document pull returns the same `resultId` for the same content, so ids are interchangeable between the two requests.
- **`previousResultIds` handling.** For each `{uri, value}` the client sends: if `value` equals the file's current `resultId`, the response carries a `WorkspaceUnchangedDocumentDiagnosticReport` (`kind: "unchanged"`, `uri`, `version`, `resultId`) with no `items`; otherwise a `WorkspaceFullDocumentDiagnosticReport` with the current items and `resultId`. A URI absent from `previousResultIds` gets a full report. A URI named in `previousResultIds` that no longer exists in the index (deleted file) gets one full report with empty `items` and a fresh `resultId`, so the client clears it; it is not reported again once the client stops sending it.
- **`version`.** The document version for an open buffer; `null` for files known only from disk.
- **Partial results.** When the request carries a `partialResultToken`, reports stream via `$/progress` in batches of at most 100 files and the final response has empty `items`; without a token the response carries all reports.
- **Cancellation and freshness.** The handler honors `$/cancelRequest`. It never blocks on a pending pass 2: it answers from the last settled diagnostic map; the following `workspace/diagnostic/refresh` ([REQ-ARCH-13](#56-protocol-conduct)) tells the client to ask again when that map changes.
- **Coexistence with push.** Push is not suspended when a client pulls: the server still publishes after each relink ([REQ-ARCH-11](#56-protocol-conduct)), and the pull reports carry identical content under the same `identifier`, so a client that merges by `(uri, identifier)` sees no duplicates and one that does not sees identical copies. Disabling one model is the client's concern (it simply does not call the other).

```jsonc
// workspace/diagnostic — request
{ "identifier": "sqlalchemy-lsp",
  "previousResultIds": [ { "uri": "file:///clean-blog/models/post.py", "value": "9f2c41a0" },
                         { "uri": "file:///clean-blog/models/user.py", "value": "00b7d3e1" } ] }
// response — post.py unchanged, user.py changed
{ "items": [
    { "kind": "unchanged", "uri": "file:///clean-blog/models/post.py", "version": null, "resultId": "9f2c41a0" },
    { "kind": "full", "uri": "file:///clean-blog/models/user.py", "version": 4, "resultId": "c41e77b2",
      "items": [ { "code": "SQLA-W201", "source": "sqlalchemy-lsp", "severity": 2, "message": "…", "range": { "...": "..." } } ] } ] }
```

## 6. Examples & Use Cases

You add a `bio` column to `Post` in `models/post.py`. Pass 1 re-extracts that one file on each keystroke — cheap and single-file — and the cross-file checks run against the existing index. Meanwhile a teammate's `git pull` lands a renamed `User.full_name` column on disk. The file watcher fires on `models/user.py`, Pass 1 re-reads it, the debounced Pass 2 rebuilds the index, and the `back_populates` and FK references from `Post` re-resolve against the new `User` — clearing or raising diagnostics in `post.py`, a file you never opened. The generation counter ensures that if you keep typing during the relink, the stale Pass 2 is discarded and a fresh one runs.

## 7. Edge Cases & Failure Modes

- A model file is deleted → its models and columns are purged, Pass 2 re-runs, and any FK or `back_populates` that pointed at it re-resolve to "unresolved" — silently (P4), since the target genuinely no longer exists.
- A file fails to parse cleanly → the extractor returns the facts from the readable subtree; the `ERROR` region is skipped, not fatal (P3).
- A model edit with no cross-file impact → Pass 1 replaces that file's facts and Pass 2 relinks, but downstream references are unchanged, so no new diagnostics appear.
- A burst of keystrokes → one debounced relink, not twenty; intermediate generations are superseded.
- A huge workspace with no SQLAlchemy → the scan finds no indicators, parses almost nothing, and idles at near-zero cost.
- A watcher event for an open file → ignored in favor of the unsaved buffer (REQ-ARCH-14).
- A `workspace/diagnostic` request mid-scan → answered from the files indexed so far; the post-scan `workspace/diagnostic/refresh` prompts the full pull (REQ-ARCH-17).
- A file whose findings are identical after a relink → same `resultId`; an unchanged report, not a full one (REQ-ARCH-17).
- A file deleted since the client's last pull → one empty full report so the client clears its markers (REQ-ARCH-17).
- A request cancelled mid-flight → no partial report is committed to the client's cache as final (REQ-ARCH-17).

## 8. Performance Budgets

Latency is a feature (constitution P6), so the budgets are measurable and regression-tested, not aspirational. They are validated against the generated `large-workspace` fixture in [E17](E17-testing.md), and per constitution §4.6 feature specs do not restate them.

| Operation | Budget | Measured against |
|---|---|---|
| Initial scan + index build | ≤ 2 s per 1,000 indicator-matched files | `large-workspace` cold scan |
| Relink latency (Pass 2) | ≤ 100 ms | `large-workspace` after a single-file edit |
| Hover p95 | ≤ 50 ms | `large-workspace` repeated hover |
| Completion p95 | ≤ 50 ms | `large-workspace` repeated completion |
| `workspace/diagnostic` p95 (all unchanged) | ≤ 100 ms | `large-workspace`, `previousResultIds` set to current ids |

Read requests answer from the in-memory index, never by re-parsing, which is what keeps hover and completion inside the p95 budget. The debounce window keeps relink cost off the typing path. If a real workspace proves a budget too tight, the constant is tuned in [E17](E17-testing.md), where the regression test lives.

## 9. Visualizations

The diagram below traces a single change through the two-pass pipeline: Pass 1 extracts one file's facts into the shared state, the debounced Pass 2 rebuilds the index and re-resolves cross-file references, and feature requests read the result as pure functions.

```mermaid
%%{init: {'theme': 'base', 'themeVariables': {'fontSize': '14px'}}}%%
flowchart LR
    classDef proc fill:#CCE5FF,stroke:#4A90D9,color:#004085
    classDef link fill:#D4EDDA,stroke:#28A745,color:#155724
    classDef store fill:#34495E,stroke:#2C3E50,color:#fff
    classDef out fill:#FFF3CD,stroke:#FFC107,color:#333

    edit(["didChange / save / watch / scan"]):::proc
    p1["Pass 1\nextract facts (one file)"]:::proc
    state[("WorkspaceState\nmodel · table · revision")]:::store
    p2["Pass 2\nrebuild index + re-resolve refs"]:::link
    diag["publish diagnostics\n+ inlayHint/refresh"]:::out
    req(["LSP request"]):::proc

    edit -->|"parse one file"| p1
    p1 -->|"replace file facts atomically"| state
    state -.->|"debounced ~300ms, gen-checked"| p2
    p2 -->|"key by name/table/revision"| state
    p2 -->|"after relink"| diag
    req -->|"pure read"| state

    linkStyle 0 stroke:#4A90D9,stroke-width:2px
    linkStyle 1 stroke:#4A90D9,stroke-width:2px
    linkStyle 2 stroke:#28A745,stroke-width:2px
    linkStyle 3 stroke:#28A745,stroke-width:2px
    linkStyle 4 stroke:#FFC107,stroke-width:2px
    linkStyle 5 stroke:#95A5A6,stroke-width:2px
```

## 10. Open Questions & Decisions

- **Decision ([ADR-005](../decisions/ADR-005-stdio-only-transport.md)) — stdio only for v1.** No `--tcp` and no `--http`: stdio reaches every first-class editor (Zed, Helix, Neovim, VS Code), so a remote transport is surface to build and secure for no current need. `tower-lsp-server` could serve over a TCP socket and HTTP would need a custom wrapper — both are deferred, not built.
- **Decision ([ADR-006](../decisions/ADR-006-debounce-and-generation-counter.md)) — fixed ~300 ms debounce plus a workspace generation counter.** The debounce collapses keystroke bursts into one relink; the generation counter discards any Pass 2 whose facts were superseded before it published. Together they keep relinks cheap and snapshots consistent. The window is not configurable in v1; the [E17](E17-testing.md) performance fixture validates it and is where it is tuned.
- **Decision — Pass 2 rebuilds the index wholesale, not incrementally.** Simplicity wins until a real workspace proves it too slow; the index is small relative to the source it summarizes.

## 11. Cross-References

- **Depends on:** [constitution](../constitution.md) — principles P1, P3, P4, P6, and the "one engine, two front-ends" engineering principle, all cited above.
- **Related:** [E07-data-model](E07-data-model.md) — the fact and index types Pass 2 builds; [E30-extraction-and-indexing](E30-extraction-and-indexing.md) — the extraction rules, indicator set, and reference resolution; [E03-tech-stack](E03-tech-stack.md) — the framing crate, tree-sitter, and `notify`; [E15-app-config](E15-app-config.md) — the watched config files, resolution, and the code registry the diagnostics engine reads; [E16-conventions](E16-conventions.md) — the full error/resilience contract, the diagnostic model signals conform to, and the Diff preview for fixes; [E17-testing](E17-testing.md) — the performance budgets and `large-workspace`/`non-ascii` fixtures; [E29-e2e-testing](E29-e2e-testing.md) — the protocol-conformance journeys that pin this conduct; [F01-orm-correctness-diagnostics](../features/F01-orm-correctness-diagnostics.md) and [F02-best-practice-lints](../features/F02-best-practice-lints.md) — the rule definitions the engine dispatches; [F10-inlay-hints](../features/F10-inlay-hints.md) — the refresh consumer; [F11-code-actions](../features/F11-code-actions.md) — the fixes resolved lazily; [F14-cli-linter](../features/F14-cli-linter.md) — the headless front-end sharing this pipeline.

## 12. Changelog

- **2026-12-04** — REQ-ARCH-09: requests wait (at most 3 s) for the pending Pass 1 of their document, and a per-document diagnostic pull for a re-extracted file also waits for its relink, so a request sent right after `didChange` describes the new text. Found by the [E29](E29-e2e-testing.md) REQ-E2E-04 client-invariant sweep.
- **2026-12-01** — REQ-ARCH-14 refinement: file events below hidden/cache directories are ignored, `indexed_uris` is built once per event batch, and a batch relinks only when it purged or re-indexed something. Alias-dependent re-runs ([E30](E30-extraction-and-indexing.md) REQ-EXTRACT-08a) match whole identifiers, ignore pure moves of an alias within its file, and are coalesced into one pass-1 batch per 300 ms window. A UTF-8 column that lands inside a character snaps back to its start.
- **2026-12-01** — Runtime conformance (ServerRuntime): REQ-ARCH-06 — `run_pass1` takes a `force` flag; open/edited buffers skip the indicator gate. REQ-ARCH-03/05 — a file whose extraction yields no `MigrationFile` has its migration facts and revision removed. REQ-ARCH-10 — `relatedInformation` locations are converted with the text of the file each points into. REQ-ARCH-17/04 — pass 1 no longer drops the file's stored diagnostics (pull keeps answering from the last settled map); files re-extracted since are tracked as stale and always republished by the next pass 2. REQ-ARCH-04 — pass 2 is serialized by one mutex whose guard moves into the blocking job, so an aborted debounce task cannot overlap a still-running link (the scan's pass 2 included). REQ-ARCH-09/14 — scan, watcher and `didClose` re-sync take the per-URI lock and store disk text through an open-state check that is atomic with `didOpen` (open buffer wins). REQ-ARCH-14 — a `**/*` `Delete`-only watcher is registered so directory deletes reach the server. REQ-ARCH-09 / [E03](E03-tech-stack.md) REQ-STACK-05 — rename, code action and code-action resolve run on `spawn_blocking`. REQ-ARCH-05 — the URI lock is evicted after a `didClose` re-sync too.
- **2026-12-01** — REQ-ARCH-06 indicator list aligned with `src/parsing/python.rs` (`relationship`, `__tablename__`, `down_revision` and `op.` are not indicators).
- **2026-12-01** — REQ-ARCH-16 rewritten to match the code: `features/diagnostics.rs` (an unused, unwired single-pass engine) is deleted; §5.7 now describes the rule-family modules (`f01.rs`, `f02.rs` + `f02_modern.rs`, `alembic_diag.rs`) invoked per file from `pipeline::compute_pass2` and the `check` CLI, with findings filtered by `config` and `# noqa`. The rule-registry, signal-queue and single-traversal design is withdrawn.
- **2026-12-01** — REQ-ARCH-12: the startup scan reports `window/workDoneProgress` (create + begin/report/end) when the client supports it. REQ-ARCH-14: native `notify` fallback when the client lacks dynamic watcher registration (debounced, same handler as `didChangeWatchedFiles`); config-file events re-index. REQ-ARCH-05: parse trees are kept for open files only (`tree_for` reparses on demand); pass-1 URI locks are evicted with their file. Beads `sqlalchemy-lsp-ild.7`, `ild.11`, `ild.5`.
- **2026-12-01** — REQ-ARCH-04: pass 2 computes on a blocking thread, is cancelled by a newer generation, merges model and Alembic diagnostics into one map so migration files are published (previously dropped), and republishes only changed URIs; pass 1 no longer republishes stale diagnostics.
- **2026-12-01** — v0.3: added §5.8 / REQ-ARCH-17 — workspace pull diagnostics (`workspace/diagnostic`) with content-hash `resultId`s, `previousResultIds` → unchanged reports, deleted-file clearing, partial results, and coexistence with push; REQ-ARCH-13 now also fires `inlayHint/refresh` for the new hint kinds and `workspace/codeLens/refresh`. Bead `sqlalchemy-lsp-njq.10`.
- **2026-12-01** — REQ-ARCH-17 implemented (`workspace/diagnostic`, `workspaceDiagnostics: true`), refining the text: the `resultId` is a hash over the resolved diagnostic list only (no separate config epoch — a config change that alters findings already changes the hash); `version` is always `null` (the server does not track document versions); a deleted file whose client-held id is already the cleared (empty-list) id is not reported again; the per-document `textDocument/diagnostic` returns the same id and answers `unchanged` for a matching `previousResultId`. Partial results go out via `$/progress` in batches of 100. `workspace/codeLens/refresh` is sent after every pass 2 / scan when the client supports it.
- **2026-12-01** — REQ-ARCH-09: the text edit is applied synchronously in the notification handler, Pass 1 reads the latest text (fixes out-of-order burst edits); handler panics are caught and answered null. REQ-ARCH-10: positions are converted to/from the negotiated encoding at the protocol boundary (incoming and outgoing, per owning file); incremental-edit end columns clamp to the line. REQ-ARCH-13: `workspace/diagnostic/refresh` after relink. REQ-ARCH-14: config events never run Pass 1, watcher admission matches the startup scan, directory deletes purge, `didClose` re-syncs from disk, multi-root workspaces, `save` advertised.
- **2026-06-18** — Approved.
- **2026-06-18** (v0.2) — Added two patterns adapted from Biome. New §5.7 specifies the single-traversal diagnostics engine (REQ-ARCH-16): one tree walk dispatching each node to a rule registry keyed by node kind, rules emitting span-ordered signals, `# noqa` suppression applied at flush — replacing the per-rule re-walk and serving both Pass 1 and the relink inside the §8 budget. New REQ-ARCH-15 in §5.6 specifies lazy code-action resolution: `codeActionProvider.resolveProvider = true`, with `textDocument/codeAction` returning action metadata and the `WorkspaceEdit` computed only on `codeAction/resolve`. Cross-linked [F01](../features/F01-orm-correctness-diagnostics.md), [F02](../features/F02-best-practice-lints.md), [F11](../features/F11-code-actions.md), [E15](E15-app-config.md), and [E16](E16-conventions.md).
- **2026-06-17** — Initial draft: the single stdio binary sharing one pipeline across `lsp` and `check`, static-analysis-only operation, the two-pass pipeline with a ~300 ms debounce and generation counter, indicator-gated file detection, pure-function feature dispatch, the no-stale-data guarantee, protocol conduct (per-URI ordering + `spawn_blocking`, UTF-8/16 negotiation, push+pull diagnostics, non-blocking `initialize`, refresh-after-relink, mandatory file watching with open-buffer-overlay precedence), the measurable performance budgets, and the two-pass pipeline diagram. Records [ADR-005](../decisions/ADR-005-stdio-only-transport.md) (stdio-only) and [ADR-006](../decisions/ADR-006-debounce-and-generation-counter.md) (debounce + generation counter).
