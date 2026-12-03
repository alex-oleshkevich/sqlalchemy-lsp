use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use tower_lsp_server::ls_types::{
    InlayHint, InlayHintKind, InlayHintLabel, InlayHintTooltip, Position, Range, Uri,
};

use crate::alembic::{OpCall, OpColumn, TableRef};
use crate::model::types::{Column, ForeignKeyRef, Model};
use crate::state::WorkspaceState;

fn lsp_pos(line: u32, col: u32) -> Position {
    Position {
        line,
        character: col,
    }
}

fn in_range(range: &Range, line: u32) -> bool {
    line >= range.start.line && line <= range.end.line
}

fn hint(position: Position, label: String, tooltip: String) -> InlayHint {
    InlayHint {
        position,
        label: InlayHintLabel::String(label),
        kind: Some(InlayHintKind::TYPE),
        tooltip: Some(InlayHintTooltip::String(tooltip)),
        padding_left: Some(true),
        padding_right: None,
        text_edits: None,
        data: None,
    }
}

pub fn provide_inlay_hints(uri: &Uri, range: &Range, state: &WorkspaceState) -> Vec<InlayHint> {
    // Clone the file's facts out of the DashMap guards first: resolving re-locks file_models
    // and the indexes, and a Ref held across that deadlocks under a concurrent writer.
    let models = state
        .file_models
        .get(uri)
        .map(|m| m.clone())
        .unwrap_or_default();
    let mixins = state
        .file_mixins
        .get(uri)
        .map(|m| m.clone())
        .unwrap_or_default();
    let core_tables = state
        .file_facts
        .get(uri)
        .map(|f| f.core_tables.clone())
        .unwrap_or_default();
    let op_calls = state
        .migration_files
        .get(uri)
        .map(|m| m.op_calls.clone())
        .unwrap_or_default();

    let mut hints = Vec::new();

    let ctx = MigrationCtx::new(uri, state);
    migration_table_hints(&op_calls, range, &ctx, &mut hints);
    migration_column_hints(&op_calls, range, &ctx, &mut hints);

    for model in &models {
        for col in model.columns.values() {
            column_hints(col, range, state, &mut hints);
        }
        // `__table_args__` `ForeignKeyConstraint` referred columns.
        for fk in model.table_args.iter().flat_map(|ta| &ta.referred_columns) {
            fk_ref_hint(fk, range, state, &mut hints);
        }

        // Relationship hints
        for rel in model.relationships.values() {
            if !in_range(range, rel.full_range.start_line) {
                continue;
            }
            // Resolve target model
            if !state.model_index.contains_key(&rel.target_model) {
                continue;
            }
            let label = if rel.is_list {
                if rel.secondary.is_some() {
                    format!("list[{}] (m2m)", rel.target_model)
                } else {
                    format!("list[{}]", rel.target_model)
                }
            } else {
                format!("→ {}", rel.target_model)
            };
            let cardinality = if rel.is_list { "collection" } else { "scalar" };
            let tooltip = format!("Relationship to {} ({cardinality})", rel.target_model);
            hints.push(hint(
                lsp_pos(rel.full_range.end_line, rel.full_range.end_col),
                label,
                tooltip,
            ));
        }

        association_proxy_hints(model, range, state, &mut hints);
    }

    for col in mixins.iter().flat_map(|m| m.attributes.columns.values()) {
        column_hints(col, range, state, &mut hints);
    }

    for fk in core_tables
        .iter()
        .flat_map(|t| &t.columns)
        .filter_map(|c| c.foreign_key.as_ref())
    {
        fk_ref_hint(fk, range, state, &mut hints);
    }

    dedup_sorted(hints)
}

/// Sorts by position (stable: of hints sharing a position, the one pushed first stays first)
/// and drops a hint repeating the label of another at the same position. Repeats are expected:
/// a mixin's or model's attributes include its same-file ancestors' (same ranges), and
/// `batch_op.*` calls repeat their `batch_alter_table` table reference.
fn dedup_sorted(mut hints: Vec<InlayHint>) -> Vec<InlayHint> {
    hints.sort_by_key(|h| (h.position.line, h.position.character));
    let mut out: Vec<InlayHint> = Vec::with_capacity(hints.len());
    for h in hints {
        let repeated = out
            .iter()
            .rev()
            .take_while(|o| o.position == h.position)
            .any(|o| same_label(&o.label, &h.label));
        if !repeated {
            out.push(h);
        }
    }
    out
}

fn same_label(a: &InlayHintLabel, b: &InlayHintLabel) -> bool {
    matches!((a, b), (InlayHintLabel::String(x), InlayHintLabel::String(y)) if x == y)
}

/// The DB-name hint (REQ-HINT-06) and the FK hint of a model or mixin column, at the end of
/// its declaration.
fn column_hints(col: &Column, range: &Range, state: &WorkspaceState, hints: &mut Vec<InlayHint>) {
    if !in_range(range, col.full_range.start_line) {
        return;
    }
    let end = lsp_pos(col.full_range.end_line, col.full_range.end_col);

    // Pushed before the FK hint so it comes first at the shared position.
    if col.db_name() != col.name {
        hints.push(hint(
            end,
            format!("→ db: {}", col.db_name()),
            format!(
                "Database column `{}` (attribute `{}`)",
                col.db_name(),
                col.name
            ),
        ));
    }

    if let Some(fk) = &col.foreign_key {
        push_fk_hint(fk, end, state, hints);
    }
}

/// FK hint right after the reference itself (`ForeignKeyConstraint` refcolumns, Core-table
/// and migration `ForeignKey(...)` arguments); `fk.range` spans the whole string or attribute.
fn fk_ref_hint(
    fk: &ForeignKeyRef,
    range: &Range,
    state: &WorkspaceState,
    hints: &mut Vec<InlayHint>,
) {
    if in_range(range, fk.range.start_line) {
        push_fk_hint(
            fk,
            lsp_pos(fk.range.end_line, fk.range.end_col),
            state,
            hints,
        );
    }
}

