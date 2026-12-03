use std::cell::OnceCell;
use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tower_lsp_server::ls_types::{
    CodeAction, CodeActionKind, CodeActionOrCommand, CodeActionParams, Command, Diagnostic,
    NumberOrString, Position, Range, TextEdit, Uri, WorkspaceEdit,
};

use tree_sitter::{Node, Point, Tree};

use crate::{
    model::types::{
        Column, CoreTable, FileFacts, FixKind, ForeignKeyRef, MappedType, Model, Range as MRange,
        Relationship,
    },
    parsing::python::ts_range,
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
    /// The column, declarative base, or import alias the fix targets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attr_name: Option<String>,
    /// Index into `Model::table_args` for constraint fixes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<usize>,
    /// REQ-CA-1A: the action's `FixKind` is Safe (false = Unsafe).
    #[serde(default)]
    pub safe: bool,
}

impl ActionData {
    fn new(action_id: &str, uri: &Uri, model_name: &str) -> Self {
        Self {
            action_id: action_id.to_string(),
            uri: uri.to_string(),
            model_name: model_name.to_string(),
            rel_name: None,
            attr_name: None,
            index: None,
            safe: CATALOG
                .iter()
                .any(|(id, _, kind)| *id == action_id && *kind == FixKind::Safe),
        }
    }

    fn rel(mut self, name: &str) -> Self {
        self.rel_name = Some(name.to_string());
        self
    }

    fn attr(mut self, name: &str) -> Self {
        self.attr_name = Some(name.to_string());
        self
    }

    fn index(mut self, index: usize) -> Self {
        self.index = Some(index);
        self
    }
}

// ── Fix catalog ───────────────────────────────────────────────────────────────

/// Every quick fix in catalog order (REQ-CA-20): action id, the codes it resolves, and its
/// FixKind (REQ-CA-1A). `CA-06` is the proactive refactor and resolves no code.
const CATALOG: &[(&str, &[&str], FixKind)] = &[
    ("CA-03", &["SQLA-W101"], FixKind::Unsafe),
    ("CA-04", &["SQLA-W402", "SQLA-W403"], FixKind::Safe),
    ("CA-05", &["SQLA-H406"], FixKind::Unsafe),
    ("CA-06", &[], FixKind::Safe),
    ("CA-07", &["SQLA-W201"], FixKind::Safe),
    ("CA-08", &["SQLA-H407"], FixKind::Unsafe),
    ("CA-09", &["SQLA-W409"], FixKind::Unsafe),
    ("CA-10", &["SQLA-W501"], FixKind::Unsafe),
    ("CA-11", &["SQLA-W502"], FixKind::Unsafe),
    ("CA-12", &["SQLA-H205"], FixKind::Unsafe),
    ("CA-13", &["SQLA-W203"], FixKind::Safe),
    ("CA-14", &["SQLA-W504"], FixKind::Safe),
    ("CA-15", &["SQLA-H202"], FixKind::Safe),
    ("CA-16", &["SQLA-H106"], FixKind::Unsafe),
    ("CA-17", &["SQLA-H107"], FixKind::Unsafe),
    ("CA-18", &["SQLA-W304", "SQLA-W305"], FixKind::Unsafe),
    ("CA-19", &["SQLA-I505"], FixKind::Safe),
];

const FIX_ALL_ID: &str = "FIX-ALL";
const FIX_ALL_KIND: &str = "source.fixAll.sqlalchemy";
const FIX_ALL_TITLE: &str = "Fix all auto-fixable SQLAlchemy problems";

pub fn catalog_rank(action_id: &str) -> usize {
    CATALOG
        .iter()
        .position(|(id, _, _)| *id == action_id)
        .unwrap_or(usize::MAX)
}

/// The FixKind of the quick fix that resolves `code` (`None` when the code has no fix).
pub fn fix_kind_for_code(code: &str) -> FixKind {
    CATALOG
        .iter()
        .find(|(_, codes, _)| codes.contains(&code))
        .map_or(FixKind::None, |(_, _, kind)| *kind)
}

fn diag_code(diag: &Diagnostic) -> Option<&str> {
    match &diag.code {
        Some(NumberOrString::String(s)) => Some(s.as_str()),
        _ => None,
    }
}

/// Hierarchical `context.only` match: `source.fixAll` admits `source.fixAll.sqlalchemy`.
fn kind_requested(only: Option<&[CodeActionKind]>, kind: &CodeActionKind) -> bool {
    match only {
        None | Some([]) => true,
        Some(list) => list.iter().any(|k| {
            kind.as_str() == k.as_str()
                || kind
                    .as_str()
                    .strip_prefix(k.as_str())
                    .is_some_and(|rest| rest.starts_with('.'))
        }),
    }
}

fn meta_action(
    title: &str,
    kind: CodeActionKind,
    diag: Option<Diagnostic>,
    data: ActionData,
) -> CodeAction {
    CodeAction {
        title: title.to_string(),
        kind: Some(kind),
        diagnostics: diag.map(|d| vec![d]),
        edit: None,
        command: None,
        // `isPreferred` is reserved for Safe fixes (REQ-CA-1A).
        is_preferred: if data.safe { Some(true) } else { None },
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
    let only = params.context.only.as_deref();

    let mut actions: Vec<CodeActionOrCommand> = Vec::new();

    // Clone out of the DashMap: the offers below call plan_ca_04,
    // which re-locks file_models via get() on the same shard. Holding this Ref across it
    // deadlocks under a concurrent writer (write-preferring RwLock).
    // F15 §5.2-5.4: the migration graph is offered on a migration file.
    if state.migration_files.contains_key(uri) && kind_requested(only, &CodeActionKind::REFACTOR) {
        actions.push(command_action(
            "Show migration graph",
            "sqlalchemy.showMigrationGraph",
            vec![serde_json::json!({ "show": true })],
        ));
    }

    let file_models = match state.file_models.get(uri).map(|m| m.clone()) {
        Some(m) => m,
        None => return actions,
    };
    let facts = state.file_facts.get(uri).map(|f| f.clone());

    // Quick fixes: one per reported diagnostic, returned in catalog order (REQ-CA-20).
    if kind_requested(only, &CodeActionKind::QUICKFIX) {
        let mut fixes: Vec<(usize, CodeAction)> = Vec::new();
        for diag in &params.context.diagnostics {
            for offer in offers_for_diag(uri, diag, &file_models, facts.as_ref(), state) {
                let rank = catalog_rank(&offer.data.action_id);
                fixes.push((
                    rank,
                    meta_action(
                        &offer.title,
                        CodeActionKind::QUICKFIX,
                        Some(diag.clone()),
                        offer.data,
                    ),
                ));
            }
        }
        fixes.sort_by_key(|(rank, _)| *rank);
        actions.extend(
            fixes
                .into_iter()
                .map(|(_, a)| CodeActionOrCommand::CodeAction(a)),
        );
    }

    // REQ-CA-06: proactive back_populates refactor (Safe, no diagnostic)
    // Offered when cursor is inside a relationship with no back_populates but counterpart exists
    if kind_requested(only, &CodeActionKind::REFACTOR) {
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
                    let data = ActionData::new("CA-06", uri, &model.name).rel(&rel.name);
                    actions.push(CodeActionOrCommand::CodeAction(meta_action(
                        &title,
                        CodeActionKind::REFACTOR,
                        None,
                        data,
                    )));
                }
            }
        }
    }

    // F15 §5.2-5.4: editors without a command palette (Zed, Helix, Neovim) trigger the schema
    // view as a code action on a model: scoped to that model, and the full schema.
    if kind_requested(only, &CodeActionKind::REFACTOR) {
        let mut offered_full = false;
        for model in file_models.iter() {
            if model.table_name.is_none() || !range_overlaps_lsp(&params.range, model.full_range) {
                continue;
            }
            actions.push(command_action(
                &format!("Show schema for `{}`", model.name),
                "sqlalchemy.showSchema",
                vec![serde_json::json!({ "model": model.name, "show": true })],
            ));
            if !offered_full {
                offered_full = true;
                actions.push(command_action(
                    "Show full schema",
                    "sqlalchemy.showSchema",
                    vec![serde_json::json!({ "show": true })],
                ));
            }
        }
    }

    // String ⇄ expression toggles of the references under the range; never in a migration.
    if kind_requested(only, &CodeActionKind::REFACTOR) && !state.migration_files.contains_key(uri) {
        actions.extend(toggle_actions(
            uri,
            &params.range,
            &file_models,
            facts.as_ref(),
            state,
        ));
    }

    // REQ-CA-21: the document-wide fixAll action, only on request and only with a Safe fix.
    let fix_all_kind = CodeActionKind::new(FIX_ALL_KIND);
    if only.is_some() && kind_requested(only, &fix_all_kind) && has_safe_diagnostic(uri, state) {
        let data = ActionData::new(FIX_ALL_ID, uri, "");
        actions.push(CodeActionOrCommand::CodeAction(meta_action(
            FIX_ALL_TITLE,
            fix_all_kind,
            None,
            data,
        )));
    }

    actions
}

/// A refactor-kind code action that only runs a server command (`workspace/executeCommand`).
fn command_action(title: &str, command: &str, arguments: Vec<Value>) -> CodeActionOrCommand {
    CodeActionOrCommand::CodeAction(CodeAction {
        title: title.to_string(),
        kind: Some(CodeActionKind::REFACTOR),
        diagnostics: None,
        edit: None,
        command: Some(Command {
            title: title.to_string(),
            command: command.to_string(),
            arguments: Some(arguments),
        }),
        is_preferred: None,
        disabled: None,
        data: None,
    })
}

/// One quick fix to offer for a diagnostic.
struct Offer {
    title: String,
    data: ActionData,
}

/// The quick fixes that resolve `diag`, built from its code, range, and the file's facts.
/// A fix whose edit cannot be computed is not offered (REQ-CA-01).
fn offers_for_diag(
    uri: &Uri,
    diag: &Diagnostic,
    models: &[Model],
    facts: Option<&FileFacts>,
    state: &WorkspaceState,
) -> Vec<Offer> {
    let Some(code) = diag_code(diag) else {
        return Vec::new();
    };
    let mut out: Vec<Offer> = Vec::new();

    for model in models {
        match code {
            // REQ-CA-03: generate __tablename__ (Unsafe)
            "SQLA-W101" if diag_overlaps(diag, model.name_range) => {
                let table_name = to_snake_case(&model.name) + "s";
                out.push(Offer {
                    title: format!("Add `__tablename__ = \"{table_name}\"`"),
                    data: ActionData::new("CA-03", uri, &model.name),
                });
            }

            // REQ-CA-04: fix back_populates (Safe)
            "SQLA-W402" | "SQLA-W403" => {
                for rel in model.relationships.values() {
                    let Some(bp_range) = rel.back_populates_range else {
                        continue;
                    };
                    if !diag_overlaps(diag, bp_range) {
                        continue;
                    }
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
                        out.push(Offer {
                            title,
                            data: ActionData::new("CA-04", uri, &model.name).rel(&rel.name),
                        });
                    }
                }
            }

            // REQ-CA-05: add the missing FK column (Unsafe)
            "SQLA-H406" => {
                for rel in sorted_rels(model) {
                    if diag_touches(diag, rel.name_range) {
                        out.push(Offer {
                            title: format!(
                                "Add FK column `{}_id`",
                                to_snake_case(&rel.target_model)
                            ),
                            data: ActionData::new("CA-05", uri, &model.name).rel(&rel.name),
                        });
                    }
                }
            }

            // REQ-CA-07: add Optional[...] (Safe)
            "SQLA-W201" => column_offers(
                uri,
                diag,
                model,
                "CA-07",
                "Add `Optional[…]`".to_string(),
                &mut out,
            ),
            // REQ-CA-08: add unique=True (Unsafe)
            "SQLA-H407" => column_offers(
                uri,
                diag,
                model,
                "CA-08",
                "Add `unique=True`".to_string(),
                &mut out,
            ),

            // REQ-CA-09: rewrite cascade to all, delete-orphan (Unsafe)
            "SQLA-W409" => {
                for rel in model.relationships.values() {
                    if let Some(c_range) = rel.cascade_range {
                        if diag_overlaps(diag, c_range) {
                            out.push(Offer {
                                title: "Rewrite cascade to `all, delete-orphan`".to_string(),
                                data: ActionData::new("CA-09", uri, &model.name).rel(&rel.name),
                            });
                        }
                    }
                }
            }

            // REQ-CA-10: backref -> back_populates pair (Unsafe)
            "SQLA-W501" => {
                for rel in sorted_rels(model) {
                    if diag_touches(diag, rel.name_range) {
                        out.push(Offer {
                            title: "Rewrite `backref` into a `back_populates` pair".to_string(),
                            data: ActionData::new("CA-10", uri, &model.name).rel(&rel.name),
                        });
                    }
                }
            }

            // REQ-CA-12 / 13 / 14 / 15: column-argument fixes
            "SQLA-H205" => column_offers(
                uri,
                diag,
                model,
                "CA-12",
                "Add `timezone=True`".to_string(),
                &mut out,
            ),
            "SQLA-W203" => column_offers(
                uri,
                diag,
                model,
                "CA-13",
                "Wrap mutable default in its callable".to_string(),
                &mut out,
            ),
            "SQLA-W504" => column_offers(
                uri,
                diag,
                model,
                "CA-14",
                "Add `Mapped[…]` annotation".to_string(),
                &mut out,
            ),
            "SQLA-H202" => column_offers(
                uri,
                diag,
                model,
                "CA-15",
                "Drop the contradicting `nullable` flag".to_string(),
                &mut out,
            ),

            // REQ-CA-16: name the constraint (Unsafe)
            "SQLA-H106" => {
                for (i, ta) in model.table_args.iter().enumerate() {
                    if diag_touches(diag, ta.full_range) {
                        out.push(Offer {
                            title: "Name the constraint".to_string(),
                            data: ActionData::new("CA-16", uri, &model.name).index(i),
                        });
                    }
                }
            }

            // REQ-CA-18: add foreign_keys= (Unsafe)
            "SQLA-W304" | "SQLA-W305" => {
                for rel in sorted_rels(model) {
                    if diag_touches(diag, rel.name_range) {
                        out.push(Offer {
                            title: "Add `foreign_keys=…`".to_string(),
                            data: ActionData::new("CA-18", uri, &model.name).rel(&rel.name),
                        });
                    }
                }
            }

            _ => {}
        }
    }

    if let Some(facts) = facts {
        match code {
            // REQ-CA-11: declarative_base() -> DeclarativeBase (Unsafe)
            "SQLA-W502" => {
                for base in &facts.declarative_bases {
                    if base.legacy_call && diag_touches(diag, base.range) {
                        out.push(Offer {
                            title: format!("Use `class {}(DeclarativeBase)`", base.name),
                            data: ActionData::new("CA-11", uri, "").attr(&base.name),
                        });
                    }
                }
            }
            // REQ-CA-17: scaffold a naming_convention (Unsafe)
            "SQLA-H107" => {
                for base in &facts.declarative_bases {
                    if !base.legacy_call && diag_touches(diag, base.range) {
                        out.push(Offer {
                            title: "Scaffold a `naming_convention`".to_string(),
                            data: ActionData::new("CA-17", uri, "").attr(&base.name),
                        });
                    }
                }
            }
            // REQ-CA-19: rename the import alias to `sa` (Safe)
            "SQLA-I505" => {
                for (alias, range) in &facts.sqlalchemy_aliases {
                    if diag_touches(diag, *range) {
                        out.push(Offer {
                            title: "Rename the import alias to `sa`".to_string(),
                            data: ActionData::new("CA-19", uri, "").attr(alias),
                        });
                    }
                }
            }
            _ => {}
        }
    }

    // REQ-CA-01: every fix but CA-04 (verified by its plan) is verified now so the menu never
    // offers an action that resolves to nothing (e.g. a stale squiggle).
    out.retain(|o| o.data.action_id == "CA-04" || build_edit(&o.data, state).is_some());
    out
}

/// Offers `action_id` for every column of `model` the diagnostic touches.
fn column_offers(
    uri: &Uri,
    diag: &Diagnostic,
    model: &Model,
    action_id: &str,
    title: String,
    out: &mut Vec<Offer>,
) {
    for col in sorted_cols(model) {
        if diag_touches(diag, col.name_range) {
            out.push(Offer {
                title: title.clone(),
                data: ActionData::new(action_id, uri, &model.name).attr(&col.name),
            });
        }
    }
}

