use std::{collections::HashMap, fmt};

use tower_lsp_server::ls_types::Uri;

/// Whether an automatic fix exists and how trustworthy it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum FixKind {
    Safe,
    Unsafe,
    #[default]
    None,
}

/// A half-open source span, zero-based, end columns exclusive.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Range {
    pub start_line: u32,
    pub start_col: u32,
    pub end_line: u32,
    pub end_col: u32,
}

/// A mapped ORM class with its columns, relationships, and table metadata.
#[derive(Clone, Debug)]
pub struct Model {
    pub name: String,
    pub table_name: Option<String>,
    pub bases: Vec<String>,
    pub columns: HashMap<String, Column>,
    pub relationships: HashMap<String, Relationship>,
    /// Attributes inherited from base classes in other files, filled by the pass-2 link step.
    /// Their ranges point into the base's file, so per-attribute lints never report them.
    pub inherited: Attributes,
    pub table_args: Vec<TableArg>,
    pub duplicate_columns: Vec<(String, Range)>,
    pub docstring: Option<String>,
    pub name_range: Range,
    pub full_range: Range,
    /// `schema` from `__table_args__` dict (`{"schema": "x"}`), or None.
    pub schema: Option<String>,
    /// Name of the declarative root (the `DeclarativeBase` subclass or `declarative_base()` variable) the model descends from, when resolvable.
    pub declarative_root: Option<String>,
    /// The class body defines `__repr__`.
    pub has_repr: bool,
    /// Decorated methods in the class body (hybrid_property, validates, declared_attr, ...).
    pub methods: Vec<DecoratedMethod>,
    /// `x = association_proxy("rel", "attr")` assignments.
    pub association_proxies: Vec<AssociationProxy>,
}

impl Model {
    /// A column declared on the model or inherited from any base.
    pub fn column(&self, name: &str) -> Option<&Column> {
        self.columns
            .get(name)
            .or_else(|| self.inherited.columns.get(name))
    }

    /// A column (declared or inherited) whose database name (`Column::db_name`) is `db_name`.
    /// Several matches resolve to the first declared, so the answer never depends on map order.
    pub fn column_by_db_name(&self, db_name: &str) -> Option<&Column> {
        self.first_declared(|c| c.db_name() == db_name)
    }

    /// Every column, declared or inherited.
    pub fn all_columns(&self) -> impl Iterator<Item = &Column> {
        self.columns.values().chain(self.inherited.columns.values())
    }

    /// A column (declared or inherited) by its SQLAlchemy key (`table.c.<key>`): `table_key`
    /// when written, else the database name. Several matches resolve to the first declared.
    pub fn column_by_key(&self, key: &str) -> Option<&Column> {
        self.first_declared(|c| c.table_key.as_deref().unwrap_or_else(|| c.db_name()) == key)
    }

    /// The matching column declared first (position, then attribute name); the model's own
    /// columns before inherited ones.
    fn first_declared(&self, pred: impl Fn(&Column) -> bool) -> Option<&Column> {
        let earliest = |a: &&Column, b: &&Column| {
            let pos = |c: &Column| (c.name_range.start_line, c.name_range.start_col);
            (pos(a), &a.name).cmp(&(pos(b), &b.name))
        };
        self.columns
            .values()
            .filter(|c| pred(c))
            .min_by(earliest)
            .or_else(|| {
                self.inherited
                    .columns
                    .values()
                    .filter(|c| pred(c))
                    .min_by(earliest)
            })
    }

    /// A relationship declared on the model or inherited from any base.
    pub fn relationship(&self, name: &str) -> Option<&Relationship> {
        self.relationships
            .get(name)
            .or_else(|| self.inherited.relationships.get(name))
    }
}

/// Columns and relationships, keyed by attribute name.
#[derive(Clone, Debug, Default)]
pub struct Attributes {
    pub columns: HashMap<String, Column>,
    pub relationships: HashMap<String, Relationship>,
}