/// `→ Model.col` at `at` when the FK target (table string or `Model.col` attribute form)
/// resolves to an existing column.
fn push_fk_hint(
    fk: &ForeignKeyRef,
    at: Position,
    state: &WorkspaceState,
    hints: &mut Vec<InlayHint>,
) {
    let Some(target) = state.resolve_fk_target(fk) else {
        return;
    };
    let Some(col) = target.column else {
        return;
    };
    // Spelled on the class declaring the column (an STI subclass, not the table owner).
    hints.push(hint(
        at,
        format!("→ {}.{}", col.owner, col.column.name),
        format!("Foreign key to {}.{}", col.owner, col.column.name),
    ));
}

/// `→ Target.attr` at the end of each `association_proxy("rel", "attr")` whose relationship
/// exists on `model` (own or inherited) and whose target model has `attr` as a column or
/// relationship.
fn association_proxy_hints(
    model: &Model,
    range: &Range,
    state: &WorkspaceState,
    hints: &mut Vec<InlayHint>,
) {
    for proxy in &model.association_proxies {
        if !in_range(range, proxy.full_range.start_line) {
            continue;
        }
        let Some(rel) = model.relationship(&proxy.relationship) else {
            continue;
        };
        let Some((_, target)) = state.find_model(&rel.target_model) else {
            continue;
        };
        if target.column(&proxy.attribute).is_none()
            && target.relationship(&proxy.attribute).is_none()
        {
            continue;
        }
        hints.push(hint(
            lsp_pos(proxy.full_range.end_line, proxy.full_range.end_col),
            format!("→ {}.{}", target.name, proxy.attribute),
            format!(
                "Proxy through `{}.{}` to `{}.{}`",
                model.name, proxy.relationship, target.name, proxy.attribute
            ),
        ));
    }
}

/// Table name → its model, resolved once per request (`None` when unmapped).
type TableModels = HashMap<String, Option<Rc<(Uri, Model)>>>;

/// Per-request state of the migration hints: the file source (cloned out of its DashMap guard
/// once, with line offsets) and each table's model resolved once, however many ops name it.
struct MigrationCtx<'a> {
    uri: &'a Uri,
    state: &'a WorkspaceState,
    source: OnceCell<Option<(String, Vec<usize>)>>,
    models: RefCell<TableModels>,
}

impl<'a> MigrationCtx<'a> {
    fn new(uri: &'a Uri, state: &'a WorkspaceState) -> Self {
        Self {
            uri,
            state,
            source: OnceCell::new(),
            models: RefCell::new(HashMap::new()),
        }
    }

    fn model_for_table(&self, table: &str) -> Option<Rc<(Uri, Model)>> {
        if let Some(hit) = self.models.borrow().get(table) {
            return hit.clone();
        }
        let found = self.state.model_for_table(table).map(Rc::new);
        self.models
            .borrow_mut()
            .insert(table.to_string(), found.clone());
        found
    }

    /// Position right after the closing delimiter of the string `c` (`"`, `'`, `"""` or
    /// `'''`), read from the source: `c.range` is the string content. `None` for a string
    /// spanning lines or a file without indexed source (P4).
    fn after_column_string(&self, c: &OpColumn) -> Option<Position> {
        if c.range.start_line != c.range.end_line {
            return None;
        }
        let (source, starts) = self
            .source
            .get_or_init(|| {
                let source = self.state.file_sources.get(self.uri)?.clone();
                // Same line splitting as `str::lines`: no phantom line after a final newline.
                let mut starts = vec![0];
                starts.extend(
                    source
                        .match_indices('\n')
                        .map(|(i, _)| i + 1)
                        .filter(|&i| i < source.len()),
                );
                Some((source, starts))
            })
            .as_ref()?;
        let from = *starts.get(c.range.end_line as usize)?;
        let to = starts
            .get(c.range.end_line as usize + 1)
            .copied()
            .unwrap_or(source.len());
        let line = source[from..to].trim_end_matches('\n');
        let line = line.strip_suffix('\r').unwrap_or(line);
        let closing = line.as_bytes().get(c.range.end_col as usize..)?;
        let width = if closing.starts_with(b"'''") || closing.starts_with(b"\"\"\"") {
            3
        } else {
            1
        };
        Some(lsp_pos(c.range.end_line, c.range.end_col + width))
    }
}

/// `→ Model` right after the table string of each `op.*` call that resolves to a model
/// (REQ-HINT-07). Only migration files carry op calls, so other files yield nothing.
fn migration_table_hints(
    op_calls: &[OpCall],
    range: &Range,
    ctx: &MigrationCtx,
    hints: &mut Vec<InlayHint>,
) {
    for op in op_calls {
        for tref in [&op.table_name, &op.referent_table].into_iter().flatten() {
            let r = tref.range;
            if !in_range(range, r.start_line) {
                continue;
            }
            let Some(found) = ctx.model_for_table(&tref.name) else {
                continue;
            };
            let (model_uri, model) = &*found;
            let file = model_uri
                .path()
                .as_str()
                .rsplit('/')
                .next()
                .unwrap_or_default();
            hints.push(hint(
                // `range` is the whole string literal, quotes included: the hint follows it.
                lsp_pos(r.end_line, r.end_col),
                format!("→ {}", model.name),
                format!("Table `{}` → model `{}` ({file})", tref.name, model.name),
            ));
        }
    }
}

