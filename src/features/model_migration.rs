/// F20 — Model ↔ migration-history consistency (SQLA-I705 / SQLA-I706, both off by default).
///
/// Compares the models with the *source text* of the migration history through a static
/// "migration schema ledger" built from `OpCall`s: what migrations ever create, never what a
/// database holds (ADR-004, ADR-011). Presence over the whole history: drops and renames are
/// not subtracted. Whenever the history is not fully readable the rules stay silent (P4).
///
///   I705 model-table-never-migrated   — no `create_table` for the model's table
///   I706 model-column-never-migrated  — no `create_table` column / `add_column` / rename target
///
/// The ledger is built once per pass 2 ([`Ledger::build`]) and shared by every model file;
/// `check_file` is the one-shot convenience used by tests and single-file callers.
use std::collections::{HashMap, HashSet};

use tower_lsp_server::ls_types::{
    Diagnostic, DiagnosticRelatedInformation, DiagnosticSeverity, Location, NumberOrString,
    Position, Range, Uri,
};
use tree_sitter::{Node, Point, Tree};

use crate::{
    alembic::OpCall,
    model::types::{self, Column, Model},
    parsing::python::{node_text, ts_range},
    state::WorkspaceState,
};

// ── Helpers ───────────────────────────────────────────────────────────────────

fn to_lsp(r: types::Range) -> Range {
    Range {
        start: Position {
            line: r.start_line,
            character: r.start_col,
        },
        end: Position {
            line: r.end_line,
            character: r.end_col,
        },
    }
}

fn diag(
    code: &str,
    message: String,
    r: types::Range,
    related: Option<Vec<DiagnosticRelatedInformation>>,
) -> Diagnostic {
    Diagnostic {
        range: to_lsp(r),
        severity: Some(DiagnosticSeverity::INFORMATION),
        code: Some(NumberOrString::String(code.to_string())),
        source: Some("sqlalchemy-lsp".to_string()),
        message,
        related_information: related,
        ..Default::default()
    }
}

/// A table name without its schema prefix (`s.t` → `t`): `schema=` never takes part in matching.
fn bare(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name)
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// `needle` (lowercase) occurs in `haystack` (lowercase) as a whole word.
fn mentions_word(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let mut from = 0;
    while let Some(pos) = haystack[from..].find(needle) {
        let start = from + pos;
        let end = start + needle.len();
        let before_ok = haystack[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !is_word_char(c));
        let after_ok = haystack[end..]
            .chars()
            .next()
            .is_none_or(|c| !is_word_char(c));
        if before_ok && after_ok {
            return true;
        }
        // Advance one character past the match start (needle may start with a multibyte char).
        from = start + haystack[start..].chars().next().map_or(1, |c| c.len_utf8());
    }
    false
}

// ── Tree helpers ──────────────────────────────────────────────────────────────

fn point(line: u32, col: u32) -> Point {
    Point {
        row: line as usize,
        column: col as usize,
    }
}

/// The smallest node spanning `range`.
fn node_at<'t>(root: Node<'t>, range: types::Range) -> Option<Node<'t>> {
    root.descendant_for_point_range(
        point(range.start_line, range.start_col),
        point(range.end_line, range.end_col),
    )
}

/// The `call` node whose span is `range` (an `OpCall::full_range`).
fn call_at<'t>(root: Node<'t>, range: types::Range) -> Option<Node<'t>> {
    let mut n = node_at(root, range)?;
    loop {
        if n.kind() == "call" {
            return Some(n);
        }
        n = n.parent()?;
    }
}

/// Positional arguments of a call (keywords and comments skipped).
fn positional_args<'t>(call: Node<'t>) -> Vec<Node<'t>> {
    let Some(args) = call.child_by_field_name("arguments") else {
        return Vec::new();
    };
    let mut c = args.walk();
    args.named_children(&mut c)
        .filter(|n| !matches!(n.kind(), "comment" | "keyword_argument"))
        .collect()
}

/// A string literal's text (quotes included) — `None` for an f-string with interpolation or any
/// non-string node.
fn literal_text(node: Node, bytes: &[u8]) -> Option<String> {
    let plain = |n: Node| {
        let mut c = n.walk();
        let interpolated = n
            .named_children(&mut c)
            .any(|ch| ch.kind() == "interpolation");
        !interpolated
    };
    match node.kind() {
        "string" if plain(node) => Some(node_text(node, bytes).to_string()),
        "concatenated_string" => {
            let mut c = node.walk();
            let parts: Vec<Node> = node.named_children(&mut c).collect();
            parts
                .iter()
                .all(|p| p.kind() == "string" && plain(*p))
                .then(|| node_text(node, bytes).to_string())
        }
        _ => None,
    }
}

/// The content of a plain string literal (`"t"` → `t`).
fn string_content(node: Node, bytes: &[u8]) -> Option<String> {
    if node.kind() != "string" {
        return None;
    }
    let text = literal_text(node, bytes)?;
    let text = text.trim_start_matches(|c: char| c.is_ascii_alphabetic());
    Some(text.trim_matches(|c| c == '"' || c == '\'').to_string())
}

