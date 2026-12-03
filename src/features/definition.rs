use tower_lsp_server::ls_types::{Location, Position, Range, Uri};

use crate::{
    model::types::{Column, ForeignKeyRef, Model},
    query::{
        content_of, last_segment, revision_literal, revision_site, with_model, with_table_model,
    },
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

// ── SA model resolution helpers ───────────────────────────────────────────────

fn model_location(model_name: &str, state: &WorkspaceState) -> Option<Location> {
    let loc = state.model_index.get(model_name)?;
    Some(Location {
        uri: loc.uri.clone(),
        range: lsp_range(loc.range),
    })
}

/// Location of a column's name: in the base file for inherited columns, else the model's file.
fn column_loc(model_uri: &Uri, col: &Column) -> Location {
    Location {
        uri: col.origin.clone().unwrap_or_else(|| model_uri.clone()),
        range: lsp_range(col.name_range),
    }
}

fn column_location(model_name: &str, col_name: &str, state: &WorkspaceState) -> Option<Location> {
    with_model(state, model_name, |uri, model| {
        model
            .column(col_name)
            .or_else(|| model.column_by_db_name(col_name))
            .map(|col| column_loc(uri, col))
    })?
}

/// A column or relationship attribute of a model, for `Model.attr` mentions.
fn member_location(model_name: &str, attr: &str, state: &WorkspaceState) -> Option<Location> {
    with_model(state, model_name, |uri, model| {
        if let Some(col) = model.column(attr).or_else(|| model.column_by_db_name(attr)) {
            return Some(column_loc(uri, col));
        }
        model.relationship(attr).map(|rel| Location {
            uri: rel.origin.clone().unwrap_or_else(|| uri.clone()),
            range: lsp_range(rel.name_range),
        })
    })?
}

/// Resolve a foreign key to its target column, falling back to the target model's class.
fn resolve_fk(fk: &ForeignKeyRef, state: &WorkspaceState) -> Option<Location> {
    let (uri, model, col) = state.resolve_fk_target(fk)?;
    match col {
        Some(c) => Some(column_loc(&uri, &c)),
        None => model_location(&model.name, state),
    }
}

/// Resolve a foreign key's table half to the model owning it, else to a Core `Table(...)`.
fn resolve_fk_table(fk: &ForeignKeyRef, state: &WorkspaceState) -> Option<Location> {
    match state.resolve_fk_target(fk) {
        Some((_, model, _)) => model_location(&model.name, state),
        None => core_table_location(fk.table.rsplit('.').next()?, state),
    }
}

fn resolve_back_populates(
    target_model: &str,
    bp_name: &str,
    state: &WorkspaceState,
) -> Option<Location> {
    with_model(state, target_model, |uri, model| {
        model.relationship(bp_name).map(|rel| Location {
            uri: rel.origin.clone().unwrap_or_else(|| uri.clone()),
            range: lsp_range(rel.name_range),
        })
    })?
}

/// What the caret is on inside a model file, resolved to owned data under the `file_models`
/// guard so the target lookups run after it is released.
enum Hit {
    Done(Location),
    BackPopulates {
        target_model: String,
        name: String,
    },
    Model(String),
    Column {
        model: String,
        col: String,
    },
    /// Column half of a foreign key (or the whole reference when it cannot be split).
    Fk(ForeignKeyRef),
    /// Table (or class) half of a foreign key: `users` in `"users.id"`.
    FkTable(ForeignKeyRef),
    /// `Model[.attr]` inside a string-evaluated relationship kwarg (F21).
    Mention {
        model: String,
        attr: Option<String>,
    },
    /// `secondary="table"` (F21).
    Secondary(String),
}

fn check_model(uri: &Uri, source: &str, model: &Model, pos: Position) -> Option<Hit> {
    for rel in model.relationships.values() {
        if let (Some(bp), Some(bp_range)) = (&rel.back_populates, rel.back_populates_range) {
            if pos_in(pos, bp_range) {
                return Some(Hit::BackPopulates {
                    target_model: rel.target_model.clone(),
                    name: bp.clone(),
                });
            }
        }
        if let Some(target_range) = rel.target_range {
            // `"models.user.User"`: only the class segment names the model.
            if pos_in(pos, last_segment(source, target_range)) {
                return Some(Hit::Model(rel.target_model.clone()));
            }
        }
        for fk_ref in &rel.string_fk_refs {
            if pos_in(pos, fk_ref.model_range) {
                return Some(Hit::Model(fk_ref.model.clone()));
            }
            if pos_in(pos, fk_ref.column_range) {
                return Some(Hit::Column {
                    model: fk_ref.model.clone(),
                    col: fk_ref.column.clone(),
                });
            }
        }
        for sk in &rel.string_kwargs {
            if sk.kwarg == "secondary" {
                if pos_in(pos, sk.content_range) {
                    return Some(Hit::Secondary(sk.text.clone()));
                }
                continue;
            }
            for m in &sk.mentions {
                if pos_in(pos, m.model_range) {
                    return Some(Hit::Mention {
                        model: m.model.clone(),
                        attr: None,
                    });
                }
                if let (Some(attr), Some(attr_range)) = (&m.attr, m.attr_range) {
                    if pos_in(pos, attr_range) {
                        return Some(Hit::Mention {
                            model: m.model.clone(),
                            attr: Some(attr.clone()),
                        });
                    }
                }
            }
        }
    }

    if let Some(hit) = model
        .columns
        .values()
        .filter_map(|c| c.foreign_key.as_ref())
        .find_map(|fk| fk_hit(fk, pos))
    {
        return Some(hit);
    }

    // __table_args__ column string → column in same file
    for ta in &model.table_args {
        for (col_name, &col_range) in ta.columns.iter().zip(ta.column_ranges.iter()) {
            if pos_in(pos, col_range) {
                if let Some(col) = model
                    .column(col_name)
                    .or_else(|| model.column_by_db_name(col_name))
                {
                    return Some(Hit::Done(column_loc(uri, col)));
                }
            }
        }
        // `ForeignKeyConstraint([...], ["users.id"])` → target model / column
        if let Some(hit) = ta.referred_columns.iter().find_map(|fk| fk_hit(fk, pos)) {
            return Some(hit);
        }
    }

    None
}

/// A foreign key under the caret: its table half, else its column half (the whole reference when
/// it cannot be split).
fn fk_hit(fk: &ForeignKeyRef, pos: Position) -> Option<Hit> {
    if !pos_in(pos, fk.range) {
        return None;
    }
    if fk.halves.is_some_and(|(table, _)| pos_in(pos, table)) {
        return Some(Hit::FkTable(fk.clone()));
    }
    Some(Hit::Fk(fk.clone()))
}

/// A foreign key of a Core `Table(...)` column in `uri` under the caret.
fn core_fk_hit(uri: &Uri, pos: Position, state: &WorkspaceState) -> Option<Hit> {
    let facts = state.file_facts.get(uri)?;
    facts
        .core_tables
        .iter()
        .flat_map(|t| &t.columns)
        .filter_map(|c| c.foreign_key.as_ref())
        .find_map(|fk| fk_hit(fk, pos))
}

/// Core `Table("name", ...)` declaration of `table`, anywhere in the workspace.
fn core_table_location(table: &str, state: &WorkspaceState) -> Option<Location> {
    state.file_facts.iter().find_map(|e| {
        e.value()
            .core_tables
            .iter()
            .find(|t| t.name == table)
            .map(|t| Location {
                uri: e.key().clone(),
                range: lsp_range(content_of(state, e.key(), t.name_range)),
            })
    })
}

fn resolve_hit(hit: Hit, state: &WorkspaceState) -> Option<Location> {
    match hit {
        Hit::Done(loc) => Some(loc),
        Hit::BackPopulates { target_model, name } => {
            resolve_back_populates(&target_model, &name, state)
        }
        Hit::Model(name) => model_location(&name, state),
        Hit::Column { model, col } => column_location(&model, &col, state),
        Hit::Fk(fk) => resolve_fk(&fk, state),
        Hit::FkTable(fk) => resolve_fk_table(&fk, state),
        // Heads that are not models at request time resolve to nothing (REQ-DEF-09).
        Hit::Mention { model, attr } => match attr {
            None => model_location(&model, state),
            Some(attr) => {
                member_location(&model, &attr, state).or_else(|| model_location(&model, state))
            }
        },
        Hit::Secondary(table) => {
            resolve_table(&table, state).or_else(|| core_table_location(&table, state))
        }
    }
}

// ── Entry point ───────────────────────────────────────────────────────────────

/// Alembic sites resolved from owned data (REQ-DEF-06/07/11).
enum MigrationHit {
    Revision(String),
    Table(String),
    Column { table: String, column: String },
}

fn migration_definition(uri: &Uri, pos: Position, state: &WorkspaceState) -> Option<Location> {
    let hit = {
        let mf = state.migration_files.get(uri)?;
        if let Some(site) = revision_site(state, uri, &mf, pos, pos_in) {
            // The migration's own `revision` is the definition itself (REQ-ARN-02).
            if site.own {
                return None;
            }
            Some(MigrationHit::Revision(site.id))
        } else {
            mf.op_calls.iter().find_map(|op| {
                for tref in [&op.table_name, &op.referent_table].into_iter().flatten() {
                    if pos_in(pos, tref.range) {
                        return Some(MigrationHit::Table(tref.name.clone()));
                    }
                }
                let cref = op.column_name.as_ref()?;
                if pos_in(pos, cref.range) {
                    let table = op.table_name.as_ref()?;
                    return Some(MigrationHit::Column {
                        table: table.name.clone(),
                        column: cref.name.clone(),
                    });
                }
                None
            })
        }
    }?;
    match hit {
        MigrationHit::Revision(id) => {
            let target = state.revision_index.get(&id)?.clone();
            let range = revision_literal(state, &target)?;
            Some(Location {
                uri: target,
                range: lsp_range(range),
            })
        }
        MigrationHit::Table(table) => resolve_table(&table, state),
        MigrationHit::Column { table, column } => resolve_column(&table, &column, state),
    }
}

pub fn resolve_definition(
    uri: &Uri,
    source: &str,
    pos: Position,
    state: &WorkspaceState,
) -> Option<Location> {
    // ── Alembic path (REQ-DEF-06/07/11) ──────────────────────────────────────
    if state.migration_files.contains_key(uri) {
        if let Some(loc) = migration_definition(uri, pos, state) {
            return Some(loc);
        }
    }

    let hit = {
        let file_models = state.file_models.get(uri);
        file_models
            .as_ref()
            .and_then(|fm| fm.iter().find_map(|m| check_model(uri, source, m, pos)))
    }
    .or_else(|| core_fk_hit(uri, pos, state));
    if let Some(hit) = hit {
        if let Some(loc) = resolve_hit(hit, state) {
            return Some(loc);
        }
    }
    // The identifier fallback serves model files only.
    if !state.file_models.contains_key(uri) {
        return None;
    }

    let tree_ref = state.tree_for(uri)?;
    let source = state.file_sources.get(uri)?;
    let source_bytes = source.as_bytes();
    let root = tree_ref.root_node();
    // The caret may sit just past the end of an identifier: try the column itself, then the one before.
    let cols = [pos.character, pos.character.saturating_sub(1)];
    for (i, &col) in cols.iter().enumerate() {
        if i == 1 && col == pos.character {
            break;
        }
        let pt = tree_sitter::Point {
            row: pos.line as usize,
            column: col as usize,
        };
        if let Some(leaf) = root.descendant_for_point_range(pt, pt) {
            if let Some(loc) = leaf_definition(leaf, source_bytes, state) {
                return Some(loc);
            }
        }
    }

    None
}

/// Definition of the leaf under the caret: `Model.attr` expressions, then bare (quoted) model names.
fn leaf_definition(
    leaf: tree_sitter::Node,
    source: &[u8],
    state: &WorkspaceState,
) -> Option<Location> {
    let text = crate::parsing::python::node_text(leaf, source);
    if let Some(parent) = leaf.parent() {
        if parent.kind() == "attribute" {
            if let (Some(obj), Some(attr)) = (
                parent.child_by_field_name("object"),
                parent.child_by_field_name("attribute"),
            ) {
                if obj.kind() == "identifier" {
                    let model_name = crate::parsing::python::node_text(obj, source);
                    if state.model_index.contains_key(model_name) {
                        if leaf.id() == attr.id() {
                            return column_location(model_name, text, state);
                        }
                        if leaf.id() == obj.id() {
                            return model_location(model_name, state);
                        }
                    }
                }
            }
        }
    }
    let bare = text.trim_matches('"').trim_matches('\'');
    if state.model_index.contains_key(bare) {
        return model_location(bare, state);
    }
    None
}

fn resolve_table(table: &str, state: &WorkspaceState) -> Option<Location> {
    with_table_model(state, table, |_, model| model_location(&model.name, state))?
}

/// Alembic column refs carry DB names, so match by DB name (inherited columns included).
fn resolve_column(table: &str, column: &str, state: &WorkspaceState) -> Option<Location> {
    with_table_model(state, table, |uri, model| {
        model
            .column_by_db_name(column)
            .map(|col| column_loc(uri, col))
    })?
}

// ── Unit tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::types::{
        Column, ColumnArgs, ForeignKeyRef, MappedType, Range, Relationship, StringFkRef, TableArg,
    };
    use crate::state::WorkspaceState;
    use std::collections::HashMap;
    use tower_lsp_server::ls_types::Uri;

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
            table_key: None,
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

    fn simple_model(name: &str, table: &str, cols: &[(&str, Range)]) -> Model {
        let columns: HashMap<String, Column> = cols
            .iter()
            .map(|(n, r)| (n.to_string(), simple_col(n, *r)))
            .collect();
        Model {
            name: name.to_string(),
            table_name: Some(table.to_string()),
            bases: vec![],
            inherited: Default::default(),
            columns,
            relationships: HashMap::new(),
            table_args: vec![],
            duplicate_columns: vec![],
            docstring: None,
            name_range: rng(0, 6, 0, 10),
            full_range: rng(0, 0, 30, 0),
            schema: None,
            declarative_root: None,
            has_repr: false,
            methods: Vec::new(),
            association_proxies: Vec::new(),
        }
    }

    // ── REQ-DEF-01: FK → target column ───────────────────────────────────────

    #[test]
    fn req_def_01_fk_resolves_to_column() {
        let state = WorkspaceState::new();
        let user_u = uri("file:///user.py");
        let user = simple_model("User", "users", &[("id", rng(5, 4, 5, 6))]);
        state.update_file(&user_u, vec![user]);

        let post_u = uri("file:///post.py");
        let fk_range = rng(3, 30, 3, 45);
        let fk = ForeignKeyRef {
            table: "users".into(),
            column: "id".into(),
            raw_text: "users.id".into(),
            range: fk_range,
            halves: None,
            attribute: false,
        };
        let mut col = simple_col("author_id", rng(3, 4, 3, 13));
        col.foreign_key = Some(fk);
        let mut post = simple_model("Post", "posts", &[]);
        post.columns.insert("author_id".into(), col);
        state.update_file(&post_u, vec![post]);

        let loc = resolve_definition(&post_u, "", pos(3, 35), &state).unwrap();
        assert_eq!(loc.uri, user_u);
        assert_eq!(loc.range.start.line, 5);
    }

    // ── REQ-DEF-02: FK column missing → fall back to model class ─────────────

    #[test]
    fn req_def_02_fk_column_missing_falls_back_to_model() {
        let state = WorkspaceState::new();
        let user_u = uri("file:///user.py");
        let user = simple_model("User", "users", &[]); // no `missing_col`
        state.update_file(&user_u, vec![user]);

        let post_u = uri("file:///post.py");
        let fk_range = rng(3, 30, 3, 50);
        let fk = ForeignKeyRef {
            table: "users".into(),
            column: "missing_col".into(),
            raw_text: "users.missing_col".into(),
            range: fk_range,
            halves: None,
            attribute: false,
        };
        let mut col = simple_col("x_id", rng(3, 4, 3, 8));
        col.foreign_key = Some(fk);
        let mut post = simple_model("Post", "posts", &[]);
        post.columns.insert("x_id".into(), col);
        state.update_file(&post_u, vec![post]);

        let loc = resolve_definition(&post_u, "", pos(3, 35), &state).unwrap();
        assert_eq!(loc.uri, user_u);
        assert_eq!(loc.range.start.line, 0); // model class range
    }

    // ── REQ-DEF-03: relationship target → model class ─────────────────────────

    #[test]
    fn req_def_03_relationship_target_resolves_to_model() {
        let state = WorkspaceState::new();
        let user_u = uri("file:///user.py");
        let user = simple_model("User", "users", &[]);
        state.update_file(&user_u, vec![user]);

        let post_u = uri("file:///post.py");
        let target_range = rng(6, 22, 6, 28);
        let rel = Relationship {
            name: "author".into(),
            target_model: "User".into(),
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
            name_range: rng(6, 4, 6, 10),
            full_range: rng(6, 0, 6, 50),
            target_range: Some(target_range),
            back_populates_range: None,
            cascade_range: None,
            primaryjoin: None,
            secondaryjoin: None,
            order_by: None,
            origin: None,
            string_kwargs: Vec::new(),
        };
        let mut post = simple_model("Post", "posts", &[]);
        post.relationships.insert("author".into(), rel);
        state.update_file(&post_u, vec![post]);

        let loc = resolve_definition(&post_u, "", pos(6, 24), &state).unwrap();
        assert_eq!(loc.uri, user_u);
    }

    // ── REQ-DEF-04: back_populates → counterpart relationship ─────────────────

    #[test]
    fn req_def_04_back_populates_resolves_to_counterpart() {
        let state = WorkspaceState::new();
        let user_u = uri("file:///user.py");
        let mut user = simple_model("User", "users", &[]);
        let posts_rel = Relationship {
            name: "posts".into(),
            target_model: "Post".into(),
            explicit_target: None,
            annotation_target: None,
            back_populates: Some("author".into()),
            lazy: None,
            uselist: None,
            secondary: None,
            cascade: None,
            is_list: true,
            backref: None,
            remote_side: false,
            has_foreign_keys: false,
            string_fk_refs: vec![],
            viewonly: None,
            name_range: rng(8, 4, 8, 9),
            full_range: rng(8, 0, 8, 50),
            target_range: None,
            back_populates_range: None,
            cascade_range: None,
            primaryjoin: None,
            secondaryjoin: None,
            order_by: None,
            origin: None,
            string_kwargs: Vec::new(),
        };
        user.relationships.insert("posts".into(), posts_rel);
        state.update_file(&user_u, vec![user]);

        let post_u = uri("file:///post.py");
        let bp_range = rng(6, 30, 6, 38);
        let rel = Relationship {
            name: "author".into(),
            target_model: "User".into(),
            explicit_target: None,
            annotation_target: None,
            back_populates: Some("posts".into()),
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
            name_range: rng(6, 4, 6, 10),
            full_range: rng(6, 0, 6, 60),
            target_range: None,
            back_populates_range: Some(bp_range),
            cascade_range: None,
            primaryjoin: None,
            secondaryjoin: None,
            order_by: None,
            origin: None,
            string_kwargs: Vec::new(),
        };
        let mut post = simple_model("Post", "posts", &[]);
        post.relationships.insert("author".into(), rel);
        state.update_file(&post_u, vec![post]);

        let loc = resolve_definition(&post_u, "", pos(6, 34), &state).unwrap();
        assert_eq!(loc.uri, user_u);
        assert_eq!(loc.range.start.line, 8); // User.posts name_range
    }

    // ── REQ-DEF-05: __table_args__ column string → column def ─────────────────

    #[test]
    fn req_def_05_table_arg_col_string_resolves_to_column() {
        let state = WorkspaceState::new();
        let u = uri("file:///user.py");
        let col_range = rng(3, 30, 3, 36);
        let ta = TableArg {
            kind: "Index".into(),
            columns: vec!["email".into()],
            column_ranges: vec![col_range],
            full_range: rng(10, 0, 10, 50),
            name: Some("ix_users_email".into()),
            name_range: None,
            referred_columns: Vec::new(),
        };
        let mut model = simple_model("User", "users", &[("email", rng(4, 4, 4, 9))]);
        model.table_args = vec![ta];
        state.update_file(&u, vec![model]);

        let loc = resolve_definition(&u, "", pos(3, 32), &state).unwrap();
        assert_eq!(loc.uri, u);
        assert_eq!(loc.range.start.line, 4);
    }

    // ── REQ-DEF-09: unresolved → null ─────────────────────────────────────────

    #[test]
    fn req_def_09_unresolved_fk_returns_none() {
        let state = WorkspaceState::new();
        let post_u = uri("file:///post.py");
        let fk_range = rng(3, 30, 3, 50);
        let fk = ForeignKeyRef {
            table: "ghost_table".into(),
            column: "id".into(),
            raw_text: "ghost_table.id".into(),
            range: fk_range,
            halves: None,
            attribute: false,
        };
        let mut col = simple_col("ref_id", rng(3, 4, 3, 10));
        col.foreign_key = Some(fk);
        let mut post = simple_model("Post", "posts", &[]);
        post.columns.insert("ref_id".into(), col);
        state.update_file(&post_u, vec![post]);

        assert!(resolve_definition(&post_u, "", pos(3, 35), &state).is_none());
    }

    // ── REQ-DEF-10: plain Python → null ──────────────────────────────────────

    #[test]
    fn req_def_10_no_sa_construct_returns_none() {
        let state = WorkspaceState::new();
        let u = uri("file:///plain.py");
        assert!(resolve_definition(&u, "", pos(0, 5), &state).is_none());
    }

    fn parse_tree(source: &str) -> tree_sitter::Tree {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .unwrap();
        parser.parse(source, None).unwrap()
    }

    // ── REQ-DEF-08: bare model name on class definition → self ───────────────

    #[test]
    fn req_def_08_class_name_in_definition_resolves() {
        // `class Address(Base):` — cursor on "Address" navigates to the class
        let source = "from sqlalchemy.orm import DeclarativeBase\n\nclass Base(DeclarativeBase):\n    pass\n\nclass Address(Base):\n    __tablename__ = \"addresses\"\n";
        // line 5 col 6..13 = "Address"
        let addr_name_range = rng(5, 6, 5, 13);
        let state = WorkspaceState::new();
        let u = uri("file:///address.py");
        let mut model = simple_model("Address", "addresses", &[]);
        model.name_range = addr_name_range;
        state.update_file(&u, vec![model]);
        let tree = parse_tree(source);
        state.parse_trees.insert(u.clone(), tree);
        state.file_sources.insert(u.clone(), source.to_string());

        let loc = resolve_definition(&u, "", pos(5, 9), &state).unwrap();
        assert_eq!(loc.uri, u);
        assert_eq!(loc.range.start.line, 5);
        assert_eq!(loc.range.start.character, 6);
    }

    // ── REQ-DEF-08: model name in Mapped[Model] annotation → model class ─────

    #[test]
    fn req_def_08_mapped_type_annotation_resolves() {
        // `addr: Mapped[Address]` — cursor on "Address" navigates to Address class
        let source = "from sqlalchemy.orm import Mapped, mapped_column\n\nclass User(Base):\n    __tablename__ = \"users\"\n    addr: Mapped[Address]\n";
        // line 4: "    addr: Mapped[Address]"
        //          0123456789012345678901234
        //  "Address" starts at col 17
        let addr_name_range = rng(0, 6, 0, 13);
        let state = WorkspaceState::new();
        let addr_u = uri("file:///address.py");
        let mut addr_model = simple_model("Address", "addresses", &[]);
        addr_model.name_range = addr_name_range;
        state.update_file(&addr_u, vec![addr_model]);

        let user_u = uri("file:///user.py");
        let user_model = simple_model("User", "users", &[]);
        state.update_file(&user_u, vec![user_model]);

        let tree = parse_tree(source);
        state.parse_trees.insert(user_u.clone(), tree);
        state
            .file_sources
            .insert(user_u.clone(), source.to_string());

        // cursor at col 20 is on "Address" in "Mapped[Address]"
        let loc = resolve_definition(&user_u, "", pos(4, 20), &state).unwrap();
        assert_eq!(loc.uri, addr_u);
        assert_eq!(loc.range.start.line, 0);
        assert_eq!(loc.range.start.character, 6);
    }

    // ── REQ-DEF-11: foreign_keys string model ref → model class ──────────────

    #[test]
    fn req_def_11_string_fk_model_ref_resolves() {
        let state = WorkspaceState::new();

        let cc_u = uri("file:///credit_check.py");
        let cc = simple_model(
            "CreditCheck",
            "credit_checks",
            &[("applicant_id", rng(4, 4, 4, 16))],
        );
        state.update_file(&cc_u, vec![cc]);

        let app_u = uri("file:///applicant.py");
        // foreign_keys="[CreditCheck.applicant_id]" parsed into string_fk_refs
        let fk_ref = StringFkRef {
            model: "CreditCheck".into(),
            column: "applicant_id".into(),
            model_range: rng(8, 55, 8, 66),
            column_range: rng(8, 67, 8, 79),
        };
        let rel = Relationship {
            name: "check".into(),
            target_model: "CreditCheck".into(),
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
            has_foreign_keys: true,
            string_fk_refs: vec![fk_ref],
            viewonly: None,
            name_range: rng(8, 4, 8, 9),
            full_range: rng(8, 0, 8, 90),
            target_range: None,
            back_populates_range: None,
            cascade_range: None,
            primaryjoin: None,
            secondaryjoin: None,
            order_by: None,
            origin: None,
            string_kwargs: Vec::new(),
        };
        let mut app = simple_model("Applicant", "applicants", &[]);
        app.relationships.insert("check".into(), rel);
        state.update_file(&app_u, vec![app]);

        // cursor on model name "CreditCheck" inside the string
        let loc = resolve_definition(&app_u, "", pos(8, 60), &state).unwrap();
        assert_eq!(loc.uri, cc_u);

        // cursor on column name "applicant_id" inside the string
        let col_loc = resolve_definition(&app_u, "", pos(8, 70), &state).unwrap();
        assert_eq!(col_loc.uri, cc_u);
        assert_eq!(col_loc.range.start.line, 4);
    }

    // ── Caret / range edge cases ─────────────────────────────────────────────

    #[test]
    fn caret_at_end_of_fk_string_resolves() {
        let state = WorkspaceState::new();
        let user_u = uri("file:///user.py");
        state.update_file(
            &user_u,
            vec![simple_model("User", "users", &[("id", rng(5, 4, 5, 6))])],
        );
        let post_u = uri("file:///post.py");
        let mut col = simple_col("author_id", rng(3, 4, 3, 13));
        col.foreign_key = Some(ForeignKeyRef {
            table: "users".into(),
            column: "id".into(),
            raw_text: "users.id".into(),
            range: rng(3, 30, 3, 45),
            halves: None,
            attribute: false,
        });
        let mut post = simple_model("Post", "posts", &[]);
        post.columns.insert("author_id".into(), col);
        state.update_file(&post_u, vec![post]);

        let loc = resolve_definition(&post_u, "", pos(3, 45), &state).unwrap();
        assert_eq!(loc.uri, user_u);
        assert_eq!(loc.range.start.line, 5);
        assert!(resolve_definition(&post_u, "", pos(3, 46), &state).is_none());
    }

    #[test]
    fn caret_at_end_of_attribute_model_name_resolves() {
        let source = "class Post(Base):\n    x = relationship(order_by=User.id)\n";
        let state = WorkspaceState::new();
        let user_u = uri("file:///user.py");
        let mut user = simple_model("User", "users", &[("id", rng(5, 4, 5, 6))]);
        user.name_range = rng(0, 6, 0, 10);
        state.update_file(&user_u, vec![user]);
        let post_u = uri("file:///post.py");
        state.update_file(&post_u, vec![simple_model("Post", "posts", &[])]);
        state.parse_trees.insert(post_u.clone(), parse_tree(source));
        state
            .file_sources
            .insert(post_u.clone(), source.to_string());

        // "    x = relationship(order_by=User.id)": `User` spans 30..34, `id` 35..37.
        let model = resolve_definition(&post_u, "", pos(1, 34), &state).unwrap();
        assert_eq!(model.uri, user_u);
        assert_eq!(model.range.start.line, 0);
        // DEF attribute expression: `User.id` lands on the column.
        let col = resolve_definition(&post_u, "", pos(1, 36), &state).unwrap();
        assert_eq!(col.uri, user_u);
        assert_eq!(col.range.start.line, 5);
    }

    #[test]
    fn alembic_column_on_single_line_ignores_text_right_of_range() {
        use crate::alembic::{ColumnRef, MigrationFile, OpCall, TableRef};
        let state = WorkspaceState::new();
        let post_u = uri("file:///post.py");
        state.update_file(
            &post_u,
            vec![simple_model("Post", "posts", &[("x", rng(5, 4, 5, 5))])],
        );
        let mig_u = uri("file:///versions/001.py");
        state.update_migration(
            &mig_u,
            MigrationFile {
                revision: Some("001".into()),
                down_revision: crate::alembic::DownRevision::None,
                message: None,
                revision_range: None,
                down_revision_range: None,
                branch_labels: vec![],
                depends_on: vec![],
                op_calls: vec![OpCall {
                    operation: "add_column".into(),
                    full_range: rng(2, 4, 2, 60),
                    table_name: Some(TableRef {
                        name: "posts".into(),
                        range: rng(2, 18, 2, 25),
                    }),
                    column_name: Some(ColumnRef {
                        name: "x".into(),
                        range: rng(2, 38, 2, 41),
                    }),
                    null_constraint_name_range: None,
                    columns: vec![],
                    opaque_columns: false,
                    new_column_name: None,
                    referent_table: None,
                    column_refs: Vec::new(),
                    remote_columns: Vec::new(),
                    foreign_keys: Vec::new(),
                }],
                down_revision_refs: vec![],
                depends_on_refs: vec![],
            },
        );
        // On the column string → the model column.
        let col = resolve_definition(&mig_u, "", pos(2, 39), &state).unwrap();
        assert_eq!(col.uri, post_u);
        assert_eq!(col.range.start.line, 5);
        // Right of the table string, before the column string → nothing.
        assert!(resolve_definition(&mig_u, "", pos(2, 30), &state).is_none());
        // Past the column string → nothing.
        assert!(resolve_definition(&mig_u, "", pos(2, 50), &state).is_none());
    }

    #[test]
    fn inherited_column_resolves_to_base_file() {
        let state = WorkspaceState::new();
        let base_u = uri("file:///base.py");
        let user_u = uri("file:///user.py");
        let mut user = simple_model("User", "users", &[]);
        let mut id = simple_col("id", rng(2, 4, 2, 6));
        id.origin = Some(base_u.clone());
        user.inherited.columns.insert("id".into(), id);
        state.update_file(&user_u, vec![user]);

        let post_u = uri("file:///post.py");
        let mut col = simple_col("author_id", rng(3, 4, 3, 13));
        col.foreign_key = Some(ForeignKeyRef {
            table: "users".into(),
            column: "id".into(),
            raw_text: "users.id".into(),
            range: rng(3, 30, 3, 45),
            halves: None,
            attribute: false,
        });
        let mut post = simple_model("Post", "posts", &[]);
        post.columns.insert("author_id".into(), col);
        state.update_file(&post_u, vec![post]);

        let loc = resolve_definition(&post_u, "", pos(3, 35), &state).unwrap();
        assert_eq!(loc.uri, base_u);
        assert_eq!(loc.range.start.line, 2);
    }

    // ── Real-extractor fixtures (F17 / F21) ──────────────────────────────────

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
        let u = uri(path);
        state.file_sources.insert(u.clone(), src.to_string());
        state.update_file(&u, models);
        state.update_mixins(&u, mixins);
        state.update_facts(&u, crate::parsing::facts::extract_file_facts(src, &tree));
        u
    }

    fn index_mig(state: &WorkspaceState, path: &str, src: &str) -> Uri {
        let tree = parse_py(src);
        let u = uri(path);
        let mf = crate::alembic::extractor::extract_migration(src, &tree, None).unwrap();
        state.file_sources.insert(u.clone(), src.to_string());
        state.update_migration(&u, mf);
        u
    }

    /// Byte position of the first occurrence of `needle`, shifted by `off` columns.
    fn at(src: &str, needle: &str, off: u32) -> Position {
        let idx = src.find(needle).expect("needle in source");
        let line = src[..idx].matches('\n').count() as u32;
        let col = idx - src[..idx].rfind('\n').map_or(0, |n| n + 1);
        pos(line, col as u32 + off)
    }

    fn text_of(src: &str, r: tower_lsp_server::ls_types::Range) -> &str {
        let line = src.lines().nth(r.start.line as usize).unwrap();
        &line[r.start.character as usize..r.end.character as usize]
    }

    const MIG_A: &str = "from alembic import op\nrevision = \"0001\"\ndown_revision = None\n";
    const MIG_B: &str = "from alembic import op\nrevision = \"0002\"\ndown_revision = \"0001\"\n";
    const MIG_M: &str = "from alembic import op\nrevision = \"0003\"\ndown_revision = (\"0001\", \"0002\", \"zzzz\")\ndepends_on = \"0002\"\n";

    #[test]
    fn req_arn_02_definition_on_down_revision_jumps_to_parent_revision_literal() {
        let state = WorkspaceState::new();
        let a = index_mig(&state, "file:///v/0001.py", MIG_A);
        let b = index_mig(&state, "file:///v/0002.py", MIG_B);
        let loc = resolve_definition(&b, MIG_B, at(MIG_B, "0001", 1), &state).unwrap();
        assert_eq!(loc.uri, a);
        assert_eq!(text_of(MIG_A, loc.range), "0001");
        assert_eq!(loc.range.start, pos(1, 12));
        // Right of the literal is not on it.
        assert!(resolve_definition(&b, MIG_B, pos(2, 30), &state).is_none());
    }

    #[test]
    fn req_arn_02_tuple_members_and_depends_on_resolve_independently() {
        let state = WorkspaceState::new();
        let a = index_mig(&state, "file:///v/0001.py", MIG_A);
        let b = index_mig(&state, "file:///v/0002.py", MIG_B);
        let m = index_mig(&state, "file:///v/0003.py", MIG_M);
        let first = resolve_definition(&m, MIG_M, at(MIG_M, "\"0001\"", 2), &state).unwrap();
        assert_eq!(first.uri, a);
        let second = resolve_definition(&m, MIG_M, at(MIG_M, "\"0002\"", 2), &state).unwrap();
        assert_eq!(second.uri, b);
        let dep =
            resolve_definition(&m, MIG_M, at(MIG_M, "depends_on = \"0002\"", 15), &state).unwrap();
        assert_eq!(dep.uri, b);
        assert_eq!(text_of(MIG_B, dep.range), "0002");
    }

    #[test]
    fn req_arn_02_dangling_and_own_revision_return_none() {
        let state = WorkspaceState::new();
        index_mig(&state, "file:///v/0001.py", MIG_A);
        index_mig(&state, "file:///v/0002.py", MIG_B);
        let m = index_mig(&state, "file:///v/0003.py", MIG_M);
        assert!(resolve_definition(&m, MIG_M, at(MIG_M, "zzzz", 1), &state).is_none());
        assert!(resolve_definition(&m, MIG_M, at(MIG_M, "0003", 1), &state).is_none());
    }

    #[test]
    fn req_arn_02_revision_like_string_in_non_migration_is_ignored() {
        let state = WorkspaceState::new();
        index_mig(&state, "file:///v/0001.py", MIG_A);
        let src = "x = \"0001\"\n";
        let u = index_py(&state, "file:///plain.py", src);
        assert!(resolve_definition(&u, src, at(src, "0001", 1), &state).is_none());
    }

    const SEK_SRC: &str = r#"from sqlalchemy import Column, ForeignKey, Table
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column, relationship