/// Column hints of migration ops: `→ Model.col` after each FK argument, `→ Model.attr` after
/// each `remote_cols` string (a column of the referent table's model, matched by DB name), and
/// `→ Model.attr` after a `column_refs` string only when the attribute is named differently
/// from the DB column (otherwise the hint repeats the string).
fn migration_column_hints(
    op_calls: &[OpCall],
    range: &Range,
    ctx: &MigrationCtx,
    hints: &mut Vec<InlayHint>,
) {
    for op in op_calls {
        for fk in &op.foreign_keys {
            fk_ref_hint(fk, range, ctx.state, hints);
        }
        op_column_hints(
            op.table_name.as_ref(),
            &op.column_refs,
            true,
            range,
            ctx,
            hints,
        );
        op_column_hints(
            op.referent_table.as_ref(),
            &op.remote_columns,
            false,
            range,
            ctx,
            hints,
        );
    }
}

/// `→ Model.attr` after each string of `cols` naming a column of `table`'s model by DB name;
/// `renamed_only` skips columns whose attribute name equals the DB name.
fn op_column_hints(
    table: Option<&TableRef>,
    cols: &[OpColumn],
    renamed_only: bool,
    range: &Range,
    ctx: &MigrationCtx,
    hints: &mut Vec<InlayHint>,
) {
    let Some(table) = table else {
        return;
    };
    if !cols.iter().any(|c| in_range(range, c.range.start_line)) {
        return;
    }
    let Some(found) = ctx.model_for_table(&table.name) else {
        return;
    };
    let model = &found.1;
    for c in cols {
        if !in_range(range, c.range.start_line) {
            continue;
        }
        let Some(col) = model.column_by_db_name(&c.name) else {
            continue;
        };
        if renamed_only && col.name == c.name {
            continue;
        }
        let tooltip = if renamed_only {
            format!(
                "Database column `{}` → attribute `{}.{}`",
                c.name, model.name, col.name
            )
        } else {
            format!("Foreign key to {}.{}", model.name, col.name)
        };
        let Some(at) = ctx.after_column_string(c) else {
            continue;
        };
        hints.push(hint(at, format!("→ {}.{}", model.name, col.name), tooltip));
    }
}

