/// F01 — ORM correctness diagnostics (SQLA-1xx..4xx).
///
/// Pure function of the workspace index — takes the models for one file plus
/// a per-pass [`Pass2Index`] and returns LSP diagnostics.  Runs in Pass 2 so that
/// cross-file lookups (FK/relationship resolution) see the full index.
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex, PoisonError},
};

use tower_lsp_server::ls_types::{Diagnostic, DiagnosticSeverity, NumberOrString, Position, Range};

use crate::{
    model::types::{Column, ForeignKeyRef, MappedType, Model},
    state::{FkTarget, WorkspaceState, short_name},
};

// ── Constants ─────────────────────────────────────────────────────────────────

const SA_ABSTRACT_BASES: &[&str] = &[
    "DeclarativeBase",
    "DeclarativeBaseNoMeta",
    "MappedAsDataclass",
];

const VALID_CASCADE: &[&str] = &[
    "all",
    "save-update",
    "merge",
    "expunge",
    "delete",
    "delete-orphan",
    "refresh-expire",
    "none",
];

// ── Helpers ───────────────────────────────────────────────────────────────────

fn to_lsp(r: crate::model::types::Range) -> Range {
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

fn d(
    code: &str,
    severity: DiagnosticSeverity,
    msg: String,
    r: crate::model::types::Range,
) -> Diagnostic {
    Diagnostic {
        range: to_lsp(r),
        severity: Some(severity),
        code: Some(NumberOrString::String(code.to_string())),
        source: Some("sqlalchemy-lsp".to_string()),
        message: msg,
        ..Default::default()
    }
}

fn is_optional(t: &MappedType) -> bool {
    matches!(t, MappedType::Optional(_))
}

fn base_type(t: &MappedType) -> &MappedType {
    if let MappedType::Optional(inner) = t {
        base_type(inner)
    } else {
        t
    }
}

/// Type family of a SQL/Python type name, or `None` when it is not one we classify.
fn family_of_name(name: &str) -> Option<&'static str> {
    let lower = short_name(name).to_ascii_lowercase();
    Some(match lower.as_str() {
        "int" | "integer" | "biginteger" | "bigint" | "smallinteger" | "smallint" => "int",
        "str" | "string" | "text" | "unicode" | "unicodetext" | "varchar" | "nvarchar" | "char"
        | "nchar" => "str",
        "uuid" => "uuid",
        "float" | "numeric" | "decimal" | "double" | "real" => "float",
        "bool" | "boolean" => "bool",
        "datetime" | "date" | "timestamp" => "datetime",
        _ => return None,
    })
}

fn family_of_type(t: &MappedType) -> Option<&'static str> {
    match base_type(t) {
        MappedType::Int => Some("int"),
        MappedType::Str => Some("str"),
        MappedType::Float => Some("float"),
        MappedType::Bool => Some("bool"),
        MappedType::DateTime => Some("datetime"),
        MappedType::SqlType { name, .. } | MappedType::Unknown(name) => family_of_name(name),
        MappedType::Optional(_) | MappedType::List(_) | MappedType::ForwardRef(_) => None,
    }
}

/// The type a column is compared by: the explicit SQL type when present, else the annotation.
fn effective_type(col: &Column) -> &MappedType {
    col.sql_type.as_ref().unwrap_or(&col.mapped_type)
}

/// True when the FK names `model` by table name (optionally schema-qualified) or class name.
fn fk_points_at(fk: &ForeignKeyRef, model: &Model) -> bool {
    let short = short_name(&fk.table);
    short == model.name
        || model
            .table_name
            .as_deref()
            .is_some_and(|t| t == short || t == fk.table)
}

// ── Per-pass index ────────────────────────────────────────────────────────────

/// (declarative root, schema, table)
type TableKey = (Option<String>, Option<String>, String);

/// (table, column, attribute form) → memoised FK resolution.
type FkCache = HashMap<(String, String, bool), Option<Arc<FkTarget>>>;

/// Lookups F01 needs, built once per pass from the workspace state so each rule resolves a
/// target in O(1) instead of re-walking model_index → file_models per relationship/FK.
pub struct Pass2Index<'a> {
    state: &'a WorkspaceState,
    /// Indexed models by class name (the one `model_index` points at).
    models: HashMap<String, Model>,
    /// ORM table name → owning class name (snapshot of `table_index`).
    tables: HashMap<String, String>,
    /// Names of Core `Table(...)` declarations.
    core_tables: HashSet<String>,
    /// Table identity → every class claiming it (E102).
    owners: HashMap<TableKey, Vec<String>>,
    /// Memoised [`WorkspaceState::resolve_fk`] results keyed by (table, column, attribute):
    /// E301, E302 and W303 ask the same question for every FK.
    fk_cache: Mutex<FkCache>,
}

impl<'a> Pass2Index<'a> {
    pub fn build(state: &'a WorkspaceState) -> Self {
        let mut models = HashMap::new();
        let mut owners: HashMap<TableKey, Vec<String>> = HashMap::new();
        for entry in state.file_models.iter() {
            for m in entry.value().iter() {
                if let Some(ref t) = m.table_name {
                    owners
                        .entry((m.declarative_root.clone(), m.schema.clone(), t.clone()))
                        .or_default()
                        .push(m.name.clone());
                }
                let canonical = state
                    .model_index
                    .get(&m.name)
                    .is_some_and(|loc| loc.uri == *entry.key());
                if canonical {
                    models.insert(m.name.clone(), m.clone());
                }
            }
        }
        for names in owners.values_mut() {
            names.sort_unstable();
        }
        let tables = state
            .table_index
            .iter()
            .map(|e| (e.key().clone(), e.value().clone()))
            .collect();
        let core_tables = state
            .file_facts
            .iter()
            .flat_map(|e| {
                e.value()
                    .core_tables
                    .iter()
                    .map(|t| t.name.clone())
                    .collect::<Vec<_>>()
            })
            .collect();
        Self {
            state,
            models,
            tables,
            core_tables,
            owners,
            fk_cache: Mutex::new(HashMap::new()),
        }
    }

    fn model(&self, name: &str) -> Option<&Model> {
        self.models.get(name)
    }

    /// ORM or Core table (schema prefix tolerated).
    fn table_exists(&self, table: &str) -> bool {
        let short = short_name(table);
        self.tables.contains_key(table)
            || self.tables.contains_key(short)
            || self.core_tables.contains(table)
            || self.core_tables.contains(short)
    }

    /// Target of a FK through the workspace's single resolver. `None` when the table owner is
    /// unknown (or, in string form, several tables share the bare name).
    fn resolve_fk(&self, fk: &ForeignKeyRef) -> Option<Arc<FkTarget>> {
        let key = (fk.table.clone(), fk.column.clone(), fk.attribute);
        let mut cache = self.fk_cache.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(hit) = cache.get(&key) {
            return hit.clone();
        }
        let hit = self
            .state
            .resolve_fk(&fk.table, &fk.column, fk.attribute)
            .map(Arc::new);
        cache.insert(key, hit.clone());
        hit
    }

    /// True when the FK's table resolves, or names an existing ORM/Core table the resolver
    /// declined (ambiguous bare name, Core table). A class name in string form is not a table.
    fn fk_table_known(&self, fk: &ForeignKeyRef) -> bool {
        self.resolve_fk(fk).is_some()
            || self.table_exists(&fk.table)
            || (fk.attribute && self.model(short_name(&fk.table)).is_some())
    }
}

// ── Entry point ───────────────────────────────────────────────────────────────

/// Run all F01 rules on the models for one file and return LSP diagnostics.
///
/// Call from pass 2 after the full workspace is indexed and linked.
pub fn check_file(models: &[Model], index: &Pass2Index) -> Vec<Diagnostic> {
    let mut out: Vec<Diagnostic> = Vec::new();

    for model in models {
        // 1xx — structure & constraints
        w101_missing_tablename(model, &mut out);
        e102_duplicate_tablename(model, index, &mut out);
        e103_duplicate_column(model, &mut out);
        e105_table_arg_column_not_found(model, &mut out);
        // 2xx — columns & types
        w201_nullable_not_optional(model, &mut out);
        // 3xx — foreign keys
        e301_unknown_fk_table(model, index, &mut out);
        e302_fk_column_not_found(model, index, &mut out);
        w303_fk_type_mismatch(model, index, &mut out);
        // 4xx — relationships
        e401_rel_target_not_found(model, index, &mut out);
        w402_w403_back_populates(model, index, &mut out);
        w404_uselist_mismatch(model, &mut out);
        w405_target_mismatch(model, &mut out);
        h406_missing_fk_for_relationship(model, index, &mut out);
        h407_unique_missing_one_to_one(model, index, &mut out);
        w408_unknown_cascade(model, &mut out);
        w409_orphan_without_delete(model, &mut out);
    }

    // H410 — whole-file cycle pass
    h410_circular_relationship(models, &mut out);

    crate::util::findings::sort_findings(&mut out);
    out
}

