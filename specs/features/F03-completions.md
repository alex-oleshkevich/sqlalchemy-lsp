# F03 — Completions

> **Status:** Approved
>
> **Version:** 0.4   ·   **Last updated:** 2026-12-03
>
> **Purpose:** Context-aware completions that fire only inside SQLAlchemy and Alembic constructs — foreign-key strings, `relationship()`/`mapped_column()` kwargs and values, `__table_args__` column names, model-constructor keywords, Alembic op names and arguments, plus a small set of code snippets. In plain-Python positions it returns nothing.
>
> **Depends on:** [constitution](../constitution.md), [E07-data-model](../foundations/E07-data-model.md), [E30-extraction-and-indexing](../foundations/E30-extraction-and-indexing.md)   ·   **Related:** [F09-signature-help](F09-signature-help.md), [E01-architecture](../foundations/E01-architecture.md), [E17-testing](../foundations/E17-testing.md), [E29-e2e-testing](../foundations/E29-e2e-testing.md), [ADR-007](../decisions/ADR-007-companion-to-python-lsp.md)

> Requirement tag: **CMP**

---

## 1. Purpose & Scope

When you type inside `relationship(...)`, `ForeignKey("…")`, or an Alembic `op.*` call, the server offers exactly the completions that construct needs — the columns a foreign key can point at, the kwargs a relationship accepts, the cascade tokens that are legal, the migration operations Alembic exposes. Everywhere else, it stays out of the way and lets your Python language server do its job.

This spec covers:

- **Alembic op completions** — `op.` → the operation names; op arguments → table/column names from the index.
- **Foreign-key string completions** — `ForeignKey("…")` → `table.column` targets.
- **Relationship completions** — `relationship(…)` kwargs, plus values for `lazy`, `cascade`, `back_populates`, `uselist`, `secondary`, `foreign_keys`, `viewonly`.
- **`mapped_column()` kwarg completions.**
- **`__table_args__` column-name completions** — inside `Index(...)`, `UniqueConstraint(...)`, `PrimaryKeyConstraint(...)`.
- **Model-constructor keyword completions** — `User($cursor)` → the model's columns and relationships as keyword arguments (pairs with the constructor signature in [F09](F09-signature-help.md)).
- **Snippets** — file-root (`samodel`, `saimport`, `sabase`, …) and class-body (`sapk`, `sacol`, `safk`, `sarel`, `satable`, …).
- **Constraint, op-list, proxy, validator, annotation, and dotted-target strings** — `ForeignKeyConstraint` column lists, `op.create_foreign_key` / `create_index` / `create_unique_constraint` / `create_primary_key` column lists, `association_proxy("…", "…")`, `@validates("…")`, `Mapped["…"]`, and dotted `relationship("pkg.…")` module paths (§5.12).
- **The negative contract** — a plain-Python position yields no completions at all.

## 2. Non-Goals / Out of Scope

- **Ordinary Python completion** — local variables, imports, stdlib, method names on arbitrary objects — owned by the user's Python LSP (Pyright/`pylsp`/Ruff), per [P5](../constitution.md) and [ADR-007](../decisions/ADR-007-companion-to-python-lsp.md). We never shadow it.
- **The signatures and active-parameter highlighting** that accompany these call sites — owned by [F09-signature-help](F09-signature-help.md). F03 offers *what to type*; F09 shows *the shape of the call*.
- **How facts are extracted and the index is built** — owned by [E30](../foundations/E30-extraction-and-indexing.md) and [E07](../foundations/E07-data-model.md). Completions only *read* the index.
- **Raw-SQL completion inside `text()`/`execute()`** — a deliberate Non-Goal, see [ADR-004](../decisions/ADR-004-exclude-rawsql-and-drift.md).

## 3. Background & Rationale

A SQLAlchemy author types the same handful of strings over and over: a foreign-key target, a `back_populates` name, a cascade rule. Each is a value that *already exists somewhere else in the workspace* — a table name, a reverse relationship, a fixed vocabulary. The server knows all of it from the index, so it can complete these precisely where a generic Python LSP can only guess.

The discipline that makes this work is the **companion principle** ([P5](../constitution.md), [ADR-007](../decisions/ADR-007-companion-to-python-lsp.md)): we contribute completions *only* when the cursor sits inside a SQLAlchemy or Alembic construct we recognize. Anywhere else we return nothing, so the user's Python LSP owns the suggestion list uncontested. This is why every rule below is gated on a recognized call site, and why §5.9 spells out the negative case as a first-class requirement.

The behavior is ported from the legacy SQLAlchemy LSP, whose completion handler proved these triggers against real projects. We keep its trigger logic and refine the resolution to read the [E30](../foundations/E30-extraction-and-indexing.md) index (forward references, aliases, resolved bases).

## 4. Concepts & Definitions

These terms are canonical across the suite; the glossary owns the full definitions.

- **Companion LSP** — the general Python language server we run alongside; it owns generic Python completion. (Canonical definition in [glossary](../glossary.md).)
- **Enclosing call** — the innermost `call` node whose argument list contains the cursor, resolved to its dotted name (`relationship`, `sa.ForeignKey`, `op.add_column`). The base name is the last dotted segment.
- **Trigger context** — the SQLAlchemy/Alembic construct the cursor sits in, which selects the completion set. If there is no trigger context, there are no completions.
- **Completion item** — one entry in the returned list: a label, a kind (field, property, enum member, snippet…), an optional detail string, and optional snippet insert text.

## 5. Detailed Specification

The handler is a pure function of the workspace state and a position. It reads the cached source line and parse tree for the file ([E07 REQ-DATA-13](../foundations/E07-data-model.md)), classifies the cursor's trigger context, and returns the matching items — or `None`. It never re-parses and never opens a file off disk.

### 5.1 Trigger classification & the companion gate

The first job is to decide *what kind of place the cursor is in*. Only a recognized SQLAlchemy/Alembic context produces completions.

**REQ-CMP-01 — Completions fire only inside a recognized SQLAlchemy/Alembic construct.**

The handler classifies the cursor against these contexts, in order: a bare `op.` member access; an enclosing `op.*` call; an enclosing `ForeignKey`, `ForeignKeyConstraint`, `relationship`, `mapped_column`, `Index`/`UniqueConstraint`/`PrimaryKeyConstraint`, `association_proxy`, `validates` (as a decorator), or model-constructor call; a string inside a `Mapped[...]` annotation; or — when there is no enclosing call — a snippet prefix at file root or in a class body. If none of these match, the handler returns `None` and contributes nothing. This is the companion gate ([P5](../constitution.md)); §5.9 states the negative outcome as its own requirement.

