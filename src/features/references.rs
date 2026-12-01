use tower_lsp_server::ls_types::{Location, Position, Range, Uri};

use crate::{
    model::types::{Column, Model},
    state::WorkspaceState,
};

// ── Range helpers ─────────────────────────────────────────────────────────────

fn lsp_range(r: crate::model::types::Range) -> Range {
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

/// End-inclusive containment: a caret directly after an identifier still counts as on it.
fn pos_in(pos: Position, r: crate::model::types::Range) -> bool {
    let after =
        pos.line > r.start_line || (pos.line == r.start_line && pos.character >= r.start_col);
    let before = pos.line < r.end_line || (pos.line == r.end_line && pos.character <= r.end_col);
    after && before
}

// ── Reference collectors ──────────────────────────────────────────────────────

/// Snapshot of every file's models, so no map guard is held while resolving through `state`.
fn snapshot_models(state: &WorkspaceState) -> Vec<(Uri, Vec<Model>)> {
    state
        .file_models
        .iter()
        .map(|e| (e.key().clone(), e.value().clone()))
        .collect()
}

fn push_unique(out: &mut Vec<Location>, loc: Location) {
    if !out.contains(&loc) {
        out.push(loc);
    }
}

/// Location in the file the attribute is declared in (the base file for inherited ones).
fn declared_in(origin: &Option<Uri>, file_uri: &Uri) -> Uri {
    origin.clone().unwrap_or_else(|| file_uri.clone())
}

/// Foreign keys (declared or inherited) that resolve to `target_model`, optionally to the
/// column with attribute name `col_name`.
fn collect_fk_refs(
    target_model: &str,
    col_name: Option<&str>,
    snapshot: &[(Uri, Vec<Model>)],
    state: &WorkspaceState,
    out: &mut Vec<Location>,
) {
    for (uri, models) in snapshot {
        for m in models {
            for col in m.all_columns() {
                let Some(fk) = &col.foreign_key else {
                    continue;
                };
                let Some((_, tm, tc)) = state.resolve_fk_target(fk) else {
                    continue;
                };
                let col_ok = col_name.is_none_or(|n| tc.as_ref().is_some_and(|c| c.name == n));
                if tm.name == target_model && col_ok {
                    push_unique(
                        out,
                        Location {
                            uri: declared_in(&col.origin, uri),
                            range: lsp_range(fk.range),
                        },
                    );
                }
            }
        }
    }
}

fn collect_model_refs(model_name: &str, state: &WorkspaceState) -> Vec<Location> {
    let mut out = Vec::new();
    let snapshot = snapshot_models(state);
    collect_fk_refs(model_name, None, &snapshot, state, &mut out);
    for (uri, models) in &snapshot {
        for m in models {
            for rel in m
                .relationships
                .values()
                .chain(m.inherited.relationships.values())
            {
                if rel.target_model == model_name {
                    // Annotation-only relationships have no target string: use the name.
                    push_unique(
                        &mut out,
                        Location {
                            uri: declared_in(&rel.origin, uri),
                            range: lsp_range(rel.target_range.unwrap_or(rel.name_range)),
                        },
                    );
                }
            }
            if m.bases.iter().any(|b| b == model_name) {
                push_unique(
                    &mut out,
                    Location {
                        uri: uri.clone(),
                        range: lsp_range(m.name_range),
                    },
                );
            }
        }
    }
    out
}

fn collect_column_refs(model_name: &str, col_name: &str, state: &WorkspaceState) -> Vec<Location> {
    let mut out = Vec::new();
    let snapshot = snapshot_models(state);
    collect_fk_refs(model_name, Some(col_name), &snapshot, state, &mut out);
    out
}

fn collect_relationship_refs(
    owning_model: &str,
    rel_name: &str,
    state: &WorkspaceState,
) -> Vec<Location> {
    let mut out = Vec::new();
    for (uri, models) in snapshot_models(state) {
        for m in &models {
            for rel in m
                .relationships
                .values()
                .chain(m.inherited.relationships.values())
            {
                if rel.target_model == owning_model
                    && rel.back_populates.as_deref() == Some(rel_name)
                {
                    if let Some(bp_range) = rel.back_populates_range {
                        push_unique(
                            &mut out,
                            Location {
                                uri: declared_in(&rel.origin, &uri),
                                range: lsp_range(bp_range),
                            },
                        );
                    }
                }
            }
        }
    }
    out
}

/// References to a column declared on a mixin/base: FKs to that column on every model inheriting it.
fn collect_mixin_column_refs(uri: &Uri, col: &Column, state: &WorkspaceState) -> Vec<Location> {
    let mut out = Vec::new();
    for (_, models) in snapshot_models(state) {
        for m in &models {
            let inherits_it =
                m.inherited.columns.get(&col.name).is_some_and(|c| {
                    c.origin.as_ref() == Some(uri) && c.name_range == col.name_range
                });
            if inherits_it {
                for loc in collect_column_refs(&m.name, &col.name, state) {
                    push_unique(&mut out, loc);
                }
            }
        }
    }
    out
}

// ── Entry point ───────────────────────────────────────────────────────────────

pub fn provide_references(
    uri: &Uri,
    pos: Position,
    include_declaration: bool,
    state: &WorkspaceState,
) -> Vec<Location> {
    let with_declaration = |mut refs: Vec<Location>, range: crate::model::types::Range| {
        if include_declaration {
            refs.insert(
                0,
                Location {
                    uri: uri.clone(),
                    range: lsp_range(range),
                },
            );
        }
        refs
    };

    // Columns declared on a mixin/base class live outside `file_models`.
    if let Some(mixins) = state.file_mixins.get(uri).map(|m| m.clone()) {
        for mixin in &mixins {
            for col in mixin.attributes.columns.values() {
                if pos_in(pos, col.name_range) {
                    return with_declaration(
                        collect_mixin_column_refs(uri, col, state),
                        col.name_range,
                    );
                }
            }
        }
    }

    let file_models = match state.file_models.get(uri) {
        Some(m) => m.clone(),
        None => return vec![],
    };

    for model in &file_models {
        // REQ-REF-01: model name range
        if pos_in(pos, model.name_range) {
            return with_declaration(collect_model_refs(&model.name, state), model.name_range);
        }

        // REQ-REF-01: column name range
        for col in model.columns.values() {
            if pos_in(pos, col.name_range) {
                return with_declaration(
                    collect_column_refs(&model.name, &col.name, state),
                    col.name_range,
                );
            }
        }

        // REQ-REF-01: relationship name range
        for rel in model.relationships.values() {
            if pos_in(pos, rel.name_range) {
                return with_declaration(
                    collect_relationship_refs(&model.name, &rel.name, state),
                    rel.name_range,
                );
            }
        }
    }

    vec![]
}

// ── Unit tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::types::{
        Column, ColumnArgs, ForeignKeyRef, MappedType, Model, Range, Relationship,
    };
    use crate::state::WorkspaceState;
    use std::collections::HashMap;

    fn uri(s: &str) -> Uri {
        s.parse().unwrap()
    }
    fn rng(sl: u32, sc: u32, el: u32, ec: u32) -> Range {
        Range {
            start_line: sl,
            start_col: sc,
            end_line: el,
            end_col: ec,
        }
    }
    fn pos(line: u32, ch: u32) -> Position {
        Position {
            line,
            character: ch,
        }
    }

    fn simple_col(name: &str, name_rng: Range) -> Column {
        Column {
            name: name.to_string(),
            key: None,
            mapped_type: MappedType::Int,
            args: ColumnArgs::default(),
            foreign_key: None,
            doc: None,
            name_range: name_rng,
            full_range: name_rng,
            sql_type: None,
            comment: None,
            annotated: false,
            origin: None,
        }
    }

    fn fk_col(name: &str, name_rng: Range, fk_table: &str, fk_col: &str, fk_rng: Range) -> Column {
        Column {
            name: name.to_string(),
            key: None,
            mapped_type: MappedType::Int,
            args: ColumnArgs::default(),
            foreign_key: Some(ForeignKeyRef {
                table: fk_table.to_string(),
                column: fk_col.to_string(),
                raw_text: format!("{fk_table}.{fk_col}"),
                range: fk_rng,
            }),
            doc: None,
            name_range: name_rng,
            full_range: name_rng,
            sql_type: None,
            comment: None,
            annotated: false,
            origin: None,
        }
    }

    fn simple_model(name: &str, table: &str, name_rng: Range) -> Model {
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
            name_range: name_rng,
            full_range: rng(0, 0, 30, 0),
            schema: None,
            declarative_root: None,
            has_repr: false,
            methods: Vec::new(),
            association_proxies: Vec::new(),
        }
    }

    fn simple_rel(
        name: &str,
        target: &str,
        name_rng: Range,
        target_rng: Option<Range>,
    ) -> Relationship {
        Relationship {
            name: name.to_string(),
            target_model: target.to_string(),
            explicit_target: None,
            annotation_target: None,
            back_populates: None,
            lazy: None,
            uselist: None,
            secondary: None,
            cascade: None,
            is_list: false,
            backref: None,
            remote_side: false,
            has_foreign_keys: false,
            string_fk_refs: vec![],
            viewonly: None,
            name_range: name_rng,
            full_range: name_rng,
            target_range: target_rng,
            back_populates_range: None,
            cascade_range: None,
            primaryjoin: None,
            secondaryjoin: None,
            order_by: None,
            origin: None,
            string_kwargs: Vec::new(),
        }
    }

    fn bp_rel(name: &str, target: &str, name_rng: Range, bp: &str, bp_rng: Range) -> Relationship {
        Relationship {
            name: name.to_string(),
            target_model: target.to_string(),
            explicit_target: None,
            annotation_target: None,
            back_populates: Some(bp.to_string()),
            lazy: None,
            uselist: None,
            secondary: None,
            cascade: None,
            is_list: false,
            backref: None,
            remote_side: false,
            has_foreign_keys: false,
            string_fk_refs: vec![],
            viewonly: None,
            name_range: name_rng,
            full_range: name_rng,
            target_range: None,
            back_populates_range: Some(bp_rng),
            cascade_range: None,
            primaryjoin: None,
            secondaryjoin: None,
            order_by: None,
            origin: None,
            string_kwargs: Vec::new(),
        }
    }

    // ── REQ-REF-02: FK targeting this model's table ───────────────────────────

    #[test]
    fn req_ref_02_fk_on_model_is_reference() {
        let state = WorkspaceState::new();

        let user_u = uri("file:///user.py");
        let user = simple_model("User", "users", rng(0, 6, 0, 10));
        state.update_file(&user_u, vec![user]);

        let post_u = uri("file:///post.py");
        let fk_rng = rng(3, 30, 3, 45);
        let col = fk_col("author_id", rng(3, 4, 3, 13), "users", "id", fk_rng);
        let mut post = simple_model("Post", "posts", rng(0, 6, 0, 10));
        post.columns.insert("author_id".into(), col);
        state.update_file(&post_u, vec![post]);

        let refs = provide_references(&user_u, pos(0, 7), false, &state);
        assert!(
            refs.iter().any(|l| l.uri == post_u
                && l.range.start.line == 3
                && l.range.start.character == 30)
        );
    }

    // ── REQ-REF-02: FK by model class name ───────────────────────────────────

    #[test]
    fn req_ref_02_fk_by_class_name_is_reference() {
        let state = WorkspaceState::new();

        let user_u = uri("file:///user.py");
        let user = simple_model("User", "users", rng(0, 6, 0, 10));
        state.update_file(&user_u, vec![user]);

        let post_u = uri("file:///post.py");
        let fk_rng = rng(3, 30, 3, 43);
        let col = fk_col("author_id", rng(3, 4, 3, 13), "User", "id", fk_rng);
        let mut post = simple_model("Post", "posts", rng(0, 6, 0, 10));
        post.columns.insert("author_id".into(), col);
        state.update_file(&post_u, vec![post]);

        let refs = provide_references(&user_u, pos(0, 7), false, &state);
        assert!(refs.iter().any(|l| l.uri == post_u));
    }

    // ── REQ-REF-03: relationship targeting this model ─────────────────────────

    #[test]
    fn req_ref_03_relationship_target_is_reference() {
        let state = WorkspaceState::new();

        let user_u = uri("file:///user.py");
        let user = simple_model("User", "users", rng(0, 6, 0, 10));
        state.update_file(&user_u, vec![user]);

        let post_u = uri("file:///post.py");
        let target_rng = rng(6, 22, 6, 28);
        let rel = simple_rel("author", "User", rng(6, 4, 6, 10), Some(target_rng));
        let mut post = simple_model("Post", "posts", rng(0, 6, 0, 10));
        post.relationships.insert("author".into(), rel);
        state.update_file(&post_u, vec![post]);

        let refs = provide_references(&user_u, pos(0, 7), false, &state);
        assert!(
            refs.iter().any(|l| l.uri == post_u
                && l.range.start.line == 6
                && l.range.start.character == 22)
        );
    }

    // ── REQ-REF-04: subclasses inheriting this model ──────────────────────────

    #[test]
    fn req_ref_04_subclass_base_is_reference() {
        let state = WorkspaceState::new();

        let base_u = uri("file:///base.py");
        let base = simple_model("Base", "base_table", rng(0, 6, 0, 10));
        state.update_file(&base_u, vec![base]);

        let child_u = uri("file:///child.py");
        let mut child = simple_model("Child", "children", rng(2, 6, 2, 11));
        child.bases = vec!["Base".into()];
        state.update_file(&child_u, vec![child]);

        let refs = provide_references(&base_u, pos(0, 7), false, &state);
        assert!(
            refs.iter()
                .any(|l| l.uri == child_u && l.range.start.line == 2)
        );
    }

    // ── REQ-REF-05: FK must match both table and column ───────────────────────

    #[test]
    fn req_ref_05_column_refs_match_both_halves() {
        let state = WorkspaceState::new();

        let user_u = uri("file:///user.py");
        let id_col = simple_col("id", rng(1, 4, 1, 6));
        let mut user = simple_model("User", "users", rng(0, 6, 0, 10));
        user.columns.insert("id".into(), id_col);
        state.update_file(&user_u, vec![user]);

        let post_u = uri("file:///post.py");
        let author_fk_rng = rng(3, 30, 3, 45);
        let author_col = fk_col("author_id", rng(3, 4, 3, 13), "users", "id", author_fk_rng);
        // A FK to posts.id — should NOT match User.id
        let other_fk_rng = rng(4, 30, 4, 42);
        let other_col = fk_col("post_id", rng(4, 4, 4, 11), "posts", "id", other_fk_rng);
        let mut post = simple_model("Post", "posts", rng(0, 6, 0, 10));
        post.columns.insert("author_id".into(), author_col);
        post.columns.insert("post_id".into(), other_col);
        state.update_file(&post_u, vec![post]);

        let refs = provide_references(&user_u, pos(1, 5), false, &state);
        assert!(
            refs.iter()
                .any(|l| l.range.start.line == 3 && l.range.start.character == 30),
            "should include users.id FK"
        );
        assert!(
            !refs.iter().any(|l| l.range.start.line == 4),
            "should NOT include posts.id FK"
        );
    }

    // ── REQ-REF-06: back_populates → relationship reference ───────────────────

    #[test]
    fn req_ref_06_back_populates_is_reference() {
        let state = WorkspaceState::new();

        let user_u = uri("file:///user.py");
        let posts_rel = simple_rel("posts", "Post", rng(5, 4, 5, 9), None);
        let mut user = simple_model("User", "users", rng(0, 6, 0, 10));
        user.relationships.insert("posts".into(), posts_rel);
        state.update_file(&user_u, vec![user]);

        let post_u = uri("file:///post.py");
        let bp_rng = rng(6, 30, 6, 38);
        let author_rel = bp_rel("author", "User", rng(6, 4, 6, 10), "posts", bp_rng);
        let mut post = simple_model("Post", "posts", rng(0, 6, 0, 10));
        post.relationships.insert("author".into(), author_rel);
        state.update_file(&post_u, vec![post]);

        let refs = provide_references(&user_u, pos(5, 6), false, &state);
        assert!(
            refs.iter().any(|l| l.uri == post_u
                && l.range.start.line == 6
                && l.range.start.character == 30)
        );
    }

    // ── REQ-REF-07: no references → empty list ────────────────────────────────

    #[test]
    fn req_ref_07_no_references_returns_empty() {
        let state = WorkspaceState::new();

        let u = uri("file:///user.py");
        let id_col = simple_col("id", rng(1, 4, 1, 6));
        let mut user = simple_model("User", "users", rng(0, 6, 0, 10));
        user.columns.insert("id".into(), id_col);
        state.update_file(&u, vec![user]);

        let refs = provide_references(&u, pos(1, 5), false, &state);
        assert!(refs.is_empty());
    }

    // ── REQ-REF-08: includeDeclaration ───────────────────────────────────────

    #[test]
    fn req_ref_08_include_declaration_adds_def_location() {
        let state = WorkspaceState::new();

        let user_u = uri("file:///user.py");
        let user = simple_model("User", "users", rng(0, 6, 0, 10));
        state.update_file(&user_u, vec![user]);

        // No other references — only the declaration
        let refs_with = provide_references(&user_u, pos(0, 7), true, &state);
        assert_eq!(refs_with.len(), 1);
        assert_eq!(refs_with[0].uri, user_u);
        assert_eq!(refs_with[0].range.start.line, 0);

        let refs_without = provide_references(&user_u, pos(0, 7), false, &state);
        assert!(refs_without.is_empty());
    }

    // ── REQ-REF-01: cursor on plain Python → empty list ───────────────────────

    #[test]
    fn req_ref_01_plain_python_returns_empty() {
        let state = WorkspaceState::new();
        // No models registered at all
        let u = uri("file:///plain.py");
        let refs = provide_references(&u, pos(0, 0), false, &state);
        assert!(refs.is_empty());
    }

    // ── REQ-REF-07: column with no table name doesn't over-match ─────────────

    #[test]
    fn req_ref_05_no_table_name_returns_empty() {
        let state = WorkspaceState::new();

        let u = uri("file:///abstract.py");
        let id_col = simple_col("id", rng(1, 4, 1, 6));
        // Model with no table name
        let mut model = Model {
            name: "Abstract".to_string(),
            table_name: None, // no table
            bases: vec![],
            inherited: Default::default(),
            columns: HashMap::new(),
            relationships: HashMap::new(),
            table_args: vec![],
            duplicate_columns: vec![],
            docstring: None,
            name_range: rng(0, 6, 0, 14),
            full_range: rng(0, 0, 10, 0),
            schema: None,
            declarative_root: None,
            has_repr: false,
            methods: Vec::new(),
            association_proxies: Vec::new(),
        };
        model.columns.insert("id".into(), id_col);
        state.update_file(&u, vec![model]);

        // Register a FK that matches by column name only (table won't match)
        let post_u = uri("file:///post.py");
        let fk_rng = rng(3, 30, 3, 45);
        let col = fk_col("ref_id", rng(3, 4, 3, 10), "abstract", "id", fk_rng);
        let mut post = simple_model("Post", "posts", rng(0, 6, 0, 10));
        post.columns.insert("ref_id".into(), col);
        state.update_file(&post_u, vec![post]);

        let refs = provide_references(&u, pos(1, 5), false, &state);
        // "abstract" doesn't match "Abstract" (class name) or None (table name) so no match
        assert!(refs.is_empty());
    }

    // ── Inherited columns / annotation-only relationships ────────────────────

    #[test]
    fn caret_at_end_of_model_name_finds_references() {
        let state = WorkspaceState::new();
        let user_u = uri("file:///user.py");
        state.update_file(
            &user_u,
            vec![simple_model("User", "users", rng(0, 6, 0, 10))],
        );
        let post_u = uri("file:///post.py");
        let col = fk_col(
            "author_id",
            rng(3, 4, 3, 13),
            "users",
            "id",
            rng(3, 30, 3, 45),
        );
        let mut post = simple_model("Post", "posts", rng(0, 6, 0, 10));
        post.columns.insert("author_id".into(), col);
        state.update_file(&post_u, vec![post]);

        let refs = provide_references(&user_u, pos(0, 10), false, &state);
        assert!(refs.iter().any(|l| l.uri == post_u));
        assert!(provide_references(&user_u, pos(0, 11), false, &state).is_empty());
    }

    #[test]
    fn fk_to_inherited_column_is_reference() {
        let state = WorkspaceState::new();
        let base_u = uri("file:///base.py");
        let user_u = uri("file:///user.py");
        let mut user = simple_model("User", "users", rng(0, 6, 0, 10));
        let mut id = simple_col("id", rng(2, 4, 2, 6));
        id.origin = Some(base_u.clone());
        user.inherited.columns.insert("id".into(), id);
        // A column declared in User itself so the cursor can sit on User.
        state.update_file(&user_u, vec![user]);

        let post_u = uri("file:///post.py");
        let col = fk_col(
            "author_id",
            rng(3, 4, 3, 13),
            "users",
            "id",
            rng(3, 30, 3, 45),
        );
        let mut post = simple_model("Post", "posts", rng(0, 6, 0, 10));
        post.columns.insert("author_id".into(), col);
        state.update_file(&post_u, vec![post]);

        // Mixin in the base file declares `id`; refs on it include the FK via the inheriting model.
        let mut mixin_cols = HashMap::new();
        mixin_cols.insert("id".to_string(), simple_col("id", rng(2, 4, 2, 6)));
        state.update_mixins(
            &base_u,
            vec![crate::model::types::Mixin {
                name: "Base".into(),
                bases: vec![],
                attributes: crate::model::types::Attributes {
                    columns: mixin_cols,
                    relationships: HashMap::new(),
                },
                is_abstract: false,
                has_repr: false,
                name_range: Default::default(),
                full_range: Default::default(),
            }],
        );
        let refs = provide_references(&base_u, pos(2, 5), false, &state);
        assert!(
            refs.iter()
                .any(|l| l.uri == post_u && l.range.start.line == 3),
            "FK to inherited id: {refs:?}"
        );
    }

    #[test]
    fn annotation_only_relationship_is_model_reference() {
        let state = WorkspaceState::new();
        let user_u = uri("file:///user.py");
        state.update_file(
            &user_u,
            vec![simple_model("User", "users", rng(0, 6, 0, 10))],
        );
        let post_u = uri("file:///post.py");
        // No target_range: `author: Mapped["User"] = relationship(back_populates="posts")`.
        let rel = simple_rel("author", "User", rng(6, 4, 6, 10), None);
        let mut post = simple_model("Post", "posts", rng(0, 6, 0, 10));
        post.relationships.insert("author".into(), rel);
        state.update_file(&post_u, vec![post]);

        let refs = provide_references(&user_u, pos(0, 7), false, &state);
        assert!(
            refs.iter().any(|l| l.uri == post_u
                && l.range.start.line == 6
                && l.range.start.character == 4)
        );
    }
}
