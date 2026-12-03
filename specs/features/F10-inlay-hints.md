# F10 — Inlay Hints

> **Status:** Approved
>
> **Version:** 0.3   ·   **Last updated:** 2026-12-03
>
> **Purpose:** The inline hints the server renders at the end of a column or relationship line — `→ User.id` for a foreign key, `list[Comment]` or `→ User` for a relationship — and the refresh it fires after a re-index so those hints never go stale.
>
> **Depends on:** [constitution](../constitution.md), [E07-data-model](../foundations/E07-data-model.md), [E30-extraction-and-indexing](../foundations/E30-extraction-and-indexing.md)   ·   **Related:** [E01-architecture](../foundations/E01-architecture.md), [E17-testing](../foundations/E17-testing.md), [E29-e2e-testing](../foundations/E29-e2e-testing.md), [F04-hover](F04-hover.md)

> Requirement tag: **HINT**

---

## 1. Purpose & Scope

Inlay hints put the answer where your eyes already are. Reading a model, you see at the end of each mapped line where its foreign key points and what shape its relationship has — without hovering, without opening the target file. This spec defines the two hints the server renders and the rule that keeps them fresh.

This spec covers:

- The **foreign-key hint** — `→ Model.column` at the end of a column line that carries a `ForeignKey`.
- The **relationship hint** — `list[Model]` for a collection, `→ Model` for a scalar, `list[Model] (m2m)` for a many-to-many through a `secondary` table.
- Where each hint is positioned (end-of-line, after the statement) and how it's labeled.
- Firing `inlayHint/refresh` after a re-index when the client supports it, so hints re-pull without the server re-parsing.
- The **FK hint beyond model columns** — `ForeignKeyConstraint` referred columns, Core `Table` column FKs, mixin columns, migration FK strings, and `op.create_foreign_key` column lists — and the **association-proxy hint** `→ Target.attr`.
- The rule that an unresolved target produces no hint (silence over a guess).

## 2. Non-Goals / Out of Scope

- Generic Python type hints — parameter names, inferred locals, return types — are the user's Python LSP's job (constitution P5). We render only SQLAlchemy hints and never duplicate the Python LSP's.
- The hover card behind a hinted target — owned by [F04-hover](F04-hover.md).
- The two-pass pipeline, the debounce, and the generation counter that drive *when* a re-index happens — owned by [E01-architecture](../foundations/E01-architecture.md). This spec only consumes the refresh hook.
- The fact shapes the hints read — owned by [E07-data-model](../foundations/E07-data-model.md).

## 3. Background & Rationale

A model file is a list of declarations whose meaning lives elsewhere. `author_id: Mapped[int] = mapped_column(ForeignKey("users.id"))` tells you the column is an integer; it doesn't tell you, at a glance, that it points at `User.id`. `comments: Mapped[list["Comment"]] = relationship(...)` is a forward reference whose target you have to resolve in your head. Inlay hints resolve both for you and print the answer inline.

The legacy server already rendered these, but coarsely — a relationship hint read `List Comment`, not the Python-shaped `list[Comment]`, and there was no many-to-many marker. This spec refines the labels to read like the types they describe and adds the `(m2m)` marker for `secondary` relationships.

The subtle part is freshness. Inlay hints are a **pull** capability: the editor asks for the hints in a visible range, the server answers, and the editor caches them. When a cross-file fact changes — you rename `User`, a teammate's commit lands a new column — the cached `→ User.id` could become stale. The fix is the refresh request: after each re-index, the server nudges the client to re-pull, and the client re-asks against the rebuilt index ([E01 REQ-ARCH-13](../foundations/E01-architecture.md#56-protocol-conduct)).

## 4. Concepts & Definitions

These terms are canonical across the suite; the glossary owns the full definitions.

- **Inlay hint** — a small, inline annotation the editor renders within a line of code, requested for a visible range via `textDocument/inlayHint`.
- **`inlayHint/refresh`** — a server→client request asking the editor to discard cached hints and re-pull them. Advertised by the client's capabilities; fired by the server after a relink ([E01](../foundations/E01-architecture.md)).
- **Forward reference** — a model named as a string or lambda before the class exists (`Mapped[list["Comment"]]`), resolved to the indexed model. (Canonical definition in [glossary](../glossary.md).)
- **Association table / `secondary`** — the join table wiring a many-to-many; a relationship through one gets the `(m2m)` marker. (Canonical definition in [glossary](../glossary.md).)

## 5. Detailed Specification