fn sorted_cols(model: &Model) -> Vec<&Column> {
    let mut v: Vec<&Column> = model.columns.values().collect();
    v.sort_by_key(|c| (c.name_range.start_line, c.name_range.start_col));
    v
}

fn sorted_rels(model: &Model) -> Vec<&Relationship> {
    let mut v: Vec<&Relationship> = model.relationships.values().collect();
    v.sort_by_key(|r| (r.name_range.start_line, r.name_range.start_col));
    v
}

/// True when the diagnostic's range intersects `r` (positions inclusive at both ends).
fn diag_touches(diag: &Diagnostic, r: MRange) -> bool {
    let ds = (diag.range.start.line, diag.range.start.character);
    let de = (diag.range.end.line, diag.range.end.character);
    ds <= (r.end_line, r.end_col) && de >= (r.start_line, r.start_col)
}

/// True when the document's live diagnostics include a code with a Safe fix.
fn has_safe_diagnostic(uri: &Uri, state: &WorkspaceState) -> bool {
    state.diagnostics.get(uri).is_some_and(|ds| {
        ds.iter()
            .any(|d| diag_code(d).is_some_and(|c| fix_kind_for_code(c) == FixKind::Safe))
    })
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

    // REQ-CA-24: an empty edit (not an error) when no Safe fix remains.
    if data.action_id == FIX_ALL_ID {
        let (diags, edits) = build_fix_all(&uri, state);
        let mut changes = HashMap::new();
        if !edits.is_empty() {
            changes.insert(uri, edits);
        }
        action.diagnostics = if diags.is_empty() { None } else { Some(diags) };
        action.edit = Some(WorkspaceEdit::new(changes));
        return action;
    }

    if let Some(we) = build_edit(&data, state) {
        action.edit = Some(we);
    }
    action
}

/// The shared fix function: the edit for one action, used by the editor and `check --fix`.
fn build_edit(data: &ActionData, state: &WorkspaceState) -> Option<WorkspaceEdit> {
    let uri: Uri = data.uri.parse().ok()?;
    let model = data.model_name.as_str();
    let rel = data.rel_name.as_deref().unwrap_or("");
    let attr = data.attr_name.as_deref().unwrap_or("");
    match data.action_id.as_str() {
        "CA-03" => build_ca_03_edit(&uri, model, state),
        "CA-04" => build_ca_04_edit(&uri, model, rel, state),
        "CA-05" => build_ca_05_edit(&uri, model, rel, state),
        "CA-06" => build_ca_06_edit(&uri, model, rel, state),
        "CA-07" => build_ca_07_edit(&uri, model, attr, state),
        "CA-08" => build_ca_08_edit(&uri, model, attr, state),
        "CA-09" => build_ca_09_edit(&uri, model, rel, state),
        "CA-10" => build_ca_10_edit(&uri, model, rel, state),
        "CA-11" => build_ca_11_edit(&uri, attr, state),
        "CA-12" => build_ca_12_edit(&uri, model, attr, state),
        "CA-13" => build_ca_13_edit(&uri, model, attr, state),
        "CA-14" => build_ca_14_edit(&uri, model, attr, state),
        "CA-15" => build_ca_15_edit(&uri, model, attr, state),
        "CA-16" => build_ca_16_edit(&uri, model, data.index?, state),
        "CA-17" => build_ca_17_edit(&uri, attr, state),
        "CA-18" => build_ca_18_edit(&uri, model, rel, state),
        "CA-19" => build_ca_19_edit(&uri, attr, state),
        _ => None,
    }
}

// ── source.fixAll.sqlalchemy ──────────────────────────────────────────────────

/// One Safe fix collected for merging: its catalog rank, a caller payload `T` identifying the
/// finding it resolves (a `Diagnostic` for fix-all, an entry index for `check --fix`), its edits.
pub struct FixGroup<T> {
    pub rank: usize,
    pub tag: T,
    pub edits: Vec<TextEdit>,
}

fn pos_key(p: Position) -> (u32, u32) {
    (p.line, p.character)
}

/// Two distinct edits clash when their ranges overlap or start at the same position.
fn edits_conflict(a: &TextEdit, b: &TextEdit) -> bool {
    let (as_, ae) = (pos_key(a.range.start), pos_key(a.range.end));
    let (bs, be) = (pos_key(b.range.start), pos_key(b.range.end));
    as_ == bs || (as_ < be && bs < ae)
}

/// REQ-CA-23: order fixes by start offset then catalog rank, accept greedily, and skip a
/// whole fix when any of its edits clashes with an accepted one (exact duplicates are shared).
/// Returns the diagnostics the accepted fixes resolve and the merged, position-sorted edits.
pub fn merge_fixes<T>(mut groups: Vec<FixGroup<T>>) -> (Vec<T>, Vec<TextEdit>) {
    groups.sort_by_key(|g| (g.edits.iter().map(|e| pos_key(e.range.start)).min(), g.rank));
    let mut accepted: Vec<TextEdit> = Vec::new();
    let mut tags: Vec<T> = Vec::new();
    for g in groups {
        let clash = g
            .edits
            .iter()
            .any(|t| accepted.iter().any(|a| a != t && edits_conflict(a, t)));
        if clash {
            continue;
        }
        for t in g.edits {
            if !accepted.contains(&t) {
                accepted.push(t);
            }
        }
        tags.push(g.tag);
    }
    accepted.sort_by_key(|e| (pos_key(e.range.start), pos_key(e.range.end)));
    (tags, accepted)
}

/// REQ-CA-22: every Safe, single-document fix for the document's live diagnostics, merged.
fn build_fix_all(uri: &Uri, state: &WorkspaceState) -> (Vec<Diagnostic>, Vec<TextEdit>) {
    let diags = state
        .diagnostics
        .get(uri)
        .map(|d| d.clone())
        .unwrap_or_default();
    let models = state
        .file_models
        .get(uri)
        .map(|m| m.clone())
        .unwrap_or_default();
    let facts = state.file_facts.get(uri).map(|f| f.clone());

    let mut groups: Vec<FixGroup<Diagnostic>> = Vec::new();
    for diag in &diags {
        for offer in offers_for_diag(uri, diag, &models, facts.as_ref(), state) {
            if !offer.data.safe {
                continue;
            }
            let Some(mut changes) = build_edit(&offer.data, state).and_then(|we| we.changes) else {
                continue;
            };
            // A fix touching another file is out of scope for a document-scoped action.
            if changes.len() != 1 {
                continue;
            }
            let Some(edits) = changes.remove(uri) else {
                continue;
            };
            if edits.is_empty() {
                continue;
            }
            groups.push(FixGroup {
                rank: catalog_rank(&offer.data.action_id),
                tag: diag.clone(),
                edits,
            });
        }
    }
    merge_fixes(groups)
}

// ── Fix implementations ───────────────────────────────────────────────────────

