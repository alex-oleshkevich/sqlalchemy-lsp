//! Runs the built `check` CLI over each `tests/e2e/fixtures/regressions/*` workspace.
//! Every fixture is copied to its own temp dir: `check` indexes the whole tree
//! it is pointed at, so sibling fixtures would otherwise leak aliases and table names.

use std::path::{Path, PathBuf};
use std::process::Command;

fn check(fixture: &str, extra: &[&str]) -> Vec<String> {
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/e2e/fixtures/regressions")
        .join(fixture);
    let tmp = tempfile::tempdir().expect("tempdir");
    copy_dir(&src, tmp.path());
    let out = Command::new(env!("CARGO_BIN_EXE_sqlalchemy-lsp"))
        .arg("check")
        .arg(tmp.path())
        .args(["--reporter", "json"])
        .args(extra)
        .output()
        .expect("run check");
    let findings: Vec<serde_json::Value> =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "{fixture}: bad json ({e}): {}",
                String::from_utf8_lossy(&out.stdout)
            )
        });
    findings
        .iter()
        .map(|f| {
            format!(
                "{} {}:{}",
                f["code"].as_str().unwrap_or("?"),
                f["filename"].as_str().unwrap_or("?"),
                f["location"]["row"]
            )
        })
        .collect()
}

fn copy_dir(from: &Path, to: &Path) {
    for entry in std::fs::read_dir(from).expect("read fixture dir") {
        let p = entry.expect("entry").path();
        let dest = to.join(p.file_name().expect("file name"));
        if p.is_dir() {
            std::fs::create_dir(&dest).expect("create fixture subdir");
            copy_dir(&p, &dest);
        } else {
            std::fs::copy(&p, dest).expect("copy fixture");
        }
    }
}

/// Project-wide style lints that fire on every minimal fixture (no `naming_convention`,
/// no `__repr__`); they are not what these regressions guard against.
const STYLE: &str = "SQLA-H107,SQLA-I506";

fn assert_clean(fixture: &str) {
    assert_clean_ignoring(fixture, STYLE);
}

fn assert_clean_ignoring(fixture: &str, ignore: &str) {
    let found = check(fixture, &["--ignore", ignore]);
    assert!(
        found.is_empty(),
        "{fixture}: expected no findings, got {found:?}"
    );
}

#[test]
fn library_alias_pk_is_not_reported_missing() {
    assert_clean("library_alias");
}

#[test]
fn alias_pk_survives_rhs_mapped_column() {
    assert_clean("alias_with_rhs");
}

#[test]
fn alias_definition_forms_resolve() {
    assert_clean("alias_forms");
}

#[test]
fn orm_submodule_import_is_recognised() {
    assert_clean("orm_submodule_import");
}

#[test]
fn classic_column_style_counts_as_columns() {
    // Classic `x = Column(...)` attributes are columns; their missing `Mapped[...]` is W504's
    // business, not a false positive.
    assert_clean_ignoring("classic_column", &format!("{STYLE},SQLA-W504"));
}

#[test]
fn mixin_columns_belong_to_the_model() {
    assert_clean("mixin_pk");
}

#[test]
fn inherited_and_abstract_models_are_understood() {
    assert_clean("inheritance");
}

#[test]
fn imperative_table_is_not_missing_tablename() {
    assert_clean("imperative_table");
}

#[test]
fn mapper_args_primary_key_counts() {
    assert_clean("mapper_args_pk");
}

#[test]
fn h414_is_off_by_default() {
    assert_clean("lazy_select_hint");
}

#[test]
fn h414_fires_when_selected() {
    let found = check("lazy_select_hint", &["--select", "SQLA-H414"]);
    assert!(
        found.iter().any(|f| f.starts_with("SQLA-H414")),
        "{found:?}"
    );
}

#[test]
fn dataclass_model_without_pk_still_warns() {
    let found = check("dataclass_no_pk", &[]);
    assert!(
        found.iter().any(|f| f.starts_with("SQLA-W104")),
        "{found:?}"
    );
}

#[test]
fn stdlib_imported_types_do_not_hide_missing_pk() {
    let found = check("stdlib_type_no_pk", &[]);
    assert!(
        found.iter().any(|f| f.starts_with("SQLA-W104")),
        "{found:?}"
    );
}

#[test]
fn base_class_columns_from_another_module_are_inherited() {
    assert_clean("crossfile_base");
}

#[test]
fn relationship_annotation_forms_resolve_their_target() {
    assert_clean("relationship_annotations");
}

#[test]
fn separate_migration_histories_each_have_their_own_head() {
    assert_clean("alembic_separate_envs");
}
