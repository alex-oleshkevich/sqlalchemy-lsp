use std::collections::HashMap;

use tower_lsp_server::ls_types::{
    Position, PrepareRenameResponse, Range, TextEdit, Uri, WorkspaceEdit,
};

use tree_sitter::{Node, Tree};

use crate::{
    model::types::{Column, Model, Range as MRange, Relationship},
    state::WorkspaceState,
};

// ── Helpers ───────────────────────────────────────────────────────────────────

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

fn pos_in(pos: Position, r: crate::model::types::Range) -> bool {
    let after =
        pos.line > r.start_line || (pos.line == r.start_line && pos.character >= r.start_col);
    let before = pos.line < r.end_line || (pos.line == r.end_line && pos.character <= r.end_col);
    after && before
}

/// Detect the quote character used at the given byte offset in source.
fn quote_char_at(source: &str, line: u32, col: u32) -> char {
    source
        .lines()
        .nth(line as usize)
        .and_then(|l| l.as_bytes().get(col as usize))
        .and_then(|&b| {
            if b == b'\'' {
                Some('\'')
            } else if b == b'"' {
                Some('"')
            } else {
                None
            }
        })
        .unwrap_or('"')
}

/// Wrap `name` in the same quotes as the source uses at the given position.
fn quoted(source: &str, line: u32, col: u32, name: &str) -> String {
    let q = quote_char_at(source, line, col);
    format!("{q}{name}{q}")
}

// ── Source scanning helpers ───────────────────────────────────────────────────

/// URIs of every indexed model file. Callers fetch each file's models and source as borrowed
/// guards, one file at a time, so no model is cloned and no guard outlives its file.
fn file_uris(state: &WorkspaceState) -> Vec<Uri> {
    state.file_models.iter().map(|e| e.key().clone()).collect()
}

/// Calls `f(file, source, column)` for every column in the workspace — declared, inherited
/// (reported against the file that declares it, `Column::origin`) and declared on mixins —
/// so a site is rewritten in the file it is written in. Duplicates (one mixin column seen
/// through several models) are removed by the final per-file dedupe.
fn for_each_column(state: &WorkspaceState, f: &mut impl FnMut(&Uri, &str, &Column)) {
    for entry in state.file_models.iter() {
        for m in entry.value() {
            for col in m.all_columns() {
                let at = col.origin.as_ref().unwrap_or(entry.key());
                with_source(state, at, |src| f(at, src, col));
            }
        }
    }
    for entry in state.file_mixins.iter() {
        for mx in entry.value() {
            for col in mx.attributes.columns.values() {
                with_source(state, entry.key(), |src| f(entry.key(), src, col));
            }
        }
    }
}

/// Like `for_each_column`, for relationships.
fn for_each_relationship(state: &WorkspaceState, f: &mut impl FnMut(&Uri, &str, &Relationship)) {
    for entry in state.file_models.iter() {
        for m in entry.value() {
            for rel in m
                .relationships
                .values()
                .chain(m.inherited.relationships.values())
            {
                let at = rel.origin.as_ref().unwrap_or(entry.key());
                with_source(state, at, |src| f(at, src, rel));
            }
        }
    }
    for entry in state.file_mixins.iter() {
        for mx in entry.value() {
            for rel in mx.attributes.relationships.values() {
                with_source(state, entry.key(), |src| f(entry.key(), src, rel));
            }
        }
    }
}

fn with_source<R>(state: &WorkspaceState, uri: &Uri, f: impl FnOnce(&str) -> R) -> R {
    let source = state.file_sources.get(uri);
    f(source.as_ref().map_or("", |s| s.as_str()))
}

/// Source text of a single-line range, or None when multi-line / out of bounds.
fn text_at(source: &str, r: MRange) -> Option<&str> {
    if r.start_line != r.end_line {
        return None;
    }
    let line = source.lines().nth(r.start_line as usize)?;
    line.get(r.start_col as usize..r.end_col as usize)
}

fn parse_python(source: &str) -> Option<Tree> {
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&tree_sitter_python::LANGUAGE.into())
        .ok()?;
    parser.parse(source, None)
}

/// Byte-offset span → line/byte-column range.
fn byte_range(source: &str, start: usize, end: usize) -> MRange {
    let pos = |off: usize| {
        let off = off.min(source.len());
        let line = source.as_bytes()[..off]
            .iter()
            .filter(|&&b| b == b'\n')
            .count() as u32;
        let ls = source[..off].rfind('\n').map_or(0, |i| i + 1);
        (line, (off - ls) as u32)
    };
    let (start_line, start_col) = pos(start);
    let (end_line, end_col) = pos(end);
    MRange {
        start_line,
        start_col,
        end_line,
        end_col,
    }
}

/// Spans `(start, end)` of identifiers in `s`.
fn ident_spans(s: &str) -> Vec<(usize, usize)> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_alphabetic() || b[i] == b'_' {
            let st = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            out.push((st, i));
        } else {
            i += 1;
        }
    }
    out
}