/// REQ-CA-03: insert `__tablename__ = "table_name"` as the first class-body statement
/// (after the docstring when present), using the body's own indentation.
fn build_ca_03_edit(uri: &Uri, model_name: &str, state: &WorkspaceState) -> Option<WorkspaceEdit> {
    let source = state.file_sources.get(uri)?.clone();
    let name_range = {
        let models = state.file_models.get(uri)?;
        let model = models.iter().find(|m| m.name == model_name)?;
        // A model that already has `__tablename__` has nothing to generate (stale squiggle).
        if model.table_name.is_some() {
            return None;
        }
        model.name_range
    };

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

/// REQ-CA-05: scaffold the missing FK column before the relationship.
fn build_ca_05_edit(
    uri: &Uri,
    model_name: &str,
    rel_name: &str,
    state: &WorkspaceState,
) -> Option<WorkspaceEdit> {
    let doc = load_doc(uri, model_name, state)?;
    let rel = doc.model.relationships.get(rel_name)?;
    let (_, target) = state.find_model(&rel.target_model)?;
    let table = target.table_name.as_deref()?;
    let mut pks = target.all_columns().filter(|c| c.args.primary_key);
    let pk = pks.next()?;
    if pks.next().is_some() {
        return None;
    }
    let py_type = column_py_type(pk)?;
    let fk_name = format!("{}_id", to_snake_case(&target.name));
    if doc.model.column(&fk_name).is_some() {
        return None;
    }
    let row = rel.full_range.start_line as usize;
    let line = doc.source.lines().nth(row)?;
    let indent = line.get(..rel.full_range.start_col as usize)?;
    if !indent.trim().is_empty() {
        return None;
    }
    let new_text = format!(
        "{indent}{fk_name}: Mapped[{py_type}] = mapped_column(ForeignKey(\"{table}.{}\"))\n",
        pk.db_name()
    );
    let at = Position {
        line: row as u32,
        character: 0,
    };
    Some(single_file(uri, vec![insert_at(at, new_text)]))
}

/// REQ-CA-07: wrap the inner type of `Mapped[T]` in `Optional[...]`.
fn build_ca_07_edit(
    uri: &Uri,
    model_name: &str,
    col_name: &str,
    state: &WorkspaceState,
) -> Option<WorkspaceEdit> {
    let doc = load_doc(uri, model_name, state)?;
    let col = doc.model.columns.get(col_name)?;
    let assign = assignment_at(&doc.tree, col.name_range)?;
    let ty = assign.child_by_field_name("type")?;
    let full = text(ty, &doc.source);
    let open = full.find('[')?;
    let close = full.rfind(']')?;
    if close <= open || !full[..open].trim_end().ends_with("Mapped") {
        return None;
    }
    let inner = &full[open + 1..close];
    let trimmed = inner.trim();
    if trimmed.is_empty()
        || trimmed == "None"
        || trimmed.starts_with("Optional[")
        || trimmed.starts_with("None |")
        || trimmed.ends_with("| None")
    {
        return None;
    }
    let start = ty.start_byte() + open + 1 + (inner.len() - inner.trim_start().len());
    let end = start + trimmed.len();
    let edit = TextEdit {
        range: Range {
            start: offset_pos(&doc.source, start),
            end: offset_pos(&doc.source, end),
        },
        new_text: format!("Optional[{trimmed}]"),
    };
    Some(single_file(uri, vec![edit]))
}

/// REQ-CA-08: add `unique=True` to the FK column's `mapped_column(...)`.
fn build_ca_08_edit(
    uri: &Uri,
    model_name: &str,
    col_name: &str,
    state: &WorkspaceState,
) -> Option<WorkspaceEdit> {
    let doc = load_doc(uri, model_name, state)?;
    let col = doc.model.columns.get(col_name)?;
    let assign = assignment_at(&doc.tree, col.name_range)?;
    let args = call_args(assign)?;
    let edits = match kwarg(args, "unique", &doc.source) {
        Some(kw) => {
            let value = kw.child_by_field_name("value")?;
            if text(value, &doc.source) != "False" {
                return None;
            }
            vec![replace_node(value, "True")]
        }
        None => append_arg_edits(&doc.source, args, "unique=True")?,
    };
    Some(single_file(uri, edits))
}

/// REQ-CA-10: `backref="x"` -> `back_populates="x"` here, plus the counterpart attribute
/// appended to the target model (possibly in another file).
fn build_ca_10_edit(
    uri: &Uri,
    model_name: &str,
    rel_name: &str,
    state: &WorkspaceState,
) -> Option<WorkspaceEdit> {
    let doc = load_doc(uri, model_name, state)?;
    let rel = doc.model.relationships.get(rel_name)?;
    let assign = assignment_at(&doc.tree, rel.name_range)?;
    let args = call_args(assign)?;
    let kw = kwarg(args, "backref", &doc.source)?;
    let counterpart = plain_identifier_string(kw.child_by_field_name("value")?, &doc.source)?;
    let (target_uri, target) = state.find_model(&rel.target_model)?;
    if target.relationship(&counterpart).is_some() || target.column(&counterpart).is_some() {
        return None;
    }

    let target_source = state.file_sources.get(&target_uri)?.clone();
    let target_tree = parse_python(&target_source)?;
    let class = find_class_node(&target_tree, target.name_range)?;
    let annotation = if rel.is_list {
        format!("Mapped[\"{model_name}\"]")
    } else {
        format!("Mapped[list[\"{model_name}\"]]")
    };
    let line = format!("{counterpart}: {annotation} = relationship(back_populates=\"{rel_name}\")");
    let added = class_body_append_edit(&target_source, class, &[line])?;

    let mut changes: HashMap<Uri, Vec<TextEdit>> = HashMap::new();
    changes.entry(uri.clone()).or_default().push(replace_node(
        kw.child_by_field_name("name")?,
        "back_populates",
    ));
    changes.entry(target_uri).or_default().push(added);
    Some(WorkspaceEdit::new(changes))
}

/// REQ-CA-11: `Base = declarative_base()` -> `class Base(DeclarativeBase): pass`, importing
/// `DeclarativeBase` when missing.
fn build_ca_11_edit(uri: &Uri, base_name: &str, state: &WorkspaceState) -> Option<WorkspaceEdit> {
    let (source, tree) = load_source(uri, state)?;
    let range = state
        .file_facts
        .get(uri)?
        .declarative_bases
        .iter()
        .find(|b| b.legacy_call && b.name == base_name)?
        .range;
    let assign = assignment_at(&tree, range)?;
    let stmt = assign
        .parent()
        .filter(|p| p.kind() == "expression_statement")?;
    if stmt.start_position().column != 0 || assign.child_by_field_name("type").is_some() {
        return None;
    }
    let call = assign.child_by_field_name("right")?;
    let args = call.child_by_field_name("arguments")?;
    if call.kind() != "call" || args.named_child_count() > 0 {
        return None;
    }
    let end_row = stmt.end_position().row;
    let rest = source
        .lines()
        .nth(end_row)?
        .get(stmt.end_position().column..)?;
    if !(rest.trim().is_empty() || rest.trim_start().starts_with('#')) {
        return None;
    }

    let mut repl = replace_node(
        stmt,
        &format!("class {base_name}(DeclarativeBase):\n    pass"),
    );
    let mut edits = Vec::new();
    if let Some(imp) = import_edit(
        &source,
        &tree,
        "sqlalchemy.orm",
        "DeclarativeBase",
        point_pos(stmt.start_position()),
    ) {
        if imp.range.start == repl.range.start {
            repl.new_text = format!("{}{}", imp.new_text, repl.new_text);
        } else {
            edits.push(imp);
        }
    }
    edits.push(repl);
    Some(single_file(uri, edits))
}

/// REQ-CA-12: add `timezone=True` to the column's `DateTime` type.
fn build_ca_12_edit(
    uri: &Uri,
    model_name: &str,
    col_name: &str,
    state: &WorkspaceState,
) -> Option<WorkspaceEdit> {
    let doc = load_doc(uri, model_name, state)?;
    let col = doc.model.columns.get(col_name)?;
    let assign = assignment_at(&doc.tree, col.name_range)?;
    let args = call_args(assign)?;
    let mut c = args.walk();
    for arg in args.named_children(&mut c) {
        match arg.kind() {
            "identifier" | "attribute" if last_segment(text(arg, &doc.source)) == "DateTime" => {
                let at = point_pos(arg.end_position());
                return Some(single_file(
                    uri,
                    vec![insert_at(at, "(timezone=True)".to_string())],
                ));
            }
            "call" => {
                let is_datetime = arg
                    .child_by_field_name("function")
                    .is_some_and(|f| last_segment(text(f, &doc.source)) == "DateTime");
                let Some(inner) = arg
                    .child_by_field_name("arguments")
                    .filter(|a| is_datetime && a.kind() == "argument_list")
                else {
                    continue;
                };
                let edits = match kwarg(inner, "timezone", &doc.source) {
                    Some(kw) => {
                        let value = kw.child_by_field_name("value")?;
                        if text(value, &doc.source) != "False" {
                            return None;
                        }
                        vec![replace_node(value, "True")]
                    }
                    None => append_arg_edits(&doc.source, inner, "timezone=True")?,
                };
                return Some(single_file(uri, edits));
            }
            _ => {}
        }
    }
    None
}

/// REQ-CA-13: `default=[]` -> `list`, `{}` -> `dict`, `set()` -> `set`.
fn build_ca_13_edit(
    uri: &Uri,
    model_name: &str,
    col_name: &str,
    state: &WorkspaceState,
) -> Option<WorkspaceEdit> {
    let doc = load_doc(uri, model_name, state)?;
    let col = doc.model.columns.get(col_name)?;
    let assign = assignment_at(&doc.tree, col.name_range)?;
    let args = call_args(assign)?;
    let value = kwarg(args, "default", &doc.source)?.child_by_field_name("value")?;
    let compact: String = text(value, &doc.source)
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let callable = match compact.as_str() {
        "[]" => "list",
        "{}" => "dict",
        "set()" => "set",
        _ => return None,
    };
    Some(single_file(uri, vec![replace_node(value, callable)]))
}

/// REQ-CA-14: add `: Mapped[<type>]` to a bare `name = mapped_column(<SQLType>)`.
fn build_ca_14_edit(
    uri: &Uri,
    model_name: &str,
    col_name: &str,
    state: &WorkspaceState,
) -> Option<WorkspaceEdit> {
    let doc = load_doc(uri, model_name, state)?;
    let col = doc.model.columns.get(col_name)?;
    if col.annotated {
        return None;
    }
    let assign = assignment_at(&doc.tree, col.name_range)?;
    let left = assign.child_by_field_name("left")?;
    if left.kind() != "identifier" || assign.child_by_field_name("type").is_some() {
        return None;
    }
    let py_type = col
        .sql_type
        .as_ref()
        .and_then(py_type_of)
        .or_else(|| py_type_of(&col.mapped_type))?;
    let annotation = if col.args.nullable && !col.args.primary_key {
        format!("Optional[{py_type}]")
    } else {
        py_type
    };
    let at = point_pos(left.end_position());
    Some(single_file(
        uri,
        vec![insert_at(at, format!(": Mapped[{annotation}]"))],
    ))
}

/// REQ-CA-15: remove `nullable=False`, trimming the surrounding comma and whitespace.
fn build_ca_15_edit(
    uri: &Uri,
    model_name: &str,
    col_name: &str,
    state: &WorkspaceState,
) -> Option<WorkspaceEdit> {
    let doc = load_doc(uri, model_name, state)?;
    let col = doc.model.columns.get(col_name)?;
    let assign = assignment_at(&doc.tree, col.name_range)?;
    let args = call_args(assign)?;
    let kw = kwarg(args, "nullable", &doc.source)?;
    if text(kw.child_by_field_name("value")?, &doc.source) != "False" {
        return None;
    }
    let mut c = args.walk();
    let items: Vec<Node> = args.named_children(&mut c).collect();
    let real: Vec<Node> = items
        .iter()
        .copied()
        .filter(|n| n.kind() != "comment")
        .collect();
    let pos = real.iter().position(|n| n.id() == kw.id())?;

    let (start, end) = if real.len() == 1 {
        // Only argument: empty the parentheses.
        (args.start_byte() + 1, args.end_byte() - 1)
    } else if let Some(next) = real.get(pos + 1) {
        (kw.start_byte(), next.start_byte())
    } else {
        (real[pos - 1].end_byte(), kw.end_byte())
    };
    let swallows_comment = items
        .iter()
        .any(|n| n.kind() == "comment" && n.start_byte() >= start && n.end_byte() <= end);
    if swallows_comment {
        return None;
    }
    let edit = TextEdit {
        range: Range {
            start: offset_pos(&doc.source, start),
            end: offset_pos(&doc.source, end),
        },
        new_text: String::new(),
    };
    Some(single_file(uri, vec![edit]))
}

/// REQ-CA-16: insert `name="uq_<table>_<cols>"` into an unnamed constraint.
fn build_ca_16_edit(
    uri: &Uri,
    model_name: &str,
    index: usize,
    state: &WorkspaceState,
) -> Option<WorkspaceEdit> {
    let doc = load_doc(uri, model_name, state)?;
    let ta = doc.model.table_args.get(index)?;
    let prefix = match ta.kind.as_str() {
        "UniqueConstraint" => "uq",
        "ForeignKeyConstraint" => "fk",
        _ => return None,
    };
    let table = doc.model.table_name.as_deref()?;
    if ta.columns.is_empty() {
        return None;
    }
    let name = format!("{prefix}_{table}_{}", ta.columns.join("_"));
    let start = Point {
        row: ta.full_range.start_line as usize,
        column: ta.full_range.start_col as usize,
    };
    let mut node = node_at(&doc.tree, ta.full_range)?;
    while node.kind() != "call" || node.start_position() != start {
        node = node.parent()?;
    }
    let args = node.child_by_field_name("arguments")?;
    if args.kind() != "argument_list" || kwarg(args, "name", &doc.source).is_some() {
        return None;
    }
    let edits = append_arg_edits(&doc.source, args, &format!("name=\"{name}\""))?;
    Some(single_file(uri, edits))
}

/// The conventional `naming_convention` scaffold (F02 REQ-LINT-04), one entry per line.
fn naming_convention_block() -> Vec<String> {
    [
        "metadata = MetaData(naming_convention={",
        "    \"ix\": \"ix_%(column_0_label)s\",",
        "    \"uq\": \"uq_%(table_name)s_%(column_0_name)s\",",
        "    \"fk\": \"fk_%(table_name)s_%(column_0_name)s_%(referred_table_name)s\",",
        "    \"pk\": \"pk_%(table_name)s\",",
        "})",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// REQ-CA-17: scaffold `metadata = MetaData(naming_convention={...})` in the base class body.
fn build_ca_17_edit(uri: &Uri, base_name: &str, state: &WorkspaceState) -> Option<WorkspaceEdit> {
    let (source, tree) = load_source(uri, state)?;
    let range = state
        .file_facts
        .get(uri)?
        .declarative_bases
        .iter()
        .find(|b| !b.legacy_call && !b.naming_convention && b.name == base_name)?
        .range;
    let class = find_class_node(&tree, range)?;
    if class.start_position().column != 0 {
        return None;
    }
    let body = class.child_by_field_name("body")?;
    let mut c = body.walk();
    let stmts: Vec<Node> = body
        .named_children(&mut c)
        .filter(|n| n.kind() != "comment")
        .collect();
    let block = naming_convention_block();

    let body_edit = match stmts.as_slice() {
        [only] if only.kind() == "pass_statement" => {
            if only.start_position().row == class_colon_row(class)? {
                return None;
            }
            let indent = indent_before(&source, *only)?;
            replace_node(*only, &block.join(&format!("\n{indent}")))
        }
        _ => class_body_append_edit(&source, class, &block)?,
    };
    let mut edits = Vec::new();
    if let Some(imp) = import_edit(
        &source,
        &tree,
        "sqlalchemy",
        "MetaData",
        point_pos(class.start_position()),
    ) {
        edits.push(imp);
    }
    edits.push(body_edit);
    Some(single_file(uri, edits))
}

/// Columns to list in `foreign_keys=`: the composite `ForeignKeyConstraint` columns aimed at
/// `target`, else the model's single-column FKs to it (at least two).
fn fk_candidates(model: &Model, target: &Model) -> Option<Vec<Column>> {
    let to_target = |table: &str| {
        table == target.name
            || target
                .table_name
                .as_deref()
                .is_some_and(|t| table == t || last_segment(table) == t)
    };
    for ta in &model.table_args {
        if ta.kind != "ForeignKeyConstraint" || ta.columns.len() < 2 {
            continue;
        }
        let aimed = !ta.referred_columns.is_empty()
            && ta.referred_columns.iter().all(|r| to_target(&r.table));
        if aimed {
            return ta
                .columns
                .iter()
                .map(|c| model.column_by_db_name(c).cloned())
                .collect();
        }
    }
    let mut cols: Vec<Column> = model
        .all_columns()
        .filter(|c| {
            c.foreign_key
                .as_ref()
                .is_some_and(|fk| to_target(&fk.table))
        })
        .cloned()
        .collect();
    if cols.len() < 2 {
        return None;
    }
    cols.sort_by(|a, b| {
        (
            a.origin.is_some(),
            a.name_range.start_line,
            a.name_range.start_col,
            &a.name,
        )
            .cmp(&(
                b.origin.is_some(),
                b.name_range.start_line,
                b.name_range.start_col,
                &b.name,
            ))
    });
    Some(cols)
}

/// REQ-CA-18: scaffold `foreign_keys=[...]` on the relationship. Bare names are used when
/// every column is declared above the relationship; otherwise the string form
/// `"[Model.col, ...]"` (resolved lazily by SQLAlchemy).
fn build_ca_18_edit(
    uri: &Uri,
    model_name: &str,
    rel_name: &str,
    state: &WorkspaceState,
) -> Option<WorkspaceEdit> {
    let doc = load_doc(uri, model_name, state)?;
    let rel = doc.model.relationships.get(rel_name)?;
    if rel.has_foreign_keys {
        return None;
    }
    let (_, target) = state.find_model(&rel.target_model)?;
    let cols = fk_candidates(&doc.model, &target)?;
    let rel_pos = (rel.name_range.start_line, rel.name_range.start_col);
    let declared_above = cols.iter().all(|c| {
        c.origin.is_none()
            && doc.model.columns.contains_key(&c.name)
            && (c.name_range.start_line, c.name_range.start_col) < rel_pos
    });
    let arg = if declared_above {
        let names: Vec<&str> = cols.iter().map(|c| c.name.as_str()).collect();
        format!("foreign_keys=[{}]", names.join(", "))
    } else {
        let names: Vec<String> = cols
            .iter()
            .map(|c| format!("{model_name}.{}", c.name))
            .collect();
        format!("foreign_keys=\"[{}]\"", names.join(", "))
    };
    let assign = assignment_at(&doc.tree, rel.name_range)?;
    let args = call_args(assign)?;
    Some(single_file(uri, append_arg_edits(&doc.source, args, &arg)?))
}

/// REQ-CA-19: rename `import sqlalchemy as <alias>` and every use of `<alias>` to `sa`.
/// Declines when `sa` is already a name in the file or `<alias>` is rebound anywhere
/// (a parameter, assignment target, ...), since the uses could not be told apart.
fn build_ca_19_edit(uri: &Uri, alias: &str, state: &WorkspaceState) -> Option<WorkspaceEdit> {
    let (source, tree) = load_source(uri, state)?;
    let mut edits: Vec<TextEdit> = Vec::new();
    let mut imported = false;
    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        let mut c = node.walk();
        stack.extend(node.children(&mut c));
        if node.kind() != "identifier" {
            continue;
        }
        let name = text(node, &source);
        if name != alias && name != "sa" {
            continue;
        }
        let parent = node.parent()?;
        let is_field = |f: &str| {
            parent
                .child_by_field_name(f)
                .is_some_and(|n| n.id() == node.id())
        };
        match parent.kind() {
            "attribute" if is_field("attribute") => continue,
            "keyword_argument" if is_field("name") => continue,
            _ => {}
        }
        if name == "sa" {
            return None;
        }
        match parent.kind() {
            "aliased_import" if is_field("alias") => {
                if text(parent.child_by_field_name("name")?, &source) != "sqlalchemy" {
                    return None;
                }
                imported = true;
            }
            "parameters"
            | "typed_parameter"
            | "global_statement"
            | "nonlocal_statement"
            | "pattern_list"
            | "tuple_pattern"
            | "list_pattern"
            | "list_splat_pattern"
            | "as_pattern"
            | "dotted_name"
            | "import_from_statement" => return None,
            "default_parameter"
            | "typed_default_parameter"
            | "function_definition"
            | "class_definition"
            | "named_expression"
                if is_field("name") =>
            {
                return None;
            }
            "for_statement" | "for_in_clause" | "assignment" | "augmented_assignment"
                if is_field("left") =>
            {
                return None;
            }
            _ => {}
        }
        edits.push(replace_node(node, "sa"));
    }
    if !imported {
        return None;
    }
    edits.sort_by_key(|e| (pos_key(e.range.start), pos_key(e.range.end)));
    Some(single_file(uri, edits))
}

// ── Shared edit helpers ───────────────────────────────────────────────────────

struct Doc {
    source: String,
    tree: Tree,
    model: Model,
}

fn load_source(uri: &Uri, state: &WorkspaceState) -> Option<(String, Tree)> {
    let source = state.file_sources.get(uri)?.clone();
    let tree = parse_python(&source)?;
    Some((source, tree))
}

fn load_doc(uri: &Uri, model_name: &str, state: &WorkspaceState) -> Option<Doc> {
    let (source, tree) = load_source(uri, state)?;
    let model = state
        .file_models
        .get(uri)?
        .iter()
        .find(|m| m.name == model_name)?
        .clone();
    Some(Doc {
        source,
        tree,
        model,
    })
}

fn single_file(uri: &Uri, edits: Vec<TextEdit>) -> WorkspaceEdit {
    let mut changes = HashMap::new();
    changes.insert(uri.clone(), edits);
    WorkspaceEdit::new(changes)
}

fn text<'s>(node: Node, source: &'s str) -> &'s str {
    source.get(node.byte_range()).unwrap_or("")
}

fn node_range(node: Node) -> Range {
    Range {
        start: point_pos(node.start_position()),
        end: point_pos(node.end_position()),
    }
}

fn replace_node(node: Node, new_text: &str) -> TextEdit {
    TextEdit {
        range: node_range(node),
        new_text: new_text.to_string(),
    }
}

fn insert_at(at: Position, new_text: String) -> TextEdit {
    TextEdit {
        range: Range { start: at, end: at },
        new_text,
    }
}

/// Position (UTF-8 byte column) of a byte offset in `source`.
fn offset_pos(source: &str, offset: usize) -> Position {
    let before = source.get(..offset).unwrap_or(source);
    let line_start = before.rfind('\n').map_or(0, |i| i + 1);
    Position {
        line: before.matches('\n').count() as u32,
        character: (before.len() - line_start) as u32,
    }
}

fn last_segment(s: &str) -> &str {
    s.rsplit('.').next().unwrap_or(s)
}

/// The smallest node spanning `r`.
fn node_at(tree: &Tree, r: MRange) -> Option<Node<'_>> {
    let start = Point {
        row: r.start_line as usize,
        column: r.start_col as usize,
    };
    let end = Point {
        row: r.end_line as usize,
        column: r.end_col as usize,
    };
    tree.root_node().descendant_for_point_range(start, end)
}

/// The `assignment` whose left side starts at `name_range`.
fn assignment_at(tree: &Tree, name_range: MRange) -> Option<Node<'_>> {
    let at = Point {
        row: name_range.start_line as usize,
        column: name_range.start_col as usize,
    };
    let mut node = node_at(tree, name_range)?;
    loop {
        if node.kind() == "assignment"
            && node
                .child_by_field_name("left")
                .is_some_and(|l| l.start_position() == at)
        {
            return Some(node);
        }
        node = node.parent()?;
    }
}

/// The `argument_list` of the call on an assignment's right-hand side.
fn call_args(assign: Node) -> Option<Node> {
    let call = assign.child_by_field_name("right")?;
    if call.kind() != "call" {
        return None;
    }
    let args = call.child_by_field_name("arguments")?;
    (args.kind() == "argument_list").then_some(args)
}

fn kwarg<'t>(args: Node<'t>, name: &str, source: &str) -> Option<Node<'t>> {
    let mut c = args.walk();
    args.named_children(&mut c).find(|n| {
        n.kind() == "keyword_argument"
            && n.child_by_field_name("name")
                .is_some_and(|k| text(k, source) == name)
    })
}

/// The text of a plain single-quoted/double-quoted identifier-like string literal.
fn plain_identifier_string(node: Node, source: &str) -> Option<String> {
    if node.kind() != "string" {
        return None;
    }
    let t = text(node, source);
    let q = t.chars().next().filter(|q| *q == '"' || *q == '\'')?;
    let inner = t.strip_prefix(q)?.strip_suffix(q)?;
    (!inner.is_empty() && inner.chars().all(|c| c.is_alphanumeric() || c == '_'))
        .then(|| inner.to_string())
}

fn class_colon_row(class: Node) -> Option<usize> {
    let mut c = class.walk();
    class
        .children(&mut c)
        .find(|n| n.kind() == ":")
        .map(|n| n.start_position().row)
}

/// The indentation preceding `node` on its line, when only whitespace precedes it.
fn indent_before<'s>(source: &'s str, node: Node) -> Option<&'s str> {
    let line = source.lines().nth(node.start_position().row)?;
    let prefix = line.get(..node.start_position().column)?;
    prefix.trim().is_empty().then_some(prefix)
}

/// Append `lines` after the last statement of a multi-line class body, at the body's
/// indentation. Insertion is at the end of the statement's last line, so a trailing comment
/// stays put. A one-line body (`class A(B): pass`) yields `None`.
fn class_body_append_edit(source: &str, class: Node, lines: &[String]) -> Option<TextEdit> {
    let body = class.child_by_field_name("body")?;
    let mut c = body.walk();
    let stmts: Vec<Node> = body
        .named_children(&mut c)
        .filter(|n| n.kind() != "comment")
        .collect();
    let first = *stmts.first()?;
    let last = *stmts.last()?;
    if first.start_position().row == class_colon_row(class)? {
        return None;
    }
    let indent = indent_before(source, first)?;
    let row = last.end_position().row;
    let line = source.lines().nth(row)?;
    let at = Position {
        line: row as u32,
        character: line.len() as u32,
    };
    let new_text = lines.iter().fold(String::new(), |mut s, l| {
        s.push('\n');
        s.push_str(indent);
        s.push_str(l);
        s
    });
    Some(insert_at(at, new_text))
}