/// A `.create_all(...)` / `.reflect(...)` call anywhere under `node`.
fn has_metadata_call(node: Node, bytes: &[u8]) -> bool {
    if node.kind() == "call" {
        let is_target = node
            .child_by_field_name("function")
            .filter(|f| f.kind() == "attribute")
            .and_then(|f| f.child_by_field_name("attribute"))
            .is_some_and(|a| matches!(node_text(a, bytes), "create_all" | "reflect"));
        if is_target {
            return true;
        }
    }
    let mut c = node.walk();
    node.children(&mut c).any(|ch| has_metadata_call(ch, bytes))
}

/// An `ERROR`/missing node that touches an `op.*` call: its own text mentions `op.`, or it sits
/// inside `upgrade()`/`downgrade()`.
fn has_op_error(node: Node, bytes: &[u8]) -> bool {
    if !node.has_error() {
        return false;
    }
    if node.is_error() || node.is_missing() {
        let host = if node.is_missing() {
            node.parent().unwrap_or(node)
        } else {
            node
        };
        if node_text(host, bytes).contains("op.") {
            return true;
        }
        let mut up = node.parent();
        while let Some(p) = up {
            if p.kind() == "function_definition" {
                let name = p.child_by_field_name("name").map(|n| node_text(n, bytes));
                if matches!(name, Some("upgrade" | "downgrade")) {
                    return true;
                }
            }
            up = p.parent();
        }
        return false;
    }
    let mut c = node.walk();
    node.children(&mut c).any(|ch| has_op_error(ch, bytes))
}

// ── Ledger (REQ-MMC-01) ───────────────────────────────────────────────────────

/// What the migration history ever creates or touches, derived from `OpCall`s and rebuilt with
/// the index; never persisted.
#[derive(Debug, Default)]
pub struct Ledger {
    /// At least one migration with an extracted `revision` exists.
    has_history: bool,
    created_tables: HashSet<String>,
    known_columns: HashMap<String, HashSet<String>>,
    /// Table → one location per migration that names it (the first naming call).
    touched_tables: HashMap<String, Vec<(Uri, types::Range)>>,
    opaque_tables: HashSet<String>,
    opaque_all: bool,
    /// Lowercased literal arguments of `op.execute(...)`.
    execute_texts: Vec<String>,
}

impl Ledger {
    /// Fold every migration file of `state` into a ledger.
    pub fn build(state: &WorkspaceState) -> Self {
        let mut ledger = Ledger::default();
        let mut uris: Vec<Uri> = state
            .migration_files
            .iter()
            .map(|e| e.key().clone())
            .collect();
        uris.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        for uri in uris {
            // Clone out of the map: tree_for/file_sources lock other maps.
            let Some(mf) = state.migration_files.get(&uri).map(|m| m.clone()) else {
                continue;
            };
            if mf.revision.is_some() {
                ledger.has_history = true;
            }
            let source = state.file_sources.get(&uri).map(|s| s.clone());
            let tree = state.tree_for(&uri);
            ledger.fold_text_signals(source.as_deref(), tree.as_ref());
            for op in &mf.op_calls {
                ledger.fold_op(&uri, op, source.as_deref(), tree.as_ref());
            }
        }
        ledger
    }

    /// File-level silence signals: broken parse next to an `op.*` call, `create_all`/`reflect`.
    fn fold_text_signals(&mut self, source: Option<&str>, tree: Option<&Tree>) {
        let (Some(source), Some(tree)) = (source, tree) else {
            return;
        };
        let bytes = source.as_bytes();
        let root = tree.root_node();
        if has_op_error(root, bytes) {
            self.opaque_all = true;
        }
        if (source.contains("create_all") || source.contains("reflect"))
            && has_metadata_call(root, bytes)
        {
            self.opaque_all = true;
        }
    }

    fn fold_op(&mut self, uri: &Uri, op: &OpCall, source: Option<&str>, tree: Option<&Tree>) {
        let table = op.table_name.as_ref().map(|t| bare(&t.name).to_string());
        if let Some(t) = &op.table_name {
            let entry = self
                .touched_tables
                .entry(bare(&t.name).to_string())
                .or_default();
            if entry.last().is_none_or(|(u, _)| u != uri) {
                entry.push((uri.clone(), t.range));
            }
        }
        match op.operation.as_str() {
            "execute" => self.fold_execute(op, source, tree),
            "bulk_insert" => self.opaque_all = true,
            "create_table" => match &table {
                Some(t) => {
                    self.created_tables.insert(t.clone());
                    let cols = self.known_columns.entry(t.clone()).or_default();
                    cols.extend(op.columns.iter().map(|c| c.name.clone()));
                    if op.opaque_columns {
                        self.opaque_tables.insert(t.clone());
                    }
                }
                // A table the extractor could not name: anything may have been created.
                None => self.opaque_all = true,
            },
            "add_column" => {
                let names: Vec<String> = op
                    .columns
                    .iter()
                    .map(|c| c.name.clone())
                    .chain(op.column_name.iter().map(|c| c.name.clone()))
                    .collect();
                match &table {
                    Some(t) => self
                        .known_columns
                        .entry(t.clone())
                        .or_default()
                        .extend(names),
                    None if !names.is_empty() => self.opaque_all = true,
                    None => {}
                }
            }
            "alter_column" => {
                if let (Some(t), Some(new)) = (&table, &op.new_column_name) {
                    self.known_columns
                        .entry(t.clone())
                        .or_default()
                        .insert(new.name.clone());
                }
            }
            "rename_table" => self.fold_rename_table(op, table.as_deref(), source, tree),
            _ => {}
        }
    }

