/// F04 — Context-aware hover cards for SQLAlchemy and Alembic constructs.
///
/// Returns `None` (null response) for non-SQLAlchemy symbols so the companion
/// Python LSP can answer generic Python hover (REQ-HOV-09, constitution P5).
use tower_lsp_server::ls_types::{
    Hover, HoverContents, MarkupContent, MarkupKind, Position, Range, Uri,
};

use crate::query::{content_of, op_column_mentions, revision_site, with_model, with_table_model};
use crate::{
    alembic::DownRevision,
    model::types::{Column, ForeignKeyRef, Model, Relationship},
    state::{FkColumn, FkTarget, WorkspaceState},
};

// ── Range helpers ─────────────────────────────────────────────────────────────

fn model_range(r: crate::model::types::Range) -> Range {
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

fn pos_in(pos: Position, r: crate::model::types::Range) -> bool {
    let after_start =
        pos.line > r.start_line || (pos.line == r.start_line && pos.character >= r.start_col);
    let before_end = pos.line < r.end_line || (pos.line == r.end_line && pos.character < r.end_col);
    after_start && before_end
}

// ── Cascade token glossary ────────────────────────────────────────────────────

fn cascade_doc(token: &str) -> Option<&'static str> {
    match token.trim() {
        "save-update" => {
            Some("Cascade session `add()` to related objects when the parent is added.")
        }
        "merge" => Some("Cascade `session.merge()` to related objects."),
        "expunge" => Some("Cascade `session.expunge()` to related objects."),
        "delete" => Some("Delete related objects when the parent is deleted."),
        "delete-orphan" => {
            Some("Delete related objects when they are de-associated from the parent.")
        }
        "refresh-expire" => {
            Some("Cascade `session.refresh()` and `session.expire()` to related objects.")
        }
        "all" => Some("`save-update` + `merge` + `refresh-expire` + `expunge` + `delete`."),
        _ => None,
    }
}

// ── Card renderers ─────────────────────────────────────────────────────────────

fn attr_key<'a>(r: &crate::model::types::Range, name: &'a str) -> (u32, u32, &'a str) {
    (r.start_line, r.start_col, name)
}

/// Every column of `model` (inherited first, then its own) in declaration order:
/// by source range, then by name. A declared column shadows an inherited one.
fn ordered_columns(model: &Model) -> Vec<&Column> {
    let mut inherited: Vec<&Column> = model
        .inherited
        .columns
        .values()
        .filter(|c| !model.columns.contains_key(&c.name))
        .collect();
    inherited
        .sort_by(|a, b| attr_key(&a.name_range, &a.name).cmp(&attr_key(&b.name_range, &b.name)));
    let mut own: Vec<&Column> = model.columns.values().collect();
    own.sort_by(|a, b| attr_key(&a.name_range, &a.name).cmp(&attr_key(&b.name_range, &b.name)));
    inherited.extend(own);
    inherited
}

/// Every relationship of `model` (inherited first, then its own) in declaration order.
fn ordered_relationships(model: &Model) -> Vec<&Relationship> {
    let mut inherited: Vec<&Relationship> = model
        .inherited
        .relationships
        .values()
        .filter(|r| !model.relationships.contains_key(&r.name))
        .collect();
    inherited
        .sort_by(|a, b| attr_key(&a.name_range, &a.name).cmp(&attr_key(&b.name_range, &b.name)));
    let mut own: Vec<&Relationship> = model.relationships.values().collect();
    own.sort_by(|a, b| attr_key(&a.name_range, &a.name).cmp(&attr_key(&b.name_range, &b.name)));
    inherited.extend(own);
    inherited
}

/// True when `inner` lies within `outer`.
fn range_within(inner: crate::model::types::Range, outer: crate::model::types::Range) -> bool {
    (inner.start_line, inner.start_col) >= (outer.start_line, outer.start_col)
        && (inner.end_line, inner.end_col) <= (outer.end_line, outer.end_col)
}

/// The class an attribute card describes: a mapped model, or a mixin / abstract base with the
/// number of models inheriting the attribute from it.
#[derive(Clone, Copy)]
enum Owner {
    Model,
    Mixin { users: usize },
}

/// The class in `file` whose body declares attribute `attr` at `name_range`: a model declaring
/// it as its own column / relationship, else a mixin / abstract base.
fn declaring_class(
    file: &Uri,
    attr: &str,
    name_range: crate::model::types::Range,
    state: &WorkspaceState,
) -> Option<String> {
    let model = state.file_models.get(file).and_then(|ms| {
        ms.iter()
            .find(|m| {
                range_within(name_range, m.full_range)
                    && (m.columns.contains_key(attr) || m.relationships.contains_key(attr))
            })
            .map(|m| m.name.clone())
    });
    model.or_else(|| {
        state.file_mixins.get(file).and_then(|ms| {
            ms.iter()
                .find(|m| {
                    range_within(name_range, m.full_range)
                        && (m.attributes.columns.contains_key(attr)
                            || m.attributes.relationships.contains_key(attr))
                })
                .map(|m| m.name.clone())
        })
    })
}

/// `| inherited from |` row for attribute `attr` of `model` (indexed in `uri`) when the model
/// does not declare it itself: it carries an `origin` file, is only in `model.inherited`
/// (`own` false), or was merged from a same-file base (its name lies outside the class body).
/// The row names the declaring class; when that class cannot be found there is no row.
fn inherited_row(
    uri: &Uri,
    model: &Model,
    attr: &str,
    name_range: crate::model::types::Range,
    origin: Option<&Uri>,
    own: bool,
    state: &WorkspaceState,
) -> Option<String> {
    if origin.is_none() && own && range_within(name_range, model.full_range) {
        return None;
    }
    let file = origin.unwrap_or(uri);
    let class = declaring_class(file, attr, name_range, state)?;
    if file == uri && class == model.name {
        return None;
    }
    Some(format!(
        "| inherited from | `{class}` · {}:{} |\n",
        file_label(file),
        name_range.start_line + 1
    ))
}

/// Models inheriting `attr` as declared at `name_range` in `file` (directly or through
/// subclasses, in any file). The model promoted from the declaring class itself
/// (`class_range`) is not a user.
fn mixin_users(
    file: &Uri,
    class_range: crate::model::types::Range,
    attr: &str,
    name_range: crate::model::types::Range,
    column: bool,
    state: &WorkspaceState,
) -> usize {
    state
        .file_models
        .iter()
        .map(|e| {
            let model_uri = e.key();
            e.value()
                .iter()
                .filter(|m| !(model_uri == file && m.full_range == class_range))
                .filter(|m| {
                    let found = if column {
                        m.column(attr).map(|c| (c.name_range, c.origin.as_ref()))
                    } else {
                        m.relationship(attr)
                            .map(|r| (r.name_range, r.origin.as_ref()))
                    };
                    found.is_some_and(|(r, origin)| {
                        r == name_range && origin.unwrap_or(model_uri) == file
                    })
                })
                .count()
        })
        .sum()
}

fn used_by_models_row(users: usize) -> String {
    let noun = if users == 1 { "model" } else { "models" };
    format!("| used by | {users} {noun} |\n")
}

fn column_card(
    uri: &Uri,
    model: &Model,
    owner: Owner,
    col_name: &str,
    state: &WorkspaceState,
) -> String {
    let col = match model.column(col_name) {
        Some(c) => c,
        None => return String::new(),
    };
    let table = model.table_name.as_deref().unwrap_or("—");

    let mut md = format!("**{}.{}**", model.name, col_name);
    let pk_flag = if col.args.primary_key {
        " *(column, pk)*"
    } else if col.foreign_key.is_some() {
        " *(column, FK)*"
    } else {
        " *(column)*"
    };
    md.push_str(pk_flag);
    md.push_str("\n\n---\n");
    md.push_str("| | |\n|---|---|\n");
    if let Some(row) = inherited_row(
        uri,
        model,
        col_name,
        col.name_range,
        col.origin.as_ref(),
        model.columns.contains_key(col_name),
        state,
    ) {
        md.push_str(&row);
    }
    if let Owner::Model = owner {
        md.push_str(&format!("| table | `{}` |\n", table));
    }

    // DB-column alias (`Column.key` is the database name when it differs from the attribute)
    if let Some(alias) = &col.key {
        if alias != col_name {
            md.push_str(&format!(
                "| column | `{}` ← aliased (attr `{}`) |\n",
                alias, col_name
            ));
        }
    }

    // Type
    let mapped = format!("Mapped[{}]", col.mapped_type);
    match &col.sql_type {
        Some(sql) => md.push_str(&format!("| type | `{mapped}` · `{sql}` |\n")),
        None => md.push_str(&format!("| type | `{mapped}` |\n")),
    }

    // Flags
    md.push_str(&format!(
        "| nullable | {} &nbsp;&nbsp; unique &nbsp; {} &nbsp;&nbsp; primary key &nbsp; {} |\n",
        col.args.nullable, col.args.unique, col.args.primary_key,
    ));

    // Default
    if let Some(ref def) = col.args.default {
        md.push_str(&format!("| default | `{}` |\n", def));
    } else {
        md.push_str("| default | — |\n");
    }
    if let Some(sd) = &col.args.server_default {
        md.push_str(&format!("| server_default | `{}` |\n", sd));
    }
    if let Some(comment) = &col.comment {
        md.push_str(&format!("| comment | {} |\n", comment));
    }

    // Index/constraint membership from __table_args__
    let db_col = col.db_name();
    let in_index: Vec<String> = model
        .table_args
        .iter()
        .filter(|ta| ta.columns.iter().any(|c| c == db_col))
        .filter_map(|ta| ta.name.clone())
        .collect();
    if !in_index.is_empty() {
        md.push_str(&format!("| index | `{}` |\n", in_index.join(", ")));
    }

    // doc
    if let Some(ref doc) = col.doc {
        md.push_str(&format!("| doc | {} |\n", doc));
    }

    // Cross-file FK target (table string or `Model.col` attribute form)
    if let Some(fk) = &col.foreign_key {
        let resolved = state.resolve_fk_target(fk);
        let target_line = match &resolved {
            Some(t) => {
                let tm = &t.model;
                let tbl = tm.table_name.as_deref().unwrap_or(&tm.name);
                let (db, owner, attr) = match &t.column {
                    Some(c) => (c.column.db_name(), c.owner.as_str(), c.column.name.as_str()),
                    None => (fk.column.as_str(), tm.name.as_str(), fk.column.as_str()),
                };
                let missing = if t.column.is_none() {
                    " *(column not found)*"
                } else {
                    ""
                };
                format!("→ `{}.{}` ({}.{}){}", tbl, db, owner, attr, missing)
            }
            None => format!("→ `{}.{}` *(target not in workspace)*", fk.table, fk.column),
        };
        md.push_str(&format!("| foreign | {} |\n", target_line));

        // Relationships that ride on this FK
        if let (Owner::Model, Some(t)) = (owner, &resolved) {
            let backing: Vec<String> = ordered_relationships(model)
                .into_iter()
                .filter(|rel| {
                    rel.target_model == t.model.name
                        || t.column
                            .as_ref()
                            .is_some_and(|c| rel.target_model == c.owner)
                })
                .map(|rel| {
                    let counterpart = rel.back_populates.as_deref().unwrap_or("?");
                    format!(
                        "`{}.{}` ↔ `{}.{}`",
                        model.name, rel.name, rel.target_model, counterpart
                    )
                })
                .collect();
            if !backing.is_empty() {
                md.push_str(&format!("| backs | {} |\n", backing.join(", ")));
            }
        }
    }

    // A mixin's column is used by the models inheriting it; FKs name tables, not mixins.
    if let Owner::Mixin { users } = owner {
        md.push_str(&used_by_models_row(users));
        return md;
    }

    // Used-by: FKs from models (including this one) pointing at this column, plus the
    // relationships that target this model. Sorted and de-duplicated.
    {
        let db_name = col.db_name();
        // Phase 1 (under the map guard): FKs whose column half could name this column, with the
        // relationship lines of their model. The resolver re-locks the map, so phase 2 runs
        // after the guard is gone.
        struct Candidate {
            fk: ForeignKeyRef,
            label: String,
            rel_lines: Vec<String>,
        }
        let mut candidates: Vec<Candidate> = Vec::new();
        for entry in state.file_models.iter() {
            for other_model in entry.value().iter() {
                let mut rel_lines: Option<Vec<String>> = None;
                for other_col in other_model.all_columns() {
                    if other_model.name == model.name && other_col.name == col_name {
                        continue;
                    }
                    let Some(fk) = &other_col.foreign_key else {
                        continue;
                    };
                    if fk.column != col_name
                        && fk.column != db_name
                        && col.table_key.as_deref() != Some(fk.column.as_str())
                    {
                        continue;
                    }
                    let rels = rel_lines.get_or_insert_with(|| {
                        ordered_relationships(other_model)
                            .into_iter()
                            .filter(|rel| rel.target_model == model.name)
                            .map(|rel| {
                                let bp = rel.back_populates.as_deref().unwrap_or("?");
                                format!(
                                    "rel `{}.{}` ↔ `{}.{}`",
                                    other_model.name, rel.name, model.name, bp
                                )
                            })
                            .collect()
                    });
                    candidates.push(Candidate {
                        fk: fk.clone(),
                        label: format!(
                            "FK  `{}.{}` → `{}.{}`",
                            other_model
                                .table_name
                                .as_deref()
                                .unwrap_or(&other_model.name),
                            other_col.db_name(),
                            table,
                            db_name
                        ),
                        rel_lines: rels.clone(),
                    });
                }
            }
        }
        let mut fk_lines: Vec<String> = Vec::new();
        let mut rel_lines: Vec<String> = Vec::new();
        for cand in candidates {
            // Schema-exact: only the FKs the shared resolver sends to this very column.
            let here = state
                .resolve_fk(&cand.fk.table, &cand.fk.column, cand.fk.attribute)
                .and_then(|t| t.column)
                .is_some_and(|c| {
                    c.class_uri == *uri && c.owner == model.name && c.column.name == col_name
                });
            if here {
                fk_lines.push(cand.label);
                rel_lines.extend(cand.rel_lines);
            }
        }
        fk_lines.sort();
        fk_lines.dedup();
        rel_lines.sort();
        rel_lines.dedup();
        let used_by: Vec<String> = fk_lines.into_iter().chain(rel_lines).collect();
        if used_by.is_empty() {
            md.push_str("| used by | — *(no relationship references this column)* |\n");
        } else {
            let cap = 6;
            let total = used_by.len();
            let shown: Vec<&str> = used_by.iter().take(cap).map(|s| s.as_str()).collect();
            let used_cell = if total > cap {
                format!("{} … +{} more", shown.join("<br>"), total - cap)
            } else {
                shown.join("<br>")
            };
            md.push_str(&format!("| used by | {} |\n", used_cell));
        }
    }

    md
}