/// A class that owns no table but declares attributes its subclasses inherit: a mixin, an
/// `__abstract__` base, or a shared declarative `Base`. `attributes` already include those of
/// same-file ancestors; `bases` lets the link step follow ancestors in other files.
#[derive(Clone, Debug)]
pub struct Mixin {
    pub name: String,
    pub bases: Vec<String>,
    pub attributes: Attributes,
    /// The class body sets `__abstract__ = True`.
    pub is_abstract: bool,
    /// The class body defines `__repr__` (as `Model.has_repr`).
    pub has_repr: bool,
    pub name_range: Range,
    pub full_range: Range,
}

/// A `mapped_column(...)` attribute: its type, args, and optional foreign key.
#[derive(Clone, Debug)]
pub struct Column {
    pub name: String,
    pub key: Option<String>,
    /// SQLAlchemy's `Column.key`: the `key=` keyword of `Column(...)` / `mapped_column(...)`, the
    /// name the column goes by in `table.c` (and in `ForeignKey("t.key")`). None when not written.
    pub table_key: Option<String>,
    pub mapped_type: MappedType,
    pub args: ColumnArgs,
    pub foreign_key: Option<ForeignKeyRef>,
    pub doc: Option<String>,
    pub name_range: Range,
    pub full_range: Range,
    /// SQL type passed positionally to `mapped_column(...)`/`Column(...)`, e.g. `SqlType { name: "DateTime", args: ["timezone=True"] }` or `SqlType { name: "String", args: ["255"] }`. None when absent.
    pub sql_type: Option<MappedType>,
    /// `comment=` string value.
    pub comment: Option<String>,
    /// True when the attribute carries a `Mapped[...]`/`WriteOnlyMapped[...]`/`DynamicMapped[...]` annotation.
    pub annotated: bool,
    /// File the column is declared in, when it was inherited from a base in another file (set by pass-2 linking). None for columns declared in the model's own file.
    pub origin: Option<Uri>,
}

impl Column {
    /// The database column name: `key` when set, else the attribute `name`.
    pub fn db_name(&self) -> &str {
        self.key.as_deref().unwrap_or(&self.name)
    }
}

/// Python's C3 linearization of the ancestors of a class whose direct bases are `bases`
/// (the class itself excluded), nearest first. `parents` yields the direct bases of a class,
/// in written order. `None` when the hierarchy has no consistent linearization (or is cyclic).
pub fn c3_order<K: Clone + PartialEq>(
    bases: &[K],
    parents: &mut dyn FnMut(&K) -> Vec<K>,
) -> Option<Vec<K>> {
    fn lin<K: Clone + PartialEq>(
        k: &K,
        parents: &mut dyn FnMut(&K) -> Vec<K>,
        stack: &mut Vec<K>,
        memo: &mut Vec<(K, Vec<K>)>,
    ) -> Option<Vec<K>> {
        if let Some((_, l)) = memo.iter().find(|(m, _)| m == k) {
            return Some(l.clone());
        }
        if stack.contains(k) {
            return None;
        }
        stack.push(k.clone());
        let ps = parents(k);
        let mut seqs = Vec::with_capacity(ps.len() + 1);
        for p in &ps {
            seqs.push(lin(p, parents, stack, memo)?);
        }
        seqs.push(ps);
        let mut out = vec![k.clone()];
        out.extend(merge(seqs)?);
        stack.pop();
        memo.push((k.clone(), out.clone()));
        Some(out)
    }
    fn merge<K: Clone + PartialEq>(mut seqs: Vec<Vec<K>>) -> Option<Vec<K>> {
        let mut out = Vec::new();
        loop {
            seqs.retain(|s| !s.is_empty());
            if seqs.is_empty() {
                return Some(out);
            }
            let cand = seqs
                .iter()
                .map(|s| &s[0])
                .find(|c| !seqs.iter().any(|s| s[1..].contains(c)))?
                .clone();
            for s in seqs.iter_mut() {
                if s[0] == cand {
                    s.remove(0);
                }
            }
            out.push(cand);
        }
    }
    let mut stack = Vec::new();
    let mut memo = Vec::new();
    let mut seqs = Vec::with_capacity(bases.len() + 1);
    for b in bases {
        seqs.push(lin(b, parents, &mut stack, &mut memo)?);
    }
    seqs.push(bases.to_vec());
    merge(seqs)
}

