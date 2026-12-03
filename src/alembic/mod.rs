pub mod extractor;

use crate::model::types::{ForeignKeyRef, Range};

/// All facts extracted from one Alembic migration file.
#[derive(Clone, Debug)]
pub struct MigrationFile {
    pub revision: Option<String>,
    pub down_revision: DownRevision,
    pub message: Option<String>,
    pub revision_range: Option<Range>,
    pub down_revision_range: Option<Range>,
    /// `branch_labels = "x"` / `("x", "y")` / `["x"]`; empty when `None` or absent.
    #[allow(dead_code)] // read by spec-reserved consumers (F13/F20) not landed yet
    pub branch_labels: Vec<String>,
    /// `depends_on = "x"` / `("x", "y")` / `["x"]`; empty when `None` or absent.
    pub depends_on: Vec<String>,
    pub op_calls: Vec<OpCall>,
    /// One per string member of `down_revision`, with the string's content range.
    #[allow(dead_code)] // read by spec-reserved consumers (F13/F20) not landed yet
    pub down_revision_refs: Vec<RevisionRef>,
    /// One per string member of `depends_on`, with the string's content range.
    #[allow(dead_code)] // read by spec-reserved consumers (F13/F20) not landed yet
    pub depends_on_refs: Vec<RevisionRef>,
}

/// A revision id string literal with the range of its content (no quotes).
#[derive(Clone, Debug)]
pub struct RevisionRef {
    pub id: String,
    pub range: Range,
}

/// The parent-revision pointer: none, one, or many (merge migration).
#[derive(Clone, Debug)]
pub enum DownRevision {
    None,
    Single(String),
    Multiple(Vec<String>),
}

/// One `op.*` call inside `upgrade()` or `downgrade()`.
#[derive(Clone, Debug)]
pub struct OpCall {
    pub operation: String,
    pub full_range: Range,
    pub table_name: Option<TableRef>,
    /// `create_foreign_key`: the referent table string (third positional, second for a batch
    /// call, or `referent_table=`); `None` for every other operation.
    pub referent_table: Option<TableRef>,
    pub column_name: Option<ColumnRef>,
    /// Range of the `None` literal when a constraint op's first positional arg is `None`
    /// or the call's full_range when the constraint name is absent entirely.
    pub null_constraint_name_range: Option<Range>,
    /// `create_table`: the literal name of each positional `Column(...)`;
    /// `batch_op.add_column(Column(...))`: that column.
    pub columns: Vec<OpColumn>,
    /// `create_table` has an argument the extractor could not read (`*cols`, a variable, a
    /// helper call, a non-literal `Column` name): consumers must stay silent for the table.
    #[allow(dead_code)] // read by spec-reserved consumers (F13/F20) not landed yet
    pub opaque_columns: bool,
    /// Literal `new_column_name=` of `alter_column`.
    #[allow(dead_code)] // read by spec-reserved consumers (F13/F20) not landed yet
    pub new_column_name: Option<ColumnRef>,
    /// Column-name strings naming columns of `table_name`: `create_index` /
    /// `create_unique_constraint` / `create_primary_key` column lists, `create_foreign_key`
    /// `local_cols`; inside `create_table`: `ForeignKeyConstraint` local column lists and
    /// `UniqueConstraint` / `PrimaryKeyConstraint` / `Index` column strings.
    pub column_refs: Vec<OpColumn>,
    /// `create_foreign_key` `remote_cols`: columns of `referent_table`.
    pub remote_columns: Vec<OpColumn>,
    /// FK references inside the op: `ForeignKey("t.c")` in a `Column(...)` of `create_table` /
    /// `add_column` (incl. batch), and `ForeignKeyConstraint` refcolumns inside `create_table`.
    /// Same shape as model FKs (`halves` set).
    pub foreign_keys: Vec<ForeignKeyRef>,
}

/// A column declared inside an op call, with the range of its name string's content.
#[derive(Clone, Debug)]
pub struct OpColumn {
    pub name: String,
    pub range: Range,
}

/// A table name reference inside an op call.
#[derive(Clone, Debug)]
pub struct TableRef {
    pub name: String,
    pub range: Range,
}

/// A column name reference inside an op call.
#[derive(Clone, Debug)]
pub struct ColumnRef {
    pub name: String,
    pub range: Range,
}