// ── Unit tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::types::{
        Column, ColumnArgs, ForeignKeyRef, MappedType, Model, Range as MRange, Relationship,
    };
    use crate::state::WorkspaceState;
    use std::collections::HashMap;

    fn uri(s: &str) -> Uri {
        s.parse().unwrap()
    }
    fn rng(sl: u32, sc: u32, el: u32, ec: u32) -> MRange {
        MRange {
            start_line: sl,
            start_col: sc,
            end_line: el,
            end_col: ec,
        }
    }
    fn lsp_range(sl: u32, sc: u32, el: u32, ec: u32) -> Range {
        Range {
            start: Position {
                line: sl,
                character: sc,
            },
            end: Position {
                line: el,
                character: ec,
            },
        }
    }

    fn plain_col(name: &str, r: MRange) -> Column {
        Column {
            table_key: None,
            name: name.to_string(),
            key: None,
            mapped_type: MappedType::Int,
            args: ColumnArgs::default(),
            foreign_key: None,
            doc: None,
            name_range: r,
            full_range: r,
            sql_type: None,
            comment: None,
            annotated: false,
            origin: None,
        }
    }

    fn fk_col(name: &str, table: &str, column: &str, r: MRange) -> Column {
        Column {
            table_key: None,
            name: name.to_string(),
            key: None,
            mapped_type: MappedType::Int,
            args: ColumnArgs::default(),
            foreign_key: Some(ForeignKeyRef {
                table: table.to_string(),
                column: column.to_string(),
                raw_text: format!("{table}.{column}"),
                range: r,
                halves: None,
                attribute: table.starts_with(char::is_uppercase),
            }),
            doc: None,
            name_range: r,
            full_range: r,
            sql_type: None,
            comment: None,
            annotated: false,
            origin: None,
        }
    }

    fn rel(
        name: &str,
        target: &str,
        is_list: bool,
        secondary: Option<&str>,
        r: MRange,
    ) -> Relationship {
        Relationship {
            name: name.to_string(),
            target_model: target.to_string(),
            explicit_target: None,
            annotation_target: None,
            back_populates: None,
            lazy: None,
            uselist: None,
            secondary: secondary.map(|s| s.to_string()),
            cascade: None,
            is_list,
            backref: None,
            remote_side: false,
            has_foreign_keys: false,
            string_fk_refs: vec![],
            viewonly: None,
            name_range: r,
            full_range: r,
            target_range: None,
            back_populates_range: None,
            cascade_range: None,
            primaryjoin: None,
            secondaryjoin: None,
            order_by: None,
            origin: None,
            string_kwargs: Vec::new(),
        }
    }

    fn seed_model(state: &WorkspaceState, uri: &Uri, model: Model) {
        state.update_file(uri, vec![model]);
    }

    /// `User` (table `users`) with an `id` column.
    fn user_with_id() -> Model {
        let mut user = base_model("User", "users", 0);
        user.columns
            .insert("id".into(), plain_col("id", rng(1, 4, 1, 6)));
        user
    }

    fn base_model(name: &str, table: &str, line: u32) -> Model {
        Model {
            name: name.to_string(),
            table_name: Some(table.to_string()),
            bases: vec![],
            inherited: Default::default(),
            columns: HashMap::new(),
            relationships: HashMap::new(),
            table_args: vec![],
            duplicate_columns: vec![],
            docstring: None,
            name_range: rng(line, 6, line, 6 + name.len() as u32),
            full_range: rng(line, 0, line + 10, 0),
            schema: None,
            declarative_root: None,
            has_repr: false,
            methods: Vec::new(),
            association_proxies: Vec::new(),
        }
    }

    // ── REQ-HINT-01: only in range, only resolved ────────────────────────────

    #[test]
    fn req_hint_01_only_in_range() {
        let state = WorkspaceState::new();
        let u = uri("file:///post.py");

        // Seed User model so FK resolves
        let user_uri = uri("file:///user.py");
        let user = user_with_id();
        seed_model(&state, &user_uri, user);

        let mut post = base_model("Post", "posts", 0);
        post.columns.insert(
            "author_id".into(),
            fk_col("author_id", "users", "id", rng(3, 0, 3, 60)),
        );
        post.columns
            .insert("title".into(), plain_col("title", rng(10, 0, 10, 40)));
        seed_model(&state, &u, post);

        // Range covers only line 3
        let range = lsp_range(3, 0, 3, 200);
        let hints = provide_inlay_hints(&u, &range, &state);
        assert_eq!(hints.len(), 1);
        // title (line 10) is out of range
    }

    #[test]
    fn req_hint_01_unresolved_fk_no_hint() {
        let state = WorkspaceState::new();
        let u = uri("file:///post.py");

        let mut post = base_model("Post", "posts", 0);
        // FK to unknown table
        post.columns.insert(
            "x_id".into(),
            fk_col("x_id", "unknown_table", "id", rng(3, 0, 3, 60)),
        );
        seed_model(&state, &u, post);

        let range = lsp_range(0, 0, 100, 0);
        let hints = provide_inlay_hints(&u, &range, &state);
        assert!(hints.is_empty(), "should produce no hint for unresolved FK");
    }

    // ── REQ-HINT-02: FK column renders `→ Model.column` ─────────────────────

    #[test]
    fn req_hint_02_fk_label() {
        let state = WorkspaceState::new();
        let u = uri("file:///post.py");

        let user_uri = uri("file:///user.py");
        let user = user_with_id();
        seed_model(&state, &user_uri, user);

        let mut post = base_model("Post", "posts", 0);
        post.columns.insert(
            "author_id".into(),
            fk_col("author_id", "users", "id", rng(3, 0, 3, 60)),
        );
        seed_model(&state, &u, post);

        let hints = provide_inlay_hints(&u, &lsp_range(0, 0, 100, 0), &state);
        assert_eq!(hints.len(), 1);
        let label = match &hints[0].label {
            InlayHintLabel::String(s) => s.clone(),
            _ => panic!(),
        };
        assert_eq!(label, "→ User.id");
        if let Some(InlayHintTooltip::String(tip)) = &hints[0].tooltip {
            assert_eq!(tip, "Foreign key to User.id");
        } else {
            panic!("expected tooltip");
        }
    }

    // ── REQ-HINT-03: relationship cardinality labels ─────────────────────────

    #[test]
    fn req_hint_03_cardinality_labels() {
        let state = WorkspaceState::new();
        let u = uri("file:///post.py");

        // Seed target models
        let user_uri = uri("file:///user.py");
        seed_model(&state, &user_uri, base_model("User", "users", 0));
        let comment_uri = uri("file:///comment.py");
        seed_model(&state, &comment_uri, base_model("Comment", "comments", 0));
        let tag_uri = uri("file:///tag.py");
        seed_model(&state, &tag_uri, base_model("Tag", "tags", 0));

        let mut post = base_model("Post", "posts", 0);
        post.relationships.insert(
            "author".into(),
            rel("author", "User", false, None, rng(5, 0, 5, 60)),
        );
        post.relationships.insert(
            "comments".into(),
            rel("comments", "Comment", true, None, rng(6, 0, 6, 60)),
        );
        post.relationships.insert(
            "tags".into(),
            rel("tags", "Tag", true, Some("post_tags"), rng(7, 0, 7, 60)),
        );
        seed_model(&state, &u, post);

        let hints = provide_inlay_hints(&u, &lsp_range(0, 0, 100, 0), &state);
        assert_eq!(hints.len(), 3);

        let labels: Vec<String> = hints
            .iter()
            .map(|h| match &h.label {
                InlayHintLabel::String(s) => s.clone(),
                _ => panic!(),
            })
            .collect();
        assert!(labels.iter().any(|l| l == "→ User"), "scalar: {labels:?}");
        assert!(
            labels.iter().any(|l| l == "list[Comment]"),
            "collection: {labels:?}"
        );
        assert!(
            labels.iter().any(|l| l == "list[Tag] (m2m)"),
            "m2m: {labels:?}"
        );
    }

    // ── REQ-HINT-04: position at end-of-line, kind Type, tooltip ────────────

    #[test]
    fn req_hint_04_position_kind_tooltip() {
        let state = WorkspaceState::new();
        let u = uri("file:///post.py");

        let user_uri = uri("file:///user.py");
        seed_model(&state, &user_uri, user_with_id());

        let mut post = base_model("Post", "posts", 0);
        post.columns.insert(
            "author_id".into(),
            fk_col("author_id", "users", "id", rng(3, 0, 3, 64)),
        );
        seed_model(&state, &u, post);

        let hints = provide_inlay_hints(&u, &lsp_range(0, 0, 100, 0), &state);
        assert_eq!(hints.len(), 1);
        let h = &hints[0];
        assert_eq!(
            h.position,
            Position {
                line: 3,
                character: 64
            }
        );
        assert_eq!(h.kind, Some(InlayHintKind::TYPE));
        assert_eq!(h.padding_left, Some(true));
        assert!(h.tooltip.is_some());
    }

    // ── non-FK column → no hint ──────────────────────────────────────────────

    #[test]
    fn req_hint_02_plain_column_no_hint() {
        let state = WorkspaceState::new();
        let u = uri("file:///post.py");
        let mut post = base_model("Post", "posts", 0);
        post.columns
            .insert("title".into(), plain_col("title", rng(2, 0, 2, 40)));
        seed_model(&state, &u, post);

        let hints = provide_inlay_hints(&u, &lsp_range(0, 0, 100, 0), &state);
        assert!(hints.is_empty());
    }

    // ── unresolvable relationship target → no hint ──────────────────────────

    #[test]
    fn req_hint_03_unresolved_rel_target_no_hint() {
        let state = WorkspaceState::new();
        let u = uri("file:///post.py");
        let mut post = base_model("Post", "posts", 0);
        post.relationships.insert(
            "ghost".into(),
            rel("ghost", "GhostModel", false, None, rng(4, 0, 4, 60)),
        );
        seed_model(&state, &u, post);

        let hints = provide_inlay_hints(&u, &lsp_range(0, 0, 100, 0), &state);
        assert!(hints.is_empty());
    }
}

