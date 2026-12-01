#![allow(dead_code)]

pub mod extractor;

use crate::model::types::Range;

/// All facts extracted from one Alembic migration file.
#[derive(Clone, Debug)]
pub struct MigrationFile {
    pub revision: Option<String>,
    pub down_revision: DownRevision,
    pub message: Option<String>,
    pub revision_range: Option<Range>,
    pub down_revision_range: Option<Range>,
    /// `branch_labels = "x"` / `("x", "y")` / `["x"]`; empty when `None` or absent.
    pub branch_labels: Vec<String>,
    /// `depends_on = "x"` / `("x", "y")` / `["x"]`; empty when `None` or absent.
    pub depends_on: Vec<String>,
    pub op_calls: Vec<OpCall>,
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
    pub column_name: Option<ColumnRef>,
    /// Range of the `None` literal when a constraint op's first positional arg is `None`
    /// or the call's full_range when the constraint name is absent entirely.
    pub null_constraint_name_range: Option<Range>,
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
