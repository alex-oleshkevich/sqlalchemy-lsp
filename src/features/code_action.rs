use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tower_lsp_server::ls_types::{
    CodeAction, CodeActionKind, CodeActionOrCommand, CodeActionParams, Diagnostic, NumberOrString,
    Position, Range, TextEdit, Uri, WorkspaceEdit,
};

use tree_sitter::{Node, Point, Tree};

use crate::{
    model::types::{Model, Range as MRange, Relationship},
    state::WorkspaceState,
};

// ── LSP range helpers ─────────────────────────────────────────────────────────

fn lsp_range(r: MRange) -> Range {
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

fn diag_overlaps(diag: &Diagnostic, r: MRange) -> bool {
    let ds = diag.range.start.line;
    let de = diag.range.end.line;
    ds <= r.end_line && de >= r.start_line
}

// ── Text helpers ──────────────────────────────────────────────────────────────

/// Convert "CamelCase" → "camel_case" (from rename.rs, duplicated here to avoid coupling).
fn to_snake_case(s: &str) -> String {
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if ch.is_uppercase() && i != 0 {
            out.push('_');
        }
        out.extend(ch.to_lowercase());
    }
    out
}

/// Detect the quote character at `(line, col)` in `source`.
fn quote_char_at(source: &str, line: u32, col: u32) -> char {
    let bytes = source.as_bytes();
    let mut cur_line = 0u32;
    let mut pos = 0usize;
    while pos < bytes.len() && cur_line < line {
        if bytes[pos] == b'\n' {
            cur_line += 1;
        }
        pos += 1;
    }
    let col_pos = pos + col as usize;
    if col_pos < bytes.len() {
        let b = bytes[col_pos];
        if b == b'\'' { '\'' } else { '"' }
    } else {
        '"'
    }
}

/// Wrap `name` in the detected quote style.
fn quoted(source: &str, line: u32, col: u32, name: &str) -> String {
    let q = quote_char_at(source, line, col);
    format!("{q}{name}{q}")
}

// ── Resolve data ──────────────────────────────────────────────────────────────

/// Opaque data stored in `CodeAction.data` and round-tripped via `codeAction/resolve`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionData {
    pub action_id: String,
    pub uri: String,
    pub model_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rel_name: Option<String>,
}

fn meta_action(
    title: &str,
    kind: CodeActionKind,
    is_preferred: bool,
    diag: Option<Diagnostic>,
    data: ActionData,
) -> CodeAction {
    CodeAction {
        title: title.to_string(),
        kind: Some(kind),
        diagnostics: diag.map(|d| vec![d]),
        edit: None,
        command: None,
        is_preferred: if is_preferred { Some(true) } else { None },
        disabled: None,
        data: Some(serde_json::to_value(&data).unwrap_or(Value::Null)),
    }
}

// ── textDocument/codeAction ───────────────────────────────────────────────────

pub fn provide_code_actions(
    params: &CodeActionParams,
    state: &WorkspaceState,
) -> Vec<CodeActionOrCommand> {
    let uri = &params.text_document.uri;
    let diags = &params.context.diagnostics;

    let mut actions: Vec<CodeActionOrCommand> = Vec::new();

    // Clone out of the DashMap: the loop below calls plan_ca_04,
    // which re-locks file_models via get() on the same shard. Holding this Ref across it
    // deadlocks under a concurrent writer (write-preferring RwLock).
    let file_models = match state.file_models.get(uri).map(|m| m.clone()) {
        Some(m) => m,
        None => return actions,
    };

    // For each reported diagnostic, check if we have a fix
    for diag in diags {
        let code = match &diag.code {
            Some(NumberOrString::String(s)) => s.clone(),
            _ => continue,
        };

        for model in file_models.iter() {
            match code.as_str() {
                // REQ-CA-03: generate __tablename__ (Unsafe)
                "SQLA-W101" if diag_overlaps(diag, model.name_range) => {
                    let table_name = to_snake_case(&model.name) + "s";
                    let title = format!("Add `__tablename__ = \"{table_name}\"`");
                    let data = ActionData {
                        action_id: "CA-03".into(),
                        uri: uri.to_string(),
                        model_name: model.name.clone(),
                        rel_name: None,
                    };
                    actions.push(CodeActionOrCommand::CodeAction(meta_action(
                        &title,
                        CodeActionKind::QUICKFIX,
                        false,
                        Some(diag.clone()),
                        data,
                    )));
                }

                // REQ-CA-04: fix back_populates (Safe)
                "SQLA-W402" | "SQLA-W403" => {
                    for rel in model.relationships.values() {
                        if let Some(bp_range) = rel.back_populates_range {
                            if diag_overlaps(diag, bp_range) {
                                if let Some(plan) = plan_ca_04(uri, &model.name, &rel.name, state) {
                                    let title = match &plan {
                                        Ca04Plan::ThisSide { counterpart } => {
                                            format!("Fix `back_populates` to `{counterpart}`")
                                        }
                                        Ca04Plan::Counterpart {
                                            model, rel, value, ..
                                        } => format!(
                                            "Set `back_populates` of `{model}.{}` to `{value}`",
                                            rel.name
                                        ),
                                    };
                                    let data = ActionData {
                                        action_id: "CA-04".into(),
                                        uri: uri.to_string(),
                                        model_name: model.name.clone(),
                                        rel_name: Some(rel.name.clone()),
                                    };
                                    actions.push(CodeActionOrCommand::CodeAction(meta_action(
                                        &title,
                                        CodeActionKind::QUICKFIX,
                                        true,
                                        Some(diag.clone()),
                                        data,
                                    )));
                                }
                            }
                        }
                    }
                }

                // REQ-CA-09: rewrite cascade to all, delete-orphan (Unsafe)
                "SQLA-W409" => {
                    for rel in model.relationships.values() {
                        if let Some(c_range) = rel.cascade_range {
                            if diag_overlaps(diag, c_range) {
                                let data = ActionData {
                                    action_id: "CA-09".into(),
                                    uri: uri.to_string(),
                                    model_name: model.name.clone(),
                                    rel_name: Some(rel.name.clone()),
                                };
                                actions.push(CodeActionOrCommand::CodeAction(meta_action(
                                    "Rewrite cascade to `all, delete-orphan`",
                                    CodeActionKind::QUICKFIX,
                                    false,
                                    Some(diag.clone()),
                                    data,
                                )));
                            }
                        }
                    }
                }

                _ => {}
            }
        }
    }

    // REQ-CA-06: proactive back_populates refactor (Safe, no diagnostic)
    // Offered when cursor is inside a relationship with no back_populates but counterpart exists
    for model in file_models.iter() {
        for rel in model.relationships.values() {
            if rel.back_populates.is_some() {
                continue;
            }
            if !range_overlaps_lsp(&params.range, rel.full_range) {
                continue;
            }
            if let Some(counterpart) = ca_06_counterpart(model, rel, state) {
                let title = format!("Add `back_populates=\"{counterpart}\"`");
                let data = ActionData {
                    action_id: "CA-06".into(),
                    uri: uri.to_string(),
                    model_name: model.name.clone(),
                    rel_name: Some(rel.name.clone()),
                };
                actions.push(CodeActionOrCommand::CodeAction(meta_action(
                    &title,
                    CodeActionKind::REFACTOR,
                    true,
                    None,
                    data,
                )));
            }
        }
    }

    actions
}