The inlay-hint handler is a pure function: given the workspace state, a URI, and a visible range, it returns the hints for the columns and relationships that fall in that range ([E01 §5.4](../foundations/E01-architecture.md#54-feature-dispatch)). It re-parses nothing — every label is resolved from the in-memory index.

### 5.1 Which lines get a hint

Hints are produced only for the constructs we own, only when they resolve, and only inside the requested range.

**REQ-HINT-01 — Hints are produced per visible range, for resolved targets only.**

The editor requests inlay hints for a visible range, and the handler returns hints only for the columns and relationships whose declaration falls inside it — a large file never resolves hints for off-screen lines. A column produces a hint only when it carries a `ForeignKeyRef` that resolves to an indexed model; a relationship produces one only when its target model resolves. When a target can't be resolved — an FK to a table no model defines, a forward-ref the index doesn't know — **no hint is rendered** (constitution P4). We print an answer or nothing; we never print a guess.

A column's hint additionally requires that the FK's target **column** exists on the resolved model (declared or inherited); an FK to an existing table but a missing column renders no hint.

### 5.2 The foreign-key hint

A column carrying a foreign key gets a hint naming the column it points at.

**REQ-HINT-02 — A foreign-key column renders `→ Model.column` at end-of-line.**

For a column whose `ForeignKeyRef` resolves, the handler renders `→ <Model>.<column>` — the *model* name, not the raw table name, so the hint reads in the ORM's vocabulary. It resolves the target by following `table_index` then `model_index` ([E07 §5.7](../foundations/E07-data-model.md#57-the-workspace-index)): `ForeignKey("users.id")` becomes `→ User.id`. The hint's column half comes from the FK's column (`id`); its model half from the resolved model (`User`). See [§6.1](#61-inline-hints-in-a-model).

Targets are resolved with `WorkspaceState::resolve_fk_target`, so the attribute form `ForeignKey(User.id)` gets the same hint as `ForeignKey("users.id")`. The label uses the resolved model and column attribute name. Hints are returned sorted by position.

### 5.3 The relationship hint

A relationship gets a hint naming its target, shaped by its cardinality.

**REQ-HINT-03 — A relationship renders `list[Model]`, `→ Model`, or `list[Model] (m2m)`.**

The handler reads `is_list` from the relationship fact ([E07 REQ-DATA-05](../foundations/E07-data-model.md#53-the-relationship-fact)) to choose the shape:

- A **collection** (`Mapped[list["Comment"]]`, `is_list` true) renders `list[Comment]`.
- A **scalar** (`Mapped["User"]`, `is_list` false) renders `→ User`.
- A collection through a `secondary` association table renders `list[Tag] (m2m)`, the `(m2m)` marker distinguishing many-to-many from one-to-many at a glance.

The label reads like the Python type it stands for — lowercase `list[...]`, square brackets — so it sits naturally next to the `Mapped[...]` annotation it summarizes.

### 5.4 Positioning and kind

Hints sit at the end of the statement and are typed so the editor styles them as type annotations.

**REQ-HINT-04 — Hints are positioned at end-of-line with kind `Type` and a tooltip.**

Each hint's position is the end of the construct's full statement range, so it renders after the code, not inside it. The hint's kind is `Type`, which most editors render in the muted style used for inferred types. `padding_left` is set so a space separates the hint from the code. Each hint carries a tooltip giving the long form — `Foreign key to User.id`, `Relationship to Comment (collection)` — which the editor shows on hover over the hint itself. The rendered position is emitted under the negotiated position encoding ([E01 REQ-ARCH-10](../foundations/E01-architecture.md#56-protocol-conduct)).

### 5.5 Refresh after a re-index

Pulled hints can go stale when cross-file facts change, so the server nudges the client to re-pull.

**REQ-HINT-05 — The server fires `inlayHint/refresh` after a relink when the client supports it.**

Inlay hints are a pull capability: the editor caches what it pulled. When a relink (Pass 2) changes the index — a renamed model, a new or removed column, a watcher event from a teammate's commit — those cached hints can be wrong. So when the client advertised `workspace.inlayHint.refreshSupport`, the server fires `inlayHint/refresh` after each relink, and the client re-pulls the visible ranges against the rebuilt index ([E01 REQ-ARCH-13](../foundations/E01-architecture.md#56-protocol-conduct)). The server **re-parses nothing** to do this — refresh is a one-line nudge; the work happens when the client re-asks. When the client did not advertise refresh support, the server skips the request and the client refreshes on its own cadence (typically the next edit or scroll).

This is the consumer side of the architecture's refresh hook. The cross-file freshness guarantee — edit a model in file A and a hint in file B updates without reopening B — rests on it, and an [E29](../foundations/E29-e2e-testing.md) journey pins it.

### 5.6 The database-column-name hint

A Python attribute and its database column can have different names. The attribute is what you read in the class body; the column name is what appears in migrations and SQL. When they differ, a hint bridges the two.

**REQ-HINT-06 — A column whose database name differs from its attribute renders `→ db: <name>` at end-of-line.**

For a column whose explicit database name — the first positional string of `mapped_column("full_name", …)` / `Column("full_name", …)`, or the `name="full_name"` keyword — is a string literal that differs from the attribute name (exact, case-sensitive comparison), the handler emits a hint with label `→ db: full_name`, positioned at the end of the declaration line under the same rules as [REQ-HINT-04](#54-positioning-and-kind) (inside the requested range only, [REQ-HINT-01](#51-which-lines-get-a-hint)). Tooltip: `` Database column `full_name` (attribute `full_name_attr`) ``. No hint when the name is absent, equals the attribute, or is not a string literal (a variable, an f-string — P4: the name is unknowable). The hint needs no cross-file resolution, so it is produced even when the model's base or table is unresolved. A column that also carries a foreign-key hint ([REQ-HINT-02](#52-the-foreign-key-hint)) yields two hints at the same position, ordered `→ db: …` first, then `→ Model.column`; each stays an independent `InlayHint`.

### 5.7 The model hint in migrations

The same bridge, pointed the other way: in a migration, a table-name string says nothing about which class it belongs to.

**REQ-HINT-07 — In migrations, the table string of an `op.*` call renders `→ Model` immediately after the literal.**

In an Alembic-candidate file, for each `OpCall` whose `TableRef` falls inside the requested range ([REQ-HINT-01](#51-which-lines-get-a-hint)) and resolves through `table_index → model_index` ([E07 REQ-DATA-10](../foundations/E07-data-model.md)), the handler emits a hint labelled `→ Model` positioned immediately after the closing quote of the table string (not at end-of-line: one call can carry several strings, and the hint must sit beside the one it explains). Tooltip: `` Table `posts` → model `Post` (models/post.py) ``. No hint when the table does not resolve — including `op.create_table` of a table no model owns yet — or when the file is not a migration (P5). Column strings get no hint, except the FK strings of [REQ-HINT-08](#58-foreign-key-hints-beyond-model-columns) and the column lists of [REQ-HINT-09](#59-create_foreign_key-column-hints). After a relink that changes `table_index`, the refresh of [REQ-HINT-05](#55-refresh-after-a-re-index) covers these hints, since they depend on models in other files.

### 5.8 Foreign-key hints beyond model columns

The `→ Model.column` hint follows every FK reference the index records, not only a model column's.

**REQ-HINT-08 — Every resolving FK reference renders `→ Model.column`: constraint referred columns, Core table columns, mixin columns, migration FKs.**

The FK hint of [REQ-HINT-02](#52-the-foreign-key-hint), with the same label (resolved model, column *attribute* name), tooltip (`Foreign key to User.id`), resolver (`resolve_fk_target`), and the target-column rule of [REQ-HINT-01](#51-which-lines-get-a-hint), is also rendered for:

| FK reference | Source fact | Position |
|---|---|---|
| Mixin column `ForeignKey(...)` | `Mixin` attributes (`file_mixins`) | end-of-line, as REQ-HINT-04 |
| `ForeignKeyConstraint` referred column in `__table_args__` | `TableArg.referred_columns` | immediately after each referred column's reference |
| Core `Table(...)` column `ForeignKey(...)` | `FileFacts.core_tables[*].columns[*].foreign_key` | immediately after the FK reference |
| `ForeignKey(...)` in a migration `Column(...)` (`create_table`, `add_column`, batch included) and `ForeignKeyConstraint` refcolumns in `create_table` | `OpCall.foreign_keys` | immediately after the FK reference |

"Immediately after the reference" means after the closing quote of a string, or after the expression of an attribute-form FK. One call can hold several references, so each hint sits beside its own. Mixin columns also get the database-column-name hint of [REQ-HINT-06](#56-the-database-column-name-hint) under the same rules. A reference whose table resolves to no model (a Core-only table), or whose column is missing, gets no hint (P4). Migration hints follow REQ-HINT-07's gate: only in Alembic-candidate files.

### 5.9 `create_foreign_key` column hints

**REQ-HINT-09 — `op.create_foreign_key` renders `→ Model.col` after each remote column; every local-column list of a migration op renders `→ Model.attr` after a column whose attribute name differs from its database name.**

For an `op.create_foreign_key` / `batch_op.create_foreign_key` `OpCall` in a migration:

- **Remote columns** (`OpCall.remote_columns`) resolve on the model of `referent_table` by database name. Each resolving string gets `→ <Model>.<attr>` immediately after its closing quote. Tooltip: `Foreign key to User.id`.
- **Local columns** (`OpCall.column_refs`) resolve on the model of the op's table by database name (the batch table in a batch call). Every `column_refs` source gets this: `create_foreign_key` `local_cols`, the `create_index`, `create_unique_constraint` and `create_primary_key` column lists, and the constraint column strings inside `create_table`. A resolving string gets `→ <Model>.<attr>` immediately after its closing delimiter, **only** when the attribute name differs from the database name. Tooltip: `` Database column `author_ref` → attribute `Post.author_id` ``. When the names are equal the string already says it, so there is no hint.

An unresolved table or column gets no hint (P4).

### 5.10 Association-proxy hint

**REQ-HINT-10 — `association_proxy("rel", "attr")` renders `→ Target.attr` after the call.**

For each `Model.association_proxies` entry, the handler resolves `rel` as a relationship of the model (declared or inherited), the relationship's target model, and `attr` as a column or relationship of that target (declared or inherited). When all three resolve, it emits `→ <Target>.<attr>` immediately after the call's closing parenthesis. Tooltip: `` Proxy through `Post.tags` to `Tag.name` ``. Kind, padding, range filtering, and refresh follow REQ-HINT-01/04/05. If any step is unresolved, there is no hint.


## 6. UI Mockups

Inlay hints render inline, at the end of the line, in the editor's muted hint style. The mockups below use guillemets `‹ ›` to mark where a hint sits and what it reads — the guillemets are not literal characters the editor draws; they delimit the hint text for review (the editor renders the text in its own inlay styling).

### 6.1 Inline hints in a model

Shown while reading a model file. Each FK column and each relationship carries a hint after the statement.

```
class Post(Base):
    __tablename__ = "posts"
    id: Mapped[int] = mapped_column(primary_key=True)
    author_id: Mapped[int] = mapped_column(ForeignKey("users.id"))  ‹→ User.id›
    author:  Mapped["User"]       = relationship(back_populates="posts")  ‹→ User›
    comments: Mapped[list["Comment"]] = relationship(back_populates="post")  ‹list[Comment]›
    tags:    Mapped[list["Tag"]]   = relationship(secondary=post_tags)  ‹list[Tag] (m2m)›
```

States:
- **FK resolved** → `‹→ User.id›`; **FK unresolved** (target table absent) → no hint on that line (P4).
- **Scalar relationship** → `‹→ User›`; **collection** → `‹list[Comment]›`; **many-to-many** (`secondary`) → `‹list[Tag] (m2m)›`.
- **Relationship target unresolved** → no hint on that line (P4).
- **A non-FK column** (`id`, `title`) → no hint; only FK columns and relationships are annotated.

### 6.2 Hint tooltip

Shown when the cursor hovers the hint glyph itself. The editor renders the hint's long-form tooltip.

```
                                          ‹→ User.id›
                                          ╰─────────────────────────╮
                                          │ Foreign key to User.id  │
                                          ╰─────────────────────────╯
```

States: FK tooltip (`Foreign key to User.id`) · relationship tooltip (`Relationship to Comment (collection)` / `Relationship to User (scalar)`).

## 7. Visualizations

A relationship hint is chosen by cardinality. The handler reads one fact and the `secondary` slot, then picks the label shape.

```mermaid
%%{init: {'theme': 'base', 'themeVariables': {'fontSize': '14px'}}}%%
flowchart TB
    classDef src fill:#CCE5FF,stroke:#4A90D9,color:#004085
    classDef dec fill:#FFF3CD,stroke:#FFC107,color:#333
    classDef out fill:#D4EDDA,stroke:#28A745,color:#155724
    classDef none fill:#F8D7DA,stroke:#DC3545,color:#721C24

    rel["Relationship fact\n(target, is_list, secondary)"]:::src
    resolve{"target in index?"}:::dec
    listq{"is_list?"}:::dec
    m2mq{"has secondary?"}:::dec
    nohint["no hint (P4)"]:::none
    scalar["‹→ Model›"]:::out
    coll["‹list[Model]›"]:::out
    m2m["‹list[Model] (m2m)›"]:::out

    rel --> resolve
    resolve -->|"no"| nohint
    resolve -->|"yes"| listq
    listq -->|"no"| scalar
    listq -->|"yes"| m2mq
    m2mq -->|"no"| coll
    m2mq -->|"yes"| m2m
```

## 8. Data Shapes

The handler returns a list of LSP `InlayHint` objects. Positions are emitted under the negotiated encoding ([E01 REQ-ARCH-10](../foundations/E01-architecture.md#56-protocol-conduct)).

```jsonc
// one entry of the textDocument/inlayHint response
{
  "position": { "line": 3, "character": 64 },
  "label": "→ User.id",
  "kind": 1,                                  // InlayHintKind.Type
  "tooltip": "Foreign key to User.id",
  "paddingLeft": true
}
```

The refresh is a parameterless server→client request:

```jsonc
// server → client, after a relink
{ "method": "workspace/inlayHint/refresh", "params": null }
```

## 9. Examples & Use Cases

Walk the `clean-blog` cast. You open `models/post.py` and scroll to the `Post` class. The editor pulls inlay hints for the visible range, and the handler returns four: `author_id` resolves its `ForeignKey("users.id")` through `table_index → model_index` to `‹→ User.id›`; `author` is a scalar `Mapped["User"]` so it reads `‹→ User›`; `comments` is `Mapped[list["Comment"]]` so it reads `‹list[Comment]›`; and `tags` rides a `secondary=post_tags`, so it reads `‹list[Tag] (m2m)›` ([§6.1](#61-inline-hints-in-a-model)). The plain `id` and `title` columns get nothing.

Now a teammate's `git pull` renames `User` to `Account` on disk. The file watcher fires, Pass 1 re-extracts `models/user.py`, and the debounced Pass 2 rebuilds the index ([E01](../foundations/E01-architecture.md)). Because your editor advertised refresh support, the server fires `inlayHint/refresh`; your editor re-pulls and the hint on `author_id` updates to `‹→ Account.id›` — in `post.py`, a file you never touched. Had the rename instead left `author_id` pointing at a table no model defines, the hint would simply vanish (P4) rather than show a stale or guessed target.

## 10. Edge Cases & Failure Modes

- FK target table not in the index → no hint on that line (P4).
- Relationship target model not in the index → no hint on that line (P4).
- A column with no foreign key → no hint; only FK columns are annotated.
- A relationship with `secondary` but a resolvable target → `list[Model] (m2m)`; with an unresolvable target → no hint.
- A request whose range covers no models → empty hint list, no error.
- A half-typed file with `ERROR` nodes → hints for the constructs extraction recovered; the unparsed region contributes none (constitution P3).
- The client did not advertise refresh support → the server skips `inlayHint/refresh`; hints refresh on the client's own cadence (REQ-HINT-05).
- A column with `mapped_column("full_name")` on attribute `full_name_attr` → `→ db: full_name`; with `mapped_column("full_name")` on `full_name` → no db hint (REQ-HINT-06).
- A db name given as a variable or f-string → no db hint (REQ-HINT-06).
- A column with both an alias and an FK → two hints at one position, db first (REQ-HINT-06).
- `op.add_column("posts", …)` where `posts` resolves → `→ Post` right after `"posts"`; `op.add_column("postz", …)` → none; `op.create_table("badges", …)` with no model → none (REQ-HINT-07).
- Two table strings in one call (`op.create_foreign_key("fk", "posts", "users", …)`) → each resolving string gets its own hint (REQ-HINT-07).
- `op.*` text in a non-migration module → no hint (REQ-HINT-07, P5).
- Multi-byte identifiers (the `non-ascii` fixture) → the end-of-line position is correct under both negotiated encodings.
- `ForeignKeyConstraint(["author_id"], ["users.id"])` → `→ User.id` right after `"users.id"`; a Core `Table` column `ForeignKey("users.id")` → the same, after the literal; a Core-only target table → none (REQ-HINT-08).
- A mixin column `mapped_column("created", ForeignKey("users.id"))` on attribute `created_at` → `→ db: created` and `→ User.id` at its end-of-line (REQ-HINT-08).
- Migration `sa.Column("author_id", sa.ForeignKey("users.id"))` inside `op.create_table` → `→ User.id` after the literal (REQ-HINT-08).
- `op.create_foreign_key("fk", "posts", "users", ["author_ref"], ["id"])` where `Post.author_id` maps `author_ref` → `→ Post.author_id` after `"author_ref"`, `→ User.id` after `"id"`; a local column whose attribute equals its DB name → no hint (REQ-HINT-09).
- A migration column string written as a triple-quoted literal (`'''author_ref'''`, `"""user_id"""`) → its hint follows the closing triple quote, not the first delimiter character; a column string spanning lines → no hint (REQ-HINT-09).
- `tag_names = association_proxy("tags", "name")` → `→ Tag.name` after the call; `"tagz"` or a missing `name` → none (REQ-HINT-10).

## 11. Testing

Inlay hints are tested by requesting hints over a range in a fixture and asserting the exact labels, positions, and kinds — plus a refresh-fires-after-relink test. Every `REQ-HINT-NN` maps to at least one test.

### 11.1 Scope & coverage

Target: **100% of this feature's behavior is covered.** Every `REQ-HINT-NN` maps to at least one test; every hint state (§6) and edge case (§10) has a test. See the policy in [E17-testing](../foundations/E17-testing.md#2-coverage-policy).

### 11.2 Test plan

Each row is a behavior under test. Label resolution needs the cross-file index, so those are integration tests; the cardinality label-shape choice is a unit test.

| Behavior / scenario | Type | Fixtures | Verifies |
|---|---|---|---|
| Hints produced only for in-range, resolved constructs | integration | [clean-blog](../foundations/E17-testing.md#clean-blog) | REQ-HINT-01 |
| Unresolvable FK target → no hint | integration | [bad-fk](../foundations/E17-testing.md#bad-fk) | REQ-HINT-01 |
| FK column renders `→ Model.column` | integration | [clean-blog](../foundations/E17-testing.md#clean-blog) | REQ-HINT-02 |
| Collection / scalar / m2m label shapes | unit | [clean-blog](../foundations/E17-testing.md#clean-blog) | REQ-HINT-03 |
| Position at end-of-line, kind `Type`, tooltip present | unit | [clean-blog](../foundations/E17-testing.md#clean-blog) | REQ-HINT-04 |
| `inlayHint/refresh` fires after a relink (client supports it) | integration | [clean-blog](../foundations/E17-testing.md#clean-blog) | REQ-HINT-05 |
| No refresh fired when client lacks support | integration | [clean-blog](../foundations/E17-testing.md#clean-blog) | REQ-HINT-05 |
| Positions correct under UTF-8 and UTF-16 | integration | [non-ascii](../foundations/E17-testing.md#non-ascii) | REQ-HINT-04 |
| `→ db: <name>` when alias differs; none when equal, absent, or non-literal; coexists with FK hint (order) | integration | [column-db-name](F17-alembic-navigation.md#113-fixtures), [clean-blog](../foundations/E17-testing.md#clean-blog) | REQ-HINT-06 |
| `→ Model` after `op.*` table strings: resolved, unresolved, `create_table`, multiple strings per call, range filtering, non-migration file | integration | [clean-blog](../foundations/E17-testing.md#clean-blog), [unknown-migration-table](../foundations/E17-testing.md#unknown-migration-table) | REQ-HINT-07 |
| Migration hints refresh after a relink that renames a table | integration | [clean-blog](../foundations/E17-testing.md#clean-blog) | REQ-HINT-07, REQ-HINT-05 |
| FK hint on `ForeignKeyConstraint` referred columns, Core table FKs, mixin columns (+ mixin `→ db:`), migration `OpCall.foreign_keys`; Core-only / missing column → none | integration | [string-sites](F22-semantic-tokens.md#113-fixtures), [clean-blog](../foundations/E17-testing.md#clean-blog) | REQ-HINT-08 |
| `create_foreign_key` remote cols `→ Model.col`; local cols only when attribute ≠ DB name; batch form; unresolved → none | integration | [string-sites](F22-semantic-tokens.md#113-fixtures), [column-db-name](F17-alembic-navigation.md#113-fixtures) | REQ-HINT-09 |
| `association_proxy` `→ Target.attr` after the call; unresolved rel/target/attr → none | unit | [string-sites](F22-semantic-tokens.md#113-fixtures) | REQ-HINT-10 |

### 11.3 Fixtures

All fixtures are the shared ones in the [E17 registry](../foundations/E17-testing.md#5-fixtures-registry) — [clean-blog](../foundations/E17-testing.md#clean-blog) for the resolved hints and the refresh journey, [bad-fk](../foundations/E17-testing.md#bad-fk) for the no-hint-on-unresolved path, and [non-ascii](../foundations/E17-testing.md#non-ascii) for encoding positions. Inlay hints define no feature-local fixtures.

### 11.4 Requirement coverage

Every load-bearing requirement maps to a test — this table is the proof.

| Requirement | Covered by |
|---|---|
| REQ-HINT-01 | `req_hint_01_only_in_range`, `req_hint_01_unresolved_fk_no_hint` |
| REQ-HINT-02 | `req_hint_02_fk_label`, `req_hint_02_plain_column_no_hint` |
| REQ-HINT-03 | `req_hint_03_cardinality_labels`, `req_hint_03_unresolved_rel_target_no_hint` |
| REQ-HINT-04 | `req_hint_04_position_kind_tooltip`; UTF-8/UTF-16 position case — (none) |
| REQ-HINT-05 | `test_relink_sends_inlay_lens_and_diagnostic_refresh`, `test_no_progress_or_refresh_requests_without_client_support` (`tests/e2e/test_lifecycle.py`) |
| REQ-HINT-06 | `req_hint_06_db_name_hint`, `req_hint_06_no_hint_equal_or_dynamic` |
| REQ-HINT-07 | `req_hint_07_op_table_model_hint`, `req_hint_07_create_foreign_key_hints_both_tables`, `req_hint_07_unresolved_and_non_migration` |
| REQ-HINT-08 | `req_hint_08_mixin_columns_get_fk_and_db_name_hints`, `req_hint_08_table_args_foreign_key_constraint_referred_columns`, `req_hint_08_core_table_column_foreign_keys`, `req_hint_08_attribute_fk_gets_hint`, `req_hint_08_no_hint_when_target_column_missing` |
| REQ-HINT-09 | `req_hint_09_migration_fk_remote_and_renamed_column_hints`, `req_hint_09_triple_quoted_column_hint_after_delimiter` |
| REQ-HINT-10 | `req_hint_10_association_proxy_hints_resolve_through_the_relationship` |

## 12. End-to-End Test Plan

The journeys drive the built binary over stdio with `pytest-lsp`, requesting `textDocument/inlayHint` over a range and asserting the labels and positions, plus the refresh-after-re-index journey.

### 12.1 Coverage target

**100% of the feature's scope, end to end** — every hint shape on its happy path, the no-hint-on-unresolved path, and the refresh-after-relink journey. See the policy in [E29-e2e-testing](../foundations/E29-e2e-testing.md#2-coverage-policy). The shared protocol-conformance journeys ([E29 REQ-E2E-03](../foundations/E29-e2e-testing.md#5-patterns)) are inherited, not re-tested here.

### 12.2 Scenarios

Each scenario seeds a fixture from the [E17 registry](../foundations/E17-testing.md#5-fixtures-registry), waits on the open→publish signal, then requests inlay hints over the model's range.

| # | Journey | Path | Expected outcome |
|---|---|---|---|
| E2E-01 | Request hints over the `Post` class | happy | FK hint `→ User.id`; relationship hints `→ User`, `list[Comment]`, `list[Tag] (m2m)` at end-of-line |
| E2E-02 | Hover a rendered FK hint | happy | Tooltip reads `Foreign key to User.id` |
| E2E-03 | Request hints over a range with no models | happy | Empty hint list, no error |
| E2E-04 | FK whose target table no model defines | error | No hint on that line; no crash (P4) |
| E2E-05 | Relationship whose target model is absent | error | No hint on that line (P4) |
| E2E-06 | Rename `User` in file A, then re-request hints in file B | happy | After the relink, `inlayHint/refresh` fires and the re-pulled hint in B reflects the rename |
| E2E-07 | Client without refresh support; edit a model | error | Server sends no `inlayHint/refresh`; the next pull still returns correct hints |
| E2E-08 | Request hints in the `non-ascii` fixture | happy | End-of-line positions correct under both negotiated encodings |
| E2E-09 | Request hints in a file mid-edit with `ERROR` nodes | error | Hints for recovered constructs only; no crash (P3) |
| E2E-10 | Request hints over a model with `mapped_column("full_name")` on a differently named attribute | happy | `→ db: full_name` at the end of the line |
| E2E-11 | Request hints over a migration with `op.add_column("posts", …)` | happy | `→ Post` directly after `"posts"` |
| E2E-12 | `op.add_column("postz", …)` | error | No hint on that string (P4) |

### 12.3 Acceptance criteria & Definition of Done

The §12.2 scenarios, written Given/When/Then, are this feature's acceptance criteria:

| # | Given | When | Then |
|---|---|---|---|
| AC-01 | The `clean-blog` workspace is open | I request inlay hints over `Post` | I see `→ User.id`, `→ User`, `list[Comment]`, and `list[Tag] (m2m)` at the line ends |
| AC-02 | The `bad-fk` workspace is open | I request inlay hints | The broken FK line shows no hint and the server does not crash |
| AC-03 | The client advertised refresh support and `post.py` is open | A teammate's change renames `User` in `user.py` on disk | After the relink the server fires `inlayHint/refresh` and the re-pulled hint in `post.py` reflects the new name |
| AC-04 | The client did not advertise refresh support | A model is edited | The server sends no refresh request and a fresh pull still returns correct hints |

**Definition of Done:** every `REQ-HINT-NN` has a passing test (§11.4), every acceptance scenario above passes, and the enabled non-functional concern (§13.1) is verified.

## 13. Non-Functional Requirements

### 13.1 Security & Privacy

- **Access & authorization** — none. Inlay hints are a read-only pull answered from the in-memory index; the refresh is an outbound nudge with no payload. Neither crosses a trust boundary.
- **Input & validation** — the only inputs are a URI and a range the editor sends. The handler reads only already-extracted facts and runs no user code (constitution P1); it shells out to nothing.
- **Data sensitivity** — none beyond the user's own source. Hints are returned to the requesting editor; nothing leaves the process, nothing is logged to stdout, and `tracing` goes to stderr/`log_file` only (constitution §13.5).
- **Baseline** — stays within the suite-wide envelope: local files only, no network, no telemetry, no secrets.

### 13.2 Accessibility

**N/A** — this is a headless server; the editor renders the inlay hints and owns their accessibility (styling, focus, the muted-type appearance). The one content rule we keep (constitution §4.6) applies to our rendered output: the hint *text itself* carries the meaning — `→ User.id`, `list[Tag] (m2m)` — never color alone, so a hint reads correctly in any theme and to a screen reader that voices inlay text.

## 14. Open Questions & Decisions

- **Decision — hints carry a tooltip and `Type` kind.** The `Type` kind gets editors to render hints in their muted inferred-type style, and the tooltip gives the long form on demand. Both are inherited from the legacy behavior and kept.
- **OQ-HINT-1** — Whether to offer a config toggle to suppress the relationship hint when the `Mapped[list["…"]]` annotation already names the target (the FK hint adds more, the relationship hint can be redundant). Deferred; both render in v1.

## 15. Cross-References

- **Depends on:** [constitution](../constitution.md) — P1 (static analysis), P4 (no hint over a guess), P5 (companion, not replacement), and the §4.6 words-not-color content rule the hint labels honor; [E07-data-model](../foundations/E07-data-model.md) — the `ForeignKeyRef` and `Relationship` (`is_list`, `secondary`) facts the labels read; [E30-extraction-and-indexing](../foundations/E30-extraction-and-indexing.md) — the forward-ref and cardinality resolution the labels rely on.
- **Related:** [E01-architecture](../foundations/E01-architecture.md) — the refresh-after-relink hook ([REQ-ARCH-13](../foundations/E01-architecture.md#56-protocol-conduct)) this feature consumes, pure-function dispatch, and the negotiated position encoding; [E17-testing](../foundations/E17-testing.md) — the shared fixtures; [E29-e2e-testing](../foundations/E29-e2e-testing.md) — the harness and the cross-file-re-index conformance journey; [F04-hover](F04-hover.md) — the hover card behind a hinted target, sharing the same cross-file resolution.

## 16. Changelog

- **2026-12-03** — §11.4 traceability: test names corrected to match existing tests; REQ-HINT-05 cites the e2e refresh journeys in `tests/e2e/test_lifecycle.py`; the UTF-8/UTF-16 position case of REQ-HINT-04 has no test.
- **2026-12-03** — v0.3: FK hints on `ForeignKeyConstraint` referred columns, Core `Table` column FKs, mixin columns (plus their `→ db:` hint), and migration `OpCall.foreign_keys` (REQ-HINT-08). `op.create_foreign_key` column hints (REQ-HINT-09): remote columns `→ Model.col`, local columns `→ Model.attr` when the attribute differs from the DB name. Association-proxy hint `→ Target.attr` (REQ-HINT-10). All hints appear only when the target resolves. Bead `sqlalchemy-lsp-4mm`.
- **2026-12-03** — REQ-HINT-07 and REQ-HINT-09 widened to every `column_refs` source (`create_index`, `create_unique_constraint`, `create_primary_key`, `create_foreign_key` `local_cols`, `create_table` constraint columns); the local-column tooltip reads ``Database column `x` → attribute `Model.attr` ``; the association-proxy tooltip reads ``Proxy through `Model.rel` to `Target.attr` ``; a triple-quoted column string gets its hint after the closing triple quote, and a multi-line one none.
- **2026-12-01** — REQ-HINT-07: the extractor records the referent table of `op.create_foreign_key` (`referent_table`: third positional, second in a batch call, or `referent_table=`) in `OpCall.referent_table`, so both table strings can resolve to a `→ Model` hint.
- **2026-12-01** — v0.2: added the database-column-name hint `→ db: <name>` (REQ-HINT-06) and the `→ Model` hint after table strings of `op.*` calls in migrations (REQ-HINT-07). Bead `sqlalchemy-lsp-njq.9`.

- **2026-12-01** — Inlay review fixes: FK targets resolve via `resolve_fk_target` (attribute-form FKs now get hints, REQ-HINT-02); a hint is shown only when the target column exists (REQ-HINT-01); hints are sorted by position.
- **2026-06-18** — Approved.
- **2026-06-17** — Initial draft. Ported the legacy FK and relationship inlay hints, refined the labels to `→ Model.column` and Python-shaped `list[Model]` / `→ Model`, added the `(m2m)` marker for `secondary` relationships, and specified the `inlayHint/refresh`-after-relink consumer rule (cross-linking [E01](../foundations/E01-architecture.md)). Added the inline `‹ ›` mockup and the tooltip sketch, the cardinality decision diagram, the testing and E2E plans (including the refresh-after-reindex journey), and the §13.1/§13.2 non-functional sections.