#[cfg(test)]
mod fk_target_tests {
    use super::*;
    use crate::model::types::{
        Column, ColumnArgs, ForeignKeyRef, MappedType, Model, Range as MRange,
    };
    use std::collections::HashMap;

    fn rng(sl: u32, sc: u32, el: u32, ec: u32) -> MRange {
        MRange {
            start_line: sl,
            start_col: sc,
            end_line: el,
            end_col: ec,
        }
    }

    fn model(name: &str, table: &str) -> Model {
        Model {
            name: name.to_string(),
            table_name: Some(table.to_string()),
            bases: vec![],
            inherited: Default::default(),
            columns: HashMap::new(),
            relationships: HashMap::new(),
            table_args: vec![],
            duplicate_columns: vec![],
            docstring: None,
            name_range: rng(0, 6, 0, 10),
            full_range: rng(0, 0, 10, 0),
            schema: None,
            declarative_root: None,
            has_repr: false,
            methods: Vec::new(),
            association_proxies: Vec::new(),
        }
    }

    fn col(name: &str, fk: Option<(&str, &str)>, r: MRange) -> Column {
        Column {
            table_key: None,
            name: name.to_string(),
            key: None,
            mapped_type: MappedType::Int,
            args: ColumnArgs::default(),
            foreign_key: fk.map(|(t, c)| ForeignKeyRef {
                table: t.to_string(),
                column: c.to_string(),
                raw_text: format!("{t}.{c}"),
                range: r,
                halves: None,
                attribute: t.starts_with(char::is_uppercase),
            }),
            doc: None,
            name_range: r,
            full_range: r,
            sql_type: None,
            comment: None,
            annotated: false,
            origin: None,
        }
    }

    fn hints_for(user_cols: &[&str], fk: (&str, &str)) -> Vec<InlayHint> {
        let state = WorkspaceState::new();
        let user_uri: Uri = "file:///user.py".parse().unwrap();
        let post_uri: Uri = "file:///post.py".parse().unwrap();
        let mut user = model("User", "users");
        for c in user_cols {
            user.columns
                .insert((*c).into(), col(c, None, rng(1, 4, 1, 10)));
        }
        state.update_file(&user_uri, vec![user]);
        let mut post = model("Post", "posts");
        post.columns.insert(
            "author_id".into(),
            col("author_id", Some(fk), rng(3, 0, 3, 60)),
        );
        state.update_file(&post_uri, vec![post]);
        let range = Range {
            start: Position {
                line: 0,
                character: 0,
            },
            end: Position {
                line: 100,
                character: 0,
            },
        };
        provide_inlay_hints(&post_uri, &range, &state)
    }

    #[test]
    fn req_hint_08_no_hint_when_target_column_missing() {
        assert!(hints_for(&["id"], ("users", "nope")).is_empty());
    }

    #[test]
    fn req_hint_08_attribute_fk_gets_hint() {
        let hints = hints_for(&["id"], ("User", "id"));
        assert_eq!(hints.len(), 1);
        match &hints[0].label {
            InlayHintLabel::String(s) => assert_eq!(s, "→ User.id"),
            _ => panic!("expected string label"),
        }
    }
}

#[cfg(test)]
mod db_and_migration_hint_tests {
    use super::*;
    use crate::alembic::{DownRevision, MigrationFile, OpCall, TableRef};
    use crate::model::types::{Column, ColumnArgs, MappedType, Model, Range as MRange};
    use std::collections::HashMap;

    fn rng(sl: u32, sc: u32, el: u32, ec: u32) -> MRange {
        MRange {
            start_line: sl,
            start_col: sc,
            end_line: el,
            end_col: ec,
        }
    }

    fn label(h: &InlayHint) -> &str {
        match &h.label {
            InlayHintLabel::String(s) => s,
            _ => panic!("expected string label"),
        }
    }

    fn all_lines() -> Range {
        Range {
            start: lsp_pos(0, 0),
            end: lsp_pos(100, 0),
        }
    }

    fn model(name: &str, table: &str, cols: Vec<Column>) -> Model {
        Model {
            name: name.to_string(),
            table_name: Some(table.to_string()),
            bases: vec![],
            inherited: Default::default(),
            columns: cols.into_iter().map(|c| (c.name.clone(), c)).collect(),
            relationships: HashMap::new(),
            table_args: vec![],
            duplicate_columns: vec![],
            docstring: None,
            name_range: rng(0, 6, 0, 10),
            full_range: rng(0, 0, 10, 0),
            schema: None,
            declarative_root: None,
            has_repr: false,
            methods: Vec::new(),
            association_proxies: Vec::new(),
        }
    }

    fn col(name: &str, key: Option<&str>, line: u32) -> Column {
        let r = rng(line, 4, line, 50);
        Column {
            table_key: None,
            name: name.to_string(),
            key: key.map(str::to_string),
            mapped_type: MappedType::Int,
            args: ColumnArgs::default(),
            foreign_key: None,
            doc: None,
            name_range: r,
            full_range: r,
            sql_type: None,
            comment: None,
            annotated: false,
            origin: None,
        }
    }