// ── 1xx — Structure & constraints ─────────────────────────────────────────────

fn w101_missing_tablename(model: &Model, out: &mut Vec<Diagnostic>) {
    if model.table_name.is_some() {
        return;
    }
    let is_abstract = model
        .bases
        .iter()
        .any(|b| SA_ABSTRACT_BASES.contains(&b.as_str()));
    if !is_abstract {
        out.push(d(
            "SQLA-W101",
            DiagnosticSeverity::WARNING,
            format!("Model `{}` has no __tablename__", model.name),
            model.name_range,
        ));
    }
}

/// Two models claim the same table only when declarative root, schema and name all agree.
fn e102_duplicate_tablename(model: &Model, index: &Pass2Index, out: &mut Vec<Diagnostic>) {
    let Some(ref table) = model.table_name else {
        return;
    };
    let key = (
        model.declarative_root.clone(),
        model.schema.clone(),
        table.clone(),
    );
    let Some(owners) = index.owners.get(&key) else {
        return;
    };
    // The later-indexed owner is the last writer of the table index; when that owner sits in a
    // different (root, schema) group, the last class in name order stands in.
    let reported = match index.tables.get(table) {
        Some(last) if owners.contains(last) => last,
        _ => match owners.last() {
            Some(l) => l,
            None => return,
        },
    };
    if *reported != model.name {
        return;
    }
    if let Some(other) = owners.iter().find(|n| **n != model.name) {
        out.push(d(
            "SQLA-E102",
            DiagnosticSeverity::ERROR,
            format!(
                "Duplicate table name `{}` (also used by `{}`)",
                table, other
            ),
            model.name_range,
        ));
    }
}

fn e103_duplicate_column(model: &Model, out: &mut Vec<Diagnostic>) {
    for (col_name, range) in &model.duplicate_columns {
        out.push(d(
            "SQLA-E103",
            DiagnosticSeverity::ERROR,
            format!("Duplicate column `{}` on model `{}`", col_name, model.name),
            *range,
        ));
    }
}

/// `__table_args__` constructs name database columns, so match on `Column::db_name`.
fn e105_table_arg_column_not_found(model: &Model, out: &mut Vec<Diagnostic>) {
    for table_arg in &model.table_args {
        for (col_name, range) in table_arg.columns.iter().zip(table_arg.column_ranges.iter()) {
            if model.column_by_db_name(col_name).is_none() {
                out.push(d(
                    "SQLA-E105",
                    DiagnosticSeverity::ERROR,
                    format!(
                        "Column `{}` not found on model `{}` (in {})",
                        col_name, model.name, table_arg.kind
                    ),
                    *range,
                ));
            }
        }
    }
}

// ── 2xx — Columns & types ─────────────────────────────────────────────────────

fn w201_nullable_not_optional(model: &Model, out: &mut Vec<Diagnostic>) {
    for col in model.columns.values() {
        if col.foreign_key.is_some()
            && col.args.nullable
            && !col.args.primary_key
            && !is_optional(&col.mapped_type)
            && !matches!(col.mapped_type, MappedType::Unknown(_))
        {
            out.push(d(
                "SQLA-W201",
                DiagnosticSeverity::WARNING,
                format!("Column `{}` is nullable but type is not Optional", col.name),
                col.name_range,
            ));
        }
    }
}

// ── 3xx — Foreign keys ────────────────────────────────────────────────────────

fn e301_unknown_fk_table(model: &Model, index: &Pass2Index, out: &mut Vec<Diagnostic>) {
    for col in model.columns.values() {
        let Some(fk) = &col.foreign_key else {
            continue;
        };
        if !index.fk_table_known(fk) {
            out.push(d(
                "SQLA-E301",
                DiagnosticSeverity::ERROR,
                format!("Foreign key references unknown table `{}`", fk.table),
                fk.halves.map_or(fk.range, |(table, _)| table),
            ));
        }
    }
}

fn e302_fk_column_not_found(model: &Model, index: &Pass2Index, out: &mut Vec<Diagnostic>) {
    for col in model.columns.values() {
        let Some(fk) = &col.foreign_key else {
            continue;
        };
        if index
            .resolve_fk(fk)
            .is_some_and(|target| target.column.is_none())
        {
            out.push(d(
                "SQLA-E302",
                DiagnosticSeverity::ERROR,
                format!(
                    "Column `{}` not found on table `{}`",
                    fk.column,
                    short_name(&fk.table)
                ),
                fk.halves.map_or(fk.range, |(_, column)| column),
            ));
        }
    }
}

fn w303_fk_type_mismatch(model: &Model, index: &Pass2Index, out: &mut Vec<Diagnostic>) {
    for col in model.columns.values() {
        let Some(fk) = &col.foreign_key else {
            continue;
        };
        let Some(target) = index.resolve_fk(fk) else {
            continue;
        };
        let Some(target_col) = &target.column else {
            continue;
        };
        let (own, target) = (effective_type(col), effective_type(&target_col.column));
        let (Some(a), Some(b)) = (family_of_type(own), family_of_type(target)) else {
            continue; // unknown on either side: silence (P4)
        };
        if a != b {
            out.push(d(
                "SQLA-W303",
                DiagnosticSeverity::WARNING,
                format!(
                    "Type mismatch: `{}` is {} but `{}.{}` is {}",
                    col.name,
                    base_type(own),
                    short_name(&fk.table),
                    fk.column,
                    base_type(target),
                ),
                fk.range,
            ));
        }
    }
}

// ── 4xx — Relationships ───────────────────────────────────────────────────────

fn e401_rel_target_not_found(model: &Model, index: &Pass2Index, out: &mut Vec<Diagnostic>) {
    for rel in model.relationships.values() {
        if rel.target_model.is_empty() {
            continue;
        }
        if index.model(&rel.target_model).is_none() {
            out.push(d(
                "SQLA-E401",
                DiagnosticSeverity::ERROR,
                format!("Relationship target model `{}` not found", rel.target_model),
                rel.target_range.unwrap_or(rel.name_range),
            ));
        }
    }
}

/// W402 and W403 share a single lookup path — both check the counterpart's back_populates.
fn w402_w403_back_populates(model: &Model, index: &Pass2Index, out: &mut Vec<Diagnostic>) {
    for rel in model.relationships.values() {
        let Some(ref bp) = rel.back_populates else {
            continue;
        };
        // Skip if target doesn't exist (E401 already fired there).
        let Some(target_model) = index.model(&rel.target_model) else {
            continue;
        };

        let range = rel.back_populates_range.unwrap_or(rel.name_range);

        match target_model.relationship(bp) {
            None => {
                out.push(d(
                    "SQLA-W403",
                    DiagnosticSeverity::WARNING,
                    format!(
                        "back_populates `{}` not found on model `{}`",
                        bp, rel.target_model
                    ),
                    range,
                ));
            }
            Some(target_rel) => {
                // A counterpart that omits back_populates is not a mismatch.
                if let Some(ref counter) = target_rel.back_populates {
                    if *counter != rel.name {
                        out.push(d(
                            "SQLA-W402",
                            DiagnosticSeverity::WARNING,
                            format!(
                                "back_populates mismatch: `{}.{}` points to `{}`, not `{}`",
                                rel.target_model, bp, counter, rel.name
                            ),
                            range,
                        ));
                    }
                }
            }
        }
    }
}

fn w404_uselist_mismatch(model: &Model, out: &mut Vec<Diagnostic>) {
    for rel in model.relationships.values() {
        if let Some(uselist) = rel.uselist {
            if uselist != rel.is_list {
                out.push(d(
                    "SQLA-W404",
                    DiagnosticSeverity::WARNING,
                    format!(
                        "`uselist={}` but type annotation for `{}` is {}",
                        uselist,
                        rel.name,
                        if rel.is_list { "a list" } else { "not a list" },
                    ),
                    rel.full_range,
                ));
            }
        }
    }
}

fn w405_target_mismatch(model: &Model, out: &mut Vec<Diagnostic>) {
    for rel in model.relationships.values() {
        let Some(ref explicit) = rel.explicit_target else {
            continue;
        };
        let Some(ref annotation) = rel.annotation_target else {
            continue;
        };
        if explicit != annotation {
            out.push(d(
                "SQLA-W405",
                DiagnosticSeverity::WARNING,
                format!(
                    "Type annotation says `{}` but relationship() argument says `{}`",
                    annotation, explicit
                ),
                rel.target_range.unwrap_or(rel.name_range),
            ));
        }
    }
}

