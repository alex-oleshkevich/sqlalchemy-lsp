use tower_lsp_server::ls_types::{Location, Position, Range, Uri};

use crate::query::{
    content_of, op_column_mentions, revision_literal, revision_site, with_model, with_table_model,
};
use crate::{
    model::types::{ForeignKeyRef, Model},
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
//
// Collectors never keep a `file_models` guard while they resolve through `state`: sites are
// gathered as owned data first, then resolved.

fn push_unique(out: &mut Vec<Location>, loc: Location) {
    if !out.contains(&loc) {
        out.push(loc);
    }
}

/// Location in the file the attribute is declared in (the base file for inherited ones).
fn declared_in(origin: &Option<Uri>, file_uri: &Uri) -> Uri {
    origin.clone().unwrap_or_else(|| file_uri.clone())
}

/// A foreign key of some model column (declared or inherited) and the file it is written in.
struct FkSite {
    uri: Uri,
    fk: ForeignKeyRef,
}

fn fk_sites(state: &WorkspaceState) -> Vec<FkSite> {
    let mut out = Vec::new();
    for entry in state.file_models.iter() {
        for m in entry.value() {
            for col in m.all_columns() {
                if let Some(fk) = &col.foreign_key {
                    out.push(FkSite {
                        uri: declared_in(&col.origin, entry.key()),
                        fk: fk.clone(),
                    });
                }
            }
        }
    }
    out
}

/// Target of a foreign key: the model's name and the attribute name of the referenced column.
/// Same resolution as `WorkspaceState::resolve_fk_target` (a schema prefix is stripped; the
/// table is matched first, then a class name), without cloning the model.
fn fk_target(fk: &ForeignKeyRef, state: &WorkspaceState) -> Option<(String, Option<String>)> {
    let table = fk.table.rsplit('.').next().unwrap_or(&fk.table);
    with_table_model(state, table, |_, m| {
        (
            m.name.clone(),
            m.column_by_db_name(&fk.column).map(|c| c.name.clone()),
        )
    })
    .or_else(|| {
        with_model(state, table, |_, m| {
            let col = m
                .column_by_db_name(&fk.column)
                .or_else(|| m.column(&fk.column));
            (m.name.clone(), col.map(|c| c.name.clone()))
        })
    })
}

/// Foreign keys (declared or inherited) that resolve to `target_model`, optionally to the
/// column with attribute name `col_name`. The location is the half naming the target: the table
/// half for a model, the column half for a column (the whole reference when it cannot be split).
fn collect_fk_refs(
    target_model: &str,
    col_name: Option<&str>,
    state: &WorkspaceState,
    out: &mut Vec<Location>,
) {
    for site in fk_sites(state) {
        let Some((model, col)) = fk_target(&site.fk, state) else {
            continue;
        };
        let col_ok = col_name.is_none_or(|n| col.as_deref() == Some(n));
        if model == target_model && col_ok {
            let range = match site.fk.halves {
                Some((table, _)) if col_name.is_none() => table,
                Some((_, column)) => column,
                None => site.fk.range,
            };
            push_unique(
                out,
                Location {
                    uri: site.uri,
                    range: lsp_range(range),
                },
            );
        }
    }
}

/// Read-only `op.*` mentions of `table` in migrations (REQ-ARN-07): the table strings.
fn collect_op_table_refs(table: &str, state: &WorkspaceState, out: &mut Vec<Location>) {
    for entry in state.migration_files.iter() {
        for op in &entry.value().op_calls {
            if let Some(t) = &op.table_name {
                if t.name == table {
                    push_unique(
                        out,
                        Location {
                            uri: entry.key().clone(),
                            range: lsp_range(content_of(state, entry.key(), t.range)),
                        },
                    );
                }
            }
        }
    }
}

/// Read-only `op.*` column mentions (REQ-ARN-08): column strings of ops on `table` that equal
/// the column's attribute name or database name.
fn collect_op_column_refs(
    table: &str,
    attr_name: &str,
    db_name: &str,
    state: &WorkspaceState,
    out: &mut Vec<Location>,
) {
    for entry in state.migration_files.iter() {
        for op in &entry.value().op_calls {
            if op.table_name.as_ref().is_none_or(|t| t.name != table) {
                continue;
            }
            for (name, range) in op_column_mentions(op) {
                if name == attr_name || name == db_name {
                    push_unique(
                        out,
                        Location {
                            uri: entry.key().clone(),
                            range: lsp_range(content_of(state, entry.key(), range)),
                        },
                    );
                }
            }
        }
    }
}

fn collect_model_refs(
    model_name: &str,
    table_name: Option<&str>,
    state: &WorkspaceState,
) -> Vec<Location> {
    let mut out = Vec::new();
    collect_fk_refs(model_name, None, state, &mut out);
    for entry in state.file_models.iter() {
        let uri = entry.key();
        for m in entry.value() {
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
    // A model without a resolved table gets no `op.*` mentions (no over-matching).
    if let Some(table) = table_name {
        collect_op_table_refs(table, state, &mut out);
    }
    out
}

fn collect_column_refs(
    model_name: &str,
    table_name: Option<&str>,
    attr_name: &str,
    db_name: &str,
    state: &WorkspaceState,
) -> Vec<Location> {
    let mut out = Vec::new();
    collect_fk_refs(model_name, Some(attr_name), state, &mut out);
    if let Some(table) = table_name {
        collect_op_column_refs(table, attr_name, db_name, state, &mut out);
    }
    out
}

fn collect_relationship_refs(
    owning_model: &str,
    rel_name: &str,
    state: &WorkspaceState,
) -> Vec<Location> {
    let mut out = Vec::new();
    for entry in state.file_models.iter() {
        for m in entry.value() {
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
                                uri: declared_in(&rel.origin, entry.key()),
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

/// Models and mixins whose `bases` contain `base_name`: the name range of each subclass.
fn collect_subclass_refs(base_name: &str, state: &WorkspaceState) -> Vec<Location> {
    let mut out = Vec::new();
    for entry in state.file_models.iter() {
        for m in entry.value() {
            if m.bases.iter().any(|b| b == base_name) {
                push_unique(
                    &mut out,
                    Location {
                        uri: entry.key().clone(),
                        range: lsp_range(m.name_range),
                    },
                );
            }
        }
    }
    for entry in state.file_mixins.iter() {
        for m in entry.value() {
            if m.bases.iter().any(|b| b == base_name) {
                push_unique(
                    &mut out,
                    Location {
                        uri: entry.key().clone(),
                        range: lsp_range(m.name_range),
                    },
                );
            }
        }
    }
    out
}

/// References to a column declared on a mixin/base: FKs to that column on every model inheriting it.
fn collect_mixin_column_refs(
    uri: &Uri,
    name: &str,
    db_name: &str,
    name_range: crate::model::types::Range,
    state: &WorkspaceState,
) -> Vec<Location> {
    let mut inheriting: Vec<(String, Option<String>)> = Vec::new();
    for entry in state.file_models.iter() {
        for m in entry.value() {
            let inherits_it = m
                .inherited
                .columns
                .get(name)
                .is_some_and(|c| c.origin.as_ref() == Some(uri) && c.name_range == name_range);
            if inherits_it {
                inheriting.push((m.name.clone(), m.table_name.clone()));
            }
        }
    }
    let mut out = Vec::new();
    for (model, table) in &inheriting {
        for loc in collect_column_refs(model, table.as_deref(), name, db_name, state) {
            push_unique(&mut out, loc);
        }
    }
    out
}

/// F17 REQ-ARN-03: references on a revision id are the `down_revision` / `depends_on` strings
/// across all migrations that name it. `None` when the caret is not on a revision string of this
/// migration; `Some(empty)` for a dangling id or a head.
fn revision_references(
    uri: &Uri,
    pos: Position,
    include_declaration: bool,
    state: &WorkspaceState,
) -> Option<Vec<Location>> {
    let site = {
        let mf = state.migration_files.get(uri)?;
        revision_site(state, uri, &mf, pos, pos_in)?
    };
    let declaration = if site.own {
        Some(Location {
            uri: uri.clone(),
            range: lsp_range(site.range),
        })
    } else {
        let target = state.revision_index.get(&site.id).map(|u| u.clone());
        target.and_then(|t| {
            let range = revision_literal(state, &t)?;
            Some(Location {
                uri: t,
                range: lsp_range(range),
            })
        })
    };
    let Some(declaration) = declaration else {
        return Some(Vec::new());
    };

    let mut out = Vec::new();
    for entry in state.migration_files.iter() {
        let mf = entry.value();
        for r in mf.down_revision_refs.iter().chain(&mf.depends_on_refs) {
            if r.id == site.id {
                out.push(Location {
                    uri: entry.key().clone(),
                    range: lsp_range(content_of(state, entry.key(), r.range)),
                });
            }
        }
    }
    out.sort_by(|a, b| {
        a.uri
            .as_str()
            .cmp(b.uri.as_str())
            .then(a.range.start.line.cmp(&b.range.start.line))
            .then(a.range.start.character.cmp(&b.range.start.character))
    });
    out.dedup();
    if include_declaration {
        out.insert(0, declaration);
    }
    Some(out)
}

// ── Entry point ───────────────────────────────────────────────────────────────

/// What the caret is on in a model file, as owned data.
enum Target {
    Model {
        name: String,
        table: Option<String>,
    },
    Column {
        model: String,
        table: Option<String>,
        name: String,
        db_name: String,
    },
    Relationship {
        model: String,
        name: String,
    },
}

fn target_at(models: &[Model], pos: Position) -> Option<(Target, crate::model::types::Range)> {
    for model in models {
        // REQ-REF-01: model name range
        if pos_in(pos, model.name_range) {
            return Some((
                Target::Model {
                    name: model.name.clone(),
                    table: model.table_name.clone(),
                },
                model.name_range,
            ));
        }

        // REQ-REF-01: column name range
        for col in model.columns.values() {
            if pos_in(pos, col.name_range) {
                return Some((
                    Target::Column {
                        model: model.name.clone(),
                        table: model.table_name.clone(),
                        name: col.name.clone(),
                        db_name: col.db_name().to_string(),
                    },
                    col.name_range,
                ));
            }
        }

        // REQ-REF-01: relationship name range
        for rel in model.relationships.values() {
            if pos_in(pos, rel.name_range) {
                return Some((
                    Target::Relationship {
                        model: model.name.clone(),
                        name: rel.name.clone(),
                    },
                    rel.name_range,
                ));
            }
        }
    }
    None
}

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

    // REQ-REF-09: a revision string of a migration.
    if let Some(refs) = revision_references(uri, pos, include_declaration, state) {
        return refs;
    }

    // Columns declared on a mixin/base class live outside `file_models`.
    let mixin_col = state.file_mixins.get(uri).and_then(|mixins| {
        mixins
            .iter()
            .flat_map(|m| m.attributes.columns.values())
            .find(|c| pos_in(pos, c.name_range))
            .map(|c| (c.name.clone(), c.db_name().to_string(), c.name_range))
    });
    if let Some((name, db_name, range)) = mixin_col {
        return with_declaration(
            collect_mixin_column_refs(uri, &name, &db_name, range, state),
            range,
        );
    }

    // REQ-REF-04: the caret on a mixin / abstract base class name: every model and mixin
    // that lists it among its bases.
    let mixin_name = state.file_mixins.get(uri).and_then(|mixins| {
        mixins
            .iter()
            .find(|m| pos_in(pos, m.name_range))
            .map(|m| (m.name.clone(), m.name_range))
    });
    if let Some((name, range)) = mixin_name {
        return with_declaration(collect_subclass_refs(&name, state), range);
    }

    let hit = {
        let Some(file_models) = state.file_models.get(uri) else {
            return vec![];
        };
        target_at(&file_models, pos)
    };

    match hit {
        Some((Target::Model { name, table }, range)) => {
            with_declaration(collect_model_refs(&name, table.as_deref(), state), range)
        }
        Some((
            Target::Column {
                model,
                table,
                name,
                db_name,
            },
            range,
        )) => with_declaration(
            collect_column_refs(&model, table.as_deref(), &name, &db_name, state),
            range,
        ),
        Some((Target::Relationship { model, name }, range)) => {
            with_declaration(collect_relationship_refs(&model, &name, state), range)
        }
        None => vec![],
    }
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
                halves: None,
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

    // ── Real-extractor fixtures (F17) ────────────────────────────────────────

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

    /// Location of `len` bytes starting `off` columns after the first `needle` in `src`.
    fn loc_at(u: &Uri, src: &str, needle: &str, off: u32, len: u32) -> Location {
        let start = at(src, needle, off);
        Location {
            uri: u.clone(),
            range: tower_lsp_server::ls_types::Range {
                start,
                end: Position {
                    line: start.line,
                    character: start.character + len,
                },
            },
        }
    }

    const MIG_A: &str = "from alembic import op\nrevision = \"0001\"\ndown_revision = None\n";
    const MIG_B: &str = "from alembic import op\nrevision = \"0002\"\ndown_revision = \"0001\"\n";
    const MIG_M: &str = "from alembic import op\nrevision = \"0003\"\ndown_revision = (\"0001\", \"0002\")\ndepends_on = \"0002\"\n";
    const MIG_D: &str = "from alembic import op\nrevision = \"0009\"\ndown_revision = \"nope\"\n";

    #[test]
    fn req_arn_03_references_on_revision_list_child_strings_sorted() {
        let state = WorkspaceState::new();
        let a = index_mig(&state, "file:///v/0001.py", MIG_A);
        let b = index_mig(&state, "file:///v/0002.py", MIG_B);
        let m = index_mig(&state, "file:///v/0003.py", MIG_M);
        let expected = vec![
            loc_at(&b, MIG_B, "\"0001\"", 1, 4),
            loc_at(&m, MIG_M, "\"0001\"", 1, 4),
        ];
        // From the defining literal, without and with the declaration.
        let own = at(MIG_A, "\"0001\"", 2);
        assert_eq!(provide_references(&a, own, false, &state), expected);
        let mut with_decl = vec![loc_at(&a, MIG_A, "\"0001\"", 1, 4)];
        with_decl.extend(expected.clone());
        assert_eq!(provide_references(&a, own, true, &state), with_decl);
        // From a child's pointer: same set, declaration is the parent's literal.
        let ptr = at(MIG_B, "\"0001\"", 2);
        assert_eq!(provide_references(&b, ptr, false, &state), expected);
        assert_eq!(provide_references(&b, ptr, true, &state), with_decl);
    }

    #[test]
    fn req_arn_03_depends_on_strings_are_included_in_document_order() {
        let state = WorkspaceState::new();
        index_mig(&state, "file:///v/0001.py", MIG_A);
        let b = index_mig(&state, "file:///v/0002.py", MIG_B);
        let m = index_mig(&state, "file:///v/0003.py", MIG_M);
        let refs = provide_references(&b, at(MIG_B, "\"0002\"", 2), false, &state);
        assert_eq!(
            refs,
            vec![
                loc_at(&m, MIG_M, "\"0002\"", 1, 4),
                loc_at(&m, MIG_M, "depends_on = \"0002\"", 14, 4),
            ]
        );
    }

    #[test]
    fn req_arn_03_head_and_dangling_return_empty() {
        let state = WorkspaceState::new();
        index_mig(&state, "file:///v/0001.py", MIG_A);
        index_mig(&state, "file:///v/0002.py", MIG_B);
        let m = index_mig(&state, "file:///v/0003.py", MIG_M);
        let d = index_mig(&state, "file:///v/0009.py", MIG_D);
        // 0003 is a head: nothing names it; with the declaration it is the literal alone.
        assert!(provide_references(&m, at(MIG_M, "\"0003\"", 2), false, &state).is_empty());
        assert_eq!(
            provide_references(&m, at(MIG_M, "\"0003\"", 2), true, &state),
            vec![loc_at(&m, MIG_M, "\"0003\"", 1, 4)]
        );
        // A pointer to a revision no file defines resolves to nothing at all.
        assert!(provide_references(&d, at(MIG_D, "nope", 1), true, &state).is_empty());
    }

    const POST_SRC: &str = r#"from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column


class Base(DeclarativeBase):
    pass


class Post(Base):
    __tablename__ = "posts"
    id: Mapped[int] = mapped_column(primary_key=True)
    full_name_attr: Mapped[str] = mapped_column("full_name")
"#;

    const OPS: &str = r#"from alembic import op
import sqlalchemy as sa
revision = "m1"
down_revision = None


def upgrade():
    op.add_column("posts", sa.Column("full_name", sa.String()))
    op.drop_column("users", "id")
    op.create_table("posts2", sa.Column("full_name", sa.String()))


def downgrade():
    op.drop_column("posts", "full_name")
    op.alter_column("posts", "old", new_column_name="full_name")
    op.alter_column("posts", "id", nullable=False)
    op.drop_table("Post")
"#;

    #[test]
    fn req_arn_07_model_references_include_op_table_strings_by_table_name_only() {
        let state = WorkspaceState::new();
        let post = index_py(&state, "file:///post.py", POST_SRC);
        let ops = index_mig(&state, "file:///v/m1.py", OPS);
        let name_pos = at(POST_SRC, "Post(Base)", 1);
        let refs = provide_references(&post, name_pos, false, &state);
        let expected = vec![
            loc_at(&ops, OPS, "add_column(\"posts\"", 12, 5),
            loc_at(&ops, OPS, "drop_column(\"posts\"", 13, 5),
            loc_at(&ops, OPS, "alter_column(\"posts\", \"old\"", 14, 5),
            loc_at(&ops, OPS, "alter_column(\"posts\", \"id\"", 14, 5),
        ];
        // `users`, `posts2` and the class name `"Post"` are not mentions; every other op on
        // `posts` is. (Locations are plain, edit-free values: REQ-ARN-09.)
        let mut got = refs.clone();
        got.sort_by_key(|l| (l.range.start.line, l.range.start.character));
        assert_eq!(got, expected);
        // `includeDeclaration` only adds the class name.
        let with_decl = provide_references(&post, name_pos, true, &state);
        assert_eq!(with_decl.len(), expected.len() + 1);
        assert_eq!(with_decl[0].uri, post);
    }

    #[test]
    fn req_arn_07_model_without_table_name_gets_no_op_mentions() {
        let state = WorkspaceState::new();
        let u = uri("file:///post.py");
        let mut post = simple_model("Post", "posts", rng(0, 6, 0, 10));
        post.table_name = None;
        state.update_file(&u, vec![post]);
        index_mig(&state, "file:///v/m1.py", OPS);
        assert!(provide_references(&u, pos(0, 7), false, &state).is_empty());
    }

    #[test]
    fn req_arn_08_column_references_match_attr_or_db_name_on_the_right_table() {
        let state = WorkspaceState::new();
        let post = index_py(&state, "file:///post.py", POST_SRC);
        let ops = index_mig(&state, "file:///v/m1.py", OPS);
        // `full_name_attr = mapped_column("full_name")`: DB name `full_name`.
        let attr = at(POST_SRC, "full_name_attr", 2);
        let mut got = provide_references(&post, attr, false, &state);
        got.sort_by_key(|l| (l.range.start.line, l.range.start.character));
        assert_eq!(
            got,
            vec![
                // add_column's nested `Column("full_name")`
                loc_at(&ops, OPS, "sa.Column(\"full_name\"", 11, 9),
                // drop_column("posts", "full_name")
                loc_at(&ops, OPS, "drop_column(\"posts\", \"full_name\"", 22, 9),
                // alter_column(..., new_column_name="full_name")
                loc_at(&ops, OPS, "new_column_name=\"full_name\"", 17, 9),
            ]
        );
    }

    #[test]
    fn req_arn_08_other_tables_ops_are_not_mentions() {
        let state = WorkspaceState::new();
        let post = index_py(&state, "file:///post.py", POST_SRC);
        let ops = index_mig(&state, "file:///v/m1.py", OPS);
        // `Post.id` is mentioned by `alter_column("posts", "id")` but not by the `users` drop.
        let got = provide_references(&post, at(POST_SRC, "id: Mapped", 0), false, &state);
        assert_eq!(
            got,
            vec![loc_at(&ops, OPS, "alter_column(\"posts\", \"id\"", 23, 2)]
        );
    }

    #[test]
    fn req_ref_04_caret_on_mixin_name_lists_inheriting_models_and_mixins() {
        let state = WorkspaceState::new();
        let mixin_src = "from sqlalchemy.orm import Mapped, mapped_column\n\n\nclass TimeMixin:\n    created: Mapped[int] = mapped_column()\n\n\nclass AuditMixin(TimeMixin):\n    who: Mapped[str] = mapped_column()\n";
        let model_src = "from sqlalchemy.orm import Mapped, mapped_column\n\n\nclass User(TimeMixin, Base):\n    __tablename__ = \"users\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n";
        let mixin_u = index_py(&state, "file:///mixin.py", mixin_src);
        let model_u = index_py(&state, "file:///user.py", model_src);
        state.link_inheritance();

        let refs = provide_references(&mixin_u, at(mixin_src, "TimeMixin", 2), false, &state);
        assert_eq!(refs.len(), 2, "{refs:?}");
        assert!(
            refs.iter()
                .any(|l| l.uri == model_u && l.range.start.line == 3)
        );
        assert!(
            refs.iter()
                .any(|l| l.uri == mixin_u && l.range.start.line == 7)
        );
    }

    #[test]
    fn multibyte_revision_and_op_sites_reference_with_byte_ranges() {
        let state = WorkspaceState::new();
        let post_src = "from sqlalchemy.orm import Mapped, mapped_column\n\n\nclass Post(Base):\n    __tablename__ = \"posts\"\n    ñame: Mapped[str] = mapped_column()\n";
        let post_u = index_py(&state, "file:///post.py", post_src);
        let a_src = "from alembic import op\nrevision = \"ré1\"\ndown_revision = None\n";
        let b_src = "from alembic import op\nimport sqlalchemy as sa\nrevision = \"ré2\"\ndown_revision = \"ré1\"\n\n\ndef upgrade():\n    op.add_column(\"posts\", sa.Column(\"ñame\", sa.String()))\n";
        let a = index_mig(&state, "file:///v/a.py", a_src);
        let b = index_mig(&state, "file:///v/b.py", b_src);
        let text = |src: &str, l: &Location| -> String {
            let line = src.lines().nth(l.range.start.line as usize).unwrap();
            line[l.range.start.character as usize..l.range.end.character as usize].to_string()
        };

        // Revision `ré1`, caret after the `é`: the child's down_revision string, content only.
        let refs = provide_references(&a, at(a_src, "ré1", 3), false, &state);
        assert_eq!(refs.len(), 1, "{refs:?}");
        assert_eq!(refs[0].uri, b);
        assert_eq!(text(b_src, &refs[0]), "ré1");

        // Column `ñame` on the model: the migration's column string.
        let refs = provide_references(&post_u, at(post_src, "ñame", 3), false, &state);
        let op_ref = refs.iter().find(|l| l.uri == b).expect("op column mention");
        assert_eq!(text(b_src, op_ref), "ñame");
    }

    // A string FK is a model reference on its table half and a column reference on its
    // column half.
    #[test]
    fn fk_reference_ranges_are_the_half_naming_the_target() {
        let src = r#"from sqlalchemy import ForeignKey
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
"#;
        let state = WorkspaceState::new();
        let u = index_py(&state, "file:///m.py", src);
        let model_refs = provide_references(&u, at(src, "User(Base)", 1), false, &state);
        assert!(
            model_refs.contains(&loc_at(&u, src, "\"users.id\"", 1, 5)),
            "{model_refs:?}"
        );
        let col_refs = provide_references(&u, at(src, "id: Mapped", 1), false, &state);
        assert_eq!(col_refs, vec![loc_at(&u, src, "\"users.id\"", 7, 2)]);
    }
}