    #[test]
    fn req_hint_06_db_name_hint() {
        let state = WorkspaceState::new();
        let u: Uri = "file:///user.py".parse().unwrap();
        state.update_file(
            &u,
            vec![model(
                "User",
                "users",
                vec![col("full_name_attr", Some("full_name"), 3)],
            )],
        );
        let hints = provide_inlay_hints(&u, &all_lines(), &state);
        assert_eq!(hints.len(), 1);
        assert_eq!(label(&hints[0]), "→ db: full_name");
        assert_eq!(
            (hints[0].position.line, hints[0].position.character),
            (3, 50)
        );
        match &hints[0].tooltip {
            Some(InlayHintTooltip::String(t)) => {
                assert_eq!(
                    t,
                    "Database column `full_name` (attribute `full_name_attr`)"
                )
            }
            other => panic!("unexpected tooltip {other:?}"),
        }
        // Outside the requested range: no hint.
        let narrow = Range {
            start: lsp_pos(0, 0),
            end: lsp_pos(2, 0),
        };
        assert!(provide_inlay_hints(&u, &narrow, &state).is_empty());
    }

    #[test]
    fn req_hint_06_no_hint_equal_or_dynamic() {
        let state = WorkspaceState::new();
        let u: Uri = "file:///user.py".parse().unwrap();
        // No explicit name (key None) and an explicit name equal to the attribute.
        state.update_file(
            &u,
            vec![model(
                "User",
                "users",
                vec![col("a", None, 1), col("b", Some("b"), 2)],
            )],
        );
        assert!(provide_inlay_hints(&u, &all_lines(), &state).is_empty());
    }

    fn migration(table_calls: &[(&str, MRange)]) -> MigrationFile {
        MigrationFile {
            revision: Some("0001".to_string()),
            down_revision: DownRevision::None,
            message: None,
            revision_range: None,
            down_revision_range: None,
            branch_labels: Vec::new(),
            depends_on: Vec::new(),
            op_calls: table_calls
                .iter()
                .map(|(t, r)| OpCall {
                    operation: "add_column".to_string(),
                    full_range: *r,
                    table_name: Some(TableRef {
                        name: (*t).to_string(),
                        range: *r,
                    }),
                    referent_table: None,
                    column_name: None,
                    null_constraint_name_range: None,
                    columns: vec![],
                    opaque_columns: false,
                    new_column_name: None,
                    column_refs: Vec::new(),
                    remote_columns: Vec::new(),
                    foreign_keys: Vec::new(),
                })
                .collect(),
            down_revision_refs: vec![],
            depends_on_refs: vec![],
        }
    }

    fn real_migration(src: &str) -> MigrationFile {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .unwrap();
        let tree = parser.parse(src, None).unwrap();
        crate::alembic::extractor::extract_migration(src, &tree, Some("0001_x")).unwrap()
    }

    #[test]
    fn req_hint_07_op_table_model_hint() {
        let state = WorkspaceState::new();
        state.update_file(
            &"file:///models/post.py".parse().unwrap(),
            vec![model("Post", "posts", vec![])],
        );
        let mu: Uri = "file:///versions/0001.py".parse().unwrap();
        let src = "from alembic import op\nrevision = \"0001\"\ndown_revision = None\n\ndef upgrade():\n    op.add_column(\"posts\", None)\n";
        state.update_migration(&mu, real_migration(src));
        let hints = provide_inlay_hints(&mu, &all_lines(), &state);
        assert_eq!(hints.len(), 1);
        assert_eq!(label(&hints[0]), "→ Post");
        // `    op.add_column("posts"` — the literal ends at column 25; the hint sits right after it.
        assert_eq!(
            (hints[0].position.line, hints[0].position.character),
            (5, 25)
        );
        match &hints[0].tooltip {
            Some(InlayHintTooltip::String(t)) => {
                assert_eq!(t, "Table `posts` → model `Post` (post.py)")
            }
            other => panic!("unexpected tooltip {other:?}"),
        }
        // Range filtering.
        let narrow = Range {
            start: lsp_pos(0, 0),
            end: lsp_pos(4, 0),
        };
        assert!(provide_inlay_hints(&mu, &narrow, &state).is_empty());
    }

    #[test]
    fn req_hint_07_create_foreign_key_hints_both_tables() {
        let state = WorkspaceState::new();
        state.update_file(
            &"file:///models/post.py".parse().unwrap(),
            vec![model("Post", "posts", vec![])],
        );
        state.update_file(
            &"file:///models/user.py".parse().unwrap(),
            vec![model("User", "users", vec![])],
        );
        let mu: Uri = "file:///versions/0001.py".parse().unwrap();
        let src = "from alembic import op\nrevision = \"0001\"\ndown_revision = None\n\ndef upgrade():\n    op.create_foreign_key(\"fk\", \"posts\", \"users\", [\"a\"], [\"id\"])\n";
        state.update_migration(&mu, real_migration(src));
        let hints = provide_inlay_hints(&mu, &all_lines(), &state);
        let got: Vec<(&str, u32)> = hints
            .iter()
            .map(|h| (label(h), h.position.character))
            .collect();
        // `    op.create_foreign_key("fk", "posts", "users"` — literals end at 39 and 48.
        assert_eq!(got, vec![("→ Post", 39), ("→ User", 48)]);
    }