fn h406_missing_fk_for_relationship(model: &Model, index: &Pass2Index, out: &mut Vec<Diagnostic>) {
    for rel in model.relationships.values() {
        if rel.is_list {
            continue; // Only scalar relationships
        }
        if rel.secondary.is_some() {
            continue; // Many-to-many via association table — FK lives in the secondary, not on the model
        }
        if rel.primaryjoin.is_some() {
            continue;
        }
        if model.table_name.is_none() {
            continue; // table name unknown (P4)
        }
        if rel.target_model.is_empty() {
            continue;
        }
        // Skip if target doesn't exist (E401)
        let Some(target) = index.model(&rel.target_model) else {
            continue;
        };
        if target.table_name.is_none() {
            continue; // table name unknown (P4)
        }

        // Check if any FK column links to the target model/table
        let has_fk = model.all_columns().any(|col| {
            col.foreign_key
                .as_ref()
                .is_some_and(|fk| fk_points_at(fk, target))
        });
        if has_fk {
            continue;
        }

        // Naming-convention fallback: {rel_name}_id or {target_lower}_id
        let naming_present = model.column(&format!("{}_id", rel.name)).is_some()
            || model
                .column(&format!("{}_id", rel.target_model.to_lowercase()))
                .is_some();
        if naming_present {
            continue;
        }

        // The FK may legitimately live on the other side (e.g. one-to-one "back side").
        let target_has_fk_back = target.all_columns().any(|col| {
            col.foreign_key
                .as_ref()
                .is_some_and(|fk| fk_points_at(fk, model))
        });
        if target_has_fk_back {
            continue;
        }

        out.push(d(
            "SQLA-H406",
            DiagnosticSeverity::HINT,
            format!(
                "No foreign key column found linking `{}` to `{}` — consider adding one or using `secondary`",
                model.name, rel.target_model
            ),
            rel.name_range,
        ));
    }
}

fn h407_unique_missing_one_to_one(model: &Model, index: &Pass2Index, out: &mut Vec<Diagnostic>) {
    for rel in model.relationships.values() {
        // Explicit one-to-one: uselist=false and scalar annotation
        if rel.uselist != Some(false) || rel.is_list {
            continue;
        }

        let Some(target) = index.model(&rel.target_model) else {
            continue;
        };
        if target.table_name.is_none() {
            continue;
        }

        for col in model.columns.values() {
            let Some(ref fk) = col.foreign_key else {
                continue;
            };
            let links_to_target = fk_points_at(fk, target);
            if !links_to_target {
                continue;
            }
            if !col.args.unique && !col.args.primary_key {
                out.push(d(
                    "SQLA-H407",
                    DiagnosticSeverity::HINT,
                    format!(
                        "One-to-one relationship `{}` — consider adding `unique=True` to column `{}`",
                        rel.name, col.name
                    ),
                    col.name_range,
                ));
            }
        }
    }
}

fn w408_unknown_cascade(model: &Model, out: &mut Vec<Diagnostic>) {
    for rel in model.relationships.values() {
        let Some(ref cascade) = rel.cascade else {
            continue;
        };
        let range = rel.cascade_range.unwrap_or(rel.full_range);
        for token in cascade.split(',').map(str::trim).filter(|t| !t.is_empty()) {
            if !VALID_CASCADE.contains(&token) {
                out.push(d(
                    "SQLA-W408",
                    DiagnosticSeverity::WARNING,
                    format!("Unknown cascade option `{}`", token),
                    range,
                ));
            }
        }
    }
}

fn w409_orphan_without_delete(model: &Model, out: &mut Vec<Diagnostic>) {
    for rel in model.relationships.values() {
        let Some(ref cascade) = rel.cascade else {
            continue;
        };
        let tokens: Vec<&str> = cascade
            .split(',')
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .collect();
        if tokens.contains(&"delete-orphan")
            && !tokens.contains(&"delete")
            && !tokens.contains(&"all")
        {
            let range = rel.cascade_range.unwrap_or(rel.full_range);
            out.push(d(
                "SQLA-W409",
                DiagnosticSeverity::WARNING,
                "`delete-orphan` cascade requires `delete` or `all`".to_string(),
                range,
            ));
        }
    }
}

// ── H410 — Circular relationships ─────────────────────────────────────────────

/// A relationship edge between two models of the file (index into the sorted name list).
struct Edge<'a> {
    from: usize,
    to: usize,
    rel: &'a str,
    range: crate::model::types::Range,
}

/// Tarjan's strongly-connected components over a dense adjacency list.
struct Tarjan<'a> {
    adj: &'a [Vec<usize>],
    order: Vec<Option<usize>>,
    low: Vec<usize>,
    on_stack: Vec<bool>,
    stack: Vec<usize>,
    next: usize,
    comp: Vec<usize>,
    sizes: Vec<usize>,
}

impl<'a> Tarjan<'a> {
    fn run(adj: &'a [Vec<usize>]) -> (Vec<usize>, Vec<usize>) {
        let n = adj.len();
        let mut t = Tarjan {
            adj,
            order: vec![None; n],
            low: vec![0; n],
            on_stack: vec![false; n],
            stack: Vec::new(),
            next: 0,
            comp: vec![usize::MAX; n],
            sizes: Vec::new(),
        };
        for v in 0..n {
            if t.order[v].is_none() {
                t.visit(v);
            }
        }
        (t.comp, t.sizes)
    }

    fn visit(&mut self, v: usize) {
        self.order[v] = Some(self.next);
        self.low[v] = self.next;
        self.next += 1;
        self.stack.push(v);
        self.on_stack[v] = true;
        for i in 0..self.adj[v].len() {
            let w = self.adj[v][i];
            match self.order[w] {
                None => {
                    self.visit(w);
                    self.low[v] = self.low[v].min(self.low[w]);
                }
                Some(ow) if self.on_stack[w] => {
                    self.low[v] = self.low[v].min(ow);
                }
                Some(_) => {}
            }
        }
        if Some(self.low[v]) == self.order[v] {
            let id = self.sizes.len();
            let mut size = 0;
            while let Some(w) = self.stack.pop() {
                self.on_stack[w] = false;
                self.comp[w] = id;
                size += 1;
                if w == v {
                    break;
                }
            }
            self.sizes.push(size);
        }
    }
}

/// Shortest path `start ⇝ goal` staying inside component `comp_id`, via sorted adjacency.
fn shortest_path(
    adj: &[Vec<usize>],
    comp: &[usize],
    comp_id: usize,
    start: usize,
    goal: usize,
) -> Vec<usize> {
    let mut parent: Vec<Option<usize>> = vec![None; adj.len()];
    let mut seen = vec![false; adj.len()];
    let mut queue = VecDeque::from([start]);
    seen[start] = true;
    while let Some(v) = queue.pop_front() {
        if v == goal {
            break;
        }
        for &w in &adj[v] {
            if !seen[w] && comp[w] == comp_id {
                seen[w] = true;
                parent[w] = Some(v);
                queue.push_back(w);
            }
        }
    }
    let mut path = vec![goal];
    let mut cur = goal;
    while cur != start {
        match parent[cur] {
            Some(p) => {
                path.push(p);
                cur = p;
            }
            None => break,
        }
    }
    path.reverse();
    path
}

/// Flag every non-`back_populates` relationship edge that lies in a strongly-connected group of
/// three or more models of the file. Output order is by (model name, relationship name).
fn h410_circular_relationship(models: &[Model], out: &mut Vec<Diagnostic>) {
    let mut names: Vec<&str> = models.iter().map(|m| m.name.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    let pos: HashMap<&str, usize> = names.iter().enumerate().map(|(i, n)| (*n, i)).collect();

    // Edges with back_populates are intentional bidirectional pairs — skip them.
    let mut edges: Vec<Edge> = Vec::new();
    for model in models {
        let Some(&from) = pos.get(model.name.as_str()) else {
            continue;
        };
        for rel in model.relationships.values() {
            if rel.back_populates.is_some() {
                continue;
            }
            let Some(&to) = pos.get(rel.target_model.as_str()) else {
                continue; // only within-file edges
            };
            if from == to {
                continue;
            }
            edges.push(Edge {
                from,
                to,
                rel: &rel.name,
                range: rel.name_range,
            });
        }
    }
    edges.sort_by(|a, b| (a.from, a.rel).cmp(&(b.from, b.rel)));

    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); names.len()];
    for e in &edges {
        adj[e.from].push(e.to);
    }
    for targets in &mut adj {
        targets.sort_unstable();
        targets.dedup();
    }

    let (comp, sizes) = Tarjan::run(&adj);
    for e in &edges {
        let c = comp[e.from];
        if c != comp[e.to] || sizes[c] < 3 {
            continue;
        }
        // The cycle through this edge: from → to ⇝ from.
        let mut path = vec![e.from];
        path.extend(shortest_path(&adj, &comp, c, e.to, e.from));
        let rendered = path
            .iter()
            .map(|&i| names[i])
            .collect::<Vec<_>>()
            .join(" → ");
        out.push(d(
            "SQLA-H410",
            DiagnosticSeverity::HINT,
            format!("Circular relationship detected: {rendered}"),
            e.range,
        ));
    }
}

