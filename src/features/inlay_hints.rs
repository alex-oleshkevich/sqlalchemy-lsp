use tower_lsp_server::ls_types::{
    InlayHint, InlayHintKind, InlayHintLabel, InlayHintTooltip, Position, Range, Uri,
};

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
    let mut hints = Vec::new();

    migration_table_hints(uri, range, state, &mut hints);

    let file_models = match state.file_models.get(uri) {
        Some(m) => m.clone(),
        None => {
            hints.sort_by_key(|h| (h.position.line, h.position.character));
            return hints;
        }
    };

    for model in file_models.iter() {
        for col in model.columns.values() {
            if !in_range(range, col.full_range.start_line) {
                continue;
            }
            let end = lsp_pos(col.full_range.end_line, col.full_range.end_col);

            // Database column name hint (REQ-HINT-06); pushed before the FK hint so it comes
            // first at the shared position.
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

            // FK column hints
            let fk = match &col.foreign_key {
                Some(fk) => fk.clone(),
                None => continue,
            };
            // Resolve the FK target (table string or `Model.col` attribute form); a hint
            // is shown only when the target column exists.
            let (target_model, target_col) = match state.resolve_fk_target(&fk) {
                Some((_, m, Some(c))) => (m.name, c.name),
                _ => continue,
            };
            let label = format!("→ {}.{}", target_model, target_col);
            let tooltip = format!("Foreign key to {}.{}", target_model, target_col);
            hints.push(hint(end, label, tooltip));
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
            hints.push(InlayHint {
                position: lsp_pos(rel.full_range.end_line, rel.full_range.end_col),
                label: InlayHintLabel::String(label),
                kind: Some(InlayHintKind::TYPE),
                tooltip: Some(InlayHintTooltip::String(tooltip)),
                padding_left: Some(true),
                padding_right: None,
                text_edits: None,
                data: None,
            });
        }
    }

    hints.sort_by_key(|h| (h.position.line, h.position.character));
    hints
}

/// `→ Model` right after the table string of each `op.*` call that resolves to a model
/// (REQ-HINT-07). Only migration files carry op calls, so other files yield nothing.
fn migration_table_hints(
    uri: &Uri,
    range: &Range,
    state: &WorkspaceState,
    hints: &mut Vec<InlayHint>,
) {
    let Some(mf) = state.migration_files.get(uri) else {
        return;
    };
    // `batch_op.*` calls repeat their `batch_alter_table` reference; hint each string once.
    let mut seen: Vec<(u32, u32)> = Vec::new();
    for op in &mf.op_calls {
        for tref in [&op.table_name, &op.referent_table].into_iter().flatten() {
            let r = tref.range;
            if !in_range(range, r.start_line) || seen.contains(&(r.end_line, r.end_col)) {
                continue;
            }
            let Some((model_uri, model)) = state.model_for_table(&tref.name) else {
                continue;
            };
            seen.push((r.end_line, r.end_col));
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
    fn plain_column_no_hint() {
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
    fn unresolved_rel_target_no_hint() {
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
    fn no_hint_when_target_column_missing() {
        assert!(hints_for(&["id"], ("users", "nope")).is_empty());
    }

    #[test]
    fn attribute_fk_gets_hint() {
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