fn fk_string_card(fk: &ForeignKeyRef, state: &WorkspaceState) -> String {
    let (table, column) = (&fk.table, &fk.column);
    let mut md = format!("**ForeignKey(`\"{}.{}\"`)**\n\n---\n", table, column);
    match state.resolve_fk_target(fk) {
        Some(target) => {
            let tm = &target.model;
            let tbl = tm.table_name.as_deref().unwrap_or(&tm.name);
            let (db, owner, attr) = match &target.column {
                Some(c) => (c.column.db_name(), c.owner.as_str(), c.column.name.as_str()),
                None => (column.as_str(), tm.name.as_str(), column.as_str()),
            };
            md.push_str(&format!("→ `{}.{}` ({}.{})\n", tbl, db, owner, attr));
            if target.column.is_none() {
                md.push_str(&format!(
                    "\n*Column `{}` not found on `{}`.*\n",
                    column, tm.name
                ));
            }
            md.push_str(&format!("\nDefined in `{}`", target.uri.as_str()));
        }
        None => {
            md.push_str(&format!(
                "→ `{}.{}` *(target table not in workspace)*\n",
                table, column
            ));
        }
    }
    md
}

/// Card of the column an FK resolved to, on the class that declares it (an STI subclass may
/// declare a column of its base's table). Empty when the declaring class is not indexed.
fn fk_column_card(target: &FkTarget, col: &FkColumn, state: &WorkspaceState) -> String {
    if col.owner == target.model.name && col.class_uri == target.uri {
        return column_card(
            &target.uri,
            &target.model,
            Owner::Model,
            &col.column.name,
            state,
        );
    }
    let declaring = state
        .file_models
        .get(&col.class_uri)
        .and_then(|models| models.iter().find(|m| m.name == col.owner).cloned());
    match declaring {
        Some(m) => column_card(&col.class_uri, &m, Owner::Model, &col.column.name, state),
        None => String::new(),
    }
}

/// FK string hover: the table owner's card on the table half, the declaring class's column card
/// on the column half; the FK card when the half does not resolve or the literal cannot be split.
fn fk_hover(fk: &ForeignKeyRef, pos: Position, state: &WorkspaceState) -> Hover {
    if let Some((table, column)) = fk.halves {
        let target = state.resolve_fk_target(fk);
        if pos_in(pos, table) {
            let md = match &target {
                Some(t) => model_card(&t.model, state),
                None => fk_string_card(fk, state),
            };
            return hover_response(md, table);
        }
        if pos_in(pos, column) {
            let md = target
                .as_ref()
                .and_then(|t| t.column.as_ref().map(|c| fk_column_card(t, c, state)))
                .filter(|md| !md.is_empty())
                .unwrap_or_else(|| fk_string_card(fk, state));
            return hover_response(md, column);
        }
    }
    hover_response(fk_string_card(fk, state), fk.range)
}

fn cardinality(rel: &Relationship) -> String {
    if let Some(ref sec) = rel.secondary {
        format!("list[{}] (m2m via `{}`)", rel.target_model, sec)
    } else if rel.is_list {
        format!("list[{}]", rel.target_model)
    } else {
        format!("→ {}", rel.target_model)
    }
}

fn relationship_card(
    uri: &Uri,
    model: &Model,
    owner: Owner,
    rel_name: &str,
    state: &WorkspaceState,
) -> String {
    let rel = match model.relationship(rel_name) {
        Some(r) => r,
        None => return String::new(),
    };

    let mut md = format!("**{}.{}** *(relationship)*\n\n---\n", model.name, rel_name);
    md.push_str("| | |\n|---|---|\n");
    if let Some(row) = inherited_row(
        uri,
        model,
        rel_name,
        rel.name_range,
        rel.origin.as_ref(),
        model.relationships.contains_key(rel_name),
        state,
    ) {
        md.push_str(&row);
    }

    // Target + cardinality
    let cardinality = cardinality(rel);
    // Verify target exists in index
    if state.model_index.contains_key(&rel.target_model) {
        md.push_str(&format!("| target | {} |\n", cardinality));
    } else {
        md.push_str(&format!(
            "| target | {} *(unresolved)* |\n",
            rel.target_model
        ));
    }

    if let Some(ref bp) = rel.back_populates {
        md.push_str(&format!("| back_populates | `{}` |\n", bp));
    }
    if let Some(uselist) = rel.uselist {
        md.push_str(&format!("| uselist | `{}` |\n", uselist));
    }
    if let Some(ref lazy) = rel.lazy {
        md.push_str(&format!("| lazy | `{}` |\n", lazy));
    }
    if let Some(ref cascade) = rel.cascade {
        md.push_str(&format!("| cascade | `{}` |\n", cascade));
    }
    if rel.viewonly == Some(true) {
        md.push_str("| viewonly | true |\n");
    }
    if let Owner::Mixin { users } = owner {
        md.push_str(&used_by_models_row(users));
    }

    md
}

fn back_populates_card(target_model: &str, counterpart: &str, state: &WorkspaceState) -> String {
    let not_found = || {
        format!(
            "**back_populates** `\"{}\"`\n\n*Target model `{}` not found in workspace.*",
            counterpart, target_model
        )
    };
    with_model(state, target_model, |_, target| {
        if let Some(rel) = target.relationship(counterpart) {
            // Render the counterpart relationship card
            let mut md = format!(
                "**back_populates** `\"{}\"` → **{}.{}**\n\n---\n",
                counterpart, target_model, counterpart
            );
            md.push_str("| | |\n|---|---|\n");
            md.push_str(&format!("| target | {} |\n", cardinality(rel)));
            if let Some(ref sec) = rel.secondary {
                md.push_str(&format!("| secondary | `{}` |\n", sec));
            }
            if let Some(ref lazy) = rel.lazy {
                md.push_str(&format!("| lazy | `{}` |\n", lazy));
            }
            md
        } else {
            format!(
                "**back_populates** `\"{}\"`\n\n*Counterpart `{}.{}` not found on target model.*",
                counterpart, target_model, counterpart
            )
        }
    })
    .unwrap_or_else(not_found)
}

fn cascade_card(cascade_str: &str) -> String {
    let tokens: Vec<&str> = cascade_str.split(',').collect();
    let mut md = format!("**cascade** `\"{}\"`\n\n---\n", cascade_str);
    md.push_str("| Token | Meaning |\n|---|---|\n");
    for tok in &tokens {
        let tok = tok.trim();
        if let Some(doc) = cascade_doc(tok) {
            md.push_str(&format!("| `{}` | {} |\n", tok, doc));
        } else {
            md.push_str(&format!("| `{}` | ⚠ unknown cascade token |\n", tok));
        }
    }
    md
}

fn model_card(model: &Model, state: &WorkspaceState) -> String {
    let table = model.table_name.as_deref().unwrap_or("—");

    let title = if model.bases.is_empty() {
        format!("class {}", model.name)
    } else {
        format!("class {}({})", model.name, model.bases.join(", "))
    };
    let mut md = format!("**{}** *(model)*\n\n---\n", title);
    md.push_str("| | |\n|---|---|\n");

    if model.table_name.is_some() {
        md.push_str(&format!("| table | `{}` |\n", table));
    } else {
        md.push_str("| table | — *(no __tablename__)* |\n");
    }

    // Column summary (declared + inherited): count + highlights + capped preview
    let cols = ordered_columns(model);
    let n_cols = cols.len();
    let pk_names: Vec<&str> = cols
        .iter()
        .filter(|c| c.args.primary_key)
        .map(|c| c.name.as_str())
        .collect();
    let unique_names: Vec<&str> = cols
        .iter()
        .filter(|c| c.args.unique && !c.args.primary_key)
        .map(|c| c.name.as_str())
        .collect();
    let fk_count = cols.iter().filter(|c| c.foreign_key.is_some()).count();

    let mut highlights = Vec::new();
    for pk in &pk_names {
        highlights.push(format!("pk {}", pk));
    }
    for uq in &unique_names {
        highlights.push(format!("unique {}", uq));
    }
    if fk_count > 0 {
        highlights.push(format!("{} fk", fk_count));
    }

    let col_names: Vec<&str> = cols.iter().map(|c| c.name.as_str()).collect();
    let preview_cap = 6usize;
    let preview = if col_names.len() <= preview_cap {
        col_names.join(", ")
    } else {
        let shown = col_names[..preview_cap].join(", ");
        format!("{} … +{} more", shown, col_names.len() - preview_cap)
    };

    let highlights_str = if highlights.is_empty() {
        String::new()
    } else {
        format!("  ·  {}", highlights.join("  ·  "))
    };
    let col_cell = if preview.is_empty() {
        format!("{}{}", n_cols, highlights_str)
    } else if highlights.is_empty() {
        format!("{}  —  {}", n_cols, preview)
    } else {
        format!("{}{}  —  {}", n_cols, highlights_str, preview)
    };
    md.push_str(&format!("| columns | {} |\n", col_cell));

    // Relationship summary (declared + inherited)
    let rels = ordered_relationships(model);
    let n_rels = rels.len();
    if n_rels > 0 {
        let rel_cap = 3usize;
        let rel_previews: Vec<String> = rels
            .iter()
            .take(rel_cap)
            .map(|rel| {
                let resolved = if state.model_index.contains_key(&rel.target_model) {
                    rel.target_model.clone()
                } else {
                    format!("{} *(unresolved)*", rel.target_model)
                };
                let kind = if rel.is_list {
                    format!("list[{}]", resolved)
                } else {
                    format!("→ {}", resolved)
                };
                format!("`{}` {}", rel.name, kind)
            })
            .collect();
        let rel_summary = if n_rels > rel_cap {
            format!(
                "{}  … +{} more",
                rel_previews.join("  ·  "),
                n_rels - rel_cap
            )
        } else {
            rel_previews.join("  ·  ")
        };
        md.push_str(&format!("| relations | {}  ·  {} |\n", n_rels, rel_summary));
    }

    // Docstring
    if let Some(ref doc) = model.docstring {
        md.push_str(&format!("| doc | {} |\n", doc));
    }

    md
}

// ── Entry point ───────────────────────────────────────────────────────────────

/// Extract the Python identifier (word) at `pos` from `source` and return it
/// together with its character range on the line. Returns `None` if the cursor
/// is not on an identifier character.
fn word_at(source: &str, pos: Position) -> Option<(String, crate::model::types::Range)> {
    let line = source.lines().nth(pos.line as usize)?;
    if pos.character as usize > line.len() {
        return None;
    }
    let col = crate::util::positions::safe_byte_col(line, pos.character as usize);
    let start = line[..col]
        .char_indices()
        .rev()
        .find(|&(_, c)| !c.is_alphanumeric() && c != '_')
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(0);
    let rest = &line[col..];
    let end = col
        + rest
            .find(|c: char| !c.is_alphanumeric() && c != '_')
            .unwrap_or(rest.len());
    if start >= end {
        return None;
    }
    let word = &line[start..end];
    // Must start with a letter or underscore (not a number)
    if !word.starts_with(|c: char| c.is_alphabetic() || c == '_') {
        return None;
    }
    Some((
        word.to_string(),
        crate::model::types::Range {
            start_line: pos.line,
            start_col: start as u32,
            end_line: pos.line,
            end_col: end as u32,
        },
    ))
}

/// Byte offset of the start of `line` in `source`.
fn line_start_offset(source: &str, line: u32) -> Option<usize> {
    let mut offset = 0usize;
    let mut lines = source.split_inclusive('\n');
    for _ in 0..line {
        offset += lines.next()?.len();
    }
    Some(offset)
}

/// Lexical context of a source offset.
enum Lex {
    Code,
    Comment,
    /// Inside a string literal: byte offset of the opening quote and of the content span.
    Str {
        quote_start: usize,
        content: (usize, usize),
    },
}

