# F17 — Alembic Navigation

> **Status:** Draft
>
> **Version:** 0.1   ·   **Last updated:** 2026-12-01
>
> **Purpose:** Navigation and hover across the Alembic revision graph and between migrations and models — definition, references, and hover on revision ids, hover on the table/column strings of `op.*` calls, and read-only `op.*` mentions in model references.
>
> **Depends on:** [constitution](../constitution.md), [E07-data-model](../foundations/E07-data-model.md), [E30-extraction-and-indexing](../foundations/E30-extraction-and-indexing.md), [F13-alembic-support](F13-alembic-support.md)   ·   **Related:** [F04-hover](F04-hover.md), [F05-go-to-definition](F05-go-to-definition.md), [F06-find-references](F06-find-references.md), [F07-rename](F07-rename.md), [F18-code-lens](F18-code-lens.md), [F19-document-links](F19-document-links.md)

> Requirement tag: **ARN**   ·   Beads: `sqlalchemy-lsp-njq.1` (revision navigation), `njq.4` (`op.*` hover), `njq.5` (`op.*` references)

---

## 1. Purpose & Scope

A migration directory is a linked list of files, and until now the server only *diagnosed* that list ([F13](F13-alembic-support.md)). You could not click from a `down_revision` to the parent file, ask "who builds on this revision?", or hover an `op.add_column("posts", …)` and see which model it touches. This spec adds those three missing navigation surfaces, plus the model-side half: a model's or column's references now include the read-only `op.*` mentions of its table.

This spec covers:

- **Revision navigation** — go-to-definition, find-references, and hover on revision id strings (`revision`, `down_revision` string/tuple/list members, `depends_on`) ([§5.1](#51-revision-string-sites)–[§5.4](#54-hover-on-a-revision-id)).
- **`op.*` hover** — a model or column card (or an explicit "no model maps this table") on the table/column strings of an `op.*` call ([§5.5](#55-hover-on-op-table-and-column-strings)).
- **`op.*` mentions in references** — find-references on a model or column also lists migration mentions, read-only ([§5.6](#56-op-mentions-in-model-and-column-references)); rename keeps skipping migrations ([§5.7](#57-rename-never-rewrites-migrations)).

## 2. Non-Goals / Out of Scope

- **The chain diagnostics** (`SQLA-W701`/`W702`) — owned by [F13](F13-alembic-support.md). This spec only *navigates* the same graph.
- **Migration → model go-to-definition** (`op.*` table/column → model) — already [REQ-DEF-06/07](F05-go-to-definition.md#55-alembic-table--column--model) / [REQ-ALM-09/10](F13-alembic-support.md#55-go-to-definition-migration--model-the-alembic-slice-of-f05).
- **Rewriting migrations on rename** — explicitly *not* done ([§5.7](#57-rename-never-rewrites-migrations), [REQ-RN-10](F07-rename.md#57-migrations-are-never-rewritten)).
- **Rendering the revision graph** — [F12 REQ-SCHEMA-09](F12-schema-visualization.md#57-the-migration-graph-command).
- **Lenses and links on these constructs** — [F18](F18-code-lens.md) (`head` / `N children` lens) and [F19](F19-document-links.md).
- **Column lists inside constraint/index ops** (`op.create_index("ix", "posts", ["title"])`) — not extracted as `ColumnRef`s in v1; see OQ-ARN-1.

## 3. Background & Rationale

Alembic's graph is defined by strings: `down_revision = "0001_init"` is a pointer in all but name. Editors give no navigation on a string literal, so users grep for the id. The server already holds `revision_index` (revision id → URI) and every `MigrationFile`'s `down_revision`, so the pointer can be followed in one lookup and reversed with one scan. Hover adds the part grep never gives: whether a revision is a head, a branch point, or a merge, and how many children it has.

The `op.*` half is the same idea pointed at the model graph. A migration names a table by string; the index maps the table to a model ([E07 REQ-DATA-10](../foundations/E07-data-model.md)). Hover answers "what is this?"; references answer "which migrations ever touched this table or column?" — the question that precedes dropping a column.

Rename is the opposite direction and deliberately asymmetric: an applied migration describes the schema *as it was*. Rewriting `op.add_column("posts", …)` because the model class was renamed would change history that databases have already run, so rename lists nothing in migrations.

## 4. Concepts & Definitions

- **Revision reference** — a string literal naming a revision: the migration's own `revision`, a `down_revision` member, or a `depends_on` member. Carries the id and the literal's content range.
- **Parent / child** — `A` is a *parent* of `B` when `A.revision ∈ B.down_revision`; `B` is a *child* of `A`. `depends_on` links are **dependents**, counted separately and never affecting head/branch status (consistent with [REQ-ALM-04](F13-alembic-support.md#52-the-alembic-diagnostics-sqla-7xx)).
- **Head / base / merge / branch point** — head: no children; base: `down_revision` is `None`; merge: `down_revision` has ≥ 2 members; branch point: ≥ 2 children. A revision can carry several roles. (Canonical *head* definition in [glossary](../glossary.md).)
- **`op.*` mention** — an `OpCall`'s `TableRef`/`ColumnRef` ([E07 REQ-DATA-09](../foundations/E07-data-model.md)), including the columns of `op.create_table` ([E30 REQ-EXTRACT-12](../foundations/E30-extraction-and-indexing.md)).

## 5. Detailed Specification

All handlers are pure functions of the workspace state, a URI, and a position ([E01 REQ-ARCH-07](../foundations/E01-architecture.md)). Every behavior here fires only in an Alembic-candidate file (P5) and returns nothing for a target that does not resolve (P4).

### 5.1 Revision string sites

**REQ-ARN-01 — Revision references are extracted with ranges from `revision`, `down_revision`, and `depends_on`.**

`MigrationFile` gains `revision_refs`-style facts ([E07 REQ-DATA-08](../foundations/E07-data-model.md), [E30 REQ-EXTRACT-12](../foundations/E30-extraction-and-indexing.md)): each member of `down_revision` and `depends_on` is recorded as `RevisionRef { id, range }` where `range` is the string *content* range (without quotes). Recognized value shapes: a string literal; a tuple or list of string literals (`("a", "b")`, `["a", "b"]`); `None` (no refs); and the annotated forms Alembic generates (`down_revision: Union[str, Sequence[str], None] = "a"`). `revision` is recorded by the existing `revision_range`. Non-literal members (a variable, an f-string) are skipped — never guessed.

### 5.2 Definition on a revision id

**REQ-ARN-02 — Definition on a `down_revision` or `depends_on` member jumps to the migration that defines that revision.**

When the cursor is inside a `RevisionRef` of a migration, the server looks the id up in `revision_index` and returns a `Location` at the target file's `revision_range` (the literal that defines it). A tuple/list member resolves independently — each parent is its own jump. A dangling id (not in `revision_index`) returns `null`; [`SQLA-W701`](F13-alembic-support.md) is the signal for that case. Definition on a migration's *own* `revision` literal returns `null` (it is the definition; use references).

### 5.3 References on a revision id

**REQ-ARN-03 — References on a revision id list every `down_revision` / `depends_on` string that names it.**

With the cursor on a migration's own `revision` literal, or on any `RevisionRef` whose id resolves, the server scans every `migration_files` entry and returns one `Location` per `RevisionRef` equal to that id — the **child migrations' `down_revision` strings** and any `depends_on` strings. Results are sorted by URI then position. When `context.includeDeclaration` is true the defining `revision` literal is included ([F06 REQ-REF-08](F06-find-references.md)). A revision no one points at (a head) returns an empty list (REQ-REF-07). Cursor on a `RevisionRef` that is dangling returns empty.

### 5.4 Hover on a revision id

**REQ-ARN-04 — Hover on a revision id renders the revision card: message, file, role, children.**

On the `revision` literal or any `RevisionRef` that resolves, hover returns a Markdown card:

- **Revision id** and **message** (`MigrationFile.message`, [E07](../foundations/E07-data-model.md)); when absent, the filename slug.
- **File** — the path relative to the workspace root.
- **Role** — a `·`-joined subset of `head`, `base`, `merge`, `branch point` (a revision matching none is a plain link in the chain and shows `—`).
- **Parents** — the ids of `down_revision` (omitted for a base).
- **Children** — `N children` (count of migrations naming it in `down_revision`), listing up to 5 ids then `+K more`; plus `N dependents` when `depends_on` links exist.

A dangling id renders no card (`null`, P4). The hover range is the literal's content range under the negotiated encoding ([E01 REQ-ARCH-10](../foundations/E01-architecture.md)).

```
┌─ revision card ───────────────────────────────────────────┐
│ **0002_add_posts** — add posts table                      │
│                                                           │
│ file      migrations/versions/0002_add_posts.py           │
│ role      branch point                                    │
│ parents   0001_init                                       │
│ children  2 — 0003a_add_tags, 0003b_add_comments          │
└───────────────────────────────────────────────────────────┘
```

### 5.5 Hover on `op.*` table and column strings

**REQ-ARN-05 — Hover on the table string of an `op.*` call renders the model card, or says no model maps the table.**

When the cursor is inside an `OpCall`'s `TableRef`, the server resolves `table_index[name] → model_index[model]`. If it resolves, the card is the [F04 model card](F04-hover.md#59-the-model-card) (REQ-HOV-10) prefixed with `` Table `posts` → model `Post` ``. If it does not, the card reads `` No indexed model maps table `postz`. `` — hover is explanatory, so unlike navigation it answers rather than returning `null`. For `create_table` the unmapped text is `` Creates table `new_table`; no indexed model maps it yet. ``

**REQ-ARN-06 — Hover on the column string of an `op.*` call renders the column card, or says the model lacks it.**

When the cursor is inside an `OpCall`'s `ColumnRef` (including a `Column("name", …)` nested in `add_column`/`create_table`, [REQ-ALM-02](F13-alembic-support.md#51-migration-extraction-consuming-e30--e07)), and the table resolves to a model that has that column, the card is the [F04 column card](F04-hover.md#52-the-column-card--the-headline-cross-referenced-hover) (REQ-HOV-02/03). When the table resolves but the column is not on the model: `` No column `x` on model `Post` (it may be new, dropped, or renamed). ``; when the table does not resolve: the REQ-ARN-05 unmapped text. A column that is physically named differently from its attribute (`mapped_column("full_name")`) matches by **DB column name** as well as attribute name ([F10 REQ-HINT-06](F10-inlay-hints.md)).

### 5.6 `op.*` mentions in model and column references

**REQ-ARN-07 — References on a model include `op.*` table mentions in migrations.**

[F06 REQ-REF-01](F06-find-references.md) dispatch is unchanged; the model-reference set ([REQ-REF-02/03/04](F06-find-references.md)) is extended with every `OpCall.table_name` whose `name` equals the model's `table_name` (class name is *not* matched — op strings are table names). Each is a `Location` on the table string. With `includeDeclaration` false they are still included (they are references, not declarations). A model without a resolved `table_name` gets none (no over-matching, P4).

**REQ-ARN-08 — References on a column include `op.*` column mentions for its table.**

The column-reference set ([REQ-REF-05](F06-find-references.md)) is extended with every `ColumnRef` of an `OpCall` whose table matches the column's model table and whose name equals the column's attribute name **or** DB column name, including nested `Column("…")` args of `add_column` and `create_table`. Only `OpCall`s whose table resolves to this model are considered, so `op.drop_column("posts", "id")` never appears under `User.id`.

**REQ-ARN-09 — `op.*` mentions are read-only locations.**

They are returned as ordinary `Location`s and carry no edit. Nothing in this section changes F07; see §5.7.

### 5.7 Rename never rewrites migrations

**REQ-ARN-10 — Rename excludes migration mentions; see [REQ-RN-10](F07-rename.md#57-migrations-are-never-rewritten).**

A migration is a record of schema history. Rewriting `op.*` strings or `revision`/`down_revision` ids would alter migrations that databases have already applied (and break `alembic_version` rows). So rename of a model or column rewrites the same set as before ([REQ-RN-03/05](F07-rename.md)) and **never** edits a file that is a migration for the sake of an `op.*` mention. The server derives the rename edit set from the rename-specific scan, not from the references handler, so REQ-ARN-07/08 cannot leak into a `WorkspaceEdit`. A file that is *both* a model module and a migration ([REQ-ALM-01](F13-alembic-support.md)) has its model constructs renamed and its `op.*` strings left alone. Renaming a revision id is not offered (`prepareRename` returns `null` on revision strings).

## 6. UI Mockups

See the revision card in [§5.4](#54-hover-on-a-revision-id). The `op.*` cards reuse the [F04](F04-hover.md) model and column cards unchanged under the prefixes in REQ-ARN-05/06.

## 7. Visualizations

```mermaid
%%{init: {'theme': 'base', 'themeVariables': {'fontSize': '14px'}}}%%
flowchart LR
    classDef n fill:#D4EDDA,stroke:#28A745,color:#155724
    classDef a fill:#CCE5FF,stroke:#4A90D9,color:#004085
    P["down_revision = '0001_init'"]:::a -->|"definition (REQ-ARN-02)"| T["0001_init.py\nrevision = '0001_init'"]:::n
    T -->|"references (REQ-ARN-03)"| P
    T -->|"hover (REQ-ARN-04)"| C["card: role, children"]:::a
```

## 8. Data Shapes

Definition and references return standard `Location`s. Hover returns `{ "contents": { "kind": "markdown", "value": "…" }, "range": … }` exactly as [F04 §8](F04-hover.md#8-data-shapes). Example references response for `0001_init`:

```json
[
  { "uri": "file:///clean-blog/migrations/versions/0002_add_posts.py",
    "range": { "start": { "line": 2, "character": 17 }, "end": { "line": 2, "character": 26 } } }
]
```

## 9. Examples & Use Cases

In `clean-blog`, open `0003a_add_tags.py` and put the cursor on `"0002_add_posts"` in `down_revision`. Definition jumps to `0002_add_posts.py`'s `revision` line (REQ-ARN-02). Hover shows `branch point`, `children 2` (REQ-ARN-04). References on that `revision` literal lists `0003a`'s and `0003b`'s `down_revision` strings (REQ-ARN-03).

You are about to drop `Post.subtitle`. References on `Post.subtitle` lists the model attribute, plus `op.add_column("posts", sa.Column("subtitle", …))` in `0007_add_subtitle.py` and the `op.drop_column("posts", "subtitle")` in `0009_…` (REQ-ARN-08). Renaming `Post.subtitle` to `Post.tagline` edits only the model file (REQ-ARN-10). Hovering `"postz"` in a typo'd migration says `No indexed model maps table 'postz'` (REQ-ARN-05).

## 10. Edge Cases & Failure Modes

- `down_revision = None` → no `RevisionRef`; hover/definition silent on `None`.
- Tuple `down_revision = ("a", "b")` → each member resolves and jumps independently; hover per member.
- Two files claiming the same `revision` → `revision_index` holds the last indexed; definition jumps there, no crash; hover shows that file (duplicate-revision diagnostics are out of scope).
- Dangling parent → definition/references/hover all `null`/empty; `SQLA-W701` still fires.
- Migration with no `revision` (half-typed) → no card, no references.
- A variable or f-string as a `down_revision` member → skipped; the other members still work.
- Revision id that equals a model table name → no cross-talk; revision refs and `op.*` refs are different fact lists.
- `op.*` call on a table with two models (single-table inheritance) → `table_index` resolves to the base model; mentions attach to the base table.
- Cursor on a string in a *non*-migration file that happens to look like a revision → nothing (P5 gate).
- Mid-scan (pass 2 pending) → a revision defined in a not-yet-indexed file returns `null`, never a phantom location (P4).
- Multi-byte filenames/messages → ranges correct under UTF-8 and UTF-16.

## 11. Testing

Integration tests over `clean-blog` plus feature-local fixtures; hover cards snapshot-tested (`insta`).

### 11.1 Scope & coverage

Target: **100% of this feature's behavior is covered** — every `REQ-ARN-NN` maps to a test; every §10 edge case has a test. See [E17 §2](../foundations/E17-testing.md#2-coverage-policy).

### 11.2 Test plan

| Behavior / scenario | Type | Fixtures | Verifies |
|---|---|---|---|
| Extraction: string, tuple, list, annotated `down_revision`; `depends_on`; `None`; non-literal skipped | unit | [fork-history](#113-fixtures) | REQ-ARN-01 |
| Definition on `down_revision` string → parent's `revision` literal | integration | [clean-blog](../foundations/E17-testing.md#clean-blog) | REQ-ARN-02 |
| Definition on each tuple member; dangling → null; own `revision` → null | integration | [fork-history](#113-fixtures), [broken-migration-chain](../foundations/E17-testing.md#broken-migration-chain) | REQ-ARN-02 |
| References on a `revision` → children's `down_revision`/`depends_on` strings; head → empty | integration | [fork-history](#113-fixtures) | REQ-ARN-03 |
| References honour `includeDeclaration` | integration | [fork-history](#113-fixtures) | REQ-ARN-03 |
| Revision card roles: head, base, merge, branch point, combos; children list truncation | integration | [fork-history](#113-fixtures) | REQ-ARN-04 |
| `op.*` table hover → model card; unmapped table text; create_table text | integration | [unknown-migration-table](../foundations/E17-testing.md#unknown-migration-table) | REQ-ARN-05 |
| `op.*` column hover → column card; table ok/column missing text; DB-name match | integration | [column-db-name](#113-fixtures) | REQ-ARN-06 |
| Model references include `op.*` table mentions; class-name-only match excluded | integration | [clean-blog](../foundations/E17-testing.md#clean-blog) | REQ-ARN-07 |
| Column references include add_column/create_table/drop_column mentions, only for the right table | integration | [column-db-name](#113-fixtures) | REQ-ARN-08 |
| `op.*` references are plain locations (no edit) | unit | [clean-blog](../foundations/E17-testing.md#clean-blog) | REQ-ARN-09 |
| Rename of model/column yields no edits in migration files; revision `prepareRename` null | integration | [clean-blog](../foundations/E17-testing.md#clean-blog) | REQ-ARN-10 |
| Non-migration file → no behavior | unit | [clean-blog](../foundations/E17-testing.md#clean-blog) | §10 P5 |
| Multi-byte ranges both encodings | integration | [non-ascii](../foundations/E17-testing.md#non-ascii) | REQ-ARN-02..06 |

### 11.3 Fixtures

- **fork-history** — `clean-blog` plus a branch (`0003a`/`0003b` both on `0002`), a merge migration `down_revision = ("0003a", "0003b")` with `depends_on = "0001_init"`, and a list-form `down_revision`. Reused by [F18](F18-code-lens.md), [F12](F12-schema-visualization.md).
- **column-db-name** — `clean-blog` where `User.full_name_attr = mapped_column("full_name")`, with migrations that `add_column("users", Column("full_name"))` and `drop_column("users", "full_name")`. Reused by [F10](F10-inlay-hints.md).

### 11.4 Requirement coverage

| Requirement | Covered by |
|---|---|
| REQ-ARN-01 | extraction shapes unit test |
| REQ-ARN-02 | definition tests (single, tuple, dangling, own) |
| REQ-ARN-03 | references tests (children, head, includeDeclaration) |
| REQ-ARN-04 | revision-card snapshot tests |
| REQ-ARN-05 / 06 | `op.*` hover tests |
| REQ-ARN-07 / 08 / 09 | model/column references tests |
| REQ-ARN-10 | rename-excludes-migrations test |

## 12. End-to-End Test Plan

### 12.1 Coverage target

100% of the user-visible scope, per [E29](../foundations/E29-e2e-testing.md#2-coverage-policy).

### 12.2 Scenarios

| # | Journey | Path | Expected outcome |
|---|---|---|---|
| E2E-01 | Definition on `down_revision` | happy | Lands on the parent's `revision` literal |
| E2E-02 | References on a branch point's `revision` | happy | Both children's `down_revision` strings |
| E2E-03 | Hover a head revision | happy | Card shows `head`, `0 children` |
| E2E-04 | Hover `op.add_column("postz", …)` | error | `No indexed model maps table` text |
| E2E-05 | Delete parent file, then definition on the child | error | `null`; `SQLA-W701` present |
| E2E-06 | Rename `Post.subtitle`; inspect `WorkspaceEdit` | happy | No migration URIs in the edit |
| E2E-07 | Edit a model in file A; references in file B refresh without reopen | happy | Fresh results (no stale data, [REQ-ARCH-05](../foundations/E01-architecture.md)) |

## 13. Non-Functional Requirements

### 13.1 Security & Privacy

- **Access & authorization** — local files only; no network (P1).
- **Input & validation** — revision strings are untrusted text; matched by exact equality, never evaluated.
- **Data sensitivity** — none beyond source paths already in the workspace.
- **Performance** — references scan is O(migrations) over cached facts; no re-parse.

## 14. Open Questions & Decisions

- **Decision — `depends_on` links never change head status.** Matches [REQ-ALM-04](F13-alembic-support.md); shown separately as dependents.
- **Decision — rename never touches migrations.** History is immutable (REQ-ARN-10).
- **OQ-ARN-1** — Extract column lists in `op.create_index` / `create_unique_constraint` as `ColumnRef`s so references on a column also find them. Deferred.

## 15. Cross-References

- **Depends on:** [E07](../foundations/E07-data-model.md) (`MigrationFile`, `OpCall`), [E30](../foundations/E30-extraction-and-indexing.md) (REQ-EXTRACT-12), [F13](F13-alembic-support.md).
- **Related:** [F04](F04-hover.md), [F05](F05-go-to-definition.md), [F06](F06-find-references.md), [F07](F07-rename.md), [F18](F18-code-lens.md), [F19](F19-document-links.md).

## 16. Changelog

- **2026-12-01** — Initial draft: revision definition/references/hover (REQ-ARN-01..04), `op.*` hover (REQ-ARN-05/06), `op.*` mentions in references (REQ-ARN-07..09), explicit rename-skips-migrations rule (REQ-ARN-10). Beads `njq.1`, `njq.4`, `njq.5`.
- **2026-12-01** — Implemented in `definition.rs`, `references.rs`, `hover.rs` (REQ-ARN-02..09); rename verified to never read migration facts (REQ-ARN-10, tests added). Refinements: (1) the revision card's `file` row shows the last two path segments (`versions/0002_add_posts.py`), not a workspace-relative path — the feature layer holds no workspace root; (2) the `children` row reads `1 child` for a single child and `N children` otherwise, listing up to 5 ids sorted by revision then `+K more`; (3) the card's message falls back to the filename slug (`0002_add_posts.py` → `add posts`) when the migration has no docstring; (4) `op.*` column mentions also include `alter_column`'s `new_column_name=` string, matched by attribute or DB name like any other column string; (5) a file that is both a model module and a migration answers migration sites first and falls through to the model dispatch elsewhere.
