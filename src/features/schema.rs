use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::{
    alembic::DownRevision,
    model::types::{Column, ForeignKeyRef, MappedType, Model, Relationship},
    query::compute_head_set,
    state::WorkspaceState,
};

pub fn render_schema(state: &WorkspaceState, format: &str) -> String {
    render_models(&collect_sorted_models(state), state, format)
}

fn render_models(models: &[Model], state: &WorkspaceState, format: &str) -> String {
    match format {
        "graphviz" => render_graphviz(models, state),
        "ascii" => render_ascii(models, state),
        _ => render_mermaid(models),
    }
}

/// Render the `hops`-neighborhood of `model` (REQ-SCHEMA-10). The graph is undirected; its
/// edges are the resolved foreign keys and relationships (including `secondary`). `hops = 0`
/// renders the focus model alone. `Err` carries the unknown-model message.
pub fn render_schema_scoped(
    state: &WorkspaceState,
    format: &str,
    model: &str,
    hops: usize,
) -> Result<String, String> {
    let mut has_table: Option<bool> = None;
    for entry in state.file_models.iter() {
        for m in entry.value() {
            if m.name == model {
                has_table = Some(has_table.unwrap_or(false) || m.table_name.is_some());
            }
        }
    }
    match has_table {
        None => return Err(format!("model `{model}` not found")),
        Some(false) => return Err(format!("model `{model}` has no resolved table")),
        Some(true) => {}
    }
    let models = collect_sorted_models(state);

    let mut adjacency: HashMap<String, HashSet<String>> = HashMap::new();
    for m in &models {
        let mut link = |other: &str| {
            if other != m.name && models.iter().any(|x| x.name == other) {
                adjacency
                    .entry(m.name.clone())
                    .or_default()
                    .insert(other.to_string());
                adjacency
                    .entry(other.to_string())
                    .or_default()
                    .insert(m.name.clone());
            }
        };
        for col in m.all_columns() {
            if let Some(fk) = &col.foreign_key {
                if let Some(t) = resolve_fk(fk, state).model {
                    link(&t);
                }
            }
        }
        for rel in m
            .relationships
            .values()
            .chain(m.inherited.relationships.values())
        {
            link(&rel.target_model);
        }
    }

    let mut seen: HashSet<String> = HashSet::from([model.to_string()]);
    let mut frontier: Vec<String> = vec![model.to_string()];
    for _ in 0..hops {
        let mut next = Vec::new();
        for name in &frontier {
            for n in adjacency.get(name.as_str()).into_iter().flatten() {
                if seen.insert(n.clone()) {
                    next.push(n.clone());
                }
            }
        }
        if next.is_empty() {
            break;
        }
        frontier = next;
    }

    let scoped: Vec<Model> = models
        .into_iter()
        .filter(|m| seen.contains(&m.name))
        .collect();
    Ok(render_models(&scoped, state, format))
}

// ── Migration graph ───────────────────────────────────────────────────────────

/// Mermaid label text: quotes become `#quot;`, newlines collapse to a space.
fn mermaid_label(s: &str) -> String {
    s.replace('"', "#quot;").replace(['\r', '\n'], " ")
}

