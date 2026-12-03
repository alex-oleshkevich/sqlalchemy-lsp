/// F02 — Modernization lints (SQLA-5xx): W502, I503, W504, I505, I506.
///
/// Reads the per-file facts and models gathered in Pass 1; the rules are file-local
/// except for the `__repr__` check, which follows base classes across files.
use std::collections::HashSet;

use tower_lsp_server::ls_types::{
    Diagnostic, DiagnosticSeverity, DiagnosticTag, NumberOrString, Position, Range, Uri,
};

use crate::{
    model::types::{Model, Range as SqlRange},
    state::WorkspaceState,
};

// ── Helpers ───────────────────────────────────────────────────────────────────

fn to_lsp(r: SqlRange) -> Range {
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
    r: SqlRange,
    deprecated: bool,
) -> Diagnostic {
    Diagnostic {
        range: to_lsp(r),
        severity: Some(severity),
        code: Some(NumberOrString::String(code.to_string())),
        source: Some("sqlalchemy-lsp".to_string()),
        message: msg,
        tags: deprecated.then(|| vec![DiagnosticTag::DEPRECATED]),
        ..Default::default()
    }
}

/// Whether `model` defines `__repr__` itself, inherits one from a `MappedAsDataclass` base,
/// or inherits one from a model (same file or elsewhere in the workspace) that does.
fn defines_repr(
    model: &Model,
    same_file: &[Model],
    state: &WorkspaceState,
    seen: &mut HashSet<String>,
) -> bool {
    if model.has_repr {
        return true;
    }
    model.bases.iter().any(|base| {
        if base.ends_with("MappedAsDataclass") {
            return true;
        }
        let short = base.rsplit('.').next().unwrap_or(base.as_str());
        if !seen.insert(short.to_string()) {
            return false;
        }
        if let Some(local) = same_file.iter().find(|m| m.name == short) {
            return defines_repr(local, same_file, state, seen);
        }
        // Clone the base out so no DashMap guard is held across the recursion.
        let found: Option<Model> = state.model_index.get(short).and_then(|loc| {
            state
                .file_models
                .get(&loc.uri)
                .and_then(|ms| ms.iter().find(|m| m.name == short).cloned())
        });
        if let Some(m) = found {
            return defines_repr(&m, same_file, state, seen);
        }
        // Not a model: a mixin or declarative base (any file) that defines `__repr__` itself.
        state
            .file_mixins
            .iter()
            .any(|e| e.value().iter().any(|mx| mx.name == short && mx.has_repr))
            || state.file_facts.iter().any(|e| {
                e.value()
                    .declarative_bases
                    .iter()
                    .any(|b| b.name == short && b.has_repr)
            })
    })
}

// ── Entry point ───────────────────────────────────────────────────────────────