    /// `op.execute("...")`: a literal makes only the tables it mentions opaque; anything else
    /// makes the whole history opaque.
    fn fold_execute(&mut self, op: &OpCall, source: Option<&str>, tree: Option<&Tree>) {
        let text = match (source, tree) {
            (Some(source), Some(tree)) => call_at(tree.root_node(), op.full_range)
                .and_then(|call| positional_args(call).into_iter().next())
                .and_then(|arg| literal_text(arg, source.as_bytes())),
            _ => None,
        };
        match text {
            Some(t) => self.execute_texts.push(t.to_lowercase()),
            None => self.opaque_all = true,
        }
    }

    /// `op.rename_table("old", "new")`: `new` now exists courtesy of a migration and carries the
    /// columns `old` was known to have.
    fn fold_rename_table(
        &mut self,
        op: &OpCall,
        old: Option<&str>,
        source: Option<&str>,
        tree: Option<&Tree>,
    ) {
        let new_name = match (source, tree) {
            (Some(source), Some(tree)) => call_at(tree.root_node(), op.full_range)
                .and_then(|call| positional_args(call).get(1).copied())
                .and_then(|arg| string_content(arg, source.as_bytes())),
            _ => None,
        };
        match new_name {
            Some(n) => {
                let n = bare(&n).to_string();
                self.created_tables.insert(n.clone());
                let inherited = old
                    .and_then(|o| self.known_columns.get(o).cloned())
                    .unwrap_or_default();
                self.known_columns
                    .entry(n.clone())
                    .or_default()
                    .extend(inherited);
                if old.is_some_and(|o| self.opaque_tables.contains(o)) {
                    self.opaque_tables.insert(n);
                }
            }
            None => self.opaque_all = true,
        }
    }

    /// No rule may fire for `table` (REQ-MMC-05 conditions 1–3).
    fn silent_for(&self, table: &str) -> bool {
        self.opaque_all
            || self.opaque_tables.contains(table)
            || self
                .execute_texts
                .iter()
                .any(|t| mentions_word(t, &table.to_lowercase()))
    }
}

// ── Model side ────────────────────────────────────────────────────────────────

/// What the class body says about its table.
struct ClassTable {
    /// `__table__ = Table(...)` or a `@declared_attr __table__`: a Core model.
    core: bool,
    /// Range of the `__tablename__ = "literal"` string.
    literal: Option<types::Range>,
}

fn class_table(tree: &Tree, bytes: &[u8], model: &Model) -> ClassTable {
    let mut info = ClassTable {
        core: false,
        literal: None,
    };
    let Some(class) = node_at(tree.root_node(), model.name_range)
        .and_then(|n| n.parent())
        .filter(|p| p.kind() == "class_definition")
    else {
        return info;
    };
    let Some(body) = class.child_by_field_name("body") else {
        return info;
    };
    let mut c = body.walk();
    for stmt in body.named_children(&mut c) {
        if stmt.kind() == "decorated_definition" {
            let name = stmt
                .child_by_field_name("definition")
                .and_then(|d| d.child_by_field_name("name"))
                .map(|n| node_text(n, bytes));
            if name == Some("__table__") {
                info.core = true;
            }
            continue;
        }
        let inner = if stmt.kind() == "expression_statement" {
            stmt.named_child(0).unwrap_or(stmt)
        } else {
            stmt
        };
        if inner.kind() != "assignment" {
            continue;
        }
        let Some(left) = inner.child_by_field_name("left") else {
            continue;
        };
        match node_text(left, bytes) {
            "__table__" => info.core = true,
            "__tablename__" => {
                info.literal = inner
                    .child_by_field_name("right")
                    .filter(|r| r.kind() == "string")
                    .map(ts_range);
            }
            _ => {}
        }
    }
    info
}

/// `column_property(...)` attributes are mapped expressions, not table columns.
fn is_column_property(tree: &Tree, bytes: &[u8], col: &Column) -> bool {
    node_at(tree.root_node(), col.full_range)
        .is_some_and(|n| node_text(n, bytes).contains("column_property("))
}

// ── Public entry points ───────────────────────────────────────────────────────