/// The edit that makes `from <module> import <name>` available, or `None` when `name` is
/// already imported. Extends an existing `from <module> import ...`, else adds a line after
/// the last top-level import, else inserts at `fallback`.
fn import_edit(
    source: &str,
    tree: &Tree,
    module: &str,
    name: &str,
    fallback: Position,
) -> Option<TextEdit> {
    let root = tree.root_node();
    let mut c = root.walk();
    let mut last_import: Option<Node> = None;
    let mut same_module_last_name: Option<Node> = None;
    for stmt in root.named_children(&mut c) {
        match stmt.kind() {
            "import_statement" => last_import = Some(stmt),
            "import_from_statement" => {
                last_import = Some(stmt);
                let module_text = stmt
                    .child_by_field_name("module_name")
                    .map_or("", |m| text(m, source));
                let mut nc = stmt.walk();
                let names: Vec<Node> = stmt.children_by_field_name("name", &mut nc).collect();
                if names.iter().any(|n| text(*n, source) == name) {
                    return None;
                }
                if module_text == module {
                    let mut wc = stmt.walk();
                    let wildcard = stmt
                        .named_children(&mut wc)
                        .any(|n| n.kind() == "wildcard_import");
                    if wildcard {
                        return None;
                    }
                    if let Some(last) = names.last() {
                        same_module_last_name.get_or_insert(*last);
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(last_name) = same_module_last_name {
        return Some(insert_at(
            point_pos(last_name.end_position()),
            format!(", {name}"),
        ));
    }
    if let Some(imp) = last_import {
        let row = imp.end_position().row;
        let line = source.lines().nth(row)?;
        let at = Position {
            line: row as u32,
            character: line.len() as u32,
        };
        return Some(insert_at(at, format!("\nfrom {module} import {name}")));
    }
    Some(insert_at(
        fallback,
        format!("from {module} import {name}\n\n"),
    ))
}

/// The Python type a SQL column type maps to (REQ-CA-14); `None` when unclassifiable.
fn py_type_of(t: &MappedType) -> Option<String> {
    let s = match t {
        MappedType::Int => "int",
        MappedType::Str => "str",
        MappedType::Float => "float",
        MappedType::Bool => "bool",
        MappedType::DateTime => "datetime.datetime",
        MappedType::SqlType { name, .. } => match last_segment(name) {
            "String" | "Text" | "Unicode" | "UnicodeText" => "str",
            "Integer" | "BigInteger" | "SmallInteger" => "int",
            "Boolean" => "bool",
            "DateTime" => "datetime.datetime",
            "Float" => "float",
            "Numeric" => "decimal.Decimal",
            _ => return None,
        },
        _ => return None,
    };
    Some(s.to_string())
}

/// The Python type to write in `Mapped[...]` for a column: its annotation when scalar,
/// else the one inferred from its SQL type.
fn column_py_type(col: &Column) -> Option<String> {
    match &col.mapped_type {
        MappedType::Unknown(s) if col.annotated && !s.is_empty() => Some(s.clone()),
        t => py_type_of(t).or_else(|| col.sql_type.as_ref().and_then(py_type_of)),
    }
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
    let args = call_args(node)?;
    append_arg_edits(source, args, &format!("back_populates=\"{value}\""))
}

/// Edits appending the argument `kw` after the last argument of `args`: no leading comma for
/// an empty call, no extra comma after an existing trailing comma, and one-per-line layouts
/// keep their indentation (the new argument goes on its own line).
fn append_arg_edits(source: &str, args: Node, kw: &str) -> Option<Vec<TextEdit>> {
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
        return Some(vec![insert(open, kw.to_string())]);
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

// ── String ⇄ expression refactors ─────────────────────────────────────────────

/// Relationship kwargs SQLAlchemy takes either as an expression or as a string it evaluates
/// when the mappers are configured.
const EXPR_KWARGS: &[&str] = &[
    "order_by",
    "foreign_keys",
    "remote_side",
    "primaryjoin",
    "secondaryjoin",
];

/// Callables an expression may call and still be written as a string: SQLAlchemy's string
/// evaluator provides them.
const STRING_SAFE_CALLS: &[&str] = &["and_", "or_", "not_", "foreign", "remote", "desc", "asc"];

/// Python keywords the string-kwarg tokenizer reports as chain heads.
const PY_KEYWORDS: &[&str] = &[
    "None", "True", "False", "and", "or", "not", "in", "is", "if", "else", "lambda", "for",
];

/// A (row, byte column) position, ordered.
type Pt = (usize, usize);

fn pt(p: Point) -> Pt {
    (p.row, p.column)
}

/// `req` touches `r`, both ends inclusive (a caret at either edge of a literal counts).
fn touches(req: &Range, r: MRange) -> bool {
    (req.start.line, req.start.character) <= (r.end_line, r.end_col)
        && (req.end.line, req.end.character) >= (r.start_line, r.start_col)
}

fn within(inner: MRange, outer: MRange) -> bool {
    (inner.start_line, inner.start_col) >= (outer.start_line, outer.start_col)
        && (inner.end_line, inner.end_col) <= (outer.end_line, outer.end_col)
}

/// `s` is `a.b.c`: identifier segments joined by dots.
fn is_dotted_name(s: &str) -> bool {
    s.split('.')
        .all(|seg| !seg.is_empty() && seg.chars().all(|c| c.is_alphanumeric() || c == '_'))
}

/// Where a module-level name comes from.
enum Origin {
    /// A class defined in this file: its node and its (possibly decorated) statement.
    Class { def: MRange, stmt: MRange },
    /// `from <level dots><module> import name [as ...]`.
    Import {
        level: usize,
        module: String,
        name: String,
    },
    /// Any other binding (function, assignment, `import a.b`, ...).
    Other,
}

/// Names bound at module level when the file runs: top-level classes, functions, assignments
/// and imports, each with the position its statement ends at (the name is usable after it).
/// Statements nested in a block (`if TYPE_CHECKING:`, `try:`) do not count.
struct Bindings {
    /// Every binding of a name, in source order.
    names: HashMap<String, Vec<(Pt, Origin)>>,
    /// Top-level variables assigned one of this file's Core `Table(...)` calls:
    /// (variable, table key as `secondary=` names it).
    tables: Vec<(String, String)>,
}

impl Bindings {
    fn new(tree: &Tree, source: &str, core_tables: &[CoreTable]) -> Self {
        let mut b = Bindings {
            names: HashMap::new(),
            tables: Vec::new(),
        };
        let root = tree.root_node();
        let mut c = root.walk();
        for stmt in root.named_children(&mut c) {
            let end = pt(stmt.end_position());
            match stmt.kind() {
                "class_definition" | "function_definition" => b.bind_field(stmt, stmt, source, end),
                "decorated_definition" => {
                    if let Some(def) = stmt.child_by_field_name("definition") {
                        b.bind_field(def, stmt, source, end);
                    }
                }
                "import_statement" => {
                    let mut nc = stmt.walk();
                    for name in stmt.children_by_field_name("name", &mut nc) {
                        let bound = if name.kind() == "aliased_import" {
                            name.child_by_field_name("alias").map(|a| text(a, source))
                        } else {
                            // `import a.b` binds `a`.
                            text(name, source).split('.').next()
                        };
                        if let Some(n) = bound {
                            b.bind(n, end, Origin::Other);
                        }
                    }
                }
                "import_from_statement" => {
                    let module = stmt
                        .child_by_field_name("module_name")
                        .map_or("", |m| text(m, source));
                    let module_name = module.trim_start_matches('.');
                    let level = module.len() - module_name.len();
                    let mut nc = stmt.walk();
                    for name in stmt.children_by_field_name("name", &mut nc) {
                        let (bound, orig) = if name.kind() == "aliased_import" {
                            (
                                name.child_by_field_name("alias").map(|a| text(a, source)),
                                name.child_by_field_name("name").map(|a| text(a, source)),
                            )
                        } else {
                            (Some(text(name, source)), Some(text(name, source)))
                        };
                        if let (Some(n), Some(orig)) = (bound, orig) {
                            let origin = Origin::Import {
                                level,
                                module: module_name.to_string(),
                                name: orig.to_string(),
                            };
                            b.bind(n, end, origin);
                        }
                    }
                }
                "expression_statement" => {
                    let mut ec = stmt.walk();
                    for expr in stmt.named_children(&mut ec) {
                        b.bind_assignment(expr, source, end, core_tables);
                    }
                }
                _ => {}
            }
        }
        b
    }

    fn bind(&mut self, name: &str, end: Pt, origin: Origin) {
        self.names
            .entry(name.to_string())
            .or_default()
            .push((end, origin));
    }

    fn bind_field(&mut self, def: Node, stmt: Node, source: &str, end: Pt) {
        if let Some(n) = def.child_by_field_name("name") {
            let origin = if def.kind() == "class_definition" {
                Origin::Class {
                    def: ts_range(def),
                    stmt: ts_range(stmt),
                }
            } else {
                Origin::Other
            };
            self.bind(text(n, source), end, origin);
        }
    }

    fn bind_assignment(&mut self, node: Node, source: &str, end: Pt, core_tables: &[CoreTable]) {
        if node.kind() != "assignment" {
            return;
        }
        // `x: T` without a value binds nothing.
        let Some(right) = node.child_by_field_name("right") else {
            return;
        };
        if let Some(left) = node.child_by_field_name("left") {
            self.bind_target(left, source, end);
            if left.kind() == "identifier" && right.kind() == "call" {
                let r = ts_range(right);
                if let Some(t) = core_tables.iter().find(|t| t.full_range == r) {
                    let key = match &t.schema {
                        Some(s) => format!("{s}.{}", t.name),
                        None => t.name.clone(),
                    };
                    self.tables.push((text(left, source).to_string(), key));
                }
            }
        }
        // `a = b = x`
        self.bind_assignment(right, source, end, core_tables);
    }

    fn bind_target(&mut self, target: Node, source: &str, end: Pt) {
        match target.kind() {
            "identifier" => self.bind(text(target, source), end, Origin::Other),
            "pattern_list" | "tuple_pattern" | "list_pattern" => {
                let mut c = target.walk();
                for t in target.named_children(&mut c) {
                    self.bind_target(t, source, end);
                }
            }
            _ => {}
        }
    }

    /// `name` is bound by the time code at `at` runs.
    fn bound_before(&self, name: &str, at: Pt) -> bool {
        self.latest(name, at).is_some()
    }

    /// What `name` is bound to at `at`: its last binding that completed by then.
    fn latest(&self, name: &str, at: Pt) -> Option<&Origin> {
        self.names
            .get(name)?
            .iter()
            .rev()
            .find(|(end, _)| *end <= at)
            .map(|(_, o)| o)
    }
}

/// Path components of `p` as module-path segments: no `.py`, a package's `__init__` dropped.
fn module_segments(p: &std::path::Path) -> Vec<String> {
    let mut segs: Vec<String> = p
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if let Some(last) = segs.last_mut() {
        if let Some(stem) = last.strip_suffix(".py") {
            *last = stem.to_string();
        }
    }
    if segs.last().is_some_and(|s| s == "__init__") {
        segs.pop();
    }
    segs
}

/// The module `from <level dots><segs> import ...` written in the file at `importer` is the
/// file `target`. Absolute modules match a path suffix (source roots are unknown).
fn module_is(
    importer: &std::path::Path,
    level: usize,
    segs: &[&str],
    target: &std::path::Path,
) -> bool {
    let target = module_segments(target);
    if level == 0 {
        return !segs.is_empty()
            && target.len() >= segs.len()
            && target[target.len() - segs.len()..]
                .iter()
                .zip(segs)
                .all(|(a, b)| a == b);
    }
    let mut base = importer.parent();
    for _ in 1..level {
        base = base.and_then(std::path::Path::parent);
    }
    let Some(base) = base else {
        return false;
    };
    let mut want = module_segments(&base.join("x"));
    want.pop();
    want.extend(segs.iter().map(|s| (*s).to_string()));
    want == target
}

/// Refactors toggling a reference between its string and expression forms, for every site
/// `req` touches in the models, mixins and Core tables of `uri`, in document order.
fn toggle_actions(
    uri: &Uri,
    req: &Range,
    models: &[Model],
    facts: Option<&FileFacts>,
    state: &WorkspaceState,
) -> Vec<CodeActionOrCommand> {
    let core_tables = facts.map_or(&[][..], |f| f.core_tables.as_slice());
    // Only `file_models`, `model_index` and `table_index` are read while this guard is held.
    let mixins_guard = state.file_mixins.get(uri);
    let mixins = mixins_guard.as_deref().map_or(&[][..], Vec::as_slice);
    if !models.iter().any(|m| touches(req, m.full_range))
        && !mixins.iter().any(|m| touches(req, m.full_range))
        && !core_tables.iter().any(|t| touches(req, t.full_range))
    {
        return Vec::new();
    }
    // `tree_for` reads `file_sources` itself: take that guard only afterwards.
    let Some(tree) = state.tree_for(uri) else {
        return Vec::new();
    };
    let Some(source) = state.file_sources.get(uri) else {
        return Vec::new();
    };
    let mut t = Toggles {
        uri,
        req,
        source: source.as_str(),
        tree: &tree,
        state,
        bindings: Bindings::new(&tree, source.as_str(), core_tables),
        quote: OnceCell::new(),
        out: Vec::new(),
    };
    for m in models.iter().filter(|m| touches(req, m.full_range)) {
        t.attributes(Some(m), m.columns.values(), m.relationships.values());
        for fk in m.table_args.iter().flat_map(|ta| &ta.referred_columns) {
            t.fk_fact(fk, true);
        }
    }
    for m in mixins.iter().filter(|m| touches(req, m.full_range)) {
        t.attributes(
            None,
            m.attributes.columns.values(),
            m.attributes.relationships.values(),
        );
    }
    for ct in core_tables.iter().filter(|ct| touches(req, ct.full_range)) {
        t.core_table(ct.full_range);
    }
    let mut out = t.out;
    // A site shared by a model and its same-file mixin is offered once.
    out.sort_by_key(|(at, _)| *at);
    out.dedup_by_key(|(at, _)| *at);
    out.into_iter()
        .map(|(_, a)| CodeActionOrCommand::CodeAction(a))
        .collect()
}

/// One code-action request's toggle search over a file.
struct Toggles<'a> {
    uri: &'a Uri,
    req: &'a Range,
    source: &'a str,
    tree: &'a Tree,
    state: &'a WorkspaceState,
    bindings: Bindings,
    /// The file's prevailing quote character, computed on first use.
    quote: OnceCell<char>,
    /// Actions keyed by the (start, end) of the text they replace.
    out: Vec<((Pt, Pt), CodeAction)>,
}

impl Toggles<'_> {
    /// `name` is bound at `at` to the class of the indexed model of that name: its own class
    /// in this file, or an import that reaches the file declaring it.
    fn bound_model(&self, name: &str, at: Pt) -> bool {
        let Some((model_uri, model)) = self.state.find_model(name) else {
            return false;
        };
        match self.bindings.latest(name, at) {
            Some(Origin::Class { def, stmt }) => {
                model_uri == *self.uri && (model.full_range == *def || model.full_range == *stmt)
            }
            Some(Origin::Import {
                level,
                module,
                name: imported,
            }) => imported == name && self.import_reaches(*level, module, name, &model_uri),
            _ => false,
        }
    }

    /// `from <level dots><module> import <name>` in this file gets the class `name` declared in
    /// `model_uri`: the module is that file, or a package whose `__init__.py` imports it.
    fn import_reaches(&self, level: usize, module: &str, name: &str, model_uri: &Uri) -> bool {
        let (Some(importer), Some(model_path)) =
            (self.uri.to_file_path(), model_uri.to_file_path())
        else {
            return false;
        };
        let segs: Vec<&str> = module.split('.').filter(|s| !s.is_empty()).collect();
        if module_is(&importer, level, &segs, &model_path) {
            return true;
        }
        let inits: Vec<(Uri, std::path::PathBuf)> = self
            .state
            .file_sources
            .iter()
            .filter_map(|e| {
                let p = e.key().to_file_path()?.into_owned();
                (p.file_name().is_some_and(|f| f == "__init__.py")
                    && module_is(&importer, level, &segs, &p))
                .then(|| (e.key().clone(), p))
            })
            .collect();
        inits.iter().any(|(init_uri, init_path)| {
            let Some(tree) = self.state.tree_for(init_uri) else {
                return false;
            };
            let Some(src) = self.state.file_sources.get(init_uri) else {
                return false;
            };
            let b = Bindings::new(&tree, src.as_str(), &[]);
            match b.latest(name, (usize::MAX, usize::MAX)) {
                Some(Origin::Import {
                    level,
                    module,
                    name: imported,
                }) => {
                    let segs: Vec<&str> = module.split('.').filter(|s| !s.is_empty()).collect();
                    imported == name && module_is(init_path, *level, &segs, &model_path)
                }
                _ => false,
            }
        })
    }

    fn push(&mut self, node: Node, title: String, new_text: &str) {
        let at = (pt(node.start_position()), pt(node.end_position()));
        self.out.push((
            at,
            CodeAction {
                title,
                kind: Some(CodeActionKind::REFACTOR),
                diagnostics: None,
                edit: Some(single_file(self.uri, vec![replace_node(node, new_text)])),
                command: None,
                is_preferred: None,
                disabled: None,
                data: None,
            },
        ));
    }

    /// `body` as a string literal in the file's prevailing quote style.
    fn string_lit(&self, body: &str) -> String {
        let q = *self
            .quote
            .get_or_init(|| prevailing_quote(self.tree, self.source));
        let mut s = String::with_capacity(body.len() + 2);
        s.push(q);
        for ch in body.chars() {
            if ch == q || ch == '\\' {
                s.push('\\');
            }
            s.push(ch);
        }
        s.push(q);
        s
    }

    fn attributes<'m>(
        &mut self,
        owner: Option<&Model>,
        columns: impl Iterator<Item = &'m Column>,
        rels: impl Iterator<Item = &'m Relationship>,
    ) {
        for col in columns.filter(|c| c.origin.is_none()) {
            if let Some(fk) = &col.foreign_key {
                self.fk_fact(fk, false);
            }
        }
        for rel in rels.filter(|r| r.origin.is_none() && touches(self.req, r.full_range)) {
            self.relationship(rel, owner);
        }
    }

    /// An extracted FK written verbatim at `fk.range` (`halves` set; alias-supplied FKs are not).
    fn fk_fact(&mut self, fk: &ForeignKeyRef, refcol: bool) {
        if fk.halves.is_none() || !touches(self.req, fk.range) {
            return;
        }
        let tree = self.tree;
        if let Some(node) = node_at(tree, fk.range).filter(|n| ts_range(*n) == fk.range) {
            self.fk_site(node, refcol);
        }
    }

    /// `ForeignKey(...)` targets and `ForeignKeyConstraint` refcolumns items of a Core table.
    fn core_table(&mut self, r: MRange) {
        let (tree, source) = (self.tree, self.source);
        let Some(call) = node_at(tree, r).filter(|n| ts_range(*n) == r) else {
            return;
        };
        let mut sites: Vec<(Node, bool)> = Vec::new();
        visit(call, &mut |n| {
            let Some(args) = n
                .child_by_field_name("arguments")
                .filter(|_| n.kind() == "call")
            else {
                return true;
            };
            match callee_name(n, source) {
                "ForeignKey" => {
                    if let Some(first) = positional(args).first() {
                        sites.push((*first, false));
                    }
                }
                "ForeignKeyConstraint" => {
                    let refcols = kwarg(args, "refcolumns", source)
                        .and_then(|k| k.child_by_field_name("value"))
                        .or_else(|| positional(args).get(1).copied())
                        .filter(|l| matches!(l.kind(), "list" | "tuple"));
                    if let Some(list) = refcols {
                        let mut c = list.walk();
                        sites.extend(
                            list.named_children(&mut c)
                                .filter(|i| i.kind() != "comment")
                                .map(|i| (i, true)),
                        );
                    }
                }
                _ => {}
            }
            true
        });
        for (node, refcol) in sites {
            self.fk_site(node, refcol);
        }
    }

    /// A FK target (`"users.id"` ⇄ `User.id`); `refcol` for a `ForeignKeyConstraint` item.
    fn fk_site(&mut self, node: Node, refcol: bool) {
        if !touches(self.req, ts_range(node)) {
            return;
        }
        let source = self.source;
        let title = |lit: &str| {
            if refcol {
                format!("Convert to `{lit}`")
            } else {
                format!("Convert to `ForeignKey({lit})`")
            }
        };
        match node.kind() {
            "string" => {
                let Some((table, column)) =
                    literal_content(node, source).and_then(|s| s.rsplit_once('.'))
                else {
                    return;
                };
                let Some((model, col)) = self.fk_target(table, column) else {
                    return;
                };
                if !self.bound_model(&model.name, pt(node.start_position())) {
                    return;
                }
                let expr = format!("{}.{}", model.name, col.name);
                self.push(node, title(&expr), &expr);
            }
            "attribute" => {
                let dotted = text(node, source);
                if !is_dotted_name(dotted) {
                    return;
                }
                let Some((head, column)) = dotted.rsplit_once('.') else {
                    return;
                };
                let Some((model, col)) = self.fk_target(head, column) else {
                    return;
                };
                if last_segment(head) != model.name {
                    return;
                }
                let Some(table) = model.table_name.as_deref() else {
                    return;
                };
                let target = match &model.schema {
                    Some(s) => format!("{s}.{table}.{}", col.db_name()),
                    None => format!("{table}.{}", col.db_name()),
                };
                let lit = self.string_lit(&target);
                self.push(node, title(&lit), &lit);
            }
            _ => {}
        }
    }

    /// The model and column a `table.column` / `Model.attr` pair resolves to.
    fn fk_target(&self, table: &str, column: &str) -> Option<(Model, Column)> {
        let fk = ForeignKeyRef {
            table: table.to_string(),
            column: column.to_string(),
            raw_text: String::new(),
            range: MRange::default(),
            halves: None,
        };
        let (_, model, col) = self.state.resolve_fk_target(&fk)?;
        let col = col?;
        Some((model, col))
    }

    fn relationship(&mut self, rel: &Relationship, owner: Option<&Model>) {
        let (tree, source) = (self.tree, self.source);
        if let Some(r) = rel.target_range.filter(|r| touches(self.req, *r)) {
            if let Some(node) = node_at(tree, r).filter(|n| ts_range(*n) == r) {
                self.rel_target(node, rel);
            }
        }
        let Some(args) = node_at(tree, rel.full_range)
            .and_then(|n| find_call(n, "relationship", source))
            .and_then(|call| call.child_by_field_name("arguments"))
        else {
            return;
        };
        let mut c = args.walk();
        for arg in args.named_children(&mut c) {
            if arg.kind() != "keyword_argument" {
                continue;
            }
            let (Some(key), Some(value)) = (
                arg.child_by_field_name("name"),
                arg.child_by_field_name("value"),
            ) else {
                continue;
            };
            if !touches(self.req, ts_range(value)) {
                continue;
            }
            let kw = text(key, source);
            if kw == "secondary" {
                self.secondary(value);
            } else if EXPR_KWARGS.contains(&kw) {
                if value.kind() == "string" {
                    self.string_to_expr(kw, value, rel);
                } else {
                    self.expr_to_string(kw, value, owner);
                }
            }
        }
    }

    /// `relationship("User")` ⇄ `relationship(User)`.
    fn rel_target(&mut self, node: Node, rel: &Relationship) {
        let source = self.source;
        match node.kind() {
            "string" => {
                let Some(content) = literal_content(node, source).filter(|s| is_dotted_name(s))
                else {
                    return;
                };
                let name = last_segment(content);
                if self.state.model_index.contains_key(name)
                    && self.bound_model(name, pt(node.start_position()))
                {
                    self.push(node, format!("Convert to `relationship({name})`"), name);
                }
            }
            "identifier" | "attribute"
                if self.state.model_index.contains_key(&rel.target_model) =>
            {
                let lit = self.string_lit(&rel.target_model);
                self.push(node, format!("Convert to `relationship({lit})`"), &lit);
            }
            _ => {}
        }
    }

    /// `secondary="post_tags"` ⇄ `secondary=post_tags` for a top-level `Table` variable.
    fn secondary(&mut self, value: Node) {
        let source = self.source;
        match value.kind() {
            "string" => {
                let Some(content) = literal_content(value, source) else {
                    return;
                };
                let at = pt(value.start_position());
                let Some(var) = self
                    .bindings
                    .tables
                    .iter()
                    .find(|(var, key)| key == content && self.bindings.bound_before(var, at))
                    .map(|(var, _)| var.clone())
                else {
                    return;
                };
                self.push(
                    value,
                    "Convert `secondary` to the table variable".into(),
                    &var,
                );
            }
            "identifier" => {
                let name = text(value, source);
                let Some(lit) = self
                    .bindings
                    .tables
                    .iter()
                    .find(|(var, _)| var == name)
                    .map(|(_, key)| self.string_lit(key))
                else {
                    return;
                };
                self.push(value, "Convert `secondary` to a string".into(), &lit);
            }
            _ => {}
        }
    }

    /// `order_by="Post.created_at.desc()"` → `order_by=Post.created_at.desc()` when every name
    /// the expression needs is bound before the relationship runs.
    fn string_to_expr(&mut self, kw: &str, value: Node, rel: &Relationship) {
        let Some(content) = literal_content(value, self.source) else {
            return;
        };
        let Some(names) = expression_names(content) else {
            return;
        };
        let at = pt(value.start_position());
        let vr = ts_range(value);
        let heads = rel
            .string_kwargs
            .iter()
            .filter(|s| s.kwarg == kw && within(s.content_range, vr))
            .flat_map(|s| s.mentions.iter().map(|m| m.model.as_str()))
            .filter(|h| !PY_KEYWORDS.contains(h));
        if names
            .iter()
            .map(String::as_str)
            .chain(heads)
            .all(|n| self.bindings.bound_before(n, at))
        {
            self.push(value, format!("Convert `{kw}` to an expression"), content);
        }
    }

    /// `order_by=Post.created_at` → `order_by="Post.created_at"` for an expression SQLAlchemy
    /// can evaluate from a string: every name resolves in its registry (a model class, or the
    /// owning model's attribute, written qualified).
    fn expr_to_string(&mut self, kw: &str, value: Node, owner: Option<&Model>) {
        let mut bare = Vec::new();
        if !self.string_safe_expr(value, owner, &mut bare) {
            return;
        }
        let expr = text(value, self.source);
        let mut qualified = String::with_capacity(expr.len());
        let mut done = 0;
        for at in bare {
            let at = at - value.start_byte();
            qualified.push_str(&expr[done..at]);
            if let Some(o) = owner {
                qualified.push_str(&o.name);
                qualified.push('.');
            }
            done = at;
        }
        qualified.push_str(&expr[done..]);
        let lit = self.string_lit(&one_line(&qualified));
        self.push(value, format!("Convert `{kw}` to a string"), &lit);
    }

    /// `node` is an expression SQLAlchemy can evaluate from a string: dotted names headed by a
    /// model class, lists/tuples of them, comparison and boolean operators, and direct calls to
    /// [`STRING_SAFE_CALLS`]. A bare name that is an attribute of `owner` is accepted too; its
    /// byte offset is pushed on `bare` so the caller can qualify it. Import aliases and
    /// module-qualified heads are not names the string evaluator knows.
    fn string_safe_expr(&self, node: Node, owner: Option<&Model>, bare: &mut Vec<usize>) -> bool {
        let source = self.source;
        let all_children = |n: Node, bare: &mut Vec<usize>| {
            let mut c = n.walk();
            n.named_children(&mut c)
                .all(|ch| self.string_safe_expr(ch, owner, bare))
        };
        match node.kind() {
            "identifier" => {
                let name = text(node, source);
                if self.state.model_index.contains_key(name) {
                    return true;
                }
                let owned = owner
                    .is_some_and(|o| o.column(name).is_some() || o.relationship(name).is_some());
                if owned {
                    bare.push(node.start_byte());
                }
                owned
            }
            "attribute" => node
                .child_by_field_name("object")
                .is_some_and(|o| self.string_safe_expr(o, owner, bare)),
            "list"
            | "tuple"
            | "parenthesized_expression"
            | "comparison_operator"
            | "boolean_operator"
            | "not_operator" => all_children(node, bare),
            "call" => {
                let Some(f) = node.child_by_field_name("function") else {
                    return false;
                };
                STRING_SAFE_CALLS.contains(&callee_name(node, source))
                    && match f.kind() {
                        "identifier" => true,
                        "attribute" => self.string_safe_expr(f, owner, bare),
                        _ => false,
                    }
                    && node
                        .child_by_field_name("arguments")
                        .is_some_and(|a| a.kind() == "argument_list" && all_children(a, bare))
            }
            _ => false,
        }
    }
}

/// Visit `root` and its descendants in document order until `f` returns false; false when
/// stopped early.
fn visit<'t>(root: Node<'t>, f: &mut impl FnMut(Node<'t>) -> bool) -> bool {
    let mut cursor = root.walk();
    loop {
        if !f(cursor.node()) {
            return false;
        }
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return true;
            }
        }
    }
}

/// The last dotted segment of a call's callee (`desc` for `Post.created_at.desc()`).
fn callee_name<'s>(call: Node, source: &'s str) -> &'s str {
    call.child_by_field_name("function")
        .map_or("", |f| last_segment(text(f, source)))
}

