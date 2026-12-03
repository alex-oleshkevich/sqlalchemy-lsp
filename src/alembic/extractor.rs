use tree_sitter::{Node, Tree};

use crate::model::types::ForeignKeyRef;
use crate::parsing::extractor::fk_ref;
use crate::parsing::python::{node_text, strip_string_quotes, ts_range, unwrap_expr_stmt};

use super::{ColumnRef, DownRevision, MigrationFile, OpCall, OpColumn, RevisionRef, TableRef};

// ── Public entry point ────────────────────────────────────────────────────────

/// Extract migration metadata from a parsed Alembic migration file.
///
/// `file_stem` is the file name without extension (`abc123_add_users`); when the module has no
/// docstring as its first statement the message falls back to its slug (`add users`).
/// Returns `None` only if the file has no recognisable Alembic content.
pub fn extract_migration(
    source: &str,
    tree: &Tree,
    file_stem: Option<&str>,
) -> Option<MigrationFile> {
    let bytes = source.as_bytes();
    let root = tree.root_node();

    let mut revision: Option<String> = None;
    let mut revision_range = None;
    let mut down_revision = DownRevision::None;
    let mut down_revision_range = None;
    let mut message: Option<String> = None;
    let mut branch_labels: Vec<String> = Vec::new();
    let mut depends_on: Vec<String> = Vec::new();
    let mut op_calls: Vec<OpCall> = Vec::new();
    let mut down_revision_refs: Vec<RevisionRef> = Vec::new();
    let mut depends_on_refs: Vec<RevisionRef> = Vec::new();
    let aliases = sqlalchemy_import_aliases(root, bytes);

    // Walk top-level statements.
    // In tree-sitter-python 0.25, assignments and expressions are wrapped in
    // `expression_statement` at every level — unwrap to get the real node.
    let mut seen_first = false;
    let mut c = root.walk();
    for outer in root.named_children(&mut c) {
        if outer.kind() == "comment" {
            continue;
        }
        let node = unwrap_expr_stmt(outer);
        // A module docstring is only the FIRST statement.
        if !seen_first {
            seen_first = true;
            if node.kind() == "string" {
                let s = strip_string_quotes(node_text(node, bytes));
                let first_line = s.lines().next().unwrap_or("").trim().to_string();
                if !first_line.is_empty() {
                    message = Some(first_line);
                }
                continue;
            }
        }
        match node.kind() {
            "assignment" => {
                let lhs = node.child_by_field_name("left");
                let rhs = node.child_by_field_name("right");
                let name = lhs.map(|n| node_text(n, bytes)).unwrap_or("");
                match name {
                    "revision" => {
                        if let Some(rhs_node) = rhs {
                            revision = extract_string_value(&rhs_node, bytes);
                            revision_range = Some(ts_range(rhs_node));
                        }
                    }
                    "down_revision" => {
                        if let Some(rhs_node) = rhs {
                            down_revision_range = Some(ts_range(rhs_node));
                            down_revision = extract_down_revision(&rhs_node, bytes);
                            down_revision_refs = revision_refs(&rhs_node, bytes);
                        }
                    }
                    "branch_labels" => {
                        if let Some(rhs_node) = rhs {
                            branch_labels = extract_string_list(&rhs_node, bytes);
                        }
                    }
                    "depends_on" => {
                        if let Some(rhs_node) = rhs {
                            depends_on = extract_string_list(&rhs_node, bytes);
                            depends_on_refs = revision_refs(&rhs_node, bytes);
                        }
                    }
                    _ => {}
                }
            }
            // `def upgrade(): ...` or `def downgrade(): ...`
            // function_definition is a direct child (not wrapped in expression_statement)
            "function_definition" => {
                let fn_name = node
                    .child_by_field_name("name")
                    .map(|n| node_text(n, bytes))
                    .unwrap_or("");
                if matches!(fn_name, "upgrade" | "downgrade") {
                    if let Some(body) = node.child_by_field_name("body") {
                        let mut batches = Vec::new();
                        collect_op_calls(&body, bytes, &aliases, &mut batches, &mut op_calls);
                    }
                }
            }
            _ => {}
        }
    }

    // Only return Some if we found at least a revision ID or op calls
    if revision.is_none() && op_calls.is_empty() {
        return None;
    }

    let message = message.or_else(|| file_stem.and_then(slug_message));

    Some(MigrationFile {
        revision,
        down_revision,
        message,
        revision_range,
        down_revision_range,
        branch_labels,
        depends_on,
        op_calls,
        down_revision_refs,
        depends_on_refs,
    })
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// `abc123_add_users` → `add users` (Alembic's default `%(rev)s_%(slug)s` template).
fn slug_message(stem: &str) -> Option<String> {
    let (_, slug) = stem.split_once('_')?;
    let msg = slug.replace('_', " ");
    let msg = msg.trim();
    if msg.is_empty() {
        None
    } else {
        Some(msg.to_string())
    }
}

fn extract_string_value(node: &Node, source: &[u8]) -> Option<String> {
    if node.kind() == "string" {
        let text = node_text(*node, source);
        return Some(strip_string_quotes(text).to_string());
    }
    None
}

/// Strings of a string / tuple / list literal; anything else yields none.
fn extract_string_list(rhs: &Node, source: &[u8]) -> Vec<String> {
    match rhs.kind() {
        "string" => vec![strip_string_quotes(node_text(*rhs, source)).to_string()],
        "tuple" | "list" => {
            let mut c = rhs.walk();
            rhs.named_children(&mut c)
                .filter(|n| n.kind() == "string")
                .map(|n| strip_string_quotes(node_text(n, source)).to_string())
                .collect()
        }
        _ => Vec::new(),
    }
}

/// Parse `down_revision = None | "id" | ("id1", "id2") | ["id1", "id2"]`.
fn extract_down_revision(rhs: &Node, source: &[u8]) -> DownRevision {
    match rhs.kind() {
        "none" => DownRevision::None,
        "string" => {
            let text = strip_string_quotes(node_text(*rhs, source)).to_string();
            DownRevision::Single(text)
        }
        "tuple" | "list" => {
            let ids = extract_string_list(rhs, source);
            if ids.is_empty() {
                DownRevision::None
            } else {
                DownRevision::Multiple(ids)
            }
        }
        _ => DownRevision::None,
    }
}

/// Collect all `op.*` calls in a block, descending into every nested compound statement.
/// `batches` maps `with op.batch_alter_table("t") as alias:` aliases to their table while
/// the `with` body is walked.
fn collect_op_calls(
    body: &Node,
    source: &[u8],
    aliases: &[(String, String)],
    batches: &mut Vec<(String, TableRef)>,
    out: &mut Vec<OpCall>,
) {
    let mut c = body.walk();
    for stmt in body.named_children(&mut c) {
        match stmt.kind() {
            "expression_statement" => {
                let mut ec = stmt.walk();
                for expr in stmt.named_children(&mut ec) {
                    // `x = op.create_table(...)` / `x = y = op.f(...)`: look at the final RHS.
                    let mut value = Some(expr);
                    while let Some(v) = value {
                        if matches!(v.kind(), "assignment" | "augmented_assignment") {
                            value = v.child_by_field_name("right");
                        } else {
                            break;
                        }
                    }
                    if let Some(op) =
                        value.and_then(|v| try_parse_op_call(&v, source, aliases, batches))
                    {
                        out.push(op);
                    }
                }
            }
            "with_statement" => collect_with(&stmt, source, aliases, batches, out),
            "block"
            | "if_statement"
            | "elif_clause"
            | "else_clause"
            | "try_statement"
            | "except_clause"
            | "except_group_clause"
            | "finally_clause"
            | "for_statement"
            | "while_statement"
            | "match_statement"
            | "case_clause" => {
                collect_op_calls(&stmt, source, aliases, batches, out);
            }
            _ => {}
        }
    }
}

/// Handle a `with` statement: record op calls in its items, bind `batch_alter_table` aliases,
/// and walk the body.
fn collect_with(
    stmt: &Node,
    source: &[u8],
    aliases: &[(String, String)],
    batches: &mut Vec<(String, TableRef)>,
    out: &mut Vec<OpCall>,
) {
    let mut items: Vec<Node> = Vec::new();
    let mut c = stmt.walk();
    for child in stmt.named_children(&mut c) {
        match child.kind() {
            "with_clause" => {
                let mut cc = child.walk();
                items.extend(
                    child
                        .named_children(&mut cc)
                        .filter(|n| n.kind() == "with_item"),
                );
            }
            "with_item" => items.push(child),
            _ => {}
        }
    }

    let bound_before = batches.len();
    for item in items {
        let Some(value) = item
            .child_by_field_name("value")
            .or_else(|| item.named_child(0))
        else {
            continue;
        };
        let (call, alias) = if value.kind() == "as_pattern" {
            let alias = value
                .child_by_field_name("alias")
                .map(|a| node_text(a, source).to_string());
            (value.named_child(0), alias)
        } else {
            (Some(value), None)
        };
        let Some(call) = call else { continue };
        if let Some(op) = try_parse_op_call(&call, source, aliases, batches) {
            if op.operation == "batch_alter_table" {
                if let (Some(alias), Some(table)) = (alias, op.table_name.clone()) {
                    batches.push((alias, table));
                }
            }
            out.push(op);
        }
    }
    if let Some(body) = stmt.child_by_field_name("body") {
        collect_op_calls(&body, source, aliases, batches, out);
    }
    batches.truncate(bound_before);
}

/// Try to parse a `op.create_table(...)`, `op.add_column(...)`, `batch_op.drop_column(...)` call.
fn try_parse_op_call(
    node: &Node,
    source: &[u8],
    aliases: &[(String, String)],
    batches: &[(String, TableRef)],
) -> Option<OpCall> {
    if node.kind() != "call" {
        return None;
    }
    let func = node.child_by_field_name("function")?;
    let func_text = node_text(func, source);

    // `op.<operation>` or `<batch alias>.<operation>`.
    let (object, operation) = func_text.split_once('.')?;
    if operation.contains('.') {
        return None;
    }
    let batch_table = if object == "op" {
        None
    } else {
        Some(&batches.iter().rev().find(|(alias, _)| alias == object)?.1)
    };
    let operation = operation.to_string();
    let full_range = ts_range(*node);

    let args_node = node.child_by_field_name("arguments")?;
    let (table_name, column_name, null_constraint_name_range) =
        extract_op_args(&operation, &args_node, source, full_range, batch_table);

    let referent_table = if operation == "create_foreign_key" {
        referent_table_of(&args_node, source, batch_table.is_some())
    } else {
        None
    };

    let batch = batch_table.is_some();
    let mut columns = Vec::new();
    let mut opaque_columns = false;
    let mut new_column_name = None;
    let mut column_refs = Vec::new();
    let mut remote_columns = Vec::new();
    let mut foreign_keys = Vec::new();
    // String members of the list at positional `idx` (one less for a batch call) or `kw=`.
    let list_arg = |idx: usize, kw: &str| {
        let idx = if batch { idx - 1 } else { idx };
        arg_or_kw(&args_node, source, idx, kw)
            .map(|n| string_items(&n, source))
            .unwrap_or_default()
    };
    match (operation.as_str(), batch) {
        ("create_table", false) => {
            (columns, opaque_columns) = create_table_columns(
                &args_node,
                source,
                aliases,
                &mut column_refs,
                &mut foreign_keys,
            );
        }
        ("add_column", _) => {
            let idx = usize::from(!batch);
            let first = positional_args(&args_node).get(idx).copied();
            if batch {
                if let Some(col) = first.and_then(|n| column_decl(&n, source, aliases)) {
                    columns.push(col);
                }
            }
            if let Some(col) = first.or_else(|| keyword_arg(&args_node, source, "column")) {
                column_foreign_keys(&col, source, aliases, &mut foreign_keys);
            }
        }
        ("alter_column", _) => {
            new_column_name = keyword_arg(&args_node, source, "new_column_name")
                .filter(|n| plain_string(n))
                .map(|n| ColumnRef {
                    name: strip_string_quotes(node_text(n, source)).to_string(),
                    range: ts_range(n),
                });
        }
        ("create_index" | "create_unique_constraint" | "create_primary_key", _) => {
            column_refs = list_arg(2, "columns");
        }
        ("create_foreign_key", _) => {
            column_refs = list_arg(3, "local_cols");
            remote_columns = list_arg(4, "remote_cols");
        }
        _ => {}
    }

    Some(OpCall {
        operation,
        full_range,
        table_name,
        referent_table,
        column_name,
        null_constraint_name_range,
        columns,
        opaque_columns,
        new_column_name,
        column_refs,
        remote_columns,
        foreign_keys,
    })
}

/// Constraint/index constructors allowed inside `create_table` without making it opaque.
const TABLE_CONSTRAINTS: &[&str] = &[
    "PrimaryKeyConstraint",
    "ForeignKeyConstraint",
    "UniqueConstraint",
    "Index",
    "CheckConstraint",
];

/// `from sqlalchemy[.x] import Column as C, Index as Ix` → `[("C", "Column"), ("Ix", "Index")]`.
fn sqlalchemy_import_aliases(root: Node, source: &[u8]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut c = root.walk();
    for stmt in root.named_children(&mut c) {
        if stmt.kind() != "import_from_statement" {
            continue;
        }
        let from_sqlalchemy = stmt
            .child_by_field_name("module_name")
            .map(|m| node_text(m, source))
            .is_some_and(|m| m == "sqlalchemy" || m.starts_with("sqlalchemy."));
        if !from_sqlalchemy {
            continue;
        }
        let mut ic = stmt.walk();
        for item in stmt.children_by_field_name("name", &mut ic) {
            if item.kind() != "aliased_import" {
                continue;
            }
            if let (Some(name), Some(alias)) = (
                item.child_by_field_name("name"),
                item.child_by_field_name("alias"),
            ) {
                out.push((
                    node_text(alias, source).to_string(),
                    node_text(name, source).to_string(),
                ));
            }
        }
    }
    out
}

/// Callee name of `call`, resolving `from sqlalchemy import Column as C` aliases and
/// dropping a module prefix (`sa.Column`, `sqlalchemy.Column`).
fn callee_name(call: &Node, source: &[u8], aliases: &[(String, String)]) -> Option<String> {
    let func = call.child_by_field_name("function")?;
    let text = node_text(func, source);
    match text.rsplit_once('.') {
        Some((_, last)) => Some(last.to_string()),
        None => Some(
            aliases
                .iter()
                .find(|(alias, _)| alias == text)
                .map_or(text, |(_, orig)| orig.as_str())
                .to_string(),
        ),
    }
}

/// A `string` node without f-string interpolation.
fn plain_string(n: &Node) -> bool {
    if n.kind() != "string" {
        return false;
    }
    let mut c = n.walk();
    let interpolated = n
        .named_children(&mut c)
        .any(|k| k.kind() == "interpolation");
    !interpolated
}

/// Range of a string literal's content (between the quotes).
fn string_content_range(n: &Node) -> crate::model::types::Range {
    let mut start = None;
    let mut end = None;
    let mut c = n.walk();
    for k in n.children(&mut c) {
        match k.kind() {
            "string_start" => start = Some(k.end_position()),
            "string_end" => end = Some(k.start_position()),
            _ => {}
        }
    }
    match (start, end) {
        (Some(s), Some(e)) => crate::model::types::Range {
            start_line: s.row as u32,
            start_col: s.column as u32,
            end_line: e.row as u32,
            end_col: e.column as u32,
        },
        _ => ts_range(*n),
    }
}

/// Each plain string member of a string / tuple / list literal, with its content range.
fn revision_refs(rhs: &Node, source: &[u8]) -> Vec<RevisionRef> {
    let to_ref = |n: Node| RevisionRef {
        id: strip_string_quotes(node_text(n, source)).to_string(),
        range: string_content_range(&n),
    };
    match rhs.kind() {
        "string" if plain_string(rhs) => vec![to_ref(*rhs)],
        "tuple" | "list" => {
            let mut c = rhs.walk();
            rhs.named_children(&mut c)
                .filter(plain_string)
                .map(to_ref)
                .collect()
        }
        _ => Vec::new(),
    }
}

/// Non-comment, non-keyword argument nodes of an argument list.
fn positional_args<'a>(args: &Node<'a>) -> Vec<Node<'a>> {
    let mut c = args.walk();
    args.named_children(&mut c)
        .filter(|n| !matches!(n.kind(), "comment" | "keyword_argument"))
        .collect()
}