/// Run the F02 modernization lints (W502, I503, W504, I505, I506) on one file.
pub fn check_file(uri: &Uri, state: &WorkspaceState) -> Vec<Diagnostic> {
    // Clone out of the DashMaps so no shard guard is held while `defines_repr` re-locks them.
    let models: Vec<Model> = state
        .file_models
        .get(uri)
        .map(|m| m.clone())
        .unwrap_or_default();
    let facts = state
        .file_facts
        .get(uri)
        .map(|f| f.clone())
        .unwrap_or_default();

    let mut out: Vec<Diagnostic> = Vec::new();

    // W502 — `Base = declarative_base()`.
    for base in facts.declarative_bases.iter().filter(|b| b.legacy_call) {
        out.push(diag(
            "SQLA-W502",
            DiagnosticSeverity::WARNING,
            "`declarative_base()` is legacy; subclass DeclarativeBase instead".to_string(),
            base.range,
            true,
        ));
    }

    // I503 — legacy `session.query(...)` / `Model.query`.
    for range in &facts.query_api_uses {
        out.push(diag(
            "SQLA-I503",
            DiagnosticSeverity::INFORMATION,
            "`session.query(...)` is the legacy API; prefer select(...) with session.execute()"
                .to_string(),
            *range,
            true,
        ));
    }

    // W504 — own columns without a `Mapped[...]` annotation. Only class attributes qualify:
    // a `__table__ = Table(..., Column("id", ...))` column has no attribute to annotate, and
    // it is told apart by its name (a string inside the call) not starting its statement.
    for model in &models {
        for col in model.columns.values().filter(|c| {
            !c.annotated
                && (c.name_range.start_line, c.name_range.start_col)
                    == (c.full_range.start_line, c.full_range.start_col)
        }) {
            out.push(diag(
                "SQLA-W504",
                DiagnosticSeverity::WARNING,
                format!(
                    "column `{}` has no Mapped[...] annotation; the type checker can't see its type",
                    col.name
                ),
                col.name_range,
                false,
            ));
        }
    }

    // I505 — `import sqlalchemy as <alias>` with a non-conventional alias.
    for (alias, range) in &facts.sqlalchemy_aliases {
        out.push(diag(
            "SQLA-I505",
            DiagnosticSeverity::INFORMATION,
            format!("`import sqlalchemy as {alias}`; the convention is `as sa`"),
            *range,
            false,
        ));
    }

    // I506 — model with no `__repr__`, own or inherited.
    for model in &models {
        let mut seen = HashSet::new();
        if !defines_repr(model, &models, state, &mut seen) {
            out.push(diag(
                "SQLA-I506",
                DiagnosticSeverity::INFORMATION,
                format!(
                    "model `{}` has no __repr__; add one for readable logs and debugging",
                    model.name
                ),
                model.name_range,
                false,
            ));
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use tower_lsp_server::ls_types::{DiagnosticTag, NumberOrString, Uri};

    use super::*;
    use crate::model::types::{Column, ColumnArgs, DeclarativeBaseFact, FileFacts, MappedType};
    use crate::state::WorkspaceState;

    fn r0() -> SqlRange {
        SqlRange {
            start_line: 0,
            start_col: 0,
            end_line: 0,
            end_col: 10,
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

    fn model(name: &str, has_repr: bool, bases: &[&str]) -> Model {
        Model {
            name: name.to_string(),
            table_name: Some(name.to_lowercase()),
            bases: bases.iter().map(|b| b.to_string()).collect(),
            inherited: Default::default(),
            columns: HashMap::new(),
            relationships: HashMap::new(),
            table_args: vec![],
            duplicate_columns: vec![],
            docstring: None,
            name_range: r0(),
            full_range: r0(),
            schema: None,
            declarative_root: None,
            has_repr,
            methods: Vec::new(),
            association_proxies: Vec::new(),
        }
    }

    fn col(name: &str, annotated: bool) -> Column {
        Column {
            table_key: None,
            name: name.to_string(),
            key: None,
            mapped_type: MappedType::Str,
            args: ColumnArgs::default(),
            foreign_key: None,
            doc: None,
            name_range: r0(),
            full_range: r0(),
            sql_type: None,
            comment: None,
            annotated,
            origin: None,
        }
    }

    fn with_col(mut m: Model, c: Column) -> Model {
        m.columns.insert(c.name.clone(), c);
        m
    }

    fn with_facts(state: &WorkspaceState, u: &Uri, facts: FileFacts) {
        state.update_facts(u, facts);
    }

    fn only_code(diags: &[Diagnostic], code_str: &str) -> Vec<Diagnostic> {
        diags
            .iter()
            .filter(|d| code(d) == code_str)
            .cloned()
            .collect()
    }

    // ── W502 ──────────────────────────────────────────────────────────────────

    #[test]
    fn w502_legacy_declarative_base_is_deprecated_warning() {
        let state = WorkspaceState::new();
        let u = uri("file:///base.py");
        with_facts(
            &state,
            &u,
            FileFacts {
                declarative_bases: vec![DeclarativeBaseFact {
                    name: "Base".into(),
                    legacy_call: true,
                    naming_convention: false,
                    has_repr: false,
                    range: r0(),
                }],
                ..FileFacts::default()
            },
        );
        let hits = only_code(&check_file(&u, &state), "SQLA-W502");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].severity, Some(DiagnosticSeverity::WARNING));
        assert_eq!(hits[0].tags, Some(vec![DiagnosticTag::DEPRECATED]));
    }

    #[test]
    fn w502_class_based_base_is_silent() {
        let state = WorkspaceState::new();
        let u = uri("file:///base.py");
        with_facts(
            &state,
            &u,
            FileFacts {
                declarative_bases: vec![DeclarativeBaseFact {
                    name: "Base".into(),
                    legacy_call: false,
                    naming_convention: false,
                    has_repr: false,
                    range: r0(),
                }],
                ..FileFacts::default()
            },
        );
        assert!(only_code(&check_file(&u, &state), "SQLA-W502").is_empty());
    }

    // ── I503 ──────────────────────────────────────────────────────────────────

    #[test]
    fn i503_query_api_use_is_deprecated_info() {
        let state = WorkspaceState::new();
        let u = uri("file:///repo.py");
        with_facts(
            &state,
            &u,
            FileFacts {
                query_api_uses: vec![r0()],
                ..FileFacts::default()
            },
        );
        let hits = only_code(&check_file(&u, &state), "SQLA-I503");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].severity, Some(DiagnosticSeverity::INFORMATION));
        assert_eq!(hits[0].tags, Some(vec![DiagnosticTag::DEPRECATED]));
    }

    #[test]
    fn i503_select_only_file_is_silent() {
        let state = WorkspaceState::new();
        let u = uri("file:///repo.py");
        with_facts(&state, &u, FileFacts::default());
        assert!(only_code(&check_file(&u, &state), "SQLA-I503").is_empty());
    }

    // ── W504 ──────────────────────────────────────────────────────────────────

    #[test]
    fn w504_unannotated_column_warns_with_name() {
        let state = WorkspaceState::new();
        let u = uri("file:///user.py");
        let m = with_col(model("User", true, &[]), col("name", false));
        state.update_file(&u, vec![m]);
        let hits = only_code(&check_file(&u, &state), "SQLA-W504");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].severity, Some(DiagnosticSeverity::WARNING));
        assert!(hits[0].message.contains("`name`"));
        assert!(hits[0].tags.is_none());
    }

    #[test]
    fn w504_annotated_column_is_silent() {
        let state = WorkspaceState::new();
        let u = uri("file:///user.py");
        let m = with_col(model("User", true, &[]), col("name", true));
        state.update_file(&u, vec![m]);
        assert!(only_code(&check_file(&u, &state), "SQLA-W504").is_empty());
    }

    // ── I505 ──────────────────────────────────────────────────────────────────

    #[test]
    fn i505_non_sa_alias_is_info_with_alias_in_message() {
        let state = WorkspaceState::new();
        let u = uri("file:///tag.py");
        with_facts(
            &state,
            &u,
            FileFacts {
                sqlalchemy_aliases: vec![("sql".into(), r0())],
                ..FileFacts::default()
            },
        );
        let hits = only_code(&check_file(&u, &state), "SQLA-I505");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].severity, Some(DiagnosticSeverity::INFORMATION));
        assert_eq!(
            hits[0].message,
            "`import sqlalchemy as sql`; the convention is `as sa`"
        );
    }

    #[test]
    fn i505_no_alias_fact_is_silent() {
        let state = WorkspaceState::new();
        let u = uri("file:///tag.py");
        with_facts(&state, &u, FileFacts::default());
        assert!(only_code(&check_file(&u, &state), "SQLA-I505").is_empty());
    }

    // ── I506 ──────────────────────────────────────────────────────────────────

    #[test]
    fn i506_model_without_repr_is_info() {
        let state = WorkspaceState::new();
        let u = uri("file:///user.py");
        state.update_file(&u, vec![model("User", false, &["Base"])]);
        let hits = only_code(&check_file(&u, &state), "SQLA-I506");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].severity, Some(DiagnosticSeverity::INFORMATION));
    }

    #[test]
    fn i506_own_repr_is_silent() {
        let state = WorkspaceState::new();
        let u = uri("file:///user.py");
        state.update_file(&u, vec![model("User", true, &["Base"])]);
        assert!(only_code(&check_file(&u, &state), "SQLA-I506").is_empty());
    }

    #[test]
    fn i506_mapped_as_dataclass_base_is_silent() {
        let state = WorkspaceState::new();
        let u = uri("file:///user.py");
        state.update_file(&u, vec![model("User", false, &["orm.MappedAsDataclass"])]);
        assert!(only_code(&check_file(&u, &state), "SQLA-I506").is_empty());
    }

    #[test]
    fn i506_same_file_base_with_repr_is_silent() {
        let state = WorkspaceState::new();
        let u = uri("file:///models.py");
        state.update_file(
            &u,
            vec![model("Base2", true, &[]), model("User", false, &["Base2"])],
        );
        assert!(only_code(&check_file(&u, &state), "SQLA-I506").is_empty());
    }

    #[test]
    fn i506_cross_file_base_with_repr_is_silent() {
        let state = WorkspaceState::new();
        let base_uri = uri("file:///base.py");
        let user_uri = uri("file:///user.py");
        state.update_file(&base_uri, vec![model("Parent", true, &[])]);
        state.update_file(&user_uri, vec![model("User", false, &["Parent"])]);
        assert!(only_code(&check_file(&user_uri, &state), "SQLA-I506").is_empty());
    }

    #[test]
    fn i506_cross_file_base_without_repr_still_fires() {
        let state = WorkspaceState::new();
        let base_uri = uri("file:///base.py");
        let user_uri = uri("file:///user.py");
        state.update_file(&base_uri, vec![model("Parent", false, &[])]);
        state.update_file(&user_uri, vec![model("User", false, &["Parent"])]);
        assert_eq!(
            only_code(&check_file(&user_uri, &state), "SQLA-I506").len(),
            1
        );
    }

    #[test]
    fn i506_repr_on_declarative_base_in_another_file_is_silent() {
        let state = WorkspaceState::new();
        let base_uri = uri("file:///base.py");
        let user_uri = uri("file:///user.py");
        let src = "from sqlalchemy.orm import DeclarativeBase\n\nclass Base(DeclarativeBase):\n    def __repr__(self):\n        return 'x'\n";
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .expect("python grammar");
        let tree = parser.parse(src, None).expect("parse");
        with_facts(
            &state,
            &base_uri,
            crate::parsing::facts::extract_file_facts(src, &tree),
        );
        state.update_file(&user_uri, vec![model("User", false, &["Base"])]);
        assert!(only_code(&check_file(&user_uri, &state), "SQLA-I506").is_empty());
    }
}
