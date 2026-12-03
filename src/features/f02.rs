/// F02 — Best-practice lints (SQLA-1xx..6xx).
///
/// Fires on code that is valid but carries a hidden cost or is on its way out.
/// Runs in Pass 2 after the full workspace is indexed.
use tower_lsp_server::ls_types::{
    Diagnostic, DiagnosticSeverity, DiagnosticTag, NumberOrString, Position, Range, Uri,
};

use super::f02_modern;
use crate::{
    model::types::{Column, ForeignKeyRef, MappedType, Model, Relationship},
    parsing::python::mentions_ident,
    state::WorkspaceState,
};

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

fn diag(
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

fn diag_deprecated(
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
        tags: Some(vec![DiagnosticTag::DEPRECATED]),
        ..Default::default()
    }
}

/// Patterns that identify a mutable literal default.
fn is_mutable_default(text: &str) -> bool {
    let t = text.trim();
    t.starts_with("dict(")
        || t.starts_with("list(")
        || t.starts_with("set(")
        || (t.starts_with('{') && t.ends_with('}'))
        || (t.starts_with('[') && t.ends_with(']'))
}

/// The callable that replaces a mutable literal default: `list`, `dict` or `set`.
fn mutable_default_callable(text: &str) -> &'static str {
    let t = text.trim();
    if t.starts_with("dict(") {
        "dict"
    } else if t.starts_with("set(") {
        "set"
    } else if t.starts_with('{') {
        if t == "{}" || t.contains(':') || t.contains("**") {
            "dict"
        } else {
            "set"
        }
    } else {
        "list"
    }
}

/// Last dotted segment of a type name (`sa.String` → `String`).
fn short_type_name(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name)
}

// ── Entry point ───────────────────────────────────────────────────────────────

/// Run all F02 lints on the models for one file and return LSP diagnostics.
///
/// `target_dialect` is the configured SQL dialect (gates `SQLA-H206`); `uri` is the file the
/// models were extracted from.
///
/// Call from `run_pass2` alongside F01.
pub fn check_file(
    uri: &Uri,
    models: &[Model],
    state: &WorkspaceState,
    target_dialect: Option<&str>,
) -> Vec<Diagnostic> {
    let mut out: Vec<Diagnostic> = Vec::new();

    h107_no_naming_convention(uri, state, &mut out);
    let dialect = target_dialect
        .and_then(|d| d.split('+').next())
        .map(|d| d.trim().to_ascii_lowercase())
        .filter(|d| matches!(d.as_str(), "mysql" | "mariadb" | "oracle" | "mssql"));

    for model in models {
        // 1xx — structure & constraints
        w104_missing_primary_key(model, &mut out);
        h106_unnamed_constraint(model, state, &mut out);
        // 2xx — columns & types
        for col in model.columns.values() {
            h202_optional_without_nullable(model.name.as_str(), col, &mut out);
            w203_mutable_default(model.name.as_str(), col, &mut out);
            w204_default_and_server_default(model.name.as_str(), col, &mut out);
            h205_naive_datetime(model.name.as_str(), col, &mut out);
            if let Some(d) = dialect.as_deref() {
                h206_unbounded_string(model.name.as_str(), col, d, &mut out);
            }
            i207_missing_column_comment(col, &mut out);
        }
        // 3xx / 4xx — foreign keys and relationships. The target model is resolved once
        // per relationship and shared by every rule below.
        for rel in model.relationships.values() {
            let target: Option<Model> = if rel.target_model.is_empty() {
                None
            } else {
                state.find_model(&rel.target_model).map(|(_, m)| m)
            };
            let target = target.as_ref();
            w304_ambiguous_foreign_keys(model, rel, target, &mut out);
            w305_composite_fk_no_foreign_keys(model, rel, target, &mut out);
            w411_missing_remote_side(model, rel, &mut out);
            h412_secondary_with_data_columns(model, rel, state, &mut out);
            w413_non_collection_mapped(model, rel, target, &mut out);
            h414_lazy_select_scalar(model, rel, target, &mut out);
            h415_lazy_joined_collection(model.name.as_str(), rel, &mut out);
            h416_viewonly_write(model, rel, state, &mut out);
            // 5xx — modernization
            w501_legacy_backref(model.name.as_str(), rel, &mut out);
        }
        // 6xx — ORM extensions
        h601_hybrid_without_expression(model, &mut out);
        h602_association_proxy_misconfigured(model, state, &mut out);
        h603_validates_without_include_removes(model, &mut out);
    }

    // W502 / I503 / W504 / I505 / I506
    out.extend(f02_modern::check_file(uri, state));

    crate::util::findings::sort_findings(&mut out);
    out
}

// ── 1xx — Structure & constraints ─────────────────────────────────────────────

fn w104_missing_primary_key(model: &Model, out: &mut Vec<Diagnostic>) {
    if model.table_name.is_none() {
        return; // abstract or base class — W101 handles this separately
    }
    // An imported alias we cannot read may itself be `mapped_column(primary_key=True)`.
    let has_pk_col = model
        .all_columns()
        .any(|c| c.args.primary_key || c.args.unresolved_alias);
    let has_pk_constraint = model
        .table_args
        .iter()
        .any(|ta| ta.kind == "PrimaryKeyConstraint");
    if !has_pk_col && !has_pk_constraint {
        out.push(diag(
            "SQLA-W104",
            DiagnosticSeverity::WARNING,
            format!(
                "Model `{}` has no primary key; add primary_key=True to a column \
                 or a PrimaryKeyConstraint",
                model.name
            ),
            model.name_range,
        ));
    }
}

fn h106_unnamed_constraint(model: &Model, state: &WorkspaceState, out: &mut Vec<Diagnostic>) {
    // A naming_convention on the model's declarative base names the constraint for us.
    let mut convention: Option<bool> = None;
    for ta in &model.table_args {
        // PrimaryKeyConstraint rarely needs an explicit name
        if ta.kind == "PrimaryKeyConstraint" {
            continue;
        }
        if ta.name.is_none() {
            let has_convention = *convention.get_or_insert_with(|| {
                model.declarative_root.as_deref().is_some_and(|root| {
                    state.file_facts.iter().any(|e| {
                        e.value()
                            .declarative_bases
                            .iter()
                            .any(|b| b.name == root && b.naming_convention)
                    })
                })
            });
            if has_convention {
                return;
            }
            out.push(diag(
                "SQLA-H106",
                DiagnosticSeverity::HINT,
                format!(
                    "{} has no name; add name= or set a naming_convention so \
                     migrations can target it",
                    ta.kind
                ),
                ta.full_range,
            ));
        }
    }
}

/// One finding per declarative base declared in this file that sets no `naming_convention`.
fn h107_no_naming_convention(uri: &Uri, state: &WorkspaceState, out: &mut Vec<Diagnostic>) {
    let Some(facts) = state.file_facts.get(uri) else {
        return;
    };
    for base in facts
        .declarative_bases
        .iter()
        .filter(|b| !b.naming_convention)
    {
        out.push(diag(
            "SQLA-H107",
            DiagnosticSeverity::HINT,
            "declarative base sets no naming_convention; constraints will get \
             unpredictable database-assigned names"
                .to_string(),
            base.range,
        ));
    }
}

// ── 2xx — Columns & types ─────────────────────────────────────────────────────

