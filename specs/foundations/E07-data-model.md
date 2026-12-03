# E07 — Data Model

> **Status:** Approved
>
> **Version:** 0.6   ·   **Last updated:** 2026-12-03
>
> **Purpose:** The in-memory shapes the whole server reads — the model, column, relationship, and Alembic facts, plus the workspace index that joins them. Every feature reads these structures; none re-parses.
>
> **Depends on:** [constitution](../constitution.md), [E30-extraction-and-indexing](E30-extraction-and-indexing.md)   ·   **Related:** [E01-architecture](E01-architecture.md), [F01-orm-correctness-diagnostics](../features/F01-orm-correctness-diagnostics.md), [F04-hover](../features/F04-hover.md), [F13-alembic-support](../features/F13-alembic-support.md)

> Requirement tag: **DATA**

---

## 1. Purpose & Scope

This spec defines the data structures the indexer builds and every feature reads. It is the single source of truth for "what we know about the workspace" — the SQLAlchemy model facts, the Alembic migration facts, and the lookup tables that let a feature answer a question in one step instead of re-walking a syntax tree.

This spec covers:

- The SQLAlchemy fact types — `Model`, `Column`, `Relationship`, `TableArg`, and the `MappedType` enum.
- The foreign-key and column-args shapes those facts carry.
- The Alembic fact types — `MigrationFile`, `OpCall`, `TableRef`, `ColumnRef`, and `DownRevision`.
- The `WorkspaceState` index — its seven maps, how they key, and how they replace atomically.

## 2. Non-Goals / Out of Scope

- **How** these facts are extracted from source — owned by [E30](E30-extraction-and-indexing.md).
- The pipeline that drives updates (debounce, generation counter, watcher events) — owned by [E01](E01-architecture.md).
- The meaning of any particular diagnostic that reads these shapes — owned by [F01](../features/F01-orm-correctness-diagnostics.md)/[F02](../features/F02-best-practice-lints.md)/[F13](../features/F13-alembic-support.md).

## 3. Background & Rationale

A language server answers a lot of questions about the same few facts. Hover wants a column's type; go-to-definition wants the model a foreign key points at; a diagnostic wants every relationship that names a `back_populates` counterpart. If each feature re-parsed the file to answer, the server would be slow and inconsistent.

So we extract once and store once. The constitution's first engineering principle says it plainly: **one source of truth for every fact.** A model, column, or revision is extracted once into the workspace index; features read it, never re-parse. This spec is that source of truth, written down as Rust types.