fn range_overlaps_lsp(lsp: &Range, model_r: MRange) -> bool {
    lsp.start.line <= model_r.end_line && lsp.end.line >= model_r.start_line
}

/// The relationship on `target` that points back at `model_name` and may be paired with
/// `rel_name`: unpaired, or already pointing back. Already-paired ones win; ties break by name.
fn back_populates_candidate<'a>(
    model_name: &str,
    rel_name: &str,
    target: &'a Model,
) -> Option<&'a Relationship> {
    target
        .relationships
        .values()
        .chain(target.inherited.relationships.values())
        .filter(|r| r.target_model == model_name)
        .filter(|r| !(target.name == model_name && r.name == rel_name))
        .filter(|r| r.back_populates.is_none() || r.back_populates.as_deref() == Some(rel_name))
        .min_by(|a, b| {
            (a.back_populates.is_none(), &a.name).cmp(&(b.back_populates.is_none(), &b.name))
        })
}

/// REQ-CA-06: the counterpart attribute name to wire `rel` to, if any.
fn ca_06_counterpart(model: &Model, rel: &Relationship, state: &WorkspaceState) -> Option<String> {
    let (_, target) = state.find_model(&rel.target_model)?;
    back_populates_candidate(&model.name, &rel.name, &target).map(|r| r.name.clone())
}

/// How REQ-CA-04 repairs a flagged `back_populates`.
enum Ca04Plan {
    /// The named attribute is missing on the target (W403): point THIS relationship at an
    /// existing counterpart attribute.
    ThisSide { counterpart: String },
    /// The named counterpart exists but does not point back (W402): set the COUNTERPART's
    /// `back_populates` to this relationship's name (the counterpart may live in another file).
    Counterpart {
        uri: Uri,
        model: String,
        rel: Box<Relationship>,
        value: String,
    },
}

fn plan_ca_04(
    uri: &Uri,
    model_name: &str,
    rel_name: &str,
    state: &WorkspaceState,
) -> Option<Ca04Plan> {
    let model = state
        .file_models
        .get(uri)
        .and_then(|ms| ms.iter().find(|m| m.name == model_name).cloned())?;
    let rel = model.relationship(rel_name)?;
    let (target_uri, target) = state.find_model(&rel.target_model)?;

    if let Some(cp) = rel
        .back_populates
        .as_deref()
        .and_then(|bp| target.relationship(bp))
    {
        if (target.name == model.name && cp.name == rel.name)
            || cp.back_populates.as_deref() == Some(rel.name.as_str())
        {
            return None;
        }
        return Some(Ca04Plan::Counterpart {
            uri: cp.origin.clone().unwrap_or(target_uri),
            model: target.name.clone(),
            rel: Box::new(cp.clone()),
            value: rel.name.clone(),
        });
    }
    back_populates_candidate(model_name, rel_name, &target).map(|r| Ca04Plan::ThisSide {
        counterpart: r.name.clone(),
    })
}