/// `Model.col` mentions in `s`: (model_start, model_end, col_start, col_end).
fn model_col_mentions(s: &str) -> Vec<(usize, usize, usize, usize)> {
    let spans = ident_spans(s);
    let mut out = Vec::new();
    for w in spans.windows(2) {
        let (a, b) = w[0];
        let (c, d) = w[1];
        if c == b + 1 && s.as_bytes()[b] == b'.' && !s[..a].ends_with('.') {
            out.push((a, b, c, d));
        }
    }
    out
}

/// Walk `node` depth-first, calling `f` on every node.
fn walk<'t>(node: Node<'t>, f: &mut impl FnMut(Node<'t>)) {
    f(node);
    let mut c = node.walk();
    for child in node.children(&mut c) {
        walk(child, f);
    }
}

/// Call `f(content, content_start_byte)` for the content of every plain string
/// literal at or below `node`.
fn for_each_string(source: &str, node: Node<'_>, f: &mut impl FnMut(&str, usize)) {
    walk(node, &mut |n| {
        if n.kind() != "string" {
            return;
        }
        let mut c = n.walk();
        if n.children(&mut c).any(|k| k.kind() == "interpolation") {
            return;
        }
        let Some(raw) = source.get(n.start_byte()..n.end_byte()) else {
            return;
        };
        let Some(qi) = raw.find(['"', '\'']) else {
            return;
        };
        let q = &raw[qi..];
        let ql = if q.starts_with("\"\"\"") || q.starts_with("\'\'\'") {
            3
        } else {
            1
        };
        if q.len() < ql * 2 {
            return;
        }
        let start = n.start_byte() + qi + ql;
        let end = n.end_byte() - ql;
        if let Some(content) = source.get(start..end) {
            f(content, start);
        }
    });
}

/// Strings inside type annotations (`Mapped["User"]`, `Mapped[list["User"]]`, ...).
fn scan_annotation_strings(source: &str, tree: &Tree, f: &mut impl FnMut(&str, usize)) {
    walk(tree.root_node(), &mut |n| {
        if n.kind() == "type" {
            for_each_string(source, n, f);
        }
    });
}

/// Strings in `foreign_keys=` / `order_by=` / `primaryjoin=` / `secondaryjoin=` arguments
/// of `relationship(...)` calls.
fn scan_relationship_strings(source: &str, tree: &Tree, f: &mut impl FnMut(&str, usize)) {
    walk(tree.root_node(), &mut |n| {
        if n.kind() != "call" {
            return;
        }
        let is_rel = n
            .child_by_field_name("function")
            .and_then(|func| source.get(func.start_byte()..func.end_byte()))
            .is_some_and(|t| t.rsplit('.').next() == Some("relationship"));
        let Some(args) = n.child_by_field_name("arguments") else {
            return;
        };
        if !is_rel {
            return;
        }
        let mut c = args.walk();
        for arg in args.named_children(&mut c) {
            if arg.kind() != "keyword_argument" {
                continue;
            }
            let key = arg
                .child_by_field_name("name")
                .and_then(|k| source.get(k.start_byte()..k.end_byte()))
                .unwrap_or("");
            if !matches!(
                key,
                "foreign_keys" | "order_by" | "primaryjoin" | "secondaryjoin"
            ) {
                continue;
            }
            if let Some(v) = arg.child_by_field_name("value") {
                for_each_string(source, v, f);
            }
        }
    });
}

// ── Dispatch helpers ──────────────────────────────────────────────────────────

enum Cursor<'a> {
    Model(&'a Model),
    Column { model: &'a Model, col_name: &'a str },
    Relationship { model: &'a Model, rel_name: &'a str },
}

fn dispatch(file_models: &[Model], pos: Position) -> Option<Cursor<'_>> {
    for model in file_models {
        if pos_in(pos, model.name_range) {
            return Some(Cursor::Model(model));
        }
        for (col_name, col) in &model.columns {
            if pos_in(pos, col.name_range) {
                return Some(Cursor::Column { model, col_name });
            }
        }
        for (rel_name, rel) in &model.relationships {
            if pos_in(pos, rel.name_range) {
                return Some(Cursor::Relationship { model, rel_name });
            }
        }
    }
    None
}

// ── prepareRename ──────────────────────────────────────────────────────────────

pub fn prepare_rename(
    uri: &Uri,
    pos: Position,
    state: &WorkspaceState,
) -> Option<PrepareRenameResponse> {
    let file_models = state.file_models.get(uri)?;
    match dispatch(&file_models, pos)? {
        Cursor::Model(m) => Some(PrepareRenameResponse::RangeWithPlaceholder {
            range: lsp_range(m.name_range),
            placeholder: m.name.clone(),
        }),
        Cursor::Column { col_name, model } => {
            let col = model.columns.get(col_name)?;
            Some(PrepareRenameResponse::RangeWithPlaceholder {
                range: lsp_range(col.name_range),
                placeholder: col.name.clone(),
            })
        }
        Cursor::Relationship { rel_name, model } => {
            let rel = model.relationships.get(rel_name)?;
            Some(PrepareRenameResponse::RangeWithPlaceholder {
                range: lsp_range(rel.name_range),
                placeholder: rel.name.clone(),
            })
        }
    }
}

// ── compute_rename ────────────────────────────────────────────────────────────