The shapes here are ported from the legacy SQLAlchemy LSP, which proved them against real-world projects. We keep their structure and refine the field set where the new resolution rules in [E30](E30-extraction-and-indexing.md) demand it (a column's DB-name alias, for instance).

## 4. Concepts & Definitions

These terms are canonical across the suite; the glossary owns the full definitions.

- **Model** — a mapped class, e.g. `User` → table `users`. (Canonical definition in [glossary](../glossary.md).)
- **Fact** — a single extracted datum (a model, column, relationship, or op call), replaced atomically when its file changes. (Canonical definition in [glossary](../glossary.md).)
- **Workspace index** — the in-memory model/table/revision lookup tables every feature reads. (Canonical definition in [glossary](../glossary.md).)
- **Range** — a half-open span in a source file (`start_line`, `start_col`, `end_line`, `end_col`), all zero-based. End columns are exclusive. Features translate these to LSP positions under the negotiated encoding ([E01](E01-architecture.md)).

## 5. Detailed Specification

### 5.1 The model fact

The central SQLAlchemy fact is the **model** — one mapped class with its columns, relationships, and table metadata.

**REQ-DATA-01 — A `Model` holds everything known about one mapped class.**

A `Model` records the class name, its resolved table name, its base classes, and its columns and relationships keyed by Python attribute name. It also keeps its docstring and two ranges — the class-name identifier (for go-to-definition and rename) and the whole class body (for symbols). The shape, quoted from the type it describes:

```rust
// src/model/types.rs
pub struct Model {
    pub name: String,
    pub table_name: Option<String>,            // from __tablename__
    pub bases: Vec<String>,                    // superclass names, as written
    pub columns: HashMap<String, Column>,      // keyed by Python attribute
    pub relationships: HashMap<String, Relationship>,
    pub inherited: Attributes,                  // from bases in other files, set in pass 2
    pub table_args: Vec<TableArg>,             // from __table_args__
    pub duplicate_columns: Vec<(String, Range)>,
    pub docstring: Option<String>,
    pub name_range: Range,                      // the class-name identifier
    pub full_range: Range,                      // the whole class
    pub schema: Option<String>,                 // __table_args__ {"schema": "…"}
    pub declarative_root: Option<String>,       // the DeclarativeBase subclass or declarative_base() variable
    pub has_repr: bool,                         // the class body defines __repr__
    pub methods: Vec<DecoratedMethod>,          // hybrid_property, validates, declared_attr, …
    pub association_proxies: Vec<AssociationProxy>, // x = association_proxy("rel", "attr")
}
```

`table_name` is an `Option` because a model may inherit a base without declaring `__tablename__` — a fact a diagnostic reads to fire `SQLA-W101` (missing-tablename). `duplicate_columns` carries the earlier definition's name range so the duplicate-column diagnostic (`SQLA-E103`) can point at the collision; the live entry in `columns` is always the last one seen.

`columns` and `relationships` hold what the class declares plus what it inherits from same-file bases. `inherited` holds the columns and relationships of bases in other files ([E30 §5.9](E30-extraction-and-indexing.md#59-resolving-user-defined-base-classes)); their ranges point into the base's file. Lookups that ask whether a model *has* an attribute use `Model::column`, `Model::relationship` and `Model::all_columns`, which read both.

> **Note:** `bases` stores the names exactly as written in source (`"Base"`, `"DeclarativeBase"`, `"TimestampMixin"`). Resolving which of those is the project's real declarative base — and reading its `MetaData` — is [E30](E30-extraction-and-indexing.md)'s job, not a field on `Model`.

### 5.2 The column fact

A **column** is one mapped attribute backed by `mapped_column(...)` — the workhorse fact behind hover, FK navigation, and most type diagnostics.

**REQ-DATA-02 — A `Column` records its type, its column-level args, and its optional foreign key.**

Take `User.full_name` from the `clean-blog` cast: a `String(120)`, unique, mapped from the Python attribute `name` via `mapped_column(name="full_name")`. The column fact captures the Python attribute name, the resolved `MappedType`, the parsed argument flags, an optional `ForeignKeyRef`, the column's `doc=`, and the DB-column alias when it differs from the attribute:

```rust
// src/model/types.rs
pub struct Column {
    pub name: String,                    // the Python attribute, e.g. "name"
    pub key: Option<String>,             // the DB column name when aliased, e.g. "full_name"
    pub mapped_type: MappedType,
    pub args: ColumnArgs,
    pub foreign_key: Option<ForeignKeyRef>,
    pub doc: Option<String>,             // from mapped_column(doc=…)
    pub name_range: Range,               // the attribute identifier
    pub full_range: Range,               // the whole statement
    pub sql_type: Option<MappedType>,    // positional type arg of mapped_column(...)/Column(...)
    pub comment: Option<String>,         // comment= string value
    pub annotated: bool,                 // carries a Mapped[...] / WriteOnlyMapped[...] / DynamicMapped[...] annotation
    pub origin: Option<Uri>,             // declaring file when inherited from a base in another file
}
```

The `key` field is the only addition over the legacy shape. When `mapped_column(name="full_name")` (or `key="full_name"`) renames the database column, the Python attribute (`name`) and the DB column (`full_name`) diverge. Hover ([F04](../features/F04-hover.md)) shows both, so `key` stores the DB name and `name` stays the attribute. When they agree, `key` is `None`.

`sql_type`, `comment`, and `annotated` are read from the `mapped_column(...)`/`Column(...)` call and its annotation. `origin` is set by the pass-2 link step only when the column was inherited from a base in another file; it is `None` for columns declared in the model's own file. `Column::db_name()` returns `key` when set and otherwise the attribute `name`, so a caller that needs the database column name never re-implements the fallback.

**REQ-DATA-03 — `ColumnArgs` carries the boolean flags and the default expression.**

The argument flags drive nullability, primary-key, uniqueness, and index diagnostics. They default the way SQLAlchemy does — a column is nullable unless told otherwise:

```rust
// src/model/types.rs
pub struct ColumnArgs {
    pub primary_key: bool,   // default false
    pub nullable: bool,      // default true
    pub unique: bool,        // default false
    pub index: bool,         // default false
    pub default: Option<String>,  // the default expression, as source text
}
```

When `mapped_column(...)` sets `nullable=` explicitly, the extractor takes that value verbatim. When it doesn't, nullability is inferred from the annotation — `Mapped[Optional[str]]` is nullable, `Mapped[str]` is not (the inference rule lives in [E30](E30-extraction-and-indexing.md)). `default` is stored as raw source text, because a default can be a literal, a callable, or an expression, and the modernization lints read its shape rather than its value.

**REQ-DATA-04 — A `ForeignKeyRef` records the target table, column, and the literal's range.**

`mapped_column(ForeignKey("users.id"))` produces a foreign-key fact split into its table and column halves, with the raw text kept for hover, the range kept for go-to-definition onto the FK string itself, and the source ranges of the two halves for per-half navigation, hover and diagnostics:

```rust
// src/model/types.rs
pub struct ForeignKeyRef {
    pub table: String,    // "users"  (or a model name, for ForeignKey(User.id))
    pub column: String,   // "id"
    pub raw_text: String, // "users.id"
    pub range: Range,     // the FK argument node
    pub halves: Option<(Range, Range)>, // `users` / `id`, split at the last dot; None when the
                                        // text is not verbatim at `range` (alias FK, escapes)
}
```

Both string FKs (`ForeignKey("users.id")`) and attribute FKs (`ForeignKey(User.id)`) land in this same shape; the difference is whether `table` holds a table name or a model name, which [E30](E30-extraction-and-indexing.md) resolves at lookup time through the index.

### 5.3 The relationship fact

A **relationship** is a `relationship(...)` attribute wiring two models together — `User.posts` ↔ `Post.author`, for instance.

**REQ-DATA-05 — A `Relationship` records its target, its wiring kwargs, and the ranges of the parts features navigate.**

The relationship fact is the richest one, because relationships carry the most diagnostics and the most navigation targets. It records the resolved target model, the explicitly-written target (string or identifier, when present), and the wiring kwargs — `back_populates`, `lazy`, `uselist`, `secondary`, `cascade`. It keeps `is_list` (whether the annotation is a collection) and the ranges of the target, `back_populates`, and `cascade` so each can be a navigation or quick-fix anchor:

```rust
// src/model/types.rs
pub struct Relationship {
    pub name: String,                    // the Python attribute, e.g. "posts"
    pub target_model: String,            // resolved target, e.g. "Post"
    pub explicit_target: Option<String>, // the written arg, when relationship("Post"|Post|…)
    pub back_populates: Option<String>,
    pub lazy: Option<String>,
    pub uselist: Option<bool>,
    pub secondary: Option<String>,
    pub cascade: Option<String>,
    pub is_list: bool,                   // collection vs scalar, from the annotation
    pub name_range: Range,
    pub full_range: Range,
    pub target_range: Option<Range>,
    pub back_populates_range: Option<Range>,
    pub cascade_range: Option<Range>,
    pub primaryjoin: Option<String>,     // raw source text of primaryjoin=
    pub secondaryjoin: Option<String>,   // raw source text of secondaryjoin=
    pub order_by: Option<String>,        // raw source text of order_by=
    pub origin: Option<Uri>,             // declaring file when inherited from a base in another file
}
```

`target_model` is the resolved name the index can look up; `explicit_target` is what the user actually typed, kept because a forward reference (`relationship("Post")`), a lambda (`relationship(lambda: Post)`), and a bare annotation (`Mapped[list["Post"]]` with no positional arg) all resolve to the same target but read differently. `is_list` distinguishes a one-to-many (`Mapped[list["Post"]]`) from a scalar (`Mapped["User"]`), which the `uselist`-mismatch diagnostic (`SQLA-W404`) reads.

### 5.4 The table-args fact

`__table_args__` carries table-level constructs — indexes, unique constraints, primary keys.

**REQ-DATA-05a — A `Relationship` also records the string values of its string-evaluated kwargs.**

`Relationship.string_kwargs: Vec<StringKwarg>` carries, for `secondary`, `foreign_keys`, `order_by`, `remote_side`, `primaryjoin`, and `secondaryjoin` given as a single plain string literal, the kwarg name, the decoded text, its content range, and the `Mention`s (model/attribute halves with ranges) the tokenizer found ([E30 REQ-EXTRACT-12](E30-extraction-and-indexing.md), [F21](../features/F21-relationship-string-expressions.md)):

```rust
// src/model/types.rs
pub struct StringKwarg { pub kwarg: String, pub text: String, pub content_range: Range, pub mentions: Vec<Mention> }
pub struct Mention { pub model: String, pub model_range: Range, pub attr: Option<String>, pub attr_range: Option<Range> }
```

**REQ-DATA-06 — A `TableArg` records a construct's kind and the columns it names.**

Each entry in `__table_args__` becomes one `TableArg`. We keep the construct kind (`"Index"`, `"UniqueConstraint"`, `"PrimaryKeyConstraint"`), the column names it references, the range of each column string (so an unresolved column can be diagnosed precisely), and the whole construct's range:

```rust
// src/model/types.rs
pub struct TableArg {
    pub kind: String,               // "Index" | "UniqueConstraint" | "PrimaryKeyConstraint"
    pub columns: Vec<String>,       // the column names referenced
    pub column_ranges: Vec<Range>,  // one per column, parallel to `columns`
    pub full_range: Range,
    pub name_range: Option<Range>,       // the constraint's name (positional Index name or name= value)
    pub referred_columns: Vec<ForeignKeyRef>, // ForeignKeyConstraint referred "table.col" strings / Model.col attributes; empty otherwise
}
```

`column_ranges` runs parallel to `columns` so the table-arg-column diagnostic (`SQLA-E105`) can underline the exact string that names a column the model doesn't have.

### 5.5 The mapped-type enum

`MappedType` is the type a `Mapped[...]` annotation resolves to — the thing hover renders and FK-type diagnostics compare.

**REQ-DATA-07 — `MappedType` enumerates the type shapes the server understands.**

We don't model Python's whole type system — only the shapes that drive SQLAlchemy behavior. Scalars (`int`, `str`, `float`, `bool`, `datetime`), the wrappers (`Optional`, `List`), a forward reference (a quoted model name), an explicit SQL type (`String(120)`), and an escape hatch for anything we can't classify:

```rust
// src/model/types.rs
pub enum MappedType {
    Int,
    Str,
    Float,
    Bool,
    DateTime,
    Optional(Box<MappedType>),               // Mapped[Optional[str]] / Mapped[str | None]
    List(String),                            // Mapped[list["Post"]] → "Post"
    ForwardRef(String),                      // Mapped["User"] → "User"
    SqlType { name: String, args: Vec<String> }, // String(120), Numeric(10, 2)
    Unknown(String),                         // anything unclassified, kept verbatim
}
```

`Unknown` is the honesty valve. When the server can't classify a type, it keeps the source text and stays silent rather than guessing — the constitution's P4 in a single variant. A type diagnostic that compares an FK column against its target skips the check entirely when either side is `Unknown`.

`MappedType` renders for hover via a `display()` method: `Optional(Str)` shows as `Optional[str]`, `List("Post")` as `list[Post]`, `SqlType { name: "String", args: ["120"] }` as `String(120)`.

### 5.6 The Alembic facts

The migration facts mirror the model facts: one per file, indexed by revision, with the table and column references inside each operation kept for navigation. The full set lives in [F13](../features/F13-alembic-support.md); the shapes live here.

**REQ-DATA-08 — A `MigrationFile` records the revision, its parent, its message, and the operations inside it.**

A migration file declares `revision` and `down_revision` at module scope and calls `op.*` inside `upgrade()`/`downgrade()`. The fact captures all of it, with ranges so chain diagnostics can point at the offending revision string. It also carries the revision's human label — the `message`, taken from the filename slug and/or the first line of the module docstring — so a migration can be found by what it does, not just its id ([F08](../features/F08-symbols.md)):

```rust
// src/alembic/mod.rs
pub struct MigrationFile {
    pub revision: Option<String>,
    pub down_revision: DownRevision,
    pub message: Option<String>, // human label: filename slug / docstring first line
    pub revision_range: Option<Range>,
    pub down_revision_range: Option<Range>,
    pub op_calls: Vec<OpCall>,
}

pub enum DownRevision {
    None,               // a base migration (chain root)
    Single(String),     // the usual case
    Multiple(Vec<String>), // a merge migration
}
```

`DownRevision` is an enum, not an `Option<String>`, because a merge migration has *several* parents — and the multiple-heads diagnostic (`SQLA-W702`) needs to tell a merge apart from a base.

**REQ-DATA-09 — An `OpCall` records the operation and its optional table and column references.**

Each `op.*` call becomes an `OpCall` carrying the operation name, the call's range, and — when present — the table and column the operation names. Those references power go-to-definition from a migration onto the model it touches:

```rust
// src/alembic/mod.rs
pub struct OpCall {
    pub operation: String,            // "add_column", "create_table", …
    pub full_range: Range,
    pub table_name: Option<TableRef>,
    pub column_name: Option<ColumnRef>,
}

pub struct TableRef  { pub name: String, pub range: Range }
pub struct ColumnRef { pub name: String, pub range: Range }
```

`table_name` and `column_name` are optional because not every operation names both — `op.create_table("posts", …)` names a table but no single column.

**REQ-DATA-09a — `OpCall` and `MigrationFile` carry the columns and revision references added for navigation and history checks.**

```rust
// src/alembic/mod.rs — additions (E30 REQ-EXTRACT-12, F13 REQ-ALM-12)
pub struct OpCall {
    // …operation, full_range, table_name, column_name as above…
    pub columns: Vec<OpColumn>,            // create_table: each positional Column("name", …)
    pub opaque_columns: bool,              // a create_table argument the extractor could not read
    pub new_column_name: Option<ColumnRef>, // alter_column(new_column_name="…")
}
pub struct OpColumn { pub name: String, pub range: Range }

pub struct MigrationFile {
    // …revision, down_revision, message, ranges, op_calls as above…
    pub down_revision_refs: Vec<RevisionRef>, // one per string member, content range
    pub depends_on_refs: Vec<RevisionRef>,
}
pub struct RevisionRef { pub id: String, pub range: Range }
```

`down_revision` (the enum) stays the semantic value; `down_revision_refs` is the positional view features navigate. See [F17](../features/F17-alembic-navigation.md), [F20](../features/F20-model-migration-consistency.md).

**REQ-DATA-09b — `OpCall` records the column lists and FK references of constraint and index operations.**

```rust
// src/alembic/mod.rs — additions (epic sqlalchemy-lsp-4mm)
pub struct OpCall {
    // …fields above…
    /// Column-name strings naming columns of `table_name`: `create_index` / `create_unique_constraint` /
    /// `create_primary_key` column lists, `create_foreign_key` `local_cols`; inside `create_table`:
    /// `ForeignKeyConstraint` local column lists and `UniqueConstraint` / `PrimaryKeyConstraint` /
    /// `Index` column strings.
    pub column_refs: Vec<OpColumn>,
    /// `create_foreign_key` `remote_cols`: columns of `referent_table`.
    pub remote_columns: Vec<OpColumn>,
    /// FK references inside the op: `ForeignKey("t.c")` in a `Column(...)` of `create_table` /
    /// `add_column` (incl. batch), and `ForeignKeyConstraint` refcolumns inside `create_table`.
    pub foreign_keys: Vec<ForeignKeyRef>,
}
```

`OpColumn` ranges are content ranges (no quotes). `foreign_keys` has the model-FK shape of REQ-DATA-04, `halves` included. Argument slots, with the batch form (`batch_op.*`) dropping the table argument:

| Operation | `column_refs` | `remote_columns` | Table |
|---|---|---|---|
| `create_index` | positional 2 (batch 1) or `columns=` | — | `table_name` = positional 1 or `table_name=`; batch table in a batch call |
| `create_unique_constraint`, `create_primary_key` | positional 2 (batch 1) or `columns=` | — | as above |
| `create_foreign_key` | `local_cols`: positional 3 (batch 2) or `local_cols=` | `remote_cols`: positional 4 (batch 3) or `remote_cols=` | source = `table_name`; referent = `referent_table` |
| `create_table` | `ForeignKeyConstraint` local lists; `UniqueConstraint` / `PrimaryKeyConstraint` / `Index` column strings | — | positional 0 |

`drop_index` takes its table from positional 1 or `table_name=`, the same as `create_index`.

### 5.7 The workspace index

All of the facts above live in one shared struct — the **workspace index** — behind seven `DashMap`s for lock-free concurrent reads.

**REQ-DATA-10 — `WorkspaceState` holds seven maps, all keyed for one-step lookup.**

`WorkspaceState` is the single object every feature receives. It keeps the per-file model facts, two reverse indexes that answer cross-file questions, the raw sources and parse trees (so a feature can re-walk a tree when it needs a node the facts didn't capture), and the two Alembic maps:

```rust
// src/state.rs
pub struct WorkspaceState {
    pub file_models: DashMap<Uri, FileModels>,      // uri → that file's models
    pub file_mixins: DashMap<Uri, Vec<Mixin>>,      // uri → its table-less inheritable classes
    pub model_index: DashMap<String, ModelLocation>, // model name → where it lives
    pub table_index: DashMap<String, String>,        // table name → model name
    pub file_sources: DashMap<Uri, String>,          // uri → current source text
    pub parse_trees: DashMap<Uri, Tree>,             // uri → tree-sitter tree
    pub migration_files: DashMap<Uri, MigrationFile>, // uri → migration facts
    pub revision_index: DashMap<String, Uri>,        // revision id → file
    pub file_facts: DashMap<Uri, FileFacts>,        // uri → file-level facts gathered in pass 1
}
```

The two reverse indexes are what make cross-file features cheap. A foreign key names a *table* (`"users.id"`); to navigate to the model, a feature reads `table_index["users"]` → `"User"`, then `model_index["User"]` → its file and range. A migration names a *table*; the same path resolves it to a model. None of this re-parses anything.

**REQ-DATA-11 — Updating a file replaces its facts atomically.**

When a file changes, the server re-extracts it and swaps in the new facts in one operation. The update first purges the file's *old* contributions from the reverse indexes — every model name and table name it used to define — then inserts the new ones, then replaces the per-file entry:

```rust
// src/state.rs
impl WorkspaceState {
    pub fn update_file(&self, uri: &Uri, models: FileModels) {
        // 1. purge old model_index / table_index entries this file owned
        // 2. insert the new ones
        // 3. file_models.insert(uri, models)
    }
}
```

This purge-then-insert order is what prevents stale data. Rename a model and the old name vanishes from `model_index` before the new one lands, so no feature ever reads a name that no longer exists. The constitution's "no stale data" rule ([E01](E01-architecture.md)) rests on this method.

**REQ-DATA-12 — Removing a file purges its facts and its diagnostics.**

When a file is deleted or closed-without-disk-backing, the server removes its models from both reverse indexes, drops its migration (and the revision it claimed), and clears its source and parse tree. A cross-file reference that pointed at the removed file's model now resolves to nothing — and per P4, the feature reading it stays silent rather than reporting a phantom.

**REQ-DATA-13 — The index is the single source of truth features read.**

Per the constitution's first engineering principle, a feature handler receives `&WorkspaceState` and answers from these maps. It never re-runs the extractor and never opens a file off disk. When a feature genuinely needs a syntax node the facts didn't capture (a rare case), it reads the cached `parse_trees` entry — still no re-parse. This is the contract that keeps the editor server and the `check` CLI ([F14](../features/F14-cli-linter.md)) in lockstep: both read the same index, so they can never disagree.

### 5.8 File-level facts and decorated members

The per-file facts that do not belong to one model — declarative bases, Core `Table(...)` declarations, query-API uses, and attribute writes — are stored as `FileFacts`. The model-level facts that the same pass gathers (decorated methods and association proxies) live on `Model` as described in §5.1.

**REQ-DATA-14 — `FileFacts` holds the non-model facts of one file, replaced atomically.**

`WorkspaceState.file_facts` maps each URI to its `FileFacts`. `update_facts` inserts or replaces a file's record; `remove_file` purges it along with the other per-file maps. Its fields are the declarative bases declared in the file (`DeclarativeBaseFact`), the Core `Table` declarations (`CoreTable`, whose columns are `CoreTableColumn`), the ranges of `.query(` and `Model.query` uses, the `import sqlalchemy as <alias>` aliases other than `sa`, and the attribute write sites (`<expr>.<attr>.append(` and similar, and `<expr>.<attr> = …`):

```rust
// src/model/types.rs
pub struct FileFacts {
    pub declarative_bases: Vec<DeclarativeBaseFact>,
    pub query_api_uses: Vec<Range>,
    pub sqlalchemy_aliases: Vec<(String, Range)>,
    pub core_tables: Vec<CoreTable>,
    pub attribute_writes: Vec<(String, Range)>,
}
```

**REQ-DATA-15 — `DecoratedMethod` and `AssociationProxy` describe class-body members that carry SQLAlchemy meaning.**

`Model.methods` lists the decorated methods of the class body, with each decorator's source text (without the leading `@`) so features can match `hybrid_property`, `validates(...)`, or `declared_attr`. `Model.association_proxies` lists the `x = association_proxy("rel", "attr")` assignments. Both carry the name range and the full range of their statement. `Model.has_repr` records whether the class body defines `__repr__`, and `Model.schema` records the `schema` key of a `__table_args__` dict. `Model.declarative_root` names the declarative root the model descends from when it can be resolved.

The new fields carry neutral values until the extractor fills them; the shapes above are the contract the feature layer reads.

### 5.9 The reference-site read model

Several features need the same answer: which names in a file refer to a model, table, column, relationship, or revision, and what each one resolves to. `query::file_sites` computes it on demand from the facts above plus tree scans for literals the facts do not range. It is a **read model**: nothing is stored in `WorkspaceState`, and every call reads the live index.

**REQ-DATA-16 — `query::file_sites` enumerates a file's reference sites, sorted and non-overlapping, each resolved against the live index.**

```rust
// src/query.rs
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum SiteTarget {
    Model(String),                              // ORM class name (models and mixins)
    Table(String),                              // a table with no ORM model (Core `Table(...)`)
    Column { model: String, attr: String },     // attribute name on the model the site resolves to
    Relationship { model: String, attr: String },
    CoreColumn { table: String, column: String },
    Revision(String),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SiteKind { Model, Table, Column, Relationship, Revision, Keyword }
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefSite {
    pub range: Range,               // byte columns: exactly the name (`users`, `id`, `User`)
    pub kind: SiteKind,
    pub target: Option<SiteTarget>, // None = unresolved; Keyword sites are always None
    pub chain: Option<Range>,       // whole dotted reference (`users.id`, `Post.created_at`) when larger than `range`
    pub literal: Option<Range>,     // content range of the enclosing string; None for identifier sites
    pub declaration: bool,          // the site declares its target
}
pub fn file_sites(uri: &Uri, state: &WorkspaceState) -> Vec<RefSite>; // empty when the file is not indexed
pub const CASCADE_TOKENS: &[(&str, &str)];
pub const LAZY_VALUES: &[(&str, &str)];
```

`kind` says what the site names syntactically. `target` says what it resolves to, so a table half that a model maps has kind `Table` and target `Model(m)`. Coverage:

| Site | Kind → target | `declaration` |
|---|---|---|
| Model / mixin class name; column / relationship attribute name (models and mixins) | `Model` → `Model`; `Column` / `Relationship` → own attr | yes |
| `__tablename__ = "users"` value | `Table` → `Model(own)` | yes |
| `mapped_column("db")` / `Column("db")` first positional, `name="db"` | `Column` → own attr | yes |
| FK string — model and mixin columns, `TableArg.referred_columns`, Core table column FKs, `OpCall.foreign_keys` | table half `Table` → `Model(m)` via `resolve_fk_target`, else `Table(t)` for a Core table, else none; column half `Column` → `Column{m, attr}` / `CoreColumn` / none; `chain` = `table.column` | no |
| Attribute-form FK `ForeignKey(User.id)` | identifier sites: `Model`, `Column`; `literal` none | no |
| `TableArg.columns` strings | `Column` → own attr by attribute or DB name (`name_range` is not a site) | no |
| `relationship` target string (`last_segment` of a dotted path) | `Model` | no |
| `back_populates` value | `Relationship` → `Relationship{target, value}` | no |
| `secondary` string | `Table` → `Model(m)` via `model_for_table`, else `Table(t)`, else none | no |
| Mentions in other string kwargs and `string_fk_refs` | model half `Model`; attr half `Column` / `Relationship`; `chain` = `Model.attr` | no |
| `cascade` tokens in `CASCADE_TOKENS`; `lazy` value in `LAZY_VALUES` | `Keyword` → none | no |
| `Mapped["User"]`, `Mapped[list["User"]]`, `Optional["User"]` strings naming a model | `Model` | no |
| `association_proxy("rel", "attr")` | `Relationship{own, rel}`; attr on the rel's target model | no |
| `@validates("a", …)` arguments | `Column` / `Relationship` → own attr | no |
| Core `Table("t", …)` name; its `Column("c")` names | `Table` → `Table(t)` (or `Model(m)` when a model maps `t`); `CoreColumn{t, c}` | yes |
| `op.*` `table_name` / `referent_table` | `Table` → `Model(m)` / `Table(t)` / none | no |
| `op.*` `column_name`, `new_column_name`, `create_table` columns, `column_refs` | `Column` → on the op table's model by DB name | no |
| `op.*` `remote_columns` | `Column` → on the referent table's model by DB name | no |
| `revision_range`; `down_revision_refs` / `depends_on_refs` | `Revision(own)`; `Revision(id)`, none when the id is not in `revision_index` | own revision only |

Readers: [F22](../features/F22-semantic-tokens.md), [F23](../features/F23-document-highlight.md), [F24](../features/F24-selection-range.md), [F25](../features/F25-type-hierarchy.md). `CASCADE_TOKENS` and `LAZY_VALUES` are the closed vocabularies that completion ([F03](../features/F03-completions.md)) offers and keyword sites match.

## 7. Visualizations

The index is a join. One foreign-key string fans out through the two reverse indexes to the model it targets, without re-parsing anything.

```mermaid
%%{init: {'theme': 'base', 'themeVariables': {'fontSize': '14px'}}}%%
flowchart TB
    classDef fact fill:#CCE5FF,stroke:#4A90D9,color:#004085
    classDef idx fill:#FFF3CD,stroke:#FFC107,color:#333
    classDef target fill:#D4EDDA,stroke:#28A745,color:#155724

    fk["Post.author_id\nForeignKey(&quot;users.id&quot;)"]:::fact
    tbl["table_index\n&quot;users&quot; → &quot;User&quot;"]:::idx
    mdl["model_index\n&quot;User&quot; → uri + range"]:::idx
    file["file_models[uri]\nModel User"]:::target

    fk -->|"split table.column"| tbl
    tbl -->|"table → model name"| mdl
    mdl -->|"resolve location"| file

    linkStyle 0 stroke:#4A90D9,stroke-width:2px
    linkStyle 1 stroke:#FFC107,stroke-width:2px
    linkStyle 2 stroke:#28A745,stroke-width:2px
```

## 8. Data Shapes

The Rust types in §5 are the data shapes this spec owns — they are the contract every feature reads against. The two that cross the most feature boundaries are repeated here for quick reference; treat the §5 definitions as authoritative.

The model fact, keyed in `file_models[uri]`:

```rust
// src/model/types.rs — see REQ-DATA-01
pub struct Model {
    pub name: String,
    pub table_name: Option<String>,
    pub columns: HashMap<String, Column>,
    pub relationships: HashMap<String, Relationship>,
    // … table_args, bases, docstring, ranges
}
```

The reverse-index entry, keyed in `model_index[name]`:

```rust
// src/model/types.rs
pub struct ModelLocation {
    pub uri: Uri,
    pub model_name: String,
    pub range: Range,   // the class-name identifier
}
```

## 9. Examples & Use Cases

Consider the `clean-blog` cast. After indexing, `Post` lives as a `Model` in `file_models["…/post.py"]`, with `author_id` as a `Column` carrying a `ForeignKeyRef { table: "users", column: "id", … }` and `author` as a `Relationship { target_model: "Post"→"User", back_populates: Some("posts"), is_list: false, … }`.

When you hover `Post.author_id`, the hover feature reads the `Column`, sees the `foreign_key`, and follows `table_index["users"] → "User"` and `model_index["User"]` to render `→ users.id (User.id)` — all from the index, no file touched. When you rename `User`, `update_file` purges `"User"` from `model_index` and `table_index`, the file re-extracts, and the new name lands — so the next hover on `author_id` resolves correctly without reopening anything.

## 10. Edge Cases & Failure Modes

- A class with neither `__tablename__` nor a resolved base → not a model; it never enters `file_models` ([E30](E30-extraction-and-indexing.md) decides this).
- Two models in different files declaring the same `__tablename__` → `table_index` holds the last writer; the collision is the `SQLA-E102` diagnostic, not an index error.
- A column whose type can't be classified → `MappedType::Unknown(text)`; comparisons that need a known type skip it (P4).
- A migration with no `revision` → it stays in `migration_files` but contributes nothing to `revision_index`; chain diagnostics treat it as unlinkable.
- A forward-reference target that names no indexed model → `target_model` holds the unresolved name; the relationship-target diagnostic (`SQLA-E401`) reads it, but navigation stays silent (P4).

## 16. Cross-References

- **Depends on:** [constitution](../constitution.md) — P4 (silence on unresolvable input) and the "one source of truth" engineering principle these shapes embody; [E30](E30-extraction-and-indexing.md) — the extraction that fills every field here.
- **Related:** [E01-architecture](E01-architecture.md) — the two-pass pipeline and atomic-replacement rules that keep the index fresh; [F01-orm-correctness-diagnostics](../features/F01-orm-correctness-diagnostics.md) — the diagnostics that read these facts; [F04-hover](../features/F04-hover.md) — reads the column alias (`key`) and FK target; [F13-alembic-support](../features/F13-alembic-support.md) — owns the meaning of the Alembic facts.

## 17. Changelog

- **2026-12-03** — v0.6: REQ-DATA-09b adds `OpCall.column_refs`, `remote_columns` and `foreign_keys`, and records `create_index`'s table. §5.9 / REQ-DATA-16 adds the `query::file_sites` reference-site read model (`RefSite`, `SiteKind`, `SiteTarget`, `CASCADE_TOKENS`, `LAZY_VALUES`); it is computed per request and not stored. Bead `sqlalchemy-lsp-4mm`.
- **2026-12-03** — REQ-DATA-09b: `drop_index` records its table from positional 1 as well as `table_name=` (the Alembic signature `drop_index(index_name, table_name=None)`).
- **2026-12-03** — REQ-DATA-04: `ForeignKeyRef.halves` — source ranges of the table and column halves. `TableArg.referred_columns` is now `Vec<ForeignKeyRef>` (raw text, halves and range per referred column).
- **2026-12-01** — REQ-DATA-11/12: `revision_index` tracks the owning file. `WorkspaceState::remove_migration(uri)` (used by pass 1 when a file stops being a migration, and by `remove_file`) and `update_migration` drop a revision only when that URI owns it and restore it from another file defining the same revision (lowest URI). The first definer keeps ownership. Added `OpCall.referent_table` (`create_foreign_key`'s referent table).
- **2026-12-01** — `parse_trees` holds trees for open files only, in both the LSP and the `check` scan; every consumer goes through `WorkspaceState::tree_for`, which reparses a file whose tree was dropped (octo `check` peak RSS 289 MiB → 36 MiB).

- **2026-12-01** — `MappedType::List` renders `list[Post]` (matching E30 §5.7); `Mixin.has_repr` and `DeclarativeBaseFact.has_repr` (the body defines `__repr__`, as `Model.has_repr`; `SQLA-I506` follows a model's bases into mixins and declarative bases); `ColumnArgs::over` takes the `explicit_nullable_*` flags from the layer that set `nullable=`; the alias index stores an `AliasDef { args, foreign_key, mapped_type }` per alias (E30 REQ-EXTRACT-08a). `Relationship.string_kwargs`, `StringKwarg` and `Mention` are implemented as REQ-DATA-05a.

- **2026-12-01** — Added `Relationship.string_kwargs` (`StringKwarg`, `Mention`; REQ-DATA-05a) and `OpCall.columns` / `opaque_columns` / `new_column_name`, `MigrationFile.down_revision_refs` / `depends_on_refs` (`RevisionRef`; REQ-DATA-09a). Beads `njq.1`, `njq.3`, `njq.11`.
- **2026-12-01** — v0.5: `Mixin` gains `is_abstract`, `name_range`, `full_range` (used to promote it to a model at link time); `WorkspaceState` gains per-file alias tracking (`file_aliases`, `update_aliases`), link-promotion bookkeeping, and the lookups `find_model`, `model_for_table`, `resolve_fk_target` (schema prefix stripped, DB-name column match); index removal is owner-aware.
- **2026-12-01** — v0.4: documented the new fact fields: `Model.schema`, `declarative_root`, `has_repr`, `methods` (`DecoratedMethod`), `association_proxies` (`AssociationProxy`); `Column.sql_type`, `comment`, `annotated`, `origin` and `Column::db_name()`; `Relationship.primaryjoin`, `secondaryjoin`, `order_by`, `origin`; `TableArg.name_range`, `referred_columns`; the `FileFacts` shape (§5.8, REQ-DATA-14/15) and `WorkspaceState.file_facts` with `update_facts`, purged by `remove_file`.
- **2026-12-01** — v0.3: added `Model.inherited` (attributes of bases in other files, filled by the pass-2 link step) and `WorkspaceState.file_mixins` (per-file table-less classes those bases come from, kept by `update_mixins` and purged by `remove_file`).
- **2026-06-18** — v0.2: added a `message` field to `MigrationFile` (REQ-DATA-08) — the revision's human label, taken from the filename slug and/or the module docstring's first line — so a migration can be found by message, feeding the narrowed [F08](../features/F08-symbols.md) Alembic-revision workspace symbols.
- **2026-06-18** — Approved.
- **2026-06-17** — Initial draft. Ported the SQLAlchemy facts (`Model`, `Column` + `ColumnArgs` + `ForeignKeyRef`, `Relationship`, `TableArg`, `MappedType`) and the Alembic facts (`MigrationFile`, `OpCall`, `TableRef`, `ColumnRef`, `DownRevision`) from the legacy types, added the `Column.key` alias field for [F04](../features/F04-hover.md), and specified the seven-map `WorkspaceState` index with its atomic-replacement and single-source-of-truth rules.