fn h202_optional_without_nullable(
    model_name: &str,
    col: &crate::model::types::Column,
    out: &mut Vec<Diagnostic>,
) {
    // Fires when annotation says Optional but nullable=False was explicit.
    // `ColumnArgs::nullable` defaults to `true`; we can only detect the
    // explicit-false case by checking if it was set to false.
    if col.args.explicit_nullable_false && matches!(col.mapped_type, MappedType::Optional(_)) {
        out.push(diag(
            "SQLA-H202",
            DiagnosticSeverity::HINT,
            format!(
                "Column `{}.{}` is typed Optional but declared nullable=False; \
                 the annotation and the column disagree",
                model_name, col.name
            ),
            col.name_range,
        ));
    }
}

fn w203_mutable_default(model_name: &str, col: &Column, out: &mut Vec<Diagnostic>) {
    let Some(default) = &col.args.default else {
        return;
    };
    if is_mutable_default(default) {
        out.push(diag(
            "SQLA-W203",
            DiagnosticSeverity::WARNING,
            format!(
                "Mutable default `{}` on `{}.{}` is shared across rows; \
                 wrap it in a callable, e.g. default={}",
                default,
                model_name,
                col.name,
                mutable_default_callable(default)
            ),
            col.name_range,
        ));
    }
}

fn w204_default_and_server_default(
    model_name: &str,
    col: &crate::model::types::Column,
    out: &mut Vec<Diagnostic>,
) {
    if col.args.default.is_some() && col.args.server_default.is_some() {
        out.push(diag(
            "SQLA-W204",
            DiagnosticSeverity::WARNING,
            format!(
                "Column `{}.{}` sets both default and server_default; \
                 they can diverge — keep one",
                model_name, col.name
            ),
            col.name_range,
        ));
    }
}

fn h205_naive_datetime(model_name: &str, col: &Column, out: &mut Vec<Diagnostic>) {
    // `DateTime(timezone=True)` / `DateTime(True)`; `None` when the name is not DateTime.
    fn naive_sql_datetime(name: &str, args: &[String]) -> Option<bool> {
        short_type_name(name)
            .eq_ignore_ascii_case("datetime")
            .then(|| {
                !args.iter().any(|a| {
                    let a: String = a.split_whitespace().collect();
                    a == "timezone=True" || a == "True"
                })
            })
    }
    // The explicit SQL type decides when present (`Mapped[datetime]` + `DateTime(timezone=True)`
    // is aware); otherwise the annotation does.
    let is_naive = match &col.sql_type {
        Some(MappedType::SqlType { name, args }) => naive_sql_datetime(name, args).unwrap_or(false),
        Some(MappedType::DateTime) => true,
        Some(_) => false,
        None => match &col.mapped_type {
            MappedType::DateTime => true,
            MappedType::Optional(inner) => matches!(**inner, MappedType::DateTime),
            MappedType::SqlType { name, args } => naive_sql_datetime(name, args).unwrap_or(false),
            _ => false,
        },
    };
    if is_naive {
        out.push(diag(
            "SQLA-H205",
            DiagnosticSeverity::HINT,
            format!(
                "DateTime column `{}.{}` is timezone-naive; pass timezone=True",
                model_name, col.name
            ),
            col.name_range,
        ));
    }
}

fn h206_unbounded_string(model_name: &str, col: &Column, dialect: &str, out: &mut Vec<Diagnostic>) {
    let Some(MappedType::SqlType { name, args }) = &col.sql_type else {
        return;
    };
    let short = short_type_name(name);
    if !(short.eq_ignore_ascii_case("string") || short.eq_ignore_ascii_case("varchar")) {
        return;
    }
    // Keyword-only args (`collation=...`) carry no length; `length=` and positional args do.
    if args
        .iter()
        .any(|a| !a.contains('=') || a.trim_start().starts_with("length="))
    {
        return;
    }
    out.push(diag(
        "SQLA-H206",
        DiagnosticSeverity::HINT,
        format!(
            "String column `{}.{}` has no length; `{}` requires one — use String(n)",
            model_name, col.name, dialect
        ),
        col.name_range,
    ));
}

fn i207_missing_column_comment(col: &Column, out: &mut Vec<Diagnostic>) {
    if col.comment.is_none() {
        out.push(diag(
            "SQLA-I207",
            DiagnosticSeverity::INFORMATION,
            format!(
                "column `{}` has no comment; add comment= to document it in the schema",
                col.name
            ),
            col.name_range,
        ));
    }
}

// ── 3xx — Foreign keys ────────────────────────────────────────────────────────

/// True when `fk` references `table` or class `class_name` (schema prefix tolerated).
fn fk_points_at(fk: &ForeignKeyRef, class_name: &str, table: Option<&str>) -> bool {
    let fk_table = referred_table_of(&fk.table);
    fk_table == class_name || table.is_some_and(|t| t == fk_table || t == fk.table)
}

/// Table part of a `[schema.]table` string.
fn referred_table_of(table: &str) -> &str {
    table.rsplit('.').next().unwrap_or(table)
}

fn w304_ambiguous_foreign_keys(
    model: &Model,
    rel: &Relationship,
    target: Option<&Model>,
    out: &mut Vec<Diagnostic>,
) {
    if rel.has_foreign_keys || rel.primaryjoin.is_some() {
        return; // explicitly disambiguated
    }
    if rel.target_model.is_empty() {
        return;
    }
    let target_table = target.and_then(|m| m.table_name.as_deref());
    let forward = model
        .all_columns()
        .filter(|col| {
            col.foreign_key
                .as_ref()
                .is_some_and(|fk| fk_points_at(fk, &rel.target_model, target_table))
        })
        .count();
    // FKs on the target pointing back at this model also join the two models; a
    // self-referential relationship has only the one set.
    let backward = match target {
        Some(t) if t.name != model.name => t
            .all_columns()
            .filter(|col| {
                col.foreign_key
                    .as_ref()
                    .is_some_and(|fk| fk_points_at(fk, &model.name, model.table_name.as_deref()))
            })
            .count(),
        _ => 0,
    };
    let fk_count = forward + backward;

    if fk_count >= 2 {
        out.push(diag(
            "SQLA-W304",
            DiagnosticSeverity::WARNING,
            format!(
                "Relationship `{}.{}` is ambiguous: `{}` has {} FKs to `{}`; \
                 add foreign_keys=",
                model.name, rel.name, model.name, fk_count, rel.target_model
            ),
            rel.name_range,
        ));
    }
}

fn w305_composite_fk_no_foreign_keys(
    model: &Model,
    rel: &Relationship,
    target: Option<&Model>,
    out: &mut Vec<Diagnostic>,
) {
    if rel.has_foreign_keys || rel.primaryjoin.is_some() || rel.target_model.is_empty() {
        return;
    }
    let target_table = target.and_then(|m| m.table_name.as_deref());
    let composite_constraint = model.table_args.iter().any(|ta| {
        ta.kind == "ForeignKeyConstraint"
            && (ta.columns.len() >= 2 || ta.referred_columns.len() >= 2)
            && ta.referred_columns.iter().any(|r| {
                let t = referred_table_of(&r.table);
                t == rel.target_model || target_table.is_some_and(|tt| tt == t)
            })
    });
    if composite_constraint {
        out.push(diag(
            "SQLA-W305",
            DiagnosticSeverity::WARNING,
            format!(
                "relationship `{}.{}` rides a composite FK; specify foreign_keys= explicitly",
                model.name, rel.name
            ),
            rel.name_range,
        ));
    }
}