/// What the caret selected, as owned data: the cross-file scans run after the `file_models`
/// guard of the cursor's file is released.
enum Plan {
    Model {
        old_name: String,
    },
    Column {
        old_col_name: String,
        old_table: Option<String>,
        model_name: String,
        implicit_db: bool,
    },
    Relationship {
        old_rel_name: String,
        owning_model: String,
    },
}

/// Builds the rename edit set from model-file constructs only. Migration facts
/// (`migration_files`: `op.*` strings, revision ids) are never consulted, so references to a
/// model or column from migrations are not rewritten (REQ-RN-10 / REQ-ARN-10), also not in a
/// file that is both a model module and a migration.
pub fn compute_rename(
    uri: &Uri,
    pos: Position,
    new_name: &str,
    state: &WorkspaceState,
) -> Option<WorkspaceEdit> {
    let mut changes: HashMap<Uri, Vec<TextEdit>> = HashMap::new();

    let edit = |changes: &mut HashMap<Uri, Vec<TextEdit>>,
                file_uri: Uri,
                r: crate::model::types::Range,
                new_text: String| {
        changes.entry(file_uri).or_default().push(TextEdit {
            range: lsp_range(r),
            new_text,
        });
    };

    // Declaration edits and the owned facts the scans need, under the cursor file's guard.
    let plan = {
        let file_models = state.file_models.get(uri)?;
        match dispatch(&file_models, pos)? {
            Cursor::Model(model) => {
                edit(
                    &mut changes,
                    uri.clone(),
                    model.name_range,
                    new_name.to_string(),
                );
                Plan::Model {
                    old_name: model.name.clone(),
                }
            }
            Cursor::Column { model, col_name } => {
                let col = model.columns.get(col_name)?;
                // `__table_args__` and FK strings name the DATABASE column; they only follow
                // the attribute when no explicit DB name was given.
                let implicit_db = col.db_name() == col.name;

                edit(
                    &mut changes,
                    uri.clone(),
                    col.name_range,
                    new_name.to_string(),
                );

                if implicit_db {
                    let own_source = state.file_sources.get(uri);
                    let own_source: &str = own_source.as_ref().map_or("", |s| s.as_str());
                    for arg in &model.table_args {
                        if arg.kind == "CheckConstraint" {
                            continue;
                        }
                        for (c, r) in arg.columns.iter().zip(&arg.column_ranges) {
                            if *c == col.name {
                                let new_text =
                                    quoted(own_source, r.start_line, r.start_col, new_name);
                                edit(&mut changes, uri.clone(), *r, new_text);
                            }
                        }
                    }
                }
                Plan::Column {
                    old_col_name: col.name.clone(),
                    old_table: model.table_name.clone(),
                    model_name: model.name.clone(),
                    implicit_db,
                }
            }
            Cursor::Relationship { model, rel_name } => {
                let rel = model.relationships.get(rel_name)?;
                edit(
                    &mut changes,
                    uri.clone(),
                    rel.name_range,
                    new_name.to_string(),
                );
                Plan::Relationship {
                    old_rel_name: rel.name.clone(),
                    owning_model: model.name.clone(),
                }
            }
        }
    };

    match plan {
        // ── Model rename ──────────────────────────────────────────────────────
        // Rewrites class-name references only: the declaration, attribute FKs
        // (`ForeignKey(User.id)`), explicit relationship targets, forward-ref
        // annotation strings and `Model.col` mentions in relationship strings.
        // Table-name FK strings and `__tablename__` are never touched.
        Plan::Model { old_name } => {
            for_each_column(state, &mut |at, source, col| {
                let Some(fk) = &col.foreign_key else {
                    return;
                };
                if fk.table == old_name
                    && text_at(source, fk.range)
                        .is_some_and(|t| t == format!("{old_name}.{}", fk.column))
                {
                    let r = MRange {
                        end_col: fk.range.start_col + old_name.len() as u32,
                        end_line: fk.range.start_line,
                        ..fk.range
                    };
                    edit(&mut changes, at.clone(), r, new_name.to_string());
                }
            });
            for_each_relationship(state, &mut |at, source, rel| {
                let Some(target_range) = rel.target_range else {
                    return;
                };
                let Some(text) = text_at(source, target_range) else {
                    return;
                };
                let new_text = match text.chars().next() {
                    Some(q @ ('"' | '\'')) if text.len() >= 2 => {
                        if text[1..text.len() - 1] != *old_name {
                            return;
                        }
                        format!("{q}{new_name}{q}")
                    }
                    _ => {
                        if text != old_name {
                            return;
                        }
                        new_name.to_string()
                    }
                };
                edit(&mut changes, at.clone(), target_range, new_text);
            });
            for ref_uri in file_uris(state) {
                let source = state.file_sources.get(&ref_uri);
                let source: &str = source.as_ref().map_or("", |s| s.as_str());
                let Some(tree) = parse_python(source) else {
                    continue;
                };
                scan_annotation_strings(source, &tree, &mut |content, start| {
                    for (a, b) in ident_spans(content) {
                        if content[a..b] == *old_name && !content[..a].ends_with('.') {
                            let r = byte_range(source, start + a, start + b);
                            edit(&mut changes, ref_uri.clone(), r, new_name.to_string());
                        }
                    }
                });
                scan_relationship_strings(source, &tree, &mut |content, start| {
                    for (a, b, _, _) in model_col_mentions(content) {
                        if content[a..b] == *old_name {
                            let r = byte_range(source, start + a, start + b);
                            edit(&mut changes, ref_uri.clone(), r, new_name.to_string());
                        }
                    }
                });
            }
        }

        // ── Column rename ─────────────────────────────────────────────────────
        Plan::Column {
            old_col_name,
            old_table,
            model_name,
            implicit_db,
        } => {
            for_each_column(state, &mut |at, source, c| {
                let Some(ref fk) = c.foreign_key else {
                    return;
                };
                if fk.column != old_col_name {
                    return;
                }
                let Some(text) = text_at(source, fk.range) else {
                    return;
                };
                let is_string = text.starts_with(['"', '\'']);
                let applies = if is_string {
                    implicit_db
                        && old_table.as_deref().is_some_and(|t| {
                            fk.table == t || fk.table.rsplit('.').next().is_some_and(|x| x == t)
                        })
                } else {
                    fk.table == model_name
                };
                if !applies {
                    return;
                }
                let Some(dot) = text.rfind('.') else {
                    return;
                };
                if !text[dot + 1..].starts_with(&old_col_name) {
                    return;
                }
                let start = fk.range.start_col + dot as u32 + 1;
                let r = MRange {
                    start_line: fk.range.start_line,
                    start_col: start,
                    end_line: fk.range.start_line,
                    end_col: start + old_col_name.len() as u32,
                };
                edit(&mut changes, at.clone(), r, new_name.to_string());
            });
            for ref_uri in file_uris(state) {
                let source = state.file_sources.get(&ref_uri);
                let source: &str = source.as_ref().map_or("", |s| s.as_str());
                let Some(tree) = parse_python(source) else {
                    continue;
                };
                scan_relationship_strings(source, &tree, &mut |content, start| {
                    for (a, b, c, d) in model_col_mentions(content) {
                        if content[a..b] == *model_name && content[c..d] == *old_col_name {
                            let r = byte_range(source, start + c, start + d);
                            edit(&mut changes, ref_uri.clone(), r, new_name.to_string());
                        }
                    }
                });
            }
        }

        // ── Relationship rename ───────────────────────────────────────────────
        // back_populates counterparts
        Plan::Relationship {
            old_rel_name,
            owning_model,
        } => {
            for_each_relationship(state, &mut |at, source, r| {
                if r.target_model == owning_model
                    && r.back_populates.as_deref() == Some(&old_rel_name)
                {
                    if let Some(bp_range) = r.back_populates_range {
                        let new_text =
                            quoted(source, bp_range.start_line, bp_range.start_col, new_name);
                        edit(&mut changes, at.clone(), bp_range, new_text);
                    }
                }
            });
        }
    }

    if changes.is_empty() {
        return None;
    }
    for edits in changes.values_mut() {
        edits.sort_by_key(|e| (e.range.start.line, e.range.start.character));
        edits.dedup_by(|a, b| a.range == b.range);
    }
    Some(WorkspaceEdit::new(changes))
}