// ── codeAction/resolve ────────────────────────────────────────────────────────

pub fn resolve_code_action(mut action: CodeAction, state: &WorkspaceState) -> CodeAction {
    let data: ActionData = match action
        .data
        .as_ref()
        .and_then(|v| serde_json::from_value(v.clone()).ok())
    {
        Some(d) => d,
        None => return action,
    };

    let uri: Uri = match data.uri.parse() {
        Ok(u) => u,
        Err(_) => return action,
    };

    let edit = match data.action_id.as_str() {
        "CA-03" => build_ca_03_edit(&uri, &data.model_name, state),
        "CA-04" => build_ca_04_edit(
            &uri,
            &data.model_name,
            data.rel_name.as_deref().unwrap_or(""),
            state,
        ),
        "CA-06" => build_ca_06_edit(
            &uri,
            &data.model_name,
            data.rel_name.as_deref().unwrap_or(""),
            state,
        ),
        "CA-09" => build_ca_09_edit(
            &uri,
            &data.model_name,
            data.rel_name.as_deref().unwrap_or(""),
            state,
        ),
        _ => None,
    };

    if let Some(we) = edit {
        action.edit = Some(we);
    }
    action
}

// ── Fix implementations ───────────────────────────────────────────────────────

/// REQ-CA-03: insert `__tablename__ = "table_name"` as the first class-body statement
/// (after the docstring when present), using the body's own indentation.
fn build_ca_03_edit(uri: &Uri, model_name: &str, state: &WorkspaceState) -> Option<WorkspaceEdit> {
    let source = state.file_sources.get(uri)?.clone();
    let name_range = state
        .file_models
        .get(uri)?
        .iter()
        .find(|m| m.name == model_name)?
        .name_range;

    let tree = parse_python(&source)?;
    let class = find_class_node(&tree, name_range)?;
    let body = class.child_by_field_name("body")?;
    let mut c = body.walk();
    let stmts: Vec<Node> = body
        .named_children(&mut c)
        .filter(|n| n.kind() != "comment")
        .collect();
    let first = *stmts.first()?;

    let mut cc = class.walk();
    let colon_row = class
        .children(&mut cc)
        .find(|n| n.kind() == ":")?
        .start_position()
        .row;
    let inline = first.start_position().row == colon_row;
    let stmt = format!("__tablename__ = \"{}s\"", to_snake_case(model_name));

    let is_docstring = first.kind() == "expression_statement"
        && first.named_child_count() == 1
        && first.named_child(0).is_some_and(|n| n.kind() == "string");

    let (at, new_text) = match (is_docstring, inline) {
        (false, true) => (point_pos(first.start_position()), format!("{stmt}; ")),
        (false, false) => {
            let row = first.start_position().row;
            let line = source.lines().nth(row)?;
            let indent = line.get(..first.start_position().column)?;
            (
                Position {
                    line: row as u32,
                    character: 0,
                },
                format!("{indent}{stmt}\n"),
            )
        }
        (true, true) => (point_pos(first.end_position()), format!("; {stmt}")),
        (true, false) => {
            let row = first.end_position().row;
            let line = source.lines().nth(row)?;
            let start_line = source.lines().nth(first.start_position().row)?;
            let indent = start_line.get(..first.start_position().column)?;
            (
                Position {
                    line: row as u32,
                    character: line.len() as u32,
                },
                format!("\n{indent}{stmt}"),
            )
        }
    };

    let edit = TextEdit {
        range: Range { start: at, end: at },
        new_text,
    };
    let mut changes = HashMap::new();
    changes.insert(uri.clone(), vec![edit]);
    Some(WorkspaceEdit::new(changes))
}

/// REQ-CA-04: repair a flagged `back_populates` (see [`Ca04Plan`]).
fn build_ca_04_edit(
    uri: &Uri,
    model_name: &str,
    rel_name: &str,
    state: &WorkspaceState,
) -> Option<WorkspaceEdit> {
    let mut changes: HashMap<Uri, Vec<TextEdit>> = HashMap::new();
    match plan_ca_04(uri, model_name, rel_name, state)? {
        Ca04Plan::ThisSide { counterpart } => {
            let source = state.file_sources.get(uri)?.clone();
            let bp_range = state
                .file_models
                .get(uri)?
                .iter()
                .find(|m| m.name == model_name)?
                .relationship(rel_name)?
                .back_populates_range?;
            changes.insert(
                uri.clone(),
                vec![TextEdit {
                    range: lsp_range(bp_range),
                    new_text: quoted(
                        &source,
                        bp_range.start_line,
                        bp_range.start_col,
                        &counterpart,
                    ),
                }],
            );
        }
        Ca04Plan::Counterpart {
            uri: cp_uri,
            rel: cp,
            value,
            ..
        } => {
            let source = state.file_sources.get(&cp_uri)?.clone();
            let edits = match cp.back_populates_range {
                Some(r) => vec![TextEdit {
                    range: lsp_range(r),
                    new_text: quoted(&source, r.start_line, r.start_col, &value),
                }],
                None => insert_back_populates_edits(&source, cp.full_range, &value)?,
            };
            changes.insert(cp_uri, edits);
        }
    }
    Some(WorkspaceEdit::new(changes))
}