/// Value of `name=<value>` in an argument list.
fn keyword_arg<'a>(args: &Node<'a>, source: &[u8], name: &str) -> Option<Node<'a>> {
    let mut c = args.walk();
    args.named_children(&mut c)
        .filter(|n| n.kind() == "keyword_argument")
        .find(|n| {
            n.child_by_field_name("name")
                .is_some_and(|k| node_text(k, source) == name)
        })
        .and_then(|n| n.child_by_field_name("value"))
}

/// Positional argument `idx`, else the value of `kw=`.
fn arg_or_kw<'a>(args: &Node<'a>, source: &[u8], idx: usize, kw: &str) -> Option<Node<'a>> {
    positional_args(args)
        .get(idx)
        .copied()
        .or_else(|| keyword_arg(args, source, kw))
}

/// A plain string node as a column name with its content range.
fn op_column(n: Node, source: &[u8]) -> OpColumn {
    OpColumn {
        name: strip_string_quotes(node_text(n, source)).to_string(),
        range: string_content_range(&n),
    }
}

/// Plain-string members of a list / tuple literal; anything else yields none.
fn string_items(n: &Node, source: &[u8]) -> Vec<OpColumn> {
    if !matches!(n.kind(), "list" | "tuple") {
        return Vec::new();
    }
    let mut c = n.walk();
    n.named_children(&mut c)
        .filter(plain_string)
        .map(|s| op_column(s, source))
        .collect()
}

