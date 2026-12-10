# F11 — Code Actions

> **Status:** Approved
>
> **Version:** 0.6   ·   **Last updated:** 2026-12-10
>
> **Purpose:** The quick fixes the server offers to repair a SQLAlchemy finding — generate a `__tablename__`, fix a `back_populates`, add a missing foreign-key column, modernize a `backref` — each tagged Safe or Unsafe, resolved lazily, and byte-identical to what `check --fix` applies.
>
> **Depends on:** [constitution](../constitution.md), [E01-architecture](../foundations/E01-architecture.md), [E07-data-model](../foundations/E07-data-model.md), [E16-conventions](../foundations/E16-conventions.md), [E30-extraction-and-indexing](../foundations/E30-extraction-and-indexing.md), [E15-app-config](../foundations/E15-app-config.md), [E17-testing](../foundations/E17-testing.md)   ·   **Related:** [F01-orm-correctness-diagnostics](F01-orm-correctness-diagnostics.md), [F02-best-practice-lints](F02-best-practice-lints.md), [F14-cli-linter](F14-cli-linter.md), [E29-e2e-testing](../foundations/E29-e2e-testing.md)

> Requirement tag: **CA**

---

## 1. Purpose & Scope

A code action turns a diagnostic into a one-click fix. When the server flags `User` for a missing `__tablename__`, it also offers to write `__tablename__ = "users"` for you. This spec defines every quick fix the server produces, the diagnostic each one resolves, and the rule that binds them to the CLI: an editor quick fix and `check --fix` must apply the *same bytes*.

This spec covers:

- The **legacy ported fixes** — generate `__tablename__`, fix a `back_populates` value, add a missing foreign-key column, and proactively suggest a `back_populates` even when nothing is flagged.
- **One quick fix per fixable new lint** — backref→`back_populates`, `declarative_base()`→`DeclarativeBase`, add `timezone=True`, wrap a mutable default in its callable, add `Optional[...]`, add `Mapped[...]`, add `unique=True` for a one-to-one, rewrite a cascade to `all, delete-orphan`, name a constraint, scaffold a `naming_convention`, and add `foreign_keys=`.
- The **diagnostic-to-fix map** — which `SQLA-` code each action resolves.
- The **Safe / Unsafe classification** — every action wears a `FixKind` (defined in [E16](../foundations/E16-conventions.md)) that decides whether `check --fix` applies it on its own or only under `--unsafe`.
- **Lazy resolution** — `textDocument/codeAction` returns lightweight metadata; the `WorkspaceEdit` is computed on `codeAction/resolve`.
- The **parity contract** — every edit is byte-identical to the edit `check --fix` ([F14](F14-cli-linter.md)) produces, pinned by [E17 REQ-TST-05](../foundations/E17-testing.md#6-conventions), held per FixKind.
- The **string ↔ attribute conversions** — `Convert to attribute form` / `Convert to string form` refactors for foreign keys, relationship targets, and relationship string kwargs ([§5.7](#57-string--attribute-form-conversions)).

## 2. Non-Goals / Out of Scope

- **The diagnostics themselves** — the triggers, messages, and codes — are owned by [F01](F01-orm-correctness-diagnostics.md) and [F02](F02-best-practice-lints.md). This spec consumes a published diagnostic and offers a fix; it never decides *whether* something is wrong.
- **Applying fixes headlessly** — the `check --fix` command that writes fixes from the CLI is owned by [F14](F14-cli-linter.md). This spec defines the *edit*; F14 defines the *batch application* and reporting. The two share the same fix engine (parity).
- **Generic Python refactors** — extract-variable, organize-imports, rename-symbol — belong to the user's Python LSP (constitution P5). We offer only SQLAlchemy-specific repairs.
- **Rename** — the workspace refactor of a model/column/relationship is its own capability, owned by [F07](F07-rename.md). A few fixes here touch two files (a `backref` rewrite adds the counterpart attribute), but that is a fixed edit, not an interactive rename.
- **Fixes for findings that have none** — many diagnostics are deliberately fix-less because the *right* repair is a judgment call (which column is the primary key, what length a `String` needs). This spec ships fixes only for the rules listed in [§5.2](#52-the-fix-catalog).

## 3. Background & Rationale

A linter that only points at problems makes work; one that offers the repair removes it. The legacy server already shipped four code actions, and they were the most-used part of the tool — generating a `__tablename__` and fixing a `back_populates` are mechanical edits a human shouldn't have to type. This spec ports those four and adds a fix for every *new* lint whose repair is unambiguous.

The hard requirement is **parity with the CLI**. The constitution's *one engine, two front-ends* principle says the editor server and the `check` command can never disagree on findings. We extend that to fixes: the edit you apply with a click in your editor and the edit `check --fix` writes in CI must be the *same bytes*. If they drift, a fix applied locally and a fix applied in a pre-commit hook produce different source, and the team's diffs stop being reproducible. So both front-ends call one fix function per code, and a parity test ([E17 REQ-TST-05](../foundations/E17-testing.md#6-conventions)) applies both to the same broken fixture and asserts the results match character for character.

One fix is special: the **proactive `back_populates` suggestion**. Unlike every other action, it is offered with *no diagnostic attached* — when your cursor sits on a one-sided `relationship` whose counterpart exists, the server offers to wire the pair, even though nothing is flagged. It is a *refactor* action, not a *quickfix*, and it is the one place this feature reads the cursor position rather than a published diagnostic.

Not every fix is equally trustworthy, and that matters most when fixes are applied in a batch. Adding `Optional[...]` to a nullable column is an unambiguous correction — there is exactly one right answer and the database schema doesn't move. Generating a `__tablename__` is a *guess*: the name is a consequential choice, and once it ships it shapes your migrations. So every action carries a `FixKind` — `Safe` or `Unsafe`, the enum [E16](../foundations/E16-conventions.md) defines — and `check --fix` ([F14](F14-cli-linter.md)) honors it: `--fix` applies only the Safe ones, `--fix --unsafe` opts into the rest. The editor shows both, but marks the Unsafe ones so a click is a deliberate act. The principle is simple: **Safe** is an unambiguous correction that changes neither schema nor runtime behavior; **Unsafe** changes the DB schema or runtime behavior, or involves a guess.

The last shape worth naming is *when* the edit is built. Computing every `WorkspaceEdit` for every action in range — most of which the user never picks — is wasted work. So the server resolves lazily: `textDocument/codeAction` returns only the action's title, kind, and the `SQLA-` code it fixes, and the heavy `WorkspaceEdit` is computed on `codeAction/resolve`, for the one action the user actually chose ([E01 REQ-ARCH-15](../foundations/E01-architecture.md#5-detailed-specification)).

## 4. Concepts & Definitions

These terms are canonical across the suite; the glossary owns the full definitions.

- **Code action** — an edit (or command) the server offers for a range, returned from `textDocument/codeAction`. A **quick fix** (`CodeActionKind.QuickFix`) repairs a diagnostic; a **refactor** (`CodeActionKind.Refactor`) is offered without one.
- **Workspace edit** — the LSP `WorkspaceEdit` payload carrying the `TextEdit`s a fix applies, keyed by document URI. A single fix may edit more than one file.
- **Diagnostic code** — the `SQLA-<SEV><CLASS><NN>` identifier a fix resolves; the action attaches the diagnostic it answers so the editor can pair them. (Canonical definition in [glossary](../glossary.md).)
- **Parity** — the rule that `check` and the server emit identical findings, extended here to identical *fixes*. (Canonical definition in [glossary](../glossary.md); owned by [E17](../foundations/E17-testing.md).)
- **`back_populates`** — the kwarg naming the reverse relationship on the target model, wiring a bidirectional pair. (Canonical definition in [glossary](../glossary.md).)
- **`FixKind`** — the `Safe` / `Unsafe` tag every action wears, deciding whether `check --fix` applies it on its own. The enum is owned by [E16](../foundations/E16-conventions.md); this spec assigns one to each fix in [§5.2](#52-the-fix-catalog).
- **Lazy resolution** — the LSP pattern where `textDocument/codeAction` returns metadata only and the `WorkspaceEdit` is computed later on `codeAction/resolve`. The server advertises `codeActionProvider.resolveProvider = true` ([E01 REQ-ARCH-15](../foundations/E01-architecture.md#5-detailed-specification)).

## 5. Detailed Specification

The code-action handler is a pure function: given the workspace state, a URI, a range, and the diagnostics the editor reports for that range, it returns the actions that apply ([E01 §5.4](../foundations/E01-architecture.md#54-feature-dispatch)). It re-parses nothing — every edit is computed from the in-memory index plus the parse tree already held for the file.

### 5.1 How an action is offered

The handler walks the diagnostics in the requested range, and for each one whose code has a registered fix, it builds the edit and attaches the diagnostic. It then adds any proactive refactors for the cursor position.

**REQ-CA-01 — Fixes are offered per reported diagnostic; refactors per cursor.**

The editor sends `textDocument/codeAction` with a range and the diagnostics overlapping it. For each diagnostic carrying a `SQLA-` code that has a fix in the catalog ([§5.2](#52-the-fix-catalog)), the handler produces a `QuickFix` action whose `diagnostics` field references the diagnostic it resolves, so the editor can show it under that squiggle. The proactive `back_populates` action ([§5.3](#53-the-legacy-ported-fixes)) is the exception — it is a `Refactor` offered when the cursor sits inside a qualifying `relationship`, with no diagnostic attached. When a fix can't be computed — the target model is unresolved, the parse tree is missing the node — the handler offers nothing for that diagnostic rather than a partial or guessed edit (constitution P4).

**REQ-CA-02 — Every fix edit is byte-identical to `check --fix`, per FixKind.**

Each fix is produced by one shared function that both the code-action handler and `check --fix` ([F14](F14-cli-linter.md)) call. The `WorkspaceEdit` the editor applies and the bytes `check --fix` writes to disk for the same finding are identical — same insertion point, same text, same whitespace and quoting. This is the fix half of [E17 REQ-TST-05](../foundations/E17-testing.md#6-conventions), and a parity test applies both paths to a broken fixture and asserts the resulting source matches character for character.

Parity now holds *per FixKind*. A Safe fix must land identically whether the editor applied it or `check --fix` did; an Unsafe fix must land identically whether the editor applied it or `check --fix --unsafe` did. The parity test runs each fixture under the front-end pair that would apply that fix — so the Safe set is checked against `check --fix` and the Unsafe set against `check --fix --unsafe`.

**REQ-CA-1A — Every action carries a FixKind; `check --fix` applies Safe only.**

Every action this feature offers is tagged with a `FixKind` — `Safe` or `Unsafe`, the enum [E16](../foundations/E16-conventions.md) owns — using the classification in [§5.2](#52-the-fix-catalog): **Safe** is an unambiguous correction with one right answer that touches neither the DB schema nor runtime behavior; **Unsafe** changes the schema or runtime behavior, or rests on a guess. The CLI honors the tag: `sqlalchemy-lsp check --fix` ([F14](F14-cli-linter.md)) applies the Safe fixes and skips the Unsafe ones; `check --fix --unsafe` applies the Unsafe ones too. The editor offers both, but the resolved `CodeAction` for an Unsafe fix is marked (`isPreferred` is reserved for Safe fixes; Unsafe actions carry no preferred flag) so the user picks it deliberately.

**REQ-CA-1B — Actions resolve lazily; the edit is built on `codeAction/resolve`.**

The server advertises `codeActionProvider.resolveProvider = true` ([E01 REQ-ARCH-15](../foundations/E01-architecture.md#5-detailed-specification)). A `textDocument/codeAction` request returns lightweight metadata for each action — its `title`, its `kind`, the `diagnostic` it answers (carrying the `SQLA-` code), and its `FixKind` mark — with the `edit` field left empty. The heavy `WorkspaceEdit` is computed only when the client sends `codeAction/resolve` for the one action the user selected, through the same shared fix function (REQ-CA-02). The resolved fix's Diff preview is rendered from the E16 `Diff` advice attached to the diagnostic, so the before/after the user previews matches the bytes that will be written.

### 5.2 The fix catalog

This is the authoritative list of every quick fix, the diagnostic it resolves, and what it edits. Each row is a load-bearing requirement; the prose for the load-bearing ones follows in [§5.3](#53-the-legacy-ported-fixes)–[§5.4](#54-the-new-lint-fixes). The "fixable" column of [F01](F01-orm-correctness-diagnostics.md) and the [F02 catalog](F02-best-practice-lints.md#57-orm-extensions-sqla-6xx) table list the same set from the diagnostic side.

| Req | Action title | Resolves | Source | FixKind | What it edits |
|---|---|---|---|---|---|
| REQ-CA-03 | Add `__tablename__ = "…"` | `SQLA-W101` | F01 | **Unsafe** | Inserts `__tablename__` as the first class-body line, name = snake_case plural of the model |
| REQ-CA-04 | Fix `back_populates` to `…` | `SQLA-W402`, `SQLA-W403` | F01 | **Safe** | Replaces the wrong `back_populates` string with the resolved counterpart's attribute name |
| REQ-CA-05 | Add FK column `…_id` | `SQLA-H406` | F01 | **Unsafe** | Inserts a `Mapped[<pk-type>] = mapped_column(ForeignKey("…"))` line before the relationship |
| REQ-CA-06 | Add `back_populates="…"` (proactive) | *(none — refactor)* | F01 | **Safe** | Appends `back_populates="…"` to a one-sided `relationship` whose counterpart exists |
| REQ-CA-07 | Add `Optional[…]` | `SQLA-W201` | F01 | **Safe** | Wraps the column's `Mapped[T]` inner type in `Optional[…]` |
| REQ-CA-08 | Add `unique=True` | `SQLA-H407` | F01 | **Unsafe** | Adds `unique=True` to the backing FK column of a one-to-one |
| REQ-CA-09 | Rewrite cascade to `all, delete-orphan` | `SQLA-W409` | F01 | **Unsafe** | Replaces the cascade string with `all, delete-orphan` |
| REQ-CA-10 | Rewrite `backref` into a `back_populates` pair | `SQLA-W501` | F02 | **Unsafe** | Replaces `backref="x"` with `back_populates="x"` and adds the counterpart attribute on the target model |
| REQ-CA-11 | Use `class Base(DeclarativeBase)` | `SQLA-W502` | F02 | **Unsafe** | Rewrites `Base = declarative_base()` to the 2.0 class form |
| REQ-CA-12 | Add `timezone=True` | `SQLA-H205` | F02 | **Unsafe** | Adds `timezone=True` to the `DateTime(...)` type |
| REQ-CA-13 | Wrap mutable default in its callable | `SQLA-W203` | F02 | **Safe** | Rewrites `default=[]`→`default=list`, `default={}`→`default=dict`, `default=set()`→`default=set` |
| REQ-CA-14 | Add `Mapped[…]` annotation | `SQLA-W504` | F02 | **Safe** | Infers the type from the SQL type and adds the `Mapped[…]` annotation |
| REQ-CA-15 | Drop the contradicting `nullable` flag | `SQLA-H202` | F02 | **Safe** | Removes `nullable=False` when the type is already non-`Optional` |
| REQ-CA-16 | Name the constraint | `SQLA-H106` | F02 | **Unsafe** | Inserts a `name="…"` into the bare `__table_args__` constraint |
| REQ-CA-17 | Scaffold a `naming_convention` | `SQLA-H107` | F02 | **Unsafe** | Inserts a `metadata = MetaData(naming_convention=…)` block on the resolved base |
| REQ-CA-18 | Add `foreign_keys=…` | `SQLA-W304`, `SQLA-W305` | F02 | **Unsafe** | Scaffolds `foreign_keys=[…]` on the relationship with the candidate columns |
| REQ-CA-19 | Rename the import alias to `sa` | `SQLA-I505` | F02 | **Safe** | Renames `import sqlalchemy as <x>` to `as sa` and every use of `<x>` in the file |
| REQ-CA-28 | Point `down_revision` at `…` | `SQLA-W702` | F13 | **Unsafe** | Replaces a forked head's single `down_revision` id with another head of the same history, so the history has one head fewer |
| REQ-CA-25..27 | Convert to `ForeignKey(User.id)` / `ForeignKey("users.id")`, `relationship(User)` / `relationship("User")`, `Convert <kwarg> to an expression` / `to a string` | *(none — refactor)* | — | **Safe** | Rewrites one FK reference, relationship target, or string kwarg value between its string and expression forms ([§5.7](#57-string--attribute-form-conversions)) |

The "FixKind" column is the contract `check --fix` reads (REQ-CA-1A). The table below restates it as the Safe / Unsafe split, with the *why* for each call:

| FixKind | Fixes | Why |
|---|---|---|
| **Safe** | REQ-CA-04 fix `back_populates`, REQ-CA-06 proactive `back_populates`, REQ-CA-07 add `Optional[…]`, REQ-CA-13 wrap mutable default, REQ-CA-14 add `Mapped[…]`, REQ-CA-15 drop contradicting `nullable`, REQ-CA-19 rename import alias, REQ-CA-25..27 string ↔ attribute conversions | Each is an unambiguous correction with a single right answer that leaves the DB schema and runtime behavior unchanged — wrapping a mutable default in its callable, adding the `Optional`/`Mapped` the annotation already implies, or fixing a `back_populates` to its one correct counterpart. A conversion names the same target in either form and is offered only when both forms resolve the same way at runtime (REQ-CA-27). |
| **Unsafe** | REQ-CA-03 generate `__tablename__`, REQ-CA-05 add FK column, REQ-CA-08 add `unique=True`, REQ-CA-09 rewrite cascade, REQ-CA-10 backref→`back_populates`, REQ-CA-11 `declarative_base()`→`DeclarativeBase`, REQ-CA-12 add `timezone=True`, REQ-CA-16 name constraint, REQ-CA-17 scaffold `naming_convention`, REQ-CA-18 add `foreign_keys=`, REQ-CA-28 re-point `down_revision` | Each changes the DB schema or runtime behavior, or rests on a guess: the table name and the FK column are consequential names; `unique=True`, `timezone=True`, the FK column, and a named constraint move the migration; rewriting the cascade changes delete behavior; the backref rewrite and the `declarative_base()` rewrite restructure code; `foreign_keys=` is a disambiguation guess; re-pointing `down_revision` reorders the migration history, and which branch goes first is the author's call. |

> **Note:** Many diagnostics deliberately have no fix because the right repair is a judgment call — `SQLA-W104` missing-primary-key (which column?), `SQLA-H206` unbounded-string (what length?), `SQLA-W408` unknown-cascade (which token did you mean?). Those rules guide with their message; this feature stays out of the user's way.

**Implementation status (2026-12-01).** Every row of the catalog is implemented in `src/features/code_action.rs`. Fixes are offered only when their edit can be computed (REQ-CA-01): the handler builds the edit at list time to decide, but still returns it empty (REQ-CA-1B). Choices the catalog leaves open:

| Req | Status | Resolved details |
|---|---|---|
| REQ-CA-03, 04, 06, 09 | Implemented | As in §5.3 / §5.4. |
| REQ-CA-05 | Implemented | Target needs exactly one primary-key column and a table name; no fix when the `<target>_id` attribute already exists. |
| REQ-CA-07 | Implemented | Wraps the trimmed inner range of `Mapped[...]`; no fix when it is already `Optional[...]` / `X \| None`. |
| REQ-CA-08 | Implemented | Appends `unique=True`, or flips a literal `unique=False`. |
| REQ-CA-10 | Implemented | Needs a plain string `backref="x"` and no existing `x` on the target; the counterpart is appended to the target's class body (`Mapped["Model"]` for a list side, `Mapped[list["Model"]]` for a scalar side). |
| REQ-CA-11 | Implemented | Only for a module-level `Base = declarative_base()` with no arguments; adds `DeclarativeBase` to an existing `from sqlalchemy.orm import …` or a new import line after the last import. |
| REQ-CA-12 | Implemented | Needs an explicit `DateTime` / `DateTime(...)` argument; `timezone=False` becomes `timezone=True`. |
| REQ-CA-13 | Implemented | Exactly `[]`, `{}`, `set()` (whitespace-insensitive). |
| REQ-CA-14 | Implemented | `String`/`Text`/`Unicode`/`UnicodeText`→`str`, `Integer`/`BigInteger`/`SmallInteger`→`int`, `Boolean`→`bool`, `DateTime`→`datetime.datetime`, `Float`→`float`, `Numeric`→`decimal.Decimal`; `Optional[…]` when nullable and not a primary key; no fix for other types. |
| REQ-CA-15 | Implemented | Removes `nullable=False` with its comma; declines when a comment sits in the removed span. |
| REQ-CA-16 | Implemented | `UniqueConstraint` → `uq_<table>_<cols>`, `ForeignKeyConstraint` → `fk_<table>_<cols>`; other kinds get no fix. |
| REQ-CA-17 | Implemented | The scaffold follows the F02 REQ-LINT-04 example; it replaces a lone `pass` body or is appended to the body, and `MetaData` is imported when missing. |
| REQ-CA-18 | Implemented | Candidates: the composite `ForeignKeyConstraint` columns aimed at the target, else the model's FK columns to it. Bare `foreign_keys=[a, b]` when every column is declared above the relationship, else `foreign_keys="[Model.a, Model.b]"`. |
| REQ-CA-19 | Implemented | Declines when `sa` is already a name in the file or the alias is rebound (parameter, assignment target, …). |
| REQ-CA-28 | Implemented | Offered only when the flagged file is a head whose `down_revision` is one string literal (not a root, not a merge), once per other head of its history whose id sorts before its own, in id order. |
| REQ-CA-20 | Implemented | Actions sort by catalog position; the proactive refactor follows the quick fixes. |
| REQ-CA-1A | Implemented | `isPreferred: true` on Safe actions only; the `FixKind` is also carried in the action's `data` (`safe`). |
| REQ-CA-21..24 | Implemented | `context.only` matches hierarchically; the action is built from the stored diagnostics of the document and merged by `merge_fixes` (start offset, then catalog rank; a fix is skipped whole on overlap). |

### 5.3 The legacy ported fixes

These four are carried over from the legacy server, refined to the `SQLA-` codes and the parity contract. Their behavior is the baseline every new fix matches.

**REQ-CA-03 — Generate `__tablename__` from a snake_case plural.**

When `SQLA-W101` flags a model with no `__tablename__`, the fix inserts one as the first statement of the class body. The table name is the model's class name converted to snake_case and pluralized with a trailing `s` — `User` → `"users"`, `BlogPost` → `"blog_posts"`. The insertion point comes from the parse tree's class body block, not from scanning lines: the line goes before the body's first statement (after the docstring when one leads the body, and after a trailing comment on the class header line), using the body's own indentation; a one-line body (`class A(Base): pass`) gets `__tablename__ = "…"; ` prefixed on the same line. See the before/after in [§6.1](#61-quick-fix-menu-on-a-diagnostic) and [§6.2](#62-applying-generate-__tablename__).

> **Note:** The pluralization is the simple trailing-`s` rule the legacy server used (`Category` → `"categorys"`, not `"categories"`). It is intentionally naive and predictable — the user edits the rare irregular case, and a predictable rule is what keeps the edit byte-identical to `check --fix`. The action title shows the exact name so there is no surprise.

**REQ-CA-04 — Fix a `back_populates` to the resolved counterpart.**

When `SQLA-W402` (mismatch) or `SQLA-W403` (not-found) flags a relationship's `back_populates`, the fix repairs the side that is actually wrong. It resolves the relationship's target model through the index ([E07 §5.7](../foundations/E07-data-model.md#57-the-workspace-index)).

- **`SQLA-W402`** (the named counterpart exists but does not point back): the edit targets the **counterpart** relationship — possibly in another file, so the `WorkspaceEdit` may carry a different URI than the diagnostic's — setting its `back_populates` to this relationship's name. An existing value is replaced (string-literal range only, quoting preserved); an absent one is inserted with the REQ-CA-06 insertion rules. For `clean-blog`, `Post.author` says `back_populates="posts"` and `User.posts` says `back_populates="post"`: the fix rewrites `User.posts` to `back_populates="author"`. A relationship whose counterpart is itself (self-referential, same name) gets no action.
- **`SQLA-W403`** (the named attribute does not exist on the target): the edit replaces THIS relationship's `back_populates` with an existing attribute of the target that points back at this model and is unpaired or already points back at this relationship. Candidates are sorted (already-paired first, then by name), so the choice is deterministic; with no candidate, no action is offered.

**REQ-CA-05 — Add the missing foreign-key column for a relationship.**

When `SQLA-H406` flags a `relationship` whose two models share no foreign key, the fix scaffolds the FK column. It resolves the target model, reads its primary-key column's name and mapped type, and inserts a new line *before* the relationship: `    <target>_id: Mapped[<pk-type>] = mapped_column(ForeignKey("<target-table>.<pk>"))`. The column name is the target model's snake_case name suffixed with `_id` (`Post.author` → `author_id`? — no: the legacy rule derives it from the *target model* name, so a relationship to `User` yields `user_id`). The indentation matches the relationship's column. The inserted FK gives the relationship something to join on.

**REQ-CA-06 — Proactively suggest a `back_populates` (refactor, no diagnostic).**

This action is offered with no diagnostic attached. When the cursor sits inside a `relationship(...)` that has no `back_populates`, and the target model exposes a counterpart relationship pointing back at this model, the handler offers to wire the pair. The counterpart must be unpaired or already point back at this relationship (a `User.posts` that pairs with `Post.author` is never offered to `Post.editor`); ties break by attribute name. The edit is built from the parse tree after the call's last argument: an empty call gets `back_populates="…"` with no leading comma; an existing trailing comma is not doubled; when the arguments are one per line, the new argument goes on its own line with the same indentation (and a trailing comma is kept if one was there); a comment trailing the last argument stays on its line. Because nothing is *wrong* — a one-sided relationship is valid — this is a `Refactor`, not a `QuickFix`. It and the form conversions of [§5.7](#57-string--attribute-form-conversions) are the only actions this feature offers off a cursor rather than a finding. When the counterpart can't be resolved, the action is not offered (P4).

### 5.4 The new-lint fixes

Each fixable F02 lint gets a repair whose edit is, again, byte-identical to `check --fix`. The load-bearing ones:

**REQ-CA-07 — Add `Optional[...]` to a nullable column.** When `SQLA-W201` flags a `Mapped[str]` column declared `nullable=True`, the fix wraps the inner type: `Mapped[str]` → `Mapped[Optional[str]]`. The edit replaces the inner-type range of the annotation only.

**REQ-CA-08 — Add `unique=True` for a one-to-one.** When `SQLA-H407` flags a one-to-one whose backing FK column lacks uniqueness, the fix adds `unique=True` to that column's `mapped_column(...)` call.

**REQ-CA-09 — Rewrite a cascade to `all, delete-orphan`.** When `SQLA-W409` flags `cascade="delete-orphan"` without a `delete` token, the fix replaces the cascade string with `"all, delete-orphan"`, the canonical form that includes the delete behavior `delete-orphan` requires.

**REQ-CA-10 — Rewrite `backref` into a `back_populates` pair.** When `SQLA-W501` flags a `backref=`, the fix performs a two-edit repair: it replaces `backref="author"` on this relationship with `back_populates="author"`, and it adds the counterpart attribute (`author: Mapped[...] = relationship(back_populates="posts")`) on the target model — a second file when the models live apart. This is the one fix that always edits the target model too; the `WorkspaceEdit` carries both files' edits.

**REQ-CA-11 — Modernize `declarative_base()` to the class form.** When `SQLA-W502` flags `Base = declarative_base()`, the fix rewrites it to `class Base(DeclarativeBase):\n    pass`, the 2.0 declarative form, and ensures `DeclarativeBase` is imported.

**REQ-CA-12 — Add `timezone=True` to a naive `DateTime`.** When `SQLA-H205` flags a `DateTime` column without `timezone=True`, the fix adds the argument: `DateTime` → `DateTime(timezone=True)`, or `DateTime(...)` → `DateTime(..., timezone=True)`.

**REQ-CA-13 — Wrap a mutable default in its callable.** When `SQLA-W203` flags a shared mutable default, the fix swaps the literal for its zero-arg callable: `default=[]` → `default=list`, `default={}` → `default=dict`, `default=set()` → `default=set`. The callable runs per row, fixing the shared-state bug.

**REQ-CA-14 — Add a `Mapped[...]` annotation.** When `SQLA-W504` flags a bare `name = mapped_column(String(120))`, the fix infers the Python type from the SQL type (`String` → `str`, `Integer` → `int`, `Boolean` → `bool`, …) and rewrites it as `name: Mapped[str] = mapped_column(String(120))`. When the SQL type can't be classified, the action is not offered (P4).

**REQ-CA-15 — Drop a contradicting `nullable` flag.** When `SQLA-H202` flags `nullable=False` on a column whose type is already non-`Optional`, the fix removes the redundant argument, trimming the surrounding comma and whitespace cleanly.

**REQ-CA-16 — Name an unnamed constraint.** When `SQLA-H106` flags a bare `UniqueConstraint("email")` in `__table_args__`, the fix inserts a `name="uq_<table>_<col>"` argument, giving the constraint a stable, migration-friendly name.

**REQ-CA-17 — Scaffold a `naming_convention`.** When `SQLA-H107` flags a resolved base whose `MetaData` sets no `naming_convention`, the fix inserts a `metadata = MetaData(naming_convention={...})` block on the base class with the conventional indexes/constraints map. This fixes the root cause of many `SQLA-H106` findings at once.

**REQ-CA-18 — Add `foreign_keys=`.** When `SQLA-W304` (ambiguous) or `SQLA-W305` (composite) flags a relationship that needs an explicit join column, the fix scaffolds `foreign_keys=[<candidates>]` with the candidate columns the index found, so SQLAlchemy can disambiguate the join.

**REQ-CA-19 — Rename the import alias to `sa`.** When `SQLA-I505` flags `import sqlalchemy as sql`, the fix renames the alias in the import statement *and* every use of `sql.` in the file to `sa`. This is a file-local find-and-replace driven by the parse tree, not a workspace rename.

**REQ-CA-28 — Point a forked head's `down_revision` at another head.** When `SQLA-W702` flags a head of a forked history, the fix rebases this branch on top of the other one: it replaces the single `down_revision` id with the other head's id, keeping the literal's quotes (`down_revision = "0002_add_posts"` → `down_revision = "0003a_add_tags"`). This is the linear alternative to an `alembic merge` migration, and the usual repair when a branch's migration has not been applied anywhere yet. A head never descends from another head, so one re-point cannot form a cycle. Targets are only the heads whose id sorts before this file's own: when `check --fix --unsafe` applies every head's fix in one pass, all edges then point to a lower id, so two heads are never pointed at each other. No fix is offered for a root (`down_revision = None`) or a merge migration (its parents are a choice already made), and the action is Unsafe because the right order of the two branches is a judgment call. Creating a merge migration remains out of scope ([F13 OQ-ALM-1](F13-alembic-support.md#15-open-questions--decisions)).

### 5.5 Ordering and engine

Actions return in a stable order, and they share the diagnostics engine so a fix can never reference a finding the engine wouldn't produce.

**REQ-CA-20 — Actions return in catalog order; the fix engine is shared.**

When a range carries more than one fixable diagnostic, the actions return in the catalog order of [§5.2](#52-the-fix-catalog) (by resolved code), so the menu is deterministic across editors and across runs. The fix functions live in the same engine that produces the diagnostics ([F01 §5.6](F01-orm-correctness-diagnostics.md#56-engine-ordering-and-parity)), so `check --fix` and the editor call the identical code path (REQ-CA-02).

### 5.6 The `source.fixAll.sqlalchemy` action

Besides the per-finding quick fixes, the server offers one document-wide action of kind `source.fixAll.sqlalchemy` that applies every **Safe** fix in the file at once — the editor-side counterpart of `sqlalchemy-lsp check --fix` ([F14](F14-cli-linter.md)), and the hook for `editor.codeActionsOnSave`. This resolves [OQ-CA-1](#14-open-questions--decisions).

**REQ-CA-21 — `source.fixAll.sqlalchemy` is advertised and offered only on request, only when a Safe fix exists.**

The server lists `source.fixAll.sqlalchemy` in `codeActionProvider.codeActionKinds` (alongside `quickfix` and `refactor`). It returns the action when `context.only` contains `source.fixAll.sqlalchemy` or its parent `source.fixAll` (kinds are hierarchical), and **not** when `only` is absent — an unfiltered request (cursor movement, lightbulb) would otherwise carry a document-wide action on every position. It is offered only when at least one live diagnostic of the document has a Safe fix that applies to it, i.e. when the merged fix-all edit of REQ-CA-22/23 is non-empty. A code with a Safe fix registered ([§5.2](#52-the-fix-catalog)) is not enough on its own: its fix may have nothing to offer for this finding (no candidate to suggest). Otherwise the response omits it (no empty action). The title is `Fix all auto-fixable SQLAlchemy problems`.

**REQ-CA-22 — The action applies exactly the Safe fixes, never Unsafe fixes or cursor refactors.**

The fixes come from the live diagnostics engine for this document — not from `context.diagnostics` — so the result does not depend on which squiggles the editor happens to send, and matches `check --fix` on the same file. Only fixes whose `FixKind` is `Safe` ([REQ-CA-1A](#51-how-an-action-is-offered)) are included. Unsafe fixes (REQ-CA-03/05/08/09/10/11/12/16/17/18) and proactive refactors with no diagnostic (REQ-CA-06) are excluded. Diagnostics disabled by config, suppressed by `# noqa`, or excluded by `overrides` never produce a fix, because the engine never publishes them. Fixes whose edit touches another file are excluded: the action is document-scoped and its `WorkspaceEdit` carries edits for this URI only.

**REQ-CA-23 — Fixes merge into one non-overlapping edit set, deterministically.**

All collected Safe fixes' text edits are ordered by start offset, then by [catalog order](#52-the-fix-catalog) of the resolving code. A fix is accepted greedily if none of its edits overlaps — or is an insertion at the same offset as — an edit of an already-accepted fix; otherwise the whole fix is **skipped** (a fix is atomic: all its edits or none). The accepted edits form a single `WorkspaceEdit` for the document. Skipped fixes are not lost: after the client applies the edit and the server relinks, their diagnostics re-publish and the action can run again. The same merge function is shared with `check --fix` ([REQ-CA-02](#51-how-an-action-is-offered)), so a single editor pass and a single `check --fix` pass produce byte-identical files.

**REQ-CA-24 — The action resolves lazily and is idempotent on a clean file.**

`textDocument/codeAction` returns metadata only (title, kind), with no `edit` and no `diagnostics` field; `codeAction/resolve` runs the collection and merge of REQ-CA-22/23 and returns the `WorkspaceEdit`, with `diagnostics` listing every finding the accepted fixes resolve ([REQ-CA-1B](#51-how-an-action-is-offered)). If the document changed between list and resolve so that no Safe fix remains, resolve returns the action with an empty edit (`changes: {}`) rather than an error. Applying the result to a file with no Safe findings is a no-op.

```jsonc
// codeAction/resolve response — two Safe fixes merged (W201 + I505), one Unsafe (W101) excluded
{
  "title": "Fix all auto-fixable SQLAlchemy problems",
  "kind": "source.fixAll.sqlalchemy",
  "diagnostics": [ { "code": "SQLA-W201", "range": { "...": "..." } }, { "code": "SQLA-I505", "range": { "...": "..." } } ],
  "edit": { "changes": { "file:///clean-blog/models/user.py": [ { "range": { "...": "..." }, "newText": "Optional[str]" } ] } }
}
```

### 5.7 String ↔ attribute form conversions

SQLAlchemy accepts most cross-references in two forms: a string evaluated late (`ForeignKey("users.id")`, `relationship("User")`, `order_by="Post.created_at"`) and a Python expression (`ForeignKey(User.id)`, `relationship(User)`, `order_by=Post.created_at`). These refactors switch one reference between the two forms.

**REQ-CA-25 — Conversions are cursor refactors with descriptive titles, never offered in migrations.**

When the request range touches a convertible reference (REQ-CA-26), the handler offers one `refactor`-kind action with no diagnostic per reference. Titles (`Q` is the quote character of REQ-CA-26): `` Convert to `ForeignKey(User.id)` `` / `` Convert to `ForeignKey(Qusers.idQ)` `` for an FK; `` Convert to `User.id` `` / `` Convert to `Qusers.idQ` `` for a `ForeignKeyConstraint` refcolumn; `` Convert to `relationship(User)` `` / `` Convert to `relationship(QUserQ)` `` for a relationship target; `` Convert `order_by` to an expression `` / `` Convert `order_by` to a string `` (the kwarg's own name) for the expression kwargs; `` Convert `secondary` to the table variable `` / `` Convert `secondary` to a string ``. Each action converts that one reference, not the whole call. The actions follow the quick fixes and the proactive refactor (REQ-CA-20) and carry FixKind `Safe`. The edit is built eagerly and sent with the list response with `data: None`, so `codeAction/resolve` returns them unchanged (an exception to REQ-CA-1B: a conversion is a single local replacement). They have no diagnostic, so `check --fix` and `source.fixAll.sqlalchemy` never apply them (REQ-CA-22). Migration files never offer them, because a migration must not depend on model classes. A reference whose conversion cannot be computed under REQ-CA-26/27 gets no action (P4).

**REQ-CA-26 — The convertible references and their two forms.**

| Reference | String form | Attribute form |
|---|---|---|
| `ForeignKey(...)` in `mapped_column(...)` / `Column(...)` of a model or mixin, in a Core `Table(...)` column, and each `ForeignKeyConstraint` refcolumn in `__table_args__` | `"users.id"` — `<table>.<db column>`, `<schema>.` first when the model declares a schema | `User.id` — `<Model>.<attribute>` |
| `relationship(...)` target (positional or `argument=`) | `"User"` | `User` |
| `order_by=`, `foreign_keys=`, `remote_side=`, `primaryjoin=`, `secondaryjoin=` | `"<expression text>"` | the expression |
| `secondary=` | `"post_tags"` — the table name | `post_tags_table` — the module-level variable assigned `Table("post_tags", …)` in this file |

String → attribute: an FK string is resolved with `resolve_fk_target` to a model and attribute, so a target with no model (a Core-only table) or a missing column is not offered. A relationship target or kwarg string becomes its content verbatim. A `secondary` string becomes the name of the module-level variable assigned the Core `Table("t", …)` in this file, and is not offered without one. Attribute → string: the quote character is the file's most common one for non-triple-quoted strings (`"` on a tie). An FK attribute resolves through its model to `<table>.<db column>`; a model with no table name is not offered.

**REQ-CA-27 — String → attribute needs every name bound at runtime to the model's own class (decision 5); attribute → string needs names the string evaluator knows.**

*String → attribute* is offered only when every free name of the resulting expression is bound when the enclosing class body runs, which means bound in this file by one of:

- a module-level `class` statement or assignment that precedes the enclosing class statement, or
- a top-level `import` / `from … import` that precedes it.

A binding inside `if TYPE_CHECKING:` (or `if typing.TYPE_CHECKING:`) does not count, and the enclosing class never counts inside its own body. A model name must be bound to the model's own class: a same-file `class` statement that is that model, or a `from M import N` (`N` the model's name) where `M` is the model's file (dotted module path, or relative import, resolved against the file's path) or a package whose `__init__.py` itself imports `N` from that file. A same-named class from another module, an alias of another name, and `import a.b` (which binds `a`, not `User`) do not count. Example: `relationship("User")` in `post.py` converts only when `User` is imported from the model's module at the top of `post.py` outside a `TYPE_CHECKING` block. `primaryjoin="and_(User.id == Post.author_id)"` needs `and_`, `User` and `Post` all bound, so it is never offered inside `class Post` itself.

*Attribute → string* is offered for an expression made of dotted names, lists/tuples, comparisons (`==`, `<`, …), boolean operators (`and`, `or`, `not`), and calls to the functions SQLAlchemy's string evaluator provides (`STRING_SAFE_CALLS`: `and_`, `or_`, `not_`, `foreign`, `remote`, `desc`, `asc`, called directly or as a method on a model attribute such as `Post.created_at.desc()`), with no binding check. Any other call (`func.lower(...)`), literal or keyword argument is not offered. The string must name the same target when SQLAlchemy evaluates it against the class registry and metadata, so every chain head must be a model class name as registered (an import alias such as `U.id`, or a module-qualified `models.User.id`, is not offered). A bare attribute of the enclosing model (`foreign_keys=[author_id]`) is qualified with the model name (`"[Post.author_id]"`); a bare name the model lacks is not offered, and mixin attributes are not qualified. A `secondary=` variable becomes the Core table's name.

*Resolution details.* An FK string is offered only when a model maps exactly the written `[schema.]table` (no cross-schema tolerance), and its column is matched by the SQLAlchemy key (`key=` when written, else the database name); for a column of an imperative `__table__` the attribute is that key (`Column("code", key="kode")` ⇄ `Legacy.kode`, and `"legacy.code"` is not offered). Every binding check is made against the model the site resolves to, not whichever class the index holds under that name. A name that several models share is pinned through the file's own bindings: an FK attribute names the table of the model its plain head is bound to, a relationship target becomes the module-qualified string (`"app.a.User"`, only for a plain name imported by absolute path from that model's file), and an expression kwarg is not offered. A string class path with a module (`"lib.auth.User"`) is only converted when that module ends the model file's module path. An expression head is converted to a string only when a plain name is bound to the indexed model's class (or the head is a dotted `mod.User` resolved through a `from pkg import mod`), whatever the number of models of that name; a bare attribute of an owner whose name is shared is not offered, and a qualified path is only written when SQLAlchemy resolves it to exactly the bound model. For an imperative `__table__` column mapped by a class-body assignment (`the_code = __table__.c.code`) the attribute is that assignment's name. String → expression additionally requires every model name to be bound to that model's own class and no earlier statement of the enclosing class body to rebind a name (`desc: Mapped[str] = …` hides `desc(...)`).

## 6. UI Mockups

Code actions surface as a small menu the editor anchors at the diagnostic or the cursor (the lightbulb / `Ctrl+.` affordance). The mockups below show the menu and a representative before/after — they are the layout contract for what the user sees and what the fix writes.

### 6.1 Quick-fix menu on a diagnostic

Shown when the cursor is on a flagged line and the user opens the code-action menu. Each entry names the exact edit.

```
class User(Base):                       ⚠ SQLA-W101  model `User` has no __tablename__
    id: Mapped[int] = mapped_column(primary_key=True)
    ⋮  ◀ lightbulb / Ctrl+.
    ╭──────────────────────────────────────────────────╮
    │ Quick fix                                         │
    │  ▸ Add `__tablename__ = "users"`                  │
    │ Refactor                                          │
    │  ▸ Add `back_populates="posts"`        <proactive>│
    ╰──────────────────────────────────────────────────╯
```

States:
- **Single fix** → one `Quick fix` entry.
- **Several fixable diagnostics on the line** → one entry per diagnostic, in catalog order (REQ-CA-20).
- **No fixable diagnostic, cursor in a one-sided relationship** → only the `Refactor` entry (REQ-CA-06).
- **No fixable diagnostic, no proactive opportunity** → no SQLAlchemy entries (the editor may still show its Python LSP's actions).

### 6.2 Applying "Generate `__tablename__`"

The representative before/after. The fix inserts one line as the first body statement; nothing else moves.

```
Before — SQLA-W101 on `class User`:        After — fix applied:

class User(Base):                          class User(Base):
    id: Mapped[int] = mapped_column(            __tablename__ = "users"
        primary_key=True)                       id: Mapped[int] = mapped_column(
    name: Mapped[str]                               primary_key=True)
                                                name: Mapped[str]
```

The inserted text is exactly `    __tablename__ = "users"\n` at line-start of the body's first line — the identical bytes `check --fix` writes (REQ-CA-02).

### 6.3 Applying "Fix `back_populates`"

Shown for `SQLA-W402`. Only the string literal changes; the rest of the call is untouched.

```
Before — SQLA-W402 on `Post.author`:       After — fix applied:

author: Mapped["User"] = relationship(     author: Mapped["User"] = relationship(
    back_populates="post")                     back_populates="posts")
                  └── wrong                                    └── resolved counterpart
```

States: mismatch (`SQLA-W402`, wrong name) and not-found (`SQLA-W403`, missing name) both rewrite to the resolved counterpart; when the counterpart can't be resolved, no fix is offered (P4).

## 7. Visualizations

The handler's decision per diagnostic: look up a fix, build the edit if everything resolves, attach the diagnostic. The same fix function feeds the editor and `check --fix`.

```mermaid
%%{init: {'theme': 'base', 'themeVariables': {'fontSize': '14px'}}}%%
flowchart TB
    classDef src fill:#CCE5FF,stroke:#4A90D9,color:#004085
    classDef dec fill:#FFF3CD,stroke:#FFC107,color:#333
    classDef out fill:#D4EDDA,stroke:#28A745,color:#155724
    classDef none fill:#F8D7DA,stroke:#DC3545,color:#721C24
    classDef store fill:#34495E,stroke:#2C3E50,color:#fff

    diag["Reported diagnostic\n(SQLA- code + range)"]:::src
    has{"code has a fix?"}:::dec
    resolve{"edit computable?"}:::dec
    engine[("shared fix engine")]:::store
    action["QuickFix action\n(+ attached diagnostic)"]:::out
    skip["no action (P4)"]:::none

    diag --> has
    has -->|"no"| skip
    has -->|"yes"| engine
    engine --> resolve
    resolve -->|"no"| skip
    resolve -->|"yes"| action

    linkStyle 1 stroke:#DC3545,stroke-width:2px
    linkStyle 4 stroke:#DC3545,stroke-width:2px
    linkStyle 5 stroke:#28A745,stroke-width:2px
```

## 8. Data Shapes

The handler returns LSP `CodeAction` objects in two stages. `textDocument/codeAction` returns the metadata only — `title`, `kind`, the resolving `diagnostics`, and an `isPreferred` flag the server sets for Safe fixes — with the `edit` field absent (REQ-CA-1B). The client then sends `codeAction/resolve` for the chosen action, and the server fills in the `WorkspaceEdit`. Positions are emitted under the negotiated encoding ([E01 REQ-ARCH-10](../foundations/E01-architecture.md#56-protocol-conduct)).

The lightweight `textDocument/codeAction` response for the `__tablename__` fix — no edit yet, and `isPreferred` omitted because this fix is Unsafe (REQ-CA-1A):

```jsonc
// one entry of the textDocument/codeAction response — metadata only
{
  "title": "Add `__tablename__ = \"users\"`",
  "kind": "quickfix",
  "diagnostics": [ { "code": "SQLA-W101", "range": { "...": "..." } } ]
  // no "edit" — it is computed on codeAction/resolve
}
```

The `codeAction/resolve` response for that same action fills in the edit. A single-file quick fix — generate `__tablename__`:

```jsonc
// the codeAction/resolve response for the action above
{
  "title": "Add `__tablename__ = \"users\"`",
  "kind": "quickfix",
  "diagnostics": [ { "code": "SQLA-W101", "range": { "...": "..." } } ],
  "edit": {
    "changes": {
      "file:///clean-blog/models/user.py": [
        {
          "range": { "start": { "line": 9, "character": 0 },
                     "end":   { "line": 9, "character": 0 } },
          "newText": "    __tablename__ = \"users\"\n"
        }
      ]
    }
  }
}
```

A two-file quick fix — rewrite `backref` into a `back_populates` pair — carries edits keyed by both URIs:

```jsonc
{
  "title": "Rewrite `backref` into a `back_populates` pair",
  "kind": "quickfix",
  "diagnostics": [ { "code": "SQLA-W501", "range": { "...": "..." } } ],
  "edit": {
    "changes": {
      "file:///clean-blog/models/user.py": [ { "range": { "...": "..." }, "newText": "back_populates=\"author\"" } ],
      "file:///clean-blog/models/post.py": [ { "range": { "...": "..." }, "newText": "    author: Mapped[\"User\"] = relationship(back_populates=\"posts\")\n" } ]
    }
  }
}
```

## 9. Examples & Use Cases

Walk the `clean-blog` cast. You are sketching a new `User` model and haven't named its table yet, so the server publishes `SQLA-W101` on the class header ([F01](F01-orm-correctness-diagnostics.md)). You put the cursor on the squiggle and press `Ctrl+.`; the menu offers **Add `__tablename__ = "users"`** ([§6.1](#61-quick-fix-menu-on-a-diagnostic)). You accept, and the server inserts `    __tablename__ = "users"` as the first body line ([§6.2](#62-applying-generate-__tablename__)). The diagnostic clears on the next publish.

Later you wire `Post.author` to `User` and type `back_populates="post"` by mistake. `SQLA-W402` fires because `User` exposes `posts`, not `post`. The fix **Fix `back_populates` to `posts`** resolves the counterpart through the index and rewrites just the string ([§6.3](#63-applying-fix-back_populates)). Now imagine you'd written the old-style `User.posts = relationship("Post", backref="author")` instead — `SQLA-W501` fires, and the fix rewrites `backref` into a proper pair: `back_populates="author"` on `User.posts` *and* a new `author` relationship on `Post`, an edit spanning both files (REQ-CA-10).

Finally, your teammate runs the same checks in CI with `sqlalchemy-lsp check --fix` ([F14](F14-cli-linter.md)). Because both front-ends call the same fix engine, the `__tablename__` line, the `back_populates` string, and the `backref` rewrite land as the *exact same bytes* the editor wrote — the parity contract (REQ-CA-02) means the CI diff and your local diff are identical.

## 10. Edge Cases & Failure Modes

- A diagnostic whose code has no fix (`SQLA-W104`, `SQLA-H206`, `SQLA-W408`) → no action offered; the message guides instead.
- A fixable diagnostic whose target model is unresolved (a `back_populates` fix where the counterpart can't be found) → no action offered (P4).
- A `backref` rewrite where the target model lives in another file → the `WorkspaceEdit` carries edits for both URIs (REQ-CA-10); if the target file can't be located, no fix is offered.
- A `Mapped[...]` fix where the SQL type can't be classified to a Python type → no action offered (P4).
- The proactive `back_populates` refactor where the relationship already has `back_populates`, or no counterpart exists → not offered (REQ-CA-06).
- `SQLA-W702` on a root, a merge migration, or the lowest-sorted head of a fork → no re-point fix (REQ-CA-28); a fork's other heads each offer one per lower head.
- Several fixable diagnostics on one line → one action each, in catalog order (REQ-CA-20).
- `source.fixAll.sqlalchemy` requested with `only: ["source.fixAll"]` → returned (parent kind); with `only: ["quickfix"]` or no `only` → not returned (REQ-CA-21).
- Two Safe fixes whose edits overlap, or insert at the same offset → the earlier (by position, then catalog order) is applied, the other skipped whole; it re-offers after relink (REQ-CA-23).
- A file whose only findings are Unsafe → `source.fixAll.sqlalchemy` is not offered (REQ-CA-21/22).
- A Safe fix that edits a second file → excluded from the document-scoped fix-all (REQ-CA-22).
- A half-typed file with `ERROR` nodes around the diagnostic → a fix is offered only when the node it must edit was recovered by extraction; otherwise nothing (constitution P3).
- A diagnostic the editor reports that the current index no longer produces (a stale squiggle after an edit) → the handler finds no matching fact and offers nothing rather than editing the wrong range.
- Multi-byte identifiers (the `non-ascii` fixture) → every inserted/replaced range is correct under both negotiated encodings.
- Cursor on `ForeignKey("users.id")` with `User` imported at the top → `Convert to attribute form` gives `ForeignKey(User.id)`; with `User` imported only under `if TYPE_CHECKING:`, or not at all → not offered (REQ-CA-27).
- `relationship(User)` → `Convert to string form` gives `relationship("User")`, with no binding check (REQ-CA-27).
- `remote_side="Node.id"` inside `class Node` → no attribute form: `Node` is not bound in its own body (REQ-CA-27).
- `secondary=post_tags_table` where `post_tags_table = Table("post_tags", …)` → `secondary="post_tags"`; `secondary=imported_table` with no `Table(...)` in the file → not offered (REQ-CA-26).
- `foreign_keys=[author_id]` in `Post` → `foreign_keys="[Post.author_id]"`; `remote_side=[id]` in `Node` → `remote_side="[Node.id]"`; `order_by=desc(Post.created_at)` → `order_by="desc(Post.created_at)"`; `order_by=U.name` with `from m import User as U`, `order_by=models.User.name`, `order_by=func.lower(User.name)` → no string form (REQ-CA-27).
- `ForeignKey("users.id")` in `post.py` with `from app.schemas import User` (a non-model `User`) while the model is in `app/models.py` → not offered; with `from app.models import User` → offered (REQ-CA-27).
- FK to a Core-only table → no attribute form (REQ-CA-26).
- Any `ForeignKey(...)` or `sa.Column(...)` inside a migration → no conversion (REQ-CA-25).

## 11. Testing

Code actions are tested by publishing a diagnostic on a broken fixture, requesting the actions, asserting the offered titles and the exact `WorkspaceEdit`, then applying the edit and re-checking that the finding clears — plus the parity test against `check --fix`. Every `REQ-CA-NN` maps to at least one test.

### 11.1 Scope & coverage

Target: **100% of this feature's behavior is covered.** Every `REQ-CA-NN` maps to at least one test; every menu state (§6) and edge case (§10) has a test; every fix in the catalog ([§5.2](#52-the-fix-catalog)) is exercised both as *offered* and as *applied*. See the policy in [E17-testing](../foundations/E17-testing.md#2-coverage-policy).

### 11.2 Test plan

Each row is a behavior under test. Computing an edit from the index needs cross-file resolution, so those are integration tests; building an edit from a single in-file node is a unit test. Every fix's parity with `check --fix` is one shared assertion ([E17 REQ-TST-05](../foundations/E17-testing.md#6-conventions)).

| Behavior / scenario | Type | Fixtures | Verifies |
|---|---|---|---|
| Fix offered per reported diagnostic; refactor per cursor | integration | [clean-blog](../foundations/E17-testing.md#clean-blog) | REQ-CA-01 |
| Every fix edit is byte-identical to `check --fix` (Safe) / `check --fix --unsafe` (Unsafe) | integration | [missing-tablename](../foundations/E17-testing.md#missing-tablename), [back-populates-mismatch](../foundations/E17-testing.md#back-populates-mismatch), [backref-deprecated](../foundations/E17-testing.md#backref-deprecated) | REQ-CA-02 |
| A Safe fix auto-applies under `check --fix`; an Unsafe fix is skipped without `--unsafe` and applied with it | integration | [back-populates-mismatch](../foundations/E17-testing.md#back-populates-mismatch), [missing-tablename](../foundations/E17-testing.md#missing-tablename) | REQ-CA-1A |
| `textDocument/codeAction` returns metadata only; `codeAction/resolve` produces the `WorkspaceEdit` | integration | [missing-tablename](../foundations/E17-testing.md#missing-tablename) | REQ-CA-1B |
| Generate `__tablename__` (snake_case plural) offered + applied | integration | [missing-tablename](../foundations/E17-testing.md#missing-tablename) | REQ-CA-03 |
| Fix `back_populates` to resolved counterpart | integration | [back-populates-mismatch](../foundations/E17-testing.md#back-populates-mismatch) | REQ-CA-04 |
| Add missing FK column for a relationship | integration | [missing-fk-for-relationship](../foundations/E17-testing.md#missing-fk-for-relationship) | REQ-CA-05 |
| Proactive `back_populates` refactor at cursor; not offered when wired | integration | [clean-blog](../foundations/E17-testing.md#clean-blog) | REQ-CA-06 |
| Add `Optional[...]` to a nullable column | unit | [nullable-not-optional](../foundations/E17-testing.md#nullable-not-optional) | REQ-CA-07 |
| Add `unique=True` for a one-to-one | integration | [unique-missing-one-to-one](../foundations/E17-testing.md#unique-missing-one-to-one) | REQ-CA-08 |
| Rewrite cascade to `all, delete-orphan` | unit | [orphan-without-delete](../foundations/E17-testing.md#orphan-without-delete) | REQ-CA-09 |
| Rewrite `backref` into a two-file pair | integration | [backref-deprecated](../foundations/E17-testing.md#backref-deprecated) | REQ-CA-10 |
| Modernize `declarative_base()` to the class form | unit | [legacy-declarative-base](../foundations/E17-testing.md#legacy-declarative-base) | REQ-CA-11 |
| Add `timezone=True` to a `DateTime` | unit | [naive-datetime](../foundations/E17-testing.md#naive-datetime) | REQ-CA-12 |
| Wrap mutable default in its callable | unit | [mutable-default](../foundations/E17-testing.md#mutable-default) | REQ-CA-13 |
| Add `Mapped[...]`; not offered for unclassifiable type | unit | [missing-mapped-annotation](../foundations/E17-testing.md#missing-mapped-annotation) | REQ-CA-14 |
| Drop contradicting `nullable` flag | unit | [clean-blog](../foundations/E17-testing.md#clean-blog) | REQ-CA-15 |
| Name an unnamed constraint | integration | [unnamed-constraint](../foundations/E17-testing.md#unnamed-constraint) | REQ-CA-16 |
| Scaffold a `naming_convention` on the base | integration | [no-naming-convention](../foundations/E17-testing.md#no-naming-convention) | REQ-CA-17 |
| Add `foreign_keys=` for ambiguous/composite FKs | integration | [ambiguous-foreign-keys](../foundations/E17-testing.md#ambiguous-foreign-keys) | REQ-CA-18 |
| Rename import alias to `sa` across the file | unit | [import-alias](../foundations/E17-testing.md#import-alias) | REQ-CA-19 |
| Re-point a forked head's `down_revision` (quotes kept, history left with one head fewer); one offer per lower head, sorted; none for a root, a merge, or the lowest head; stale resolve → no edit; `check --fix` skips it, `--fix --unsafe` applies it | unit, e2e | [multiple-heads](../foundations/E17-testing.md#multiple-heads) | REQ-CA-28 |
| Actions return in catalog order; engine shared | integration | [clean-blog](../foundations/E17-testing.md#clean-blog) | REQ-CA-20 |
| `source.fixAll.sqlalchemy` advertised; offered with `only` = kind or `source.fixAll`; absent without `only`; absent when no Safe fix | integration | [nullable-not-optional](../foundations/E17-testing.md#nullable-not-optional) | REQ-CA-21 |
| Fix-all applies only Safe fixes; Unsafe and refactors excluded; noqa/disabled rules produce nothing; cross-file Safe fix excluded | integration | [mutable-default](../foundations/E17-testing.md#mutable-default), [missing-tablename](../foundations/E17-testing.md#missing-tablename), [import-alias](../foundations/E17-testing.md#import-alias) | REQ-CA-22 |
| Overlapping and same-offset Safe fixes merge deterministically; skipped fix re-offers after relink; result byte-identical to one `check --fix` pass | integration | [nullable-not-optional](../foundations/E17-testing.md#nullable-not-optional), [import-alias](../foundations/E17-testing.md#import-alias) | REQ-CA-23 |
| Fix-all list response has no `edit`; `resolve` returns edit + diagnostics; stale resolve → empty edit; clean file no-op | integration | [nullable-not-optional](../foundations/E17-testing.md#nullable-not-optional) | REQ-CA-24 |
| Edit ranges correct under UTF-8 and UTF-16 | integration | [non-ascii](../foundations/E17-testing.md#non-ascii) | REQ-CA-02 |
| `Convert to …` offered at cursor as `refactor`, no diagnostic, eager edit with `data: None` (resolve returns it unchanged), after quick fixes; absent in migrations, from fix-all and `check --fix` | integration | [string-sites](F22-semantic-tokens.md#113-fixtures) | REQ-CA-25 |
| Each row of REQ-CA-26 converts both ways; FK string uses DB column (+ schema), attribute uses attribute name; Core-only FK / no `Table` variable → not offered | unit | [string-sites](F22-semantic-tokens.md#113-fixtures), [column-db-name](F17-alembic-navigation.md#113-fixtures) | REQ-CA-26 |
| Binding rule: preceding own-class / assignment / top-level import of the model's file counts; later definition, `TYPE_CHECKING`, enclosing class, a same-named class from another module, `import a.b` do not; string form only for names the evaluator knows (model heads, safe calls); alias / module-qualified head not offered; bare attribute qualified | unit | [string-sites](F22-semantic-tokens.md#113-fixtures) | REQ-CA-27 |

### 11.3 Fixtures

All fixtures are the shared per-code variants in the [E17 registry](../foundations/E17-testing.md#5-fixtures-registry) — each broken variant triggers exactly the diagnostic whose fix is under test, plus [clean-blog](../foundations/E17-testing.md#clean-blog) for the proactive-refactor and ordering cases and [non-ascii](../foundations/E17-testing.md#non-ascii) for encoding ranges. Code actions define no feature-local fixtures.

### 11.4 Requirement coverage

Every load-bearing requirement maps to a test — this table is the proof.

| Requirement | Covered by |
|---|---|
| REQ-CA-01 | `req_ca_01_fix_per_diag_refactor_per_cursor` |
| REQ-CA-02 | `req_ca_02_parity_with_check_fix`, `req_ca_02_ranges_both_encodings` |
| REQ-CA-1A | `req_ca_1a_safe_applied_unsafe_skipped`, `req_ca_1a_unsafe_applied_with_flag` |
| REQ-CA-1B | `req_ca_1b_code_action_metadata_only`, `req_ca_1b_resolve_produces_edit` |
| REQ-CA-03 | `req_ca_03_generate_tablename` |
| REQ-CA-04 | `req_ca_04_fix_back_populates` |
| REQ-CA-05 | `req_ca_05_add_fk_column` |
| REQ-CA-06 | `req_ca_06_proactive_back_populates`, `req_ca_06_not_offered_when_wired` |
| REQ-CA-07 | `req_ca_07_add_optional` |
| REQ-CA-08 | `req_ca_08_add_unique` |
| REQ-CA-09 | `req_ca_09_rewrite_cascade` |
| REQ-CA-10 | `req_ca_10_rewrite_backref_pair` |
| REQ-CA-11 | `req_ca_11_modernize_declarative_base` |
| REQ-CA-12 | `req_ca_12_add_timezone` |
| REQ-CA-13 | `req_ca_13_wrap_mutable_default` |
| REQ-CA-14 | `req_ca_14_add_mapped`, `req_ca_14_unclassifiable_no_fix` |
| REQ-CA-15 | `req_ca_15_drop_nullable_flag` |
| REQ-CA-16 | `req_ca_16_name_constraint` |
| REQ-CA-17 | `req_ca_17_scaffold_naming_convention` |
| REQ-CA-18 | `req_ca_18_add_foreign_keys` |
| REQ-CA-19 | `req_ca_19_rename_import_alias` |
| REQ-CA-28 | `req_ca_28_repoints_down_revision_at_the_other_head`, `req_ca_28_offers_one_fix_per_lower_head_sorted`, `req_ca_28_lowest_head_gets_no_fix_so_batch_apply_cannot_cycle`, `req_ca_28_not_offered_for_a_root_or_a_merge`, `req_ca_28_stale_fix_resolves_to_nothing`, `test_sqla_w702_unsafe_fix_repoints_one_head` |
| REQ-CA-20 | `req_ca_20_catalog_order_shared_engine` |
| REQ-CA-21 | `req_ca_21_fixall_kind_and_only_filter` |
| REQ-CA-22 | `req_ca_22_fixall_safe_only` |
| REQ-CA-23 | `req_ca_23_fixall_merge_parity_with_check_fix` |
| REQ-CA-24 | `req_ca_24_fixall_lazy_resolve_idempotent` |
| REQ-CA-25 | `req_ca_25_01_no_toggles_in_a_migration_file` |
| REQ-CA-26 | `req_ca_26_01_…` … `req_ca_26_05_…` (refcolumns/mixins/Core tables, FK attribute → string, kwargs, `secondary`, imperative `key=`) |
| REQ-CA-27 | `req_ca_27_01_…` … `req_ca_27_09_…` (binding rule, resolved-model binding, cross-schema, shared class names, shadowing) |

## 12. End-to-End Test Plan

The journeys drive the built binary over stdio with `pytest-lsp`: open a broken fixture, wait on the publish, request `textDocument/codeAction`, assert the offered actions, apply the `WorkspaceEdit`, and assert the finding clears on the next publish — plus the cross-front-end parity journey against `check --fix`.

### 12.1 Coverage target

**100% of the feature's scope, end to end** — every fix offered *and* applied, the proactive refactor, the two-file `backref` rewrite, the no-fix paths, the Safe / Unsafe split under `check --fix`, lazy `codeAction/resolve`, and parity with `check --fix`. See the policy in [E29-e2e-testing](../foundations/E29-e2e-testing.md#2-coverage-policy). The shared protocol-conformance journeys ([E29 REQ-E2E-03](../foundations/E29-e2e-testing.md#5-patterns)) — including relink→empty-publish, which proves an applied fix clears its diagnostic — are inherited, not re-tested here.

### 12.2 Scenarios

Each scenario seeds a fixture from the [E17 registry](../foundations/E17-testing.md#5-fixtures-registry), waits on the open→publish signal, then exercises the code-action path.

| # | Journey | Path | Expected outcome |
|---|---|---|---|
| E2E-01 | Request actions on `SQLA-W101`, apply | happy | Menu offers `Add \`__tablename__ = "users"\``; applying inserts the line and the diagnostic clears |
| E2E-02 | Request actions on `SQLA-W402`, apply | happy | Offers `Fix back_populates to \`posts\``; applying rewrites the string and clears the finding |
| E2E-03 | Cursor in a one-sided `relationship` with a counterpart | happy | A `Refactor` action adds `back_populates="…"`; no diagnostic attached |
| E2E-04 | Apply the `backref` rewrite (`SQLA-W501`) | happy | Edits both `user.py` and `post.py`; both findings clear |
| E2E-05 | Apply each fixable F02 fix in turn | happy | Each applied edit clears its diagnostic on the next publish |
| E2E-06 | `check --fix` and editor fix on the same fixture | happy | Resulting source is byte-identical (parity, REQ-CA-02) |
| E2E-07 | Request actions on a fix-less finding (`SQLA-W104`) | error | No SQLAlchemy quick fix offered; server does not crash |
| E2E-08 | Fix whose counterpart/type can't resolve | error | No action offered (P4); no crash |
| E2E-09 | Several fixable diagnostics on one line | happy | One action each, in catalog order (REQ-CA-20) |
| E2E-10 | Request actions on a mid-edit file with `ERROR` nodes | error | Actions only for recovered nodes; no crash (P3) |
| E2E-11 | Apply a fix in the `non-ascii` fixture | happy | Edit lands on the right range under both negotiated encodings |
| E2E-12 | Run `check --fix` on a fixture with a Safe finding (`SQLA-W402`) | happy | The Safe fix auto-applies and is written to disk; the finding clears |
| E2E-13 | Run `check --fix` on a fixture with an Unsafe finding (`SQLA-W101`) | happy | The Unsafe fix is skipped, the file is untouched, and the finding is reported as unfixed-without-`--unsafe` |
| E2E-14 | Run `check --fix --unsafe` on the same Unsafe fixture | happy | The Unsafe fix applies; the written bytes match the editor's resolved edit (REQ-CA-02) |
| E2E-15 | Request actions, then `codeAction/resolve` the chosen one | happy | The `textDocument/codeAction` response carries no `edit`; `resolve` returns the `WorkspaceEdit` that, applied, clears the finding (REQ-CA-1B) |
| E2E-16 | Request `source.fixAll.sqlalchemy` on a file with two Safe findings and one Unsafe finding, resolve, apply | happy | Both Safe findings clear; the Unsafe finding remains; bytes match one `check --fix` pass |
| E2E-17 | Request fix-all on a file with only Unsafe findings | error | The action is not offered |

### 12.3 Acceptance criteria & Definition of Done

The §12.2 scenarios, written Given/When/Then, are this feature's acceptance criteria:

| # | Given | When | Then |
|---|---|---|---|
| AC-01 | The `missing-tablename` workspace is open and `SQLA-W101` is published | I open the code-action menu on the class and accept the fix | `__tablename__ = "users"` is inserted as the first body line and the diagnostic clears |
| AC-02 | The `back-populates-mismatch` workspace is open | I apply the `Fix back_populates` action | The string is rewritten to the resolved counterpart and the finding clears |
| AC-03 | The `backref-deprecated` workspace is open | I apply the `backref`→`back_populates` rewrite | Both the relationship file and the target-model file are edited and both findings clear |
| AC-04 | Any broken fixture with a fixable finding | I apply the editor fix and `check --fix` separately | The resulting source files are byte-identical |
| AC-05 | A finding with no registered fix is published | I open the code-action menu | No SQLAlchemy quick fix appears and the server does not crash |
| AC-06 | A fixture carries one Safe finding and one Unsafe finding | I run `check --fix` | The Safe fix is written and the Unsafe one is left untouched; rerunning with `--unsafe` writes the Unsafe fix too |
| AC-07 | A broken fixture is open and an action is offered | I select the action and the client sends `codeAction/resolve` | The initial action carried no edit; `resolve` returns the `WorkspaceEdit` and applying it clears the finding |

**Definition of Done:** every `REQ-CA-NN` has a passing test (§11.4), every acceptance scenario above passes, and the enabled non-functional concern (§13.1) is verified.

## 13. Non-Functional Requirements

### 13.1 Security & Privacy

- **Access & authorization** — none. Code actions are a read request answered from the in-memory index plus the held parse tree; applying the returned `WorkspaceEdit` is the editor's act on the user's own files, within the editor's existing trust boundary. The server never writes files itself in the LSP path.
- **Input & validation** — the inputs are a URI, a range, and the diagnostics the editor reports. The handler reads only already-extracted facts and the parse tree, runs no user code (constitution P1), and shells out to nothing. A reported diagnostic the index can't corroborate yields no edit (it never edits a guessed range).
- **Data sensitivity** — none beyond the user's own source. The proposed edits are returned to the requesting editor; nothing leaves the process, nothing is logged to stdout, and `tracing` goes to stderr/`log_file` only (constitution §13.5).
- **Baseline** — stays within the suite-wide envelope: local files only, no network, no telemetry, no secrets. When the same fixes are applied headlessly by `check --fix`, that command writes only the workspace files it is fixing, and only the Safe ones unless `--unsafe` is passed (REQ-CA-1A) — see [F14](F14-cli-linter.md).

### 13.2 Accessibility

**N/A** — this is a headless server; the editor renders the code-action menu and owns its accessibility (keyboard navigation, the lightbulb affordance, focus). The one content rule we keep (constitution §4.6) applies to our output: each action's *title* states the exact edit in words — `Add \`__tablename__ = "users"\``, `Fix back_populates to \`posts\`` — so the menu reads correctly to a screen reader without relying on an icon or color.

## 14. Open Questions & Decisions

- **Decision — naive trailing-`s` pluralization for `__tablename__`.** The generated table name uses the legacy server's simple snake_case + `s` rule, not an English pluralizer. It is predictable, keeps the edit byte-identical to `check --fix`, and the action title shows the exact result, so the user can decline the rare irregular case.
- **Decision — the proactive `back_populates` action is a `Refactor`, not a `QuickFix`.** A one-sided relationship is valid, so there is no diagnostic to attach; offering it as a refactor keeps it out of the "errors to fix" affordance while still surfacing it at the cursor.
- **Decision — `source.fixAll.sqlalchemy` is document-scoped and Safe-only** (resolves OQ-CA-1). It mirrors `check --fix`; the workspace-wide batch case stays with `check --fix` ([F14](F14-cli-linter.md)) because an editor `WorkspaceEdit` over every file is neither previewable nor safe to apply blind.
- **OQ-CA-2** — Whether the `declarative_base()`→`DeclarativeBase` fix should also migrate any mixins defined against the old base. Deferred; v1 rewrites only the base definition and leaves mixins to the user.

## 15. Cross-References

- **Depends on:** [constitution](../constitution.md) — P1 (static analysis), P4 (no edit over a guess), P5 (companion, not replacement), and the §4.6 words-not-color rule the action titles honor; [E01-architecture](../foundations/E01-architecture.md) — REQ-ARCH-15, the lazy code-action resolution and `resolveProvider = true` this feature implements; [E07-data-model](../foundations/E07-data-model.md) — the model/column/relationship facts and the index the edits resolve against; [E16-conventions](../foundations/E16-conventions.md) — the `FixKind` enum every action wears and the `Diff` advice the resolved fix's preview is rendered from; [E30-extraction-and-indexing](../foundations/E30-extraction-and-indexing.md) — the base/forward-ref/type resolution several fixes rely on; [E15-app-config](../foundations/E15-app-config.md) — the diagnostics config that gates which findings (and thus which fixes) are active; the `SQLA-H107` scaffold inserts a conventional default `naming_convention` map (read from code, not config); [E17-testing](../foundations/E17-testing.md) — the per-code fixtures and the [REQ-TST-05](../foundations/E17-testing.md#6-conventions) fix-parity rule this feature is bound to.
- **Related:** [F01-orm-correctness-diagnostics](F01-orm-correctness-diagnostics.md) — the correctness findings (`SQLA-W101`/`W201`/`W402`/`W403`/`H406`/`H407`/`W409`) these fixes resolve; [F02-best-practice-lints](F02-best-practice-lints.md) — the best-practice findings (`SQLA-H106`/`H107`/`H202`/`W203`/`H205`/`W304`/`W305`/`W413`/`W501`/`W502`/`W504`/`I505`) these fixes resolve; [F14-cli-linter](F14-cli-linter.md) — the `check --fix` front-end that shares this fix engine; [F07-rename](F07-rename.md) — the workspace rename capability, distinct from these fixed edits; [E29-e2e-testing](../foundations/E29-e2e-testing.md) — the harness and the relink→empty-publish journey that proves an applied fix clears its finding.

## 16. Changelog

- **2026-12-10** — v0.6: added REQ-CA-28, an Unsafe quick fix for `SQLA-W702` that points a forked head's `down_revision` at another head of its history. Targets are the heads whose id sorts before the file's own, so `check --fix --unsafe` can apply every head's fix at once without forming a cycle; not offered on a root or a merge migration.

- **2026-12-04** — REQ-CA-21: `source.fixAll` is offered only when its merged edit is non-empty; a finding whose code has a Safe fix that has nothing to change (no candidate) no longer yields an action that resolves to an empty edit.
- **2026-12-03** — v0.5: added §5.7: `Convert to attribute form` / `Convert to string form` refactors for `ForeignKey` (in `mapped_column`, `Column`, Core `Table`, and `ForeignKeyConstraint` refcolumns), relationship targets, and the `order_by` / `foreign_keys` / `remote_side` / `primaryjoin` / `secondaryjoin` / `secondary` kwargs (REQ-CA-25..27). String → attribute needs every name bound at runtime in the file (decision 5); never offered in migrations. Bead `sqlalchemy-lsp-4mm`.
- **2026-12-03** — REQ-CA-25..27 describe what is implemented: descriptive titles (exact formats listed), the edit sent eagerly on the list response with `data: None` (`codeAction/resolve` returns these actions unchanged), the quote character of attribute → string is the file's most common one, and expression → string covers dotted names, `STRING_SAFE_CALLS` calls, comparisons, boolean operators and `not`, under a head rule (a model class name, or a directly called safe function; a bare attribute of the owning model is qualified; import aliases and module-qualified heads are not offered). A name bound by `from M import N` or a same-file `class` counts only when it is the model's own class (REQ-CA-27).
- **2026-12-01** — Every fix except CA-04 (verified by its plan) is verified with `build_edit` at list time, including CA-03 and CA-09; CA-03 is declined when the model already has `__tablename__` (stale squiggle). `merge_fixes`, `FixGroup` and `catalog_rank` are public so `check --fix` shares the fix-all merge (REQ-CA-23). The handler also offers `refactor`-kind code actions carrying `sqlalchemy.showSchema` (scoped to the model under the range, and full) and, on migration files, `sqlalchemy.showMigrationGraph`, for editors without a command palette ([F15](F15-editor-integration.md) §5.2–5.4).

- **2026-12-01** — v0.4: added the `source.fixAll.sqlalchemy` code-action kind (REQ-CA-21..24): document-wide, Safe fixes only, merged non-overlapping, lazily resolved, byte-identical to a `check --fix` pass; resolved OQ-CA-1. Bead `sqlalchemy-lsp-njq.2`.
- **2026-12-01** — v0.4: implemented the remaining catalog fixes (REQ-CA-05, 07, 08, 10..19), attached the FixKind to every action (REQ-CA-1A: `isPreferred` for Safe, `safe` in `data`), return actions in catalog order (REQ-CA-20), and recorded implementation status per row (§5.2). Beads `sqlalchemy-lsp-d7o.5`, `d7o.6`, `d7o.7`.
- **2026-12-01** — REQ-CA-21: `initialize` lists `source.fixAll.sqlalchemy` in `codeActionProvider.codeActionKinds`; `textDocument/codeAction` requests, including those with `only: ["source.fixAll"]`, are routed to the single provider function. Bead `sqlalchemy-lsp-njq.2`.
- **2026-12-01** — REQ-CA-03 inserts using the class body block (header comments, docstrings, body indentation); REQ-CA-04 for W402 edits the counterpart relationship (possibly another file) and W403 picks a sorted, unpaired-or-pointing-back candidate; REQ-CA-06 builds its insertion from the call's argument nodes (empty call, trailing comma, multi-line layout) and only offers an unpaired or pointing-back counterpart.
- **2026-06-18** — Approved.
- **2026-06-18** — v0.3: adapted two Biome patterns. Tagged every action with a `FixKind` (the Safe / Unsafe enum owned by [E16](../foundations/E16-conventions.md)) and added the FixKind column to the catalog plus a dedicated Safe / Unsafe mapping table with rationale (REQ-CA-1A); `check --fix` now applies Safe only, `check --fix --unsafe` opts into the rest, and parity (REQ-CA-02) holds per FixKind. Added lazy code-action resolution (REQ-CA-1B): `textDocument/codeAction` returns metadata only and the `WorkspaceEdit` is built on `codeAction/resolve` (`resolveProvider = true`, [E01 REQ-ARCH-15](../foundations/E01-architecture.md#5-detailed-specification)), with the preview rendered from the E16 `Diff` advice. Reworked the Data Shapes to show the metadata→resolve two-stage response. Extended the test plan, E2E scenarios (E2E-12…E2E-15), acceptance criteria (AC-06, AC-07), and requirement coverage to cover Safe auto-apply, Unsafe skip without `--unsafe`, and resolve-produces-the-edit. Added E01 and E16 to Depends-on.
- **2026-06-18** — v0.2: the `SQLA-H107` scaffold (REQ-CA-17) now inserts a conventional default `naming_convention` map; the dropped `naming_convention` config key ([E15](../foundations/E15-app-config.md) v0.2) is no longer a source. Reworded the E15 dependency.
- **2026-06-17** — Initial draft. Ported the four legacy code actions (generate `__tablename__`, fix `back_populates`, add FK column, proactive `back_populates`) to the `SQLA-` codes, added a quick fix per fixable F01/F02 lint, mapped each fix to the diagnostic it resolves, and pinned the byte-identical parity with `check --fix` ([E17 REQ-TST-05](../foundations/E17-testing.md#6-conventions)). Added the quick-fix menu and generate-`__tablename__` before/after mockups, the decision flowchart, the data shapes for single- and two-file edits, and the testing, E2E, and non-functional sections.