/// The first call to `name` (by callee last segment) in `node`.
fn find_call<'t>(node: Node<'t>, name: &str, source: &str) -> Option<Node<'t>> {
    let mut found = None;
    visit(node, &mut |n| {
        if n.kind() == "call" && callee_name(n, source) == name {
            found = Some(n);
            return false;
        }
        true
    });
    found
}

fn positional(args: Node) -> Vec<Node> {
    let mut c = args.walk();
    args.named_children(&mut c)
        .filter(|n| !matches!(n.kind(), "keyword_argument" | "comment"))
        .collect()
}

/// The content between the quotes of a plain string literal: no f/b prefix, no backslash
/// (escapes would change the text when it is turned into code).
fn literal_content<'s>(node: Node, source: &'s str) -> Option<&'s str> {
    if node.kind() != "string" {
        return None;
    }
    let (mut start, mut end) = (None, None);
    let mut c = node.walk();
    for ch in node.children(&mut c) {
        match ch.kind() {
            "string_start" if !text(ch, source).contains(['f', 'F', 'b', 'B']) => {
                start = Some(ch.end_byte());
            }
            "string_end" => end = Some(ch.start_byte()),
            _ => {}
        }
    }
    source.get(start?..end?).filter(|s| !s.contains('\\'))
}

/// The quote character most single-quoted-style literals of the file use (`"` on a tie);
/// triple-quoted strings (docstrings) do not count.
fn prevailing_quote(tree: &Tree, source: &str) -> char {
    let (mut single, mut double) = (0usize, 0usize);
    visit(tree.root_node(), &mut |n| {
        if n.kind() == "string_start" {
            let t = text(n, source);
            if !(t.ends_with("\"\"\"") || t.ends_with("'''")) {
                if t.ends_with('\'') {
                    single += 1;
                } else {
                    double += 1;
                }
            }
        }
        true
    });
    if single > double { '\'' } else { '"' }
}

/// The bare names (chain heads, callees, operands) a string-evaluated expression needs bound,
/// or `None` when `expr` is not one expression usable as an argument value as is, or holds a
/// comment.
fn expression_names(expr: &str) -> Option<Vec<String>> {
    let wrapped = format!("({expr}\n)");
    let tree = parse_python(&wrapped)?;
    let root = tree.root_node();
    if root.has_error() || root.named_child_count() != 1 {
        return None;
    }
    let stmt = root.named_child(0)?;
    if stmt.kind() != "expression_statement" || stmt.named_child_count() != 1 {
        return None;
    }
    // A tuple (`A.x, B.y`) would split into several arguments once unquoted.
    let paren = stmt
        .named_child(0)
        .filter(|e| e.kind() == "parenthesized_expression")?;
    let mut names = Vec::new();
    let plain = visit(paren, &mut |n| match n.kind() {
        "comment" => false,
        "identifier" => {
            let is_field = |p: Node, field: &str| {
                p.child_by_field_name(field)
                    .is_some_and(|f| f.id() == n.id())
            };
            let named_by_parent = n.parent().is_some_and(|p| {
                (p.kind() == "attribute" && is_field(p, "attribute"))
                    || (p.kind() == "keyword_argument" && is_field(p, "name"))
            });
            if !named_by_parent {
                names.push(text(n, &wrapped).to_string());
            }
            true
        }
        _ => true,
    });
    plain.then_some(names)
}