// ── 4xx — Relationships ───────────────────────────────────────────────────────

fn w411_missing_remote_side(model: &Model, rel: &Relationship, out: &mut Vec<Diagnostic>) {
    // `primaryjoin=` (e.g. with `remote(...)`) orients the self-join just as well.
    if !rel.is_list
        && rel.target_model == model.name
        && !rel.remote_side
        && rel.primaryjoin.is_none()
    {
        out.push(diag(
            "SQLA-W411",
            DiagnosticSeverity::WARNING,
            format!(
                "Self-referential relationship `{}.{}` needs remote_side= \
                 to orient the self-join",
                model.name, rel.name
            ),
            rel.name_range,
        ));
    }
}

fn h412_secondary_with_data_columns(
    model: &Model,
    rel: &Relationship,
    state: &WorkspaceState,
    out: &mut Vec<Diagnostic>,
) {
    let Some(secondary) = rel.secondary.as_deref() else {
        return;
    };
    let name = secondary
        .trim()
        .trim_matches(|c: char| c == '"' || c == '\'');
    let has_data = state.file_facts.iter().any(|e| {
        e.value()
            .core_tables
            .iter()
            .any(|t| t.name == name && t.columns.iter().any(|c| c.foreign_key.is_none()))
    });
    if has_data {
        out.push(diag(
            "SQLA-H412",
            DiagnosticSeverity::HINT,
            format!(
                "association table `{}` (secondary of `{}.{}`) has data columns; \
                 consider the association-object pattern",
                name, model.name, rel.name
            ),
            rel.name_range,
        ));
    }
}

fn w413_non_collection_mapped(
    model: &Model,
    rel: &Relationship,
    target: Option<&Model>,
    out: &mut Vec<Diagnostic>,
) {
    // W413 owns the case where the *counterpart* is a many-to-many collection
    // (target is_list with `secondary`) but this side is annotated as a scalar.
    // F01's W404 owns the explicit `uselist=` contradiction.
    if rel.is_list || rel.uselist.is_some() {
        return;
    }
    let Some(bp) = &rel.back_populates else {
        return;
    };
    let Some(target_rel) = target.and_then(|t| t.relationship(bp)) else {
        return;
    };
    if target_rel.is_list && target_rel.secondary.is_some() {
        out.push(diag(
            "SQLA-W413",
            DiagnosticSeverity::WARNING,
            format!(
                "Relationship `{}.{}` is typed as a scalar but `{}.{}` is a \
                 many-to-many collection; use Mapped[list[{}]]",
                model.name, rel.name, rel.target_model, bp, rel.target_model
            ),
            rel.name_range,
        ));
    }
}

fn h414_lazy_select_scalar(
    model: &Model,
    rel: &Relationship,
    target: Option<&Model>,
    out: &mut Vec<Diagnostic>,
) {
    if rel.is_list {
        return;
    }
    // One-to-one relationships (where the counterpart is also scalar) carry
    // a lower N+1 risk than many-to-one. Skip when counterpart is resolvable
    // and also scalar — the truly high-risk case is Post.author (scalar) with
    // counterpart User.posts (list).
    if let Some(bp) = &rel.back_populates {
        if let Some(counterpart) = target.and_then(|t| t.relationship(bp)) {
            if !counterpart.is_list {
                return; // one-to-one pair — skip
            }
        }
    }
    let lazy = rel.lazy.as_deref().unwrap_or("select");
    if lazy == "select" {
        out.push(diag(
            "SQLA-H414",
            DiagnosticSeverity::HINT,
            format!(
                "Scalar relationship `{}.{}` uses lazy=\"select\" (N+1 risk); \
                 consider lazy=\"joined\"",
                model.name, rel.name
            ),
            rel.name_range,
        ));
    }
}

fn h415_lazy_joined_collection(
    model_name: &str,
    rel: &crate::model::types::Relationship,
    out: &mut Vec<Diagnostic>,
) {
    if !rel.is_list {
        return;
    }
    if rel.lazy.as_deref() == Some("joined") {
        out.push(diag(
            "SQLA-H415",
            DiagnosticSeverity::HINT,
            format!(
                "Collection relationship `{}.{}` uses lazy=\"joined\" (row blow-up); \
                 prefer lazy=\"selectin\"",
                model_name, rel.name
            ),
            rel.name_range,
        ));
    }
}

// ── 5xx — Modernization ───────────────────────────────────────────────────────

fn w501_legacy_backref(
    model_name: &str,
    rel: &crate::model::types::Relationship,
    out: &mut Vec<Diagnostic>,
) {
    if rel.backref.is_some() {
        out.push(diag_deprecated(
            "SQLA-W501",
            DiagnosticSeverity::WARNING,
            format!(
                "`{}.{}` uses `backref` (legacy); declare an explicit \
                 back_populates pair instead",
                model_name, rel.name
            ),
            rel.name_range,
        ));
    }
}

fn h416_viewonly_write(
    model: &Model,
    rel: &Relationship,
    state: &WorkspaceState,
    out: &mut Vec<Diagnostic>,
) {
    if rel.viewonly != Some(true) {
        return;
    }
    // A write counts only from a file that names the model class: `self.user = ...` in an
    // unrelated class elsewhere is not a write to `Survey.user` (P4: stay conservative).
    let written = state.file_facts.iter().any(|e| {
        e.value()
            .attribute_writes
            .iter()
            .any(|(attr, _)| *attr == rel.name)
            && state
                .file_sources
                .get(e.key())
                .is_some_and(|src| mentions_ident(&src, &model.name))
    });
    if written {
        out.push(diag(
            "SQLA-H416",
            DiagnosticSeverity::HINT,
            format!(
                "relationship `{}.{}` is viewonly but is written to; \
                 the write will be ignored at flush",
                model.name, rel.name
            ),
            rel.name_range,
        ));
    }
}

// ── 6xx — ORM extensions ──────────────────────────────────────────────────────

fn h601_hybrid_without_expression(model: &Model, out: &mut Vec<Diagnostic>) {
    for m in &model.methods {
        let is_hybrid = m.decorators.iter().any(|d| {
            let d = d.trim();
            d == "hybrid_property" || d.ends_with(".hybrid_property")
        });
        if !is_hybrid {
            continue;
        }
        let plain = format!("{}.expression", m.name);
        let inplace = format!("{}.inplace.expression", m.name);
        let has_expression = model.methods.iter().any(|o| {
            o.decorators.iter().any(|d| {
                let d: String = d.split_whitespace().collect();
                d == plain || d == inplace
            })
        });
        if !has_expression {
            out.push(diag(
                "SQLA-H601",
                DiagnosticSeverity::HINT,
                format!(
                    "hybrid_property `{}` has no .expression companion; \
                     queries will use Python-level fallback",
                    m.name
                ),
                m.name_range,
            ));
        }
    }
}