**REQ-CMP-02 — The enclosing call is resolved by its base name.**

The handler finds the innermost call whose arguments contain the cursor and reduces its dotted name to the last segment: `sa.ForeignKey` → `ForeignKey`, `orm.relationship` → `relationship`. The base name selects the completion set. A call the server doesn't recognize (an arbitrary function) yields `None`, even though the cursor is technically inside a call.

### 5.2 Alembic op completions

Inside a migration, the server completes both the operation name and its arguments. This is the most-used surface in an Alembic file.

**REQ-CMP-03 — `op.` completes the Alembic operation names.**

When the text before the cursor ends in `op.` **at a word boundary**, optionally followed by a partly typed name (`op.add_`), the handler offers the Alembic operations whose names start with that partial name as method snippets. The character before `op` must be neither an identifier character nor `.`, so `loop.` and `x.op.` do not qualify. The operations are `add_column`, `drop_column`, `alter_column`, `create_table`, `drop_table`, `create_index`, `drop_index`, `create_unique_constraint`, `drop_constraint`, `create_foreign_key`, `rename_table`, `execute`, `bulk_insert`. Each carries a one-line detail and a snippet body with tab stops. A partial name that matches nothing offers nothing.

**REQ-CMP-04 — Op string arguments complete table and column names from the index.**

Inside a call whose callee is exactly `op.<name>` or `batch_op.<name>` (any other call — `sa.Column("x")`, `foo(...)` — gets nothing from this rule), when the cursor is in a string literal at the position that names a table, the handler offers the workspace table names (from `table_index`, [E07](../foundations/E07-data-model.md)). When it names a column of an already-named table — `op.drop_column("posts", "$cursor")` — it resolves that table to its model and offers that model's columns by **database name** (`Column::db_name()`), inherited columns included. The argument position is counted by top-level commas, ignoring commas inside nested parens and strings; a `table_name=` / `column_name=` (and, for `create_foreign_key`, `source_table=` / `referent_table=`) keyword selects the slot directly. Operations and their completing positions: `create_table`/`drop_table`/`rename_table` → table at arg 0; `add_column`/`drop_column`/`alter_column` → table at arg 0, column (for drop/alter) at arg 1; `create_index`/`create_unique_constraint`/`create_primary_key` → table at arg 1; `create_foreign_key` → tables at args 1 and 2. For `batch_op.drop_column`/`alter_column` the column is at arg 0 and the table is the first argument of the enclosing `with op.batch_alter_table("t")`. The column lists of `create_foreign_key`, `create_index`, `create_unique_constraint` and `create_primary_key`, and `ForeignKeyConstraint` inside `create_table`, complete per [§5.12](#512-constraint-op-list-proxy-validator-annotation-and-dotted-target-strings). Every other op (`execute`, …) and every other position (an index/constraint name) completes nothing. Outside a string, op arguments get no completions (the signature in [F09](F09-signature-help.md) guides them instead).

### 5.3 Foreign-key string completions

Inside a `ForeignKey("…")` string, the server completes the `table.column` targets that exist in the workspace.

**REQ-CMP-05 — `ForeignKey("…")` completes `table.column` targets.**

For every indexed model that has a `__tablename__`, the handler offers one item per column — declared **and inherited** from mixins/bases — labelled `table.column` with the column's **database name** (`Column::db_name()`, e.g. `users.id`, `users.email_addr` for `email = mapped_column("email_addr")`), with a detail showing the owning model, the attribute and the column's type (`User.id (int)`). The inserted text is the bare `table.column` label, not a quoted string: the completion is requested inside an already-open string literal, so adding quotes would double them. The list is filtered by the prefix already typed inside the quotes and sorted deterministically (`sortText` = label, alphabetical, duplicates dropped). A model without a resolved table name contributes nothing (there is no table to name).

### 5.4 Relationship completions

`relationship(...)` is the richest site: the server completes the kwargs themselves, and the values of the ones with a fixed or resolvable vocabulary.

**REQ-CMP-06 — Relationship kwargs complete as keyword snippets.**

When the cursor is at an argument-key position that isn't inside a string and isn't immediately after a `=`, the handler offers the relationship kwargs: `back_populates=`, `lazy=`, `uselist=`, `secondary=`, `cascade=`, `order_by=`, `foreign_keys=`, `viewonly=`. Each inserts a snippet (`back_populates="$1"`, `uselist=$1`, `foreign_keys=[$1]`). The list is filtered by the partial kwarg already typed. Right after `kw=` (optionally with a partially typed bare value) the kwarg list is never offered: `lazy=` offers the lazy vocabulary, `cascade=` the cascade tokens and `back_populates=` the target's relationship names — each inserted as a quoted string (`"selectin"`) — and any other kwarg offers nothing. The same rule applies to `mapped_column(...)`: after `default=` / `nullable=` / … nothing is offered.

**REQ-CMP-07 — `lazy=` completes the loading-strategy vocabulary.**

For `lazy=` — both at the bare `=` and inside its string — the handler offers the SQLAlchemy loader strategies, each with a one-line description: `select`, `joined`, `subquery`, `selectin`, `raise`, `raise_on_sql`, `write_only`, `dynamic`, `noload`.

**REQ-CMP-08 — `cascade=` completes tokens and common combinations.**

For `cascade=`, the handler offers the individual cascade tokens — `save-update`, `merge`, `expunge`, `delete`, `delete-orphan`, `refresh-expire`, `all` — and two ready-made combinations, `all, delete-orphan` and `save-update, merge`. Because cascade is a comma-separated list inside one string, completion inside the string filters by the token after the last comma, so a second token completes correctly.

**REQ-CMP-09 — `back_populates=` completes the reverse relationship names on the *target* model.**

This is the cross-file case. The handler finds the enclosing `relationship(...)` call through the parse tree (so multi-line calls work) and takes its target from the first positional argument (`relationship("User", …)`), else from the `Mapped[...]` annotation of the assignment the call is the value of — `Mapped["User"]`, `Mapped[List["User"]]`, `Mapped[list["User"]]`, `Mapped[Optional["User"]]`, … When the tree is too broken to find the call (unterminated source), the same annotation is read from the cursor line or the line that opened the enclosing call. It resolves the target through the index ([E30](../foundations/E30-extraction-and-indexing.md)) and offers that target model's relationship names — declared and inherited — each detailed as `Target.name`. So in `Post.author: Mapped["User"] = relationship(back_populates="$cursor")`, the list is `User`'s relationships (`posts`, `profile`, …). When the target can't be resolved, the handler stays silent ([P4](../constitution.md)).

