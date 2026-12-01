/// F04 — Context-aware hover cards for SQLAlchemy and Alembic constructs.
///
/// Returns `None` (null response) for non-SQLAlchemy symbols so the companion
/// Python LSP can answer generic Python hover (REQ-HOV-09, constitution P5).
use tower_lsp_server::ls_types::{
    Hover, HoverContents, MarkupContent, MarkupKind, Position, Range, Uri,
};

use crate::{
    model::types::{Column, ForeignKeyRef, Model, Relationship},
    state::WorkspaceState,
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

fn column_card(model: &Model, col_name: &str, state: &WorkspaceState) -> String {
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
    md.push_str(&format!("| table | `{}` |\n", table));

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
    md.push_str(&format!("| type | `{}` |\n", mapped));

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
    let in_index: Vec<String> = model
        .table_args
        .iter()
        .filter(|ta| ta.columns.iter().any(|c| c == col_name))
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
    if let Some(ref fk) = col.foreign_key {
        let resolved = state.resolve_fk_target(fk);
        let target_line = match &resolved {
            Some((_, tm, tc)) => {
                let tbl = tm.table_name.as_deref().unwrap_or(&tm.name);
                let (db, attr) = match tc {
                    Some(c) => (c.db_name().to_string(), c.name.clone()),
                    None => (fk.column.clone(), fk.column.clone()),
                };
                let missing = if tc.is_none() {
                    " *(column not found)*"
                } else {
                    ""
                };
                format!("→ `{}.{}` ({}.{}){}", tbl, db, tm.name, attr, missing)
            }
            None => format!("→ `{}.{}` *(target not in workspace)*", fk.table, fk.column),
        };
        md.push_str(&format!("| foreign | {} |\n", target_line));

        // Relationships that ride on this FK
        if let Some((_, tm, _)) = &resolved {
            let backing: Vec<String> = ordered_relationships(model)
                .into_iter()
                .filter(|rel| rel.target_model == tm.name)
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

    // Used-by: FKs from models (including this one) pointing at this column, plus the
    // relationships that target this model. Sorted and de-duplicated.
    if col.args.primary_key || col.args.unique {
        let db_name = col.db_name();
        let mut fk_lines: Vec<String> = Vec::new();
        let mut rel_lines: Vec<String> = Vec::new();
        for entry in state.file_models.iter() {
            for other_model in entry.value().iter() {
                let mut points_here = false;
                for other_col in other_model.all_columns() {
                    if other_model.name == model.name && other_col.name == col_name {
                        continue;
                    }
                    let Some(fk) = &other_col.foreign_key else {
                        continue;
                    };
                    let fk_table = fk.table.rsplit('.').next().unwrap_or(&fk.table);
                    if (fk_table == table || fk_table == model.name)
                        && (fk.column == col_name || fk.column == db_name)
                    {
                        points_here = true;
                        fk_lines.push(format!(
                            "FK  `{}.{}` → `{}.{}`",
                            other_model
                                .table_name
                                .as_deref()
                                .unwrap_or(&other_model.name),
                            other_col.db_name(),
                            table,
                            db_name
                        ));
                    }
                }
                if points_here {
                    for rel in ordered_relationships(other_model) {
                        if rel.target_model == model.name {
                            let bp = rel.back_populates.as_deref().unwrap_or("?");
                            rel_lines.push(format!(
                                "rel `{}.{}` ↔ `{}.{}`",
                                other_model.name, rel.name, model.name, bp
                            ));
                        }
                    }
                }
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
        Some((target_uri, tm, tc)) => {
            let tbl = tm.table_name.as_deref().unwrap_or(&tm.name);
            let (db, attr) = match &tc {
                Some(c) => (c.db_name().to_string(), c.name.clone()),
                None => (column.clone(), column.clone()),
            };
            md.push_str(&format!("→ `{}.{}` ({}.{})\n", tbl, db, tm.name, attr));
            if tc.is_none() {
                md.push_str(&format!(
                    "\n*Column `{}` not found on `{}`.*\n",
                    column, tm.name
                ));
            }
            md.push_str(&format!("\nDefined in `{}`", target_uri.as_str()));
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

fn cardinality(rel: &Relationship) -> String {
    if let Some(ref sec) = rel.secondary {
        format!("list[{}] (m2m via `{}`)", rel.target_model, sec)
    } else if rel.is_list {
        format!("list[{}]", rel.target_model)
    } else {
        format!("→ {}", rel.target_model)
    }
}

fn relationship_card(model: &Model, rel_name: &str, state: &WorkspaceState) -> String {
    let rel = match model.relationship(rel_name) {
        Some(r) => r,
        None => return String::new(),
    };

    let mut md = format!("**{}.{}** *(relationship)*\n\n---\n", model.name, rel_name);
    md.push_str("| | |\n|---|---|\n");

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

    md
}

fn back_populates_card(target_model: &str, counterpart: &str, state: &WorkspaceState) -> String {
    let not_found = || {
        format!(
            "**back_populates** `\"{}\"`\n\n*Target model `{}` not found in workspace.*",
            counterpart, target_model
        )
    };
    let Some((_, target)) = state.find_model(target_model) else {
        return not_found();
    };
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

/// Return a hover card for the construct at `pos`, or `None` (REQ-HOV-09).
pub fn provide_hover(uri: &Uri, pos: Position, state: &WorkspaceState) -> Option<Hover> {
    // ── Model-file dispatch: sub-ranges take precedence over model name ─────
    if let Some(models) = state.file_models.get(uri).map(|fm| fm.clone()) {
        for model in &models {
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
            }

            // 2. Test FK-string ranges inside columns (more specific than column name).
            // Attribute-form FKs (`ForeignKey(User.id)`) are left to the identifier
            // dispatch below, which shows the model / column card for the word under the cursor.
            for col in model.columns.values() {
                if let Some(ref fk) = col.foreign_key {
                    if pos_in(pos, fk.range) {
                        if !state.table_index.contains_key(&fk.table)
                            && state.find_model(&fk.table).is_some()
                        {
                            continue;
                        }
                        return Some(hover_response(fk_string_card(fk, state), fk.range));
                    }
                }
            }

            // 3. Test column name ranges
            for (col_name, col) in &model.columns {
                if pos_in(pos, col.name_range) {
                    let md = column_card(model, col_name, state);
                    if md.is_empty() {
                        continue;
                    }
                    return Some(hover_response(md, col.name_range));
                }
            }

            // 4. Test relationship name ranges
            for (rel_name, rel) in &model.relationships {
                if pos_in(pos, rel.name_range) {
                    let md = relationship_card(model, rel_name, state);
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
            if let Some((_, owner_model)) = state.find_model(owner) {
                let md = if owner_model.column(&ident).is_some() {
                    column_card(&owner_model, &ident, state)
                } else {
                    relationship_card(&owner_model, &ident, state)
                };
                if md.is_empty() {
                    return None;
                }
                return Some(hover_response(md, ident_range));
            }
        }
    }

    let (_, model) = state.find_model(&ident)?;
    Some(hover_response(model_card(&model, state), ident_range))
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
        };
        let col = Column {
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
        };
        let col = Column {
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
        };
        let col = Column {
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
    fn two_models_same_file_dispatch_returns_correct_card() {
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
    fn hover_model_name_in_router_file_returns_card() {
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
    fn hover_model_name_in_model_file_fallback_returns_card() {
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
    fn hover_on_non_model_identifier_in_router_file_returns_none() {
        let state = WorkspaceState::new();
        let router_uri = uri("file:///router.py");
        let router_src = "def handle(request):\n    pass\n";
        state
            .file_sources
            .insert(router_uri.clone(), router_src.to_string());
        assert!(provide_hover(&router_uri, pos(0, 4), &state).is_none());
    }

    #[test]
    fn word_at_does_not_panic_mid_multibyte_char() {
        // "х" (Cyrillic) occupies bytes 2..4; character=3 lands inside it.
        let src = "x х y";
        let _ = word_at(src, pos(0, 3));
    }

    #[test]
    fn word_at_after_multibyte_separator() {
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
    fn hov_attribute_fk_hover_shows_column_card() {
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
    fn hov_attribute_expr_in_order_by_shows_column_card() {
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
    fn hov_fk_target_not_in_workspace_vs_resolved_attribute() {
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
        });
        let md = column_card(&post, "author_id", &state);
        assert!(!md.contains("not in workspace"), "{md}");
        assert!(md.contains("User.id"), "{md}");
    }

    #[test]
    fn hov_word_in_comment_or_string_does_not_hover() {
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
    fn hov_model_card_real_bases_order_cap_and_inherited() {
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
    fn hov_used_by_includes_self_reference_without_duplicates() {
        let mut node = simple_model("Node", "nodes", "id");
        node.columns.get_mut("id").unwrap().args.primary_key = true;
        for (n, line) in [("parent_id", 6), ("alt_id", 7)] {
            let mut c = mk_col(n, line);
            c.foreign_key = Some(ForeignKeyRef {
                table: "nodes".into(),
                column: "id".into(),
                raw_text: "nodes.id".into(),
                range: rng(line, 20, line, 30),
            });
            node.columns.insert(n.into(), c);
        }
        let mut rel = mk_rel("children", "Node", 8);
        rel.back_populates = Some("parent".into());
        node.relationships.insert("children".into(), rel);
        let state = WorkspaceState::new();
        state.update_file(&uri("file:///node.py"), vec![node.clone()]);
        let md = column_card(&node, "id", &state);
        assert!(md.contains("`nodes.parent_id` → `nodes.id`"), "{md}");
        assert!(md.contains("`nodes.alt_id` → `nodes.id`"), "{md}");
        assert_eq!(md.matches("rel `Node.children`").count(), 1, "{md}");
    }

    #[test]
    fn hov_column_card_rows_comment_server_default_and_relationship_uselist() {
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
        let md = column_card(&model, "email", &state);
        assert!(md.contains("`email_addr` ← aliased"), "{md}");
        assert!(md.contains("| comment | login address |"), "{md}");
        assert!(md.contains("| server_default | `''` |"), "{md}");
        let md = relationship_card(&model, "profile", &state);
        assert!(md.contains("| uselist | `false` |"), "{md}");
    }

    #[test]
    fn hov_back_populates_counterpart_inherited_with_secondary() {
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
}