fn h602_association_proxy_misconfigured(
    model: &Model,
    state: &WorkspaceState,
    out: &mut Vec<Diagnostic>,
) {
    for proxy in &model.association_proxies {
        let Some(rel) = model.relationship(&proxy.relationship) else {
            out.push(diag(
                "SQLA-H602",
                DiagnosticSeverity::HINT,
                format!(
                    "association_proxy `{}` targets relationship `{}` but `{}` has no such relationship",
                    proxy.name, proxy.relationship, model.name
                ),
                proxy.name_range,
            ));
            continue;
        };
        if rel.target_model.is_empty() {
            continue;
        }
        let Some((_, target)) = state.find_model(&rel.target_model) else {
            continue; // unresolvable target — stay silent
        };
        let known = target.column(&proxy.attribute).is_some()
            || target.relationship(&proxy.attribute).is_some()
            || target.methods.iter().any(|m| m.name == proxy.attribute)
            || target
                .association_proxies
                .iter()
                .any(|p| p.name == proxy.attribute);
        if !known {
            out.push(diag(
                "SQLA-H602",
                DiagnosticSeverity::HINT,
                format!(
                    "association_proxy targets `{}.{}` but `{}` has no attribute `{}`",
                    proxy.relationship, proxy.attribute, target.name, proxy.attribute
                ),
                proxy.name_range,
            ));
        }
    }
}

/// Attribute names of a `validates("a", "b", include_removes=...)` decorator, plus whether
/// `include_removes=True` is present. None when the decorator is not `validates(...)`.
fn parse_validates(decorator: &str) -> Option<(Vec<String>, bool)> {
    let d = decorator.trim();
    let idx = d.find("validates(")?;
    if !(idx == 0 || d[..idx].ends_with('.')) {
        return None;
    }
    let inner = d[idx + "validates(".len()..].trim_end_matches(')');
    let names = inner
        .split(',')
        .map(str::trim)
        .filter_map(|p| {
            let q = p.chars().next().filter(|c| *c == '"' || *c == '\'')?;
            (p.len() >= 2 && p.ends_with(q)).then(|| p[1..p.len() - 1].to_string())
        })
        .collect();
    let compact: String = inner.split_whitespace().collect();
    Some((names, compact.contains("include_removes=True")))
}

fn h603_validates_without_include_removes(model: &Model, out: &mut Vec<Diagnostic>) {
    for m in &model.methods {
        for dec in &m.decorators {
            let Some((names, include_removes)) = parse_validates(dec) else {
                continue;
            };
            if include_removes {
                continue;
            }
            for name in names {
                if model.relationship(&name).is_some_and(|r| r.is_list) {
                    out.push(diag(
                        "SQLA-H603",
                        DiagnosticSeverity::HINT,
                        format!(
                            "@validates on collection `{name}` omits include_removes=True; \
                             removals won't be validated"
                        ),
                        m.name_range,
                    ));
                }
            }
        }
    }
}