/// REQ-CA-06: add `back_populates="…"` to the relationship call.
fn build_ca_06_edit(
    uri: &Uri,
    model_name: &str,
    rel_name: &str,
    state: &WorkspaceState,
) -> Option<WorkspaceEdit> {
    let source = state.file_sources.get(uri)?.clone();
    let model = state
        .file_models
        .get(uri)
        .and_then(|ms| ms.iter().find(|m| m.name == model_name).cloned())?;
    let rel = model.relationship(rel_name)?;
    let counterpart = ca_06_counterpart(&model, rel, state)?;

    let edits = insert_back_populates_edits(&source, rel.full_range, &counterpart)?;
    let mut changes = HashMap::new();
    changes.insert(uri.clone(), edits);
    Some(WorkspaceEdit::new(changes))
}

/// REQ-CA-09: replace cascade string with `"all, delete-orphan"`.
fn build_ca_09_edit(
    uri: &Uri,
    model_name: &str,
    rel_name: &str,
    state: &WorkspaceState,
) -> Option<WorkspaceEdit> {
    let source = state.file_sources.get(uri)?.clone();
    let file_models = state.file_models.get(uri)?;
    let model = file_models.iter().find(|m| m.name == model_name)?;
    let rel = model.relationships.get(rel_name)?;
    let c_range = rel.cascade_range?;

    let new_text = quoted(
        &source,
        c_range.start_line,
        c_range.start_col,
        "all, delete-orphan",
    );
    let edit = TextEdit {
        range: lsp_range(c_range),
        new_text,
    };
    let mut changes = HashMap::new();
    changes.insert(uri.clone(), vec![edit]);
    Some(WorkspaceEdit::new(changes))
}

// ── Tree helpers ──────────────────────────────────────────────────────────────

fn parse_python(source: &str) -> Option<Tree> {
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&tree_sitter_python::LANGUAGE.into())
        .ok()?;
    parser.parse(source, None)
}

fn point_pos(p: Point) -> Position {
    Position {
        line: p.row as u32,
        character: p.column as u32,
    }
}

/// The `class_definition` whose name identifier is at `name_range`.
fn find_class_node(tree: &Tree, name_range: MRange) -> Option<Node<'_>> {
    let at = Point {
        row: name_range.start_line as usize,
        column: name_range.start_col as usize,
    };
    let mut node = tree.root_node().descendant_for_point_range(at, at)?;
    loop {
        if node.kind() == "class_definition"
            && node
                .child_by_field_name("name")
                .is_some_and(|n| n.start_position() == at)
        {
            return Some(node);
        }
        node = node.parent()?;
    }
}

/// Edits adding `back_populates="<value>"` after the last argument of the
/// `relationship(...)` call assigned in `full_range`: no leading comma for an empty call,
/// no extra comma after an existing trailing comma, and one-per-line layouts keep their
/// indentation (the new argument goes on its own line).
fn insert_back_populates_edits(
    source: &str,
    full_range: MRange,
    value: &str,
) -> Option<Vec<TextEdit>> {
    let tree = parse_python(source)?;
    let start = Point {
        row: full_range.start_line as usize,
        column: full_range.start_col as usize,
    };
    let end = Point {
        row: full_range.end_line as usize,
        column: full_range.end_col as usize,
    };
    let mut node = tree.root_node().descendant_for_point_range(start, end)?;
    while node.kind() != "assignment" {
        node = node.parent()?;
    }
    let call = node.child_by_field_name("right")?;
    if call.kind() != "call" {
        return None;
    }
    let args = call.child_by_field_name("arguments")?;
    if args.kind() != "argument_list" {
        return None;
    }
    let kw = format!("back_populates=\"{value}\"");
    let insert = |at: Position, new_text: String| TextEdit {
        range: Range { start: at, end: at },
        new_text,
    };

    let mut c = args.walk();
    let items: Vec<Node> = args
        .named_children(&mut c)
        .filter(|n| n.kind() != "comment")
        .collect();
    let Some(&last) = items.last() else {
        let open = Position {
            line: args.start_position().row as u32,
            character: args.start_position().column as u32 + 1,
        };
        return Some(vec![insert(open, kw)]);
    };

    let comma = last.next_sibling().filter(|n| n.kind() == ",");
    let anchor = comma.unwrap_or(last);
    let comment = anchor
        .next_sibling()
        .filter(|n| n.kind() == "comment" && n.start_position().row == anchor.end_position().row);
    let line = source.lines().nth(last.start_position().row)?;
    let prefix = line.get(..last.start_position().column)?;

    if prefix.trim().is_empty() {
        // One argument per line: the new argument gets its own line at the same indent.
        let new_line = format!("\n{prefix}{kw}");
        return Some(match (comma, comment) {
            (Some(cm), None) => vec![insert(point_pos(cm.end_position()), format!("{new_line},"))],
            (Some(_), Some(cmt)) => {
                vec![insert(
                    point_pos(cmt.end_position()),
                    format!("{new_line},"),
                )]
            }
            (None, None) => vec![insert(
                point_pos(last.end_position()),
                format!(",{new_line}"),
            )],
            (None, Some(cmt)) => vec![
                insert(point_pos(last.end_position()), ",".to_string()),
                insert(point_pos(cmt.end_position()), new_line),
            ],
        });
    }
    Some(match comma {
        Some(cm) => vec![insert(point_pos(cm.end_position()), format!(" {kw}"))],
        None => vec![insert(point_pos(last.end_position()), format!(", {kw}"))],
    })
}