// ── Unit tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use tower_lsp_server::ls_types::Uri;

    use super::*;
    use crate::model::types::{
        Column, ColumnArgs, ForeignKeyRef, MappedType, Model, Range, Relationship, TableArg,
    };
    use crate::state::WorkspaceState;

    /// Build the per-pass index from `state`, then run F01 on `models`.
    fn check_file(models: &[Model], state: &WorkspaceState) -> Vec<Diagnostic> {
        super::check_file(models, &Pass2Index::build(state))
    }

    fn messages(diags: &[Diagnostic], c: &str) -> Vec<String> {
        diags
            .iter()
            .filter(|d| code(d) == c)
            .map(|d| d.message.clone())
            .collect()
    }

    fn db_named(mut col: Column, db_name: &str) -> Column {
        col.key = Some(db_name.to_string());
        col
    }

    fn def_range() -> Range {
        Range {
            start_line: 0,
            start_col: 0,
            end_line: 0,
            end_col: 10,
        }
    }

    fn bare_model(name: &str, table: Option<&str>) -> Model {
        Model {
            name: name.to_string(),
            table_name: table.map(|s| s.to_string()),
            bases: vec!["Base".to_string()],
            inherited: Default::default(),
            columns: HashMap::new(),
            relationships: HashMap::new(),
            table_args: vec![],
            duplicate_columns: vec![],
            docstring: None,
            name_range: def_range(),
            full_range: def_range(),
            schema: None,
            declarative_root: None,
            has_repr: false,
            methods: Vec::new(),
            association_proxies: Vec::new(),
        }
    }

    fn int_col(name: &str) -> Column {
        Column {
            table_key: None,
            name: name.to_string(),
            key: None,
            mapped_type: MappedType::Int,
            args: ColumnArgs {
                primary_key: false,
                nullable: false,
                explicit_nullable_false: false,
                explicit_nullable_true: false,
                unique: false,
                index: false,
                default: None,
                server_default: None,
                unresolved_alias: false,
            },
            foreign_key: None,
            doc: None,
            name_range: def_range(),
            full_range: def_range(),
            sql_type: None,
            comment: None,
            annotated: false,
            origin: None,
        }
    }

    fn fk_col(name: &str, table: &str, col: &str, nullable: bool) -> Column {
        Column {
            table_key: None,
            name: name.to_string(),
            key: None,
            mapped_type: if nullable {
                MappedType::Optional(Box::new(MappedType::Int))
            } else {
                MappedType::Int
            },
            args: ColumnArgs {
                primary_key: false,
                nullable,
                explicit_nullable_false: false,
                explicit_nullable_true: false,
                unique: false,
                index: false,
                default: None,
                server_default: None,
                unresolved_alias: false,
            },
            foreign_key: Some(ForeignKeyRef {
                table: table.to_string(),
                column: col.to_string(),
                raw_text: format!("{table}.{col}"),
                range: def_range(),
                halves: None,
                attribute: false,
            }),
            doc: None,
            name_range: def_range(),
            full_range: def_range(),
            sql_type: None,
            comment: None,
            annotated: false,
            origin: None,
        }
    }

    fn rel(name: &str, target: &str, is_list: bool, back_pop: Option<&str>) -> Relationship {
        Relationship {
            name: name.to_string(),
            target_model: target.to_string(),
            explicit_target: None,
            annotation_target: None,
            back_populates: back_pop.map(|s| s.to_string()),
            lazy: None,
            uselist: None,
            secondary: None,
            cascade: None,
            is_list,
            backref: None,
            remote_side: false,
            has_foreign_keys: false,
            string_fk_refs: vec![],
            viewonly: None,
            name_range: def_range(),
            full_range: def_range(),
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

    fn populate_state(state: &WorkspaceState, uri: &Uri, models: Vec<Model>) {
        state.update_file(uri, models);
    }

    fn uri(s: &str) -> Uri {
        s.parse().unwrap()
    }

    // ── W101 ──────────────────────────────────────────────────────────────────

    #[test]
    fn req_diag_01_missing_tablename_fires_for_concrete() {
        let state = WorkspaceState::new();
        let model = bare_model("User", None);
        let diags = check_file(&[model], &state);
        assert_eq!(diags.len(), 1);
        assert_eq!(code(&diags[0]), "SQLA-W101");
    }

    #[test]
    fn req_diag_01_missing_tablename_silent_for_abstract_base() {
        let state = WorkspaceState::new();
        let mut model = bare_model("Base", None);
        model.bases = vec!["DeclarativeBase".to_string()];
        let diags = check_file(&[model], &state);
        assert!(diags.is_empty());
    }

    // ── E102 ──────────────────────────────────────────────────────────────────

    #[test]
    fn req_diag_02_duplicate_tablename() {
        let state = WorkspaceState::new();
        let u1 = uri("file:///a.py");
        let u2 = uri("file:///b.py");
        let m1 = bare_model("User", Some("users"));
        let m2 = bare_model("Account", Some("users"));
        populate_state(&state, &u1, vec![m1.clone()]);
        populate_state(&state, &u2, vec![m2.clone()]);

        let diags = check_file(&[m2], &state);
        assert!(diags.iter().any(|d| code(d) == "SQLA-E102"), "{diags:?}");
    }

    // ── E103 ──────────────────────────────────────────────────────────────────

    #[test]
    fn req_diag_03_duplicate_column() {
        let state = WorkspaceState::new();
        let mut model = bare_model("Post", Some("posts"));
        model
            .duplicate_columns
            .push(("title".to_string(), def_range()));
        let diags = check_file(&[model], &state);
        assert_eq!(code(&diags[0]), "SQLA-E103");
    }

    // ── E105 ──────────────────────────────────────────────────────────────────

    #[test]
    fn req_diag_04_table_arg_column_not_found() {
        let state = WorkspaceState::new();
        let mut model = bare_model("Post", Some("posts"));
        model.table_args.push(TableArg {
            kind: "Index".to_string(),
            columns: vec!["titel".to_string()], // typo
            column_ranges: vec![def_range()],
            full_range: def_range(),
            name: None,
            name_range: None,
            referred_columns: Vec::new(),
        });
        model.columns.insert("title".to_string(), int_col("title"));
        let diags = check_file(&[model], &state);
        assert_eq!(code(&diags[0]), "SQLA-E105");
    }

    // ── W201 ──────────────────────────────────────────────────────────────────

    #[test]
    fn req_diag_05_nullable_not_optional_fires() {
        let state = WorkspaceState::new();
        let mut model = bare_model("Post", Some("posts"));
        // FK column, nullable=true but type is NOT Optional
        let mut col = fk_col("author_id", "users", "id", false);
        col.args.nullable = true;
        col.mapped_type = MappedType::Int; // not Optional → should fire
        model.columns.insert("author_id".to_string(), col);
        let diags = check_file(&[model], &state);
        assert!(diags.iter().any(|d| code(d) == "SQLA-W201"), "{diags:?}");
    }

    #[test]
    fn req_diag_05_nullable_not_optional_silent_for_optional_type() {
        let state = WorkspaceState::new();
        let mut model = bare_model("Post", Some("posts"));
        let col = fk_col("author_id", "users", "id", true); // nullable=true, Optional type
        model.columns.insert("author_id".to_string(), col);
        let diags = check_file(&[model], &state);
        assert!(!diags.iter().any(|d| code(d) == "SQLA-W201"), "{diags:?}");
    }

    // ── E301 ──────────────────────────────────────────────────────────────────

    #[test]
    fn req_diag_06_unknown_fk_table() {
        let state = WorkspaceState::new();
        let mut model = bare_model("Post", Some("posts"));
        model.columns.insert(
            "author_id".to_string(),
            fk_col("author_id", "user", "id", false),
        );
        let diags = check_file(&[model], &state);
        assert!(diags.iter().any(|d| code(d) == "SQLA-E301"), "{diags:?}");
    }

    #[test]
    fn req_diag_06_fk_no_false_positive_when_target_indexed() {
        let state = WorkspaceState::new();
        let user = bare_model("User", Some("users"));
        populate_state(&state, &uri("file:///user.py"), vec![user]);

        let mut post = bare_model("Post", Some("posts"));
        post.columns.insert(
            "author_id".to_string(),
            fk_col("author_id", "users", "id", false),
        );
        let diags = check_file(&[post], &state);
        assert!(!diags.iter().any(|d| code(d) == "SQLA-E301"), "{diags:?}");
    }

    // ── E302 ──────────────────────────────────────────────────────────────────

    #[test]
    fn req_diag_07_fk_column_not_found() {
        let state = WorkspaceState::new();
        let mut user = bare_model("User", Some("users"));
        user.columns.insert("id".to_string(), int_col("id"));
        populate_state(&state, &uri("file:///user.py"), vec![user]);

        let mut post = bare_model("Post", Some("posts"));
        post.columns.insert(
            "author_id".to_string(),
            fk_col("author_id", "users", "uuid", false), // "uuid" doesn't exist
        );
        let diags = check_file(&[post], &state);
        assert!(diags.iter().any(|d| code(d) == "SQLA-E302"), "{diags:?}");
    }

    // ── W303 ──────────────────────────────────────────────────────────────────

    #[test]
    fn req_diag_08_fk_type_mismatch() {
        let state = WorkspaceState::new();
        let mut user = bare_model("User", Some("users"));
        let mut uid = int_col("id");
        uid.mapped_type = MappedType::Str; // target is Str
        user.columns.insert("id".to_string(), uid);
        populate_state(&state, &uri("file:///user.py"), vec![user]);

        let mut post = bare_model("Post", Some("posts"));
        let mut col = fk_col("author_id", "users", "id", false);
        col.mapped_type = MappedType::Int; // local is Int → mismatch
        post.columns.insert("author_id".to_string(), col);
        let diags = check_file(&[post], &state);
        assert!(diags.iter().any(|d| code(d) == "SQLA-W303"), "{diags:?}");
    }

    #[test]
    fn req_diag_08_fk_type_mismatch_silent_for_unknown() {
        let state = WorkspaceState::new();
        let mut user = bare_model("User", Some("users"));
        let mut uid = int_col("id");
        uid.mapped_type = MappedType::Unknown("X".to_string());
        user.columns.insert("id".to_string(), uid);
        populate_state(&state, &uri("file:///user.py"), vec![user]);

        let mut post = bare_model("Post", Some("posts"));
        let mut col = fk_col("author_id", "users", "id", false);
        col.mapped_type = MappedType::Int;
        post.columns.insert("author_id".to_string(), col);
        let diags = check_file(&[post], &state);
        assert!(!diags.iter().any(|d| code(d) == "SQLA-W303"), "{diags:?}");
    }

    // ── E401 ──────────────────────────────────────────────────────────────────

    #[test]
    fn req_diag_09_rel_target_not_found() {
        let state = WorkspaceState::new();
        let mut model = bare_model("Post", Some("posts"));
        model
            .relationships
            .insert("author".to_string(), rel("author", "Ghost", false, None));
        let diags = check_file(&[model], &state);
        assert!(diags.iter().any(|d| code(d) == "SQLA-E401"), "{diags:?}");
    }

    // ── W402/W403 ─────────────────────────────────────────────────────────────

    #[test]
    fn req_diag_10_back_populates_mismatch() {
        let state = WorkspaceState::new();
        // Post.author has back_populates="posts"
        // User.posts has back_populates="wrong" instead of "author"
        let mut post = bare_model("Post", Some("posts"));
        post.relationships.insert(
            "author".to_string(),
            rel("author", "User", false, Some("posts")),
        );

        let mut user = bare_model("User", Some("users"));
        user.relationships.insert(
            "posts".to_string(),
            rel("posts", "Post", true, Some("wrong")),
        );

        let u_uri = uri("file:///user.py");
        populate_state(&state, &u_uri, vec![user]);

        let diags = check_file(&[post], &state);
        assert!(diags.iter().any(|d| code(d) == "SQLA-W402"), "{diags:?}");
    }

    #[test]
    fn req_diag_11_back_populates_not_found() {
        let state = WorkspaceState::new();
        let mut post = bare_model("Post", Some("posts"));
        post.relationships.insert(
            "author".to_string(),
            rel("author", "User", false, Some("posts")),
        );

        let user = bare_model("User", Some("users")); // User has no .posts relationship
        populate_state(&state, &uri("file:///user.py"), vec![user]);

        let diags = check_file(&[post], &state);
        assert!(diags.iter().any(|d| code(d) == "SQLA-W403"), "{diags:?}");
    }

    // ── W404 ──────────────────────────────────────────────────────────────────

    #[test]
    fn req_diag_12_uselist_mismatch() {
        let state = WorkspaceState::new();
        let mut model = bare_model("User", Some("users"));
        let mut r = rel("posts", "Post", true, None); // is_list=true
        r.uselist = Some(false); // but uselist=False → mismatch
        model.relationships.insert("posts".to_string(), r);
        let diags = check_file(&[model], &state);
        assert!(diags.iter().any(|d| code(d) == "SQLA-W404"), "{diags:?}");
    }

    // ── W405 ──────────────────────────────────────────────────────────────────

    #[test]
    fn req_diag_13_target_mismatch() {
        let state = WorkspaceState::new();
        let mut model = bare_model("Post", Some("posts"));
        let mut r = rel("author", "User", false, None);
        r.explicit_target = Some("Account".to_string()); // disagrees with annotation
        r.annotation_target = Some("User".to_string());
        model.relationships.insert("author".to_string(), r);
        let diags = check_file(&[model], &state);
        assert!(diags.iter().any(|d| code(d) == "SQLA-W405"), "{diags:?}");
    }

    // ── W408/W409 ─────────────────────────────────────────────────────────────

    #[test]
    fn req_diag_16_unknown_cascade() {
        let state = WorkspaceState::new();
        let mut model = bare_model("User", Some("users"));
        let mut r = rel("posts", "Post", true, None);
        r.cascade = Some("save-update, explode".to_string()); // "explode" is invalid
        model.relationships.insert("posts".to_string(), r);
        let diags = check_file(&[model], &state);
        assert!(diags.iter().any(|d| code(d) == "SQLA-W408"), "{diags:?}");
    }

    #[test]
    fn req_diag_17_orphan_without_delete() {
        let state = WorkspaceState::new();
        let mut model = bare_model("User", Some("users"));
        let mut r = rel("posts", "Post", true, None);
        r.cascade = Some("save-update, delete-orphan".to_string()); // missing delete
        model.relationships.insert("posts".to_string(), r);
        let diags = check_file(&[model], &state);
        assert!(diags.iter().any(|d| code(d) == "SQLA-W409"), "{diags:?}");
    }

    // ── H410 ──────────────────────────────────────────────────────────────────

    #[test]
    fn req_diag_18_circular_relationship_three_models() {
        let state = WorkspaceState::new();
        let mut a = bare_model("A", Some("a"));
        a.relationships
            .insert("b".to_string(), rel("b", "B", false, None));
        let mut b = bare_model("B", Some("b_t"));
        b.relationships
            .insert("c".to_string(), rel("c", "C", false, None));
        let mut c = bare_model("C", Some("c_t"));
        c.relationships
            .insert("a".to_string(), rel("a", "A", false, None));

        let diags = check_file(&[a, b, c], &state);
        assert!(diags.iter().any(|d| code(d) == "SQLA-H410"), "{diags:?}");
    }

    #[test]
    fn req_diag_18_two_model_loop_silent() {
        let state = WorkspaceState::new();
        // A→B and B→A without back_populates: length-2 cycle — should NOT fire
        let mut a = bare_model("A", Some("a"));
        a.relationships
            .insert("b".to_string(), rel("b", "B", false, None));
        let mut b = bare_model("B", Some("b_t"));
        b.relationships
            .insert("a".to_string(), rel("a", "A", false, None));

        let diags = check_file(&[a, b], &state);
        assert!(!diags.iter().any(|d| code(d) == "SQLA-H410"), "{diags:?}");
    }

    #[test]
    fn req_diag_18_back_populates_pair_silent() {
        let state = WorkspaceState::new();
        let mut user = bare_model("User", Some("users"));
        user.relationships.insert(
            "posts".to_string(),
            rel("posts", "Post", true, Some("author")),
        );
        let mut post = bare_model("Post", Some("posts"));
        post.relationships.insert(
            "author".to_string(),
            rel("author", "User", false, Some("posts")),
        );

        let diags = check_file(&[user, post], &state);
        assert!(!diags.iter().any(|d| code(d) == "SQLA-H410"), "{diags:?}");
    }

    // ── DB-name matching (E105 / E302) ────────────────────────────────────────

    fn table_arg(kind: &str, cols: &[&str]) -> TableArg {
        TableArg {
            kind: kind.to_string(),
            columns: cols.iter().map(|s| s.to_string()).collect(),
            column_ranges: cols.iter().map(|_| def_range()).collect(),
            full_range: def_range(),
            name: None,
            name_range: None,
            referred_columns: Vec::new(),
        }
    }

    #[test]
    fn e105_matches_database_column_names_not_attribute_names() {
        let state = WorkspaceState::new();
        let mut m = bare_model("Admin", Some("admins"));
        m.columns.insert(
            "role_id".to_string(),
            db_named(int_col("role_id"), "admin_role_id"),
        );
        m.table_args
            .push(table_arg("UniqueConstraint", &["admin_role_id"]));
        assert!(check_file(&[m.clone()], &state).is_empty());

        // The Python attribute name is not a database column name here.
        m.table_args.clear();
        m.table_args.push(table_arg("Index", &["role_id"]));
        let diags = check_file(&[m], &state);
        assert_eq!(messages(&diags, "SQLA-E105").len(), 1, "{diags:?}");
    }

    #[test]
    fn e105_sees_inherited_columns_by_db_name() {
        let state = WorkspaceState::new();
        let mut m = bare_model("Admin", Some("admins"));
        m.inherited.columns.insert(
            "last_active_at".to_string(),
            db_named(int_col("last_active_at"), "last_active"),
        );
        m.table_args.push(table_arg("Index", &["last_active"]));
        assert!(check_file(&[m], &state).is_empty());
    }

    #[test]
    fn e302_matches_target_database_column_name() {
        let state = WorkspaceState::new();
        let mut user = bare_model("User", Some("users"));
        user.columns
            .insert("pk".to_string(), db_named(int_col("pk"), "user_id"));
        populate_state(&state, &uri("file:///user.py"), vec![user]);

        let mut ok = bare_model("Post", Some("posts"));
        ok.columns
            .insert("a".to_string(), fk_col("a", "users", "user_id", false));
        assert!(
            !check_file(&[ok], &state)
                .iter()
                .any(|d| code(d) == "SQLA-E302")
        );

        let mut bad = bare_model("Post", Some("posts"));
        bad.columns
            .insert("a".to_string(), fk_col("a", "users", "pk", false));
        let diags = check_file(&[bad], &state);
        assert_eq!(
            messages(&diags, "SQLA-E302"),
            vec!["Column `pk` not found on table `users`".to_string()]
        );
    }

    // ── W402 counterpart without back_populates ───────────────────────────────

    fn user_post_state(counter_bp: Option<&str>) -> (WorkspaceState, Model) {
        let state = WorkspaceState::new();
        let mut user = bare_model("User", Some("users"));
        user.relationships
            .insert("posts".to_string(), rel("posts", "Post", true, counter_bp));
        populate_state(&state, &uri("file:///user.py"), vec![user]);
        let mut post = bare_model("Post", Some("posts"));
        post.relationships.insert(
            "author".to_string(),
            rel("author", "User", false, Some("posts")),
        );
        (state, post)
    }

    #[test]
    fn w402_silent_when_counterpart_has_no_back_populates() {
        let (state, post) = user_post_state(None);
        let diags = check_file(&[post], &state);
        assert!(!diags.iter().any(|d| code(d) == "SQLA-W402"), "{diags:?}");
    }

    #[test]
    fn w402_silent_when_counterpart_points_back() {
        let (state, post) = user_post_state(Some("author"));
        let diags = check_file(&[post], &state);
        assert!(!diags.iter().any(|d| code(d) == "SQLA-W402"), "{diags:?}");
    }

    #[test]
    fn w402_and_w403_messages_and_ranges_follow_spec() {
        let (state, mut post) = user_post_state(Some("wrong"));
        let bp_range = Range {
            start_line: 3,
            start_col: 5,
            end_line: 3,
            end_col: 12,
        };
        if let Some(r) = post.relationships.get_mut("author") {
            r.back_populates_range = Some(bp_range);
        }
        let diags = check_file(&[post.clone()], &state);
        assert_eq!(
            messages(&diags, "SQLA-W402"),
            vec![
                "back_populates mismatch: `User.posts` points to `wrong`, not `author`".to_string()
            ]
        );
        let w402 = diags.iter().find(|d| code(d) == "SQLA-W402").unwrap();
        assert_eq!(w402.range.start.line, 3);
        assert_eq!(w402.range.start.character, 5);

        // W403: counterpart attribute missing, no back_populates range → name_range.
        if let Some(r) = post.relationships.get_mut("author") {
            r.back_populates = Some("articles".to_string());
            r.back_populates_range = None;
        }
        let diags = check_file(&[post], &state);
        assert_eq!(
            messages(&diags, "SQLA-W403"),
            vec!["back_populates `articles` not found on model `User`".to_string()]
        );
        let w403 = diags.iter().find(|d| code(d) == "SQLA-W403").unwrap();
        assert_eq!(w403.range.end.character, def_range().end_col);
    }

    // ── H406 ──────────────────────────────────────────────────────────────────

    #[test]
    fn h406_silent_with_primaryjoin_and_message_matches_spec() {
        let state = WorkspaceState::new();
        populate_state(
            &state,
            &uri("file:///user.py"),
            vec![bare_model("User", Some("users"))],
        );
        let mut profile = bare_model("Profile", Some("profiles"));
        profile
            .relationships
            .insert("owner".to_string(), rel("owner", "User", false, None));
        let diags = check_file(&[profile.clone()], &state);
        assert_eq!(
            messages(&diags, "SQLA-H406"),
            vec!["No foreign key column found linking `Profile` to `User` — consider adding one or using `secondary`".to_string()]
        );

        if let Some(r) = profile.relationships.get_mut("owner") {
            r.primaryjoin = Some("User.id == Profile.uid".to_string());
        }
        let diags = check_file(&[profile], &state);
        assert!(!diags.iter().any(|d| code(d) == "SQLA-H406"), "{diags:?}");
    }

    // ── E102 ──────────────────────────────────────────────────────────────────

    fn e102_count(root_a: Option<&str>, root_b: Option<&str>, schema_b: Option<&str>) -> usize {
        let make = |name: &str, root: Option<&str>, schema: Option<&str>| {
            let mut m = bare_model(name, Some("fingerprints"));
            m.declarative_root = root.map(String::from);
            m.schema = schema.map(String::from);
            m
        };
        let a = make("FingerprintRaw", root_a, None);
        let b = make("Fingerprint", root_b, schema_b);
        let state = WorkspaceState::new();
        populate_state(&state, &uri("file:///a.py"), vec![a]);
        populate_state(&state, &uri("file:///b.py"), vec![b.clone()]);
        check_file(&[b], &state)
            .iter()
            .filter(|d| code(d) == "SQLA-E102")
            .count()
    }

    #[test]
    fn e102_same_root_and_schema_fires() {
        assert_eq!(e102_count(Some("Base"), Some("Base"), None), 1);
    }

    #[test]
    fn e102_silent_across_declarative_roots() {
        assert_eq!(e102_count(Some("MigrationBase"), Some("Base"), None), 0);
    }

    #[test]
    fn e102_silent_across_schemas() {
        assert_eq!(e102_count(Some("Base"), Some("Base"), Some("other")), 0);
    }

    // ── W408 ──────────────────────────────────────────────────────────────────

    #[test]
    fn w408_accepts_none_cascade_token() {
        let state = WorkspaceState::new();
        let mut model = bare_model("User", Some("users"));
        let mut r = rel("posts", "Post", true, None);
        r.cascade = Some("none".to_string());
        model.relationships.insert("posts".to_string(), r);
        let diags = check_file(&[model], &state);
        assert!(!diags.iter().any(|d| code(d) == "SQLA-W408"), "{diags:?}");
    }

    // ── H410 determinism ──────────────────────────────────────────────────────

    fn cycle_models() -> Vec<Model> {
        let mut models = Vec::new();
        // A→B→C→A plus a D→A tail and an E ↔ F back_populates pair (not part of any cycle).
        for (name, target, tbl) in [
            ("A", "B", "a"),
            ("B", "C", "b"),
            ("C", "A", "c"),
            ("D", "A", "d"),
        ] {
            let mut m = bare_model(name, Some(tbl));
            let rel_name = target.to_lowercase();
            m.relationships
                .insert(rel_name.clone(), rel(&rel_name, target, false, None));
            models.push(m);
        }
        models
    }

    #[test]
    fn h410_is_deterministic_and_reports_cycle_path() {
        let state = WorkspaceState::new();
        let first = check_file(&cycle_models(), &state);
        let first_msgs = messages(&first, "SQLA-H410");
        assert_eq!(
            first_msgs,
            vec![
                "Circular relationship detected: A → B → C → A".to_string(),
                "Circular relationship detected: B → C → A → B".to_string(),
                "Circular relationship detected: C → A → B → C".to_string(),
            ]
        );
        for _ in 0..30 {
            let again = check_file(&cycle_models(), &state);
            assert_eq!(messages(&again, "SQLA-H410"), first_msgs);
        }
    }

    // ── E301 Core tables / schema-qualified ───────────────────────────────────

    #[test]
    fn e301_silent_for_core_table_and_schema_qualified_fk() {
        use crate::model::types::{CoreTable, FileFacts};
        let state = WorkspaceState::new();
        state.file_facts.insert(
            uri("file:///core.py"),
            FileFacts {
                core_tables: vec![CoreTable {
                    name: "audit_log".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        let mut posts = bare_model("Post", Some("posts"));
        posts.columns.insert("id".to_string(), int_col("id"));
        populate_state(&state, &uri("file:///post.py"), vec![posts]);

        let mut m = bare_model("Comment", Some("comments"));
        m.columns.insert(
            "log_id".to_string(),
            fk_col("log_id", "audit_log", "id", false),
        );
        m.columns.insert(
            "post_id".to_string(),
            fk_col("post_id", "public.posts", "id", false),
        );
        let diags = check_file(&[m], &state);
        assert!(!diags.iter().any(|d| code(d) == "SQLA-E301"), "{diags:?}");
        assert!(!diags.iter().any(|d| code(d) == "SQLA-E302"), "{diags:?}");

        let mut bad = bare_model("Comment", Some("comments"));
        bad.columns
            .insert("x".to_string(), fk_col("x", "public.nowhere", "id", false));
        let diags = check_file(&[bad], &state);
        assert_eq!(messages(&diags, "SQLA-E301").len(), 1, "{diags:?}");
    }

    // ── FK resolution is the workspace resolver (review finding 3) ────────────

    fn schema_user(name: &str, schema: &str, id_type: MappedType) -> Model {
        let mut m = bare_model(name, Some("users"));
        m.schema = Some(schema.to_string());
        let mut id = int_col("id");
        id.mapped_type = id_type;
        m.columns.insert("id".to_string(), id);
        m
    }

    fn fk_diags(state: &WorkspaceState, table: &str, column: &str) -> Vec<Diagnostic> {
        let mut p = bare_model("P", Some("p"));
        p.columns
            .insert("a_id".to_string(), fk_col("a_id", table, column, false));
        check_file(&[p], state)
    }

    #[test]
    fn req_diag_06_schema_qualified_fk_picks_exact_schema_in_either_index_order() {
        for u1_first in [true, false] {
            let state = WorkspaceState::new();
            let u1 = schema_user("U1", "s1", MappedType::Str);
            let u2 = schema_user("U2", "s2", MappedType::Int);
            let (f1, f2) = (uri("file:///u1.py"), uri("file:///u2.py"));
            if u1_first {
                populate_state(&state, &f1, vec![u1]);
                populate_state(&state, &f2, vec![u2]);
            } else {
                populate_state(&state, &f2, vec![u2]);
                populate_state(&state, &f1, vec![u1]);
            }
            let diags = fk_diags(&state, "s2.users", "id");
            for c in ["SQLA-E301", "SQLA-E302", "SQLA-W303"] {
                assert!(
                    !diags.iter().any(|d| code(d) == c),
                    "u1_first={u1_first} {c}: {diags:?}"
                );
            }
        }
    }

    #[test]
    fn req_diag_07_sti_subclass_column_satisfies_fk() {
        let state = WorkspaceState::new();
        let mut user = bare_model("User", Some("users"));
        user.columns.insert("id".to_string(), int_col("id"));
        populate_state(&state, &uri("file:///user.py"), vec![user]);
        let mut admin = bare_model("Admin", None);
        admin.bases = vec!["User".to_string()];
        admin.columns.insert("level".to_string(), int_col("level"));
        populate_state(&state, &uri("file:///admin.py"), vec![admin]);

        let diags = fk_diags(&state, "users", "level");
        assert!(!diags.iter().any(|d| code(d) == "SQLA-E302"), "{diags:?}");
        let diags = fk_diags(&state, "users", "missing");
        assert_eq!(messages(&diags, "SQLA-E302").len(), 1, "{diags:?}");
    }

    #[test]
    fn req_diag_07_fk_matches_column_key() {
        let state = WorkspaceState::new();
        let mut legacy = bare_model("Legacy", Some("legacy"));
        let mut code_col = int_col("code");
        code_col.key = Some("code".to_string());
        code_col.table_key = Some("kode".to_string());
        legacy.columns.insert("code".to_string(), code_col);
        populate_state(&state, &uri("file:///legacy.py"), vec![legacy]);

        let diags = fk_diags(&state, "legacy", "kode");
        assert!(!diags.iter().any(|d| code(d) == "SQLA-E302"), "{diags:?}");
    }

    #[test]
    fn req_diag_06_string_fk_naming_a_class_is_unknown_table() {
        let state = WorkspaceState::new();
        let mut user = bare_model("User", Some("users"));
        user.columns.insert("id".to_string(), int_col("id"));
        populate_state(&state, &uri("file:///user.py"), vec![user]);

        let diags = fk_diags(&state, "User", "id");
        assert_eq!(messages(&diags, "SQLA-E301").len(), 1, "{diags:?}");
    }
    // ── W303 type families ────────────────────────────────────────────────────

    fn sql(name: &str) -> MappedType {
        MappedType::SqlType {
            name: name.to_string(),
            args: vec![],
        }
    }

    /// W303 findings for FK column typed `(mapped, sql)` against target `(mapped, sql)`.
    fn w303(
        own: (MappedType, Option<MappedType>),
        target: (MappedType, Option<MappedType>),
    ) -> Vec<String> {
        let state = WorkspaceState::new();
        let mut user = bare_model("User", Some("users"));
        let mut id = int_col("id");
        id.mapped_type = target.0;
        id.sql_type = target.1;
        user.columns.insert("id".to_string(), id);
        populate_state(&state, &uri("file:///user.py"), vec![user]);
        let mut post = bare_model("Post", Some("posts"));
        let mut col = fk_col("author_id", "users", "id", false);
        col.mapped_type = own.0;
        col.sql_type = own.1;
        post.columns.insert("author_id".to_string(), col);
        messages(&check_file(&[post], &state), "SQLA-W303")
    }

    #[test]
    fn w303_normalizes_to_type_families() {
        // int annotation vs Integer sql type: same family.
        assert!(
            w303(
                (MappedType::Int, None),
                (MappedType::Int, Some(sql("Integer")))
            )
            .is_empty()
        );
        assert!(
            w303(
                (MappedType::Int, Some(sql("BigInteger"))),
                (MappedType::Int, Some(sql("SmallInteger")))
            )
            .is_empty()
        );
        // str family: String / Text / Unicode.
        assert!(
            w303(
                (MappedType::Str, Some(sql("String"))),
                (MappedType::Str, Some(sql("Text")))
            )
            .is_empty()
        );
        // Optional is stripped.
        assert!(
            w303(
                (MappedType::Optional(Box::new(MappedType::Int)), None),
                (MappedType::Int, None)
            )
            .is_empty()
        );
        // Two different SqlTypes are no longer always "matching".
        let msgs = w303(
            (MappedType::Unknown("x".into()), Some(sql("String"))),
            (MappedType::Int, Some(sql("Integer"))),
        );
        assert_eq!(
            msgs,
            vec!["Type mismatch: `author_id` is String but `users.id` is Integer".to_string()]
        );
        // Annotation str vs Integer column type.
        assert_eq!(
            w303(
                (MappedType::Str, None),
                (MappedType::Int, Some(sql("Integer")))
            )
            .len(),
            1
        );
        // uuid vs int.
        assert_eq!(
            w303(
                (MappedType::Int, None),
                (MappedType::Unknown("x".into()), Some(sql("Uuid")))
            )
            .len(),
            1
        );
    }

    #[test]
    fn w303_silent_when_a_side_is_unclassified() {
        assert!(
            w303(
                (MappedType::Int, None),
                (MappedType::Int, Some(sql("JSONB")))
            )
            .is_empty()
        );
        assert!(
            w303(
                (MappedType::ForwardRef("X".into()), None),
                (MappedType::Int, None)
            )
            .is_empty()
        );
    }

    // ── W201 uses resolved nullability only ───────────────────────────────────

    #[test]
    fn w201_ignores_stale_explicit_nullable_true_flag() {
        let state = WorkspaceState::new();
        let mut model = bare_model("Post", Some("posts"));
        let mut col = fk_col("author_id", "users", "id", false);
        col.args.nullable = false;
        col.args.explicit_nullable_true = true;
        model.columns.insert("author_id".to_string(), col);
        let diags = check_file(&[model], &state);
        assert!(!diags.iter().any(|d| code(d) == "SQLA-W201"), "{diags:?}");
    }

    // ── clean-blog baseline ───────────────────────────────────────────────────

    #[test]
    fn req_diag_clean_blog_zero_findings() {
        use crate::parsing::extractor::extract_classes;
        use std::fs;

        let fixtures = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/e2e/fixtures/clean_blog");

        let state = WorkspaceState::new();

        // Index every model file into the state first
        let model_files = [
            "models/base.py",
            "models/user.py",
            "models/post.py",
            "models/tag.py",
            "models/comment.py",
        ];
        let mut all_uris = vec![];
        for rel_path in &model_files {
            let path = fixtures.join(rel_path);
            let src = fs::read_to_string(&path).unwrap();
            let mut parser = tree_sitter::Parser::new();
            parser
                .set_language(&tree_sitter_python::LANGUAGE.into())
                .unwrap();
            let tree = parser.parse(&src, None).unwrap();
            let (models, _) = extract_classes(&src, &tree, &dashmap::DashMap::new());
            let uri: Uri = format!("file://{}", path.display()).parse().unwrap();
            state.update_file(&uri, models);
            all_uris.push(uri);
        }

        // Now check each file — all should produce zero findings
        for uri in &all_uris {
            if let Some(models) = state.file_models.get(uri) {
                let diags = check_file(&models, &state);
                assert!(
                    diags.is_empty(),
                    "clean_blog/{:?}: unexpected diagnostics: {diags:?}",
                    uri
                );
            }
        }
    }

    fn code(d: &Diagnostic) -> &str {
        match &d.code {
            Some(NumberOrString::String(s)) => s.as_str(),
            _ => "",
        }
    }

    // ── E102 reported once, on the later-indexed owner ────────────────────────

    #[test]
    fn req_diag_02_reports_only_the_later_indexed_owner() {
        let state = WorkspaceState::new();
        let user = bare_model("User", Some("users"));
        let account = bare_model("Account", Some("users"));
        populate_state(&state, &uri("file:///a.py"), vec![user.clone()]);
        populate_state(&state, &uri("file:///b.py"), vec![account.clone()]);

        let earlier = check_file(&[user], &state);
        assert!(
            !earlier.iter().any(|d| code(d) == "SQLA-E102"),
            "{earlier:?}"
        );

        let later = check_file(&[account], &state);
        let e102: Vec<&Diagnostic> = later.iter().filter(|d| code(d) == "SQLA-E102").collect();
        assert_eq!(e102.len(), 1, "{later:?}");
        assert_eq!(
            e102[0].message,
            "Duplicate table name `users` (also used by `User`)"
        );
        assert_eq!(e102[0].range, to_lsp(def_range()));
    }

    // ── H406 ──────────────────────────────────────────────────────────────────

    fn h406_count(profile: &Model, user: Model) -> usize {
        let state = WorkspaceState::new();
        populate_state(&state, &uri("file:///user.py"), vec![user]);
        check_file(std::slice::from_ref(profile), &state)
            .iter()
            .filter(|d| code(d) == "SQLA-H406")
            .count()
    }

    fn profile_with_owner_rel() -> Model {
        let mut profile = bare_model("Profile", Some("profiles"));
        profile
            .relationships
            .insert("owner".to_string(), rel("owner", "User", false, None));
        profile
    }

    #[test]
    fn req_diag_14_silent_with_name_id_column() {
        let mut profile = profile_with_owner_rel();
        assert_eq!(h406_count(&profile, bare_model("User", Some("users"))), 1);
        profile
            .columns
            .insert("owner_id".to_string(), int_col("owner_id"));
        assert_eq!(h406_count(&profile, bare_model("User", Some("users"))), 0);

        let mut profile = profile_with_owner_rel();
        profile
            .columns
            .insert("user_id".to_string(), int_col("user_id"));
        assert_eq!(h406_count(&profile, bare_model("User", Some("users"))), 0);
    }

    #[test]
    fn req_diag_14_silent_when_a_table_name_is_unknown() {
        let profile = profile_with_owner_rel();
        assert_eq!(h406_count(&profile, bare_model("User", None)), 0);

        let mut tableless = profile_with_owner_rel();
        tableless.table_name = None;
        assert_eq!(h406_count(&tableless, bare_model("User", Some("users"))), 0);
    }

    // ── H407 ──────────────────────────────────────────────────────────────────

    fn h407_diags(unique: bool, target: Option<Model>) -> Vec<Diagnostic> {
        let state = WorkspaceState::new();
        if let Some(t) = target {
            populate_state(&state, &uri("file:///user.py"), vec![t]);
        }
        let mut profile = bare_model("Profile", Some("profiles"));
        let mut fk = fk_col("user_id", "users", "id", false);
        fk.args.unique = unique;
        fk.name_range = Range {
            start_line: 3,
            start_col: 4,
            end_line: 3,
            end_col: 11,
        };
        profile.columns.insert("user_id".to_string(), fk);
        let mut r = rel("user", "User", false, None);
        r.uselist = Some(false);
        profile.relationships.insert("user".to_string(), r);
        check_file(&[profile], &state)
            .into_iter()
            .filter(|d| code(d) == "SQLA-H407")
            .collect()
    }

    #[test]
    fn req_diag_15_unique_missing_one_to_one() {
        let diags = h407_diags(false, Some(bare_model("User", Some("users"))));
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert_eq!(
            diags[0].message,
            "One-to-one relationship `user` — consider adding `unique=True` to column `user_id`"
        );
        assert_eq!(diags[0].range.start.line, 3);
        assert_eq!(diags[0].range.start.character, 4);
        assert_eq!(diags[0].range.end.character, 11);

        assert!(h407_diags(true, Some(bare_model("User", Some("users")))).is_empty());
    }

    #[test]
    fn req_diag_15_silent_without_resolved_target_with_table() {
        assert!(h407_diags(false, None).is_empty());
        assert!(h407_diags(false, Some(bare_model("User", None))).is_empty());
    }

    // ── Severity, noqa, order, partial files ──────────────────────────────────

    #[test]
    fn req_diag_19_severity_override_keeps_code() {
        let state = WorkspaceState::new();
        let diags = check_file(&[bare_model("User", None)], &state);
        assert_eq!(diags[0].severity, Some(DiagnosticSeverity::WARNING));
        let mut cfg = crate::config::DiagnosticsConfig::default();
        cfg.severity
            .insert("SQLA-W101".to_string(), "hint".to_string());
        let out = crate::config::filter_diagnostics(diags, &cfg);
        assert_eq!(out.len(), 1);
        assert_eq!(code(&out[0]), "SQLA-W101");
        assert_eq!(out[0].severity, Some(DiagnosticSeverity::HINT));
    }

    #[test]
    fn req_diag_20_noqa_suppression() {
        let state = WorkspaceState::new();
        let cfg = crate::config::DiagnosticsConfig::default();
        let finding = || check_file(&[bare_model("User", None)], &state);
        let run = |src: &str| crate::config::apply_noqa_with_config(finding(), src, &cfg);

        assert_eq!(run("class User(Base):\n").len(), 1);
        assert!(run("class User(Base):  # noqa: SQLA-W101\n").is_empty());
        assert!(run("class User(Base):  # noqa\n").is_empty());
        assert!(run("# noqa: file\nclass User(Base):\n").is_empty());
        // A different code does not suppress this finding.
        let kept = run("class User(Base):  # noqa: SQLA-W303\n");
        assert!(kept.iter().any(|d| code(d) == "SQLA-W101"), "{kept:?}");
    }

    #[test]
    fn req_diag_21_findings_are_in_source_order() {
        let state = WorkspaceState::new();
        let mut model = bare_model("User", None);
        let at = |line: u32| Range {
            start_line: line,
            start_col: 4,
            end_line: line,
            end_col: 9,
        };
        model.duplicate_columns.push(("title".to_string(), at(5)));
        model.duplicate_columns.push(("id".to_string(), at(2)));
        let diags = check_file(&[model.clone()], &state);
        let order: Vec<(u32, &str)> = diags
            .iter()
            .map(|d| (d.range.start.line, code(d)))
            .collect();
        assert_eq!(
            order,
            vec![(0, "SQLA-W101"), (2, "SQLA-E103"), (5, "SQLA-E103")]
        );
        assert_eq!(check_file(&[model], &state), diags);
    }

    #[test]
    fn req_diag_22_partial_file_no_panic() {
        use crate::parsing::extractor::extract_classes;
        let src = "\
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column

class Base(DeclarativeBase):
    pass

class Good(Base):
    __tablename__ = \"goods\"
    id: Mapped[int] = mapped_column(primary_key=True)

def broken(:
    @@@ !!

class Other(Base):
    __tablename__ = \"others\"
    name: Mapped[str] = mapped_column(
";
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .unwrap();
        let tree = parser.parse(src, None).unwrap();
        let (models, _) = extract_classes(src, &tree, &dashmap::DashMap::new());
        let good = models.iter().find(|m| m.name == "Good").unwrap();
        assert_eq!(good.table_name.as_deref(), Some("goods"));
        assert!(good.column("id").is_some());

        let state = WorkspaceState::new();
        let diags = check_file(&models, &state);
        assert!(
            !diags
                .iter()
                .any(|d| d.message.contains("`Good`") && code(d) != "SQLA-W101"),
            "{diags:?}"
        );
    }
}