**REQ-CMP-10 — The relationship's positional/string target completes model names.**

When the cursor is inside the positional target string — `relationship("$cursor")` — and no kwarg context applies, the handler offers the indexed model names (`User`, `Post`, `Comment`, `Tag`), filtered by prefix.

### 5.5 `mapped_column()` kwarg completions

Inside `mapped_column(...)`, the server completes the column-configuration kwargs.

**REQ-CMP-11 — `mapped_column()` completes its configuration kwargs.**

At an argument position, the handler offers `primary_key=`, `nullable=`, `unique=`, `index=`, `default=`, `server_default=`, `name=`, `type_=`, and a `ForeignKey()` snippet. Boolean kwargs insert a sensible default (`primary_key=True`); value kwargs insert a tab stop (`default=$1`). The list filters by the partial kwarg typed.

### 5.6 `__table_args__` column-name completions

Inside the constraint constructs in `__table_args__`, string positions that name a column complete from the enclosing model.

**REQ-CMP-12 — Column strings in `Index`/`UniqueConstraint`/`PrimaryKeyConstraint` complete the model's columns.**

When the cursor sits inside a **positional** string argument of one of these constructs that names a column — every positional of `UniqueConstraint`/`PrimaryKeyConstraint`, every positional after the name for `Index` (`Index("ix", "$cursor")`) — the handler finds the enclosing class, resolves it to its model, and offers that model's columns (declared and inherited) by database name, each detailed with its type, filtered by prefix and sorted. Outside such a string — at `Index`'s name argument, a `name=` keyword — these constructs get no completions.

### 5.7 Model-constructor keyword completions

Constructing a model — `User($cursor)` — completes the columns and relationships as keyword arguments. This pairs with the synthesized constructor signature in [F09](F09-signature-help.md) at the very same site.

**REQ-CMP-13 — `Model(…)` completes the model's columns and relationships as keywords.**

When the enclosing call's base name resolves to an indexed model, the handler offers one `name=` item per column (declared and inherited; detail: the column type) and one per relationship (declared and inherited; detail: `Target` or `list[Target]`). Constructor keywords are attribute names. Columns sort before relationships, each group alphabetical. The list filters by the partial keyword typed; once the cursor is past an `=` (typing a value), the handler returns nothing — value completion belongs to the Python LSP.

### 5.8 Snippets

When the cursor is *not* inside any call, the server offers a small library of SQLAlchemy snippets, scoped by whether the cursor is at file root or in a class body.

**REQ-CMP-14 — Snippets complete by prefix, scoped to root vs. class body.**

When there is no enclosing call and the current word is non-empty, the handler offers snippets filtered by that word — but only at **module or class-body statement level**: the word must be the first token on its line, and the cursor must not be inside a comment, a string, a function body or an expression (`x = sa|` offers nothing). At file root the set is import/scaffolding: `sa` (`import sqlalchemy as sa`), `saorm` (`from sqlalchemy.orm import …`), `saimport`, `sabase`, `samodel`. Inside a class body the set is member scaffolding: `satable`, `sapk`, `sacol`, `saopt`, `safk`, `sarel`, `sarelmany`, `sam2m`, `saidx`. Each is a `SNIPPET`-kind item whose body uses LSP tab stops (`${1:Model}`, `$0`). When the word matches no snippet, the result is empty — and, since there is no other context, the overall result is `None`.

### 5.9 The negative contract — plain Python yields nothing

The single most important rule: outside a recognized construct, the server contributes no completions.

**REQ-CMP-15 — A plain-Python position returns no completions.**

If the cursor is not in any context from §5.1 — an ordinary statement, a function body, an arbitrary call, a comment, a position where no snippet prefix matches — the handler returns `None`. It never returns an empty-but-present list that could suppress the Python LSP's items, and never returns SQLAlchemy items speculatively. This is the companion principle made testable; the E2E plan (§12) pins it with an explicit negative scenario.

### 5.10 Trigger characters

The server advertises a small set of completion trigger characters so the editor re-requests at the right moments.

**REQ-CMP-16 — The advertised trigger characters are `.`, `"`, `'`, `(`, and `,`.**

`.` drives `op.` member completion; `"`/`'` drive string-argument completion (FK targets, cascade tokens, `back_populates`); `(` and `,` drive kwarg and positional-argument completion. The editor also re-requests on ordinary identifier typing, which drives prefix filtering.

### 5.11 String-evaluated relationship kwargs

**REQ-CMP-17 — `secondary="…"` and the expression kwargs (`foreign_keys`, `order_by`, `remote_side`, `primaryjoin`, `secondaryjoin`) complete inside their strings.**