/// `SQLA-I705`/`SQLA-I706` findings for the models of `uri`, building the ledger on the spot
/// (tests only; pass 2 builds the ledger once and calls [`check_file_with`] per file).
#[cfg(test)]
pub fn check_file(uri: &Uri, state: &WorkspaceState) -> Vec<Diagnostic> {
    check_file_with(uri, state, &Ledger::build(state))
}

/// `SQLA-I705`/`SQLA-I706` findings for the models of `uri` against an already built `ledger`.
pub fn check_file_with(uri: &Uri, state: &WorkspaceState, ledger: &Ledger) -> Vec<Diagnostic> {
    if !ledger.has_history || ledger.opaque_all {
        return Vec::new();
    }
    let Some(mut models) = state.file_models.get(uri).map(|m| m.clone()) else {
        return Vec::new();
    };
    models.sort_by_key(|m| (m.name_range.start_line, m.name_range.start_col));
    let tree = state.tree_for(uri);
    let source = state.file_sources.get(uri).map(|s| s.clone());

    let mut out = Vec::new();
    for model in &models {
        let Some(table) = model.table_name.as_deref().map(bare) else {
            continue;
        };
        if ledger.silent_for(table) {
            continue;
        }
        let never_created = !ledger.created_tables.contains(table);
        let touched = ledger.touched_tables.get(table);
        let known = ledger.known_columns.get(table);

        let mut columns: Vec<&Column> = Vec::new();
        if !never_created || touched.is_some() {
            columns = model
                .columns
                .values()
                .filter(|c| c.origin.is_none())
                .filter(|c| !known.is_some_and(|k| k.contains(c.db_name())))
                .collect();
            if let (Some(tree), Some(source)) = (&tree, &source) {
                columns.retain(|c| !is_column_property(tree, source.as_bytes(), c));
            }
            columns.sort_by_key(|c| (c.name_range.start_line, c.name_range.start_col));
        }
        if !never_created && columns.is_empty() {
            continue;
        }

        let info = match (&tree, &source) {
            (Some(tree), Some(source)) => class_table(tree, source.as_bytes(), model),
            _ => ClassTable {
                core: false,
                literal: None,
            },
        };
        if info.core {
            continue;
        }

        if never_created {
            let related = touched.map(|list| {
                list.iter()
                    .map(|(u, r)| DiagnosticRelatedInformation {
                        location: Location {
                            uri: u.clone(),
                            range: to_lsp(*r),
                        },
                        message: format!("Migration alters table `{table}`"),
                    })
                    .collect()
            });
            out.push(diag(
                "SQLA-I705",
                format!("Table `{table}` is never created by any migration"),
                info.literal.unwrap_or(model.name_range),
                related,
            ));
        }
        for col in columns {
            out.push(diag(
                "SQLA-I706",
                format!(
                    "Column `{table}.{}` is never created by any migration (no create_table column or add_column)",
                    col.db_name()
                ),
                col.name_range,
                None,
            ));
        }
    }
    crate::util::findings::sort_findings(&mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        alembic::extractor::extract_migration,
        config::{DiagnosticsConfig, filter_diagnostics, is_code_enabled},
        parsing::extractor::extract_classes,
    };

    fn parse(src: &str) -> Tree {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .expect("load python grammar");
        parser.parse(src, None).expect("parse")
    }

    const MODEL_HDR: &str = "from sqlalchemy import String\nfrom sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column\n\n\nclass Base(DeclarativeBase):\n    pass\n\n\n";

    fn add_models(state: &WorkspaceState, path: &str, body: &str) -> Uri {
        let src = format!("{MODEL_HDR}{body}");
        let tree = parse(&src);
        let uri: Uri = format!("file://{path}").parse().expect("uri");
        let (models, mixins) = extract_classes(&src, &tree, &dashmap::DashMap::new());
        state.file_sources.insert(uri.clone(), src);
        state.update_file(&uri, models);
        state.update_mixins(&uri, mixins);
        uri
    }

    /// A migration file: `revision` header + `body` indented inside `def upgrade():`.
    fn add_migration(state: &WorkspaceState, name: &str, rev: &str, upgrade: &str) -> Uri {
        let src = format!(
            "from alembic import op\nimport sqlalchemy as sa\nfrom sqlalchemy import Column\n\nrevision = \"{rev}\"\ndown_revision = None\n\n\ndef upgrade():\n{upgrade}"
        );
        add_migration_src(state, name, &src)
    }

    fn add_migration_src(state: &WorkspaceState, name: &str, src: &str) -> Uri {
        let tree = parse(src);
        let uri: Uri = format!("file:///m/{name}.py").parse().expect("uri");
        let mf = extract_migration(src, &tree, Some(name)).expect("migration");
        state.file_sources.insert(uri.clone(), src.to_string());
        state.update_migration(&uri, mf);
        uri
    }

    const POSTS: &str = "    op.create_table(\n        \"posts\",\n        sa.Column(\"id\", sa.Integer, primary_key=True),\n        sa.Column(\"title\", sa.String),\n    )\n";

    const POST_MODEL: &str = "class Post(Base):\n    __tablename__ = \"posts\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    title: Mapped[str]\n";

    fn codes_of(diags: &[Diagnostic]) -> Vec<String> {
        diags
            .iter()
            .filter_map(|d| match &d.code {
                Some(NumberOrString::String(s)) => Some(s.clone()),
                _ => None,
            })
            .collect()
    }

    fn pos(line: u32, ch: u32) -> Position {
        Position {
            line,
            character: ch,
        }
    }

    // ── REQ-MMC-01: ledger ────────────────────────────────────────────────────

    #[test]
    fn req_mmc_01_ledger_folds_create_add_batch_and_rename() {
        let state = WorkspaceState::new();
        add_migration(
            &state,
            "0001",
            "r1",
            "    op.create_table(\"posts\", sa.Column(\"id\", sa.Integer), sa.PrimaryKeyConstraint(\"id\"), schema=\"s\")\n    op.add_column(\"posts\", sa.Column(\"slug\", sa.String))\n    with op.batch_alter_table(\"posts\") as batch_op:\n        batch_op.add_column(sa.Column(\"views\", sa.Integer))\n    op.alter_column(\"posts\", \"title\", new_column_name=\"headline\")\n    op.drop_column(\"posts\", \"gone\")\n    op.create_index(\"ix\", \"posts\", [\"id\"])\n",
        );
        let l = Ledger::build(&state);
        assert!(l.has_history);
        assert!(l.created_tables.contains("posts"));
        let mut cols: Vec<&str> = l.known_columns["posts"]
            .iter()
            .map(String::as_str)
            .collect();
        cols.sort_unstable();
        assert_eq!(cols, ["headline", "id", "slug", "views"]);
        assert!(l.touched_tables.contains_key("posts"));
        assert!(!l.opaque_all && l.opaque_tables.is_empty());
    }

    #[test]
    fn req_mmc_01_dotted_schema_is_stripped_and_names_are_case_sensitive() {
        let state = WorkspaceState::new();
        add_migration(
            &state,
            "0001",
            "r1",
            "    op.create_table(\"s.posts\", sa.Column(\"id\", sa.Integer))\n",
        );
        let uri = add_models(
            &state,
            "/p/models.py",
            "class Post(Base):\n    __tablename__ = \"posts\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    ID: Mapped[int]\n",
        );
        let diags = check_file(&uri, &state);
        assert_eq!(codes_of(&diags), ["SQLA-I706"]);
        assert!(diags[0].message.contains("`posts.ID`"));
    }

    #[test]
    fn req_mmc_01_rename_table_counts_the_new_name_as_created() {
        let state = WorkspaceState::new();
        add_migration(
            &state,
            "0001",
            "r1",
            "    op.create_table(\"old_posts\", sa.Column(\"id\", sa.Integer))\n    op.rename_table(\"old_posts\", \"posts\")\n    op.add_column(\"posts\", sa.Column(\"title\", sa.String))\n",
        );
        let uri = add_models(
            &state,
            "/p/models.py",
            &format!("{POST_MODEL}    other: Mapped[str]\n"),
        );
        let diags = check_file(&uri, &state);
        assert_eq!(codes_of(&diags), ["SQLA-I706"]);
        assert!(diags[0].message.contains("`posts.other`"));
    }

    // ── REQ-MMC-02: I705 ──────────────────────────────────────────────────────

    #[test]
    fn req_mmc_02_clean_history_has_no_findings() {
        let state = WorkspaceState::new();
        add_migration(&state, "0001", "r1", POSTS);
        let uri = add_models(&state, "/p/models.py", POST_MODEL);
        assert!(check_file(&uri, &state).is_empty());
    }

    #[test]
    fn req_mmc_02_never_migrated_table_is_one_finding_on_the_tablename_literal() {
        let state = WorkspaceState::new();
        add_migration(&state, "0001", "r1", POSTS);
        let uri = add_models(
            &state,
            "/p/models.py",
            "class Badge(Base):\n    __tablename__ = \"badges\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    label: Mapped[str]\n",
        );
        let diags = check_file(&uri, &state);
        assert_eq!(codes_of(&diags), ["SQLA-I705"], "no per-column I706");
        let d = &diags[0];
        assert_eq!(
            d.message,
            "Table `badges` is never created by any migration"
        );
        assert_eq!(d.severity, Some(DiagnosticSeverity::INFORMATION));
        assert!(d.related_information.is_none());
        // `    __tablename__ = "badges"` — the literal with quotes, body line 1.
        let line = (MODEL_HDR.lines().count()) as u32 + 1;
        assert_eq!(d.range.start, pos(line, 20));
        assert_eq!(d.range.end, pos(line, 28));
    }

    #[test]
    fn req_mmc_02_touched_but_not_created_lists_the_migrations_as_related() {
        let state = WorkspaceState::new();
        let m = add_migration(
            &state,
            "0001",
            "r1",
            "    op.add_column(\"badges\", sa.Column(\"label\", sa.String))\n",
        );
        let uri = add_models(
            &state,
            "/p/models.py",
            "class Badge(Base):\n    __tablename__ = \"badges\"\n    label: Mapped[str]\n    extra: Mapped[str]\n",
        );
        let diags = check_file(&uri, &state);
        assert_eq!(codes_of(&diags), ["SQLA-I705", "SQLA-I706"]);
        let rel = diags[0].related_information.as_ref().expect("related");
        assert_eq!(rel.len(), 1);
        assert_eq!(rel[0].location.uri, m);
        assert!(diags[1].message.contains("`badges.extra`"));
    }

    #[test]
    fn req_mmc_02_derived_table_name_reports_on_the_class_name() {
        let state = WorkspaceState::new();
        add_migration(&state, "0001", "r1", POSTS);
        let uri = add_models(
            &state,
            "/p/models.py",
            "NAME = \"badges\"\n\n\nclass Badge(Base):\n    __tablename__ = NAME\n    id: Mapped[int] = mapped_column(primary_key=True)\n",
        );
        let diags = check_file(&uri, &state);
        assert_eq!(codes_of(&diags), ["SQLA-I705"]);
        let line = (MODEL_HDR.lines().count()) as u32 + 3;
        assert_eq!(diags[0].range.start, pos(line, 6));
        assert_eq!(diags[0].range.end, pos(line, 11));
    }

    // ── REQ-MMC-03: I706 ──────────────────────────────────────────────────────

    #[test]
    fn req_mmc_03_missing_column_is_reported_on_its_attribute_name() {
        let state = WorkspaceState::new();
        add_migration(&state, "0001", "r1", POSTS);
        let uri = add_models(
            &state,
            "/p/models.py",
            &format!("{POST_MODEL}    subtitle: Mapped[str]\n"),
        );
        let diags = check_file(&uri, &state);
        assert_eq!(codes_of(&diags), ["SQLA-I706"]);
        assert_eq!(
            diags[0].message,
            "Column `posts.subtitle` is never created by any migration (no create_table column or add_column)"
        );
        let line = (MODEL_HDR.lines().count()) as u32 + 4;
        assert_eq!(diags[0].range.start, pos(line, 4));
        assert_eq!(diags[0].range.end, pos(line, 12));
    }

    #[test]
    fn req_mmc_03_add_column_in_a_later_migration_clears_the_finding() {
        let state = WorkspaceState::new();
        add_migration(&state, "0001", "r1", POSTS);
        let models = format!("{POST_MODEL}    subtitle: Mapped[str]\n");
        let uri = add_models(&state, "/p/models.py", &models);
        assert_eq!(check_file(&uri, &state).len(), 1);
        add_migration(
            &state,
            "0002",
            "r2",
            "    op.add_column(\"posts\", sa.Column(\"subtitle\", sa.String))\n",
        );
        assert!(check_file(&uri, &state).is_empty());
    }

    #[test]
    fn req_mmc_03_db_name_alias_is_what_gets_matched() {
        let state = WorkspaceState::new();
        add_migration(&state, "0001", "r1", POSTS);
        let uri = add_models(
            &state,
            "/p/models.py",
            &format!(
                "{POST_MODEL}    title_attr: Mapped[str] = mapped_column(\"title\")\n    other_attr: Mapped[str] = mapped_column(\"other\")\n"
            ),
        );
        let diags = check_file(&uri, &state);
        assert_eq!(codes_of(&diags), ["SQLA-I706"]);
        assert!(
            diags[0].message.contains("`posts.other`"),
            "{}",
            diags[0].message
        );
        let line = (MODEL_HDR.lines().count()) as u32 + 5;
        assert_eq!(diags[0].range.start, pos(line, 4));
        assert_eq!(diags[0].range.end, pos(line, 14));
    }

    #[test]
    fn req_mmc_03_column_property_is_not_a_table_column() {
        let state = WorkspaceState::new();
        add_migration(&state, "0001", "r1", POSTS);
        let uri = add_models(
            &state,
            "/p/models.py",
            &format!("{POST_MODEL}    n: Mapped[int] = column_property(id + 1)\n"),
        );
        assert!(check_file(&uri, &state).is_empty());
    }

    #[test]
    fn req_mmc_03_dropped_column_still_counts_as_created() {
        let state = WorkspaceState::new();
        add_migration(&state, "0001", "r1", POSTS);
        add_migration(
            &state,
            "0002",
            "r2",
            "    op.drop_column(\"posts\", \"title\")\n",
        );
        let uri = add_models(&state, "/p/models.py", POST_MODEL);
        assert!(check_file(&uri, &state).is_empty());
    }

    #[test]
    fn req_mmc_03_histories_in_separate_directories_are_unioned() {
        let state = WorkspaceState::new();
        add_migration(&state, "0001", "r1", POSTS);
        let other = "from alembic import op\nimport sqlalchemy as sa\n\nrevision = \"x1\"\ndown_revision = None\n\n\ndef upgrade():\n    op.create_table(\"badges\", sa.Column(\"id\", sa.Integer))\n";
        let tree = parse(other);
        let uri: Uri = "file:///other/versions/x1.py".parse().expect("uri");
        let mf = extract_migration(other, &tree, Some("x1")).expect("mf");
        state.file_sources.insert(uri.clone(), other.to_string());
        state.update_migration(&uri, mf);
        let model = add_models(
            &state,
            "/p/models.py",
            &format!(
                "{POST_MODEL}\n\nclass Badge(Base):\n    __tablename__ = \"badges\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n"
            ),
        );
        assert!(check_file(&model, &state).is_empty());
    }

    // ── REQ-MMC-05: silence ───────────────────────────────────────────────────

    fn badge_models(state: &WorkspaceState) -> Uri {
        add_models(
            state,
            "/p/models.py",
            &format!(
                "{POST_MODEL}    subtitle: Mapped[str]\n\n\nclass Badge(Base):\n    __tablename__ = \"badges\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n"
            ),
        )
    }

    #[test]
    fn req_mmc_05_baseline_reports_both_rules() {
        let state = WorkspaceState::new();
        add_migration(&state, "0001", "r1", POSTS);
        let uri = badge_models(&state);
        assert_eq!(
            codes_of(&check_file(&uri, &state)),
            ["SQLA-I706", "SQLA-I705"]
        );
    }

    #[test]
    fn req_mmc_05_no_migrations_means_no_findings() {
        let state = WorkspaceState::new();
        let uri = badge_models(&state);
        assert!(check_file(&uri, &state).is_empty());
    }

    #[test]
    fn req_mmc_05_migration_without_revision_is_no_history() {
        let state = WorkspaceState::new();
        add_migration_src(
            &state,
            "noid",
            "from alembic import op\nimport sqlalchemy as sa\n\n\ndef upgrade():\n    op.create_table(\"x\", sa.Column(\"id\", sa.Integer))\n",
        );
        let uri = badge_models(&state);
        assert!(check_file(&uri, &state).is_empty());
    }

    #[test]
    fn req_mmc_05_opaque_create_table_silences_only_that_table() {
        let state = WorkspaceState::new();
        add_migration(
            &state,
            "0001",
            "r1",
            "    op.create_table(\"posts\", *base_columns())\n    op.create_table(\"tags\", sa.Column(\"id\", sa.Integer))\n",
        );
        let uri = badge_models(&state);
        // posts is opaque (no I706 for `subtitle`); badges is still never migrated.
        assert_eq!(codes_of(&check_file(&uri, &state)), ["SQLA-I705"]);
    }

    #[test]
    fn req_mmc_05_execute_literal_silences_tables_it_mentions_as_whole_words() {
        let state = WorkspaceState::new();
        add_migration(
            &state,
            "0001",
            "r1",
            &format!("{POSTS}    op.execute(\"INSERT INTO Badges (id) VALUES (1)\")\n"),
        );
        let uri = badge_models(&state);
        // badges (case-insensitive) is opaque → I705 clears; posts still reports `subtitle`.
        assert_eq!(codes_of(&check_file(&uri, &state)), ["SQLA-I706"]);
    }

    #[test]
    fn req_mmc_05_execute_substring_of_a_longer_word_does_not_silence() {
        let state = WorkspaceState::new();
        add_migration(
            &state,
            "0001",
            "r1",
            &format!("{POSTS}    op.execute(\"DELETE FROM badges_archive\")\n"),
        );
        let uri = badge_models(&state);
        assert_eq!(
            codes_of(&check_file(&uri, &state)),
            ["SQLA-I706", "SQLA-I705"]
        );
    }

    #[test]
    fn req_mmc_05_non_literal_execute_silences_everything() {
        let state = WorkspaceState::new();
        add_migration(
            &state,
            "0001",
            "r1",
            &format!("{POSTS}    stmt = build()\n    op.execute(stmt)\n"),
        );
        let uri = badge_models(&state);
        assert!(check_file(&uri, &state).is_empty());
    }

    #[test]
    fn req_mmc_05_fstring_execute_is_non_literal() {
        let state = WorkspaceState::new();
        add_migration(
            &state,
            "0001",
            "r1",
            &format!("{POSTS}    op.execute(f\"UPDATE {{t}} SET x = 1\")\n"),
        );
        let uri = badge_models(&state);
        assert!(check_file(&uri, &state).is_empty());
    }

    #[test]
    fn req_mmc_05_bulk_insert_silences_everything() {
        let state = WorkspaceState::new();
        add_migration(
            &state,
            "0001",
            "r1",
            &format!("{POSTS}    op.bulk_insert(some_table, [{{\"id\": 1}}])\n"),
        );
        let uri = badge_models(&state);
        assert!(check_file(&uri, &state).is_empty());
    }

    #[test]
    fn req_mmc_05_create_all_silences_everything() {
        let state = WorkspaceState::new();
        add_migration(
            &state,
            "0001",
            "r1",
            &format!("{POSTS}    Base.metadata.create_all(op.get_bind())\n"),
        );
        let uri = badge_models(&state);
        assert!(check_file(&uri, &state).is_empty());
    }

    #[test]
    fn req_mmc_05_broken_migration_silences_everything_until_it_parses() {
        let state = WorkspaceState::new();
        add_migration(&state, "0001", "r1", POSTS);
        let uri = badge_models(&state);
        assert_eq!(check_file(&uri, &state).len(), 2);
        add_migration_src(
            &state,
            "0002",
            "from alembic import op\nimport sqlalchemy as sa\n\nrevision = \"r2\"\ndown_revision = \"r1\"\n\n\ndef upgrade():\n    op.add_column(\"posts\", sa.Column(\"subtitle\",\n",
        );
        assert!(check_file(&uri, &state).is_empty());
        add_migration_src(
            &state,
            "0002",
            "from alembic import op\nimport sqlalchemy as sa\n\nrevision = \"r2\"\ndown_revision = \"r1\"\n\n\ndef upgrade():\n    op.add_column(\"posts\", sa.Column(\"other\", sa.String))\n",
        );
        assert_eq!(check_file(&uri, &state).len(), 2);
    }

    #[test]
    fn req_mmc_05_abstract_mixin_core_sti_and_tableless_models_are_skipped() {
        let state = WorkspaceState::new();
        add_migration(&state, "0001", "r1", POSTS);
        let uri = add_models(
            &state,
            "/p/models.py",
            "class Stamp:\n    created: Mapped[str]\n\n\nclass Abstract(Base):\n    __abstract__ = True\n    extra: Mapped[str]\n\n\nclass Employee(Base):\n    __tablename__ = \"posts\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    title: Mapped[str]\n\n\nclass Manager(Employee):\n    manager_name: Mapped[str]\n\n\nclass Core(Base):\n    __table__ = Table(\"coretab\", Base.metadata, Column(\"id\", Integer))\n\n\nclass NoTable(Base):\n    name: Mapped[str]\n",
        );
        assert!(check_file(&uri, &state).is_empty());
    }

    // ── REQ-MMC-04: default off, config, noqa ─────────────────────────────────

    #[test]
    fn req_mmc_04_both_codes_are_registered_off_by_default() {
        for code in ["SQLA-I705", "SQLA-I706"] {
            assert!(crate::codes::is_known_code(code));
            assert!(!crate::codes::is_default_on(code), "{code}");
            assert_eq!(crate::codes::lookup(code).map(|c| c.severity), Some('I'));
        }
    }

    #[test]
    fn req_mmc_04_default_config_drops_findings_and_select_enables_them() {
        let state = WorkspaceState::new();
        add_migration(&state, "0001", "r1", POSTS);
        let uri = badge_models(&state);
        let diags = check_file(&uri, &state);
        assert_eq!(diags.len(), 2);

        assert!(filter_diagnostics(diags.clone(), &DiagnosticsConfig::default()).is_empty());

        let enabled = |select: &[&str]| {
            let cfg = DiagnosticsConfig {
                select: select.iter().map(|s| s.to_string()).collect(),
                select_set: true,
                ..Default::default()
            };
            filter_diagnostics(diags.clone(), &cfg).len()
        };
        assert_eq!(enabled(&["SQLA-I705", "SQLA-I706"]), 2);
        assert_eq!(enabled(&["SQLA-7xx"]), 2);
        assert_eq!(enabled(&["all"]), 2);
        assert_eq!(enabled(&["SQLA-I706"]), 1);
        assert_eq!(enabled(&["recommended"]), 0);
        assert!(!is_code_enabled("SQLA-I705", &[], &[]));
        assert!(!is_code_enabled(
            "SQLA-I705",
            &["all".to_string()],
            &["SQLA-I705".to_string()]
        ));
    }

    #[test]
    fn req_mmc_04_severity_override_keeps_the_code() {
        let state = WorkspaceState::new();
        add_migration(&state, "0001", "r1", POSTS);
        let uri = badge_models(&state);
        let diags = check_file(&uri, &state);
        let cfg = DiagnosticsConfig {
            select: vec!["SQLA-I706".to_string()],
            select_set: true,
            severity: HashMap::from([("SQLA-I706".to_string(), "warning".to_string())]),
            ..Default::default()
        };
        let out = filter_diagnostics(diags, &cfg);
        assert_eq!(codes_of(&out), ["SQLA-I706"]);
        assert_eq!(out[0].severity, Some(DiagnosticSeverity::WARNING));
    }

    #[test]
    fn req_mmc_04_findings_are_only_on_model_files() {
        let state = WorkspaceState::new();
        let m = add_migration(&state, "0001", "r1", POSTS);
        badge_models(&state);
        assert!(check_file(&m, &state).is_empty());
    }
}