/// Mermaid flowchart of the revision DAG (REQ-SCHEMA-09).
pub fn render_migration_graph(state: &WorkspaceState) -> String {
    // One entry per revision id; `depends_on` and `down_revision` as sorted, deduplicated ids.
    struct Rev {
        message: Option<String>,
        parents: BTreeSet<String>,
        deps: BTreeSet<String>,
    }
    let mut revs: BTreeMap<String, Rev> = BTreeMap::new();
    for entry in state.migration_files.iter() {
        let mf = entry.value();
        let Some(id) = &mf.revision else { continue };
        let parents: BTreeSet<String> = match &mf.down_revision {
            DownRevision::None => BTreeSet::new(),
            DownRevision::Single(p) => BTreeSet::from([p.clone()]),
            DownRevision::Multiple(ps) => ps.iter().cloned().collect(),
        };
        revs.entry(id.clone()).or_insert(Rev {
            message: mf.message.clone(),
            parents,
            deps: mf.depends_on.iter().cloned().collect(),
        });
    }

    let mut out = String::from("flowchart RL\n");
    out.push_str("    classDef base fill:#CCE5FF,stroke:#4A90D9,color:#004085\n");
    out.push_str("    classDef rev fill:#D4EDDA,stroke:#28A745,color:#155724\n");
    out.push_str("    classDef head fill:#FFF3CD,stroke:#FFC107,color:#333\n");
    out.push_str("    classDef warn fill:#F8D7DA,stroke:#DC3545,color:#721C24\n");

    if revs.is_empty() {
        out.push_str("    empty[\"no migrations indexed\"]\n");
        return out;
    }

    // Revisions named as a parent by any migration are not heads.
    let mut children: HashMap<&str, usize> = HashMap::new();
    for rev in revs.values() {
        for p in &rev.parents {
            *children.entry(p.as_str()).or_default() += 1;
        }
    }
    let multi_head = compute_head_set(state);

    // Stable node ids: sanitized revision, suffixed on collision.
    let mut node_ids: HashMap<String, String> = HashMap::new();
    let mut used: HashSet<String> = HashSet::new();
    let mut node_id = |prefix: &str, rev: &str| -> String {
        let key = format!("{prefix}\u{0}{rev}");
        if let Some(id) = node_ids.get(&key) {
            return id.clone();
        }
        let base: String = format!(
            "{prefix}{}",
            rev.chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                .collect::<String>()
        );
        let mut id = base.clone();
        let mut n = 2;
        while !used.insert(id.clone()) {
            id = format!("{base}_{n}");
            n += 1;
        }
        node_ids.insert(key, id.clone());
        id
    };

    for (id, rev) in &revs {
        let is_base = rev.parents.is_empty();
        let is_head = !children.contains_key(id.as_str());
        let warn_head = is_head && multi_head.get(id).is_some_and(|l| l.len() >= 2);
        let mut roles: Vec<&str> = Vec::new();
        if is_base {
            roles.push("base");
        }
        if is_head {
            roles.push(if warn_head { "head \u{26A0}" } else { "head" });
        }
        if children.get(id.as_str()).copied().unwrap_or(0) >= 2 {
            roles.push("branch point");
        }
        if rev.parents.len() >= 2 {
            roles.push("merge");
        }
        let class = if warn_head {
            "warn"
        } else if is_head {
            "head"
        } else if is_base {
            "base"
        } else {
            "rev"
        };
        let mut label = mermaid_label(id);
        if let Some(msg) = rev.message.as_deref().filter(|m| !m.is_empty()) {
            label.push_str("\\n");
            label.push_str(&mermaid_label(msg));
        }
        if !roles.is_empty() {
            label.push_str(&format!("\\n({})", roles.join(" \u{B7} ")));
        }
        out.push_str(&format!(
            "    {}[\"{label}\"]:::{class}\n",
            node_id("r", id)
        ));
    }

    // Edges: child --> parent, dotted for depends_on; sorted by child then parent.
    let mut edges: Vec<(&str, &str, bool)> = Vec::new();
    let mut missing: BTreeSet<&str> = BTreeSet::new();
    for (id, rev) in &revs {
        for p in &rev.parents {
            edges.push((id.as_str(), p.as_str(), false));
        }
        for d in &rev.deps {
            edges.push((id.as_str(), d.as_str(), true));
        }
    }
    edges.sort();
    for &(_, parent, _) in &edges {
        if !revs.contains_key(parent) {
            missing.insert(parent);
        }
    }
    for id in &missing {
        out.push_str(&format!(
            "    {}[\"{}\\n(missing)\"]:::warn\n",
            node_id("m", id),
            mermaid_label(id)
        ));
    }
    for &(child, parent, dotted) in &edges {
        let from = node_id("r", child);
        let to = if revs.contains_key(parent) {
            node_id("r", parent)
        } else {
            node_id("m", parent)
        };
        if dotted {
            out.push_str(&format!("    {from} -.->|depends_on| {to}\n"));
        } else {
            out.push_str(&format!("    {from} --> {to}\n"));
        }
    }
    out
}

fn collect_sorted_models(state: &WorkspaceState) -> Vec<Model> {
    let mut models: Vec<Model> = state
        .file_models
        .iter()
        .flat_map(|entry| {
            entry
                .value()
                .iter()
                .filter(|m| m.table_name.is_some())
                .cloned()
                .collect::<Vec<_>>()
        })
        .collect();
    models.sort_by(|a, b| a.name.cmp(&b.name));
    models
}

/// Declared and inherited columns: inherited ones first (by base file), then by source position.
fn sorted_columns(model: &Model) -> Vec<&Column> {
    let mut cols: Vec<&Column> = model.all_columns().collect();
    cols.sort_by(|a, b| {
        let key = |c: &Column| {
            (
                c.origin.is_none(),
                c.origin.as_ref().map(|u| u.as_str().to_string()),
                c.name_range.start_line,
                c.name_range.start_col,
            )
        };
        key(a).cmp(&key(b))
    });
    cols
}

fn sorted_rels<'a>(model: &'a Model, known: &[Model]) -> Vec<&'a Relationship> {
    let mut rels: Vec<&Relationship> = model
        .relationships
        .values()
        .chain(model.inherited.relationships.values())
        .filter(|r| known.iter().any(|m| m.name == r.target_model))
        .collect();
    rels.sort_by(|a, b| a.name.cmp(&b.name));
    rels
}

/// A foreign key resolved through the workspace: target model (when found), table, and DB column.
struct FkTarget {
    model: Option<String>,
    table: String,
    column: String,
}

/// Resolve `ForeignKey("table.col")` and `ForeignKey(Model.col)` alike; unresolved keys keep their raw halves.
fn resolve_fk(fk: &ForeignKeyRef, state: &WorkspaceState) -> FkTarget {
    match state.resolve_fk_target(fk) {
        Some(t) => FkTarget {
            table: t
                .model
                .table_name
                .clone()
                .unwrap_or_else(|| fk.table.clone()),
            column: t
                .column
                .map(|c| c.column.db_name().to_string())
                .unwrap_or_else(|| fk.column.clone()),
            model: Some(t.model.name),
        },
        None => FkTarget {
            model: None,
            table: fk.table.clone(),
            column: fk.column.clone(),
        },
    }
}

fn schema_type(mt: &MappedType) -> String {
    match mt {
        MappedType::Optional(inner) => schema_type(inner),
        other => other.to_string(),
    }
}