Inside the string value of these `relationship(...)` kwargs the handler offers: for `secondary`, every table name from `table_index` plus Core `Table(...)` names, written `schema.name` when the table has a schema (the key SQLAlchemy resolves the string against in `MetaData.tables`); for the expression kwargs, indexed model names at head positions and the model's columns after `Model.` (`foreign_keys="[Post.` → `Post`'s columns). Triggers are the existing `"`/`'`/`.` characters ([REQ-CMP-16](#510-trigger-characters)); the enclosing call is resolved by [REQ-CMP-02](#51-trigger-classification--the-companion-gate). The normative rules — tokenizing, head/after-dot/second-dot classification, Core-table sources, silence on unresolved heads — are [F21 REQ-SEK-02/03](F21-relationship-string-expressions.md#52-secondary-completion); this spec owns only the trigger registration and the items' LSP shape (`CompletionItemKind::Field` for columns, `Class` for models, `Struct` for tables).

### 5.12 Constraint, op-list, proxy, validator, annotation, and dotted-target strings

More string positions that name a column, a relationship, or a model complete from the index. Each fires only inside a string literal at the stated position and returns `None` everywhere else in the call (REQ-CMP-15). Column items use **database names** (`Column::db_name()`) where the string is read by the database, and **attribute names** where it is read by the ORM. Declared and inherited attributes are included, and lists are prefix-filtered and sorted as in REQ-CMP-05/12.

**REQ-CMP-18 — `ForeignKeyConstraint` completes its local columns and its referred columns.**

In `__table_args__`, a string in the first positional list (or `columns=`) of `ForeignKeyConstraint(...)` offers the enclosing model's columns by database name, as REQ-CMP-12. A string in the second positional list (or `refcolumns=`) offers the `table.column` targets of REQ-CMP-05. Inside `op.create_table("t", …)`, the local list offers the columns of the model mapping `t` by database name, as REQ-CMP-04, and nothing when no model maps `t`. The same holds for the column strings of `UniqueConstraint`, `PrimaryKeyConstraint` and `Index` (whose first positional is its name) written inside `op.create_table("t", …)`. The referred list offers `table.column` targets as above.

**REQ-CMP-19 — `op.create_foreign_key` completes `local_cols` from the source table and `remote_cols` from the referent table.**

A string in `local_cols` (positional 3, batch 2, or `local_cols=`) offers the columns of the source table's model by database name. The source table is positional 1 or `source_table=`, or the batch table in a batch call. A string in `remote_cols` (positional 4, batch 3, or `remote_cols=`) offers the columns of the referent table's model. The referent table is positional 2, batch 1, or `referent_table=`. If the table is not yet written or maps no model, nothing is offered. In a batch call the referent table slot (positional 1 or `referent_table=`) offers the workspace table names, as REQ-CMP-04.

**REQ-CMP-20 — `create_index`, `create_unique_constraint` and `create_primary_key` complete their column lists from the op table; `create_index` completes its table.**

A string in the column list offers the op table's model's columns by database name. The list is positional 2 (batch 1) or `columns=` for all three. The op table is positional 1 or `table_name=`, or the batch table. The `create_index` table slot (positional 1 or `table_name=`) offers the workspace table names, as REQ-CMP-04.

**REQ-CMP-21 — `association_proxy("rel", "attr")` completes the model's relationships, then the target's attributes.**

In a model class body, the first string (positional 0 or `target_collection=`) offers the model's relationship names, each detailed `Target` / `list[Target]`. The second string (positional 1 or `attr=`) offers the column and relationship attribute names of the first argument's relationship target, with columns first. If the first argument names no relationship or its target does not resolve, the second string gets nothing.

**REQ-CMP-22 — `@validates("…")` completes the model's columns and relationships.**

On a method of a model class body, every positional string of a `validates(...)` / `orm.validates(...)` decorator offers the model's column and relationship attribute names, columns first. Keyword arguments (`include_removes=`, `include_backrefs=`) get nothing.

**REQ-CMP-23 — Strings in a `Mapped[...]` annotation complete model names.**

A string inside the `Mapped[...]` annotation of a class-body assignment, directly or nested (`Mapped["…"]`, `Mapped[list["…"]]`, `Mapped[List["…"]]`, `Mapped[Optional["…"]]`), offers the indexed model names, prefix-filtered. This is the annotation counterpart of REQ-CMP-10. The syntax tree decides: the string must lie in the annotation of an assignment that is a direct statement of a class body. Strings in comments, docstrings, function locals and module-level annotations offer nothing. Only for an unterminated string the handler falls back to the line text plus indentation (the nearest less-indented line opens a class).

**REQ-CMP-24 — A dotted `relationship("pkg.…")` target completes module path segments, then the class.**

When the relationship target string (REQ-CMP-10) has a `.` before the cursor, the typed text is a module path. Each indexed model — every class in every file, so same-named classes in different files all contribute — contributes the path segments of its file relative to the workspace root (the outermost workspace folder containing the file; files outside every folder contribute nothing): directories, then the file stem, with `.py` dropped and an `__init__` stem dropped, and with a leading `src` directory dropped (src layout). Its class name follows those segments. The typed complete segments must match a contiguous run of a model's segments. The handler then offers the segment after that run, or the model's class name when the run ends at the file stem. Segments are `Module` items and classes `Class` items, deduplicated and sorted. Example: `models/user.py` with `class User`: `"models.` offers `user`, `"models.user.` offers `User`. Under a `src/app/models/user.py` layout, `"app.models.` offers `user`, while `"src.` offers nothing because the `src` segment is not a module path segment. Only the text after the last `.` is replaced.

**REQ-CMP-25 — Every item replaces exactly the text the user typed.**

Each item carries a `textEdit` from the start of the typed text to the cursor. A client that gets no `textEdit` replaces only its own word (`[A-Za-z0-9_]`) before the cursor, so a value containing `.`, `-` or `, ` would be inserted after the part already typed: `ForeignKey("tags.` + `tags.created_at` became `"tags.tags.created_at"`. Inside a string the typed text is the longest tail of the string's text that the item's filter key starts with: all of `tags.cr` for an FK target, the `na` of `Tag.na` in an expression, the `delete-or` after the comma in a cascade list. Elsewhere it is the identifier before the cursor, which a quoted value (`back_populates=` → `"posts"`) or a kwarg snippet replaces. Ranges are converted to the negotiated encoding like every other range.


## 6. UI Mockups

These sketch the completion list as the editor renders it from our items. The list itself is the editor's widget; what we control is the labels, kinds, details, and order. Each mockup shows the popover anchored under the cursor at a trigger site.

### 6.1 Foreign-key target list — inside `ForeignKey("…")`

Appears when you open the FK string and start typing; filtered by the prefix inside the quotes.

```
    author_id: Mapped[int] = mapped_column(ForeignKey("us│"))
                                                         ╰─────────────────────────────╮
                                                         │ ⛁ users.id      User.id (int)│  ◀ selected
                                                         │ ⛁ users.email   User.email…  │
                                                         │ ⛁ users.created User.created…│
                                                         ╰──────────────────────────────╯
```

States: typing (filtered to the prefix) · empty (no model has a `__tablename__` → no list, Python LSP shows).

### 6.2 Relationship kwarg list — inside `relationship(…)`

Appears at an argument position that is not inside a string and not after `=`.

```
    posts: Mapped[list["Post"]] = relationship(ba│)
                                               ╰──────────────────────────────────────╮
                                               │ ◇ back_populates=  reverse relationship│  ◀ selected
                                               │ ◇ cascade=         cascade options      │
                                               ╰─────────────────────────────────────────╯
```

States: kwarg list (above) · value list (§6.3) · empty when the prefix matches no kwarg.

### 6.3 `cascade=` value list — token vocabulary with combinations

Appears inside the `cascade="…"` string; the second token filters after the last comma.

```
    relationship(back_populates="posts", cascade="all, de│")
                                                  ╰──────────────────────────────────╮
                                                  │ ▣ delete         cascade delete    │  ◀ selected
                                                  │ ▣ delete-orphan  delete orphans     │
                                                  │ ▣ all, delete-orphan  full + orphan │
                                                  ╰──────────────────────────────────────╯
```

States: token list · combination entries (`all, delete-orphan`) shown after single tokens.

### 6.4 `back_populates=` list — reverse names on the target model

Appears inside `back_populates="…"`; the items come from the *target* model resolved across files.

```
    author: Mapped["User"] = relationship(back_populates="│")
                                                          ╰──────────────────────────╮
                                                          │ ◇ posts     User.posts     │  ◀ selected
                                                          │ ◇ profile   User.profile    │
                                                          ╰──────────────────────────────╯
```

States: resolved (list of target's relationships) · unresolved target (no list — silence, [P4](../constitution.md)).

### 6.5 Model-constructor keyword list — at `User($cursor)`

Appears when constructing an indexed model; columns first, then relationships. Pairs with the signature popover in [F09 §6.1](F09-signature-help.md).

```
    u = User(│)
            ╰──────────────────────────────╮
            │ ▤ id=          int             │  ◀ selected
            │ ▤ full_name=   str             │
            │ ▤ email=       str             │
            │ ◇ posts=       list[Post]      │
            │ ◇ profile=     Profile         │
            ╰─────────────────────────────────╯
```

States: keyword list (above) · after `=` (no list — value completion is the Python LSP's).

### 6.6 Alembic operation list — after `op.`

Appears in a migration when the text ends in `op.`.

```
    op.│
      ╰────────────────────────────────────────╮
      │ ƒ add_column     Add a column to a table │  ◀ selected
      │ ƒ create_table   Create a new table       │
      │ ƒ drop_column    Drop a column            │
      │ ƒ create_index   Create an index          │
      ╰────────────────────────────────────────────╯
```

States: full op list · op-argument list (table/column names) once inside a call's string.

### 6.7 Snippet list — file root and class body

Appears when no call encloses the cursor and the typed word prefixes a snippet. The set differs by scope.

```
  File root (no class):              Class body (inside a model):
  sam│                               sap│
  ╭────────────────────────────╮     ╭────────────────────────────────╮
  │ ⌘ samodel  Full model class │     │ ⌘ sapk   Integer primary key    │
  │ ⌘ saimport SA + ORM imports │     │ ⌘ sacol  Generic mapped column  │
  ╰────────────────────────────╯     ╰────────────────────────────────╯
```

States: root snippets · class-body snippets · no match (no list — Python LSP shows).

## 7. Visualizations

This decision tree shows how the cursor's position selects a completion set — and where every unmatched path lands on "no completions," the companion gate.

```mermaid
%%{init: {'theme': 'base', 'themeVariables': {'fontSize': '14px'}}}%%
flowchart TB
    classDef ctx fill:#CCE5FF,stroke:#4A90D9,color:#004085
    classDef out fill:#D4EDDA,stroke:#28A745,color:#155724
    classDef none fill:#F8D7DA,stroke:#DC3545,color:#721C24

    start["completion at position"]:::ctx
    op{"text ends in `op.`?"}:::ctx
    mapped{"string in a class-body
    `Mapped[…]` annotation?"}:::ctx
    callsite{"enclosing call?"}:::ctx
    base{"base name?"}:::ctx
    snip{"snippet prefix?"}:::ctx

    ops["Alembic op names"]:::out
    models["indexed model names"]:::out
    items["FK / relationship / mapped_column /
    table_args / op-arg / Model kwargs"]:::out
    snips["root or class-body snippets"]:::out
    nothing["return None
    (Python LSP owns it)"]:::none

    start --> op
    op -->|yes| ops
    op -->|no| mapped
    mapped -->|yes| models
    mapped -->|no| callsite
    callsite -->|yes| base
    base -->|recognized| items
    base -->|unrecognized| nothing
    callsite -->|no| snip
    snip -->|matches| snips
    snip -->|no match| nothing

    linkStyle 0,2,4,5,8 stroke:#4A90D9,stroke-width:2px
    linkStyle 1,3,6,9 stroke:#28A745,stroke-width:2px
    linkStyle 7,10 stroke:#DC3545,stroke-width:2px
```

## 8. Data Shapes

Completions cross the wire as the LSP `CompletionItem` array. The fields we set are the contract editors render; the shape below is illustrative of one FK item and one cascade item.

```json
[
  {
    "label": "users.id",
    "kind": 18,
    "detail": "User.id (int)",
    "insertText": "\"users.id\"",
    "insertTextFormat": 1
  },
  {
    "label": "all, delete-orphan",
    "kind": 20,
    "detail": "Full cascade with orphan deletion",
    "sortText": "100"
  }
]
```

`kind` uses the LSP `CompletionItemKind` enum (18 = Reference, 20 = EnumMember, 15 = Snippet, 5 = Field, 10 = Property). `insertTextFormat` is 1 (plain text) for literal inserts and 2 (snippet) for tab-stop bodies. `sortText` pins ordering so combinations follow single tokens and columns precede relationships.

## 9. Examples & Use Cases

Take the `clean-blog` cast. You are writing `Post` and have just typed the author relationship:

```python
# models/post.py
class Post(Base):
    __tablename__ = "posts"
    id: Mapped[int] = mapped_column(primary_key=True)
    author_id: Mapped[int] = mapped_column(ForeignKey("us"))   # ← FK string
    author: Mapped["User"] = relationship(back_populates="")   # ← back_populates
```

On the FK line, opening the string and typing `us` gives `users.id`, `users.email`, `users.created` — every column of the table whose name starts with `us`, each labelled `User.<col>` (§5.3). You pick `users.id`.

On the relationship line, with the cursor inside `back_populates=""`, the server reads the `Mapped["User"]` target, resolves `User` through the index, and offers `posts` and `profile` — `User`'s relationships, not `Post`'s (§5.9-cross-file rule, REQ-CMP-09). You pick `posts`, wiring `Post.author ↔ User.posts`.

Later, constructing one: `Post(│)` offers `id=`, `author_id=`, `title=`, `body=`, then `author=`, `comments=`, `tags=` — and the [F09](F09-signature-help.md) signature popover shows the same parameters with the active one highlighted.

Now the negative case. In a plain function in the same file:

```python
def slugify(title):
    return title.│   # ← here we return NOTHING; the Python LSP completes str methods
```

The cursor is inside no SQLAlchemy construct, so the handler returns `None` and the user's Python LSP owns the list (REQ-CMP-15).

## 10. Edge Cases & Failure Modes

- **Unparsed / `ERROR` tree around the cursor** → the handler reads what tree-sitter produced and the raw line text; if it can't find an enclosing call it falls through to the snippet/None path. It never crashes ([P3](../constitution.md)).
- **`back_populates=` whose target model isn't indexed** → no value list (silence, [P4](../constitution.md)); the Python LSP still completes nothing wrong.
- **`ForeignKey("…")` when no model has a `__tablename__`** → empty FK list → overall `None`.
- **Cursor after `=` in a model constructor** (typing a value, not a keyword) → `None`; value completion is the Python LSP's.
- **Op-argument position outside a string** → no completions (the [F09](F09-signature-help.md) signature guides instead).
- **A recognized call name that is actually a user function shadowing `relationship`** → still completes as a relationship; we resolve by base name, accepting this rare false positive over re-running type inference ([P4](../constitution.md) keeps it silent only on unresolvable input, not on shadowing).
- **Multi-line call where the cursor is on a continuation line** → argument index is counted from the line text before the cursor; nested-paren and string awareness keeps the count correct.
- Cursor inside `secondary="` / `foreign_keys="[Post.` of a relationship string → completes per F21; inside an f-string value or a lookalike `relationship` → nothing (REQ-CMP-17, P4/P5).
- `ForeignKeyConstraint(["|"], …)` offers own DB columns; `ForeignKeyConstraint([…], ["|"])` offers `table.column`; inside `op.create_table("badges", …)` with no model for `badges`, the local list offers nothing (REQ-CMP-18).
- `op.create_foreign_key("fk", "posts", "users", ["|"], …)` offers `posts` columns; the remote list offers `users` columns; `batch_op.create_foreign_key("fk", "users", ["|"], …)` uses the batch table (REQ-CMP-19).
- `op.create_index("ix", "|")` offers tables; `op.create_index("ix", "posts", ["|"])` offers `posts` columns (REQ-CMP-20).
- `association_proxy("tags", "|")` offers `Tag`'s attributes; with `"tagz"` it offers nothing (REQ-CMP-21).
- `@validates("|")` outside a model class → nothing (REQ-CMP-22).
- `relationship("models.user.|")` → `User`; `relationship("nomatch.|")` → nothing (REQ-CMP-24).

## 11. Testing

Completions are tested as a pure function — given a fixture workspace and a cursor position, assert the exact item set, labels, kinds, and order — plus E2E over the protocol.

### 11.1 Scope & coverage

Target: **100% of this feature's behavior is covered.** Every `REQ-CMP-NN` maps to at least one test; every popover state (§6) and edge case (§10) has a test, including the negative companion-gate case. See the policy in [E17-testing](../foundations/E17-testing.md#2-coverage-policy).

### 11.2 Test plan

Each row is a behavior under test. Shared fixtures link to the registry in [E17](../foundations/E17-testing.md#5-fixtures-registry).

| Behavior / scenario | Type | Fixtures | Verifies |
|---|---|---|---|
| Trigger classification routes each context correctly | unit | [clean-blog](../foundations/E17-testing.md#5-fixtures-registry) | REQ-CMP-01, REQ-CMP-02 |
| `op.` → operation names with snippet bodies | unit | [clean-blog](../foundations/E17-testing.md#5-fixtures-registry) | REQ-CMP-03 |
| Op string args → table/column names by position | unit | [clean-blog](../foundations/E17-testing.md#5-fixtures-registry) | REQ-CMP-04 |
| `ForeignKey("…")` → `table.column`, prefix-filtered | unit | [clean-blog](../foundations/E17-testing.md#5-fixtures-registry) | REQ-CMP-05 |
| relationship kwargs offered, prefix-filtered | unit | [clean-blog](../foundations/E17-testing.md#5-fixtures-registry) | REQ-CMP-06 |
| `lazy=` → loader vocabulary | unit | [clean-blog](../foundations/E17-testing.md#5-fixtures-registry) | REQ-CMP-07 |
| `cascade=` → tokens + combinations; second token filters | unit | [clean-blog](../foundations/E17-testing.md#5-fixtures-registry) | REQ-CMP-08 |
| `back_populates=` → target model's relationships (cross-file) | unit | [clean-blog](../foundations/E17-testing.md#5-fixtures-registry) | REQ-CMP-09 |
| relationship positional string → model names | unit | [clean-blog](../foundations/E17-testing.md#5-fixtures-registry) | REQ-CMP-10 |
| `mapped_column()` kwargs offered | unit | [clean-blog](../foundations/E17-testing.md#5-fixtures-registry) | REQ-CMP-11 |
| `__table_args__` constraint strings → model columns | unit | [clean-blog](../foundations/E17-testing.md#5-fixtures-registry) | REQ-CMP-12 |
| `User(…)` → column + relationship keywords; after `=` empty | unit | [clean-blog](../foundations/E17-testing.md#5-fixtures-registry) | REQ-CMP-13 |
| Snippets: root set vs class-body set, prefix-filtered | unit | [clean-blog](../foundations/E17-testing.md#5-fixtures-registry) | REQ-CMP-14 |
| Plain-Python position → `None` (no items) | unit | [clean-blog](../foundations/E17-testing.md#5-fixtures-registry) | REQ-CMP-15 |
| Unrecognized enclosing call → `None` | unit | [clean-blog](../foundations/E17-testing.md#5-fixtures-registry) | REQ-CMP-02, REQ-CMP-15 |
| Trigger characters advertised at `initialize` | integration | [clean-blog](../foundations/E17-testing.md#5-fixtures-registry) | REQ-CMP-16 |
| Unparsed tree near cursor → no crash, graceful fallthrough | unit | [clean-blog](../foundations/E17-testing.md#5-fixtures-registry) | REQ-CMP-01, REQ-CMP-15 |
| `secondary="` completes model and Core tables; `foreign_keys="[` model names; `Post.` columns; second dot none | integration | [string-kwargs](F21-relationship-string-expressions.md#113-fixtures) | REQ-CMP-17 |
| `ForeignKeyConstraint` local list → own DB columns; refcolumns → `table.column`; inside `op.create_table` | unit | [string-sites](F22-semantic-tokens.md#113-fixtures) | REQ-CMP-18 |
| `create_foreign_key` local/remote lists, batch and kwarg forms; unresolved table → nothing | unit | [string-sites](F22-semantic-tokens.md#113-fixtures) | REQ-CMP-19 |
| `create_index` / `create_unique_constraint` / `create_primary_key` column lists; `create_index` table slot | unit | [string-sites](F22-semantic-tokens.md#113-fixtures) | REQ-CMP-20 |
| `association_proxy` rel → relationships; attr → target attributes; unresolved rel → nothing | unit | [string-sites](F22-semantic-tokens.md#113-fixtures) | REQ-CMP-21 |
| `@validates("…")` → columns + relationships; kwargs → nothing | unit | [string-sites](F22-semantic-tokens.md#113-fixtures) | REQ-CMP-22 |
| `Mapped["…"]` and nested annotation strings → model names | unit | [clean-blog](../foundations/E17-testing.md#5-fixtures-registry) | REQ-CMP-23 |
| Dotted relationship target: path segments, then class; `src/` layout; no match → nothing | unit | [clean-blog](../foundations/E17-testing.md#5-fixtures-registry) | REQ-CMP-24 |
| Accepting an item yields the intended line: dotted, hyphenated and comma-separated values, quoted values, snippets, non-ASCII before the cursor, both encodings | unit, E2E | inline | REQ-CMP-25 |

### 11.3 Fixtures

Reusable fixtures live in [E17-testing](../foundations/E17-testing.md#5-fixtures-registry) — linked above. This feature reuses the baseline `clean-blog` workspace for every case; it adds no broken-variant fixtures, since completion has no findings of its own. Cursor positions are expressed as test-local constants over the `clean-blog` files.

### 11.4 Requirement coverage

Every load-bearing requirement maps to a test — this table is the proof.

| Requirement | Covered by |
|---|---|
| REQ-CMP-01 | Trigger classification; unparsed-tree fallthrough |
| REQ-CMP-02 | Trigger classification; unrecognized-call → None |
| REQ-CMP-03 | `op.` operation names |
| REQ-CMP-04 | Op string args → table/column |
| REQ-CMP-05 | FK `table.column` completion |
| REQ-CMP-06 | relationship kwargs |
| REQ-CMP-07 | `lazy=` vocabulary |
| REQ-CMP-08 | `cascade=` tokens + combinations |
| REQ-CMP-09 | `back_populates=` cross-file target relationships |
| REQ-CMP-10 | relationship positional string → models |
| REQ-CMP-11 | `mapped_column()` kwargs |
| REQ-CMP-12 | `__table_args__` constraint column strings |
| REQ-CMP-13 | model-constructor keywords |
| REQ-CMP-14 | root vs class-body snippets |
| REQ-CMP-15 | plain-Python → None; unrecognized call → None |
| REQ-CMP-16 | trigger characters advertised |
| REQ-CMP-17 | `req_cmp_17_string_kwarg_completions` (cases owned by [F21](F21-relationship-string-expressions.md) REQ-SEK-02/03) |
| REQ-CMP-18 | `req_cmp_18_fk_constraint_lists`; `req_cmp_18_fk_constraint_inside_create_table`; `req_cmp_18_create_table_constraint_columns` |
| REQ-CMP-19 | `req_cmp_19_create_foreign_key_columns`; `req_cmp_19_batch_referent_table_names`; `req_cmp_19_crlf_source_counts_arguments` |
| REQ-CMP-20 | `req_cmp_20_index_constraint_columns` |
| REQ-CMP-21 | `req_cmp_21_association_proxy`; `req_cmp_21_association_proxy_ignores_methods` |
| REQ-CMP-22 | `req_cmp_22_validates`; `req_cmp_22_validates_ignores_nested_functions` |
| REQ-CMP-23 | `req_cmp_23_mapped_annotation_strings`; `req_cmp_23_mapped_annotation_strings_only_in_class_body_code` |
| REQ-CMP-24 | `req_cmp_24_dotted_relationship_target`; `req_cmp_24_dotted_target_keeps_same_named_classes`; `req_cmp_24_dotted_target_uses_outermost_root`; E2E `test_dotted_relationship_target_completes_module_path` |
| REQ-CMP-25 | `req_cmp_25_accepting_an_item_replaces_exactly_the_typed_text`; E2E `test_req_cmp_25_*` in `tests/e2e/test_completion_apply.py` |

## 12. End-to-End Test Plan

The E2E suite drives the built binary over stdio with `pytest-lsp`, requesting completion at fixed positions in the `clean-blog` workspace and asserting the returned items — including the negative plain-Python case.

### 12.1 Coverage target

**100% of the feature's scope, end to end** — every trigger context produces its expected items, and the plain-Python position produces none. See the policy in [E29-e2e-testing](../foundations/E29-e2e-testing.md#2-coverage-policy).

### 12.2 Scenarios

| # | Journey | Path | Expected outcome |
|---|---|---|---|
| E2E-01 | Completion in `ForeignKey("us")` | happy | Items include `users.id`, labelled `User.id (int)`, inserting `"users.id"` |
| E2E-02 | Completion at relationship arg position | happy | Items include `back_populates=`, `cascade=`, `lazy=` |
| E2E-03 | Completion in `cascade="all, "` | happy | Items include `delete-orphan` and `all, delete-orphan` |
| E2E-04 | Completion in `back_populates=""` on `Post.author` | happy | Items are `User`'s relationships (`posts`, `profile`), not `Post`'s |
| E2E-05 | Completion in `mapped_column(` | happy | Items include `primary_key=`, `nullable=`, `unique=` |
| E2E-06 | Completion in `Index("…")` in `__table_args__` | happy | Items are the model's column names |
| E2E-07 | Completion at `User(` constructor | happy | Items include `id=`, `full_name=`, `posts=` |
| E2E-08 | Completion after `op.` in a migration | happy | Items include `add_column`, `create_table` |
| E2E-09 | Completion in `op.drop_column("posts", "")` | happy | Items are `posts` columns |
| E2E-10 | Snippet `samodel` at file root | happy | One `SNIPPET`-kind item `samodel` with a tab-stop body |
| E2E-11 | **Completion in a plain-Python expression** (`return title.`) | error/negative | Server returns no SQLAlchemy items (null or empty), Python LSP unaffected |
| E2E-12 | Completion inside an arbitrary user call `foo(` | error/negative | Server returns nothing |
| E2E-13 | `initialize` advertises completion trigger characters | happy | `triggerCharacters` includes `.`, `"`, `'`, `(`, `,` |
| E2E-14 | Completion request in a file with a syntax error near cursor | error | No crash; server returns nothing or the matching context's items |
| E2E-15 | Completion in `relationship("models.")` | happy | Items are the module segments below the workspace root (`user`, `post`, …); the absolute temp-dir path never appears (REQ-CMP-24) |

### 12.3 Acceptance criteria & Definition of Done

The §12.2 scenarios, written Given/When/Then, are this feature's acceptance criteria:

| # | Given | When | Then |
|---|---|---|---|
| AC-01 | The `clean-blog` workspace is indexed | I request completion inside `ForeignKey("us")` | I get `users.id` and the other `us…` targets |
| AC-02 | `Post.author` is annotated `Mapped["User"]` | I request completion in its `back_populates=""` | I get `User`'s relationship names, resolved across files |
| AC-03 | I am editing `User($cursor)` | I request completion | I get the model's columns and relationships as `name=` keywords |
| AC-04 | The cursor is in an ordinary Python expression | I request completion | The server contributes no items, leaving the Python LSP in charge |

**Definition of Done:** every `REQ-CMP-NN` has a passing test (§11.4), every acceptance scenario above passes, CLI/server parity is N/A (completions are an editor-only surface), and every enabled non-functional concern (§13) is verified.

## 13. Non-Functional Requirements

### 13.1 Security & Privacy

- **Access & authorization** — none; completions read only the in-memory index built from local workspace files. No trust boundary is crossed.
- **Input & validation** — the only input is a source position and the cached tree/source; both are already-parsed local data. The handler tolerates `ERROR` nodes and out-of-range columns without crashing ([P3](../constitution.md)).
- **Data sensitivity** — none; labels and details are derived from the user's own source (model/column names, types). Nothing is transmitted, persisted, or logged beyond the inherited `tracing` envelope (stderr/`log_file`, never stdout).
- **Baseline** — within the suite-wide posture (constitution §13.1 inheritance): reads only local files, executes no user code ([P1](../constitution.md)), opens no network connection, sends no telemetry. Completions never shell out and never read a file off disk on the request path.

### 13.2 Accessibility

**N/A** — the editor renders the completion list; the server emits only text (labels, details, kinds). The one inherited content rule applies: item *kind* and *detail* convey meaning in words, never by color alone. See constitution §4.6.

## 16. Cross-References

- **Depends on:** [constitution](../constitution.md) — P4 (silence on unresolvable input), P5 (companion principle, the gate every rule rests on); [E07-data-model](../foundations/E07-data-model.md) — the index (`table_index`, `model_index`, `Model`/`Column`/`Relationship`) every completion reads; [E30-extraction-and-indexing](../foundations/E30-extraction-and-indexing.md) — forward-reference/alias/base resolution that makes `back_populates` and FK targets resolvable.
- **Related:** [F09-signature-help](F09-signature-help.md) — the signatures that accompany these call sites, sharing the model-constructor site; [E01-architecture](../foundations/E01-architecture.md) — the pure-function dispatch and cached source/tree this handler reads; [E17-testing](../foundations/E17-testing.md) — the `clean-blog` fixture and coverage policy; [E29-e2e-testing](../foundations/E29-e2e-testing.md) — the stdio harness and protocol-conformance journeys; [ADR-007](../decisions/ADR-007-companion-to-python-lsp.md) — the companion decision the negative contract enforces; [ADR-004](../decisions/ADR-004-exclude-rawsql-and-drift.md) — raw-SQL completion is excluded.

## 17. Changelog

- **2026-12-03** — REQ-CMP-24: a leading `src` segment is dropped from dotted relationship module paths (src layout), so `"src.` offers nothing and `"app.` offers `models`. Bead `sqlalchemy-lsp-4mm`.
- **2026-12-03** — v0.4: added §5.12 (REQ-CMP-18..24). It covers `ForeignKeyConstraint` local and referred lists (in `__table_args__` and `op.create_table`), `op.create_foreign_key` `local_cols` / `remote_cols`, `create_index` / `create_unique_constraint` / `create_primary_key` column lists and the `create_index` table slot, `association_proxy`, `@validates`, `Mapped["…"]` annotation strings, and dotted `relationship("pkg.…")` module paths. REQ-CMP-01 and REQ-CMP-04 now list the new contexts. Bead `sqlalchemy-lsp-4mm`.
- **2026-12-01** — REQ-CMP-05: FK items insert the bare `table.column` text (the cursor is inside an open quote), matching the code.
- **2026-12-01** — v0.3: added §5.11 / REQ-CMP-17 — completion inside string-evaluated relationship kwargs (`secondary`, `foreign_keys`, `order_by`, `remote_side`, `primaryjoin`, `secondaryjoin`), normative rules in [F21](F21-relationship-string-expressions.md). Bead `njq.3`.
- **2026-12-01** — Fixes from review: `op.` requires a word boundary (`loop.` no longer offers ops); op string completion is limited to `op.*`/`batch_op.*` calls at their table/column positions and offers database names incl. inherited columns; after `kw=` the kwarg list is replaced by that kwarg's quoted value vocabulary (or nothing); `Index("ix", "|")`/`UniqueConstraint("|")`/`PrimaryKeyConstraint("|")` complete columns (off-by-one fixed); `back_populates` resolves its target through the tree (multi-line, `List`/`list`/`Optional` wrappers, positional target); snippets only at module/class-body statement level, plus the `sa` and `saorm` snippets; FK/constructor/table-args/op lists use database names or attribute names consistently, include inherited attributes, and are sorted deterministically.
- **2026-06-18** — Approved.
- **2026-06-17** — Initial draft. Specified the context-aware completion sets (Alembic ops + args, FK strings, relationship kwargs/values, `mapped_column` kwargs, `__table_args__` columns, model-constructor keywords) and the file-root/class-body snippets, all ported from the legacy completion handler; pinned the companion-gate negative contract (REQ-CMP-15) and the trigger-character set; added the §6 completion-list mockups and the §7 trigger decision tree.