/// `Column("name", ...)` with a plain-string first argument → that name and content range.
fn column_decl(n: &Node, source: &[u8], aliases: &[(String, String)]) -> Option<OpColumn> {
    if n.kind() != "call" || callee_name(n, source, aliases)? != "Column" {
        return None;
    }
    let args = n.child_by_field_name("arguments")?;
    let first = positional_args(&args).into_iter().next()?;
    plain_string(&first).then(|| op_column(first, source))
}

/// `ForeignKey("t.c")` positional arguments of a `Column(...)` call → their references.
fn column_foreign_keys(
    col: &Node,
    source: &[u8],
    aliases: &[(String, String)],
    out: &mut Vec<ForeignKeyRef>,
) {
    if col.kind() != "call" || callee_name(col, source, aliases).as_deref() != Some("Column") {
        return;
    }
    let Some(args) = col.child_by_field_name("arguments") else {
        return;
    };
    for arg in positional_args(&args) {
        if arg.kind() != "call"
            || callee_name(&arg, source, aliases).as_deref() != Some("ForeignKey")
        {
            continue;
        }
        if let Some(fk) = arg
            .child_by_field_name("arguments")
            .and_then(|a| arg_or_kw(&a, source, 0, "column"))
            .and_then(|n| fk_ref(n, source))
        {
            out.push(fk);
        }
    }
}

/// Column strings and FK references of a table-level constraint or index (`constructor`, the
/// resolved callee name) inside `create_table`.
fn constraint_refs(
    call: &Node,
    constructor: &str,
    source: &[u8],
    column_refs: &mut Vec<OpColumn>,
    foreign_keys: &mut Vec<ForeignKeyRef>,
) {
    let Some(args) = call.child_by_field_name("arguments") else {
        return;
    };
    match constructor {
        "ForeignKeyConstraint" => {
            if let Some(local) = arg_or_kw(&args, source, 0, "columns") {
                column_refs.extend(string_items(&local, source));
            }
            if let Some(remote) = arg_or_kw(&args, source, 1, "refcolumns")
                .filter(|n| matches!(n.kind(), "list" | "tuple"))
            {
                let mut c = remote.walk();
                foreign_keys.extend(
                    remote
                        .named_children(&mut c)
                        .filter_map(|n| fk_ref(n, source)),
                );
            }
        }
        "UniqueConstraint" | "PrimaryKeyConstraint" | "Index" => {
            // `Index("ix_name", "a", ...)`: the first positional is the index name.
            let skip = usize::from(constructor == "Index");
            column_refs.extend(
                positional_args(&args)
                    .into_iter()
                    .skip(skip)
                    .filter(plain_string)
                    .map(|n| op_column(n, source)),
            );
        }
        _ => {}
    }
}