/// Mermaid ER attribute types must be plain identifiers: runs of other characters collapse to `_`.
fn mermaid_type(mt: &MappedType) -> String {
    let raw = match mt {
        MappedType::Int => "int".to_string(),
        MappedType::Str => "string".to_string(),
        MappedType::Float => "float".to_string(),
        MappedType::Bool => "boolean".to_string(),
        MappedType::DateTime => "datetime".to_string(),
        MappedType::Optional(inner) => return mermaid_type(inner),
        MappedType::List(_) => "array".to_string(),
        MappedType::SqlType { name, .. } => name.to_lowercase(),
        MappedType::ForwardRef(s) | MappedType::Unknown(s) => s.to_lowercase(),
    };
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_alphanumeric() || ch == '_' {
            out.push(ch);
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    if out.is_empty() {
        out.push_str("unknown");
    }
    out
}

/// Escape characters that are special inside a Graphviz record label.
fn dot_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(ch, '{' | '}' | '|' | '<' | '>' | '"' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

// ── Mermaid ───────────────────────────────────────────────────────────────────

fn render_mermaid(models: &[Model]) -> String {
    let mut out = String::from(
        "%%{init: {'theme': 'base', 'themeVariables': {'fontSize': '14px'}}}%%\nerDiagram\n",
    );

    if models.is_empty() {
        out.push_str("    %% No SQLAlchemy models found in workspace.\n");
        return out;
    }

    for edge in mermaid_edges(models) {
        out.push_str(&edge);
    }

    out.push('\n');

    for model in models {
        let ent = model.name.to_uppercase();
        out.push_str(&format!("    {ent} {{\n"));
        for col in sorted_columns(model) {
            let typ = mermaid_type(&col.mapped_type);
            let mut keys: Vec<&str> = Vec::new();
            if col.args.primary_key {
                keys.push("PK");
            }
            if col.foreign_key.is_some() {
                keys.push("FK");
            }
            if col.args.unique {
                keys.push("UK");
            }
            let key_str = if keys.is_empty() {
                String::new()
            } else {
                format!(" {}", keys.join(", "))
            };
            out.push_str(&format!("        {typ} {}{key_str}\n", col.name));
        }
        out.push_str("    }\n");
    }

    out
}

/// One edge per relationship pair (`a.back_populates == b.name` or vice versa); unpaired
/// relationships get their own edge. Many-to-one (scalar, unpaired) renders `}o--||`.
fn mermaid_edges(models: &[Model]) -> Vec<String> {
    let is_m2m = |r: &Relationship| r.is_list && r.secondary.is_some();
    let mut consumed: HashSet<(String, String)> = HashSet::new();
    let mut out = Vec::new();
    for model in models {
        for rel in sorted_rels(model, models) {
            let key = (model.name.clone(), rel.name.clone());
            if consumed.contains(&key) {
                continue;
            }
            consumed.insert(key);
            let counterpart = models
                .iter()
                .find(|m| m.name == rel.target_model)
                .and_then(|t| {
                    sorted_rels(t, models)
                        .into_iter()
                        .find(|c| {
                            c.target_model == model.name
                                && !consumed.contains(&(t.name.clone(), c.name.clone()))
                                && (rel.back_populates.as_deref() == Some(c.name.as_str())
                                    || c.back_populates.as_deref() == Some(rel.name.as_str()))
                        })
                        .map(|c| (t, c))
                });
            let (left, card, right, label) = match counterpart {
                Some((t, c)) => {
                    consumed.insert((t.name.clone(), c.name.clone()));
                    let label =
                        |a: &Relationship, b: &Relationship| format!("{} / {}", a.name, b.name);
                    if is_m2m(rel) || is_m2m(c) || (rel.is_list && c.is_list) {
                        (&model.name, "}o--o{", &t.name, label(rel, c))
                    } else if rel.is_list {
                        (&model.name, "||--o{", &t.name, label(rel, c))
                    } else if c.is_list {
                        (&t.name, "||--o{", &model.name, label(c, rel))
                    } else {
                        (&model.name, "||--||", &t.name, label(rel, c))
                    }
                }
                None => {
                    let card = if is_m2m(rel) {
                        "}o--o{"
                    } else if rel.is_list {
                        "||--o{"
                    } else {
                        "}o--||"
                    };
                    (&model.name, card, &rel.target_model, rel.name.clone())
                }
            };
            out.push(format!(
                "    {} {card} {} : \"{label}\"\n",
                left.to_uppercase(),
                right.to_uppercase()
            ));
        }
    }
    out
}

// ── Graphviz DOT ──────────────────────────────────────────────────────────────

fn render_graphviz(models: &[Model], state: &WorkspaceState) -> String {
    let mut out = String::from(
        "digraph schema {\n  rankdir=LR;\n  node [shape=record, fontname=\"monospace\"];\n\n",
    );

    if models.is_empty() {
        out.push_str("  // No SQLAlchemy models found in workspace.\n}\n");
        return out;
    }

    for model in models {
        let table = model.table_name.as_deref().unwrap_or("");
        let mut label = format!("{{{} ({})|", dot_escape(&model.name), dot_escape(table));
        for col in sorted_columns(model) {
            let typ = dot_escape(&schema_type(&col.mapped_type));
            let mut markers: Vec<&str> = Vec::new();
            if col.args.primary_key {
                markers.push("PK");
            }
            if col.foreign_key.is_some() {
                markers.push("FK");
            }
            if col.args.unique {
                markers.push("UQ");
            }
            let marker_str = if markers.is_empty() {
                String::new()
            } else {
                format!(" ({})", markers.join(", "))
            };
            label.push_str(&format!("{} : {}{marker_str}\\l", col.name, typ));
        }
        label.push('}');
        out.push_str(&format!("  {} [label=\"{label}\"];\n", model.name));
    }

    out.push('\n');

    for model in models {
        for col in sorted_columns(model) {
            if let Some(fk) = &col.foreign_key {
                let target = resolve_fk(fk, state);
                if let Some(target_model) = target
                    .model
                    .as_deref()
                    .filter(|t| models.iter().any(|m| m.name == *t))
                {
                    let label = format!("{} \u{2192} {}.{}", col.name, target.table, target.column);
                    out.push_str(&format!(
                        "  {} -> {} [label=\"{label}\"];\n",
                        model.name, target_model
                    ));
                }
            }
        }
        for rel in sorted_rels(model, models) {
            if rel.is_list && rel.secondary.is_some() {
                out.push_str(&format!(
                    "  {} -> {} [label=\"{} (m2m)\", dir=both];\n",
                    model.name, rel.target_model, rel.name
                ));
            }
        }
    }

    out.push_str("}\n");
    out
}

// ── ASCII ─────────────────────────────────────────────────────────────────────

fn render_ascii(models: &[Model], state: &WorkspaceState) -> String {
    if models.is_empty() {
        return "No SQLAlchemy models found in workspace.\n".to_string();
    }

    let mut out = String::new();
    let mut all_fk_lines: Vec<String> = Vec::new();

    for model in models {
        let table = model.table_name.as_deref().unwrap_or("");
        let header = format!("{} ({})", model.name, table);

        let col_lines: Vec<String> = sorted_columns(model)
            .iter()
            .map(|c| {
                let typ = schema_type(&c.mapped_type);
                let mut flags: Vec<&str> = Vec::new();
                if c.args.primary_key {
                    flags.push("PK");
                }
                if c.foreign_key.is_some() {
                    flags.push("FK");
                }
                if c.args.unique {
                    flags.push("UQ");
                }
                if !c.args.nullable {
                    flags.push("NN");
                }
                if flags.is_empty() {
                    format!("{}: {}", c.name, typ)
                } else {
                    format!("{}: {} [{}]", c.name, typ, flags.join(","))
                }
            })
            .collect();

        let rel_lines: Vec<String> = sorted_rels(model, models)
            .iter()
            .map(|r| {
                if r.is_list && r.secondary.is_some() {
                    format!("{} \u{2192} list[{}] (m2m)", r.name, r.target_model)
                } else if r.is_list {
                    format!("{} \u{2192} list[{}]", r.name, r.target_model)
                } else {
                    format!("{} \u{2192} {}", r.name, r.target_model)
                }
            })
            .collect();

        let content_width = header
            .chars()
            .count()
            .max(
                col_lines
                    .iter()
                    .map(|l| l.chars().count())
                    .max()
                    .unwrap_or(0),
            )
            .max(
                rel_lines
                    .iter()
                    .map(|l| l.chars().count())
                    .max()
                    .unwrap_or(0),
            );
        let inner = content_width + 2;

        let bar: String = "\u{2500}".repeat(inner);
        let top = format!("\u{250C}{bar}\u{2510}");
        let mid = format!("\u{251C}{bar}\u{2524}");
        let bot = format!("\u{2514}{bar}\u{2518}");

        let pad_center = |s: &str| -> String {
            let n = s.chars().count();
            let left = (inner - n) / 2;
            let right = inner - n - left;
            format!(
                "\u{2502}{}{s}{}\u{2502}",
                " ".repeat(left),
                " ".repeat(right)
            )
        };
        let pad_left = |s: &str| -> String {
            let n = s.chars().count();
            let right = inner - 1 - n;
            format!("\u{2502} {s}{}\u{2502}", " ".repeat(right))
        };

        out.push_str(&top);
        out.push('\n');
        out.push_str(&pad_center(&header));
        out.push('\n');
        out.push_str(&mid);
        out.push('\n');
        for line in &col_lines {
            out.push_str(&pad_left(line));
            out.push('\n');
        }
        if !rel_lines.is_empty() {
            out.push_str(&mid);
            out.push('\n');
            for line in &rel_lines {
                out.push_str(&pad_left(line));
                out.push('\n');
            }
        }
        out.push_str(&bot);
        out.push_str("\n\n");

        for col in sorted_columns(model) {
            if let Some(fk) = &col.foreign_key {
                let target = resolve_fk(fk, state);
                // An edge leaving the rendered set (scoped schema) is dropped.
                if let Some(t) = &target.model {
                    if !models.iter().any(|m| m.name == *t) {
                        continue;
                    }
                }
                all_fk_lines.push(format!(
                    "  {}.{} \u{2192} {}.{}",
                    model.name, col.name, target.table, target.column
                ));
            }
        }
    }

    if !all_fk_lines.is_empty() {
        out.push_str("Foreign Keys:\n");
        for line in &all_fk_lines {
            out.push_str(line);
            out.push('\n');
        }
    }

    out
}

// ── Unit tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alembic::DownRevision;
    use crate::model::types::{
        Column, ColumnArgs, ForeignKeyRef, MappedType, Model, Range as MRange, Relationship,
    };
    use crate::state::WorkspaceState;
    use std::collections::HashMap;

    fn uri(s: &str) -> tower_lsp_server::ls_types::Uri {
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

    fn mk_col(
        name: &str,
        mt: MappedType,
        pk: bool,
        fk: Option<(&str, &str)>,
        uq: bool,
        nullable: bool,
        line: u32,
    ) -> Column {
        let r = rng(line, 4, line, 40);
        Column {
            table_key: None,
            name: name.to_string(),
            key: None,
            mapped_type: mt,
            args: ColumnArgs {
                primary_key: pk,
                nullable,
                explicit_nullable_false: false,
                explicit_nullable_true: false,
                unique: uq,
                index: false,
                default: None,
                server_default: None,
                unresolved_alias: false,
            },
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

    fn mk_rel(
        name: &str,
        target: &str,
        is_list: bool,
        secondary: Option<&str>,
        line: u32,
    ) -> Relationship {
        let r = rng(line, 4, line, 60);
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

    fn mk_model(name: &str, table: &str, cols: Vec<Column>, rels: Vec<Relationship>) -> Model {
        let mut columns = HashMap::new();
        for c in cols {
            columns.insert(c.name.clone(), c);
        }
        let mut relationships = HashMap::new();
        for r in rels {
            relationships.insert(r.name.clone(), r);
        }
        Model {
            name: name.to_string(),
            table_name: Some(table.to_string()),
            bases: vec![],
            inherited: Default::default(),
            columns,
            relationships,
            table_args: vec![],
            duplicate_columns: vec![],
            docstring: None,
            name_range: rng(0, 6, 0, 6 + name.len() as u32),
            full_range: rng(0, 0, 20, 0),
            schema: None,
            declarative_root: None,
            has_repr: false,
            methods: Vec::new(),
            association_proxies: Vec::new(),
        }
    }

    fn build_state(models: Vec<(Model, &str)>) -> WorkspaceState {
        let state = WorkspaceState::new();
        for (model, uri_str) in models {
            state.update_file(&uri(uri_str), vec![model]);
        }
        state
    }

    // ── REQ-SCHEMA-01: all resolved models rendered ──────────────────────────

    #[test]
    fn req_schema_01_includes_all_models() {
        let user = mk_model(
            "User",
            "users",
            vec![mk_col("id", MappedType::Int, true, None, false, false, 1)],
            vec![],
        );
        let post = mk_model(
            "Post",
            "posts",
            vec![mk_col("id", MappedType::Int, true, None, false, false, 1)],
            vec![],
        );
        let state = build_state(vec![(user, "file:///user.py"), (post, "file:///post.py")]);

        let mmd = render_schema(&state, "mermaid");
        assert!(mmd.contains("USER"), "mermaid: USER");
        assert!(mmd.contains("POST"), "mermaid: POST");

        let gv = render_schema(&state, "graphviz");
        assert!(gv.contains("User ["), "graphviz: User node");
        assert!(gv.contains("Post ["), "graphviz: Post node");

        let ascii = render_schema(&state, "ascii");
        assert!(ascii.contains("User (users)"), "ascii: User");
        assert!(ascii.contains("Post (posts)"), "ascii: Post");
    }

    // ── REQ-SCHEMA-02: deterministic/sorted output ───────────────────────────

    #[test]
    fn req_schema_02_deterministic_sorted() {
        let alpha = mk_model("Alpha", "alphas", vec![], vec![]);
        let zeta = mk_model("Zeta", "zetas", vec![], vec![]);
        let state = build_state(vec![(zeta, "file:///z.py"), (alpha, "file:///a.py")]);

        let ascii = render_schema(&state, "ascii");
        let pos_alpha = ascii.find("Alpha").unwrap();
        let pos_zeta = ascii.find("Zeta").unwrap();
        assert!(pos_alpha < pos_zeta, "Alpha must appear before Zeta");

        let mmd = render_schema(&state, "mermaid");
        let pos_a = mmd.find("ALPHA").unwrap();
        let pos_z = mmd.find("ZETA").unwrap();
        assert!(pos_a < pos_z, "ALPHA must appear before ZETA in mermaid");
    }

    // ── REQ-SCHEMA-07: PK/FK/UQ/NN markers ──────────────────────────────────

    #[test]
    fn req_schema_07_ascii_markers() {
        let post = mk_model(
            "Post",
            "posts",
            vec![
                mk_col("id", MappedType::Int, true, None, false, false, 1),
                mk_col(
                    "author_id",
                    MappedType::Int,
                    false,
                    Some(("users", "id")),
                    false,
                    false,
                    2,
                ),
                mk_col("slug", MappedType::Str, false, None, true, false, 3),
                mk_col("body", MappedType::Str, false, None, false, true, 4),
            ],
            vec![],
        );
        let state = build_state(vec![(post, "file:///post.py")]);
        let ascii = render_schema(&state, "ascii");
        assert!(ascii.contains("[PK,NN]"), "id should have PK,NN");
        assert!(ascii.contains("[FK,NN]"), "author_id should have FK,NN");
        assert!(ascii.contains("[UQ,NN]"), "slug should have UQ,NN");
        assert!(
            ascii.contains("body: str\n") || ascii.contains("body: str "),
            "body has no flags"
        );
    }

    #[test]
    fn req_schema_07_mermaid_markers() {
        let model = mk_model(
            "User",
            "users",
            vec![
                mk_col("id", MappedType::Int, true, None, false, false, 1),
                mk_col("email", MappedType::Str, false, None, true, false, 2),
            ],
            vec![],
        );
        let state = build_state(vec![(model, "file:///user.py")]);
        let mmd = render_schema(&state, "mermaid");
        assert!(mmd.contains("int id PK"), "id should have PK");
        assert!(mmd.contains("string email UK"), "email should have UK");
    }

    #[test]
    fn req_schema_07_mermaid_m2m_cardinality() {
        let post = mk_model(
            "Post",
            "posts",
            vec![mk_col("id", MappedType::Int, true, None, false, false, 1)],
            vec![mk_rel("tags", "Tag", true, Some("post_tags"), 5)],
        );
        let tag = mk_model(
            "Tag",
            "tags",
            vec![mk_col("id", MappedType::Int, true, None, false, false, 1)],
            vec![],
        );
        let state = build_state(vec![(post, "file:///post.py"), (tag, "file:///tag.py")]);
        let mmd = render_schema(&state, "mermaid");
        assert!(mmd.contains("}o--o{"), "m2m cardinality glyph");
    }

    #[test]
    fn req_schema_07_ascii_m2m_label() {
        let post = mk_model(
            "Post",
            "posts",
            vec![mk_col("id", MappedType::Int, true, None, false, false, 1)],
            vec![mk_rel("tags", "Tag", true, Some("post_tags"), 5)],
        );
        let tag = mk_model(
            "Tag",
            "tags",
            vec![mk_col("id", MappedType::Int, true, None, false, false, 1)],
            vec![],
        );
        let state = build_state(vec![(post, "file:///post.py"), (tag, "file:///tag.py")]);
        let ascii = render_schema(&state, "ascii");
        assert!(ascii.contains("list[Tag] (m2m)"), "m2m label in ascii");
    }

    // ── REQ-SCHEMA-08: empty/partial workspace ───────────────────────────────

    #[test]
    fn req_schema_08_empty_workspace() {
        let state = WorkspaceState::new();
        assert_eq!(
            render_schema(&state, "ascii"),
            "No SQLAlchemy models found in workspace.\n"
        );
        assert!(render_schema(&state, "mermaid").contains("%% No SQLAlchemy models found"));
        assert!(render_schema(&state, "graphviz").contains("// No SQLAlchemy models found"));
    }

    #[test]
    fn req_schema_08_partial_workspace_omits_unresolved() {
        // Model without table_name should not appear
        let mut no_table = mk_model("Ghost", "ghost_table", vec![], vec![]);
        no_table.table_name = None;
        let resolved = mk_model("User", "users", vec![], vec![]);
        let state = WorkspaceState::new();
        state.update_file(&uri("file:///ghost.py"), vec![no_table]);
        state.update_file(&uri("file:///user.py"), vec![resolved]);
        let ascii = render_schema(&state, "ascii");
        assert!(ascii.contains("User (users)"), "resolved model present");
        assert!(!ascii.contains("Ghost"), "unresolved model absent");
    }

    // ── ASCII foreign keys section ────────────────────────────────────────────

    #[test]
    fn ascii_foreign_keys_section() {
        let post = mk_model(
            "Post",
            "posts",
            vec![
                mk_col("id", MappedType::Int, true, None, false, false, 1),
                mk_col(
                    "author_id",
                    MappedType::Int,
                    false,
                    Some(("users", "id")),
                    false,
                    false,
                    2,
                ),
            ],
            vec![],
        );
        let user = mk_model(
            "User",
            "users",
            vec![mk_col("id", MappedType::Int, true, None, false, false, 1)],
            vec![],
        );
        let state = build_state(vec![(post, "file:///post.py"), (user, "file:///user.py")]);
        let ascii = render_schema(&state, "ascii");
        assert!(ascii.contains("Foreign Keys:"), "FK section header");
        assert!(ascii.contains("Post.author_id"), "FK line");
        assert!(ascii.contains("users.id"), "FK target");
    }

    // ── Unresolved relationship target dropped ────────────────────────────────

    #[test]
    fn unresolved_rel_target_dropped() {
        let post = mk_model(
            "Post",
            "posts",
            vec![mk_col("id", MappedType::Int, true, None, false, false, 1)],
            vec![mk_rel("ghost", "GhostModel", false, None, 5)],
        );
        let state = build_state(vec![(post, "file:///post.py")]);
        let ascii = render_schema(&state, "ascii");
        assert!(
            !ascii.contains("ghost"),
            "unresolved rel dropped from ascii"
        );
        let mmd = render_schema(&state, "mermaid");
        assert!(
            !mmd.contains("GHOSTMODEL"),
            "unresolved rel dropped from mermaid"
        );
    }

    // ── Inherited columns, attribute FKs, mermaid edges ──────────────────────

    #[test]
    fn inherited_columns_are_rendered() {
        let mut user = mk_model("User", "users", vec![], vec![]);
        let mut id = mk_col("id", MappedType::Int, true, None, false, false, 1);
        id.origin = Some(uri("file:///base.py"));
        user.inherited.columns.insert("id".into(), id);
        let state = build_state(vec![(user, "file:///user.py")]);
        assert!(render_schema(&state, "mermaid").contains("int id PK"));
        assert!(render_schema(&state, "ascii").contains("id: int [PK,NN]"));
    }

    #[test]
    fn mermaid_many_to_one_uses_crow_foot_on_the_many_side() {
        let post = mk_model(
            "Post",
            "posts",
            vec![],
            vec![mk_rel("author", "User", false, None, 5)],
        );
        let user = mk_model("User", "users", vec![], vec![]);
        let state = build_state(vec![(post, "file:///post.py"), (user, "file:///user.py")]);
        let mmd = render_schema(&state, "mermaid");
        assert!(mmd.contains("POST }o--|| USER"), "{mmd}");
        assert!(!mmd.contains("||--||"), "{mmd}");
    }

    #[test]
    fn mermaid_bidirectional_pair_renders_one_edge() {
        let mut posts = mk_rel("posts", "Post", true, None, 5);
        posts.back_populates = Some("author".into());
        let mut author = mk_rel("author", "User", false, None, 5);
        author.back_populates = Some("posts".into());
        let user = mk_model("User", "users", vec![], vec![posts]);
        let post = mk_model("Post", "posts", vec![], vec![author]);
        let state = build_state(vec![(post, "file:///post.py"), (user, "file:///user.py")]);
        let mmd = render_schema(&state, "mermaid");
        let edges: Vec<&str> = mmd.lines().filter(|l| l.contains(" : \"")).collect();
        assert_eq!(edges.len(), 1, "{mmd}");
        assert!(edges[0].contains("USER ||--o{ POST"), "{mmd}");
    }

    #[test]
    fn mermaid_attribute_types_are_valid_identifiers() {
        let col = mk_col(
            "meta",
            MappedType::Unknown("dict[str, int]".into()),
            false,
            None,
            false,
            true,
            1,
        );
        let model = mk_model("Doc", "docs", vec![col], vec![]);
        let state = build_state(vec![(model, "file:///doc.py")]);
        let mmd = render_schema(&state, "mermaid");
        assert!(mmd.contains("dict_str_int_ meta"), "{mmd}");
    }

    #[test]
    fn graphviz_draws_attribute_fk_edge() {
        // `ForeignKey(User.id)`: the FK's table half is the class name.
        let post = mk_model(
            "Post",
            "posts",
            vec![mk_col(
                "author_id",
                MappedType::Int,
                false,
                Some(("User", "id")),
                false,
                false,
                2,
            )],
            vec![],
        );
        let user = mk_model(
            "User",
            "users",
            vec![mk_col("id", MappedType::Int, true, None, false, false, 1)],
            vec![],
        );
        let state = build_state(vec![(post, "file:///post.py"), (user, "file:///user.py")]);
        let gv = render_schema(&state, "graphviz");
        assert!(gv.contains("Post -> User [label=\"author_id"), "{gv}");
        assert!(gv.contains("users.id"), "{gv}");
    }

    // ── REQ-SCHEMA-10: scoped schema ─────────────────────────────────────────

    /// A -fk-> B -fk-> C -rel-> D, plus an unrelated E.
    fn chain_state() -> WorkspaceState {
        let id = || mk_col("id", MappedType::Int, true, None, false, false, 1);
        let a = mk_model(
            "A",
            "as_",
            vec![mk_col(
                "b_id",
                MappedType::Int,
                false,
                Some(("bs", "id")),
                false,
                false,
                2,
            )],
            vec![],
        );
        let b = mk_model(
            "B",
            "bs",
            vec![
                id(),
                mk_col(
                    "c_id",
                    MappedType::Int,
                    false,
                    Some(("cs", "id")),
                    false,
                    false,
                    2,
                ),
            ],
            vec![],
        );
        let c = mk_model(
            "C",
            "cs",
            vec![id()],
            vec![mk_rel("d", "D", false, None, 3)],
        );
        let d = mk_model("D", "ds", vec![id()], vec![]);
        let e = mk_model("E", "es", vec![id()], vec![]);
        build_state(vec![
            (a, "file:///a.py"),
            (b, "file:///b.py"),
            (c, "file:///c.py"),
            (d, "file:///d.py"),
            (e, "file:///e.py"),
        ])
    }

    fn ascii_names(state: &WorkspaceState, model: &str, hops: usize) -> Vec<String> {
        let out = render_schema_scoped(state, "ascii", model, hops).unwrap();
        out.lines()
            .filter_map(|l| {
                let t = l.trim_matches(|c: char| c == '\u{2502}' || c == ' ');
                t.strip_suffix(')')
                    .and_then(|t| t.split_once(" ("))
                    .map(|(n, _)| n.to_string())
            })
            .filter(|n| n.chars().all(|c| c.is_ascii_uppercase()))
            .collect()
    }

    #[test]
    fn scoped_hops_zero_is_focus_only() {
        let state = chain_state();
        assert_eq!(ascii_names(&state, "B", 0), vec!["B"]);
        let out = render_schema_scoped(&state, "ascii", "B", 0).unwrap();
        // The FK to C leaves the set and is dropped.
        assert!(!out.contains("Foreign Keys:"), "{out}");
    }

    #[test]
    fn scoped_hops_one_and_two_expand_undirected() {
        let state = chain_state();
        assert_eq!(ascii_names(&state, "B", 1), vec!["A", "B", "C"]);
        assert_eq!(ascii_names(&state, "B", 2), vec!["A", "B", "C", "D"]);
        // Relationship edges count too, in either direction.
        assert_eq!(ascii_names(&state, "D", 1), vec!["C", "D"]);
        // Large hops never reach the unrelated model.
        assert_eq!(ascii_names(&state, "A", 99), vec!["A", "B", "C", "D"]);
    }

    #[test]
    fn scoped_drops_edges_leaving_the_set() {
        let state = chain_state();
        let out = render_schema_scoped(&state, "ascii", "A", 1).unwrap();
        assert!(out.contains("A.b_id"), "{out}");
        assert!(!out.contains("B.c_id"), "{out}");
        let gv = render_schema_scoped(&state, "graphviz", "B", 0).unwrap();
        assert!(!gv.contains("->"), "{gv}");
    }

    #[test]
    fn scoped_unknown_model_is_err() {
        let state = chain_state();
        assert_eq!(
            render_schema_scoped(&state, "mermaid", "Nope", 1),
            Err("model `Nope` not found".to_string())
        );
    }

    #[test]
    fn scoped_model_without_table_is_reported() {
        let mut m = mk_model("Abstract", "x", vec![], vec![]);
        m.table_name = None;
        let state = build_state(vec![(m, "file:///abs.py")]);
        assert_eq!(
            render_schema_scoped(&state, "mermaid", "Abstract", 1),
            Err("model `Abstract` has no resolved table".to_string())
        );
    }

    // ── REQ-SCHEMA-09: migration graph ───────────────────────────────────────

    fn mig(
        rev: &str,
        down: &[&str],
        msg: Option<&str>,
        deps: &[&str],
    ) -> crate::alembic::MigrationFile {
        crate::alembic::MigrationFile {
            revision: Some(rev.to_string()),
            down_revision: match down {
                [] => DownRevision::None,
                [one] => DownRevision::Single((*one).to_string()),
                many => DownRevision::Multiple(many.iter().map(|s| (*s).to_string()).collect()),
            },
            message: msg.map(str::to_string),
            revision_range: None,
            down_revision_range: None,
            branch_labels: Vec::new(),
            depends_on: deps.iter().map(|s| (*s).to_string()).collect(),
            op_calls: vec![],
            down_revision_refs: vec![],
            depends_on_refs: vec![],
        }
    }

    fn graph_for(migs: Vec<crate::alembic::MigrationFile>) -> String {
        let state = WorkspaceState::new();
        for m in migs {
            let u = uri(&format!(
                "file:///versions/{}.py",
                m.revision.clone().unwrap_or_default()
            ));
            state.update_migration(&u, m);
        }
        render_migration_graph(&state)
    }

    #[test]
    fn migration_graph_linear_chain() {
        let out = graph_for(vec![
            mig("0002", &["0001"], Some("add \"posts\""), &[]),
            mig("0001", &[], Some("init"), &[]),
        ]);
        let expected = [
            "flowchart RL",
            "    classDef base fill:#CCE5FF,stroke:#4A90D9,color:#004085",
            "    classDef rev fill:#D4EDDA,stroke:#28A745,color:#155724",
            "    classDef head fill:#FFF3CD,stroke:#FFC107,color:#333",
            "    classDef warn fill:#F8D7DA,stroke:#DC3545,color:#721C24",
            "    r0001[\"0001\\ninit\\n(base)\"]:::base",
            "    r0002[\"0002\\nadd #quot;posts#quot;\\n(head)\"]:::head",
            "    r0002 --> r0001",
            "",
        ]
        .join("\n");
        assert_eq!(out, expected);
    }

    #[test]
    fn migration_graph_branch_marks_two_heads_and_branch_point() {
        let out = graph_for(vec![
            mig("a", &[], None, &[]),
            mig("b", &["a"], None, &[]),
            mig("c", &["a"], None, &[]),
        ]);
        assert!(
            out.contains("ra[\"a\\n(base · branch point)\"]:::base"),
            "{out}"
        );
        assert!(out.contains("rb[\"b\\n(head ⚠)\"]:::warn"), "{out}");
        assert!(out.contains("rc[\"c\\n(head ⚠)\"]:::warn"), "{out}");
        assert!(out.contains("    rb --> ra\n    rc --> ra\n"), "{out}");
    }

    #[test]
    fn migration_graph_merge_depends_on_and_missing_parent() {
        let out = graph_for(vec![
            mig("a", &[], None, &[]),
            mig("b", &["a"], None, &[]),
            mig("c", &["a"], None, &[]),
            mig("m", &["b", "c"], Some("merge"), &["z-9"]),
        ]);
        assert!(
            out.contains("rm[\"m\\nmerge\\n(head · merge)\"]:::head"),
            "{out}"
        );
        assert!(out.contains("rb[\"b\"]:::rev"), "{out}");
        assert!(out.contains("mz_9[\"z-9\\n(missing)\"]:::warn"), "{out}");
        assert!(
            out.contains("    rm --> rb\n    rm --> rc\n    rm -.->|depends_on| mz_9\n"),
            "{out}"
        );
    }

    #[test]
    fn migration_graph_empty_and_deterministic() {
        let out = graph_for(vec![]);
        assert!(
            out.ends_with("    empty[\"no migrations indexed\"]\n"),
            "{out}"
        );
        let migs = || vec![mig("b", &["a"], None, &[]), mig("a", &[], None, &[])];
        assert_eq!(graph_for(migs()), graph_for(migs()));
    }
}