// ── Unit tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::types::{Column, ColumnArgs, ForeignKeyRef, MappedType, Range, Relationship};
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

    fn fk_col(
        name: &str,
        name_rng: Range,
        fk_table: &str,
        fk_col_name: &str,
        fk_rng: Range,
    ) -> Column {
        Column {
            table_key: None,
            name: name.to_string(),
            key: None,
            mapped_type: MappedType::Int,
            args: ColumnArgs::default(),
            foreign_key: Some(ForeignKeyRef {
                table: fk_table.to_string(),
                column: fk_col_name.to_string(),
                raw_text: format!("{fk_table}.{fk_col_name}"),
                range: fk_rng,
                halves: None,
                attribute: false,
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

    fn simple_model(
        name: &str,
        table: Option<&str>,
        name_rng: Range,
    ) -> crate::model::types::Model {
        crate::model::types::Model {
            name: name.to_string(),
            table_name: table.map(|t| t.to_string()),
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

    fn target_rel(name: &str, target: &str, name_rng: Range, target_rng: Range) -> Relationship {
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
            target_range: Some(target_rng),
            back_populates_range: None,
            cascade_range: None,
            primaryjoin: None,
            secondaryjoin: None,
            order_by: None,
            origin: None,
            string_kwargs: Vec::new(),
        }
    }

    // ── REQ-RN-01: prepareRename returns range + placeholder ──────────────────

    #[test]
    fn req_rn_01_prepare_rename_on_model() {
        let state = WorkspaceState::new();
        let u = uri("file:///user.py");
        let user = simple_model("User", Some("users"), rng(0, 6, 0, 10));
        state.update_file(&u, vec![user]);

        let resp = prepare_rename(&u, pos(0, 7), &state).unwrap();
        match resp {
            PrepareRenameResponse::RangeWithPlaceholder { range, placeholder } => {
                assert_eq!(placeholder, "User");
                assert_eq!(range.start.line, 0);
            }
            _ => panic!("expected RangeWithPlaceholder"),
        }
    }

    // ── REQ-RN-02: prepareRename returns None on plain Python ─────────────────

    #[test]
    fn req_rn_02_prepare_rename_no_symbol() {
        let state = WorkspaceState::new();
        let u = uri("file:///plain.py");
        assert!(prepare_rename(&u, pos(0, 5), &state).is_none());
    }

    /// Range of the `nth` (0-based) occurrence of `needle` in `src` (single-line needles).
    fn find_rng(src: &str, needle: &str, nth: usize) -> Range {
        let off = src.match_indices(needle).nth(nth).expect("needle").0;
        let line = src[..off].matches('\n').count() as u32;
        let ls = src[..off].rfind('\n').map_or(0, |i| i + 1);
        let c = (off - ls) as u32;
        rng(line, c, line, c + needle.len() as u32)
    }

    /// Apply single-line edits to `src`.
    fn apply(src: &str, edits: &[TextEdit]) -> String {
        let mut lines: Vec<String> = src.lines().map(String::from).collect();
        let mut es: Vec<&TextEdit> = edits.iter().collect();
        es.sort_by_key(|e| (e.range.start.line, e.range.start.character));
        for e in es.iter().rev() {
            assert_eq!(e.range.start.line, e.range.end.line);
            let l = &mut lines[e.range.start.line as usize];
            l.replace_range(
                e.range.start.character as usize..e.range.end.character as usize,
                &e.new_text,
            );
        }
        lines.join("\n") + "\n"
    }

    const CLASS_SRC: &str = "class User(Base):
    __tablename__ = \"users\"
    id = mapped_column(Integer)
class Post(Base):
    __tablename__ = \"posts\"
    user_id = mapped_column(ForeignKey(\"users.id\"))
    owner_id = mapped_column(ForeignKey(User.id))
    author: Mapped[\"User\"] = relationship(\"User\", foreign_keys=\"[Post.user_id]\", order_by=\"User.id\")
";

    fn class_state() -> (WorkspaceState, Uri) {
        let state = WorkspaceState::new();
        let u = uri("file:///m.py");
        let user = simple_model("User", Some("users"), find_rng(CLASS_SRC, "User", 0));
        let mut post = simple_model("Post", Some("posts"), find_rng(CLASS_SRC, "Post", 0));
        post.columns.insert(
            "user_id".into(),
            fk_col(
                "user_id",
                find_rng(CLASS_SRC, "user_id", 0),
                "users",
                "id",
                find_rng(CLASS_SRC, "\"users.id\"", 0),
            ),
        );
        post.columns.insert(
            "owner_id".into(),
            fk_col(
                "owner_id",
                find_rng(CLASS_SRC, "owner_id", 0),
                "User",
                "id",
                find_rng(CLASS_SRC, "User.id)", 0).clone_with_len(7),
            ),
        );
        post.relationships.insert(
            "author".into(),
            target_rel(
                "author",
                "User",
                find_rng(CLASS_SRC, "author", 0),
                find_rng(CLASS_SRC, "\"User\"", 1),
            ),
        );
        state.update_file(&u, vec![user, post]);
        state.file_sources.insert(u.clone(), CLASS_SRC.to_string());
        (state, u)
    }

    trait WithLen {
        fn clone_with_len(self, n: u32) -> Range;
    }
    impl WithLen for Range {
        fn clone_with_len(self, n: u32) -> Range {
            Range {
                end_col: self.start_col + n,
                ..self
            }
        }
    }

    // ── REQ-RN-03: model rename rewrites class-name references only ───────────

    #[test]
    fn req_rn_03_model_rename_rewrites_only_class_references() {
        let (state, u) = class_state();
        let edit = compute_rename(&u, pos(0, 7), "Account", &state).unwrap();
        let edits = &edit.changes.unwrap()[&u];
        let out = apply(CLASS_SRC, edits);
        let expected = CLASS_SRC
            .replace("class User(", "class Account(")
            .replace("ForeignKey(User.id)", "ForeignKey(Account.id)")
            .replace("Mapped[\"User\"]", "Mapped[\"Account\"]")
            .replace("relationship(\"User\"", "relationship(\"Account\"")
            .replace("order_by=\"User.id\"", "order_by=\"Account.id\"");
        assert_eq!(out, expected);
        assert!(out.contains("\"users.id\"") && out.contains("__tablename__ = \"users\""));
    }

    // ── REQ-RN-05: column rename ───────────────────────────────────────────────

    const COL_SRC: &str = "class Account(Base):
    __tablename__ = \"accounts\"
    id = mapped_column(Integer, primary_key=True)
class Order(Base):
    __tablename__ = \"orders\"
    __table_args__ = (Index(\"ix_a\", \"account_id\"),)
    account_id = mapped_column(ForeignKey(Account.id))
    backup_id = mapped_column(ForeignKey(\"accounts.id\"))
    account = relationship(\"Account\", primaryjoin=\"Account.id == Order.account_id\")
";

    fn col_state(account_key: Option<&str>) -> (WorkspaceState, Uri) {
        let state = WorkspaceState::new();
        let u = uri("file:///m.py");
        let mut id = simple_col("id", find_rng(COL_SRC, "id", 0).clone_with_len(2));
        id.key = account_key.map(String::from);
        let mut account =
            simple_model("Account", Some("accounts"), find_rng(COL_SRC, "Account", 0));
        account.columns.insert("id".into(), id);
        let mut order = simple_model("Order", Some("orders"), find_rng(COL_SRC, "Order", 0));
        let acc_id_rng = find_rng(COL_SRC, "account_id", 1);
        order.columns.insert(
            "account_id".into(),
            fk_col(
                "account_id",
                acc_id_rng,
                "Account",
                "id",
                find_rng(COL_SRC, "Account.id", 0),
            ),
        );
        order.columns.insert(
            "backup_id".into(),
            fk_col(
                "backup_id",
                find_rng(COL_SRC, "backup_id", 0),
                "accounts",
                "id",
                find_rng(COL_SRC, "\"accounts.id\"", 0),
            ),
        );
        order.table_args.push(crate::model::types::TableArg {
            kind: "Index".into(),
            columns: vec!["account_id".into()],
            column_ranges: vec![find_rng(COL_SRC, "\"account_id\"", 0)],
            full_range: find_rng(COL_SRC, "Index(", 0),
            name: None,
            name_range: None,
            referred_columns: vec![],
        });
        state.update_file(&u, vec![account, order]);
        state.file_sources.insert(u.clone(), COL_SRC.to_string());
        (state, u)
    }

    #[test]
    fn req_rn_05_column_rename_rewrites_fk_attribute_string_and_joins() {
        let (state, u) = col_state(None);
        let line = find_rng(COL_SRC, "id", 0);
        let edit =
            compute_rename(&u, pos(line.start_line, line.start_col + 1), "uuid", &state).unwrap();
        let out = apply(COL_SRC, &edit.changes.unwrap()[&u]);
        let expected = COL_SRC
            .replace("id = mapped_column(Integer", "uuid = mapped_column(Integer")
            .replace("ForeignKey(Account.id)", "ForeignKey(Account.uuid)")
            .replace("\"accounts.id\"", "\"accounts.uuid\"")
            .replace("Account.id ==", "Account.uuid ==");
        assert_eq!(out, expected);
    }

    #[test]
    fn req_rn_05_explicit_db_name_keeps_fk_string() {
        let (state, u) = col_state(Some("id_db"));
        let line = find_rng(COL_SRC, "id", 0);
        let edit =
            compute_rename(&u, pos(line.start_line, line.start_col), "uuid", &state).unwrap();
        let out = apply(COL_SRC, &edit.changes.unwrap()[&u]);
        assert!(out.contains("\"accounts.id\""), "{out}");
        assert!(out.contains("ForeignKey(Account.uuid)"), "{out}");
    }

    #[test]
    fn req_rn_05_column_rename_updates_table_args_and_joins() {
        let (state, u) = col_state(None);
        let r = find_rng(COL_SRC, "account_id", 1);
        let edit = compute_rename(&u, pos(r.start_line, r.start_col), "acc_id", &state).unwrap();
        let out = apply(COL_SRC, &edit.changes.unwrap()[&u]);
        assert!(out.contains("Index(\"ix_a\", \"acc_id\")"), "{out}");
        assert!(out.contains("Order.acc_id\")"), "{out}");
        assert!(out.contains("    acc_id = mapped_column"), "{out}");
    }

    #[test]
    fn prepare_rename_accepts_caret_at_end_of_identifier() {
        let state = WorkspaceState::new();
        let u = uri("file:///user.py");
        let user = simple_model("User", Some("users"), rng(0, 6, 0, 10));
        state.update_file(&u, vec![user]);
        assert!(prepare_rename(&u, pos(0, 10), &state).is_some());
        assert!(prepare_rename(&u, pos(0, 11), &state).is_none());
    }

    // ── REQ-RN-06: relationship rename rewrites back_populates ────────────────

    #[test]
    fn req_rn_06_relationship_rename_rewrites_back_populates() {
        let state = WorkspaceState::new();

        let user_u = uri("file:///user.py");
        let posts_rel = Relationship {
            name: "posts".to_string(),
            target_model: "Post".to_string(),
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
            name_range: rng(5, 4, 5, 9),
            full_range: rng(5, 0, 5, 50),
            target_range: None,
            back_populates_range: None,
            cascade_range: None,
            primaryjoin: None,
            secondaryjoin: None,
            order_by: None,
            origin: None,
            string_kwargs: Vec::new(),
        };
        let mut user = simple_model("User", Some("users"), rng(0, 6, 0, 10));
        user.relationships.insert("posts".into(), posts_rel);
        state.update_file(&user_u, vec![user]);
        state
            .file_sources
            .insert(user_u.clone(), "class User:\n".to_string());

        let post_u = uri("file:///post.py");
        let bp_rng = rng(6, 30, 6, 38);
        state.file_sources.insert(
            post_u.clone(),
            "    r = relationship(User, back_populates=\"posts\")\n".to_string(),
        );
        let author_rel = bp_rel("author", "User", rng(6, 4, 6, 10), "posts", bp_rng);
        let mut post = simple_model("Post", Some("posts"), rng(0, 6, 0, 10));
        post.relationships.insert("author".into(), author_rel);
        state.update_file(&post_u, vec![post]);

        let edit = compute_rename(&user_u, pos(5, 6), "articles", &state).unwrap();
        let changes = edit.changes.unwrap();

        // Declaration
        let user_edits = changes.get(&user_u).unwrap();
        assert!(user_edits.iter().any(|e| e.new_text == "articles"));

        // back_populates value on Post.author
        let post_edits = changes.get(&post_u).unwrap();
        assert!(post_edits.iter().any(|e| e.new_text.contains("articles")));
    }

    // ── REQ-RN-07: all edits in one WorkspaceEdit ─────────────────────────────

    #[test]
    fn req_rn_07_single_workspace_edit() {
        let state = WorkspaceState::new();
        let u = uri("file:///user.py");
        let user = simple_model("User", Some("users"), rng(0, 6, 0, 10));
        state.update_file(&u, vec![user]);
        state
            .file_sources
            .insert(u.clone(), "class User:\n".to_string());

        let edit = compute_rename(&u, pos(0, 7), "Account", &state).unwrap();
        // One WorkspaceEdit returned (not multiple separate calls)
        assert!(edit.changes.is_some());
    }

    // ── REQ-RN-10 / REQ-ARN-10: migrations are never rewritten ───────────────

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

    const POST_SRC: &str = r#"from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column


class Base(DeclarativeBase):
    pass


class Post(Base):
    __tablename__ = "posts"
    id: Mapped[int] = mapped_column(primary_key=True)
    title: Mapped[str] = mapped_column()
"#;

    const OPS: &str = r#"from alembic import op
import sqlalchemy as sa
revision = "m1"
down_revision = "m0"


def upgrade():
    op.add_column("posts", sa.Column("title", sa.String()))
    op.drop_column("posts", "title")
"#;

    #[test]
    fn req_rn_10_model_and_column_rename_touch_only_model_files() {
        let state = WorkspaceState::new();
        let post = index_py(&state, "file:///post.py", POST_SRC);
        let ops = index_mig(&state, "file:///v/m1.py", OPS);

        let col = compute_rename(&post, at(POST_SRC, "title", 1), "headline", &state).unwrap();
        let col_changes = col.changes.unwrap();
        assert_eq!(col_changes.keys().collect::<Vec<_>>(), vec![&post]);
        assert!(!col_changes.contains_key(&ops));

        let model =
            compute_rename(&post, at(POST_SRC, "Post(Base)", 1), "Article", &state).unwrap();
        let model_changes = model.changes.unwrap();
        assert_eq!(model_changes.keys().collect::<Vec<_>>(), vec![&post]);
        assert!(!model_changes.contains_key(&ops));
    }

    #[test]
    fn req_rn_10_file_that_is_model_and_migration_keeps_op_strings() {
        let state = WorkspaceState::new();
        let src = format!(
            "{POST_SRC}\nrevision = \"b1\"\ndown_revision = \"b0\"\n\n\ndef upgrade():\n    op.add_column(\"posts\", sa.Column(\"title\", sa.String()))\n"
        );
        let both = index_py(&state, "file:///both.py", &src);
        index_mig(&state, "file:///both.py", &src);

        let col = compute_rename(&both, at(&src, "title: Mapped", 1), "headline", &state)
            .unwrap()
            .changes
            .unwrap();
        let edits = &col[&both];
        assert_eq!(edits.len(), 1, "{edits:?}");
        assert_eq!(edits[0].range.start, at(&src, "title: Mapped", 0));
        assert_eq!(edits[0].new_text, "headline");

        let model = compute_rename(&both, at(&src, "Post(Base)", 1), "Article", &state)
            .unwrap()
            .changes
            .unwrap();
        let edits = &model[&both];
        assert_eq!(edits.len(), 1, "{edits:?}");
        assert_eq!(edits[0].range.start, at(&src, "Post(Base)", 0));
    }

    #[test]
    fn req_rn_10_revision_strings_are_not_renameable() {
        let state = WorkspaceState::new();
        let ops = index_mig(&state, "file:///v/m1.py", OPS);
        for needle in ["\"m1\"", "\"m0\""] {
            let p = at(OPS, needle, 2);
            assert!(prepare_rename(&ops, p, &state).is_none());
            assert!(compute_rename(&ops, p, "x", &state).is_none());
        }
        // Nor the table / column strings of an op.
        let p = at(OPS, "add_column(\"posts\"", 14);
        assert!(prepare_rename(&ops, p, &state).is_none());
        assert!(compute_rename(&ops, p, "x", &state).is_none());
    }

    // ── REQ-RN-05/06/08/09: exact edits ──────────────────────────────────────

    const FK_SRC: &str = "from sqlalchemy import ForeignKey
from sqlalchemy.orm import Mapped, mapped_column


class User(Base):
    __tablename__ = \"users\"
    id: Mapped[int] = mapped_column(primary_key=True)
    parent_id: Mapped[int] = mapped_column(ForeignKey(\"users.id\"))


class Post(Base):
    __tablename__ = \"posts\"
    id: Mapped[int] = mapped_column(primary_key=True)
    author_id: Mapped[int] = mapped_column(ForeignKey(\"users.id\"))
    prev_id: Mapped[int] = mapped_column(ForeignKey(\"posts.id\"))
    ghost_id: Mapped[int] = mapped_column(ForeignKey(\"nowhere.id\"))
";

    #[test]
    fn req_rn_05_user_id_rename_rewrites_self_ref_and_user_fks_but_not_other_tables() {
        let state = WorkspaceState::new();
        let u = index_py(&state, "file:///m.py", FK_SRC);
        let edit = compute_rename(&u, at(FK_SRC, "id: Mapped", 1), "uid", &state).unwrap();
        let out = apply(FK_SRC, &edit.changes.unwrap()[&u]);
        let expected = FK_SRC
            .replacen("    id: Mapped", "    uid: Mapped", 1)
            .replace("\"users.id\"", "\"users.uid\"");
        // `posts.id` (another table's `id`) and the unresolvable `nowhere.id` are untouched.
        assert_eq!(out, expected);
        assert!(out.contains("\"posts.id\"") && out.contains("\"nowhere.id\""));
    }

    const MIXIN_SRC: &str = "from sqlalchemy import ForeignKey
from sqlalchemy.orm import Mapped, mapped_column, relationship


class OwnerMixin:
    owner_id: Mapped[int] = mapped_column(ForeignKey(User.id))
    owner: Mapped[\"User\"] = relationship(\"User\", back_populates=\"items\")
";
    const ITEM_SRC: &str = "from sqlalchemy.orm import Mapped, mapped_column, relationship


class User(Base):
    __tablename__ = \"users\"
    id: Mapped[int] = mapped_column(primary_key=True)
    items: Mapped[list[\"Item\"]] = relationship(\"Item\", back_populates=\"owner\")


class Item(OwnerMixin, Base):
    __tablename__ = \"items\"
    id: Mapped[int] = mapped_column(primary_key=True)
";

    #[test]
    fn req_rn_03_model_rename_rewrites_sites_inherited_from_a_mixin_in_another_file() {
        let state = WorkspaceState::new();
        let mixin_u = index_py(&state, "file:///mixin.py", MIXIN_SRC);
        let user_u = index_py(&state, "file:///user.py", ITEM_SRC);
        state.link_inheritance();

        let edit = compute_rename(&user_u, at(ITEM_SRC, "User(Base)", 1), "Account", &state)
            .unwrap()
            .changes
            .unwrap();
        // Mixin attributes are seen through the inheriting model and via the mixin itself: each
        // site is rewritten once, in the mixin's file.
        let out = apply(MIXIN_SRC, &edit[&mixin_u]);
        assert_eq!(out, MIXIN_SRC.replace("User", "Account"));
        let own = apply(ITEM_SRC, &edit[&user_u]);
        assert_eq!(own, ITEM_SRC.replacen("class User", "class Account", 1));
    }

    #[test]
    fn req_rn_06_relationship_rename_rewrites_back_populates_inherited_from_mixin() {
        let state = WorkspaceState::new();
        let mixin_u = index_py(&state, "file:///mixin.py", MIXIN_SRC);
        let user_u = index_py(&state, "file:///user.py", ITEM_SRC);
        state.link_inheritance();

        let edit = compute_rename(&user_u, at(ITEM_SRC, "items:", 1), "things", &state)
            .unwrap()
            .changes
            .unwrap();
        assert_eq!(
            apply(MIXIN_SRC, &edit[&mixin_u]),
            MIXIN_SRC.replace("\"items\"", "\"things\"")
        );
        assert_eq!(
            apply(ITEM_SRC, &edit[&user_u]),
            ITEM_SRC.replacen("items:", "things:", 1)
        );
    }

    #[test]
    fn req_rn_09_nothing_is_rewritten_when_no_reference_resolves() {
        let state = WorkspaceState::new();
        let src = "from sqlalchemy import ForeignKey
from sqlalchemy.orm import Mapped, mapped_column


class Lonely(Base):
    __tablename__ = \"lonely\"
    id: Mapped[int] = mapped_column(primary_key=True)
    other_id: Mapped[int] = mapped_column(ForeignKey(\"nowhere.id\"))
";
        let u = index_py(&state, "file:///m.py", src);
        let edit = compute_rename(&u, at(src, "id: Mapped", 1), "uid", &state)
            .unwrap()
            .changes
            .unwrap();
        // Only the declaration moves.
        assert_eq!(
            apply(src, &edit[&u]),
            src.replacen("    id: Mapped", "    uid: Mapped", 1)
        );
    }

    #[test]
    fn req_rn_08_index_is_fresh_after_applying_the_rename() {
        let state = WorkspaceState::new();
        let u = index_py(&state, "file:///m.py", FK_SRC);
        let edit = compute_rename(&u, at(FK_SRC, "id: Mapped", 1), "uid", &state).unwrap();
        let renamed = apply(FK_SRC, &edit.changes.unwrap()[&u]);

        // The editor applied the edit; the file is re-indexed.
        let u = index_py(&state, "file:///m.py", &renamed);

        let (_, user) = state.find_model("User").expect("User still indexed");
        assert!(user.columns.contains_key("uid") && !user.columns.contains_key("id"));
        // The renamed FKs resolve to the new column; nothing resolves to the old one.
        let (_, post) = state.find_model("Post").expect("Post");
        let fk = post.columns["author_id"].foreign_key.clone().expect("fk");
        let (_, _, col) = state.resolve_fk_target(&fk).expect("fk target");
        assert_eq!(col.map(|c| c.name), Some("uid".to_string()));
        assert!(compute_rename(&u, at(&renamed, "uid: Mapped", 1), "id", &state).is_some());
        assert!(!renamed.contains("users.id"));
    }
}