    #[test]
    fn req_hint_07_unresolved_and_non_migration() {
        let state = WorkspaceState::new();
        state.update_file(
            &"file:///models/post.py".parse().unwrap(),
            vec![model("Post", "posts", vec![])],
        );
        let mu: Uri = "file:///versions/0001.py".parse().unwrap();
        state.update_migration(&mu, migration(&[("postz", rng(5, 15, 5, 20))]));
        assert!(provide_inlay_hints(&mu, &all_lines(), &state).is_empty());

        // A file that is not a migration never gets op hints.
        let other: Uri = "file:///scripts/tool.py".parse().unwrap();
        assert!(provide_inlay_hints(&other, &all_lines(), &state).is_empty());
    }
}

#[cfg(test)]
mod string_target_hint_tests {
    use super::*;

    fn parse_py(src: &str) -> tree_sitter::Tree {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .unwrap();
        parser.parse(src, None).unwrap()
    }

    fn index_py(state: &WorkspaceState, path: &str, src: &str) -> Uri {
        let tree = parse_py(src);
        let (models, mixins) =
            crate::parsing::extractor::extract_classes(src, &tree, &dashmap::DashMap::new());
        let u: Uri = path.parse().unwrap();
        state.update_file(&u, models);
        state.update_mixins(&u, mixins);
        state.update_facts(&u, crate::parsing::facts::extract_file_facts(src, &tree));
        u
    }

    fn index_mig(state: &WorkspaceState, path: &str, src: &str) -> Uri {
        let tree = parse_py(src);
        let u: Uri = path.parse().unwrap();
        let mf = crate::alembic::extractor::extract_migration(src, &tree, None).unwrap();
        state.file_sources.insert(u.clone(), src.to_string());
        state.update_migration(&u, mf);
        u
    }

    /// (line, byte column) right after the first occurrence of `needle`.
    fn after(src: &str, needle: &str) -> (u32, u32) {
        let end = src.find(needle).expect("needle in source") + needle.len();
        let line = src[..end].matches('\n').count() as u32;
        let col = end - src[..end].rfind('\n').map_or(0, |n| n + 1);
        (line, col as u32)
    }

    fn lines(start: u32, end: u32) -> Range {
        Range {
            start: lsp_pos(start, 0),
            end: lsp_pos(end, 0),
        }
    }

    fn hints_in(u: &Uri, range: &Range, state: &WorkspaceState) -> Vec<(String, (u32, u32))> {
        provide_inlay_hints(u, range, state)
            .into_iter()
            .map(|h| {
                let InlayHintLabel::String(l) = h.label else {
                    panic!("expected string label");
                };
                (l, (h.position.line, h.position.character))
            })
            .collect()
    }

    fn all(u: &Uri, state: &WorkspaceState) -> Vec<(String, (u32, u32))> {
        hints_in(u, &lines(0, 1000), state)
    }

    fn h(label: &str, at: (u32, u32)) -> (String, (u32, u32)) {
        (label.to_string(), at)
    }

    const MODELS: &str = r#"from sqlalchemy import ForeignKey
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column


class Base(DeclarativeBase):
    pass


class User(Base):
    __tablename__ = "users"
    id: Mapped[int] = mapped_column(primary_key=True)


class Post(Base):
    __tablename__ = "posts"
    id: Mapped[int] = mapped_column(primary_key=True)
    author_id: Mapped[int] = mapped_column(ForeignKey("users.id"))
    title_attr: Mapped[str] = mapped_column("title")
"#;

    fn workspace() -> WorkspaceState {
        let state = WorkspaceState::new();
        index_py(&state, "file:///models.py", MODELS);
        state
    }

    #[test]
    fn req_hint_08_mixin_columns_get_fk_and_db_name_hints() {
        let state = workspace();
        // `Comment` inherits the same-file mixin's columns (same ranges): still one hint each.
        let src = r#"from sqlalchemy import ForeignKey
from sqlalchemy.orm import Mapped, mapped_column


class WithOwner:
    owner_id: Mapped[int] = mapped_column(ForeignKey("users.id"))
    label_attr: Mapped[str] = mapped_column("label")
    ghost_id: Mapped[int] = mapped_column(ForeignKey("ghosts.id"))
    bad_id: Mapped[int] = mapped_column(ForeignKey("users.nope"))


class Comment(WithOwner):
    __tablename__ = "comments"
    id: Mapped[int] = mapped_column(primary_key=True)
"#;
        let u = index_py(&state, "file:///mixins.py", src);
        assert_eq!(
            all(&u, &state),
            vec![
                h("→ User.id", after(src, "ForeignKey(\"users.id\"))")),
                h("→ db: label", after(src, "mapped_column(\"label\")")),
            ]
        );
        let tips: Vec<String> = provide_inlay_hints(&u, &lines(0, 1000), &state)
            .into_iter()
            .filter_map(|h| match h.tooltip {
                Some(InlayHintTooltip::String(t)) => Some(t),
                _ => None,
            })
            .collect();
        assert_eq!(tips[0], "Foreign key to User.id");
        // Outside the requested range: nothing.
        assert!(hints_in(&u, &lines(0, 4), &state).is_empty());
    }

    #[test]
    fn req_hint_08_table_args_foreign_key_constraint_referred_columns() {
        let state = workspace();
        let src = r#"from sqlalchemy import ForeignKeyConstraint
from sqlalchemy.orm import Mapped, mapped_column


class Article:
    __tablename__ = "articles"
    __table_args__ = (
        ForeignKeyConstraint(["author_id"], ["users.id"]),
        ForeignKeyConstraint(["author_id"], ["users.nope"]),
        ForeignKeyConstraint(["author_id"], ["ghosts.id"]),
    )
    id: Mapped[int] = mapped_column(primary_key=True)
    author_id: Mapped[int] = mapped_column()
"#;
        let u = index_py(&state, "file:///article.py", src);
        let at = after(src, "[\"users.id\"");
        assert_eq!(all(&u, &state), vec![h("→ User.id", at)]);
        assert_eq!(
            hints_in(&u, &lines(at.0, at.0), &state),
            vec![h("→ User.id", at)]
        );
        assert!(hints_in(&u, &lines(0, at.0 - 1), &state).is_empty());
    }