class Base(DeclarativeBase):
    pass


post_tags = Table("post_tags", Base.metadata, Column("post_id", ForeignKey("posts.id")))


class User(Base):
    __tablename__ = "users"
    id: Mapped[int] = mapped_column(primary_key=True)
    posts: Mapped[list["Post"]] = relationship("Post", primaryjoin="User.id == Post.author_id", order_by="Post.nope", foreign_keys="[Nope.x]")
    tags = relationship("Post", secondary="post_tags")
    other = relationship("Post", secondary="nothing_here")


class Post(Base):
    __tablename__ = "posts"
    id: Mapped[int] = mapped_column(primary_key=True)
    author_id: Mapped[int] = mapped_column(ForeignKey("users.id"))
"#;

    #[test]
    fn req_sek_04_model_and_column_halves_resolve() {
        let state = WorkspaceState::new();
        let u = index_py(&state, "file:///m.py", SEK_SRC);
        let model =
            resolve_definition(&u, SEK_SRC, at(SEK_SRC, "Post.author_id", 1), &state).unwrap();
        assert_eq!(model.uri, u);
        assert_eq!(text_of(SEK_SRC, model.range), "Post");
        assert_eq!(model.range.start.line, 19);
        let col =
            resolve_definition(&u, SEK_SRC, at(SEK_SRC, "Post.author_id", 7), &state).unwrap();
        assert_eq!(text_of(SEK_SRC, col.range), "author_id");
        assert_eq!(col.range.start.line, 22);
        let user_id =
            resolve_definition(&u, SEK_SRC, at(SEK_SRC, "User.id ==", 6), &state).unwrap();
        assert_eq!(text_of(SEK_SRC, user_id.range), "id");
        assert_eq!(user_id.range.start.line, 13);
    }

    // REQ-DEF-01: `"users.id"` resolves per half: `users` to the model, `id` to the column.
    #[test]
    fn req_def_01_fk_string_halves_resolve_separately() {
        let state = WorkspaceState::new();
        let u = index_py(&state, "file:///m.py", SEK_SRC);
        for off in [1, 3, 6] {
            let model =
                resolve_definition(&u, SEK_SRC, at(SEK_SRC, "\"users.id\"", off), &state).unwrap();
            assert_eq!(text_of(SEK_SRC, model.range), "User", "offset {off}");
        }
        for off in [7, 8, 9] {
            let col =
                resolve_definition(&u, SEK_SRC, at(SEK_SRC, "\"users.id\"", off), &state).unwrap();
            assert_eq!(text_of(SEK_SRC, col.range), "id", "offset {off}");
            assert_eq!(col.range.start.line, 13);
        }
    }

    #[test]
    fn req_sek_04_missing_attr_falls_back_to_class_and_unknown_head_is_null() {
        let state = WorkspaceState::new();
        let u = index_py(&state, "file:///m.py", SEK_SRC);
        let fallback =
            resolve_definition(&u, SEK_SRC, at(SEK_SRC, "Post.nope", 6), &state).unwrap();
        assert_eq!(text_of(SEK_SRC, fallback.range), "Post");
        assert_eq!(fallback.range.start.line, 19);
        assert!(resolve_definition(&u, SEK_SRC, at(SEK_SRC, "Nope.x", 1), &state).is_none());
        assert!(resolve_definition(&u, SEK_SRC, at(SEK_SRC, "Nope.x", 6), &state).is_none());
    }

    #[test]
    fn req_sek_04_secondary_resolves_to_model_else_core_table() {
        let state = WorkspaceState::new();
        let u = index_py(&state, "file:///m.py", SEK_SRC);
        // `post_tags` is no model's table: the Core `Table("post_tags", ...)` name.
        let core = resolve_definition(
            &u,
            SEK_SRC,
            at(SEK_SRC, "secondary=\"post_tags", 14),
            &state,
        )
        .unwrap();
        assert_eq!(text_of(SEK_SRC, core.range), "post_tags");
        assert_eq!(core.range.start.line, 8);
        // Neither a model table nor a Core table.
        assert!(resolve_definition(&u, SEK_SRC, at(SEK_SRC, "nothing_here", 2), &state).is_none());
    }

    #[test]
    fn req_sek_04_secondary_naming_a_model_table_resolves_to_the_model() {
        let state = WorkspaceState::new();
        let src = SEK_SRC.replace("secondary=\"post_tags\"", "secondary=\"posts\"");
        let u = index_py(&state, "file:///m.py", &src);
        let loc = resolve_definition(&u, &src, at(&src, "secondary=\"posts", 14), &state).unwrap();
        assert_eq!(text_of(&src, loc.range), "Post");
        assert_eq!(loc.range.start.line, 19);
    }

    // ── F05 REQ-DEF-06/07/09, F13 REQ-ALM-09/10, F17 §11.2 ───────────────────

    const OP_MIG: &str = "from alembic import op\nimport sqlalchemy as sa\nrevision = \"0001\"\ndown_revision = None\n\n\ndef upgrade():\n    op.add_column(\"posts\", sa.Column(\"ñame\", sa.String()))\n    op.add_column(\"posts\", sa.Column(\"ghost\", sa.String()))\n";
    const POST_PY: &str = "from sqlalchemy.orm import Mapped, mapped_column\n\n\nclass Post(Base):\n    __tablename__ = \"posts\"\n    ñame: Mapped[str] = mapped_column()\n";

    #[test]
    fn op_table_string_jumps_to_its_model_class() {
        let state = WorkspaceState::new();
        let model_u = index_py(&state, "file:///models/post.py", POST_PY);
        let mig_u = index_mig(&state, "file:///versions/0001.py", OP_MIG);
        let loc = resolve_definition(&mig_u, OP_MIG, at(OP_MIG, "\"posts\"", 2), &state)
            .expect("table string resolves");
        assert_eq!(loc.uri, model_u);
        assert_eq!(text_of(POST_PY, loc.range), "Post");
    }

    #[test]
    fn create_foreign_key_referent_table_jumps_to_its_model_class() {
        let state = WorkspaceState::new();
        let model_u = index_py(&state, "file:///models/post.py", POST_PY);
        let src = "from alembic import op\nrevision = \"0002\"\ndown_revision = None\n\n\ndef upgrade():\n    op.create_foreign_key(\"fk\", \"comments\", \"posts\", [\"post_id\"], [\"id\"])\n";
        let mig_u = index_mig(&state, "file:///versions/0002.py", src);
        let loc = resolve_definition(&mig_u, src, at(src, "\"posts\"", 2), &state)
            .expect("referent table resolves");
        assert_eq!(loc.uri, model_u);
        assert_eq!(text_of(POST_PY, loc.range), "Post");
    }

    const FKC_SRC: &str = r#"from sqlalchemy import ForeignKey, ForeignKeyConstraint
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column, relationship