// ── Unit tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::types::{Model, Range as MRange, Relationship};
    use crate::state::WorkspaceState;
    use std::collections::HashMap;
    use tower_lsp_server::ls_types::{CodeActionContext, NumberOrString, Position, Range, Uri};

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
    fn lsp_rng(sl: u32, sc: u32, el: u32, ec: u32) -> Range {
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

    fn dummy_diag(code: &str, range: Range) -> Diagnostic {
        Diagnostic {
            range,
            severity: None,
            code: Some(NumberOrString::String(code.to_string())),
            code_description: None,
            source: None,
            message: String::new(),
            related_information: None,
            tags: None,
            data: None,
        }
    }

    fn rel(
        name: &str,
        target: &str,
        bp: Option<&str>,
        bp_range: Option<MRange>,
        cascade: Option<&str>,
        c_range: Option<MRange>,
        r: MRange,
    ) -> Relationship {
        Relationship {
            name: name.to_string(),
            target_model: target.to_string(),
            explicit_target: None,
            annotation_target: None,
            back_populates: bp.map(String::from),
            lazy: None,
            uselist: None,
            secondary: None,
            cascade: cascade.map(String::from),
            is_list: true,
            backref: None,
            remote_side: false,
            has_foreign_keys: false,
            string_fk_refs: vec![],
            viewonly: None,
            name_range: r,
            full_range: r,
            target_range: None,
            back_populates_range: bp_range,
            cascade_range: c_range,
            primaryjoin: None,
            secondaryjoin: None,
            order_by: None,
            origin: None,
        }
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

    fn mk_params(uri: Uri, diags: Vec<Diagnostic>, cursor: Range) -> CodeActionParams {
        CodeActionParams {
            text_document: tower_lsp_server::ls_types::TextDocumentIdentifier { uri },
            range: cursor,
            context: CodeActionContext {
                diagnostics: diags,
                only: None,
                trigger_kind: None,
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        }
    }

    // ── REQ-CA-03: generate __tablename__ ────────────────────────────────────

    #[test]
    fn req_ca_03_offered_for_w101() {
        let state = WorkspaceState::new();
        let u = uri("file:///user.py");
        let model = base_model("User", "users", 5);
        state.update_file(&u, vec![model]);
        state
            .file_sources
            .insert(u.clone(), "class User(Base):\n    pass\n".to_string());

        let diag = dummy_diag("SQLA-W101", lsp_rng(5, 6, 5, 10));
        let params = mk_params(u, vec![diag], lsp_rng(5, 6, 5, 10));
        let actions = provide_code_actions(&params, &state);
        assert_eq!(actions.len(), 1);
        if let CodeActionOrCommand::CodeAction(a) = &actions[0] {
            assert!(a.title.contains("users"), "title: {}", a.title);
            assert!(a.title.contains("__tablename__"));
            assert_eq!(a.kind, Some(CodeActionKind::QUICKFIX));
        } else {
            panic!("expected CodeAction");
        }
    }

    #[test]
    fn req_ca_03_resolve_inserts_tablename() {
        let state = WorkspaceState::new();
        let u = uri("file:///user.py");
        let model = base_model("User", "users", 0);
        state.update_file(&u, vec![model]);
        let src = "class User(Base):\n    id = None\n".to_string();
        state.file_sources.insert(u.clone(), src);

        let diag = dummy_diag("SQLA-W101", lsp_rng(0, 6, 0, 10));
        let params = mk_params(u.clone(), vec![diag], lsp_rng(0, 0, 0, 0));
        let actions = provide_code_actions(&params, &state);
        assert_eq!(actions.len(), 1);
        let action = if let CodeActionOrCommand::CodeAction(a) = actions.into_iter().next().unwrap()
        {
            a
        } else {
            panic!()
        };

        let resolved = resolve_code_action(action, &state);
        let edit = resolved.edit.expect("edit should be present after resolve");
        let changes = edit.changes.expect("changes expected");
        let edits = &changes[&u];
        assert_eq!(edits.len(), 1);
        assert!(
            edits[0].new_text.contains("__tablename__"),
            "new_text: {}",
            edits[0].new_text
        );
        assert!(
            edits[0].new_text.contains("users"),
            "new_text: {}",
            edits[0].new_text
        );
        // Inserted at line 1 (the first body line)
        assert_eq!(edits[0].range.start.line, 1);
    }

    /// Apply edits to `src` (byte columns).
    fn apply(src: &str, edits: &[TextEdit]) -> String {
        use crate::util::positions::position_to_offset;
        use tower_lsp_server::ls_types::PositionEncodingKind;
        let enc = PositionEncodingKind::UTF8;
        let mut spans: Vec<(usize, usize, &str)> = edits
            .iter()
            .map(|e| {
                (
                    position_to_offset(src, e.range.start, &enc),
                    position_to_offset(src, e.range.end, &enc),
                    e.new_text.as_str(),
                )
            })
            .collect();
        spans.sort_by_key(|s| s.0);
        let mut out = src.to_string();
        for (a, b, t) in spans.into_iter().rev() {
            out.replace_range(a..b, t);
        }
        out
    }

    fn whole(src: &str, needle: &str) -> MRange {
        let off = src.find(needle).expect("needle");
        let pos = |o: usize| {
            let line = src[..o].matches('\n').count() as u32;
            let ls = src[..o].rfind('\n').map_or(0, |i| i + 1);
            (line, (o - ls) as u32)
        };
        let (sl, sc) = pos(off);
        let (el, ec) = pos(src.trim_end().len());
        rng(sl, sc, el, ec)
    }

    // ── REQ-CA-03 edge cases ──────────────────────────────────────────────────

    fn ca03_edit(src: &str, class_line: u32, name: &str) -> String {
        let state = WorkspaceState::new();
        let u = uri("file:///a.py");
        let mut m = base_model(name, "t", class_line);
        m.name_range = rng(class_line, 6, class_line, 6 + name.len() as u32);
        state.update_file(&u, vec![m]);
        state.file_sources.insert(u.clone(), src.to_string());
        let we = build_ca_03_edit(&u, name, &state).expect("edit");
        apply(src, &we.changes.unwrap()[&u])
    }

    #[test]
    fn req_ca_03_header_comment_does_not_hit_next_class() {
        let src = "class A(Base):  # c\n    id = 1\n\n\nclass B(Base):\n    id = 2\n";
        assert_eq!(
            ca03_edit(src, 0, "A"),
            "class A(Base):  # c\n    __tablename__ = \"as\"\n    id = 1\n\n\nclass B(Base):\n    id = 2\n"
        );
    }

    #[test]
    fn req_ca_03_goes_after_docstring_with_body_indent() {
        let src = "class A(Base):\n  \"\"\"Doc.\"\"\"  # c\n  id = 1\n";
        assert_eq!(
            ca03_edit(src, 0, "A"),
            "class A(Base):\n  \"\"\"Doc.\"\"\"  # c\n  __tablename__ = \"as\"\n  id = 1\n"
        );
        let only_doc = "class A(Base):\n    \"\"\"Doc.\"\"\"";
        assert_eq!(
            ca03_edit(only_doc, 0, "A"),
            "class A(Base):\n    \"\"\"Doc.\"\"\"\n    __tablename__ = \"as\""
        );
    }

    // ── REQ-CA-06 insertion (98e) ─────────────────────────────────────────────

    fn insert_bp(src: &str, needle: &str) -> String {
        let edits = insert_back_populates_edits(src, whole(src, needle), "posts").expect("edits");
        apply(src, &edits)
    }

    #[test]
    fn req_ca_06_empty_call_has_no_leading_comma() {
        let src = "class P(Base):\n    author: Mapped[\"U\"] = relationship()\n";
        assert_eq!(
            insert_bp(src, "author"),
            "class P(Base):\n    author: Mapped[\"U\"] = relationship(back_populates=\"posts\")\n"
        );
    }

    #[test]
    fn req_ca_06_trailing_comma_multiline_keeps_layout() {
        let src = "class P(Base):\n    owner: Mapped[\"U\"] = relationship(\n        \"U\",\n        cascade=\"all\",\n    )\n";
        assert_eq!(
            insert_bp(src, "owner"),
            "class P(Base):\n    owner: Mapped[\"U\"] = relationship(\n        \"U\",\n        cascade=\"all\",\n        back_populates=\"posts\",\n    )\n"
        );
        let no_comma = "class P(Base):\n    owner: Mapped[\"U\"] = relationship(\n        \"U\",\n        cascade=\"all\"\n    )\n";
        assert_eq!(
            insert_bp(no_comma, "owner"),
            "class P(Base):\n    owner: Mapped[\"U\"] = relationship(\n        \"U\",\n        cascade=\"all\",\n        back_populates=\"posts\"\n    )\n"
        );
    }

    #[test]
    fn req_ca_06_single_line_trailing_comma() {
        let src = "class P(Base):\n    owner: Mapped[\"U\"] = relationship(\"U\",)\n";
        assert_eq!(
            insert_bp(src, "owner"),
            "class P(Base):\n    owner: Mapped[\"U\"] = relationship(\"U\", back_populates=\"posts\")\n"
        );
    }

    #[test]
    fn req_ca_06_skips_counterpart_paired_elsewhere() {
        // Post.editor has no back_populates; User.posts already pairs with Post.author.
        let state = WorkspaceState::new();
        let post_uri = uri("file:///post.py");
        let mut post = base_model("Post", "posts", 0);
        post.relationships.insert(
            "editor".into(),
            rel("editor", "User", None, None, None, None, rng(3, 0, 3, 60)),
        );
        state.update_file(&post_uri, vec![post]);
        let user_uri = uri("file:///user.py");
        let mut user = base_model("User", "users", 0);
        user.relationships.insert(
            "posts".into(),
            rel(
                "posts",
                "Post",
                Some("author"),
                None,
                None,
                None,
                rng(2, 0, 2, 50),
            ),
        );
        state.update_file(&user_uri, vec![user]);

        let params = mk_params(post_uri, vec![], lsp_rng(3, 0, 3, 60));
        assert!(provide_code_actions(&params, &state).is_empty());
    }

    // ── REQ-CA-04: fix back_populates ────────────────────────────────────────

    /// Post.author (post.py) says back_populates="posts"; User.posts (user.py) says "wrong".
    fn w402_state() -> (WorkspaceState, Uri, Uri, &'static str) {
        let state = WorkspaceState::new();
        let post_uri = uri("file:///post.py");
        let mut post = base_model("Post", "posts", 2);
        post.relationships.insert(
            "author".into(),
            rel(
                "author",
                "User",
                Some("posts"),
                Some(rng(4, 31, 4, 38)),
                None,
                None,
                rng(4, 0, 4, 60),
            ),
        );
        state.update_file(&post_uri, vec![post]);

        let user_src = "class User(Base):\n    pass\n    posts = relationship(\"Post\", back_populates=\"wrong\")\n";
        let user_uri = uri("file:///user.py");
        let mut user = base_model("User", "users", 0);
        user.relationships.insert(
            "posts".into(),
            rel(
                "posts",
                "Post",
                Some("wrong"),
                Some(rng(2, 48, 2, 55)),
                None,
                None,
                rng(2, 4, 2, 50),
            ),
        );
        state.update_file(&user_uri, vec![user]);
        state
            .file_sources
            .insert(user_uri.clone(), user_src.to_string());
        (state, post_uri, user_uri, user_src)
    }

    #[test]
    fn req_ca_04_offered_for_w402() {
        let (state, post_uri, _, _) = w402_state();
        let diag = dummy_diag("SQLA-W402", lsp_rng(4, 31, 4, 38));
        let params = mk_params(post_uri, vec![diag], lsp_rng(4, 0, 4, 60));
        let actions = provide_code_actions(&params, &state);
        assert_eq!(actions.len(), 1);
        if let CodeActionOrCommand::CodeAction(a) = &actions[0] {
            assert!(
                a.title.contains("posts") && a.title.contains("author"),
                "title: {}",
                a.title
            );
            assert_eq!(a.is_preferred, Some(true)); // Safe fix
        } else {
            panic!();
        }
    }

    #[test]
    fn req_ca_04_w402_edit_lands_on_counterpart_in_other_file() {
        let (state, post_uri, user_uri, user_src) = w402_state();
        let diag = dummy_diag("SQLA-W402", lsp_rng(4, 31, 4, 38));
        let params = mk_params(post_uri.clone(), vec![diag], lsp_rng(4, 0, 4, 60));
        let action = match provide_code_actions(&params, &state)
            .into_iter()
            .next()
            .unwrap()
        {
            CodeActionOrCommand::CodeAction(a) => a,
            _ => panic!(),
        };
        let changes = resolve_code_action(action, &state)
            .edit
            .expect("edit")
            .changes
            .expect("changes");
        assert!(
            !changes.contains_key(&post_uri),
            "this side must not be touched"
        );
        assert_eq!(
            apply(user_src, &changes[&user_uri]),
            user_src.replace("\"wrong\"", "\"author\"")
        );
    }

    #[test]
    fn req_ca_04_w403_points_this_side_at_existing_counterpart() {
        let state = WorkspaceState::new();
        let post_uri = uri("file:///post.py");
        let post_src = "class Post(Base):\n    pass\n    author = relationship(\"User\", back_populates=\"nope\")\n";
        let mut post = base_model("Post", "posts", 0);
        post.relationships.insert(
            "author".into(),
            rel(
                "author",
                "User",
                Some("nope"),
                Some(rng(2, 49, 2, 55)),
                None,
                None,
                rng(2, 4, 2, 50),
            ),
        );
        state.update_file(&post_uri, vec![post]);
        state
            .file_sources
            .insert(post_uri.clone(), post_src.to_string());
        let user_uri = uri("file:///user.py");
        let mut user = base_model("User", "users", 0);
        user.relationships.insert(
            "zeta".into(),
            rel("zeta", "Post", None, None, None, None, rng(2, 0, 2, 5)),
        );
        user.relationships.insert(
            "posts".into(),
            rel("posts", "Post", None, None, None, None, rng(3, 0, 3, 5)),
        );
        state.update_file(&user_uri, vec![user]);

        let diag = dummy_diag("SQLA-W403", lsp_rng(2, 49, 2, 55));
        let params = mk_params(post_uri.clone(), vec![diag], lsp_rng(2, 0, 2, 60));
        let action = match provide_code_actions(&params, &state)
            .into_iter()
            .next()
            .unwrap()
        {
            CodeActionOrCommand::CodeAction(a) => a,
            _ => panic!(),
        };
        let changes = resolve_code_action(action, &state)
            .edit
            .unwrap()
            .changes
            .unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(
            apply(post_src, &changes[&post_uri]),
            post_src.replace("\"nope\"", "\"posts\"")
        );
    }

    // ── REQ-CA-09: rewrite cascade ────────────────────────────────────────────

    #[test]
    fn req_ca_09_offered_for_w409() {
        let state = WorkspaceState::new();
        let u = uri("file:///post.py");
        let mut post = base_model("Post", "posts", 0);
        post.relationships.insert(
            "comments".into(),
            rel(
                "comments",
                "Comment",
                None,
                None,
                Some("delete-orphan"),
                Some(rng(3, 28, 3, 44)),
                rng(3, 0, 3, 60),
            ),
        );
        state.update_file(&u, vec![post]);

        let diag = dummy_diag("SQLA-W409", lsp_rng(3, 28, 3, 44));
        let params = mk_params(u, vec![diag], lsp_rng(3, 0, 3, 60));
        let actions = provide_code_actions(&params, &state);
        assert_eq!(actions.len(), 1);
        if let CodeActionOrCommand::CodeAction(a) = &actions[0] {
            assert!(a.title.contains("delete-orphan"), "title: {}", a.title);
        } else {
            panic!();
        }
    }

    #[test]
    fn req_ca_09_resolve_replaces_cascade() {
        let state = WorkspaceState::new();
        let u = uri("file:///post.py");
        let mut post = base_model("Post", "posts", 0);
        post.relationships.insert(
            "comments".into(),
            rel(
                "comments",
                "Comment",
                None,
                None,
                Some("delete-orphan"),
                Some(rng(3, 28, 3, 44)),
                rng(3, 0, 3, 60),
            ),
        );
        state.update_file(&u, vec![post]);

        let src = "class Post(Base):\n    pass\n    pass\n    comments = relationship(\"delete-orphan\")\n".to_string();
        state.file_sources.insert(u.clone(), src);

        let diag = dummy_diag("SQLA-W409", lsp_rng(3, 28, 3, 44));
        let params = mk_params(u.clone(), vec![diag], lsp_rng(3, 0, 3, 60));
        let actions = provide_code_actions(&params, &state);
        let action = if let CodeActionOrCommand::CodeAction(a) = actions.into_iter().next().unwrap()
        {
            a
        } else {
            panic!()
        };

        let resolved = resolve_code_action(action, &state);
        let edit = resolved.edit.expect("edit");
        let changes = edit.changes.expect("changes");
        let edits = &changes[&u];
        assert!(
            edits[0].new_text.contains("all, delete-orphan"),
            "new_text: {}",
            edits[0].new_text
        );
    }

    // ── REQ-CA-06: proactive back_populates ──────────────────────────────────

    #[test]
    fn req_ca_06_offered_for_one_sided_relationship() {
        let state = WorkspaceState::new();

        let post_uri = uri("file:///post.py");
        let mut post = base_model("Post", "posts", 0);
        post.relationships.insert(
            "author".into(),
            rel(
                "author",
                "User",
                None,
                None, // no back_populates
                None,
                None,
                rng(3, 0, 3, 60),
            ),
        );
        state.update_file(&post_uri, vec![post]);

        let user_uri = uri("file:///user.py");
        let mut user = base_model("User", "users", 0);
        user.relationships.insert(
            "posts".into(),
            rel(
                "posts",
                "Post",
                Some("author"),
                None,
                None,
                None,
                rng(2, 0, 2, 50),
            ),
        );
        state.update_file(&user_uri, vec![user]);

        // Cursor inside the relationship range
        let params = mk_params(post_uri, vec![], lsp_rng(3, 0, 3, 60));
        let actions = provide_code_actions(&params, &state);
        assert_eq!(actions.len(), 1);
        if let CodeActionOrCommand::CodeAction(a) = &actions[0] {
            assert_eq!(a.kind, Some(CodeActionKind::REFACTOR));
            assert!(a.title.contains("back_populates"), "title: {}", a.title);
            assert!(a.title.contains("posts"), "title: {}", a.title);
        } else {
            panic!();
        }
    }

    #[test]
    fn req_ca_06_not_offered_when_already_wired() {
        let state = WorkspaceState::new();
        let u = uri("file:///post.py");
        let mut post = base_model("Post", "posts", 0);
        post.relationships.insert(
            "author".into(),
            rel(
                "author",
                "User",
                Some("posts"),
                Some(rng(3, 30, 3, 37)), // already has back_populates
                None,
                None,
                rng(3, 0, 3, 60),
            ),
        );
        state.update_file(&u, vec![post]);

        let params = mk_params(u, vec![], lsp_rng(3, 0, 3, 60));
        let actions = provide_code_actions(&params, &state);
        assert!(
            actions.is_empty(),
            "should not offer CA-06 when already wired"
        );
    }

    // ── no fix for unfixable codes ────────────────────────────────────────────

    #[test]
    fn no_fix_for_unfixable_code() {
        let state = WorkspaceState::new();
        let u = uri("file:///user.py");
        let model = base_model("User", "users", 0);
        state.update_file(&u, vec![model]);

        // SQLA-W104 (missing primary key) has no fix
        let diag = dummy_diag("SQLA-W104", lsp_rng(0, 0, 0, 10));
        let params = mk_params(u, vec![diag], lsp_rng(0, 0, 0, 10));
        let actions = provide_code_actions(&params, &state);
        assert!(actions.is_empty());
    }
}