    #[test]
    fn req_hint_08_core_table_column_foreign_keys() {
        let state = workspace();
        let src = r#"from sqlalchemy import Column, ForeignKey, Table
from models import Base

t = Table("t", Base.metadata, Column("user_id", ForeignKey("users.id")))
u = Table("u", Base.metadata, Column("x_id", ForeignKey("users.nope")), Column("g_id", ForeignKey("ghosts.id")))
"#;
        let u = index_py(&state, "file:///assoc.py", src);
        assert_eq!(
            all(&u, &state),
            vec![h("→ User.id", after(src, "ForeignKey(\"users.id\""))]
        );
    }

    #[test]
    fn req_hint_09_migration_fk_remote_and_renamed_column_hints() {
        let state = workspace();
        let src = r#"from alembic import op
import sqlalchemy as sa

revision = "0002"
down_revision = None


def upgrade():
    op.create_foreign_key(None, "posts", "users", ["author_id"], ["id"])
    op.create_foreign_key("fk_x", "posts", "users", ["author_id"], ["nope"])
    op.create_table("posts", sa.Column("author_id", sa.Integer(), sa.ForeignKey("users.id")), sa.Column("g", sa.ForeignKey("ghosts.id")), sa.UniqueConstraint("title", "author_id", "nope"))
"#;
        let u = index_mig(&state, "file:///versions/0002.py", src);
        // Table hints (`→ Post`, `→ User`) are covered elsewhere; keep the column ones.
        let cols: Vec<_> = all(&u, &state)
            .into_iter()
            .filter(|(l, _)| l.contains('.'))
            .collect();
        assert_eq!(
            cols,
            vec![
                h("→ User.id", after(src, "[\"id\"")),
                h("→ User.id", after(src, "sa.ForeignKey(\"users.id\"")),
                h(
                    "→ Post.title_attr",
                    after(src, "UniqueConstraint(\"title\"")
                ),
            ]
        );
    }

    #[test]
    fn req_hint_09_triple_quoted_column_hint_after_delimiter() {
        let state = workspace();
        let src = r#"from alembic import op

revision = "0003"
down_revision = None


def upgrade():
    op.create_index("ix_t", "posts", ['''title'''])
    op.create_index("ix_u", "posts", ["""title"""])
    op.create_index("ix_m", "posts", ['''
title'''])
"#;
        let u = index_mig(&state, "file:///versions/0003.py", src);
        // Table hints (`→ Post`) are covered elsewhere; keep the column ones.
        let cols: Vec<_> = all(&u, &state)
            .into_iter()
            .filter(|(l, _)| l.contains('.'))
            .collect();
        assert_eq!(
            cols,
            vec![
                h("→ Post.title_attr", after(src, "'''title'''")),
                h("→ Post.title_attr", after(src, "\"\"\"title\"\"\"")),
            ]
        );
        let (line, _) = after(src, "'''title'''");
        let tip = provide_inlay_hints(&u, &lines(line, line), &state)
            .into_iter()
            .find_map(|h| match (&h.label, h.tooltip) {
                (InlayHintLabel::String(l), Some(InlayHintTooltip::String(t)))
                    if l == "→ Post.title_attr" =>
                {
                    Some(t)
                }
                _ => None,
            });
        assert_eq!(
            tip.as_deref(),
            Some("Database column `title` → attribute `Post.title_attr`")
        );
    }

    #[test]
    fn req_hint_10_association_proxy_hints_resolve_through_the_relationship() {
        let state = WorkspaceState::new();
        let src = r#"from sqlalchemy import ForeignKey
from sqlalchemy.ext.associationproxy import association_proxy
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column, relationship


class Base(DeclarativeBase):
    pass


class Tag(Base):
    __tablename__ = "tags"
    id: Mapped[int] = mapped_column(primary_key=True)
    name: Mapped[str] = mapped_column()
    entry_id: Mapped[int] = mapped_column(ForeignKey("entries.id"))
    entry: Mapped["Entry"] = relationship("Entry", back_populates="tags")


class Entry(Base):
    __tablename__ = "entries"
    id: Mapped[int] = mapped_column(primary_key=True)
    tags: Mapped[list["Tag"]] = relationship("Tag", back_populates="entry")
    tag_names = association_proxy("tags", "name")
    tag_entries = association_proxy("tags", "entry")
    tag_ghosts = association_proxy("tags", "nope")
    missing_names = association_proxy("missing", "name")
"#;
        let u = index_py(&state, "file:///blog.py", src);
        let proxy_lines: Vec<u32> = src
            .lines()
            .enumerate()
            .filter(|(_, l)| l.contains("association_proxy(\""))
            .map(|(i, _)| i as u32)
            .collect();
        let proxies: Vec<_> = all(&u, &state)
            .into_iter()
            .filter(|(_, (line, _))| proxy_lines.contains(line))
            .collect();
        assert_eq!(
            proxies,
            vec![
                h(
                    "→ Tag.name",
                    after(src, "association_proxy(\"tags\", \"name\")")
                ),
                h(
                    "→ Tag.entry",
                    after(src, "association_proxy(\"tags\", \"entry\")")
                ),
            ]
        );
        let at = after(src, "association_proxy(\"tags\", \"name\")");
        let tip = provide_inlay_hints(&u, &lines(at.0, at.0), &state)
            .into_iter()
            .find_map(|h| match h.tooltip {
                Some(InlayHintTooltip::String(t)) => Some(t),
                _ => None,
            });
        assert_eq!(
            tip.as_deref(),
            Some("Proxy through `Entry.tags` to `Tag.name`")
        );
    }
}