/// Boolean flags and the default expression from `mapped_column(...)`.
#[derive(Clone, Debug, PartialEq)]
pub struct ColumnArgs {
    pub primary_key: bool,
    pub nullable: bool,
    /// True when `nullable=False` was explicitly written in source.
    /// Needed for H202 which detects `Optional` annotation + explicit non-nullable.
    pub explicit_nullable_false: bool,
    /// True when `nullable=True` was explicitly written in source.
    /// Needed for W201 which detects non-Optional FK column with explicit nullable.
    pub explicit_nullable_true: bool,
    pub unique: bool,
    pub index: bool,
    pub default: Option<String>,
    /// Source text of the `server_default=` argument, if present.
    pub server_default: Option<String>,
    /// A bare `x: Mapped[Name]` whose `Name` is imported but not a known `Annotated` alias
    /// (e.g. one defined in an installed library). Its real `mapped_column(...)` args are unknown.
    pub unresolved_alias: bool,
}

impl ColumnArgs {
    /// Layers `self` (what a column sets itself) over `base` (an `Annotated` alias).
    /// Flags accumulate; `nullable` (with its two `explicit_nullable_*` flags), `default`
    /// and `server_default` take `self`'s value only when `self` actually set one, so
    /// `nullable=True` over an alias's `nullable=False` is explicitly true only.
    pub fn over(self, base: &ColumnArgs) -> ColumnArgs {
        let sets_nullable = self.explicit_nullable_false || self.explicit_nullable_true;
        ColumnArgs {
            primary_key: self.primary_key || base.primary_key,
            nullable: if sets_nullable {
                self.nullable
            } else {
                base.nullable
            },
            explicit_nullable_false: if sets_nullable {
                self.explicit_nullable_false
            } else {
                base.explicit_nullable_false
            },
            explicit_nullable_true: if sets_nullable {
                self.explicit_nullable_true
            } else {
                base.explicit_nullable_true
            },
            unique: self.unique || base.unique,
            index: self.index || base.index,
            default: self.default.or_else(|| base.default.clone()),
            server_default: self.server_default.or_else(|| base.server_default.clone()),
            unresolved_alias: false,
        }
    }
}

impl Default for ColumnArgs {
    fn default() -> Self {
        Self {
            primary_key: false,
            nullable: true,
            explicit_nullable_false: false,
            explicit_nullable_true: false,
            unique: false,
            index: false,
            default: None,
            server_default: None,
            unresolved_alias: false,
        }
    }
}

/// A `ForeignKey("table.col")` reference split into its halves.
#[derive(Clone, Debug, PartialEq)]
pub struct ForeignKeyRef {
    pub table: String,
    pub column: String,
    pub raw_text: String,
    pub range: Range,
    /// Ranges of the table and column halves (`users` / `id` of `"users.id"`, split at the
    /// last dot); `None` when the reference is not written verbatim at `range` (an alias-supplied
    /// FK, an escaped or multi-line literal).
    pub halves: Option<(Range, Range)>,
    /// True when written as an attribute/expression (`ForeignKey(User.id)`, `ForeignKey(users.c.id)`),
    /// false for a string literal.
    pub attribute: bool,
}

/// A `Model.column` reference parsed from a `foreign_keys="[Model.col]"` string.
#[derive(Clone, Debug, Default)]
pub struct StringFkRef {
    pub model: String,
    pub column: String,
    pub model_range: Range,
    pub column_range: Range,
}