/// `expr` on one line: a line break with its indentation becomes one space, or nothing right
/// inside brackets.
fn one_line(expr: &str) -> String {
    let mut out = String::with_capacity(expr.len());
    for line in expr.lines() {
        let line = line.trim().trim_end_matches('\\').trim_end();
        if line.is_empty() {
            continue;
        }
        if !out.is_empty() && !out.ends_with(['(', '[']) && !line.starts_with([')', ']']) {
            out.push(' ');
        }
        out.push_str(line);
    }
    out
}

// ── Unit tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::types::{Model, Range as MRange, Relationship};
    use crate::state::WorkspaceState;
    use std::collections::HashMap;
    use tower_lsp_server::ls_types::{CodeActionContext, NumberOrString, Position, Range, Uri};

    /// Quick fixes and refactors only: the schema `Command` offers have their own tests.
    fn provide_code_actions(
        params: &CodeActionParams,
        state: &WorkspaceState,
    ) -> Vec<CodeActionOrCommand> {
        super::provide_code_actions(params, state)
            .into_iter()
            .filter(|a| {
                !matches!(a, CodeActionOrCommand::CodeAction(c)
                    if c.command.is_some())
            })
            .collect()
    }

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
            string_kwargs: Vec::new(),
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
        let mut model = base_model("User", "users", 0);
        model.table_name = None;
        state.update_file(&u, vec![model]);
        state
            .file_sources
            .insert(u.clone(), "class User(Base):\n    pass\n".to_string());

        let diag = dummy_diag("SQLA-W101", lsp_rng(0, 6, 0, 10));
        let params = mk_params(u, vec![diag], lsp_rng(0, 6, 0, 10));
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
        let mut model = base_model("User", "users", 0);
        model.table_name = None;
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
        m.table_name = None;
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
        state.file_sources.insert(
            u.clone(),
            "class Post(Base):\n    pass\n    pass\n    comments = relationship(\"delete-orphan\")\n"
                .to_string(),
        );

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

    // ── Catalog fixes (REQ-CA-05, 07, 08, 10..19), FixKind, ordering, fixAll ─────

    const HDR: &str = "from sqlalchemy import DateTime, ForeignKey, ForeignKeyConstraint, Integer, String, UniqueConstraint\nfrom sqlalchemy.orm import Mapped, mapped_column, relationship\n\n\n";

    fn index_into(state: &WorkspaceState, path: &str, src: &str) -> Uri {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .unwrap();
        let tree = parser.parse(src, None).unwrap();
        let (models, mixins) =
            crate::parsing::extractor::extract_classes(src, &tree, &dashmap::DashMap::new());
        let u = uri(path);
        state.file_sources.insert(u.clone(), src.to_string());
        state.update_file(&u, models);
        state.update_mixins(&u, mixins);
        state.update_facts(&u, crate::parsing::facts::extract_file_facts(src, &tree));
        u
    }

    fn index_src(src: &str) -> (WorkspaceState, Uri) {
        let state = WorkspaceState::new();
        let u = index_into(&state, "file:///fixture.py", src);
        (state, u)
    }

    fn model_of(state: &WorkspaceState, u: &Uri, name: &str) -> Model {
        state
            .file_models
            .get(u)
            .unwrap()
            .iter()
            .find(|m| m.name == name)
            .unwrap()
            .clone()
    }

    fn col_range(state: &WorkspaceState, u: &Uri, model: &str, col: &str) -> MRange {
        model_of(state, u, model).columns[col].name_range
    }

    fn rel_range(state: &WorkspaceState, u: &Uri, model: &str, rel: &str) -> MRange {
        model_of(state, u, model).relationships[rel].name_range
    }

    fn quickfix(state: &WorkspaceState, u: &Uri, code: &str, r: MRange) -> Option<CodeAction> {
        let params = mk_params(
            u.clone(),
            vec![dummy_diag(code, lsp_range(r))],
            lsp_range(r),
        );
        provide_code_actions(&params, state)
            .into_iter()
            .find_map(|a| match a {
                CodeActionOrCommand::CodeAction(a) if a.kind == Some(CodeActionKind::QUICKFIX) => {
                    Some(a)
                }
                _ => None,
            })
    }

    /// The file text after applying the quick fix for `code` at `r`; asserts valid Python.
    fn fixed(state: &WorkspaceState, u: &Uri, code: &str, r: MRange) -> Option<String> {
        let action = quickfix(state, u, code, r)?;
        let resolved = resolve_code_action(action, state);
        let edits = resolved
            .edit
            .expect("edit")
            .changes
            .expect("changes")
            .get(u)
            .cloned()
            .unwrap_or_default();
        let src = state.file_sources.get(u).unwrap().clone();
        let out = apply(&src, &edits);
        assert!(
            !parse_python(&out).unwrap().root_node().has_error(),
            "invalid python:\n{out}"
        );
        Some(out)
    }

    #[test]
    fn ca_07_wraps_inner_type_in_optional() {
        let body = "class A(Base):\n    __tablename__ = \"a\"\n    user_id: Mapped[int] = mapped_column(ForeignKey(\"u.id\"), nullable=True)\n";
        let before = format!("{HDR}{body}");
        let (state, u) = index_src(&before);
        let r = col_range(&state, &u, "A", "user_id");
        let out = fixed(&state, &u, "SQLA-W201", r).unwrap();
        assert_eq!(out, before.replace("Mapped[int]", "Mapped[Optional[int]]"));

        let already = before.replace("Mapped[int]", "Mapped[Optional[int]]");
        let (state, u) = index_src(&already);
        let r = col_range(&state, &u, "A", "user_id");
        assert!(quickfix(&state, &u, "SQLA-W201", r).is_none());
    }

    #[test]
    fn ca_08_adds_unique_true() {
        let body = "class A(Base):\n    __tablename__ = \"a\"\n    owner_id: Mapped[int] = mapped_column(ForeignKey(\"u.id\"))\n";
        let before = format!("{HDR}{body}");
        let (state, u) = index_src(&before);
        let r = col_range(&state, &u, "A", "owner_id");
        let out = fixed(&state, &u, "SQLA-H407", r).unwrap();
        assert_eq!(
            out,
            before.replace(
                "ForeignKey(\"u.id\"))",
                "ForeignKey(\"u.id\"), unique=True)"
            )
        );

        let explicit = before.replace(
            "ForeignKey(\"u.id\"))",
            "ForeignKey(\"u.id\"), unique=False)",
        );
        let (state, u) = index_src(&explicit);
        let r = col_range(&state, &u, "A", "owner_id");
        let out = fixed(&state, &u, "SQLA-H407", r).unwrap();
        assert_eq!(out, explicit.replace("unique=False", "unique=True"));
    }

    #[test]
    fn ca_05_inserts_fk_column_before_relationship() {
        let body = "class User(Base):\n    __tablename__ = \"users\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n\n\nclass Post(Base):\n    __tablename__ = \"posts\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    author: Mapped[\"User\"] = relationship()\n";
        let before = format!("{HDR}{body}");
        let (state, u) = index_src(&before);
        let r = rel_range(&state, &u, "Post", "author");
        let out = fixed(&state, &u, "SQLA-H406", r).unwrap();
        assert_eq!(
            out,
            before.replace(
                "    author: Mapped",
                "    user_id: Mapped[int] = mapped_column(ForeignKey(\"users.id\"))\n    author: Mapped"
            )
        );

        // No primary key on the target: nothing to reference, no fix.
        let no_pk = before.replace(
            "mapped_column(primary_key=True)\n\n\nclass Post",
            "mapped_column()\n\n\nclass Post",
        );
        let (state, u) = index_src(&no_pk);
        let r = rel_range(&state, &u, "Post", "author");
        assert!(quickfix(&state, &u, "SQLA-H406", r).is_none());
    }

    #[test]
    fn ca_10_rewrites_backref_and_adds_counterpart() {
        let body = "class User(Base):\n    __tablename__ = \"users\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    posts: Mapped[List[\"Post\"]] = relationship(backref=\"author\")\n\n\nclass Post(Base):\n    __tablename__ = \"posts\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n";
        let before = format!("{HDR}{body}");
        let (state, u) = index_src(&before);
        let r = rel_range(&state, &u, "User", "posts");
        let out = fixed(&state, &u, "SQLA-W501", r).unwrap();
        let expected = format!(
            "{}    author: Mapped[\"User\"] = relationship(back_populates=\"posts\")\n",
            before.replace("backref=", "back_populates=")
        );
        assert_eq!(out, expected);

        // The counterpart name is already taken on the target: no fix.
        let taken = format!("{before}    author: Mapped[str] = mapped_column()\n");
        let (state, u) = index_src(&taken);
        let r = rel_range(&state, &u, "User", "posts");
        assert!(quickfix(&state, &u, "SQLA-W501", r).is_none());
    }

    #[test]
    fn ca_10_edits_the_target_in_its_own_file() {
        let state = WorkspaceState::new();
        let user_src = format!(
            "{HDR}class User(Base):\n    __tablename__ = \"users\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    posts: Mapped[List[\"Post\"]] = relationship(backref=\"author\")\n"
        );
        let post_src = format!(
            "{HDR}class Post(Base):\n    __tablename__ = \"posts\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n"
        );
        let uu = index_into(&state, "file:///user.py", &user_src);
        let pu = index_into(&state, "file:///post.py", &post_src);
        let r = rel_range(&state, &uu, "User", "posts");
        let action = quickfix(&state, &uu, "SQLA-W501", r).unwrap();
        let changes = resolve_code_action(action, &state)
            .edit
            .unwrap()
            .changes
            .unwrap();
        assert_eq!(changes.len(), 2);
        assert_eq!(
            apply(&user_src, &changes[&uu]),
            user_src.replace("backref=", "back_populates=")
        );
        assert_eq!(
            apply(&post_src, &changes[&pu]),
            format!(
                "{post_src}    author: Mapped[\"User\"] = relationship(back_populates=\"posts\")\n"
            )
        );
    }

    fn base_diag_range(state: &WorkspaceState, u: &Uri) -> MRange {
        state.file_facts.get(u).unwrap().declarative_bases[0].range
    }

    #[test]
    fn ca_11_rewrites_declarative_base_and_extends_import() {
        let before = "from sqlalchemy.orm import Mapped\nfrom sqlalchemy.ext.declarative import declarative_base\n\nBase = declarative_base()\n";
        let (state, u) = index_src(before);
        let r = base_diag_range(&state, &u);
        assert_eq!(
            fixed(&state, &u, "SQLA-W502", r).unwrap(),
            "from sqlalchemy.orm import Mapped, DeclarativeBase\nfrom sqlalchemy.ext.declarative import declarative_base\n\nclass Base(DeclarativeBase):\n    pass\n"
        );

        // Already imported: only the statement changes.
        let before = "from sqlalchemy.orm import DeclarativeBase\nfrom sqlalchemy.ext.declarative import declarative_base\n\nBase = declarative_base()\n";
        let (state, u) = index_src(before);
        let r = base_diag_range(&state, &u);
        assert_eq!(
            fixed(&state, &u, "SQLA-W502", r).unwrap(),
            "from sqlalchemy.orm import DeclarativeBase\nfrom sqlalchemy.ext.declarative import declarative_base\n\nclass Base(DeclarativeBase):\n    pass\n"
        );

        // No sqlalchemy.orm import yet: a new line after the last import.
        let before = "from sqlalchemy.ext.declarative import declarative_base\n\nBase = declarative_base()\n";
        let (state, u) = index_src(before);
        let r = base_diag_range(&state, &u);
        assert_eq!(
            fixed(&state, &u, "SQLA-W502", r).unwrap(),
            "from sqlalchemy.ext.declarative import declarative_base\nfrom sqlalchemy.orm import DeclarativeBase\n\nclass Base(DeclarativeBase):\n    pass\n"
        );

        // Arguments (a custom metadata) would be dropped: no fix.
        let before = "from sqlalchemy.ext.declarative import declarative_base\n\nBase = declarative_base(metadata=md)\n";
        let (state, u) = index_src(before);
        let r = base_diag_range(&state, &u);
        assert!(quickfix(&state, &u, "SQLA-W502", r).is_none());
    }

    #[test]
    fn ca_12_adds_timezone_true() {
        for (ty, want) in [
            ("DateTime", "DateTime(timezone=True)"),
            ("DateTime()", "DateTime(timezone=True)"),
            ("DateTime(timezone=False)", "DateTime(timezone=True)"),
        ] {
            let body = format!(
                "class A(Base):\n    __tablename__ = \"a\"\n    created: Mapped[datetime] = mapped_column({ty})\n"
            );
            let before = format!("{HDR}{body}");
            let (state, u) = index_src(&before);
            let r = col_range(&state, &u, "A", "created");
            let out = fixed(&state, &u, "SQLA-H205", r).unwrap();
            assert_eq!(out, format!("{HDR}{}", body.replace(ty, want)), "type {ty}");
        }
        // No DateTime type argument to extend: no fix.
        let before = format!(
            "{HDR}class A(Base):\n    __tablename__ = \"a\"\n    created: Mapped[datetime] = mapped_column()\n"
        );
        let (state, u) = index_src(&before);
        let r = col_range(&state, &u, "A", "created");
        assert!(quickfix(&state, &u, "SQLA-H205", r).is_none());
    }

    #[test]
    fn ca_13_wraps_mutable_default() {
        for (lit, want) in [("[]", "list"), ("{}", "dict"), ("set()", "set")] {
            let before = format!(
                "{HDR}class A(Base):\n    __tablename__ = \"a\"\n    tags: Mapped[list] = mapped_column(default={lit})\n"
            );
            let (state, u) = index_src(&before);
            let r = col_range(&state, &u, "A", "tags");
            let out = fixed(&state, &u, "SQLA-W203", r).unwrap();
            assert_eq!(out, before.replace(lit, want), "default {lit}");
        }
        let before = format!(
            "{HDR}class A(Base):\n    __tablename__ = \"a\"\n    tags: Mapped[list] = mapped_column(default=[1])\n"
        );
        let (state, u) = index_src(&before);
        let r = col_range(&state, &u, "A", "tags");
        assert!(quickfix(&state, &u, "SQLA-W203", r).is_none());
    }

    #[test]
    fn ca_14_adds_mapped_annotation_inferred_from_sql_type() {
        let cases = [
            (
                "name = mapped_column(String(120))",
                "name: Mapped[Optional[str]] = mapped_column(String(120))",
            ),
            (
                "name = mapped_column(String(120), nullable=False)",
                "name: Mapped[str] = mapped_column(String(120), nullable=False)",
            ),
            (
                "name = mapped_column(Integer, primary_key=True)",
                "name: Mapped[int] = mapped_column(Integer, primary_key=True)",
            ),
        ];
        for (line, want) in cases {
            let before = format!("{HDR}class A(Base):\n    __tablename__ = \"a\"\n    {line}\n");
            let (state, u) = index_src(&before);
            let r = col_range(&state, &u, "A", "name");
            let out = fixed(&state, &u, "SQLA-W504", r).unwrap();
            assert_eq!(out, before.replace(line, want), "{line}");
        }
        // Unclassifiable SQL type: no fix.
        let before = format!(
            "{HDR}class A(Base):\n    __tablename__ = \"a\"\n    name = mapped_column(JSON)\n"
        );
        let (state, u) = index_src(&before);
        let r = col_range(&state, &u, "A", "name");
        assert!(quickfix(&state, &u, "SQLA-W504", r).is_none());
    }

    #[test]
    fn ca_15_drops_nullable_false() {
        let cases = [
            ("mapped_column(nullable=False)", "mapped_column()"),
            (
                "mapped_column(String(50), nullable=False)",
                "mapped_column(String(50))",
            ),
            (
                "mapped_column(nullable=False, index=True)",
                "mapped_column(index=True)",
            ),
            (
                "mapped_column(\n        String(50),\n        nullable=False,\n    )",
                "mapped_column(\n        String(50),\n    )",
            ),
        ];
        for (call, want) in cases {
            let before = format!(
                "{HDR}class A(Base):\n    __tablename__ = \"a\"\n    bio: Mapped[Optional[str]] = {call}\n"
            );
            let (state, u) = index_src(&before);
            let r = col_range(&state, &u, "A", "bio");
            let out = fixed(&state, &u, "SQLA-H202", r).unwrap();
            assert_eq!(out, before.replace(call, want), "{call}");
        }
    }

    #[test]
    fn ca_16_names_the_constraint() {
        let before = format!(
            "{HDR}class A(Base):\n    __tablename__ = \"users\"\n    email: Mapped[str] = mapped_column(String)\n    __table_args__ = (UniqueConstraint(\"email\"),)\n"
        );
        let (state, u) = index_src(&before);
        let r = model_of(&state, &u, "A").table_args[0].full_range;
        let out = fixed(&state, &u, "SQLA-H106", r).unwrap();
        assert_eq!(
            out,
            before.replace(
                "UniqueConstraint(\"email\")",
                "UniqueConstraint(\"email\", name=\"uq_users_email\")"
            )
        );
    }

    #[test]
    fn ca_17_scaffolds_naming_convention() {
        let before = "from sqlalchemy.orm import DeclarativeBase\n\n\nclass Base(DeclarativeBase):\n    pass\n";
        let (state, u) = index_src(before);
        let r = base_diag_range(&state, &u);
        let block = "    metadata = MetaData(naming_convention={\n        \"ix\": \"ix_%(column_0_label)s\",\n        \"uq\": \"uq_%(table_name)s_%(column_0_name)s\",\n        \"fk\": \"fk_%(table_name)s_%(column_0_name)s_%(referred_table_name)s\",\n        \"pk\": \"pk_%(table_name)s\",\n    })\n";
        assert_eq!(
            fixed(&state, &u, "SQLA-H107", r).unwrap(),
            format!(
                "from sqlalchemy.orm import DeclarativeBase\nfrom sqlalchemy import MetaData\n\n\nclass Base(DeclarativeBase):\n{block}"
            )
        );

        // A body with other statements gets the block appended.
        let before = "from sqlalchemy import MetaData\nfrom sqlalchemy.orm import DeclarativeBase\n\n\nclass Base(DeclarativeBase):\n    type_annotation_map = {}\n";
        let (state, u) = index_src(before);
        let r = base_diag_range(&state, &u);
        assert_eq!(
            fixed(&state, &u, "SQLA-H107", r).unwrap(),
            format!("{before}{block}")
        );
    }

    #[test]
    fn ca_18_adds_foreign_keys_for_ambiguous_and_composite() {
        let ambiguous = format!(
            "{HDR}class User(Base):\n    __tablename__ = \"user\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n\n\nclass Post(Base):\n    __tablename__ = \"post\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    author_id: Mapped[int] = mapped_column(ForeignKey(\"user.id\"))\n    editor_id: Mapped[int] = mapped_column(ForeignKey(\"user.id\"))\n    author: Mapped[\"User\"] = relationship()\n"
        );
        let (state, u) = index_src(&ambiguous);
        let r = rel_range(&state, &u, "Post", "author");
        assert_eq!(
            fixed(&state, &u, "SQLA-W304", r).unwrap(),
            ambiguous.replace(
                "relationship()",
                "relationship(foreign_keys=[author_id, editor_id])"
            )
        );

        // Columns declared after the relationship: the lazy string form.
        let late = format!(
            "{HDR}class User(Base):\n    __tablename__ = \"user\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n\n\nclass Post(Base):\n    __tablename__ = \"post\"\n    author: Mapped[\"User\"] = relationship()\n    author_id: Mapped[int] = mapped_column(ForeignKey(\"user.id\"))\n    editor_id: Mapped[int] = mapped_column(ForeignKey(\"user.id\"))\n"
        );
        let (state, u) = index_src(&late);
        let r = rel_range(&state, &u, "Post", "author");
        assert_eq!(
            fixed(&state, &u, "SQLA-W304", r).unwrap(),
            late.replace(
                "relationship()",
                "relationship(foreign_keys=\"[Post.author_id, Post.editor_id]\")"
            )
        );

        let composite = format!(
            "{HDR}class Parent(Base):\n    __tablename__ = \"parent\"\n    a: Mapped[int] = mapped_column(primary_key=True)\n    b: Mapped[int] = mapped_column(primary_key=True)\n\n\nclass Child(Base):\n    __tablename__ = \"child\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    a_id: Mapped[int] = mapped_column()\n    b_id: Mapped[int] = mapped_column()\n    __table_args__ = (ForeignKeyConstraint([\"a_id\", \"b_id\"], [\"parent.a\", \"parent.b\"]),)\n    parent: Mapped[\"Parent\"] = relationship()\n"
        );
        let (state, u) = index_src(&composite);
        let r = rel_range(&state, &u, "Child", "parent");
        assert_eq!(
            fixed(&state, &u, "SQLA-W305", r).unwrap(),
            composite.replace("relationship()", "relationship(foreign_keys=[a_id, b_id])")
        );

        // Already disambiguated: no fix.
        let done = ambiguous.replace("relationship()", "relationship(foreign_keys=[author_id])");
        let (state, u) = index_src(&done);
        let r = rel_range(&state, &u, "Post", "author");
        assert!(quickfix(&state, &u, "SQLA-W304", r).is_none());
    }

    fn alias_range(state: &WorkspaceState, u: &Uri) -> MRange {
        state.file_facts.get(u).unwrap().sqlalchemy_aliases[0].1
    }

    #[test]
    fn ca_19_renames_alias_and_every_use() {
        let before = "import sqlalchemy as sql\n\n\nclass A(Base):\n    __tablename__ = \"a\"\n    id = sql.Column(sql.Integer, primary_key=True)\n    name = sql.Column(sql.String(10), nullable=False)\n";
        let (state, u) = index_src(before);
        let r = alias_range(&state, &u);
        assert_eq!(
            fixed(&state, &u, "SQLA-I505", r).unwrap(),
            before.replace("as sql\n", "as sa\n").replace("sql.", "sa.")
        );

        // `sql` is rebound as a parameter somewhere: uses cannot be told apart, no fix.
        let shadowed = format!("{before}\n\ndef run(sql):\n    return sql\n");
        let (state, u) = index_src(&shadowed);
        let r = alias_range(&state, &u);
        assert!(quickfix(&state, &u, "SQLA-I505", r).is_none());

        // `sa` already names something else: no fix.
        let taken = format!("{before}\nsa = 1\n");
        let (state, u) = index_src(&taken);
        let r = alias_range(&state, &u);
        assert!(quickfix(&state, &u, "SQLA-I505", r).is_none());
    }

    #[test]
    fn actions_return_in_catalog_order_with_fix_kind_marks() {
        let before = format!(
            "{HDR}class A(Base):\n    __tablename__ = \"a\"\n    user_id: Mapped[int] = mapped_column(ForeignKey(\"u.id\"), nullable=True)\n"
        );
        let (state, u) = index_src(&before);
        let col = col_range(&state, &u, "A", "user_id");
        let name = model_of(&state, &u, "A").name_range;
        // Diagnostic order is the reverse of catalog order (CA-07 before CA-08).
        let params = mk_params(
            u.clone(),
            vec![
                dummy_diag("SQLA-H407", lsp_range(col)),
                dummy_diag("SQLA-W201", lsp_range(col)),
            ],
            lsp_range(name),
        );
        let actions: Vec<CodeAction> = provide_code_actions(&params, &state)
            .into_iter()
            .filter_map(|a| match a {
                CodeActionOrCommand::CodeAction(a) => Some(a),
                _ => None,
            })
            .collect();
        assert_eq!(actions.len(), 2);
        assert!(actions[0].title.contains("Optional"), "{actions:?}");
        assert!(actions[1].title.contains("unique"), "{actions:?}");

        let data = |a: &CodeAction| -> ActionData {
            serde_json::from_value(a.data.clone().unwrap()).unwrap()
        };
        // Unsafe (CA-08): no preferred flag; Safe (CA-07): preferred.
        assert!(data(&actions[0]).safe);
        assert_eq!(actions[0].is_preferred, Some(true));
        assert!(!data(&actions[1]).safe);
        assert_eq!(actions[1].is_preferred, None);

        assert_eq!(fix_kind_for_code("SQLA-W101"), FixKind::Unsafe);
        assert_eq!(fix_kind_for_code("SQLA-I505"), FixKind::Safe);
        assert_eq!(fix_kind_for_code("SQLA-W104"), FixKind::None);
    }

    fn te(sl: u32, sc: u32, el: u32, ec: u32, text: &str) -> TextEdit {
        TextEdit {
            range: lsp_rng(sl, sc, el, ec),
            new_text: text.to_string(),
        }
    }

    #[test]
    fn merge_drops_overlapping_fixes_atomically_and_deterministically() {
        let group = |rank: usize, code: &str, edits: Vec<TextEdit>| FixGroup {
            rank,
            tag: dummy_diag(code, lsp_rng(0, 0, 0, 0)),
            edits,
        };
        let groups = vec![
            group(3, "INSERT_SAME_START", vec![te(0, 0, 0, 0, "x")]),
            group(2, "OVERLAP", vec![te(0, 3, 0, 4, "y")]),
            group(1, "FIRST", vec![te(0, 0, 0, 5, "z")]),
            // Second edit overlaps FIRST: the whole fix is skipped, not just that edit.
            group(4, "ATOMIC", vec![te(1, 0, 1, 2, "a"), te(0, 2, 0, 3, "b")]),
            group(5, "FAR", vec![te(2, 0, 2, 1, "c")]),
            // An exact duplicate of an accepted edit is shared, not a conflict.
            group(6, "DUP", vec![te(2, 0, 2, 1, "c")]),
        ];
        let (diags, edits) = merge_fixes(groups);
        let codes: Vec<&str> = diags.iter().filter_map(diag_code).collect();
        assert_eq!(codes, ["FIRST", "FAR", "DUP"]);
        assert_eq!(edits, vec![te(0, 0, 0, 5, "z"), te(2, 0, 2, 1, "c")]);
    }

    fn fix_all_params(u: &Uri, only: Option<Vec<CodeActionKind>>) -> CodeActionParams {
        let mut p = mk_params(u.clone(), vec![], lsp_rng(0, 0, 0, 0));
        p.context.only = only;
        p
    }

    #[test]
    fn fix_all_applies_only_safe_fixes_merged() {
        let before = "import sqlalchemy as sql\nfrom sqlalchemy.orm import Mapped, mapped_column\n\n\nclass A(Base):\n    __tablename__ = \"a\"\n    user_id: Mapped[int] = mapped_column(sql.ForeignKey(\"u.id\"), nullable=True)\n";
        let (state, u) = index_src(before);
        let alias = alias_range(&state, &u);
        let col = col_range(&state, &u, "A", "user_id");
        let name = model_of(&state, &u, "A").name_range;
        state.diagnostics.insert(
            u.clone(),
            vec![
                dummy_diag("SQLA-W101", lsp_range(name)), // Unsafe: excluded
                dummy_diag("SQLA-W201", lsp_range(col)),
                dummy_diag("SQLA-I505", lsp_range(alias)),
            ],
        );

        // Listing: metadata only, only on request.
        let want = CodeActionKind::new("source.fixAll");
        let actions = provide_code_actions(&fix_all_params(&u, Some(vec![want])), &state);
        assert_eq!(actions.len(), 1);
        let CodeActionOrCommand::CodeAction(action) = actions.into_iter().next().unwrap() else {
            panic!("expected CodeAction")
        };
        assert_eq!(action.title, "Fix all auto-fixable SQLAlchemy problems");
        assert_eq!(
            action.kind,
            Some(CodeActionKind::new("source.fixAll.sqlalchemy"))
        );
        assert!(action.edit.is_none() && action.diagnostics.is_none());

        let resolved = resolve_code_action(action, &state);
        let edits = resolved.edit.unwrap().changes.unwrap().remove(&u).unwrap();
        let out = apply(before, &edits);
        assert_eq!(
            out,
            "import sqlalchemy as sa\nfrom sqlalchemy.orm import Mapped, mapped_column\n\n\nclass A(Base):\n    __tablename__ = \"a\"\n    user_id: Mapped[Optional[int]] = mapped_column(sa.ForeignKey(\"u.id\"), nullable=True)\n"
        );
        let resolved_codes: Vec<&str> = resolved
            .diagnostics
            .as_ref()
            .unwrap()
            .iter()
            .filter_map(diag_code)
            .collect();
        assert_eq!(resolved_codes, ["SQLA-I505", "SQLA-W201"]);
    }

    #[test]
    fn fix_all_is_requested_hierarchically_and_never_unprompted() {
        let before = format!(
            "{HDR}class A(Base):\n    __tablename__ = \"a\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n"
        );
        let (state, u) = index_src(&before);
        let name = model_of(&state, &u, "A").name_range;
        let fix_all_count = |only: Option<Vec<CodeActionKind>>| {
            provide_code_actions(&fix_all_params(&u, only), &state)
                .into_iter()
                .filter(|a| {
                    matches!(a, CodeActionOrCommand::CodeAction(c)
                        if c.kind == Some(CodeActionKind::new("source.fixAll.sqlalchemy")))
                })
                .count()
        };

        // Only an Unsafe finding: no Safe fix exists, so no action.
        state
            .diagnostics
            .insert(u.clone(), vec![dummy_diag("SQLA-W101", lsp_range(name))]);
        assert_eq!(
            fix_all_count(Some(vec![CodeActionKind::new("source.fixAll")])),
            0
        );

        state
            .diagnostics
            .insert(u.clone(), vec![dummy_diag("SQLA-W201", lsp_range(name))]);
        assert_eq!(fix_all_count(None), 0);
        assert_eq!(fix_all_count(Some(vec![CodeActionKind::QUICKFIX])), 0);
        assert_eq!(
            fix_all_count(Some(vec![CodeActionKind::new("source.fixAll")])),
            1
        );
        assert_eq!(
            fix_all_count(Some(vec![CodeActionKind::new("source.fixAll.sqlalchemy")])),
            1
        );

        // Nothing fixable left at resolve time: an empty edit, not an error.
        state.diagnostics.insert(u.clone(), vec![]);
        let stale = meta_action(
            FIX_ALL_TITLE,
            CodeActionKind::new(FIX_ALL_KIND),
            None,
            ActionData::new(FIX_ALL_ID, &u, ""),
        );
        let resolved = resolve_code_action(stale, &state);
        assert!(resolved.edit.unwrap().changes.unwrap().is_empty());
    }

    // ── REQ-CA-01: list-time verification, F15 command offers ─────────────────

    #[test]
    fn stale_w101_on_model_with_tablename_is_not_offered() {
        let state = WorkspaceState::new();
        let u = uri("file:///user.py");
        state.update_file(&u, vec![base_model("User", "users", 0)]);
        state.file_sources.insert(
            u.clone(),
            "class User(Base):\n    __tablename__ = \"users\"\n".to_string(),
        );
        let diag = dummy_diag("SQLA-W101", lsp_rng(0, 6, 0, 10));
        let params = mk_params(u, vec![diag], lsp_rng(0, 6, 0, 10));
        assert!(provide_code_actions(&params, &state).is_empty());
    }

    #[test]
    fn schema_commands_are_offered_as_refactor_code_actions() {
        let state = WorkspaceState::new();
        let u = uri("file:///user.py");
        state.update_file(&u, vec![base_model("User", "users", 0)]);
        let mut params = mk_params(u, vec![], lsp_rng(0, 6, 0, 10));
        let commands = |params: &CodeActionParams| -> Vec<(String, Option<Vec<Value>>)> {
            super::provide_code_actions(params, &state)
                .into_iter()
                .filter_map(|a| match a {
                    CodeActionOrCommand::CodeAction(c) => {
                        c.command.map(|c| (c.command, c.arguments))
                    }
                    _ => None,
                })
                .collect()
        };
        let got = commands(&params);
        assert_eq!(got.len(), 2, "{got:?}");
        assert_eq!(got[0].0, "sqlalchemy.showSchema");
        assert_eq!(
            got[0].1,
            Some(vec![serde_json::json!({ "model": "User", "show": true })])
        );
        assert_eq!(
            got[1],
            (
                "sqlalchemy.showSchema".to_string(),
                Some(vec![serde_json::json!({ "show": true })])
            )
        );

        // Not requested when the client filters on another kind.
        params.context.only = Some(vec![CodeActionKind::QUICKFIX]);
        assert!(commands(&params).is_empty());

        // A model without a resolved table gets no schema offer.
        let u2 = uri("file:///abstract.py");
        let mut m = base_model("Abs", "x", 0);
        m.table_name = None;
        state.update_file(&u2, vec![m]);
        let params = mk_params(u2, vec![], lsp_rng(0, 6, 0, 10));
        assert!(commands(&params).is_empty());
    }

    #[test]
    fn migration_graph_command_is_offered_on_a_migration_file_even_with_a_model_entry() {
        let state = WorkspaceState::new();
        let u = uri("file:///versions/0001.py");
        let src = "from alembic import op\nrevision = \"0001\"\ndown_revision = None\n";
        let tree = parse_python(src).unwrap();
        let mf = crate::alembic::extractor::extract_migration(src, &tree, None).unwrap();
        state.update_migration(&u, mf);
        // Pass 1 inserts an (empty) model entry for every indexed file.
        state.update_file(&u, vec![]);

        let params = mk_params(u, vec![], lsp_rng(0, 0, 0, 0));
        let commands: Vec<_> = super::provide_code_actions(&params, &state)
            .into_iter()
            .filter_map(|a| match a {
                CodeActionOrCommand::CodeAction(c) => c.command,
                _ => None,
            })
            .collect();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].command, "sqlalchemy.showMigrationGraph");
        assert_eq!(
            commands[0].arguments,
            Some(vec![serde_json::json!({ "show": true })])
        );
    }

    // ── String ⇄ expression refactors ────────────────────────────────────────

    const TOGGLE_HDR: &str = "from typing import TYPE_CHECKING\n\nfrom sqlalchemy import Column, ForeignKey, ForeignKeyConstraint, Integer, Table, and_, func\nfrom sqlalchemy.orm import Mapped, mapped_column, relationship\n\n\n";
    const USER: &str = "class User(Base):\n    __tablename__ = \"users\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    uid: Mapped[int] = mapped_column(\"user_id\")\n\n\n";

    /// The edit-carrying refactors offered with the caret in the middle of the first `needle`:
    /// (title, file text after the edit); asserts the result is valid Python.
    fn toggles_at(state: &WorkspaceState, u: &Uri, needle: &str) -> Vec<(String, String)> {
        let src = state.file_sources.get(u).unwrap().clone();
        let at = offset_pos(&src, src.find(needle).expect("needle") + needle.len() / 2);
        let params = mk_params(u.clone(), vec![], Range { start: at, end: at });
        provide_code_actions(&params, state)
            .into_iter()
            .filter_map(|a| match a {
                CodeActionOrCommand::CodeAction(a)
                    if a.kind == Some(CodeActionKind::REFACTOR) && a.edit.is_some() =>
                {
                    assert!(a.data.is_none(), "no resolve round trip");
                    let edits = a.edit.unwrap().changes.unwrap().remove(u).unwrap();
                    let out = apply(&src, &edits);
                    assert!(
                        !parse_python(&out).unwrap().root_node().has_error(),
                        "invalid python:\n{out}"
                    );
                    Some((a.title, out))
                }
                _ => None,
            })
            .collect()
    }

    fn one(title: &str, out: String) -> Vec<(String, String)> {
        vec![(title.to_string(), out)]
    }

    const POST_FK: &str = "class Post(Base):\n    __tablename__ = \"posts\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    author_id: Mapped[int] = mapped_column(ForeignKey(\"users.id\"))\n";

    #[test]
    fn fk_string_converts_to_attribute_only_when_the_model_is_bound() {
        let src = format!("{TOGGLE_HDR}{USER}{POST_FK}");
        let (state, u) = index_src(&src);
        assert_eq!(
            toggles_at(&state, &u, "\"users.id\""),
            one(
                "Convert to `ForeignKey(User.id)`",
                src.replace("ForeignKey(\"users.id\")", "ForeignKey(User.id)")
            )
        );

        // `User` is defined below `Post`: the name does not exist yet when Post's body runs.
        let late = format!("{TOGGLE_HDR}{POST_FK}\n\n{USER}");
        let (state, u) = index_src(&late);
        assert!(toggles_at(&state, &u, "\"users.id\"").is_empty());

        // Imported from another module: only a top-level import binds it at runtime.
        let state = WorkspaceState::new();
        index_into(&state, "file:///users.py", &format!("{TOGGLE_HDR}{USER}"));
        let guarded =
            format!("{TOGGLE_HDR}if TYPE_CHECKING:\n    from users import User\n\n\n{POST_FK}");
        let u = index_into(&state, "file:///posts.py", &guarded);
        assert!(toggles_at(&state, &u, "\"users.id\"").is_empty());
        let imported = format!("{TOGGLE_HDR}from users import User\n\n\n{POST_FK}");
        let u = index_into(&state, "file:///posts.py", &imported);
        assert_eq!(
            toggles_at(&state, &u, "\"users.id\""),
            one(
                "Convert to `ForeignKey(User.id)`",
                imported.replace("ForeignKey(\"users.id\")", "ForeignKey(User.id)")
            )
        );
    }

    #[test]
    fn fk_string_toggles_in_refcolumns_mixins_and_core_tables() {
        let rest = "class Audit(Base):\n    __tablename__ = \"audits\"\n    __table_args__ = (ForeignKeyConstraint([\"uid\"], [\"users.id\"]),)\n    id: Mapped[int] = mapped_column(primary_key=True)\n    uid: Mapped[int] = mapped_column()\n\n\nclass OwnedMixin:\n    owner_id: Mapped[int] = mapped_column(ForeignKey(\"users.user_id\"))\n\n\nlinks = Table(\"links\", Base.metadata, Column(\"target\", ForeignKey('users.id')))\n";
        let src = format!("{TOGGLE_HDR}{USER}{rest}");
        let (state, u) = index_src(&src);
        assert_eq!(
            toggles_at(&state, &u, "[\"users.id\"]"),
            one(
                "Convert to `User.id`",
                src.replace("[\"users.id\"]", "[User.id]")
            )
        );
        // The DB name `user_id` maps back to the attribute `uid`.
        assert_eq!(
            toggles_at(&state, &u, "\"users.user_id\""),
            one(
                "Convert to `ForeignKey(User.uid)`",
                src.replace("ForeignKey(\"users.user_id\")", "ForeignKey(User.uid)")
            )
        );
        assert_eq!(
            toggles_at(&state, &u, "'users.id'"),
            one(
                "Convert to `ForeignKey(User.id)`",
                src.replace("ForeignKey('users.id')", "ForeignKey(User.id)")
            )
        );
    }

    #[test]
    fn fk_attribute_converts_to_table_column_string() {
        let post = "class Post(Base):\n    __tablename__ = \"posts\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    author_id: Mapped[int] = mapped_column(ForeignKey(User.id))\n    other_id: Mapped[int] = mapped_column(ForeignKey(User.uid))\n";
        let src = format!("{TOGGLE_HDR}{USER}{post}");
        let (state, u) = index_src(&src);
        assert_eq!(
            toggles_at(&state, &u, "User.id)"),
            one(
                "Convert to `ForeignKey(\"users.id\")`",
                src.replace("ForeignKey(User.id)", "ForeignKey(\"users.id\")")
            )
        );
        assert_eq!(
            toggles_at(&state, &u, "User.uid)"),
            one(
                "Convert to `ForeignKey(\"users.user_id\")`",
                src.replace("ForeignKey(User.uid)", "ForeignKey(\"users.user_id\")")
            )
        );

        // A file written with single quotes keeps them.
        let single = src.replace('"', "'");
        let (state, u) = index_src(&single);
        assert_eq!(
            toggles_at(&state, &u, "User.id)"),
            one(
                "Convert to `ForeignKey('users.id')`",
                single.replace("ForeignKey(User.id)", "ForeignKey('users.id')")
            )
        );
    }

    #[test]
    fn relationship_target_toggles_per_binding_rule() {
        let post = "class Post(Base):\n    __tablename__ = \"posts\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    author: Mapped[\"User\"] = relationship(\"User\")\n    editor: Mapped[\"User\"] = relationship(User)\n    owner: Mapped[\"User\"] = relationship(\"app.models.User\")\n";
        let src = format!("{TOGGLE_HDR}{USER}{post}");
        let (state, u) = index_src(&src);
        assert_eq!(
            toggles_at(&state, &u, "(\"User\")"),
            one(
                "Convert to `relationship(User)`",
                src.replace("relationship(\"User\")", "relationship(User)")
            )
        );
        assert_eq!(
            toggles_at(&state, &u, "(\"app.models.User\")"),
            one(
                "Convert to `relationship(User)`",
                src.replace("relationship(\"app.models.User\")", "relationship(User)")
            )
        );
        assert_eq!(
            toggles_at(&state, &u, "(User)"),
            one(
                "Convert to `relationship(\"User\")`",
                src.replace("relationship(User)", "relationship(\"User\")")
            )
        );

        // `User` is not bound yet where Post's body runs: only the identifier→string direction.
        let late = format!("{TOGGLE_HDR}{post}\n\n{USER}");
        let (state, u) = index_src(&late);
        assert!(toggles_at(&state, &u, "(\"User\")").is_empty());
        assert_eq!(toggles_at(&state, &u, "(User)").len(), 1);
    }

    #[test]
    fn relationship_string_kwargs_toggle_with_expressions() {
        let early = "class Early(Base):\n    __tablename__ = \"early\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    posts: Mapped[list[\"Post\"]] = relationship(order_by=\"Post.name\")\n\n\n";
        let post = "class Post(Base):\n    __tablename__ = \"posts\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    name: Mapped[str] = mapped_column()\n    ok: Mapped[bool] = mapped_column()\n    created_at: Mapped[int] = mapped_column()\n    author_id: Mapped[int] = mapped_column()\n\n\n";
        let user = "class User(Base):\n    __tablename__ = \"users\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    a: Mapped[list[Post]] = relationship(order_by=\"Post.created_at.desc()\")\n    b: Mapped[list[Post]] = relationship(order_by=Post.created_at)\n    c: Mapped[list[Post]] = relationship(primaryjoin=and_(User.id == Post.author_id, Post.ok))\n    d: Mapped[list[Post]] = relationship(order_by=func.lower(Post.name))\n";
        let src = format!("{TOGGLE_HDR}{early}{post}{user}");
        let (state, u) = index_src(&src);
        assert_eq!(
            toggles_at(&state, &u, "\"Post.created_at.desc()\""),
            one(
                "Convert `order_by` to an expression",
                src.replace(
                    "order_by=\"Post.created_at.desc()\"",
                    "order_by=Post.created_at.desc()"
                )
            )
        );
        assert_eq!(
            toggles_at(&state, &u, "=Post.created_at)"),
            one(
                "Convert `order_by` to a string",
                src.replace("order_by=Post.created_at)", "order_by=\"Post.created_at\")")
            )
        );
        assert_eq!(
            toggles_at(&state, &u, "and_("),
            one(
                "Convert `primaryjoin` to a string",
                src.replace(
                    "primaryjoin=and_(User.id == Post.author_id, Post.ok)",
                    "primaryjoin=\"and_(User.id == Post.author_id, Post.ok)\""
                )
            )
        );
        // `func` is not a model class and not a STRING_SAFE_CALLS function: not offered
        // (SQLAlchemy would evaluate it, but only through a fallback this check doesn't rely on).
        assert!(toggles_at(&state, &u, "func.lower").is_empty());
        // `Post` is defined below `Early`: the expression would raise NameError.
        assert!(toggles_at(&state, &u, "\"Post.name\"").is_empty());
    }

    #[test]
    fn req_ca_26_01_expression_to_string_needs_names_the_string_evaluator_knows() {
        let post = "class Post(Base):\n    __tablename__ = \"posts\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    author_id: Mapped[int] = mapped_column(ForeignKey(User.id))\n    author: Mapped[\"User\"] = relationship(\"User\", foreign_keys=[author_id])\n";
        let node = "class Node(Base):\n    __tablename__ = \"nodes\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    parent_id: Mapped[int] = mapped_column(ForeignKey(\"nodes.id\"))\n    parent: Mapped[\"Node\"] = relationship(\"Node\", remote_side=[id])\n";
        let src = format!("{TOGGLE_HDR}{USER}{post}\n\n{node}");
        let (state, u) = index_src(&src);
        // A bare attribute of the owning model is written qualified.
        assert_eq!(
            toggles_at(&state, &u, "[author_id]"),
            one(
                "Convert `foreign_keys` to a string",
                src.replace(
                    "foreign_keys=[author_id]",
                    "foreign_keys=\"[Post.author_id]\""
                )
            )
        );
        assert_eq!(
            toggles_at(&state, &u, "[id]"),
            one(
                "Convert `remote_side` to a string",
                src.replace("remote_side=[id]", "remote_side=\"[Node.id]\"")
            )
        );

        // An import alias, a module-qualified head, a name the model lacks: not offered.
        let bad = "class Post(Base):\n    __tablename__ = \"posts\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    a: Mapped[list[\"User\"]] = relationship(\"User\", order_by=U.name)\n    b: Mapped[list[\"User\"]] = relationship(\"User\", order_by=models.User.name)\n    c: Mapped[list[\"User\"]] = relationship(\"User\", primaryjoin=sa.and_(User.id == 1))\n    d: Mapped[list[\"User\"]] = relationship(\"User\", foreign_keys=[missing])\n";
        let src = format!("{TOGGLE_HDR}from users import User as U\n\n\n{bad}");
        let (state, u) = index_src(&src);
        for needle in ["U.name", "models.User.name", "sa.and_", "[missing]"] {
            assert!(toggles_at(&state, &u, needle).is_empty(), "{needle}");
        }
    }

    #[test]
    fn req_ca_25_01_string_to_expression_needs_the_models_own_class() {
        let state = WorkspaceState::new();
        index_into(
            &state,
            "file:///app/models.py",
            &format!("{TOGGLE_HDR}{USER}"),
        );
        let post = "class Post(Base):\n    __tablename__ = \"posts\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    author_id: Mapped[int] = mapped_column(ForeignKey(\"users.id\"))\n    author: Mapped[\"User\"] = relationship(\"User\")\n";
        let offered = |import: &str| {
            let src = format!("{TOGGLE_HDR}{import}\n\n\n{post}");
            let u = index_into(&state, "file:///app/post.py", &src);
            (
                toggles_at(&state, &u, "\"users.id\"").len(),
                toggles_at(&state, &u, "(\"User\")").len(),
            )
        };
        // `User` there is some other class (a schema), not the model.
        assert_eq!(offered("from app.schemas import User"), (0, 0));
        assert_eq!(offered("from .schemas import User"), (0, 0));
        assert_eq!(offered("import app.models"), (0, 0));
        assert_eq!(offered("from app.models import User"), (1, 1));
        assert_eq!(offered("from .models import User"), (1, 1));
        // A package re-exports the model only when its `__init__` imports it.
        assert_eq!(offered("from app import User"), (0, 0));
        index_into(
            &state,
            "file:///app/__init__.py",
            "from .models import User\n",
        );
        assert_eq!(offered("from app import User"), (1, 1));
    }

    #[test]
    fn secondary_toggles_between_string_and_table_variable() {
        let rest = "post_tags = Table(\"post_tags\", Base.metadata, Column(\"user_id\", ForeignKey(\"users.id\")))\n\n\nclass Tag(Base):\n    __tablename__ = \"tags\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n    users: Mapped[list[\"User\"]] = relationship(secondary=\"post_tags\")\n    owners: Mapped[list[\"User\"]] = relationship(secondary=post_tags)\n";
        let src = format!("{TOGGLE_HDR}{USER}{rest}");
        let (state, u) = index_src(&src);
        assert_eq!(
            toggles_at(&state, &u, "\"post_tags\")"),
            one(
                "Convert `secondary` to the table variable",
                src.replace("secondary=\"post_tags\"", "secondary=post_tags")
            )
        );
        assert_eq!(
            toggles_at(&state, &u, "=post_tags)"),
            one(
                "Convert `secondary` to a string",
                src.replace("secondary=post_tags)", "secondary=\"post_tags\")")
            )
        );
        // A Core table's own FK toggles too.
        assert_eq!(
            toggles_at(&state, &u, "\"users.id\""),
            one(
                "Convert to `ForeignKey(User.id)`",
                src.replace("ForeignKey(\"users.id\")", "ForeignKey(User.id)")
            )
        );
    }

    #[test]
    fn no_toggles_in_a_migration_file() {
        let src = format!("{TOGGLE_HDR}{USER}{POST_FK}");
        let (state, u) = index_src(&src);
        assert_eq!(toggles_at(&state, &u, "\"users.id\"").len(), 1);
        let msrc = "from alembic import op\nrevision = \"0001\"\ndown_revision = None\n";
        let mf =
            crate::alembic::extractor::extract_migration(msrc, &parse_python(msrc).unwrap(), None)
                .unwrap();
        state.update_migration(&u, mf);
        assert!(toggles_at(&state, &u, "\"users.id\"").is_empty());
    }
}