/// Columns declared by `op.create_table("t", ...)` and whether any argument was unreadable;
/// constraint column strings go to `column_refs`, FK references to `foreign_keys`.
fn create_table_columns(
    args: &Node,
    source: &[u8],
    aliases: &[(String, String)],
    column_refs: &mut Vec<OpColumn>,
    foreign_keys: &mut Vec<ForeignKeyRef>,
) -> (Vec<OpColumn>, bool) {
    let mut columns = Vec::new();
    let mut opaque = false;
    for arg in positional_args(args).into_iter().skip(1) {
        let name = if arg.kind() == "call" {
            callee_name(&arg, source, aliases)
        } else {
            None
        };
        match name.as_deref() {
            Some("Column") => {
                column_foreign_keys(&arg, source, aliases, foreign_keys);
                match column_decl(&arg, source, aliases) {
                    Some(col) => columns.push(col),
                    None => opaque = true,
                }
            }
            Some(n) if TABLE_CONSTRAINTS.contains(&n) => {
                constraint_refs(&arg, n, source, column_refs, foreign_keys);
            }
            _ => opaque = true,
        }
    }
    (columns, opaque)
}

/// Ops whose first positional arg is a constraint name (not a table name).
const CONSTRAINT_OPS: &[&str] = &[
    "drop_constraint",
    "create_foreign_key",
    "create_unique_constraint",
    "create_check_constraint",
    "create_primary_key",
    "create_exclude_constraint",
];

/// Ops with no meaningful table reference (raw SQL or non-DDL utility calls).
/// Skip table extraction entirely for these.
const NO_TABLE_OPS: &[&str] = &["execute", "get_bind", "get_context", "run_async", "invoke"];

/// Extract table, column, and null-constraint-name info from an op call's argument list.
///
/// `batch_table` is `Some` for `batch_op.<op>(...)` calls: the table comes from the enclosing
/// `batch_alter_table`, so every positional argument shifts one place left.
fn extract_op_args(
    operation: &str,
    args: &Node,
    source: &[u8],
    call_range: crate::model::types::Range,
    batch_table: Option<&TableRef>,
) -> (
    Option<TableRef>,
    Option<ColumnRef>,
    Option<crate::model::types::Range>,
) {
    let batch = batch_table.is_some();
    let skip = if batch {
        operation == "execute"
    } else {
        NO_TABLE_OPS.contains(&operation)
    };
    if skip {
        return (None, None, None);
    }

    let mut c = args.walk();
    let mut positional: Vec<Node> = Vec::new();
    let mut keywords: Vec<(String, Node)> = Vec::new();
    for child in args.named_children(&mut c) {
        match child.kind() {
            "comment" => {}
            "keyword_argument" => {
                if let (Some(name), Some(value)) = (
                    child.child_by_field_name("name"),
                    child.child_by_field_name("value"),
                ) {
                    keywords.push((node_text(name, source).to_string(), value));
                }
            }
            _ => positional.push(child),
        }
    }
    // Positional slot first, then any of the keyword spellings.
    let pick = |idx: Option<usize>, kws: &[&str]| -> Option<Node> {
        idx.and_then(|i| positional.get(i).copied()).or_else(|| {
            keywords
                .iter()
                .find(|(n, _)| kws.contains(&n.as_str()))
                .map(|(_, v)| *v)
        })
    };

    let is_constraint_op = CONSTRAINT_OPS.contains(&operation);

    // For constraint ops, `create_index` and `drop_index` the first positional is the constraint /
    // index name, second is the table (`table_name=` also works). For all other ops the first
    // positional is the table. Batch calls have no table argument.
    let table_idx = match (batch, operation) {
        (true, _) => None,
        (false, "create_index") => Some(1),
        (false, "drop_index") => Some(1),
        (false, _) if is_constraint_op => Some(1),
        (false, _) => Some(0),
    };

    let table = match batch_table {
        Some(t) => Some(t.clone()),
        None => pick(table_idx, &["table_name", "source_table"])
            .filter(|n| n.kind() == "string")
            .map(|n| TableRef {
                name: strip_string_quotes(node_text(n, source)).to_string(),
                range: ts_range(n),
            }),
    };

    // For add_column / drop_column / alter_column: the argument after the table is the column.
    let column = if matches!(operation, "add_column" | "drop_column" | "alter_column") {
        let col_idx = table_idx.map_or(0, |i| i + 1);
        pick(Some(col_idx), &["column_name", "column"]).and_then(|n| match n.kind() {
            "string" => Some(ColumnRef {
                name: strip_string_quotes(node_text(n, source)).to_string(),
                range: ts_range(n),
            }),
            "call" => column_from_column_call(&n, source),
            _ => None,
        })
    } else {
        None
    };

    // Detect a null or absent constraint name.
    let null_constraint_name_range = if is_constraint_op {
        match pick(Some(0), &["constraint_name"]) {
            Some(n) if n.kind() == "none" => Some(ts_range(n)),
            Some(_) => None,          // non-None expression — name is present, skip
            None => Some(call_range), // constraint name absent — fire on the call
        }
    } else {
        None
    };

    (table, column, null_constraint_name_range)
}

/// The referent table string of `create_foreign_key(name, source, referent, ...)`; a batch call
/// has no source argument, so it is the second positional there.
fn referent_table_of(args: &Node, source: &[u8], batch: bool) -> Option<TableRef> {
    let idx = if batch { 1 } else { 2 };
    let node = positional_args(args)
        .get(idx)
        .copied()
        .or_else(|| keyword_arg(args, source, "referent_table"))?;
    if node.kind() != "string" {
        return None;
    }
    Some(TableRef {
        name: strip_string_quotes(node_text(node, source)).to_string(),
        range: ts_range(node),
    })
}