// ── Unit tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use tower_lsp_server::ls_types::{DiagnosticTag, NumberOrString, Uri};

    use super::*;
    use crate::model::types::{
        Column, ColumnArgs, ForeignKeyRef, MappedType, Model, Range, Relationship, TableArg,
    };
    use crate::state::WorkspaceState;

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

    fn pk_col(name: &str) -> Column {
        Column {
            table_key: None,
            name: name.to_string(),
            key: None,
            mapped_type: MappedType::Int,
            args: ColumnArgs {
                primary_key: true,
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

    fn plain_col(name: &str) -> Column {
        Column {
            table_key: None,
            name: name.to_string(),
            key: None,
            mapped_type: MappedType::Str,
            args: ColumnArgs::default(),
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

    fn rel(name: &str, target: &str, is_list: bool) -> Relationship {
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

    fn uri(s: &str) -> Uri {
        s.parse().unwrap()
    }

    fn code(d: &Diagnostic) -> &str {
        match &d.code {
            Some(NumberOrString::String(s)) => s.as_str(),
            _ => "",
        }
    }

    // ── W104 ──────────────────────────────────────────────────────────────────

    #[test]
    fn lint_01_missing_primary_key_fires() {
        let state = WorkspaceState::new();
        let mut model = bare_model("Tag", Some("tags"));
        model.columns.insert("name".to_string(), plain_col("name")); // no PK
        let diags = check_file(&[model], &state);
        assert!(diags.iter().any(|d| code(d) == "SQLA-W104"), "{diags:?}");
    }

    #[test]
    fn lint_01_missing_primary_key_silent_with_pk_col() {
        let state = WorkspaceState::new();
        let mut model = bare_model("Tag", Some("tags"));
        model.columns.insert("id".to_string(), pk_col("id"));
        let diags = check_file(&[model], &state);
        assert!(!diags.iter().any(|d| code(d) == "SQLA-W104"), "{diags:?}");
    }

    #[test]
    fn lint_01_missing_primary_key_silent_with_pk_constraint() {
        let state = WorkspaceState::new();
        let mut model = bare_model("Tag", Some("tags"));
        model.columns.insert("name".to_string(), plain_col("name"));
        model.table_args.push(TableArg {
            kind: "PrimaryKeyConstraint".to_string(),
            columns: vec!["name".to_string()],
            column_ranges: vec![def_range()],
            full_range: def_range(),
            name: None,
            name_range: None,
            referred_columns: Vec::new(),
        });
        let diags = check_file(&[model], &state);
        assert!(!diags.iter().any(|d| code(d) == "SQLA-W104"), "{diags:?}");
    }

    // ── H106 ──────────────────────────────────────────────────────────────────

    #[test]
    fn lint_03_unnamed_constraint_fires() {
        let state = WorkspaceState::new();
        let mut model = bare_model("Post", Some("posts"));
        model.columns.insert("id".to_string(), pk_col("id"));
        model.table_args.push(TableArg {
            kind: "UniqueConstraint".to_string(),
            columns: vec!["title".to_string()],
            column_ranges: vec![def_range()],
            full_range: def_range(),
            name: None,
            name_range: None,
            referred_columns: Vec::new(),
        });
        let diags = check_file(&[model], &state);
        assert!(diags.iter().any(|d| code(d) == "SQLA-H106"), "{diags:?}");
    }

    #[test]
    fn lint_03_unnamed_constraint_silent_when_named() {
        let state = WorkspaceState::new();
        let mut model = bare_model("Post", Some("posts"));
        model.columns.insert("id".to_string(), pk_col("id"));
        model.table_args.push(TableArg {
            kind: "UniqueConstraint".to_string(),
            columns: vec!["title".to_string()],
            column_ranges: vec![def_range()],
            full_range: def_range(),
            name: Some("uq_posts_title".to_string()),
            name_range: None,
            referred_columns: Vec::new(),
        });
        let diags = check_file(&[model], &state);
        assert!(!diags.iter().any(|d| code(d) == "SQLA-H106"), "{diags:?}");
    }

    // ── H202 ──────────────────────────────────────────────────────────────────

    #[test]
    fn lint_05_optional_without_nullable_fires() {
        let state = WorkspaceState::new();
        let mut model = bare_model("User", Some("users"));
        model.columns.insert("id".to_string(), pk_col("id"));
        let mut col = plain_col("bio");
        col.mapped_type = MappedType::Optional(Box::new(MappedType::Str));
        col.args.nullable = false;
        col.args.explicit_nullable_false = true;
        model.columns.insert("bio".to_string(), col);
        let diags = check_file(&[model], &state);
        assert!(diags.iter().any(|d| code(d) == "SQLA-H202"), "{diags:?}");
    }

    // ── W203 ──────────────────────────────────────────────────────────────────

    #[test]
    fn lint_06_mutable_default_fires_for_list_literal() {
        let state = WorkspaceState::new();
        let mut model = bare_model("Post", Some("posts"));
        model.columns.insert("id".to_string(), pk_col("id"));
        let mut col = plain_col("tags_cache");
        col.args.default = Some("[]".to_string());
        model.columns.insert("tags_cache".to_string(), col);
        let diags = check_file(&[model], &state);
        assert!(diags.iter().any(|d| code(d) == "SQLA-W203"), "{diags:?}");
    }

    #[test]
    fn lint_06_mutable_default_silent_for_callable() {
        let state = WorkspaceState::new();
        let mut model = bare_model("Post", Some("posts"));
        model.columns.insert("id".to_string(), pk_col("id"));
        let mut col = plain_col("tags_cache");
        col.args.default = Some("list".to_string());
        model.columns.insert("tags_cache".to_string(), col);
        let diags = check_file(&[model], &state);
        assert!(!diags.iter().any(|d| code(d) == "SQLA-W203"), "{diags:?}");
    }

    // ── W204 ──────────────────────────────────────────────────────────────────

    #[test]
    fn lint_07_default_and_server_default_fires() {
        let state = WorkspaceState::new();
        let mut model = bare_model("Post", Some("posts"));
        model.columns.insert("id".to_string(), pk_col("id"));
        let mut col = plain_col("created_at");
        col.args.default = Some("datetime.utcnow".to_string());
        col.args.server_default = Some("func.now()".to_string());
        model.columns.insert("created_at".to_string(), col);
        let diags = check_file(&[model], &state);
        assert!(diags.iter().any(|d| code(d) == "SQLA-W204"), "{diags:?}");
    }

    // ── H205 ──────────────────────────────────────────────────────────────────

    #[test]
    fn lint_08_naive_datetime_fires_for_datetime_type() {
        let state = WorkspaceState::new();
        let mut model = bare_model("Post", Some("posts"));
        model.columns.insert("id".to_string(), pk_col("id"));
        let mut col = plain_col("created_at");
        col.mapped_type = MappedType::DateTime;
        model.columns.insert("created_at".to_string(), col);
        let diags = check_file(&[model], &state);
        assert!(diags.iter().any(|d| code(d) == "SQLA-H205"), "{diags:?}");
    }

    #[test]
    fn lint_08_naive_datetime_fires_for_sql_datetime_without_tz() {
        let state = WorkspaceState::new();
        let mut model = bare_model("Post", Some("posts"));
        model.columns.insert("id".to_string(), pk_col("id"));
        let mut col = plain_col("created_at");
        col.mapped_type = MappedType::SqlType {
            name: "DateTime".to_string(),
            args: vec![],
        };
        model.columns.insert("created_at".to_string(), col);
        let diags = check_file(&[model], &state);
        assert!(diags.iter().any(|d| code(d) == "SQLA-H205"), "{diags:?}");
    }

    #[test]
    fn lint_08_naive_datetime_silent_with_timezone_arg() {
        let state = WorkspaceState::new();
        let mut model = bare_model("Post", Some("posts"));
        model.columns.insert("id".to_string(), pk_col("id"));
        let mut col = plain_col("created_at");
        col.mapped_type = MappedType::SqlType {
            name: "DateTime".to_string(),
            args: vec!["timezone=True".to_string()],
        };
        model.columns.insert("created_at".to_string(), col);
        let diags = check_file(&[model], &state);
        assert!(!diags.iter().any(|d| code(d) == "SQLA-H205"), "{diags:?}");
    }

    // ── W304 ──────────────────────────────────────────────────────────────────

    #[test]
    fn lint_11_ambiguous_foreign_keys_fires_for_two_fks() {
        let state = WorkspaceState::new();
        let u = uri("file:///user.py");
        let mut user = bare_model("User", Some("users"));
        user.columns.insert("id".to_string(), pk_col("id"));
        state.update_file(&u, vec![user]);

        let mut post = bare_model("Post", Some("posts"));
        post.columns.insert("id".to_string(), pk_col("id"));
        // Two FKs to users
        for col_name in ["author_id", "editor_id"] {
            let mut col = plain_col(col_name);
            col.foreign_key = Some(ForeignKeyRef {
                table: "users".to_string(),
                column: "id".to_string(),
                raw_text: "users.id".to_string(),
                range: def_range(),
                halves: None,
                attribute: false,
            });
            post.columns.insert(col_name.to_string(), col);
        }
        post.relationships
            .insert("author".to_string(), rel("author", "User", false));

        let diags = check_file(&[post], &state);
        assert!(diags.iter().any(|d| code(d) == "SQLA-W304"), "{diags:?}");
    }

    #[test]
    fn lint_11_ambiguous_foreign_keys_silent_with_foreign_keys_arg() {
        let state = WorkspaceState::new();
        let u = uri("file:///user.py");
        let mut user = bare_model("User", Some("users"));
        user.columns.insert("id".to_string(), pk_col("id"));
        state.update_file(&u, vec![user]);

        let mut post = bare_model("Post", Some("posts"));
        post.columns.insert("id".to_string(), pk_col("id"));
        for col_name in ["author_id", "editor_id"] {
            let mut col = plain_col(col_name);
            col.foreign_key = Some(ForeignKeyRef {
                table: "users".to_string(),
                column: "id".to_string(),
                raw_text: "users.id".to_string(),
                range: def_range(),
                halves: None,
                attribute: false,
            });
            post.columns.insert(col_name.to_string(), col);
        }
        let mut r = rel("author", "User", false);
        r.has_foreign_keys = true; // disambiguated
        post.relationships.insert("author".to_string(), r);

        let diags = check_file(&[post], &state);
        assert!(!diags.iter().any(|d| code(d) == "SQLA-W304"), "{diags:?}");
    }

    // ── W411 ──────────────────────────────────────────────────────────────────

    #[test]
    fn lint_13_missing_remote_side_fires_for_self_referential() {
        let state = WorkspaceState::new();
        let mut model = bare_model("Comment", Some("comments"));
        model.columns.insert("id".to_string(), pk_col("id"));
        model
            .relationships
            .insert("parent".to_string(), rel("parent", "Comment", false));
        let diags = check_file(&[model], &state);
        assert!(diags.iter().any(|d| code(d) == "SQLA-W411"), "{diags:?}");
    }

    #[test]
    fn lint_13_missing_remote_side_silent_with_remote_side() {
        let state = WorkspaceState::new();
        let mut model = bare_model("Comment", Some("comments"));
        model.columns.insert("id".to_string(), pk_col("id"));
        let mut r = rel("parent", "Comment", false);
        r.remote_side = true;
        model.relationships.insert("parent".to_string(), r);
        let diags = check_file(&[model], &state);
        assert!(!diags.iter().any(|d| code(d) == "SQLA-W411"), "{diags:?}");
    }

    // ── H414 / H415 ───────────────────────────────────────────────────────────

    #[test]
    fn lint_16_lazy_select_scalar_fires() {
        let state = WorkspaceState::new();
        let mut model = bare_model("Post", Some("posts"));
        model.columns.insert("id".to_string(), pk_col("id"));
        model
            .relationships
            .insert("author".to_string(), rel("author", "User", false));
        let diags = check_file(&[model], &state);
        assert!(diags.iter().any(|d| code(d) == "SQLA-H414"), "{diags:?}");
    }

    #[test]
    fn lint_16_lazy_select_scalar_silent_when_lazy_set() {
        let state = WorkspaceState::new();
        let mut model = bare_model("Post", Some("posts"));
        model.columns.insert("id".to_string(), pk_col("id"));
        let mut r = rel("author", "User", false);
        r.lazy = Some("joined".to_string());
        model.relationships.insert("author".to_string(), r);
        let diags = check_file(&[model], &state);
        assert!(!diags.iter().any(|d| code(d) == "SQLA-H414"), "{diags:?}");
    }

    #[test]
    fn lint_17_lazy_joined_collection_fires() {
        let state = WorkspaceState::new();
        let mut model = bare_model("User", Some("users"));
        model.columns.insert("id".to_string(), pk_col("id"));
        let mut r = rel("posts", "Post", true);
        r.lazy = Some("joined".to_string());
        model.relationships.insert("posts".to_string(), r);
        let diags = check_file(&[model], &state);
        assert!(diags.iter().any(|d| code(d) == "SQLA-H415"), "{diags:?}");
    }

    // ── W501 ──────────────────────────────────────────────────────────────────

    #[test]
    fn lint_19_legacy_backref_fires() {
        let state = WorkspaceState::new();
        let mut model = bare_model("User", Some("users"));
        model.columns.insert("id".to_string(), pk_col("id"));
        let mut r = rel("posts", "Post", true);
        r.backref = Some("author".to_string());
        model.relationships.insert("posts".to_string(), r);
        let diags = check_file(&[model], &state);
        assert!(diags.iter().any(|d| code(d) == "SQLA-W501"), "{diags:?}");
    }

    #[test]
    fn lint_19_legacy_backref_carries_deprecated_tag() {
        let state = WorkspaceState::new();
        let mut model = bare_model("User", Some("users"));
        model.columns.insert("id".to_string(), pk_col("id"));
        let mut r = rel("posts", "Post", true);
        r.backref = Some("author".to_string());
        model.relationships.insert("posts".to_string(), r);
        let diags = check_file(&[model], &state);
        let d = diags.iter().find(|d| code(d) == "SQLA-W501").unwrap();
        assert!(
            d.tags
                .as_ref()
                .is_some_and(|t| t.contains(&DiagnosticTag::DEPRECATED)),
            "SQLA-W501 must carry the Deprecated tag"
        );
    }

    // ── clean-blog baseline ───────────────────────────────────────────────────

    #[test]
    fn lint_clean_blog_zero_f02_findings() {
        use crate::parsing::extractor::extract_classes;
        use std::fs;

        let fixtures = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/e2e/fixtures/clean_blog");

        let state = WorkspaceState::new();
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
            let uri: tower_lsp_server::ls_types::Uri =
                format!("file://{}", path.display()).parse().unwrap();
            state.update_file(&uri, models);
            all_uris.push(uri);
        }

        for uri in &all_uris {
            if let Some(models) = state.file_models.get(uri) {
                let diags: Vec<_> = check_file(&models, &state)
                    .into_iter()
                    .filter(|d| crate::codes::is_default_on(code(d)))
                    .collect();
                assert!(
                    diags.is_empty(),
                    "clean_blog/{:?}: unexpected F02 findings: {diags:?}",
                    uri
                );
            }
        }
    }

    // ── Rules added with the rule-core pass ───────────────────────────────────

    fn check_file(models: &[Model], state: &WorkspaceState) -> Vec<Diagnostic> {
        run(models, state, None)
    }

    fn run(models: &[Model], state: &WorkspaceState, dialect: Option<&str>) -> Vec<Diagnostic> {
        super::check_file(&uri("file:///t.py"), models, state, dialect)
    }

    fn has(diags: &[Diagnostic], c: &str) -> bool {
        diags.iter().any(|d| code(d) == c)
    }

    fn fk_col(name: &str, table: &str) -> Column {
        let mut c = plain_col(name);
        c.mapped_type = MappedType::Int;
        c.foreign_key = Some(ForeignKeyRef {
            table: table.to_string(),
            column: "id".to_string(),
            raw_text: format!("{table}.id"),
            range: def_range(),
            halves: None,
            attribute: false,
        });
        c
    }

    fn model_with_pk(name: &str, table: &str) -> Model {
        let mut m = bare_model(name, Some(table));
        m.columns.insert("id".to_string(), pk_col("id"));
        m
    }

    fn sql_type(name: &str, args: &[&str]) -> Option<MappedType> {
        Some(MappedType::SqlType {
            name: name.to_string(),
            args: args.iter().map(|a| a.to_string()).collect(),
        })
    }

    fn method(name: &str, decorators: &[&str]) -> crate::model::types::DecoratedMethod {
        crate::model::types::DecoratedMethod {
            name: name.to_string(),
            decorators: decorators.iter().map(|d| d.to_string()).collect(),
            name_range: def_range(),
            full_range: def_range(),
        }
    }

    fn base_fact(name: &str, convention: bool) -> crate::model::types::DeclarativeBaseFact {
        crate::model::types::DeclarativeBaseFact {
            name: name.to_string(),
            legacy_call: false,
            naming_convention: convention,
            has_repr: false,
            range: def_range(),
        }
    }

    fn unnamed_unique() -> TableArg {
        TableArg {
            kind: "UniqueConstraint".to_string(),
            columns: vec!["title".to_string()],
            column_ranges: vec![def_range()],
            full_range: def_range(),
            name: None,
            name_range: None,
            referred_columns: Vec::new(),
        }
    }

    #[test]
    fn self_ref_silent_with_primaryjoin_fires_without() {
        let state = WorkspaceState::new();
        let mut m = model_with_pk("Team", "teams");
        m.relationships
            .insert("parent".into(), rel("parent", "Team", false));
        assert!(has(&run(&[m.clone()], &state, None), "SQLA-W411"));
        m.relationships.get_mut("parent").unwrap().primaryjoin =
            Some("Team.parent_id == remote(Team.id)".into());
        assert!(!has(&run(&[m], &state, None), "SQLA-W411"));
    }

    #[test]
    fn ambiguous_fk_silent_with_primaryjoin() {
        let state = WorkspaceState::new();
        state.update_file(&uri("file:///u.py"), vec![model_with_pk("User", "users")]);
        let mut m = model_with_pk("Msg", "msgs");
        m.columns.insert("a".into(), fk_col("a", "users"));
        m.columns.insert("b".into(), fk_col("b", "users"));
        m.relationships
            .insert("sender".into(), rel("sender", "User", false));
        assert!(has(&run(&[m.clone()], &state, None), "SQLA-W304"));
        m.relationships.get_mut("sender").unwrap().primaryjoin = Some("Msg.a == User.id".into());
        assert!(!has(&run(&[m], &state, None), "SQLA-W304"));
    }

    #[test]
    fn naive_datetime_respects_sql_type_timezone() {
        let state = WorkspaceState::new();
        let mut aware = plain_col("created_at");
        aware.mapped_type = MappedType::DateTime;
        aware.sql_type = sql_type("DateTime", &["timezone=True"]);
        let mut m = model_with_pk("Audit", "audit");
        m.columns.insert("created_at".into(), aware);
        assert!(!has(&run(&[m], &state, None), "SQLA-H205"));

        let mut legacy = plain_col("created_at");
        legacy.mapped_type = MappedType::Unknown("DateTime".into());
        legacy.sql_type = sql_type("DateTime", &[]);
        let mut m = model_with_pk("Audit", "audit");
        m.columns.insert("created_at".into(), legacy);
        assert!(has(&run(&[m], &state, None), "SQLA-H205"));

        let mut legacy_aware = plain_col("created_at");
        legacy_aware.sql_type = sql_type("sa.DateTime", &["timezone=True"]);
        let mut m = model_with_pk("Audit", "audit");
        m.columns.insert("created_at".into(), legacy_aware);
        assert!(!has(&run(&[m], &state, None), "SQLA-H205"));
    }

    #[test]
    fn unnamed_constraint_silent_when_base_has_convention() {
        let state = WorkspaceState::new();
        state.update_facts(
            &uri("file:///base.py"),
            crate::model::types::FileFacts {
                declarative_bases: vec![base_fact("Base", true)],
                ..Default::default()
            },
        );
        let mut m = model_with_pk("Post", "posts");
        m.declarative_root = Some("Base".into());
        m.table_args.push(unnamed_unique());
        assert!(!has(&run(&[m.clone()], &state, None), "SQLA-H106"));
        m.declarative_root = Some("Other".into());
        assert!(has(&run(&[m], &state, None), "SQLA-H106"));
    }

    #[test]
    fn mutable_default_suggests_matching_callable() {
        let state = WorkspaceState::new();
        for (lit, want) in [
            ("{}", "default=dict"),
            ("{1, 2}", "default=set"),
            ("[]", "default=list"),
        ] {
            let mut m = model_with_pk("Post", "posts");
            let mut col = plain_col("c");
            col.args.default = Some(lit.to_string());
            m.columns.insert("c".into(), col);
            let diags = run(&[m], &state, None);
            let d = diags.iter().find(|d| code(d) == "SQLA-W203").unwrap();
            assert!(d.message.contains(want), "{lit}: {}", d.message);
        }
    }

    #[test]
    fn no_naming_convention_once_per_base_without_convention() {
        let state = WorkspaceState::new();
        let u = uri("file:///t.py");
        state.update_facts(
            &u,
            crate::model::types::FileFacts {
                declarative_bases: vec![base_fact("Base", false), base_fact("Other", true)],
                ..Default::default()
            },
        );
        let diags = run(&[], &state, None);
        let h107: Vec<_> = diags.iter().filter(|d| code(d) == "SQLA-H107").collect();
        assert_eq!(h107.len(), 1, "{diags:?}");
    }

    #[test]
    fn unbounded_string_needs_length_requiring_dialect() {
        let state = WorkspaceState::new();
        let mk = |args: &[&str]| {
            let mut col = plain_col("title");
            col.sql_type = sql_type("String", args);
            let mut m = model_with_pk("Post", "posts");
            m.columns.insert("title".into(), col);
            m
        };
        assert!(!has(&run(&[mk(&[])], &state, None), "SQLA-H206"));
        assert!(!has(
            &run(&[mk(&[])], &state, Some("postgresql")),
            "SQLA-H206"
        ));
        assert!(has(&run(&[mk(&[])], &state, Some("mysql")), "SQLA-H206"));
        assert!(has(
            &run(&[mk(&[])], &state, Some("MySQL+pymysql")),
            "SQLA-H206"
        ));
        assert!(!has(
            &run(&[mk(&["255"])], &state, Some("mysql")),
            "SQLA-H206"
        ));
    }

    #[test]
    fn missing_column_comment_fires_only_without_comment() {
        let state = WorkspaceState::new();
        let mut m = model_with_pk("Post", "posts");
        let mut commented = plain_col("a");
        commented.comment = Some("doc".into());
        m.columns.insert("a".into(), commented);
        let diags = run(&[m.clone()], &state, None);
        let i207: Vec<_> = diags.iter().filter(|d| code(d) == "SQLA-I207").collect();
        assert_eq!(i207.len(), 1, "{diags:?}"); // only `id`
        assert!(i207[0].message.contains("`id`"));
        let mut inherited = plain_col("inh");
        inherited.origin = Some(uri("file:///base.py"));
        m.inherited.columns.insert("inh".into(), inherited);
        let diags = run(&[m], &state, None);
        assert!(!diags.iter().any(|d| d.message.contains("`inh`")));
    }

    #[test]
    fn composite_fk_without_foreign_keys() {
        let state = WorkspaceState::new();
        state.update_file(
            &uri("file:///p.py"),
            vec![model_with_pk("Parent", "parent")],
        );
        let mut m = model_with_pk("Child", "child");
        m.table_args.push(TableArg {
            kind: "ForeignKeyConstraint".into(),
            columns: vec!["a_id".into(), "b_id".into()],
            column_ranges: vec![def_range(), def_range()],
            full_range: def_range(),
            name: Some("fk".into()),
            name_range: None,
            referred_columns: ["a", "b"]
                .map(|c| ForeignKeyRef {
                    table: "parent".into(),
                    column: c.into(),
                    raw_text: format!("parent.{c}"),
                    range: def_range(),
                    halves: None,
                    attribute: false,
                })
                .into(),
        });
        m.relationships
            .insert("parent".into(), rel("parent", "Parent", false));
        assert!(has(&run(&[m.clone()], &state, None), "SQLA-W305"));
        m.relationships.get_mut("parent").unwrap().has_foreign_keys = true;
        assert!(!has(&run(&[m.clone()], &state, None), "SQLA-W305"));
        let r = m.relationships.get_mut("parent").unwrap();
        r.has_foreign_keys = false;
        r.target_model = "Other".into();
        assert!(!has(&run(&[m], &state, None), "SQLA-W305"));
    }

    #[test]
    fn secondary_with_data_columns() {
        use crate::model::types::{CoreTable, CoreTableColumn, FileFacts};
        let state = WorkspaceState::new();
        let fk = |t: &str| CoreTableColumn {
            name: format!("{t}_id"),
            foreign_key: Some(ForeignKeyRef {
                table: t.into(),
                column: "id".into(),
                raw_text: format!("{t}.id"),
                range: def_range(),
                halves: None,
                attribute: false,
            }),
            range: def_range(),
        };
        let data = CoreTableColumn {
            name: "created_at".into(),
            foreign_key: None,
            range: def_range(),
        };
        state.update_facts(
            &uri("file:///t.py"),
            FileFacts {
                core_tables: vec![
                    CoreTable {
                        name: "post_tags".into(),
                        columns: vec![fk("posts"), fk("tags"), data],
                        ..Default::default()
                    },
                    CoreTable {
                        name: "plain_tags".into(),
                        columns: vec![fk("posts"), fk("tags")],
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
        );
        let mut m = model_with_pk("Post", "posts");
        let mut r = rel("tags", "Tag", true);
        r.secondary = Some("post_tags".into());
        m.relationships.insert("tags".into(), r);
        assert!(has(&run(&[m.clone()], &state, None), "SQLA-H412"));
        m.relationships.get_mut("tags").unwrap().secondary = Some("\"plain_tags\"".into());
        assert!(!has(&run(&[m], &state, None), "SQLA-H412"));
    }

    #[test]
    fn viewonly_write_needs_a_write_site() {
        use crate::model::types::FileFacts;
        let state = WorkspaceState::new();
        let mut m = model_with_pk("User", "users");
        let mut r = rel("all_posts", "Post", true);
        r.viewonly = Some(true);
        m.relationships.insert("all_posts".into(), r);
        assert!(!has(&run(&[m.clone()], &state, None), "SQLA-H416"));
        let app = uri("file:///app.py");
        state.update_facts(
            &app,
            FileFacts {
                attribute_writes: vec![("all_posts".into(), def_range())],
                ..Default::default()
            },
        );
        // A write from a file that never names `User` is someone else's attribute.
        state
            .file_sources
            .insert(app.clone(), "self.all_posts = []\n".into());
        assert!(!has(&run(&[m.clone()], &state, None), "SQLA-H416"));
        state.file_sources.insert(
            app,
            "from models import User\nUser().all_posts.append(p)\n".into(),
        );
        assert!(has(&run(&[m.clone()], &state, None), "SQLA-H416"));
        m.relationships.get_mut("all_posts").unwrap().viewonly = None;
        assert!(!has(&run(&[m], &state, None), "SQLA-H416"));
    }

    #[test]
    fn hybrid_without_expression() {
        let state = WorkspaceState::new();
        let mut m = model_with_pk("User", "users");
        m.methods.push(method("full_name", &["hybrid_property"]));
        let diags = run(&[m.clone()], &state, None);
        assert!(has(&diags, "SQLA-H601"), "{diags:?}");
        m.methods
            .push(method("full_name", &["full_name.expression"]));
        assert!(!has(&run(&[m.clone()], &state, None), "SQLA-H601"));
        m.methods.pop();
        m.methods
            .push(method("other", &["full_name.inplace.expression"]));
        assert!(!has(&run(&[m], &state, None), "SQLA-H601"));
    }

    #[test]
    fn association_proxy_misconfigured() {
        use crate::model::types::AssociationProxy;
        let state = WorkspaceState::new();
        let mut tag = model_with_pk("Tag", "tags");
        tag.columns.insert("name".into(), plain_col("name"));
        state.update_file(&uri("file:///tag.py"), vec![tag]);
        let proxy = |rel: &str, attr: &str| AssociationProxy {
            name: "tag_names".into(),
            relationship: rel.into(),
            attribute: attr.into(),
            name_range: def_range(),
            full_range: def_range(),
        };
        let mut post = model_with_pk("Post", "posts");
        post.relationships
            .insert("tags".into(), rel("tags", "Tag", true));
        post.association_proxies.push(proxy("tags", "naem"));
        assert!(has(&run(&[post.clone()], &state, None), "SQLA-H602"));
        post.association_proxies = vec![proxy("tags", "name")];
        assert!(!has(&run(&[post.clone()], &state, None), "SQLA-H602"));
        post.association_proxies = vec![proxy("missing", "name")];
        assert!(has(&run(&[post.clone()], &state, None), "SQLA-H602"));
        // unresolvable target model: silent
        post.association_proxies = vec![proxy("tags", "naem")];
        post.relationships.get_mut("tags").unwrap().target_model = "Unknown".into();
        assert!(!has(&run(&[post], &state, None), "SQLA-H602"));
    }

    #[test]
    fn validates_without_include_removes() {
        let state = WorkspaceState::new();
        let mut post = model_with_pk("Post", "posts");
        post.relationships
            .insert("tags".into(), rel("tags", "Tag", true));
        post.relationships
            .insert("author".into(), rel("author", "User", false));
        post.methods.push(method("check", &["validates(\"tags\")"]));
        assert!(has(&run(&[post.clone()], &state, None), "SQLA-H603"));

        post.methods = vec![method(
            "check",
            &["validates('tags', include_removes=True)"],
        )];
        assert!(!has(&run(&[post.clone()], &state, None), "SQLA-H603"));

        // scalar attribute: silent
        post.methods = vec![method("check", &["validates(\"author\")"])];
        assert!(!has(&run(&[post.clone()], &state, None), "SQLA-H603"));

        // multiple names, one a collection
        post.methods = vec![method("check", &["validates(\"author\", \"tags\")"])];
        let diags = run(&[post], &state, None);
        let h603: Vec<_> = diags.iter().filter(|d| code(d) == "SQLA-H603").collect();
        assert_eq!(h603.len(), 1);
        assert!(h603[0].message.contains("`tags`"));
    }

    #[test]
    fn lint_09_length_keyword_counts_as_a_length() {
        let state = WorkspaceState::new();
        let mk = |args: &[&str]| {
            let mut m = model_with_pk("Post", "posts");
            let mut c = plain_col("title");
            c.sql_type = sql_type("String", args);
            m.columns.insert("title".to_string(), c);
            m
        };
        let fires = |args: &[&str]| has(&run(&[mk(args)], &state, Some("mysql")), "SQLA-H206");
        assert!(!fires(&["length=255"]));
        assert!(!fires(&["255"]));
        assert!(fires(&["collation=\"utf8\""]));
        assert!(fires(&[]));
    }

    #[test]
    fn lint_11_counts_fks_in_both_directions_and_strips_schema() {
        let state = WorkspaceState::new();
        let mut post = model_with_pk("Post", "posts");
        for n in ["author_id", "editor_id"] {
            post.columns
                .insert(n.to_string(), fk_col(n, "public.users"));
        }
        state.update_file(&uri("file:///post.py"), vec![post]);

        // Collection side: User.posts, the FKs live on Post.
        let mut user = model_with_pk("User", "users");
        let mut r = rel("posts", "Post", true);
        r.name_range = Range {
            start_line: 4,
            start_col: 4,
            end_line: 4,
            end_col: 9,
        };
        user.relationships.insert("posts".to_string(), r);
        let diags = run(&[user.clone()], &state, None);
        let w304: Vec<&Diagnostic> = diags.iter().filter(|d| code(d) == "SQLA-W304").collect();
        assert_eq!(w304.len(), 1, "{diags:?}");
        assert_eq!(w304[0].range.start.line, 4);
        assert_eq!(w304[0].range.start.character, 4);
        assert_eq!(w304[0].range.end.character, 9);
        assert!(w304[0].message.contains("has 2 FKs"), "{}", w304[0].message);

        // Explicit foreign_keys= still silences it.
        if let Some(r) = user.relationships.get_mut("posts") {
            r.has_foreign_keys = true;
        }
        assert!(!has(&run(&[user], &state, None), "SQLA-W304"));
    }

    #[test]
    fn lint_15_w413_and_w404_never_double_report() {
        let state = WorkspaceState::new();
        let mut user = model_with_pk("User", "users");
        let mut posts = rel("posts", "Post", true);
        posts.secondary = Some("user_posts".to_string());
        user.relationships.insert("posts".to_string(), posts);
        state.update_file(&uri("file:///user.py"), vec![user]);

        let mk = |uselist: Option<bool>| {
            let mut post = model_with_pk("Post", "posts");
            let mut r = rel("authors", "User", false);
            r.back_populates = Some("posts".to_string());
            r.uselist = uselist;
            post.relationships.insert("authors".to_string(), r);
            post
        };
        // No explicit uselist: W413 owns the contradiction.
        let diags = run(&[mk(None)], &state, None);
        let w413: Vec<&Diagnostic> = diags.iter().filter(|d| code(d) == "SQLA-W413").collect();
        assert_eq!(w413.len(), 1, "{diags:?}");
        assert_eq!(w413[0].range.end.character, 10);
        // Explicit uselist=: F01's W404 owns it, so W413 stays silent.
        assert!(!has(&run(&[mk(Some(false))], &state, None), "SQLA-W413"));
    }
}
