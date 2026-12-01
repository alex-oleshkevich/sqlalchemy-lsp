# F20 — Model ↔ Migration-History Consistency

> **Status:** Implemented (`src/features/model_migration.rs`)
>
> **Version:** 0.1   ·   **Last updated:** 2026-12-01
>
> **Purpose:** Two opt-in, purely static checks that compare the models against the *source text* of the migration history — a model table no migration creates (`SQLA-I705`) and a model column no migration ever creates (`SQLA-I706`) — with no database, ever.
>
> **Depends on:** [constitution](../constitution.md), [ADR-004](../decisions/ADR-004-exclude-rawsql-and-drift.md), [ADR-011](../decisions/ADR-011-default-off-migration-history-consistency.md), [E07-data-model](../foundations/E07-data-model.md), [E30-extraction-and-indexing](../foundations/E30-extraction-and-indexing.md), [F13-alembic-support](F13-alembic-support.md)   ·   **Related:** [F01-orm-correctness-diagnostics](F01-orm-correctness-diagnostics.md), [E15-app-config](../foundations/E15-app-config.md), [F17-alembic-navigation](F17-alembic-navigation.md)

> Requirement tag: **MMC**   ·   Bead: `sqlalchemy-lsp-njq.11`

---

## 1. Purpose & Scope

Teams forget `alembic revision --autogenerate`. The model gains `subtitle: Mapped[str]`, tests pass against `create_all`, and production breaks because no migration ever adds the column. The signal is already in the workspace: the model is in one file and the migration history in others. This spec reads both **as text** and reports the gap.

This spec covers:

- The two rules — `SQLA-I705` model-table-never-migrated, `SQLA-I706` model-column-never-migrated ([§5.2](#52-the-rules)).
- The static **migration schema ledger** they read ([§5.1](#51-the-migration-schema-ledger)).
- The conditions under which the rules stay silent ([§5.3](#53-silence-conditions)) and why this is not drift detection ([§5.4](#54-why-this-does-not-violate-adr-004)).
- The extraction requirement: `op.create_table` column extraction ([§5.5](#55-extraction-requirement)).

## 2. Non-Goals / Out of Scope

- **Schema-drift detection against a live database** — excluded by [ADR-004](../decisions/ADR-004-exclude-rawsql-and-drift.md). We never connect to anything; see [§5.4](#54-why-this-does-not-violate-adr-004).
- **Replaying migrations to compute the final schema** (honouring drops, renames, type changes) — would approximate a database; v1 is a presence check only (OQ-MMC-1).
- **Type, nullability, default, index, or constraint comparison** — out of scope; presence of name only.
- **Migration autogeneration** — excluded ([ADR-004](../decisions/ADR-004-exclude-rawsql-and-drift.md)). There is no code action that writes a migration (P4: an invented migration is a guess).
- **Raw-SQL parsing** — `op.execute("CREATE TABLE …")` is not parsed (ADR-004); it only *suppresses* the rules ([§5.3](#53-silence-conditions)).

## 3. Background & Rationale

[ADR-004](../decisions/ADR-004-exclude-rawsql-and-drift.md) excluded drift detection because it needs a live database: credentials, network, runtime state. The check here compares two *source files'* contents — the models and the migration scripts — using only the index that [F13](F13-alembic-support.md) already builds. It answers "does anything in the migration scripts mention creating this column?", not "does the database have this column?". Because the answer is a heuristic over text (a migration might create a column through helper code the tree cannot see), the rules are **informational and off by default** ([ADR-011](../decisions/ADR-011-default-off-migration-history-consistency.md), amending [ADR-003](../decisions/ADR-003-comprehensive-lints-defaults.md)): opt in with `diagnostics.select`.

## 4. Concepts & Definitions

- **Migration schema ledger** — per workspace, built in pass 2 from every `migration_files` entry: `created_tables: set<table>`, `known_columns: map<table, set<column>>`, `touched_tables: set<table>`, and `opaque_tables: set<table>` / `opaque_all: bool` ([§5.3](#53-silence-conditions)).
- **Created** — a table is *created* by an `op.create_table("t", …)`. A column is *created* by a `Column("c", …)` argument of that `create_table`, an `op.add_column("t", Column("c", …))` (also `batch_op.add_column`), or the **new name** of `op.alter_column("t", "old", new_column_name="c")`.
- **Touched** — any `OpCall` names the table (create, alter, add, drop, index, constraint).
- **Ever** — the ledger is *presence over the whole history*; drops and renames are **not** subtracted.

## 5. Detailed Specification

### 5.1 The migration schema ledger

**REQ-MMC-01 — A static ledger of what migrations create is built from `OpCall`s in pass 2.**

After pass 2 settles, the server folds every `MigrationFile.op_calls` into the ledger ([§4](#4-concepts--definitions)). `create_table` adds the table to `created_tables` and each extracted `Column` name to `known_columns[table]` ([§5.5](#55-extraction-requirement)); `add_column` adds its column; `alter_column` with a literal `new_column_name` adds the new name. Every named table goes into `touched_tables`. Table and column names compare exactly (case-sensitive), after normalizing a `schema=` keyword away. The ledger is derived data, rebuilt with the index ([E01 REQ-ARCH-04/05](../foundations/E01-architecture.md)); it is never persisted.

### 5.2 The rules

**REQ-MMC-02 — `SQLA-I705` model-table-never-migrated (info, default off).**

- **Triggers when** a model has a resolved `table_name` `t`, the workspace has at least one migration with an extracted `revision`, `t ∉ created_tables`, and no silence condition ([§5.3](#53-silence-conditions)) applies to `t`.
- **Message:** `` Table `{table}` is never created by any migration `` — with a Related advice listing, when `t ∈ touched_tables`, the migrations that alter it.
- **Range:** the `__tablename__` string literal; the class-name range when the table name is derived (no literal).
- **Example:** `clean-blog` plus a new `Badge` model (`__tablename__ = "badges"`) with no `create_table("badges", …)` in any migration.
- **Detectability:** heuristic over text — opt-in, never above info. No quick-fix.

**REQ-MMC-03 — `SQLA-I706` model-column-never-migrated (info, default off).**

- **Triggers when** a model column `c` on table `t` where `t ∈ created_tables` **or** `t ∈ touched_tables`, `c`'s *DB column name* `∉ known_columns[t]`, and no silence condition applies to `t`. The DB name is the `mapped_column("name")` alias or the attribute name ([F10 REQ-HINT-06](F10-inlay-hints.md)). A table that is *not touched at all* is `SQLA-I705`'s case, not this rule's, so a never-migrated table yields one finding (I705), not one per column.
- **Message:** `` Column `{table}.{column}` is never created by any migration (no create_table column or add_column) ``
- **Range:** the column's attribute-name range (`Column.name_range`).
- **Example:** `Post.subtitle: Mapped[str]` while `0002_add_posts` creates `posts` with `id`, `title`, `author_id`, and no migration adds `subtitle`.
- **Detectability:** heuristic over text — opt-in, info. No quick-fix: a correct migration needs types and defaults the tool would be guessing.

**REQ-MMC-04 — Both rules ship off by default and obey config, severity, and `# noqa`.**

The two codes are registered in `codes::REGISTRY` as off-by-default ([E15 REQ-CFG-07/14](../foundations/E15-app-config.md)); the off-by-default set becomes seven. Enable with `diagnostics.select = ["SQLA-I705", "SQLA-I706"]`, the class token `SQLA-7xx`, or the `all` preset; the `recommended` preset excludes them. Severity overrides, `ignore`, `# noqa: SQLA-I706`, and parity between LSP and `check` follow [F01 §5.5/5.6](F01-orm-correctness-diagnostics.md). Findings are emitted in pass 2 after the ledger settles, never from a partial index.

### 5.3 Silence conditions

**REQ-MMC-05 — The rules stay silent whenever the history is not fully readable.**

Per P4 an unknowable history is not a missing one. For a table `t`, neither rule fires when any of:

1. A `create_table("t", …)` has a column argument the extractor could not read — `*cols`, a variable, a list spread, or a call (`opaque_tables` gains `t`).
2. Any migration calls `op.execute(…)`, `op.bulk_insert(…)` *or* `Base.metadata.create_all(…)`/`.reflect(…)` — `create_all` makes `opaque_all = true`. For `op.execute` with a **string literal**, only tables whose name occurs as a case-insensitive whole-word substring of the literal become opaque (substring test, not SQL parsing, [ADR-004](../decisions/ADR-004-exclude-rawsql-and-drift.md)); a non-literal argument makes `opaque_all = true`.
3. A migration file failed to extract (`ERROR` nodes touching an `op.*` call) — `opaque_all` until it parses.
4. The workspace scan or pass 2 is incomplete.
5. The model is abstract, a mixin, a single-table-inheritance subclass whose columns belong to the base table's check (the base model's table is checked once), a Core `__table__` model, or has no resolved `table_name`.
6. The model's file path matches an `exclude` glob or the migration directory is excluded.

Separate histories (one Alembic environment per `version_locations` directory, [REQ-ALM-04](F13-alembic-support.md)) each hold their own ledger; a model is checked against the ledger of every environment together (a table created in *any* history counts).

### 5.4 Why this does not violate ADR-004

[ADR-004](../decisions/ADR-004-exclude-rawsql-and-drift.md) rejects *schema drift detection*: comparing models against **a live database**, which requires a connection, credentials, and runtime state, and breaks P1. These rules:

- never open a connection and read no database, no `alembic_version` table, no dump;
- compare **two kinds of source text already in the workspace** — model classes and the literal arguments of `op.*` calls;
- compute nothing about the database's actual state — a column "never created by a migration script" is a statement about *scripts*, and says nothing about whether the database has it (it may have been created by hand, by `create_all`, or by SQL the tree cannot read);
- parse no SQL (raw `op.execute` text is only substring-tested to *suppress*), generate no migrations, and need no dialect knowledge.

They are a static lint in the same class as `SQLA-H703` (unknown-migration-table, [F13](F13-alembic-support.md)), which also relates model and migration text. ADR-004's rationale — a static analyzer that never imports code or touches a socket — holds unchanged; [ADR-011](../decisions/ADR-011-default-off-migration-history-consistency.md) records the decision.

### 5.5 Extraction requirement

**REQ-MMC-06 — `op.create_table` columns and `batch_op.add_column` are extracted into `OpCall`s.**

The rules depend on extraction [E30 REQ-EXTRACT-12](../foundations/E30-extraction-and-indexing.md) and [E07](../foundations/E07-data-model.md) add: `OpCall.columns: Vec<OpColumn { name, range }>` holding, for `create_table`, the first string argument of each positional `sa.Column(...)` / `Column(...)` (resolved through the symbol table, aliases included, [REQ-EXTRACT-07](../foundations/E30-extraction-and-indexing.md)); and an `OpCall.opaque_columns: bool` set when any positional argument of `create_table` is not a recognizable `Column(...)`/constraint call (`*cols`, `Column(*args)`, a name from a variable). Constraint constructors (`PrimaryKeyConstraint`, `ForeignKeyConstraint`, `UniqueConstraint`, `Index`, `CheckConstraint`) are recognized and ignored, not opaque. `op.add_column` and `batch_op.add_column` already record one `ColumnRef` ([REQ-ALM-02](F13-alembic-support.md)). `alter_column`'s `new_column_name=` literal is recorded as `OpCall.new_column_name`. Non-literal first arguments to `Column(...)` mark the call opaque.

## 6. UI Mockups

```
  class Post(Base):
      __tablename__ = "posts"
      subtitle: Mapped[str]
      ~~~~~~~~   hint SQLA-I706: Column `posts.subtitle` is never created by any migration
```

## 7. Visualizations

```mermaid
%%{init: {'theme': 'base', 'themeVariables': {'fontSize': '14px'}}}%%
flowchart LR
    classDef n fill:#D4EDDA,stroke:#28A745,color:#155724
    classDef x fill:#FFF3CD,stroke:#FFC107,color:#333
    M["migration_files\nOpCalls"]:::n --> L["ledger:\ncreated_tables, known_columns,\ntouched, opaque"]:::n
    L --> R{"silence\ncondition?"}:::x
    R -->|no| F["SQLA-I705 / I706"]:::n
    R -->|yes| S["stay silent (P4)"]:::x
    I["table_index / models"]:::n --> R
```

| Code | Default | Severity | Slug | Reads | Range |
|---|---|---|---|---|---|
| `SQLA-I705` | **off** | info | model-table-never-migrated | model `table_name` vs `created_tables` | `__tablename__` literal |
| `SQLA-I706` | **off** | info | model-column-never-migrated | model column vs `known_columns[table]` | column attribute name |

## 8. Data Shapes

```json
{
  "code": "SQLA-I706",
  "source": "sqlalchemy-lsp",
  "severity": 3,
  "message": "Column `posts.subtitle` is never created by any migration (no create_table column or add_column)",
  "range": { "start": { "line": 11, "character": 4 }, "end": { "line": 11, "character": 12 } }
}
```

## 9. Examples & Use Cases

In `clean-blog` all four tables are created by `0001`–`0004` and every column appears in a `create_table` or `add_column`: zero findings even with both rules selected. Add `Post.subtitle` without a migration → `SQLA-I706` at `subtitle` (REQ-MMC-03). Add model `Badge` (`badges`) → one `SQLA-I705` on its `__tablename__` and no per-column findings (REQ-MMC-02/03). Add a migration `op.execute("INSERT INTO badges …")` → `badges` becomes opaque and I705 clears (REQ-MMC-05). Neither rule runs unless you opted in (REQ-MMC-04).

## 10. Edge Cases & Failure Modes

- No migration files at all → neither rule fires (no history to compare).
- Table created via `op.create_table("posts", *base_columns())` → `posts` opaque; silent.
- Column added via `batch_op.add_column(sa.Column("x", …))` inside `batch_alter_table("t")` → counts as created on `t`.
- Column created then dropped in a later migration → still "ever created"; silent (OQ-MMC-1).
- Column renamed via `alter_column(new_column_name=…)` → the new name counts; the old name is not removed.
- `mapped_column("full_name")` on attribute `full_name_attr` → DB name `full_name` is matched.
- Model on a table created by a migration under a different `schema=` → schema stripped before comparison.
- Single-table inheritance subclass columns → checked against the base table's ledger entry.
- `Base.metadata.create_all(engine)` in a migration → `opaque_all`; both rules silent.
- Half-typed migration file → treated as opaque until it parses (REQ-MMC-05.3).
- `# noqa: SQLA-I706` on the column line → suppressed; `check` honours it identically.
- Severity override to warning → code stays `SQLA-I706` ([constitution §4.2](../constitution.md)).

## 11. Testing

### 11.1 Scope & coverage

Target: **100%** — every `REQ-MMC-NN` and every §10 case ([E17](../foundations/E17-testing.md#2-coverage-policy)). Rules are tested with selection enabled; a default-config run asserts silence.

### 11.2 Test plan

| Behavior / scenario | Type | Fixtures | Verifies |
|---|---|---|---|
| Ledger: create_table columns, add_column, batch add_column, alter new_column_name; schema stripped | unit | [model-never-migrated](#113-fixtures) | REQ-MMC-01 |
| `clean-blog` with both rules selected → zero findings | integration | [clean-blog](../foundations/E17-testing.md#clean-blog) | REQ-MMC-02, REQ-MMC-03 |
| Model table with no `create_table` → `SQLA-I705` on `__tablename__`; no per-column I706 | integration | [model-never-migrated](#113-fixtures) | REQ-MMC-02 |
| Column absent from history → `SQLA-I706` on attribute; DB-name alias matched | integration | [model-never-migrated](#113-fixtures), [column-db-name](F17-alembic-navigation.md#113-fixtures) | REQ-MMC-03 |
| Default config → neither rule fires; `select`, `SQLA-7xx`, `all` enable; `recommended` excludes; noqa/ignore/severity override | integration | [model-never-migrated](#113-fixtures) | REQ-MMC-04 |
| Silence: opaque `create_table`, `op.execute` literal (table substring), non-literal execute, `create_all`, broken migration, no migrations, abstract/mixin/STI/Core models, excluded paths | integration | [opaque-history](#113-fixtures) | REQ-MMC-05 |
| Extraction: `Column` via alias, constraints ignored, `*cols` marks opaque, non-literal name opaque | unit | [opaque-history](#113-fixtures) | REQ-MMC-06 |
| LSP/`check` parity for both codes | integration | [model-never-migrated](#113-fixtures) | REQ-MMC-04 |

### 11.3 Fixtures

- **model-never-migrated** — `clean-blog` with `Post.subtitle` (no migration) and a `Badge` model (`badges`, no migration). Registered in [E17](../foundations/E17-testing.md#5-fixtures-registry) as the 7xx fixture for `SQLA-I705`/`I706`.
- **opaque-history** — `clean-blog` variants: `create_table("posts", *cols)`, `op.execute("… badges …")`, `Base.metadata.create_all(…)`, a half-typed migration.

### 11.4 Requirement coverage

| Requirement | Covered by |
|---|---|
| REQ-MMC-01 | ledger unit test |
| REQ-MMC-02 / 03 | clean-baseline, I705, I706 integration tests |
| REQ-MMC-04 | default-off / config / parity tests |
| REQ-MMC-05 | silence-condition tests |
| REQ-MMC-06 | extraction unit tests |

## 12. End-to-End Test Plan

| # | Journey | Path | Expected outcome |
|---|---|---|---|
| E2E-01 | Open `post.py` with rules off | happy | No I705/I706 |
| E2E-02 | Enable `SQLA-I706` via config, reopen | happy | Finding on `subtitle` |
| E2E-03 | Add the missing `op.add_column` migration | happy | Finding clears after relink (empty publish) |
| E2E-04 | Add `op.execute` mentioning the table | error | Table finding clears (opaque) |
| E2E-05 | `check --select SQLA-I705` on `model-never-migrated` | happy | Exit code per [F14](F14-cli-linter.md); same finding as LSP |

## 13. Non-Functional Requirements

### 13.1 Security & Privacy

- No network, no database, no execution of user code (P1, [ADR-004](../decisions/ADR-004-exclude-rawsql-and-drift.md)).
- Performance: ledger built once per pass 2, O(op calls); findings O(model columns).

## 14. Open Questions & Decisions

- **Decision — presence over history, no replay.** Subtracting drops/renames would approximate a database state; presence keeps the rule honest and cheap.
- **Decision — info severity, off by default** ([ADR-011](../decisions/ADR-011-default-off-migration-history-consistency.md)).
- **OQ-MMC-1** — Replay `drop_column`/`drop_table`/renames to also flag columns dropped by a migration but still on the model.

## 15. Cross-References

- **Depends on:** [ADR-004](../decisions/ADR-004-exclude-rawsql-and-drift.md), [ADR-011](../decisions/ADR-011-default-off-migration-history-consistency.md), [E07](../foundations/E07-data-model.md), [E30](../foundations/E30-extraction-and-indexing.md) (REQ-EXTRACT-12), [F13](F13-alembic-support.md).
- **Related:** [E15](../foundations/E15-app-config.md) (off-by-default registry), [F01](F01-orm-correctness-diagnostics.md), [F14](F14-cli-linter.md).

## 16. Changelog

- **2026-12-01** — Initial draft: `SQLA-I705`/`SQLA-I706` (off by default), migration schema ledger, silence conditions, ADR-004 rationale, `create_table` column extraction requirement. Bead `njq.11`.
- **2026-12-01** — Implemented (`njq.11`). Refinements to the text above: the ledger is built once per pass 2 (`model_migration::Ledger::build`) and shared by every model file inside `pipeline::compute_raw_diagnostics`, which both the LSP and `check` call, so there is no separate `check` call site; the `SQLA-I705` range is the whole `__tablename__` string literal including its quotes; `op.bulk_insert` and a `create_table`/`add_column` whose table name is not a literal make the history opaque (`opaque_all`); `op.rename_table("old", "new")` counts `new` as created and carries over the columns known for `old`; a `.create_all(...)`/`.reflect(...)` call anywhere in a migration, or an `ERROR`/missing node inside `upgrade()`/`downgrade()` or whose text mentions `op.`, makes the history opaque; `column_property(...)` attributes and columns inherited from another file are not table columns and are never reported; `op.execute` with an implicitly concatenated string literal counts as a literal, an f-string with interpolation does not.
- **2026-12-01** — The ledger is built only when the config enables `SQLA-I705` or `SQLA-I706` for some path (`Config::may_enable`: the base config, or the base with one `overrides` entry on top); with both off, which is the default, pass 2 skips the ledger and its reparsing entirely.