class Base(DeclarativeBase):
    pass


class User(Base):
    __tablename__ = "users"
    id: Mapped[int] = mapped_column(primary_key=True)


class Post(Base):
    __tablename__ = "posts"
    __table_args__ = (ForeignKeyConstraint(["author_id"], ["users.id"]),)
    id: Mapped[int] = mapped_column(primary_key=True)
    author_id: Mapped[int]
    author: Mapped["User"] = relationship("models.user.User")
"#;

    #[test]
    fn foreign_key_constraint_referred_column_halves_resolve_separately() {
        let state = WorkspaceState::new();
        let u = index_py(&state, "file:///m.py", FKC_SRC);
        let model =
            resolve_definition(&u, FKC_SRC, at(FKC_SRC, "\"users.id\"", 2), &state).unwrap();
        assert_eq!(text_of(FKC_SRC, model.range), "User");
        let col = resolve_definition(&u, FKC_SRC, at(FKC_SRC, "\"users.id\"", 7), &state).unwrap();
        assert_eq!(text_of(FKC_SRC, col.range), "id");
        assert_eq!(col.range.start.line, 10);
    }

    #[test]
    fn core_table_fk_halves_resolve_separately() {
        let state = WorkspaceState::new();
        let u = index_py(&state, "file:///m.py", SEK_SRC);
        let model =
            resolve_definition(&u, SEK_SRC, at(SEK_SRC, "\"posts.id\"", 2), &state).unwrap();
        assert_eq!(text_of(SEK_SRC, model.range), "Post");
        let col = resolve_definition(&u, SEK_SRC, at(SEK_SRC, "\"posts.id\"", 7), &state).unwrap();
        assert_eq!(text_of(SEK_SRC, col.range), "id");
        assert_eq!(col.range.start.line, 21);
    }

    #[test]
    fn dotted_relationship_target_resolves_on_class_segment_only() {
        let state = WorkspaceState::new();
        let u = index_py(&state, "file:///m.py", FKC_SRC);
        let at_class = at(FKC_SRC, "models.user.User", 13);
        let model = resolve_definition(&u, FKC_SRC, at_class, &state).unwrap();
        assert_eq!(text_of(FKC_SRC, model.range), "User");
        assert!(
            resolve_definition(&u, FKC_SRC, at(FKC_SRC, "models.user.User", 2), &state).is_none()
        );
    }

    #[test]
    fn op_column_string_jumps_to_multibyte_column_and_unknown_column_is_null() {
        let state = WorkspaceState::new();
        let model_u = index_py(&state, "file:///models/post.py", POST_PY);
        let mig_u = index_mig(&state, "file:///versions/0001.py", OP_MIG);
        // Caret after the multi-byte `ñ` (2 bytes): byte column math must hold on both ends.
        let loc = resolve_definition(&mig_u, OP_MIG, at(OP_MIG, "\"ñame\"", 4), &state)
            .expect("column string resolves");
        assert_eq!(loc.uri, model_u);
        assert_eq!(text_of(POST_PY, loc.range), "ñame");
        // A column no model declares: silent.
        assert!(resolve_definition(&mig_u, OP_MIG, at(OP_MIG, "\"ghost\"", 2), &state).is_none());
    }

    #[test]
    fn unknown_relationship_target_and_unpaired_back_populates_are_null() {
        let state = WorkspaceState::new();
        let hdr = "from sqlalchemy.orm import Mapped, mapped_column, relationship\n\n\n";
        let user_src = format!(
            "{hdr}class User(Base):\n    __tablename__ = \"users\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    ghosts: Mapped[list[\"Nope\"]] = relationship(\"Nope\")\n    posts: Mapped[list[\"Post\"]] = relationship(\"Post\", back_populates=\"owner\")\n"
        );
        let post_src = format!(
            "{hdr}class Post(Base):\n    __tablename__ = \"posts\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n"
        );
        let user_u = index_py(&state, "file:///user.py", &user_src);
        index_py(&state, "file:///post.py", &post_src);
        state
            .parse_trees
            .insert(user_u.clone(), parse_py(&user_src));

        // Target names no indexed model.
        assert!(
            resolve_definition(
                &user_u,
                &user_src,
                at(&user_src, "relationship(\"Nope", 15),
                &state
            )
            .is_none()
        );
        // The target exists but has no counterpart `owner`.
        assert!(
            resolve_definition(
                &user_u,
                &user_src,
                at(&user_src, "back_populates=\"owner", 17),
                &state
            )
            .is_none()
        );
    }

    #[test]
    fn multibyte_revision_ids_resolve_with_byte_columns() {
        let state = WorkspaceState::new();
        let a_src = "from alembic import op\nrevision = \"ré1\"\ndown_revision = None\n";
        let b_src = "from alembic import op\nrevision = \"ré2\"\ndown_revision = \"ré1\"\n";
        let a = index_mig(&state, "file:///v/a.py", a_src);
        let b = index_mig(&state, "file:///v/b.py", b_src);
        // Caret after the 2-byte `é` inside the down_revision string.
        let loc = resolve_definition(&b, b_src, at(b_src, "\"ré1\"", 5), &state).unwrap();
        assert_eq!(loc.uri, a);
        assert_eq!(text_of(a_src, loc.range), "ré1");
        assert_eq!(loc.range.end.character - loc.range.start.character, 4);
    }
}