/// A `relationship(...)` attribute wiring two models together.
#[derive(Clone, Debug)]
pub struct Relationship {
    pub name: String,
    pub target_model: String,
    pub explicit_target: Option<String>,
    /// Model extracted from the type annotation (e.g. `Mapped["User"]`).
    /// Used by W405 to detect `relationship("Admin")` + `Mapped["User"]` mismatch.
    pub annotation_target: Option<String>,
    pub back_populates: Option<String>,
    pub lazy: Option<String>,
    pub uselist: Option<bool>,
    pub secondary: Option<String>,
    pub cascade: Option<String>,
    pub is_list: bool,
    /// Source text of the `backref=` argument (legacy; prefer `back_populates`).
    pub backref: Option<String>,
    /// True when `remote_side=` is present (needed for self-referential relationships).
    pub remote_side: bool,
    /// True when `foreign_keys=` is present (disambiguates multi-FK relationships).
    pub has_foreign_keys: bool,
    /// Parsed `Model.column` references from `foreign_keys="[Model.col, ...]"`.
    pub string_fk_refs: Vec<StringFkRef>,
    /// True when `viewonly=True` is set.
    pub viewonly: Option<bool>,
    pub name_range: Range,
    pub full_range: Range,
    pub target_range: Option<Range>,
    pub back_populates_range: Option<Range>,
    pub cascade_range: Option<Range>,
    /// Raw source text of the `primaryjoin=` / `secondaryjoin=` / `order_by=` argument values.
    pub primaryjoin: Option<String>,
    pub secondaryjoin: Option<String>,
    pub order_by: Option<String>,
    /// String values of `secondary` / `foreign_keys` / `order_by` / `remote_side` /
    /// `primaryjoin` / `secondaryjoin` given as one plain string literal (F21).
    pub string_kwargs: Vec<StringKwarg>,
    /// File the relationship is declared in, when inherited from a base in another file.
    pub origin: Option<Uri>,
}

/// A string-valued relationship kwarg (`primaryjoin="Post.user_id == User.id"`) with the
/// identifier chains its text mentions. Whether a chain's head is a model is decided at request time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StringKwarg {
    #[allow(dead_code)] // reserved for F21 consumers (string kwarg rendering); not read yet
    pub kwarg: String,
    /// Decoded string content (no quotes).
    pub text: String,
    /// Range of the content, between the quotes.
    #[allow(dead_code)] // reserved for F21 consumers (string kwarg rendering); not read yet
    pub content_range: Range,
    #[allow(dead_code)] // reserved for F21 consumers (string kwarg rendering); not read yet
    pub mentions: Vec<Mention>,
}

/// A dotted identifier chain in a `StringKwarg`: `Post.created_at.desc()` → `model` `Post`,
/// `attr` `created_at`; a lone `User` has no attribute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mention {
    pub model: String,
    pub model_range: Range,
    pub attr: Option<String>,
    #[allow(dead_code)] // reserved for F21 consumers (string kwarg rendering); not read yet
    pub attr_range: Option<Range>,
}

/// One entry in `__table_args__`: an Index, UniqueConstraint, or PrimaryKeyConstraint.
#[derive(Clone, Debug)]
pub struct TableArg {
    pub kind: String,
    pub columns: Vec<String>,
    pub column_ranges: Vec<Range>,
    pub full_range: Range,
    /// The `name=` argument value, if given.
    pub name: Option<String>,
    /// Range of the constraint's name (positional Index name or `name=` value).
    pub name_range: Option<Range>,
    /// `ForeignKeyConstraint` referred columns (`"table.col"` strings or `Model.col`
    /// attributes), empty for other kinds.
    pub referred_columns: Vec<ForeignKeyRef>,
}

/// The type a `Mapped[...]` annotation resolves to.
#[derive(Clone, Debug, PartialEq)]
pub enum MappedType {
    Int,
    Str,
    Float,
    Bool,
    DateTime,
    Optional(Box<MappedType>),
    List(String),
    ForwardRef(String),
    SqlType { name: String, args: Vec<String> },
    Unknown(String),
}