/// Classify `offset` as code, comment or string literal by scanning `source` from the start.
fn classify(source: &str, offset: usize) -> Lex {
    let b = source.as_bytes();
    let mut i = 0usize;
    while i < b.len() && i <= offset {
        match b[i] {
            b'#' => {
                let start = i;
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
                if offset >= start && offset < i {
                    return Lex::Comment;
                }
            }
            q @ (b'"' | b'\'') => {
                let start = i;
                let triple = b[i..].starts_with(&[q, q, q]);
                i += if triple { 3 } else { 1 };
                let content_start = i.min(b.len());
                let mut content_end = b.len();
                while i < b.len() {
                    if b[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if triple {
                        if b[i..].starts_with(&[q, q, q]) {
                            content_end = i;
                            i += 3;
                            break;
                        }
                    } else if b[i] == q {
                        content_end = i;
                        i += 1;
                        break;
                    } else if b[i] == b'\n' {
                        content_end = i;
                        break;
                    }
                    i += 1;
                }
                let end = i.min(b.len());
                if offset >= start && offset < end.max(content_end) {
                    return Lex::Str {
                        quote_start: start,
                        content: (content_start, content_end.max(content_start)),
                    };
                }
            }
            _ => i += 1,
        }
    }
    Lex::Code
}

/// Openers after which a whole-string model name is a forward reference to that model.
const FORWARD_REF_OPENERS: &[&str] = &[
    "relationship(",
    "Mapped[",
    "WriteOnlyMapped[",
    "DynamicMapped[",
    "List[",
    "list[",
    "Optional[",
    "target=",
    "argument=",
];

/// True when `ident` at `offset` may name a model in this file's context: ordinary code, or a
/// string literal that consists of exactly the model name used as a forward reference
/// (`relationship("User")`, `Mapped["User"]`). Comments and other strings never qualify.
fn identifier_may_name_model(source: &str, ident: &str, offset: usize) -> bool {
    match classify(source, offset) {
        Lex::Code => true,
        Lex::Comment => false,
        Lex::Str {
            quote_start,
            content,
        } => {
            if source.get(content.0..content.1) != Some(ident) {
                return false;
            }
            let before = source[..quote_start].trim_end();
            FORWARD_REF_OPENERS.iter().any(|o| before.ends_with(o))
        }
    }
}

fn hover_response(md: String, range: crate::model::types::Range) -> Hover {
    Hover {
        contents: HoverContents::Markup(MarkupContent {
            kind: MarkupKind::Markdown,
            value: md,
        }),
        range: Some(model_range(range)),
    }
}

// ── Alembic navigation cards (F17) ────────────────────────────────────────────

/// Last two path segments of `uri` for cards (`versions/0002_add_posts.py`): the feature layer
/// holds no workspace root to make the path relative to.
fn file_label(uri: &Uri) -> String {
    let Some(path) = uri.to_file_path() else {
        return uri.as_str().to_string();
    };
    let parts: Vec<_> = path
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    parts[parts.len().saturating_sub(2)..].join("/")
}

/// `versions/abc123_add_users.py` → `add users` (Alembic's default `%(rev)s_%(slug)s` template).
fn filename_slug(label: &str) -> Option<String> {
    let name = label.rsplit('/').next().unwrap_or(label);
    let stem = name.strip_suffix(".py").unwrap_or(name);
    let (_, slug) = stem.split_once('_')?;
    let slug = slug.replace('_', " ");
    let slug = slug.trim();
    (!slug.is_empty()).then(|| slug.to_string())
}

fn down_ids(down: &DownRevision) -> Vec<&str> {
    match down {
        DownRevision::None => Vec::new(),
        DownRevision::Single(s) => vec![s.as_str()],
        DownRevision::Multiple(v) => v.iter().map(String::as_str).collect(),
    }
}

/// REQ-ARN-04: the revision card of the migration defining `target`'s revision. `None` when the
/// migration has no `revision`.
fn revision_card(target: &Uri, state: &WorkspaceState) -> Option<String> {
    let (id, message, parents, is_merge) = {
        let mf = state.migration_files.get(target)?;
        let id = mf.revision.clone()?;
        let parents: Vec<String> = down_ids(&mf.down_revision)
            .into_iter()
            .map(str::to_string)
            .collect();
        let is_merge = parents.len() >= 2;
        (id, mf.message.clone(), parents, is_merge)
    };
    let label = file_label(target);

    let mut children: Vec<String> = Vec::new();
    let mut dependents = 0usize;
    for entry in state.migration_files.iter() {
        let mf = entry.value();
        if down_ids(&mf.down_revision).contains(&id.as_str()) {
            children.push(
                mf.revision
                    .clone()
                    .unwrap_or_else(|| file_label(entry.key())),
            );
        }
        if mf.depends_on.contains(&id) {
            dependents += 1;
        }
    }
    children.sort();

    let mut roles = Vec::new();
    if children.is_empty() {
        roles.push("head");
    }
    if parents.is_empty() {
        roles.push("base");
    }
    if is_merge {
        roles.push("merge");
    }
    if children.len() >= 2 {
        roles.push("branch point");
    }
    let role = if roles.is_empty() {
        "—".to_string()
    } else {
        roles.join(" · ")
    };

    let message = message
        .or_else(|| filename_slug(&label))
        .map(|m| format!(" — {m}"))
        .unwrap_or_default();
    let mut md = format!("**{id}**{message}\n\n---\n| | |\n|---|---|\n");
    md.push_str(&format!("| file | `{label}` |\n"));
    md.push_str(&format!("| role | {role} |\n"));
    if !parents.is_empty() {
        let ps: Vec<String> = parents.iter().map(|p| format!("`{p}`")).collect();
        md.push_str(&format!("| parents | {} |\n", ps.join(", ")));
    }
    let mut kids = if children.len() == 1 {
        "1 child".to_string()
    } else {
        format!("{} children", children.len())
    };
    if !children.is_empty() {
        let shown: Vec<String> = children.iter().take(5).map(|c| format!("`{c}`")).collect();
        kids.push_str(&format!(" — {}", shown.join(", ")));
        if children.len() > 5 {
            kids.push_str(&format!(" +{} more", children.len() - 5));
        }
    }
    md.push_str(&format!("| children | {kids} |\n"));
    if dependents > 0 {
        let noun = if dependents == 1 {
            "dependent"
        } else {
            "dependents"
        };
        md.push_str(&format!("| dependents | {dependents} {noun} |\n"));
    }
    Some(md)
}

fn unmapped_table_text(table: &str, creates: bool) -> String {
    if creates {
        format!("Creates table `{table}`; no indexed model maps it yet.")
    } else {
        format!("No indexed model maps table `{table}`.")
    }
}

/// What the caret is on inside a migration, as owned data.
enum MigrationSite {
    Revision {
        id: String,
        own: bool,
    },
    Table {
        name: String,
        creates: bool,
    },
    Column {
        table: Option<String>,
        name: String,
        creates: bool,
    },
}

/// REQ-HOV-11 / REQ-HOV-12: revision card, or `op.*` table / column card.
fn migration_hover(uri: &Uri, pos: Position, state: &WorkspaceState) -> Option<Hover> {
    let (site, range) = {
        let mf = state.migration_files.get(uri)?;
        if let Some(s) = revision_site(state, uri, &mf, pos, pos_in) {
            (
                MigrationSite::Revision {
                    id: s.id,
                    own: s.own,
                },
                s.range,
            )
        } else {
            mf.op_calls.iter().find_map(|op| {
                let creates = op.operation == "create_table";
                if let Some(t) = &op.table_name {
                    let range = content_of(state, uri, t.range);
                    if pos_in(pos, range) {
                        return Some((
                            MigrationSite::Table {
                                name: t.name.clone(),
                                creates,
                            },
                            range,
                        ));
                    }
                }
                op_column_mentions(op)
                    .map(|(name, r)| (name, content_of(state, uri, r)))
                    .find(|(_, r)| pos_in(pos, *r))
                    .map(|(name, r)| {
                        (
                            MigrationSite::Column {
                                table: op.table_name.as_ref().map(|t| t.name.clone()),
                                name: name.to_string(),
                                creates,
                            },
                            r,
                        )
                    })
            })?
        }
    };

    let md = match site {
        MigrationSite::Revision { id, own } => {
            // A dangling pointer renders no card (P4); the own literal is its own definition.
            let target = if own {
                uri.clone()
            } else {
                state.revision_index.get(&id).map(|u| u.clone())?
            };
            revision_card(&target, state)?
        }
        MigrationSite::Table { name, creates } => with_table_model(state, &name, |_, m| {
            format!(
                "Table `{name}` → model `{}`\n\n{}",
                m.name,
                model_card(m, state)
            )
        })
        .unwrap_or_else(|| unmapped_table_text(&name, creates)),
        MigrationSite::Column {
            table,
            name,
            creates,
        } => {
            let table = table?;
            with_table_model(state, &table, |mu, m| {
                match m.column(&name).or_else(|| m.column_by_db_name(&name)) {
                    Some(col) => column_card(mu, m, Owner::Model, &col.name, state),
                    None => format!(
                        "No column `{name}` on model `{}` (it may be new, dropped, or renamed).",
                        m.name
                    ),
                }
            })
            .unwrap_or_else(|| unmapped_table_text(&table, creates))
        }
    };
    Some(hover_response(md, range))
}

// ── String-kwarg mentions (F21) ───────────────────────────────────────────────

/// REQ-SEK-05: `secondary="t"` renders the owning model's card, else a Core-table card.
fn secondary_card(table: &str, state: &WorkspaceState) -> Option<String> {
    if let Some(md) = with_table_model(state, table, |_, m| model_card(m, state)) {
        return Some(md);
    }
    state.file_facts.iter().find_map(|e| {
        let t = e.value().core_tables.iter().find(|t| t.name == table)?;
        let cols: Vec<&str> = t.columns.iter().map(|c| c.name.as_str()).collect();
        Some(format!(
            "Core table {} — columns: {} ({})",
            t.name,
            cols.join(", "),
            file_label(e.key())
        ))
    })
}

/// REQ-SEK-05: card for the `Model` / `Model.attr` mention under the caret in `rel`'s string
/// kwargs. A head that is not a model at request time renders nothing.
fn string_kwarg_hover(rel: &Relationship, pos: Position, state: &WorkspaceState) -> Option<Hover> {
    for sk in &rel.string_kwargs {
        if sk.kwarg == "secondary" {
            if pos_in(pos, sk.content_range) {
                if let Some(md) = secondary_card(&sk.text, state) {
                    return Some(hover_response(md, sk.content_range));
                }
            }
            continue;
        }
        for m in &sk.mentions {
            if pos_in(pos, m.model_range) {
                if let Some(md) = with_model(state, &m.model, |_, model| model_card(model, state)) {
                    return Some(hover_response(md, m.model_range));
                }
            }
            if let (Some(attr), Some(attr_range)) = (&m.attr, m.attr_range) {
                if pos_in(pos, attr_range) {
                    let md = with_model(state, &m.model, |mu, model| {
                        if model.column(attr).is_some() {
                            column_card(mu, model, Owner::Model, attr, state)
                        } else if model.relationship(attr).is_some() {
                            relationship_card(mu, model, Owner::Model, attr, state)
                        } else {
                            format!("No column `{attr}` on model `{}`.", model.name)
                        }
                    });
                    if let Some(md) = md {
                        return Some(hover_response(md, attr_range));
                    }
                }
            }
        }
    }
    None
}

// ── Mixin / abstract-base attributes ──────────────────────────────────────────

/// Card for a column / relationship name declared in a mixin or abstract base of `uri`
/// (`file_mixins`): the attribute card without a table, and how many models inherit it.
fn mixin_attribute_hover(uri: &Uri, pos: Position, state: &WorkspaceState) -> Option<Hover> {
    // Clone the hit out of the guard: the card walks `file_models` / `file_mixins` again.
    let (mixin, attr, column, range) = {
        let mixins = state.file_mixins.get(uri)?;
        mixins.iter().find_map(|m| {
            // Own attributes only: `attributes` also holds those of same-file ancestors.
            let on =
                |r: crate::model::types::Range| range_within(r, m.full_range) && pos_in(pos, r);
            let hit = m
                .attributes
                .columns
                .values()
                .find(|c| on(c.name_range))
                .map(|c| (c.name.clone(), true, c.name_range))
                .or_else(|| {
                    m.attributes
                        .relationships
                        .values()
                        .find(|r| on(r.name_range))
                        .map(|r| (r.name.clone(), false, r.name_range))
                });
            hit.map(|(attr, column, range)| (m.clone(), attr, column, range))
        })?
    };
    let users = mixin_users(uri, mixin.full_range, &attr, range, column, state);
    let owner = Model {
        name: mixin.name,
        table_name: None,
        bases: mixin.bases,
        columns: mixin.attributes.columns,
        relationships: mixin.attributes.relationships,
        inherited: Default::default(),
        table_args: Vec::new(),
        duplicate_columns: Vec::new(),
        docstring: None,
        name_range: mixin.name_range,
        full_range: mixin.full_range,
        schema: None,
        declarative_root: None,
        has_repr: mixin.has_repr,
        methods: Vec::new(),
        association_proxies: Vec::new(),
    };
    let owner_kind = Owner::Mixin { users };
    let md = if column {
        column_card(uri, &owner, owner_kind, &attr, state)
    } else {
        relationship_card(uri, &owner, owner_kind, &attr, state)
    };
    Some(hover_response(md, range))
}

/// Return a hover card for the construct at `pos`, or `None` (REQ-HOV-09).
///
/// Cards are built while a `file_models` read guard is held; the builders only take further read
/// locks (shared, never blocked by a waiting writer in dashmap), and nothing here writes.
pub fn provide_hover(uri: &Uri, pos: Position, state: &WorkspaceState) -> Option<Hover> {
    // ── Alembic dispatch: revision ids and `op.*` strings (REQ-HOV-11/12) ───
    if let Some(hover) = migration_hover(uri, pos, state) {
        return Some(hover);
    }

    // ── Model-file dispatch: sub-ranges take precedence over model name ─────
    if let Some(models) = state.file_models.get(uri) {
        for model in models.iter() {
            // ── REQ-HOV-01 specificity: test innermost ranges first ───────────────

            // 1. Test relationship sub-ranges (back_populates, cascade) — most specific
            for rel in model.relationships.values() {
                if let (Some(bp), Some(bp_range)) = (&rel.back_populates, &rel.back_populates_range)
                {
                    if pos_in(pos, *bp_range) {
                        let md = back_populates_card(&rel.target_model, bp, state);
                        return Some(hover_response(md, *bp_range));
                    }
                }
                if let (Some(cas), Some(cas_range)) = (&rel.cascade, &rel.cascade_range) {
                    if pos_in(pos, *cas_range) {
                        return Some(hover_response(cascade_card(cas), *cas_range));
                    }
                }
                // REQ-HOV-13: `Model.col` mentions and `secondary` in string kwargs.
                if let Some(hover) = string_kwarg_hover(rel, pos, state) {
                    return Some(hover);
                }
            }

            // 2. Test FK-string ranges inside columns (more specific than column name).
            // Attribute-form FKs (`ForeignKey(User.id)`) are left to the identifier
            // dispatch below, which shows the model / column card for the word under the cursor.
            for col in model.columns.values() {
                if let Some(ref fk) = col.foreign_key {
                    if pos_in(pos, fk.range) {
                        if !state.table_index.contains_key(&fk.table)
                            && state.model_index.contains_key(&fk.table)
                        {
                            continue;
                        }
                        return Some(fk_hover(fk, pos, state));
                    }
                }
            }

            // 3. Test column name ranges. An attribute merged in from a same-file base is left
            //    to the class declaring it (a model below, or the mixin dispatch).
            for (col_name, col) in &model.columns {
                if pos_in(pos, col.name_range) && range_within(col.name_range, model.full_range) {
                    let md = column_card(uri, model, Owner::Model, col_name, state);
                    if md.is_empty() {
                        continue;
                    }
                    return Some(hover_response(md, col.name_range));
                }
            }

            // 4. Test relationship name ranges
            for (rel_name, rel) in &model.relationships {
                if pos_in(pos, rel.name_range) && range_within(rel.name_range, model.full_range) {
                    let md = relationship_card(uri, model, Owner::Model, rel_name, state);
                    if md.is_empty() {
                        continue;
                    }
                    return Some(hover_response(md, rel.name_range));
                }
            }

            // 5. Test model name range (least specific)
            if pos_in(pos, model.name_range) {
                return Some(hover_response(model_card(model, state), model.name_range));
            }
        }
    }

    // ── Mixin / abstract-base attribute names: their own card ────────────────
    if let Some(hover) = mixin_attribute_hover(uri, pos, state) {
        return Some(hover);
    }

    // ── Fallback: identifier at cursor → model / attribute card ──────────────
    // Fires in any indexed file (model files, routers, services, tests), but only on an
    // identifier in code or a whole-string forward reference — never on words inside
    // comments or other strings. `Model.attr` shows the column/relationship card.
    // Otherwise return None so the companion Python LSP can provide type hover (P5).
    let source = state.file_sources.get(uri)?;
    let (ident, ident_range) = word_at(&source, pos)?;
    let line_start = line_start_offset(&source, pos.line)?;
    let word_offset = line_start + ident_range.start_col as usize;
    if !identifier_may_name_model(&source, &ident, word_offset) {
        return None;
    }

    // `Owner.attr`: owner must be a model with that attribute.
    let line = source.lines().nth(pos.line as usize)?;
    let before = &line[..ident_range.start_col as usize];
    if let Some(owner_prefix) = before.strip_suffix('.') {
        let owner_start = owner_prefix
            .char_indices()
            .rev()
            .find(|&(_, c)| !c.is_alphanumeric() && c != '_')
            .map(|(i, c)| i + c.len_utf8())
            .unwrap_or(0);
        let owner = &owner_prefix[owner_start..];
        if !owner.is_empty() {
            let card = with_model(state, owner, |mu, owner_model| {
                if owner_model.column(&ident).is_some() {
                    column_card(mu, owner_model, Owner::Model, &ident, state)
                } else {
                    relationship_card(mu, owner_model, Owner::Model, &ident, state)
                }
            });
            if let Some(md) = card {
                if md.is_empty() {
                    return None;
                }
                return Some(hover_response(md, ident_range));
            }
        }
    }

    let md = with_model(state, &ident, |_, model| model_card(model, state))?;
    Some(hover_response(md, ident_range))
}

// ── Unit tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::types::{Column, ColumnArgs, ForeignKeyRef, MappedType, Range, Relationship};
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

    fn simple_model(name: &str, table: &str, col_name: &str) -> Model {
        let col = Column {
            table_key: None,
            name: col_name.to_string(),
            key: None,
            mapped_type: MappedType::Int,
            args: ColumnArgs::default(),
            foreign_key: None,
            doc: None,
            name_range: rng(5, 4, 5, 6),
            full_range: rng(5, 4, 5, 40),
            sql_type: None,
            comment: None,
            annotated: false,
            origin: None,
        };
        Model {
            name: name.to_string(),
            table_name: Some(table.to_string()),
            bases: vec![],
            inherited: Default::default(),
            columns: HashMap::from([(col_name.to_string(), col)]),
            relationships: HashMap::new(),
            table_args: vec![],
            duplicate_columns: vec![],
            docstring: None,
            name_range: rng(0, 6, 0, 10),
            full_range: rng(0, 0, 20, 0),
            schema: None,
            declarative_root: None,
            has_repr: false,
            methods: Vec::new(),
            association_proxies: Vec::new(),
        }
    }

    // ── REQ-HOV-01: null outside SA constructs ────────────────────────────────

    #[test]
    fn req_hov_01_no_model_returns_none() {
        let state = WorkspaceState::new();
        let u = uri("file:///plain.py");
        assert!(provide_hover(&u, pos(5, 4), &state).is_none());
    }

    #[test]
    fn req_hov_09_non_sa_position_returns_none() {
        let state = WorkspaceState::new();
        let u = uri("file:///model.py");
        let model = simple_model("User", "users", "id");
        state.update_file(&u, vec![model]);
        // Position not matching any column/rel/model range
        assert!(provide_hover(&u, pos(99, 0), &state).is_none());
    }

    // ── REQ-HOV-02: column card renders facts ─────────────────────────────────

    #[test]
    fn req_hov_02_column_card_basic_facts() {
        let state = WorkspaceState::new();
        let u = uri("file:///model.py");
        let mut model = simple_model("User", "users", "email");
        // Make the column unique
        model.columns.get_mut("email").unwrap().args.unique = true;
        model.columns.get_mut("email").unwrap().mapped_type = MappedType::Str;
        state.update_file(&u, vec![model]);

        let hover = provide_hover(&u, pos(5, 4), &state).unwrap();
        let md = match hover.contents {
            HoverContents::Markup(mc) => mc.value,
            _ => panic!("expected markup"),
        };
        assert!(md.contains("User.email"), "{md}");
        assert!(md.contains("users"), "{md}");
        assert!(md.contains("unique"), "{md}");
    }

    // ── REQ-HOV-02: aliased column shows DB name ──────────────────────────────

    #[test]
    fn req_hov_02_aliased_column_shows_db_name() {
        let state = WorkspaceState::new();
        let u = uri("file:///model.py");
        let mut model = simple_model("User", "users", "name");
        let col = model.columns.get_mut("name").unwrap();
        col.key = Some("full_name".to_string());
        state.update_file(&u, vec![model]);

        let hover = provide_hover(&u, pos(5, 4), &state).unwrap();
        let md = match hover.contents {
            HoverContents::Markup(mc) => mc.value,
            _ => panic!(),
        };
        assert!(md.contains("full_name"), "{md}");
        assert!(md.contains("aliased"), "{md}");
    }

    // ── REQ-HOV-04: FK string card ────────────────────────────────────────────

    #[test]
    fn req_hov_04_fk_string_card_resolved() {
        let state = WorkspaceState::new();
        let user_u = uri("file:///user.py");
        let user_model = simple_model("User", "users", "id");
        state.update_file(&user_u, vec![user_model]);

        let u = uri("file:///post.py");
        let fk_range = rng(3, 30, 3, 42); // range of the "users.id" string
        let fk = ForeignKeyRef {
            table: "users".to_string(),
            column: "id".to_string(),
            raw_text: "users.id".to_string(),
            range: fk_range,
            halves: None,
            attribute: false,
        };
        let col = Column {
            table_key: None,
            name: "author_id".to_string(),
            key: None,
            mapped_type: MappedType::Int,
            args: ColumnArgs::default(),
            foreign_key: Some(fk),
            doc: None,
            name_range: rng(3, 4, 3, 13),
            full_range: rng(3, 0, 3, 50),
            sql_type: None,
            comment: None,
            annotated: false,
            origin: None,
        };
        let model = Model {
            name: "Post".to_string(),
            table_name: Some("posts".to_string()),
            bases: vec![],
            inherited: Default::default(),
            columns: HashMap::from([("author_id".to_string(), col)]),
            relationships: HashMap::new(),
            table_args: vec![],
            duplicate_columns: vec![],
            docstring: None,
            name_range: rng(0, 6, 0, 10),
            full_range: rng(0, 0, 20, 0),
            schema: None,
            declarative_root: None,
            has_repr: false,
            methods: Vec::new(),
            association_proxies: Vec::new(),
        };
        state.update_file(&u, vec![model]);

        // Position inside the FK string range
        let hover = provide_hover(&u, pos(3, 35), &state).unwrap();
        let md = match hover.contents {
            HoverContents::Markup(mc) => mc.value,
            _ => panic!(),
        };
        assert!(md.contains("users"), "{md}");
        assert!(md.contains("id"), "{md}");
        assert!(md.contains("User"), "{md}");
    }

    #[test]
    fn req_hov_04_fk_string_unresolved() {
        let state = WorkspaceState::new();
        let u = uri("file:///post.py");
        let fk_range = rng(3, 30, 3, 45);
        let fk = ForeignKeyRef {
            table: "missing_table".to_string(),
            column: "id".to_string(),
            raw_text: "missing_table.id".to_string(),
            range: fk_range,
            halves: None,
            attribute: false,
        };
        let col = Column {
            table_key: None,
            name: "ref_id".to_string(),
            key: None,
            mapped_type: MappedType::Int,
            args: ColumnArgs::default(),
            foreign_key: Some(fk),
            doc: None,
            name_range: rng(3, 4, 3, 10),
            full_range: rng(3, 0, 3, 50),
            sql_type: None,
            comment: None,
            annotated: false,
            origin: None,
        };
        let model = Model {
            name: "Post".to_string(),
            table_name: Some("posts".to_string()),
            bases: vec![],
            inherited: Default::default(),
            columns: HashMap::from([("ref_id".to_string(), col)]),
            relationships: HashMap::new(),
            table_args: vec![],
            duplicate_columns: vec![],
            docstring: None,
            name_range: rng(0, 6, 0, 10),
            full_range: rng(0, 0, 20, 0),
            schema: None,
            declarative_root: None,
            has_repr: false,
            methods: Vec::new(),
            association_proxies: Vec::new(),
        };
        state.update_file(&u, vec![model]);

        let hover = provide_hover(&u, pos(3, 35), &state).unwrap();
        let md = match hover.contents {
            HoverContents::Markup(mc) => mc.value,
            _ => panic!(),
        };
        assert!(md.contains("not in workspace"), "{md}");
    }

    // ── REQ-HOV-05: relationship card ─────────────────────────────────────────

    #[test]
    fn req_hov_05_relationship_card() {
        let state = WorkspaceState::new();
        let u = uri("file:///post.py");
        let mut model = simple_model("Post", "posts", "id");
        let rel = Relationship {
            name: "author".to_string(),
            target_model: "User".to_string(),
            explicit_target: None,
            annotation_target: None,
            back_populates: Some("posts".to_string()),
            lazy: Some("select".to_string()),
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
            back_populates_range: None,
            cascade_range: None,
            primaryjoin: None,
            secondaryjoin: None,
            order_by: None,
            origin: None,
            string_kwargs: Vec::new(),
        };
        model.relationships.insert("author".to_string(), rel);
        state.update_file(&u, vec![model]);

        // Register User in the index
        let user_u = uri("file:///user.py");
        let user_model = simple_model("User", "users", "id");
        state.update_file(&user_u, vec![user_model]);

        let hover = provide_hover(&u, pos(6, 5), &state).unwrap();
        let md = match hover.contents {
            HoverContents::Markup(mc) => mc.value,
            _ => panic!(),
        };
        assert!(md.contains("relationship"), "{md}");
        assert!(md.contains("User"), "{md}");
        assert!(md.contains("select"), "{md}");
        assert!(md.contains("back_populates"), "{md}");
    }

    // ── REQ-HOV-06: cascade card ──────────────────────────────────────────────

    #[test]
    fn req_hov_06_cascade_card_known_tokens() {
        let md = cascade_card("all, delete-orphan");
        assert!(md.contains("all"), "{md}");
        assert!(md.contains("delete-orphan"), "{md}");
        assert!(!md.contains("unknown"), "{md}");
    }

    #[test]
    fn req_hov_06_cascade_card_unknown_token() {
        let md = cascade_card("delete-orphen");
        assert!(md.contains("unknown cascade token"), "{md}");
    }

    // ── REQ-HOV-07: back_populates card ──────────────────────────────────────

    #[test]
    fn req_hov_07_back_populates_card() {
        let state = WorkspaceState::new();
        let u = uri("file:///post.py");
        let user_u = uri("file:///user.py");
        let mut user_model = simple_model("User", "users", "id");
        let rel = Relationship {
            name: "posts".to_string(),
            target_model: "Post".to_string(),
            explicit_target: None,
            annotation_target: None,
            back_populates: Some("author".to_string()),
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
        user_model.relationships.insert("posts".to_string(), rel);
        state.update_file(&user_u, vec![user_model]);

        // back_populates_range on Post.author
        let bp_range = rng(6, 25, 6, 30);
        let mut post_model = simple_model("Post", "posts", "id");
        let rel2 = Relationship {
            name: "author".to_string(),
            target_model: "User".to_string(),
            explicit_target: None,
            annotation_target: None,
            back_populates: Some("posts".to_string()),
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
        post_model.relationships.insert("author".to_string(), rel2);
        state.update_file(&u, vec![post_model]);

        let hover = provide_hover(&u, pos(6, 27), &state).unwrap();
        let md = match hover.contents {
            HoverContents::Markup(mc) => mc.value,
            _ => panic!(),
        };
        assert!(md.contains("back_populates"), "{md}");
        assert!(md.contains("User"), "{md}");
        assert!(md.contains("posts"), "{md}");
    }

    #[test]
    fn req_hov_07_back_populates_missing_counterpart() {
        let state = WorkspaceState::new();
        let u = uri("file:///post.py");
        // User exists but has no "posts" rel
        let user_u = uri("file:///user.py");
        let user_model = simple_model("User", "users", "id");
        state.update_file(&user_u, vec![user_model]);

        let bp_range = rng(6, 25, 6, 35);
        let mut post_model = simple_model("Post", "posts", "id");
        let rel = Relationship {
            name: "author".to_string(),
            target_model: "User".to_string(),
            explicit_target: None,
            annotation_target: None,
            back_populates: Some("posts".to_string()),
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
        post_model.relationships.insert("author".to_string(), rel);
        state.update_file(&u, vec![post_model]);

        let hover = provide_hover(&u, pos(6, 27), &state).unwrap();
        let md = match hover.contents {
            HoverContents::Markup(mc) => mc.value,
            _ => panic!(),
        };
        assert!(md.contains("not found"), "{md}");
    }

    // ── REQ-HOV-10: model card ────────────────────────────────────────────────

    #[test]
    fn req_hov_10_model_card_shows_table() {
        let state = WorkspaceState::new();
        let u = uri("file:///model.py");
        let model = simple_model("User", "users", "id");
        state.update_file(&u, vec![model]);

        let hover = provide_hover(&u, pos(0, 7), &state).unwrap();
        let md = match hover.contents {
            HoverContents::Markup(mc) => mc.value,
            _ => panic!(),
        };
        assert!(md.contains("class User"), "{md}");
        assert!(md.contains("users"), "{md}");
        assert!(md.contains("model"), "{md}");
    }

    #[test]
    fn req_hov_10_model_card_no_tablename() {
        let state = WorkspaceState::new();
        let u = uri("file:///model.py");
        let mut model = simple_model("UserBase", "users", "id");
        model.table_name = None;
        state.update_file(&u, vec![model]);

        let hover = provide_hover(&u, pos(0, 7), &state).unwrap();
        let md = match hover.contents {
            HoverContents::Markup(mc) => mc.value,
            _ => panic!(),
        };
        assert!(md.contains("no __tablename__"), "{md}");
    }

    // ── REQ-HOV-01 specificity: FK string range takes precedence over column name ─

    #[test]
    fn req_hov_01_fk_string_more_specific_than_col_name() {
        let state = WorkspaceState::new();
        let u = uri("file:///post.py");
        // FK range is nested inside column full_range, but FK range != name_range
        let fk_range = rng(3, 30, 3, 45);
        let fk = ForeignKeyRef {
            table: "users".to_string(),
            column: "id".to_string(),
            raw_text: "users.id".to_string(),
            range: fk_range,
            halves: None,
            attribute: false,
        };
        let col = Column {
            table_key: None,
            name: "author_id".to_string(),
            key: None,
            mapped_type: MappedType::Int,
            args: ColumnArgs::default(),
            foreign_key: Some(fk),
            doc: None,
            name_range: rng(3, 4, 3, 13),
            full_range: rng(3, 0, 3, 60),
            sql_type: None,
            comment: None,
            annotated: false,
            origin: None,
        };
        let model = Model {
            name: "Post".to_string(),
            table_name: Some("posts".to_string()),
            bases: vec![],
            inherited: Default::default(),
            columns: HashMap::from([("author_id".to_string(), col)]),
            relationships: HashMap::new(),
            table_args: vec![],
            duplicate_columns: vec![],
            docstring: None,
            name_range: rng(0, 6, 0, 10),
            full_range: rng(0, 0, 20, 0),
            schema: None,
            declarative_root: None,
            has_repr: false,
            methods: Vec::new(),
            association_proxies: Vec::new(),
        };
        state.update_file(&u, vec![model]);

        // Hover on FK string range → FK string card (not column card)
        let hover = provide_hover(&u, pos(3, 35), &state).unwrap();
        let md = match hover.contents {
            HoverContents::Markup(mc) => mc.value,
            _ => panic!(),
        };
        assert!(md.contains("ForeignKey"), "{md}");
        assert!(!md.contains("(column"), "{md}");
    }

    // ── Two models in same file: dispatch returns the correct card ─────────────

    fn model_with_name_at(model_name: &str, table: &str, name_line: u32) -> Model {
        let col = Column {
            table_key: None,
            name: "id".to_string(),
            key: None,
            mapped_type: MappedType::Int,
            args: ColumnArgs::default(),
            foreign_key: None,
            doc: None,
            name_range: rng(name_line + 2, 4, name_line + 2, 6),
            full_range: rng(name_line + 2, 4, name_line + 2, 40),
            sql_type: None,
            comment: None,
            annotated: false,
            origin: None,
        };
        Model {
            name: model_name.to_string(),
            table_name: Some(table.to_string()),
            bases: vec![],
            inherited: Default::default(),
            columns: HashMap::from([("id".to_string(), col)]),
            relationships: HashMap::new(),
            table_args: vec![],
            duplicate_columns: vec![],
            docstring: None,
            name_range: rng(name_line, 6, name_line, 6 + model_name.len() as u32),
            full_range: rng(name_line, 0, name_line + 8, 0),
            schema: None,
            declarative_root: None,
            has_repr: false,
            methods: Vec::new(),
            association_proxies: Vec::new(),
        }
    }

    #[test]
    fn req_hov_01_02_two_models_same_file_dispatch_returns_correct_card() {
        let state = WorkspaceState::new();
        let u = uri("file:///models.py");
        // Profile at line 0, User at line 10 — non-overlapping ranges
        let profile = model_with_name_at("Profile", "profiles", 0);
        let user = model_with_name_at("User", "users", 10);
        state.update_file(&u, vec![profile, user]);

        // Hover on Profile class name (line 0, col 7)
        let hover_a = provide_hover(&u, pos(0, 7), &state).unwrap();
        let md_a = match hover_a.contents {
            HoverContents::Markup(mc) => mc.value,
            _ => panic!("expected markup"),
        };
        assert!(
            md_a.contains("Profile"),
            "expected Profile card, got: {md_a}"
        );
        assert!(
            !md_a.contains("class User"),
            "Profile hover must not mention User class: {md_a}"
        );

        // Hover on User class name (line 10, col 7)
        let hover_b = provide_hover(&u, pos(10, 7), &state).unwrap();
        let md_b = match hover_b.contents {
            HoverContents::Markup(mc) => mc.value,
            _ => panic!("expected markup"),
        };
        assert!(md_b.contains("User"), "expected User card, got: {md_b}");
        assert!(
            !md_b.contains("class Profile"),
            "User hover must not mention Profile class: {md_b}"
        );

        // Between the two class names → None
        assert!(provide_hover(&u, pos(5, 0), &state).is_none());
    }

    // ── Identifier fallback: works in non-model files too ───────────────────

    #[test]
    fn req_hov_10_03_model_name_in_router_file_returns_card() {
        // Router files have no SA models of their own, but hovering on a known
        // model name should still return the model card via the global index.
        let state = WorkspaceState::new();

        let model_uri = uri("file:///models.py");
        let user = simple_model("User", "users", "id");
        state.update_file(&model_uri, vec![user]);

        let router_uri = uri("file:///router.py");
        let router_src = "from models import User\n\ndef get_user() -> User:\n    pass\n";
        state
            .file_sources
            .insert(router_uri.clone(), router_src.to_string());

        // "User" at line 2, col 18 ("def get_user() -> User:")
        let hover = provide_hover(&router_uri, pos(2, 18), &state).unwrap();
        let md = match hover.contents {
            HoverContents::Markup(mc) => mc.value,
            _ => panic!("expected markup"),
        };
        assert!(md.contains("User"), "expected User model card, got: {md}");
        assert!(
            md.contains("users"),
            "expected table name in card, got: {md}"
        );
    }

    #[test]
    fn req_hov_10_04_model_name_in_model_file_returns_card() {
        // Fallback fires in SA model files for references to other models.
        let state = WorkspaceState::new();

        let user_uri = uri("file:///user.py");
        let user = simple_model("User", "users", "id");
        state.update_file(&user_uri, vec![user]);

        let post_uri = uri("file:///post.py");
        let post = simple_model("Post", "posts", "id");
        state.update_file(&post_uri, vec![post]);
        let post_src =
            "from sqlalchemy.orm import Mapped\nclass Post(Base):\n    author: Mapped[User]\n";
        state
            .file_sources
            .insert(post_uri.clone(), post_src.to_string());

        // "User" at col 19 in line 2 ("    author: Mapped[User]")
        let hover = provide_hover(&post_uri, pos(2, 19), &state).unwrap();
        let md = match hover.contents {
            HoverContents::Markup(mc) => mc.value,
            _ => panic!("expected markup"),
        };
        assert!(md.contains("User"), "expected User model card, got: {md}");
        assert!(
            md.contains("users"),
            "expected table name in card, got: {md}"
        );
    }

    #[test]
    fn req_hov_09_02_non_model_identifier_in_router_file_returns_none() {
        let state = WorkspaceState::new();
        let router_uri = uri("file:///router.py");
        let router_src = "def handle(request):\n    pass\n";
        state
            .file_sources
            .insert(router_uri.clone(), router_src.to_string());
        assert!(provide_hover(&router_uri, pos(0, 4), &state).is_none());
    }

    #[test]
    fn req_hov_01_04_word_at_does_not_panic_mid_multibyte_char() {
        // "х" (Cyrillic) occupies bytes 2..4; character=3 lands inside it.
        let src = "x х y";
        let _ = word_at(src, pos(0, 3));
    }

    #[test]
    fn req_hov_01_05_word_at_after_multibyte_separator() {
        // `€` is three bytes (4..7); the word after it starts at byte 7, not inside `€`.
        let (word, _) = word_at("x = €abc", pos(0, 8)).expect("word after separator");
        assert_eq!(word, "abc");
    }

    // ── 95p.6 / 95p.7 / 95p.10 regression tests ──────────────────────────────

    fn mk_rel(name: &str, target: &str, line: u32) -> Relationship {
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
            is_list: true,
            backref: None,
            remote_side: false,
            has_foreign_keys: false,
            string_fk_refs: vec![],
            viewonly: None,
            name_range: rng(line, 4, line, 10),
            full_range: rng(line, 0, line, 50),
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

    fn mk_col(name: &str, line: u32) -> Column {
        Column {
            table_key: None,
            name: name.to_string(),
            key: None,
            mapped_type: MappedType::Int,
            args: ColumnArgs::default(),
            foreign_key: None,
            doc: None,
            name_range: rng(line, 4, line, 4 + name.len() as u32),
            full_range: rng(line, 4, line, 40),
            sql_type: None,
            comment: None,
            annotated: false,
            origin: None,
        }
    }

    fn hover_md(h: Hover) -> String {
        match h.contents {
            HoverContents::Markup(mc) => mc.value,
            _ => panic!("expected markup"),
        }
    }

    #[test]
    fn req_hov_01_03_attribute_fk_hover_shows_column_card() {
        let state = WorkspaceState::new();
        state.update_file(
            &uri("file:///user.py"),
            vec![simple_model("User", "users", "id")],
        );
        let post_uri = uri("file:///post.py");
        let mut post = simple_model("Post", "posts", "author_id");
        post.columns.get_mut("author_id").unwrap().foreign_key = Some(ForeignKeyRef {
            table: "User".to_string(),
            column: "id".to_string(),
            raw_text: "User.id".to_string(),
            range: rng(0, 15, 0, 22),
            halves: None,
            attribute: true,
        });
        state.update_file(&post_uri, vec![post]);
        state
            .file_sources
            .insert(post_uri.clone(), "x = ForeignKey(User.id)\n".to_string());
        let md = hover_md(provide_hover(&post_uri, pos(0, 21), &state).unwrap());
        assert!(md.starts_with("**User.id**"), "{md}");
        let md = hover_md(provide_hover(&post_uri, pos(0, 16), &state).unwrap());
        assert!(md.contains("(model)"), "{md}");
    }

    #[test]
    fn req_hov_02_03_attribute_expr_in_order_by_shows_column_card() {
        let state = WorkspaceState::new();
        let mut user = simple_model("User", "users", "id");
        user.inherited
            .columns
            .insert("created_at".into(), mk_col("created_at", 1));
        state.update_file(&uri("file:///user.py"), vec![user]);
        let u = uri("file:///other.py");
        state.file_sources.insert(
            u.clone(),
            "posts = relationship(order_by=User.created_at)\n".to_string(),
        );
        let md = hover_md(provide_hover(&u, pos(0, 38), &state).unwrap());
        assert!(md.starts_with("**User.created_at**"), "{md}");
    }

    #[test]
    fn req_hov_04_03_fk_target_resolved_attribute_not_flagged() {
        let state = WorkspaceState::new();
        state.update_file(
            &uri("file:///user.py"),
            vec![simple_model("User", "users", "id")],
        );
        let mut post = simple_model("Post", "posts", "author_id");
        post.columns.get_mut("author_id").unwrap().foreign_key = Some(ForeignKeyRef {
            table: "User".to_string(),
            column: "id".to_string(),
            raw_text: "User.id".to_string(),
            range: rng(0, 15, 0, 22),
            halves: None,
            attribute: true,
        });
        let u = uri("file:///post.py");
        let md = column_card(&u, &post, Owner::Model, "author_id", &state);
        assert!(!md.contains("not in workspace"), "{md}");
        assert!(md.contains("User.id"), "{md}");
    }

    #[test]
    fn req_hov_09_03_word_in_comment_or_string_does_not_hover() {
        let state = WorkspaceState::new();
        state.update_file(
            &uri("file:///user.py"),
            vec![simple_model("User", "users", "id")],
        );
        let u = uri("file:///svc.py");
        state.file_sources.insert(
            u.clone(),
            "# User is great\nmsg = \"hello User\"\nx: Mapped[\"User\"] = 1\n".to_string(),
        );
        assert!(provide_hover(&u, pos(0, 3), &state).is_none());
        assert!(provide_hover(&u, pos(1, 14), &state).is_none());
        // whole-string forward reference still resolves
        assert!(provide_hover(&u, pos(2, 13), &state).is_some());
    }

    #[test]
    fn req_hov_10_05_model_card_bases_order_cap_and_inherited() {
        let mut model = simple_model("User", "users", "c0");
        model.bases = vec!["Subject".into()];
        model.columns.clear();
        for (i, n) in ["h", "g", "f", "e", "d", "c", "b"].iter().enumerate() {
            model.columns.insert((*n).into(), mk_col(n, 10 + i as u32));
        }
        let mut pk = mk_col("id", 1);
        pk.args.primary_key = true;
        model.inherited.columns.insert("id".into(), pk);
        let state = WorkspaceState::new();
        let md = model_card(&model, &state);
        assert!(md.contains("class User(Subject)"), "{md}");
        assert!(md.contains("8 "), "{md}");
        assert!(md.contains("pk id"), "{md}");
        assert!(md.contains("id, h, g, f, e, d … +2 more"), "{md}");
    }

    #[test]
    fn req_hov_03_01_used_by_includes_self_reference_without_duplicates() {
        let mut node = simple_model("Node", "nodes", "id");
        node.columns.get_mut("id").unwrap().args.primary_key = true;
        for (n, line) in [("parent_id", 6), ("alt_id", 7)] {
            let mut c = mk_col(n, line);
            c.foreign_key = Some(ForeignKeyRef {
                table: "nodes".into(),
                column: "id".into(),
                raw_text: "nodes.id".into(),
                range: rng(line, 20, line, 30),
                halves: None,
                attribute: false,
            });
            node.columns.insert(n.into(), c);
        }
        let mut rel = mk_rel("children", "Node", 8);
        rel.back_populates = Some("parent".into());
        node.relationships.insert("children".into(), rel);
        let state = WorkspaceState::new();
        state.update_file(&uri("file:///node.py"), vec![node.clone()]);
        let md = column_card(&uri("file:///node.py"), &node, Owner::Model, "id", &state);
        assert!(md.contains("`nodes.parent_id` → `nodes.id`"), "{md}");
        assert!(md.contains("`nodes.alt_id` → `nodes.id`"), "{md}");
        assert_eq!(md.matches("rel `Node.children`").count(), 1, "{md}");
    }

    #[test]
    fn req_hov_02_04_column_card_rows_comment_server_default_uselist() {
        let state = WorkspaceState::new();
        let mut model = simple_model("User", "users", "email");
        {
            let c = model.columns.get_mut("email").unwrap();
            c.key = Some("email_addr".into());
            c.comment = Some("login address".into());
            c.args.server_default = Some("''".into());
        }
        let mut rel = mk_rel("profile", "Profile", 8);
        rel.uselist = Some(false);
        model.relationships.insert("profile".into(), rel);
        let u = uri("file:///m.py");
        let md = column_card(&u, &model, Owner::Model, "email", &state);
        assert!(md.contains("`email_addr` ← aliased"), "{md}");
        assert!(md.contains("| comment | login address |"), "{md}");
        assert!(md.contains("| server_default | `''` |"), "{md}");
        let md = relationship_card(&u, &model, Owner::Model, "profile", &state);
        assert!(md.contains("| uselist | `false` |"), "{md}");
    }

    #[test]
    fn req_hov_07_03_back_populates_counterpart_inherited_with_secondary() {
        let state = WorkspaceState::new();
        let mut tag = simple_model("Tag", "tags", "id");
        let mut rel = mk_rel("posts", "Post", 9);
        rel.secondary = Some("post_tags".into());
        tag.inherited.relationships.insert("posts".into(), rel);
        state.update_file(&uri("file:///tag.py"), vec![tag]);
        let md = back_populates_card("Tag", "posts", &state);
        assert!(md.contains("m2m via `post_tags`"), "{md}");
        assert!(md.contains("| secondary | `post_tags` |"), "{md}");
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

    fn md_of(h: &Hover) -> &str {
        match &h.contents {
            HoverContents::Markup(m) => &m.value,
            _ => panic!("markup expected"),
        }
    }

    /// Source text under the hover's range.
    fn hovered<'a>(src: &'a str, h: &Hover) -> &'a str {
        let r = h.range.expect("range");
        let line = src.lines().nth(r.start.line as usize).unwrap();
        &line[r.start.character as usize..r.end.character as usize]
    }

    fn mig(rev: &str, down: &str, extra: &str) -> String {
        format!("\"\"\"msg {rev}\"\"\"\nrevision = \"{rev}\"\ndown_revision = {down}\n{extra}")
    }

    #[test]
    fn req_arn_04_revision_card_roles_parents_children_dependents() {
        let state = WorkspaceState::new();
        let a_src = mig("0001", "None", "");
        let a = index_mig(&state, "file:///v/0001_init.py", &a_src);
        index_mig(&state, "file:///v/0002_b.py", &mig("0002", "\"0001\"", ""));
        index_mig(&state, "file:///v/0003_c.py", &mig("0003", "\"0001\"", ""));
        let m_src = mig("0004", "(\"0002\", \"0003\")", "depends_on = \"0001\"\n");
        let m = index_mig(&state, "file:///v/0004_merge.py", &m_src);

        // Own literal of a base that forks and has a dependent.
        let h = provide_hover(&a, at(&a_src, "\"0001\"", 1), &state).unwrap();
        assert_eq!(hovered(&a_src, &h), "0001");
        let md = md_of(&h);
        assert!(md.starts_with("**0001** — msg 0001\n"), "{md}");
        assert!(md.contains("| file | `v/0001_init.py` |"), "{md}");
        assert!(md.contains("| role | base · branch point |"), "{md}");
        assert!(!md.contains("| parents |"), "{md}");
        assert!(
            md.contains("| children | 2 children — `0002`, `0003` |"),
            "{md}"
        );
        assert!(md.contains("| dependents | 1 dependent |"), "{md}");

        // The merge head, from its own literal.
        let h = provide_hover(&m, at(&m_src, "\"0004\"", 1), &state).unwrap();
        let md = md_of(&h);
        assert!(md.contains("| role | head · merge |"), "{md}");
        assert!(md.contains("| parents | `0002`, `0003` |"), "{md}");
        assert!(md.contains("| children | 0 children |"), "{md}");
        assert!(!md.contains("dependents"), "{md}");
    }

    #[test]
    fn req_arn_04_pointer_member_shows_target_card_and_plain_link_role() {
        let state = WorkspaceState::new();
        index_mig(&state, "file:///v/0001_init.py", &mig("0001", "None", ""));
        index_mig(
            &state,
            "file:///v/0002_add_posts.py",
            &mig("0002", "\"0001\"", ""),
        );
        let m_src = mig("0004", "(\"0002\", \"zzzz\")", "");
        let m = index_mig(&state, "file:///v/0004_merge.py", &m_src);
        let h = provide_hover(&m, at(&m_src, "\"0002\"", 2), &state).unwrap();
        assert_eq!(hovered(&m_src, &h), "0002");
        let md = md_of(&h);
        // Message prefers the docstring; 0002 has a parent and a child: no role.
        assert!(md.starts_with("**0002** — msg 0002\n"), "{md}");
        assert!(md.contains("| role | — |"), "{md}");
        assert!(md.contains("| children | 1 child — `0004` |"), "{md}");
        // A dangling member renders nothing.
        assert!(provide_hover(&m, at(&m_src, "zzzz", 1), &state).is_none());
    }

    #[test]
    fn req_arn_04_message_falls_back_to_filename_slug_and_children_truncate() {
        let state = WorkspaceState::new();
        let root_src = "revision = \"0001\"\ndown_revision = None\n";
        let root = index_mig(&state, "file:///v/0001_add_users.py", root_src);
        for i in 1..=7 {
            let s = format!("revision = \"c{i}\"\ndown_revision = \"0001\"\n");
            index_mig(&state, &format!("file:///v/c{i}.py"), &s);
        }
        let h = provide_hover(&root, at(root_src, "\"0001\"", 1), &state).unwrap();
        let md = md_of(&h);
        assert!(md.starts_with("**0001** — add users\n"), "{md}");
        assert!(
            md.contains("| children | 7 children — `c1`, `c2`, `c3`, `c4`, `c5` +2 more |"),
            "{md}"
        );
        assert!(md.contains("| role | base · branch point |"), "{md}");
    }

    #[test]
    fn req_arn_04_non_migration_file_has_no_revision_card() {
        let state = WorkspaceState::new();
        index_mig(&state, "file:///v/0001_init.py", &mig("0001", "None", ""));
        let src = "x = \"0001\"\n";
        let u = index_py(&state, "file:///plain.py", src);
        assert!(provide_hover(&u, at(src, "0001", 1), &state).is_none());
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
    op.drop_column("posts", "gone")
    op.drop_column("postz", "x")
    op.create_table("new_table", sa.Column("c", sa.Integer()))


def downgrade():
    op.drop_column("posts", "full_name")
"#;

    fn ops_state() -> (WorkspaceState, Uri) {
        let state = WorkspaceState::new();
        index_py(&state, "file:///post.py", POST_SRC);
        let ops = index_mig(&state, "file:///v/m1.py", OPS);
        (state, ops)
    }

    #[test]
    fn req_arn_05_op_table_string_renders_model_card_or_unmapped_text() {
        let (state, ops) = ops_state();
        let h = provide_hover(&ops, at(OPS, "add_column(\"posts\"", 14), &state).unwrap();
        assert_eq!(hovered(OPS, &h), "posts");
        let md = md_of(&h);
        assert!(
            md.starts_with("Table `posts` → model `Post`\n\n**class Post(Base)** *(model)*"),
            "{md}"
        );
        let h = provide_hover(&ops, at(OPS, "\"postz\"", 2), &state).unwrap();
        assert_eq!(hovered(OPS, &h), "postz");
        assert_eq!(md_of(&h), "No indexed model maps table `postz`.");
        let h = provide_hover(&ops, at(OPS, "\"new_table\"", 2), &state).unwrap();
        assert_eq!(
            md_of(&h),
            "Creates table `new_table`; no indexed model maps it yet."
        );
    }

    #[test]
    fn req_arn_06_op_column_string_renders_column_card_or_explains() {
        let (state, ops) = ops_state();
        // Nested `Column("full_name")` matches by DB name → the attribute's card.
        let h = provide_hover(&ops, at(OPS, "sa.Column(\"full_name\"", 13), &state).unwrap();
        assert_eq!(hovered(OPS, &h), "full_name");
        assert!(
            md_of(&h).starts_with("**Post.full_name_attr**"),
            "{}",
            md_of(&h)
        );
        // Plain column argument, DB-name match.
        let h = provide_hover(
            &ops,
            at(OPS, "drop_column(\"posts\", \"full_name\"", 24),
            &state,
        )
        .unwrap();
        assert!(
            md_of(&h).starts_with("**Post.full_name_attr**"),
            "{}",
            md_of(&h)
        );
        // Table resolves, column does not.
        let h = provide_hover(&ops, at(OPS, "\"gone\"", 2), &state).unwrap();
        assert_eq!(hovered(OPS, &h), "gone");
        assert_eq!(
            md_of(&h),
            "No column `gone` on model `Post` (it may be new, dropped, or renamed)."
        );
        // Table does not resolve: the table text, plain and create_table variants.
        let h = provide_hover(&ops, at(OPS, "\"x\"", 1), &state).unwrap();
        assert_eq!(md_of(&h), "No indexed model maps table `postz`.");
        let h = provide_hover(&ops, at(OPS, "sa.Column(\"c\"", 11), &state).unwrap();
        assert_eq!(
            md_of(&h),
            "Creates table `new_table`; no indexed model maps it yet."
        );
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
    fn req_sek_05_mention_halves_render_model_and_column_cards() {
        let state = WorkspaceState::new();
        let u = index_py(&state, "file:///m.py", SEK_SRC);
        let h = provide_hover(&u, at(SEK_SRC, "Post.author_id", 1), &state).unwrap();
        assert_eq!(hovered(SEK_SRC, &h), "Post");
        assert!(
            md_of(&h).starts_with("**class Post(Base)** *(model)*"),
            "{}",
            md_of(&h)
        );
        let h = provide_hover(&u, at(SEK_SRC, "Post.author_id", 7), &state).unwrap();
        assert_eq!(hovered(SEK_SRC, &h), "author_id");
        assert!(md_of(&h).starts_with("**Post.author_id**"), "{}", md_of(&h));
    }

    #[test]
    fn req_sek_05_unresolved_attr_says_so_and_unknown_head_is_null() {
        let state = WorkspaceState::new();
        let u = index_py(&state, "file:///m.py", SEK_SRC);
        let h = provide_hover(&u, at(SEK_SRC, "Post.nope", 6), &state).unwrap();
        assert_eq!(hovered(SEK_SRC, &h), "nope");
        assert_eq!(md_of(&h), "No column `nope` on model `Post`.");
        assert!(provide_hover(&u, at(SEK_SRC, "Nope.x", 1), &state).is_none());
        assert!(provide_hover(&u, at(SEK_SRC, "Nope.x", 6), &state).is_none());
    }

    #[test]
    fn req_sek_05_secondary_renders_core_table_or_owning_model() {
        let state = WorkspaceState::new();
        let u = index_py(&state, "file:///m.py", SEK_SRC);
        let h = provide_hover(&u, at(SEK_SRC, "secondary=\"post_tags", 14), &state).unwrap();
        assert_eq!(hovered(SEK_SRC, &h), "post_tags");
        assert_eq!(md_of(&h), "Core table post_tags — columns: post_id (m.py)");
        assert!(provide_hover(&u, at(SEK_SRC, "nothing_here", 2), &state).is_none());

        let src = SEK_SRC.replace("secondary=\"post_tags\"", "secondary=\"posts\"");
        let u2 = index_py(&state, "file:///m2.py", &src);
        let h = provide_hover(&u2, at(&src, "secondary=\"posts", 14), &state).unwrap();
        assert!(
            md_of(&h).starts_with("**class Post(Base)** *(model)*"),
            "{}",
            md_of(&h)
        );
    }

    const SA_PREFIXED: &str = "import sqlalchemy as sa\nfrom sqlalchemy.orm import DeclarativeBase, Mapped\n\nclass Base(DeclarativeBase):\n    pass\n\nclass User(Base):\n    __tablename__ = \"users\"\n    id: Mapped[int] = sa.Column(sa.Integer, primary_key=True)\n    name: Mapped[str] = sa.Column(\"full_name\", sa.String(120), unique=True)\n    __table_args__ = (sa.Index(\"ix_users_full_name\", \"full_name\"),)\n";

    #[test]
    fn req_hov_02_sa_prefixed_column_shows_sql_type_and_index_by_db_name() {
        let state = WorkspaceState::new();
        let u = index_py(&state, "file:///m.py", SA_PREFIXED);
        let h = provide_hover(&u, at(SA_PREFIXED, "name: Mapped", 1), &state).unwrap();
        assert_eq!(hovered(SA_PREFIXED, &h), "name");
        let md = md_of(&h);
        assert!(
            md.contains("| column | `full_name` ← aliased (attr `name`) |"),
            "{md}"
        );
        assert!(
            md.contains("| type | `Mapped[str]` · `String(120)` |"),
            "{md}"
        );
        // Membership is matched on the database name, not the attribute name.
        assert!(md.contains("| index | `ix_users_full_name` |"), "{md}");
    }

    #[test]
    fn req_hov_03_used_by_empty_state_for_any_column() {
        let state = WorkspaceState::new();
        let u = index_py(&state, "file:///m.py", SA_PREFIXED);
        let h = provide_hover(&u, at(SA_PREFIXED, "name: Mapped", 1), &state).unwrap();
        assert!(
            md_of(&h).contains("| used by | — *(no relationship references this column)* |"),
            "{}",
            md_of(&h)
        );
    }

    #[test]
    fn req_hov_03_used_by_caps_at_six_with_more_line() {
        let mut src = String::from(
            "import sqlalchemy as sa\nfrom sqlalchemy.orm import DeclarativeBase\n\nclass Base(DeclarativeBase):\n    pass\n\nclass User(Base):\n    __tablename__ = \"users\"\n    id = sa.Column(sa.Integer, primary_key=True)\n",
        );
        for i in 0..8 {
            src.push_str(&format!(
                "\nclass T{i}(Base):\n    __tablename__ = \"t{i}\"\n    id = sa.Column(sa.Integer, primary_key=True)\n    user_id = sa.Column(sa.Integer, sa.ForeignKey(\"users.id\"))\n"
            ));
        }
        let state = WorkspaceState::new();
        let u = index_py(&state, "file:///m.py", &src);
        let h = provide_hover(&u, at(&src, "id = sa.Column", 1), &state).unwrap();
        let md = md_of(&h);
        assert_eq!(md.matches("FK  `").count(), 6, "{md}");
        assert!(md.contains("FK  `t0.user_id` → `users.id`"), "{md}");
        assert!(!md.contains("t6.user_id"), "{md}");
        assert!(md.contains(" … +2 more |"), "{md}");
    }

    #[test]
    fn req_hov_01_range_is_byte_columns_and_converts_to_utf16() {
        let src = "import sqlalchemy as sa\nfrom sqlalchemy.orm import DeclarativeBase\n\nclass Base(DeclarativeBase):\n    pass\n\nclass User(Base):\n    __tablename__ = \"users\"\n    naïve = sa.Column(sa.Integer)\n";
        let state = WorkspaceState::new();
        let u = index_py(&state, "file:///m.py", src);
        let h = provide_hover(&u, at(src, "naïve", 1), &state).unwrap();
        assert_eq!(hovered(src, &h), "naïve");
        let r = h.range.unwrap();
        assert_eq!((r.start.character, r.end.character), (4, 10));
        let c = crate::util::positions::range_from_utf8(
            src,
            r,
            &tower_lsp_server::ls_types::PositionEncodingKind::UTF16,
        );
        assert_eq!((c.start.character, c.end.character), (4, 9));
    }

    #[test]
    fn req_hov_01_06_multibyte_revision_and_op_sites_hover_with_byte_ranges() {
        let state = WorkspaceState::new();
        let post_src = "from sqlalchemy.orm import Mapped, mapped_column\n\n\nclass Post(Base):\n    __tablename__ = \"posts\"\n    ñame: Mapped[str] = mapped_column()\n";
        index_py(&state, "file:///post.py", post_src);
        let a_src = "from alembic import op\nrevision = \"ré1\"\ndown_revision = None\n";
        let b_src = "from alembic import op\nimport sqlalchemy as sa\nrevision = \"ré2\"\ndown_revision = \"ré1\"\n\n\ndef upgrade():\n    op.add_column(\"posts\", sa.Column(\"ñame\", sa.String()))\n";
        index_mig(&state, "file:///v/a.py", a_src);
        let b = index_mig(&state, "file:///v/b.py", b_src);

        // Caret after the 2-byte `é`: the hover range is the string content in bytes.
        let h = provide_hover(&b, at(b_src, "\"ré1\"", 4), &state).unwrap();
        assert_eq!(hovered(b_src, &h), "ré1");
        let h = provide_hover(&b, at(b_src, "\"ñame\"", 4), &state).unwrap();
        assert_eq!(hovered(b_src, &h), "ñame");
        assert!(md_of(&h).contains("ñame"), "{}", md_of(&h));
    }

    const FK_SRC: &str = r#"from sqlalchemy import ForeignKey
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
    ghost_id: Mapped[int] = mapped_column(ForeignKey("users.nope"))
"#;

    // REQ-HOV-04: the table half shows the model card, the column half the column card; an
    // unresolved column half falls back to the FK card.
    #[test]
    fn req_hov_04_04_fk_string_hover_per_half() {
        let state = WorkspaceState::new();
        let u = index_py(&state, "file:///m.py", FK_SRC);
        let table = provide_hover(&u, at(FK_SRC, "\"users.id\"", 2), &state).unwrap();
        assert_eq!(hovered(FK_SRC, &table), "users");
        assert!(md_of(&table).contains("class User"), "{}", md_of(&table));
        let column = provide_hover(&u, at(FK_SRC, "\"users.id\"", 8), &state).unwrap();
        assert_eq!(hovered(FK_SRC, &column), "id");
        assert!(md_of(&column).contains("**User.id**"), "{}", md_of(&column));
        let missing = provide_hover(&u, at(FK_SRC, "\"users.nope\"", 8), &state).unwrap();
        assert_eq!(hovered(FK_SRC, &missing), "nope");
        assert!(md_of(&missing).contains("not found"), "{}", md_of(&missing));
    }

    // REQ-HOV-04: `users.level` lives on the STI subclass `Admin(User)`: the table half shows
    // the table owner's (User) card, the column half the declaring class's column.
    #[test]
    fn req_hov_04_05_fk_string_sti_subclass_column_table_half_shows_owner_card() {
        const SRC: &str = r#"from sqlalchemy import ForeignKey
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column


class Base(DeclarativeBase):
    pass


class User(Base):
    __tablename__ = "users"
    id: Mapped[int] = mapped_column(primary_key=True)


class Admin(User):
    level: Mapped[int] = mapped_column()


class Post(Base):
    __tablename__ = "posts"
    id: Mapped[int] = mapped_column(primary_key=True)
    lvl: Mapped[int] = mapped_column(ForeignKey("users.level"))
"#;
        let state = WorkspaceState::new();
        let u = index_py(&state, "file:///m.py", SRC);
        state.link_inheritance();
        let table = provide_hover(&u, at(SRC, "\"users.level\"", 2), &state).unwrap();
        assert_eq!(hovered(SRC, &table), "users");
        assert!(md_of(&table).contains("class User"), "{}", md_of(&table));
        let column = provide_hover(&u, at(SRC, "\"users.level\"", 8), &state).unwrap();
        assert_eq!(hovered(SRC, &column), "level");
        assert!(
            md_of(&column).contains("**Admin.level**"),
            "{}",
            md_of(&column)
        );
    }

    // REQ-HOV-04: an STI subclass in another file whose column comes from a mixin in a third
    // file still shows the column card (the declaring class is `Admin`, not the mixin's file).
    #[test]
    fn req_hov_04_06_fk_string_sti_subclass_column_inherited_from_another_file() {
        const MIXIN: &str = "from sqlalchemy.orm import Mapped, mapped_column\n\n\nclass LevelMixin:\n    level: Mapped[int] = mapped_column()\n";
        const USERS: &str = "from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column\n\n\nclass Base(DeclarativeBase):\n    pass\n\n\nclass User(Base):\n    __tablename__ = \"users\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n";
        const ADMIN: &str = "from app.mixin import LevelMixin\nfrom app.users import User\n\n\nclass Admin(User, LevelMixin):\n    pass\n";
        const POST: &str = "from sqlalchemy import ForeignKey\nfrom sqlalchemy.orm import Mapped, mapped_column\n\nfrom app.users import Base\n\n\nclass Post(Base):\n    __tablename__ = \"posts\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    lvl: Mapped[int] = mapped_column(ForeignKey(\"users.level\"))\n";
        let state = WorkspaceState::new();
        index_py(&state, "file:///app/mixin.py", MIXIN);
        index_py(&state, "file:///app/users.py", USERS);
        index_py(&state, "file:///app/admin.py", ADMIN);
        let u = index_py(&state, "file:///app/post.py", POST);
        state.link_inheritance();
        let column = provide_hover(&u, at(POST, "\"users.level\"", 8), &state).unwrap();
        assert!(
            md_of(&column).contains("**Admin.level**"),
            "{}",
            md_of(&column)
        );
    }

    // REQ-HOV-03: "used by" compares the declaring class by (file, name): a same-named `User`
    // in another file does not collect the FKs of the first.
    #[test]
    fn req_hov_03_03_used_by_distinguishes_same_named_classes_across_files() {
        const HDR: &str = "from sqlalchemy import ForeignKey\nfrom sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column\n\n\nclass Base(DeclarativeBase):\n    pass\n\n\n";
        let user = |t: &str| {
            format!(
                "{HDR}class User(Base):\n    __tablename__ = \"{t}\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n"
            )
        };
        let (a, b) = (user("users_a"), user("users_b"));
        let p = format!(
            "{HDR}class P(Base):\n    __tablename__ = \"p\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    a_id: Mapped[int] = mapped_column(ForeignKey(\"users_a.id\"))\n"
        );
        let state = WorkspaceState::new();
        let ua = index_py(&state, "file:///a.py", &a);
        let ub = index_py(&state, "file:///b.py", &b);
        index_py(&state, "file:///p.py", &p);
        state.link_inheritance();
        let needle = "id: Mapped[int] = mapped_column(primary_key=True)";
        let hb = provide_hover(&ub, at(&b, needle, 0), &state).unwrap();
        assert!(md_of(&hb).starts_with("**User.id**"), "{}", md_of(&hb));
        assert!(!md_of(&hb).contains("p.a_id"), "{}", md_of(&hb));
        let ha = provide_hover(&ua, at(&a, needle, 0), &state).unwrap();
        assert!(md_of(&ha).contains("p.a_id"), "{}", md_of(&ha));
    }

    // REQ-HOV-03: "used by" matches FKs schema-exactly: `p.a_id → s2.users.id` is not listed
    // on `U1.id` (schema s1) but is on `U2.id`.
    #[test]
    fn req_hov_03_02_used_by_is_schema_exact() {
        const SRC: &str = r#"from sqlalchemy import ForeignKey
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column


class Base(DeclarativeBase):
    pass


class U1(Base):
    __tablename__ = "users"
    __table_args__ = {"schema": "s1"}
    id: Mapped[int] = mapped_column(primary_key=True)  # u1


class U2(Base):
    __tablename__ = "users"
    __table_args__ = {"schema": "s2"}
    id: Mapped[int] = mapped_column(primary_key=True)  # u2


class P(Base):
    __tablename__ = "p"
    id: Mapped[int] = mapped_column(primary_key=True)
    a_id: Mapped[int] = mapped_column(ForeignKey("s2.users.id"))
"#;
        let state = WorkspaceState::new();
        let u = index_py(&state, "file:///m.py", SRC);
        state.link_inheritance();
        let u1 = provide_hover(
            &u,
            at(
                SRC,
                "id: Mapped[int] = mapped_column(primary_key=True)  # u1",
                0,
            ),
            &state,
        )
        .unwrap();
        assert!(md_of(&u1).starts_with("**U1.id**"), "{}", md_of(&u1));
        assert!(!md_of(&u1).contains("p.a_id"), "{}", md_of(&u1));
        let u2 = provide_hover(
            &u,
            at(
                SRC,
                "id: Mapped[int] = mapped_column(primary_key=True)  # u2",
                0,
            ),
            &state,
        )
        .unwrap();
        assert!(md_of(&u2).starts_with("**U2.id**"), "{}", md_of(&u2));
        assert!(md_of(&u2).contains("p.a_id"), "{}", md_of(&u2));
    }

    const INH_BASE: &str = r#"from datetime import datetime

from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column


class Base(DeclarativeBase):
    pass


class WithTimestamps:
    created_at: Mapped[datetime] = mapped_column()


class Model(WithTimestamps, Base):
    __abstract__ = True
    id: Mapped[int] = mapped_column(primary_key=True)
"#;

    const INH_MODELS: &str = r#"from sqlalchemy import ForeignKey
from sqlalchemy.orm import Mapped, mapped_column

from app.base import Model


class Admin(Model):
    __tablename__ = "admins"
    name: Mapped[str] = mapped_column()


class Note(Model):
    __tablename__ = "notes"
    admin_id: Mapped[int] = mapped_column(ForeignKey("admins.id"))
"#;

    /// 1-based line of the first `needle` in `src`.
    fn line_of(src: &str, needle: &str) -> u32 {
        at(src, needle, 0).line + 1
    }

    #[test]
    fn req_hov_14_01_inherited_column_card_names_the_declaring_base() {
        let state = WorkspaceState::new();
        index_py(&state, "file:///app/base.py", INH_BASE);
        let models = index_py(&state, "file:///app/models.py", INH_MODELS);
        state.link_inheritance();

        // FK column half `admins.id` → Admin's inherited `id`.
        let h = provide_hover(&models, at(INH_MODELS, "admins.id", 8), &state).unwrap();
        let md = md_of(&h);
        assert!(md.starts_with("**Admin.id**"), "{md}");
        let row = format!(
            "| inherited from | `Model` · app/base.py:{} |",
            line_of(INH_BASE, "id:")
        );
        assert!(md.contains(&row), "{md}");

        // `Admin.created_at` from another file: declared by the mixin, not by `Model`.
        let svc_src = "q = Admin.created_at\n";
        let svc = uri("file:///app/svc.py");
        state.file_sources.insert(svc.clone(), svc_src.to_string());
        let md = hover_md(provide_hover(&svc, at(svc_src, "created_at", 2), &state).unwrap());
        let row = format!(
            "| inherited from | `WithTimestamps` · app/base.py:{} |",
            line_of(INH_BASE, "created_at:")
        );
        assert!(md.contains(&row), "{md}");

        // A column the model declares itself has no such row.
        let md = hover_md(provide_hover(&models, at(INH_MODELS, "name:", 1), &state).unwrap());
        assert!(md.starts_with("**Admin.name**"), "{md}");
        assert!(!md.contains("inherited from"), "{md}");
    }

    #[test]
    fn req_hov_14_02_same_file_mixin_column_is_inherited_and_counts_its_users() {
        let src = r#"from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column


class Base(DeclarativeBase):
    pass


class Audit:
    audited: Mapped[bool] = mapped_column()


class User(Audit, Base):
    __tablename__ = "users"
    id: Mapped[int] = mapped_column(primary_key=True)
"#;
        let state = WorkspaceState::new();
        let u = index_py(&state, "file:///app/m.py", src);
        state.link_inheritance();

        let svc_src = "q = User.audited\n";
        let svc = uri("file:///app/svc.py");
        state.file_sources.insert(svc.clone(), svc_src.to_string());
        let md = hover_md(provide_hover(&svc, at(svc_src, "audited", 1), &state).unwrap());
        assert!(md.starts_with("**User.audited**"), "{md}");
        let row = format!(
            "| inherited from | `Audit` · app/m.py:{} |",
            line_of(src, "audited:")
        );
        assert!(md.contains(&row), "{md}");

        // On the declaration itself: the mixin's card, not the model's merged copy.
        let h = provide_hover(&u, at(src, "audited:", 1), &state).unwrap();
        assert_eq!(hovered(src, &h), "audited");
        let md = md_of(&h);
        assert!(md.starts_with("**Audit.audited**"), "{md}");
        assert!(!md.contains("| table |"), "{md}");
        assert!(md.contains("| used by | 1 model |"), "{md}");
        assert!(!md.contains("inherited from"), "{md}");
    }

    #[test]
    fn req_hov_15_01_mixin_column_card_counts_inheriting_models() {
        let state = WorkspaceState::new();
        let base = index_py(&state, "file:///app/base.py", INH_BASE);
        index_py(&state, "file:///app/models.py", INH_MODELS);
        state.link_inheritance();

        let h = provide_hover(&base, at(INH_BASE, "id:", 1), &state).unwrap();
        assert_eq!(hovered(INH_BASE, &h), "id");
        let md = md_of(&h);
        assert!(md.starts_with("**Model.id** *(column, pk)*"), "{md}");
        assert!(!md.contains("| table |"), "{md}");
        assert!(md.contains("| used by | 2 models |"), "{md}");
        assert!(!md.contains("inherited from"), "{md}");
        assert!(!md.contains("FK  `"), "{md}");

        // The mixin's own column, inherited through `Model`.
        let h = provide_hover(&base, at(INH_BASE, "created_at:", 1), &state).unwrap();
        let md = md_of(&h);
        assert!(md.starts_with("**WithTimestamps.created_at**"), "{md}");
        assert!(md.contains("| used by | 2 models |"), "{md}");

        // With a single inheriting model the noun is singular.
        let state = WorkspaceState::new();
        let base = index_py(&state, "file:///app/base.py", INH_BASE);
        let one =
            "from app.base import Model\n\n\nclass Admin(Model):\n    __tablename__ = \"admins\"\n";
        index_py(&state, "file:///app/models.py", one);
        state.link_inheritance();
        let h = provide_hover(&base, at(INH_BASE, "id:", 1), &state).unwrap();
        assert!(md_of(&h).contains("| used by | 1 model |"), "{}", md_of(&h));
    }

    #[test]
    fn req_hov_15_02_mixin_card_has_no_table_row_and_inherited_from_comes_first() {
        let state = WorkspaceState::new();
        let base = index_py(&state, "file:///app/base.py", INH_BASE);
        let models = index_py(&state, "file:///app/models.py", INH_MODELS);
        state.link_inheritance();

        // A mixin's card has no table row; the `used by` row stays.
        let h = provide_hover(&base, at(INH_BASE, "id:", 1), &state).unwrap();
        let md = md_of(&h);
        assert!(!md.contains("| table |"), "{md}");
        assert!(md.contains("| used by | 2 models |"), "{md}");

        // A model's inherited column: `inherited from` is the first row, before `table`.
        let h = provide_hover(&models, at(INH_MODELS, "admins.id", 8), &state).unwrap();
        let md = md_of(&h);
        let first = md
            .lines()
            .find(|l| l.starts_with("| ") && !l.starts_with("| |"))
            .unwrap_or("");
        assert!(
            first.starts_with("| inherited from | `Model` · app/base.py:"),
            "{md}"
        );
        assert!(md.contains("| table | `admins` |"), "{md}");
    }

    const DIA_BASE: &str = r#"from sqlalchemy.orm import DeclarativeBase


class Base(DeclarativeBase):
    pass
"#;

    const DIA_COMMON: &str = r#"from sqlalchemy.orm import Mapped, mapped_column


class Common:
    x: Mapped[int] = mapped_column()
"#;

    const DIA_MIXINS: &str = r#"from sqlalchemy.orm import Mapped, mapped_column

from app.common import Common


class M1(Common):
    pass


class M2(Common):
    x: Mapped[int] = mapped_column(nullable=True)
"#;

    const DIA_MODELS: &str = r#"from sqlalchemy.orm import Mapped, mapped_column

from app.base import Base
from app.mixins import M1, M2


class A(M1, M2, Base):
    __tablename__ = "a"
    id: Mapped[int] = mapped_column(primary_key=True)
"#;

    const DIA_SAME_FILE: &str = r#"from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column


class Base(DeclarativeBase):
    pass


class Common:
    x: Mapped[int] = mapped_column()


class M1(Common):
    pass


class M2(Common):
    x: Mapped[int] = mapped_column(nullable=True)


class A(M1, M2, Base):
    __tablename__ = "a"
    id: Mapped[int] = mapped_column(primary_key=True)
"#;

    #[test]
    fn req_hov_14_04_diamond_inherited_from_names_the_c3_winner() {
        let state = WorkspaceState::new();
        index_py(&state, "file:///app/base.py", DIA_BASE);
        index_py(&state, "file:///app/common.py", DIA_COMMON);
        index_py(&state, "file:///app/mixins.py", DIA_MIXINS);
        index_py(&state, "file:///app/models.py", DIA_MODELS);
        state.link_inheritance();

        // `A(M1, M2, Base)`: M1 does not redeclare `x`, so the C3 winner is M2, not Common.
        let svc_src = "q = A.x\n";
        let svc = uri("file:///app/svc.py");
        state.file_sources.insert(svc.clone(), svc_src.to_string());
        let md = hover_md(provide_hover(&svc, at(svc_src, "x", 0), &state).unwrap());
        assert!(md.starts_with("**A.x**"), "{md}");
        let row = format!(
            "| inherited from | `M2` · app/mixins.py:{} |",
            line_of(DIA_MIXINS, "x: Mapped")
        );
        assert!(md.contains(&row), "{md}");
        assert!(!md.contains("`Common`"), "{md}");
        assert!(md.contains("| nullable | true &nbsp;"), "{md}");
    }

    #[test]
    fn req_hov_14_05_same_file_diamond_inherited_from_names_the_c3_winner() {
        let state = WorkspaceState::new();
        index_py(&state, "file:///app/one.py", DIA_SAME_FILE);
        state.link_inheritance();

        let svc_src = "q = A.x\n";
        let svc = uri("file:///app/svc.py");
        state.file_sources.insert(svc.clone(), svc_src.to_string());
        let md = hover_md(provide_hover(&svc, at(svc_src, "x", 0), &state).unwrap());
        assert!(md.starts_with("**A.x**"), "{md}");
        let row = format!(
            "| inherited from | `M2` · app/one.py:{} |",
            line_of(DIA_SAME_FILE, "x: Mapped[int] = mapped_column(nullable")
        );
        assert!(md.contains(&row), "{md}");
        assert!(md.contains("| nullable | true &nbsp;"), "{md}");
    }

    #[test]
    fn req_hov_15_03_diamond_mixin_used_by_counts_only_the_c3_winner() {
        let state = WorkspaceState::new();
        index_py(&state, "file:///app/base.py", DIA_BASE);
        let common = index_py(&state, "file:///app/common.py", DIA_COMMON);
        let mixins = index_py(&state, "file:///app/mixins.py", DIA_MIXINS);
        index_py(&state, "file:///app/models.py", DIA_MODELS);
        state.link_inheritance();

        // `M2.x` is the attribute `A` inherits: one model.
        let h = provide_hover(&mixins, at(DIA_MIXINS, "x: Mapped", 0), &state).unwrap();
        let md = md_of(&h);
        assert!(md.starts_with("**M2.x**"), "{md}");
        assert!(md.contains("| used by | 1 model |"), "{md}");
        assert!(!md.contains("| table |"), "{md}");
        assert!(!md.contains("inherited from"), "{md}");

        // `Common.x` is shadowed by M2 for `A`: no model uses it.
        let h = provide_hover(&common, at(DIA_COMMON, "x: Mapped", 0), &state).unwrap();
        let md = md_of(&h);
        assert!(md.starts_with("**Common.x**"), "{md}");
        assert!(md.contains("| used by | 0 models |"), "{md}");
    }

    #[test]
    fn req_hov_15_04_same_file_diamond_mixin_used_by_counts_only_the_c3_winner() {
        let state = WorkspaceState::new();
        let one = index_py(&state, "file:///app/one.py", DIA_SAME_FILE);
        state.link_inheritance();

        let h = provide_hover(
            &one,
            at(DIA_SAME_FILE, "x: Mapped[int] = mapped_column(nullable", 0),
            &state,
        )
        .unwrap();
        let md = md_of(&h);
        assert!(md.starts_with("**M2.x**"), "{md}");
        assert!(md.contains("| used by | 1 model |"), "{md}");

        let h = provide_hover(
            &one,
            at(DIA_SAME_FILE, "x: Mapped[int] = mapped_column()", 0),
            &state,
        )
        .unwrap();
        let md = md_of(&h);
        assert!(md.starts_with("**Common.x**"), "{md}");
        assert!(md.contains("| used by | 0 models |"), "{md}");
    }
}