/// `sa.Column("name", ...)` / `Column("name", ...)` → the name string and its range.
fn column_from_column_call(call: &Node, source: &[u8]) -> Option<ColumnRef> {
    let func = call.child_by_field_name("function")?;
    let func_text = node_text(func, source);
    if func_text != "Column" && !func_text.ends_with(".Column") {
        return None;
    }
    let args = call.child_by_field_name("arguments")?;
    let mut c = args.walk();
    let first = args
        .named_children(&mut c)
        .find(|n| !matches!(n.kind(), "comment" | "keyword_argument"))?;
    if first.kind() != "string" {
        return None;
    }
    Some(ColumnRef {
        name: strip_string_quotes(node_text(first, source)).to_string(),
        range: ts_range(first),
    })
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(source: &str) -> Tree {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .expect("load python grammar");
        parser.parse(source, None).expect("parse")
    }

    const MIGRATION_A: &str = r#"
"""initial schema"""
from alembic import op
import sqlalchemy as sa

revision = "a1b2c3d4"
down_revision = None
branch_labels = None
depends_on = None

def upgrade() -> None:
    op.create_table(
        "users",
        sa.Column("id", sa.Integer, primary_key=True),
        sa.Column("email", sa.String(200), nullable=False),
    )

def downgrade() -> None:
    op.drop_table("users")
"#;

    const MIGRATION_B: &str = r#"
"""add posts

Revision ID: b2c3d4e5
"""
from alembic import op
import sqlalchemy as sa

revision = "b2c3d4e5"
down_revision = "a1b2c3d4"

def upgrade() -> None:
    op.create_table("posts",
        sa.Column("id", sa.Integer, primary_key=True),
    )
    op.add_column("posts", sa.Column("title", sa.String))

def downgrade() -> None:
    op.drop_table("posts")
"#;

    const MERGE_MIGRATION: &str = r#"
"""merge heads"""
from alembic import op

revision = "c1c1c1c1"
down_revision = ("a1b2c3d4", "b2c3d4e5")

def upgrade() -> None:
    pass

def downgrade() -> None:
    pass
"#;

    #[test]
    fn extract_revision_and_message() {
        let tree = parse(MIGRATION_A);
        let mf = extract_migration(MIGRATION_A, &tree, None).expect("migration extracted");
        assert_eq!(mf.revision.as_deref(), Some("a1b2c3d4"));
        assert_eq!(mf.message.as_deref(), Some("initial schema"));
    }

    #[test]
    fn extract_down_revision_none() {
        let tree = parse(MIGRATION_A);
        let mf = extract_migration(MIGRATION_A, &tree, None).unwrap();
        assert!(matches!(mf.down_revision, DownRevision::None));
    }

    #[test]
    fn extract_down_revision_single() {
        let tree = parse(MIGRATION_B);
        let mf = extract_migration(MIGRATION_B, &tree, None).unwrap();
        assert!(matches!(
            mf.down_revision,
            DownRevision::Single(ref s) if s == "a1b2c3d4"
        ));
    }

    #[test]
    fn extract_down_revision_multiple() {
        let tree = parse(MERGE_MIGRATION);
        let mf = extract_migration(MERGE_MIGRATION, &tree, None).unwrap();
        assert!(matches!(mf.down_revision, DownRevision::Multiple(ref v) if v.len() == 2));
    }

    #[test]
    fn extract_op_calls() {
        let tree = parse(MIGRATION_A);
        let mf = extract_migration(MIGRATION_A, &tree, None).unwrap();
        assert!(!mf.op_calls.is_empty());
        let create = mf.op_calls.iter().find(|o| o.operation == "create_table");
        assert!(create.is_some());
        assert_eq!(
            create.unwrap().table_name.as_ref().map(|t| t.name.as_str()),
            Some("users")
        );
    }

    #[test]
    fn extract_drop_table() {
        let tree = parse(MIGRATION_A);
        let mf = extract_migration(MIGRATION_A, &tree, None).unwrap();
        let drop = mf.op_calls.iter().find(|o| o.operation == "drop_table");
        assert!(drop.is_some());
        assert_eq!(
            drop.unwrap().table_name.as_ref().map(|t| t.name.as_str()),
            Some("users")
        );
    }

    #[test]
    fn message_first_line_only() {
        let tree = parse(MIGRATION_B);
        let mf = extract_migration(MIGRATION_B, &tree, None).unwrap();
        assert_eq!(mf.message.as_deref(), Some("add posts"));
    }

    #[test]
    fn none_returns_for_plain_python() {
        let src = "x = 1\ndef foo(): pass\n";
        let tree = parse(src);
        assert!(extract_migration(src, &tree, None).is_none());
    }

    #[test]
    fn execute_op_has_no_table_name() {
        let src = r#"
from alembic import op
revision = "abc12345"
down_revision = None
def upgrade() -> None:
    op.execute("delete from accounts where id = '00000000-0000-0000-0000-000000000000'::uuid;")
def downgrade() -> None:
    pass
"#;
        let tree = parse(src);
        let mf = extract_migration(src, &tree, None).unwrap();
        let exec = mf.op_calls.iter().find(|o| o.operation == "execute");
        assert!(exec.is_some(), "execute op should be recorded");
        assert!(
            exec.unwrap().table_name.is_none(),
            "op.execute table_name must be None — raw SQL is not a table name"
        );
    }

    #[test]
    fn index_ops_record_their_table() {
        let src = r#"
from alembic import op
revision = "bcd23456"
down_revision = None
def upgrade() -> None:
    op.create_index("ix_users_email", "users", ["email"])
    op.drop_index("ix_posts_slug", "posts")
def downgrade() -> None:
    op.create_index("ix_a", table_name="accounts", columns=["a"])
    op.drop_index("ix_kw", table_name="accounts")
    op.drop_index("ix_bare")
"#;
        let tree = parse(src);
        let mf = extract_migration(src, &tree, None).unwrap();
        let tables: Vec<(&str, Option<&str>)> = mf
            .op_calls
            .iter()
            .map(|o| (o.operation.as_str(), table_of(o)))
            .collect();
        assert_eq!(
            tables,
            [
                ("create_index", Some("users")),
                ("drop_index", Some("posts")),
                ("create_index", Some("accounts")),
                ("drop_index", Some("accounts")),
                ("drop_index", None),
            ]
        );
        assert_eq!(ref_names(&mf.op_calls[2].column_refs), ["a"]);
    }

    fn ext(body: &str) -> MigrationFile {
        let src = format!(
            "from alembic import op\nimport sqlalchemy as sa\nrevision = \"r1\"\ndown_revision = None\n{body}"
        );
        let tree = parse(&src);
        extract_migration(&src, &tree, None).expect("migration")
    }

    fn find<'a>(mf: &'a MigrationFile, op: &str) -> &'a OpCall {
        mf.op_calls
            .iter()
            .find(|o| o.operation == op)
            .unwrap_or_else(|| panic!("no {op} op in {:?}", mf.op_calls))
    }

    fn table_of(o: &OpCall) -> Option<&str> {
        o.table_name.as_ref().map(|t| t.name.as_str())
    }

    #[test]
    fn op_call_in_assignment_is_collected() {
        let mf = ext("def upgrade():\n    widgets = op.create_table(\"widgets\")\n");
        assert_eq!(table_of(find(&mf, "create_table")), Some("widgets"));
    }

    #[test]
    fn op_calls_in_nested_blocks_are_collected() {
        let mf = ext("def upgrade():\n\
             \x20   if x:\n        op.create_table(\"a\")\n\
             \x20   elif y:\n        op.create_table(\"b\")\n\
             \x20   else:\n        op.create_table(\"c\")\n\
             \x20   try:\n        op.create_table(\"d\")\n\
             \x20   except Exception:\n        op.create_table(\"e\")\n\
             \x20   finally:\n        op.create_table(\"f\")\n\
             \x20   for t in ts:\n        op.create_table(\"g\")\n\
             \x20   while z:\n        op.create_table(\"h\")\n");
        let mut names: Vec<_> = mf.op_calls.iter().filter_map(table_of).collect();
        names.sort();
        assert_eq!(names, ["a", "b", "c", "d", "e", "f", "g", "h"]);
    }

    #[test]
    fn batch_alter_table_records_table_and_batch_ops() {
        let mf = ext("def upgrade():\n\
             \x20   with op.batch_alter_table(\"users\") as batch_op:\n\
             \x20       batch_op.add_column(sa.Column(\"age\", sa.Integer))\n\
             \x20       batch_op.drop_column(\"nick\")\n\
             \x20       batch_op.drop_constraint(None, type_=\"unique\")\n");
        assert_eq!(table_of(find(&mf, "batch_alter_table")), Some("users"));
        let add = find(&mf, "add_column");
        assert_eq!(table_of(add), Some("users"));
        assert_eq!(
            add.column_name.as_ref().map(|c| c.name.as_str()),
            Some("age")
        );
        let drop = find(&mf, "drop_column");
        assert_eq!(table_of(drop), Some("users"));
        assert_eq!(
            drop.column_name.as_ref().map(|c| c.name.as_str()),
            Some("nick")
        );
        let dc = find(&mf, "drop_constraint");
        assert_eq!(table_of(dc), Some("users"));
        assert!(dc.null_constraint_name_range.is_some());
    }

    #[test]
    fn create_foreign_key_records_the_referent_table() {
        let mf = ext("def upgrade():\n\
             \x20   op.create_foreign_key(\"fk\", \"posts\", \"users\", [\"author_id\"], [\"id\"])\n\
             \x20   op.create_foreign_key(\"fk2\", source_table=\"a\", referent_table=\"b\", local_cols=[], remote_cols=[])\n\
             \x20   with op.batch_alter_table(\"c\") as batch_op:\n\
             \x20       batch_op.create_foreign_key(\"fk3\", \"d\", [\"x\"], [\"id\"])\n\
             \x20   op.drop_constraint(\"fk\", \"posts\")\n");
        let fks: Vec<&OpCall> = mf
            .op_calls
            .iter()
            .filter(|o| o.operation == "create_foreign_key")
            .collect();
        let pairs: Vec<(Option<&str>, Option<&str>)> = fks
            .iter()
            .map(|o| {
                (
                    o.table_name.as_ref().map(|t| t.name.as_str()),
                    o.referent_table.as_ref().map(|t| t.name.as_str()),
                )
            })
            .collect();
        assert_eq!(
            pairs,
            [
                (Some("posts"), Some("users")),
                (Some("a"), Some("b")),
                (Some("c"), Some("d"))
            ]
        );
        assert!(find(&mf, "drop_constraint").referent_table.is_none());
    }

    #[test]
    fn keyword_constraint_and_table_args() {
        let mf = ext(
            "def upgrade():\n    op.drop_constraint(constraint_name=\"fk_x\", table_name=\"users\")\n",
        );
        let dc = find(&mf, "drop_constraint");
        assert_eq!(table_of(dc), Some("users"));
        assert!(dc.null_constraint_name_range.is_none());
    }

    #[test]
    fn keyword_none_constraint_name_ranges_over_none_literal() {
        let src = "from alembic import op\nrevision = \"r1\"\ndef upgrade():\n    op.drop_constraint(constraint_name=None, table_name=\"users\")\n";
        let tree = parse(src);
        let mf = extract_migration(src, &tree, None).unwrap();
        let r = find(&mf, "drop_constraint")
            .null_constraint_name_range
            .expect("range");
        let line = src.lines().nth(r.start_line as usize).unwrap();
        let text = &line[r.start_col as usize..r.end_col as usize];
        assert_eq!(text, "None");
    }

    #[test]
    fn list_down_revision_is_multiple() {
        let src = "revision = \"m1\"\ndown_revision = [\"a1\", \"a1x\"]\n";
        let tree = parse(src);
        let mf = extract_migration(src, &tree, None).unwrap();
        match &mf.down_revision {
            DownRevision::Multiple(v) => assert_eq!(v, &["a1", "a1x"]),
            other => panic!("expected Multiple, got {other:?}"),
        }
    }

    #[test]
    fn primary_key_and_exclude_constraints_take_name_first() {
        let mf = ext(
            "def upgrade():\n    op.create_primary_key(None, \"users\", [\"id\"])\n    op.create_exclude_constraint(\"ex_x\", \"rooms\")\n",
        );
        let pk = find(&mf, "create_primary_key");
        assert_eq!(table_of(pk), Some("users"));
        assert!(pk.null_constraint_name_range.is_some());
        let ex = find(&mf, "create_exclude_constraint");
        assert_eq!(table_of(ex), Some("rooms"));
        assert!(ex.null_constraint_name_range.is_none());
    }

    #[test]
    fn add_column_records_column_from_column_call() {
        let mf = ext(
            "def upgrade():\n    op.add_column(\"t\", sa.Column(\"name\", sa.String()))\n    op.add_column(\"t\", Column(\"other\", sa.String()))\n",
        );
        let names: Vec<_> = mf
            .op_calls
            .iter()
            .filter_map(|o| o.column_name.as_ref().map(|c| c.name.as_str()))
            .collect();
        assert_eq!(names, ["name", "other"]);
    }

    #[test]
    fn message_requires_first_statement_docstring() {
        let src = "from alembic import op\n\"\"\"not a docstring\"\"\"\nrevision = \"r1\"\n";
        let tree = parse(src);
        let mf = extract_migration(src, &tree, Some("abc123_add_users")).unwrap();
        assert_eq!(mf.message.as_deref(), Some("add users"));
        let mf = extract_migration(src, &tree, None).unwrap();
        assert_eq!(mf.message, None);
    }

    #[test]
    fn message_prefers_docstring_over_slug() {
        let src = "\"\"\"real msg\"\"\"\nrevision = \"r1\"\n";
        let tree = parse(src);
        let mf = extract_migration(src, &tree, Some("abc123_add_users")).unwrap();
        assert_eq!(mf.message.as_deref(), Some("real msg"));
    }

    #[test]
    fn branch_labels_and_depends_on_are_extracted() {
        let src = "revision = \"r1\"\nbranch_labels = (\"x\", \"y\")\ndepends_on = \"z\"\n";
        let tree = parse(src);
        let mf = extract_migration(src, &tree, None).unwrap();
        assert_eq!(mf.branch_labels, ["x", "y"]);
        assert_eq!(mf.depends_on, ["z"]);
        let src = "revision = \"r1\"\nbranch_labels = None\ndepends_on = None\n";
        let tree = parse(src);
        let mf = extract_migration(src, &tree, None).unwrap();
        assert!(mf.branch_labels.is_empty() && mf.depends_on.is_empty());
    }

    // ── REQ-EXTRACT-12 / REQ-ALM-12 ───────────────────────────────────────────

    fn ext_raw(src: &str) -> MigrationFile {
        let tree = parse(src);
        extract_migration(src, &tree, None).expect("migration")
    }

    fn col_names(o: &OpCall) -> Vec<&str> {
        o.columns.iter().map(|c| c.name.as_str()).collect()
    }

    fn slice(src: &str, r: crate::model::types::Range) -> &str {
        assert_eq!(r.start_line, r.end_line);
        let line = src.lines().nth(r.start_line as usize).expect("line");
        &line[r.start_col as usize..r.end_col as usize]
    }

    #[test]
    fn req_alm_12_create_table_columns_and_revision_refs() {
        let src = "from alembic import op\nimport sqlalchemy as sa\nfrom sqlalchemy import Column\nrevision = \"r1\"\ndef upgrade():\n    op.create_table(\"t\", sa.Column(\"a\", sa.Integer), Column(\"b\", sa.String), sa.PrimaryKeyConstraint(\"a\"), sa.Index(\"ix\", \"b\"), schema=\"s\")\n";
        let mf = ext_raw(src);
        let op = find(&mf, "create_table");
        assert_eq!(col_names(op), ["a", "b"]);
        assert!(!op.opaque_columns);
        assert_eq!(slice(src, op.columns[0].range), "a");
        assert_eq!(slice(src, op.columns[1].range), "b");
    }

    #[test]
    fn create_table_aliased_column_import_counts() {
        let src = "from alembic import op\nfrom sqlalchemy import Column as C, ForeignKeyConstraint as FK\nrevision = \"r1\"\ndef upgrade():\n    op.create_table(\"t\", C(\"a\"), FK([\"a\"], [\"u.id\"]))\n";
        let mf = ext_raw(src);
        let op = find(&mf, "create_table");
        assert_eq!(col_names(op), ["a"]);
        assert!(!op.opaque_columns);
    }

    #[test]
    fn create_table_star_cols_variable_and_helper_are_opaque() {
        for arg in [
            "*cols",
            "extra",
            "make_col(\"z\")",
            "sa.Column(name_var)",
            "sa.Column(*a)",
        ] {
            let mf = ext(&format!(
                "def upgrade():\n    op.create_table(\"t\", sa.Column(\"a\"), {arg})\n"
            ));
            let op = find(&mf, "create_table");
            assert!(op.opaque_columns, "{arg} should be opaque");
        }
        let mf = ext("def upgrade():\n    op.create_table(\"t\", sa.Column(\"a\"), *cols)\n");
        assert_eq!(col_names(find(&mf, "create_table")), ["a"]);
    }

    #[test]
    fn create_table_assigned_and_nested_columns() {
        let mf = ext(
            "def upgrade():\n    if True:\n        t = op.create_table(\"t\", sa.Column(\"a\"))\n",
        );
        assert_eq!(col_names(find(&mf, "create_table")), ["a"]);
    }

    #[test]
    fn non_create_table_ops_have_no_columns() {
        let mf = ext("def upgrade():\n    op.add_column(\"t\", sa.Column(\"c\"))\n");
        let op = find(&mf, "add_column");
        assert!(op.columns.is_empty() && !op.opaque_columns);
        assert_eq!(op.column_name.as_ref().map(|c| c.name.as_str()), Some("c"));
    }

    #[test]
    fn batch_add_column_records_column() {
        let mf = ext(
            "def upgrade():\n    with op.batch_alter_table(\"t\") as batch_op:\n        batch_op.add_column(sa.Column(\"c\", sa.Integer))\n        batch_op.drop_column(\"d\")\n",
        );
        let add = find(&mf, "add_column");
        assert_eq!(col_names(add), ["c"]);
        assert_eq!(table_of(add), Some("t"));
        assert!(find(&mf, "drop_column").columns.is_empty());
    }

    #[test]
    fn alter_column_new_column_name_literal_only() {
        let mf = ext("def upgrade():\n    op.alter_column(\"t\", \"a\", new_column_name=\"b\")\n");
        let op = find(&mf, "alter_column");
        assert_eq!(
            op.new_column_name.as_ref().map(|c| c.name.as_str()),
            Some("b")
        );
        let mf = ext("def upgrade():\n    op.alter_column(\"t\", \"a\", new_column_name=nm)\n");
        assert!(find(&mf, "alter_column").new_column_name.is_none());
        let mf = ext("def upgrade():\n    op.alter_column(\"t\", \"a\", nullable=True)\n");
        assert!(find(&mf, "alter_column").new_column_name.is_none());
    }

    #[test]
    fn down_revision_refs_single_tuple_list_annotated() {
        let src = "revision = \"r1\"\ndown_revision = \"abc\"\n";
        let mf = ext_raw(src);
        assert_eq!(mf.down_revision_refs.len(), 1);
        assert_eq!(mf.down_revision_refs[0].id, "abc");
        assert_eq!(slice(src, mf.down_revision_refs[0].range), "abc");

        let src = "revision = \"r1\"\ndown_revision = (\"ab\", 'cd')\n";
        let mf = ext_raw(src);
        let ids: Vec<_> = mf
            .down_revision_refs
            .iter()
            .map(|r| r.id.as_str())
            .collect();
        assert_eq!(ids, ["ab", "cd"]);
        assert_eq!(slice(src, mf.down_revision_refs[1].range), "cd");

        let src = "revision = \"r1\"\ndown_revision = [\"ab\", \"cd\"]\n";
        let mf = ext_raw(src);
        assert_eq!(mf.down_revision_refs.len(), 2);
        assert_eq!(slice(src, mf.down_revision_refs[0].range), "ab");

        let src = "from typing import Union, Sequence\nrevision: str = \"r1\"\ndown_revision: Union[str, Sequence[str], None] = \"abc\"\n";
        let mf = ext_raw(src);
        assert_eq!(mf.revision.as_deref(), Some("r1"));
        assert!(matches!(&mf.down_revision, DownRevision::Single(s) if s == "abc"));
        assert_eq!(mf.down_revision_refs.len(), 1);
        assert_eq!(slice(src, mf.down_revision_refs[0].range), "abc");
    }

    #[test]
    fn down_revision_refs_none_and_non_literal_skipped() {
        let mf = ext_raw("revision = \"r1\"\ndown_revision = None\n");
        assert!(mf.down_revision_refs.is_empty());
        let src =
            "revision = \"r1\"\nPARENT = \"x\"\ndown_revision = (\"ab\", PARENT, f\"{PARENT}\")\n";
        let mf = ext_raw(src);
        let ids: Vec<_> = mf
            .down_revision_refs
            .iter()
            .map(|r| r.id.as_str())
            .collect();
        assert_eq!(ids, ["ab"]);
        let mf = ext_raw("revision = \"r1\"\ndown_revision = PARENT\n");
        assert!(mf.down_revision_refs.is_empty());
    }

    #[test]
    fn depends_on_refs_shapes() {
        let src = "revision = \"r1\"\ndepends_on = \"dep1\"\n";
        let mf = ext_raw(src);
        assert_eq!(mf.depends_on_refs.len(), 1);
        assert_eq!(slice(src, mf.depends_on_refs[0].range), "dep1");

        let src = "from typing import Union, Sequence\nrevision = \"r1\"\ndepends_on: Union[str, Sequence[str], None] = (\"d1\", \"d2\")\n";
        let mf = ext_raw(src);
        let ids: Vec<_> = mf.depends_on_refs.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["d1", "d2"]);
        assert_eq!(slice(src, mf.depends_on_refs[1].range), "d2");

        let mf = ext_raw("revision = \"r1\"\ndepends_on = None\n");
        assert!(mf.depends_on_refs.is_empty());
    }

    // ── Column-list strings and FK references inside ops ─────────────────────

    fn ref_names(cols: &[OpColumn]) -> Vec<&str> {
        cols.iter().map(|c| c.name.as_str()).collect()
    }

    fn src_of(body: &str) -> String {
        format!("from alembic import op\nimport sqlalchemy as sa\nrevision = \"r1\"\n{body}")
    }

    #[test]
    fn create_foreign_key_records_local_and_remote_columns() {
        let src = src_of(
            "def upgrade():\n    op.create_foreign_key(None, \"mobile_profiles\", \"proxies\", [\"proxy_id\"], [\"id\"])\n",
        );
        let mf = ext_raw(&src);
        let fk = find(&mf, "create_foreign_key");
        assert_eq!(table_of(fk), Some("mobile_profiles"));
        assert_eq!(ref_names(&fk.column_refs), ["proxy_id"]);
        assert_eq!(ref_names(&fk.remote_columns), ["id"]);
        assert_eq!(slice(&src, fk.column_refs[0].range), "proxy_id");
        assert_eq!(slice(&src, fk.remote_columns[0].range), "id");
    }

    #[test]
    fn create_foreign_key_keyword_and_batch_forms_record_columns() {
        let src = src_of(
            "def upgrade():\n    op.create_foreign_key(\"fk\", \"posts\", \"users\", local_cols=[\"a\"], remote_cols=[\"b\"])\n    with op.batch_alter_table(\"posts\") as batch_op:\n        batch_op.create_foreign_key(\"fk\", \"users\", [\"uid\"], [\"id\"])\n",
        );
        let mf = ext_raw(&src);
        let fks: Vec<(Vec<&str>, Vec<&str>)> = mf
            .op_calls
            .iter()
            .filter(|o| o.operation == "create_foreign_key")
            .map(|o| (ref_names(&o.column_refs), ref_names(&o.remote_columns)))
            .collect();
        assert_eq!(fks, [(vec!["a"], vec!["b"]), (vec!["uid"], vec!["id"])]);
        let batch = mf
            .op_calls
            .iter()
            .rfind(|o| o.operation == "create_foreign_key")
            .expect("batch fk");
        assert_eq!(table_of(batch), Some("posts"));
        assert_eq!(slice(&src, batch.column_refs[0].range), "uid");
    }

    #[test]
    fn index_unique_and_primary_key_ops_record_column_refs() {
        let src = src_of(
            "def upgrade():\n    op.create_index(\"ix_t_a\", \"t\", [\"a\", \"b\"])\n    op.create_unique_constraint(\"uq\", \"t\", [\"a\"])\n    op.create_primary_key(\"pk\", \"t\", columns=(\"id\",))\n    with op.batch_alter_table(\"bt\") as batch_op:\n        batch_op.create_index(\"ix_bt_c\", [\"c\"])\n        batch_op.create_unique_constraint(\"uq_bt\", [\"d\", sa.text(\"lower(e)\")])\n",
        );
        let mf = ext_raw(&src);
        let got: Vec<(&str, Option<&str>, Vec<&str>)> = mf
            .op_calls
            .iter()
            .filter(|o| o.operation != "batch_alter_table")
            .map(|o| (o.operation.as_str(), table_of(o), ref_names(&o.column_refs)))
            .collect();
        assert_eq!(
            got,
            [
                ("create_index", Some("t"), vec!["a", "b"]),
                ("create_unique_constraint", Some("t"), vec!["a"]),
                ("create_primary_key", Some("t"), vec!["id"]),
                ("create_index", Some("bt"), vec!["c"]),
                ("create_unique_constraint", Some("bt"), vec!["d"]),
            ]
        );
        let ix = find(&mf, "create_index");
        assert_eq!(slice(&src, ix.column_refs[1].range), "b");
        assert!(ix.remote_columns.is_empty() && ix.foreign_keys.is_empty());
    }

    #[test]
    fn create_table_records_constraint_columns_and_foreign_keys() {
        let src = src_of(
            "def upgrade():\n    op.create_table(\"posts\", sa.Column(\"author_id\", sa.Integer(), sa.ForeignKey(\"users.id\")), sa.ForeignKeyConstraint([\"editor_id\"], [\"users.id\"]), sa.UniqueConstraint(\"slug\"))\n",
        );
        let mf = ext_raw(&src);
        let op = find(&mf, "create_table");
        assert_eq!(col_names(op), ["author_id"]);
        assert!(!op.opaque_columns);
        assert_eq!(ref_names(&op.column_refs), ["editor_id", "slug"]);
        assert_eq!(slice(&src, op.column_refs[0].range), "editor_id");
        assert_eq!(op.foreign_keys.len(), 2);
        for fk in &op.foreign_keys {
            assert_eq!((fk.table.as_str(), fk.column.as_str()), ("users", "id"));
            let (t, c) = fk.halves.expect("verbatim halves");
            assert_eq!((slice(&src, t), slice(&src, c)), ("users", "id"));
        }
    }

    #[test]
    fn create_table_constraint_keywords_index_name_and_aliases() {
        let src = "from alembic import op\nfrom sqlalchemy import Column as C, ForeignKey as FKey, ForeignKeyConstraint, Index, PrimaryKeyConstraint\nrevision = \"r1\"\ndef upgrade():\n    op.create_table(\"t\", C(\"a\", FKey(\"u.id\")), ForeignKeyConstraint(columns=[\"b\"], refcolumns=[\"v.id\"]), PrimaryKeyConstraint(\"a\", \"b\"), Index(\"ix_t_c\", \"c\"), sa.CheckConstraint(\"a > 0\"))\n";
        let mf = ext_raw(src);
        let op = find(&mf, "create_table");
        assert!(!op.opaque_columns);
        assert_eq!(ref_names(&op.column_refs), ["b", "a", "b", "c"]);
        let fks: Vec<(&str, &str)> = op
            .foreign_keys
            .iter()
            .map(|f| (f.table.as_str(), f.column.as_str()))
            .collect();
        assert_eq!(fks, [("u", "id"), ("v", "id")]);
    }

    #[test]
    fn add_column_records_foreign_keys() {
        let src = src_of(
            "def upgrade():\n    op.add_column(\"posts\", sa.Column(\"author_id\", sa.Integer, sa.ForeignKey(\"users.id\")))\n    with op.batch_alter_table(\"posts\") as batch_op:\n        batch_op.add_column(sa.Column(\"editor_id\", sa.ForeignKey(\"accounts.uid\")))\n",
        );
        let mf = ext_raw(&src);
        let fks: Vec<(&str, &str)> = mf
            .op_calls
            .iter()
            .flat_map(|o| &o.foreign_keys)
            .map(|f| (f.table.as_str(), f.column.as_str()))
            .collect();
        assert_eq!(fks, [("users", "id"), ("accounts", "uid")]);
        let fk = &find(&mf, "add_column").foreign_keys[0];
        let (t, c) = fk.halves.expect("verbatim halves");
        assert_eq!((slice(&src, t), slice(&src, c)), ("users", "id"));
        assert!(find(&mf, "add_column").column_refs.is_empty());
    }
}