impl fmt::Display for MappedType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MappedType::Int => write!(f, "int"),
            MappedType::Str => write!(f, "str"),
            MappedType::Float => write!(f, "float"),
            MappedType::Bool => write!(f, "bool"),
            MappedType::DateTime => write!(f, "datetime"),
            MappedType::Optional(inner) => write!(f, "Optional[{inner}]"),
            MappedType::List(model) => write!(f, "list[{model}]"),
            MappedType::ForwardRef(name) => write!(f, "\"{name}\""),
            MappedType::SqlType { name, args } => {
                if args.is_empty() {
                    write!(f, "{name}")
                } else {
                    write!(f, "{name}({})", args.join(", "))
                }
            }
            MappedType::Unknown(s) => write!(f, "{s}"),
        }
    }
}

/// Where a model lives in the workspace index.
#[derive(Clone, Debug)]
pub struct ModelLocation {
    pub uri: Uri,
    pub model_name: String,
    pub range: Range,
}

/// A decorated method in a class body, e.g. a `hybrid_property` or `validates` method.
#[derive(Clone, Debug, Default)]
pub struct DecoratedMethod {
    pub name: String,
    /// Decorator source text without the leading `@`, e.g. `hybrid_property`, `full_name.expression`, `validates("tags", include_removes=True)`.
    pub decorators: Vec<String>,
    pub name_range: Range,
    pub full_range: Range,
}

/// A `x = association_proxy("rel", "attr")` assignment in a class body.
#[derive(Clone, Debug, Default)]
pub struct AssociationProxy {
    pub name: String,
    pub relationship: String,
    pub attribute: String,
    pub name_range: Range,
    pub full_range: Range,
}

/// Facts extracted from one file, consumed by the feature layer (pass 2).
#[derive(Clone, Debug, Default)]
pub struct FileFacts {
    pub declarative_bases: Vec<DeclarativeBaseFact>,
    /// Ranges of `<expr>.query(` calls on a session-like receiver and `<Model>.query` attribute uses.
    pub query_api_uses: Vec<Range>,
    /// `import sqlalchemy as <alias>` with alias != "sa": (alias, range of the alias identifier).
    pub sqlalchemy_aliases: Vec<(String, Range)>,
    /// Core `Table("name", metadata, Column(...), ...)` declarations.
    pub core_tables: Vec<CoreTable>,
    /// Write sites `<expr>.<attr>.append(`/`.extend(`/`.add(`/`.remove(` and `<expr>.<attr> = ...`: (attr, range).
    pub attribute_writes: Vec<(String, Range)>,
}

/// A declarative base class (`class Base(DeclarativeBase)`) or legacy `Base = declarative_base()`.
#[derive(Clone, Debug, Default)]
pub struct DeclarativeBaseFact {
    pub name: String,
    /// `Base = declarative_base()` (legacy) rather than `class Base(DeclarativeBase)`.
    pub legacy_call: bool,
    /// The base sets `metadata = MetaData(naming_convention=...)` (or passes one to declarative_base).
    pub naming_convention: bool,
    /// The base class body defines `__repr__` (always false for the legacy call form).
    pub has_repr: bool,
    pub range: Range,
}

/// A Core `Table("name", metadata, Column(...), ...)` declaration.
#[derive(Clone, Debug, Default)]
pub struct CoreTable {
    pub name: String,
    pub schema: Option<String>,
    pub columns: Vec<CoreTableColumn>,
    pub name_range: Range,
    pub full_range: Range,
}

/// A column inside a Core `Table(...)` declaration.
#[derive(Clone, Debug, Default)]
pub struct CoreTableColumn {
    pub name: String,
    pub foreign_key: Option<ForeignKeyRef>,
    pub range: Range,
}
