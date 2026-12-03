//! Snapshot tests over the public library API (E03 REQ-STACK-07, E17 §4):
//! the schema diagrams are pinned with `insta` snapshots (committed under
//! `tests/snapshots/`); the hover card and the CLI `full` reporter are pinned
//! by their load-bearing lines, because those render paths and prose that
//! other specs still tune.

#[allow(dead_code)]
mod common;

use std::process::Command;

use sqlalchemy_lsp::{
    features::{hover, schema},
    pipeline::build_workspace_index,
};
use tower_lsp_server::ls_types::{HoverContents, MarkupContent, Position, Uri};

#[test]
fn schema_mermaid_for_clean_blog() {
    let state = build_workspace_index(&common::fixture("clean_blog"));
    let out = schema::render_schema(&state, "mermaid");
    insta::assert_snapshot!("schema_mermaid", out.trim_end());
}

#[test]
fn schema_ascii_for_clean_blog() {
    let state = build_workspace_index(&common::fixture("clean_blog"));
    let out = schema::render_schema(&state, "ascii");
    insta::assert_snapshot!("schema_ascii", out.trim_end());
}

#[test]
fn hover_card_for_a_foreign_key_column() {
    let root = common::fixture("clean_blog");
    let state = build_workspace_index(&root);
    let path = root.join("models/post.py");
    let source = std::fs::read_to_string(&path).expect("read post.py");
    let line = source
        .lines()
        .position(|l| l.starts_with("    author_id"))
        .expect("author_id line");
    let uri = Uri::from_file_path(&path).expect("file uri");

    let hover = hover::provide_hover(
        &uri,
        Position {
            line: line as u32,
            character: 6,
        },
        &state,
    )
    .expect("hover on a column");
    let HoverContents::Markup(MarkupContent { value, .. }) = hover.contents else {
        panic!("hover must be markdown");
    };
    assert!(
        value.starts_with("**Post.author_id** *(column, FK)*"),
        "{value}"
    );
    for row in [
        "| table | `posts` |",
        "| type | `Mapped[int]`",
        "| foreign | → `users.id` (User.id) |",
        "| backs | `Post.author` ↔ `User.posts` |",
    ] {
        assert!(value.contains(row), "missing {row:?} in:\n{value}");
    }
}

/// Writes `files` (relative path, source) into a fresh workspace and returns its guard.
fn write_workspace(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::Builder::new()
        .prefix("sqla-snap")
        .tempdir()
        .expect("tempdir");
    for (rel, source) in files {
        let path = dir.path().join(rel);
        std::fs::create_dir_all(path.parent().expect("parent dir")).expect("create dir");
        std::fs::write(&path, source).expect("write source");
    }
    dir
}

#[test]
fn req_hov_14_snapshot_inherited_from_card() {
    let workspace = write_workspace(&[
        (
            "app/base.py",
            "from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column\n\n\nclass Base(DeclarativeBase):\n    pass\n\n\nclass Model(Base):\n    __abstract__ = True\n    id: Mapped[int] = mapped_column(primary_key=True)\n",
        ),
        (
            "app/admins.py",
            "from sqlalchemy import ForeignKey\nfrom sqlalchemy.orm import Mapped, mapped_column\n\nfrom app.base import Model\n\n\nclass Admin(Model):\n    __tablename__ = \"admins\"\n\n\nclass Role(Model):\n    __tablename__ = \"roles\"\n    admin_id: Mapped[int] = mapped_column(ForeignKey(\"admins.id\"))\n",
        ),
    ]);
    let root = workspace.path();
    let state = build_workspace_index(root);
    state.link_inheritance();
    let path = root.join("app/admins.py");
    let source = std::fs::read_to_string(&path).expect("read admins.py");
    let line = source
        .lines()
        .position(|l| l.contains("ForeignKey(\"admins.id\")"))
        .expect("FK line");
    // Column 8 of `admins.id` lands inside the `id` half.
    let target = source.lines().nth(line).expect("FK line");
    let character = target.find("admins.id").expect("FK target") + 8;
    let uri = Uri::from_file_path(&path).expect("file uri");

    let hover = hover::provide_hover(
        &uri,
        Position {
            line: line as u32,
            character: character as u32,
        },
        &state,
    )
    .expect("hover on the FK id half");
    let HoverContents::Markup(MarkupContent { value, .. }) = hover.contents else {
        panic!("hover must be markdown");
    };
    insta::assert_snapshot!("hover_inherited_from", value);
}

#[test]
fn req_hov_15_snapshot_mixin_card() {
    let workspace = write_workspace(&[
        (
            "app/base.py",
            "from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column\n\n\nclass Base(DeclarativeBase):\n    pass\n\n\nclass Audit:\n    created_by: Mapped[str] = mapped_column()\n",
        ),
        (
            "app/models.py",
            "from sqlalchemy.orm import Mapped, mapped_column\n\nfrom app.base import Audit, Base\n\n\nclass Admin(Audit, Base):\n    __tablename__ = \"admins\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n\n\nclass Role(Audit, Base):\n    __tablename__ = \"roles\"\n    id: Mapped[int] = mapped_column(primary_key=True)\n",
        ),
    ]);
    let root = workspace.path();
    let state = build_workspace_index(root);
    state.link_inheritance();
    let path = root.join("app/base.py");
    let source = std::fs::read_to_string(&path).expect("read base.py");
    let line = source
        .lines()
        .position(|l| l.starts_with("    created_by"))
        .expect("created_by line");
    let uri = Uri::from_file_path(&path).expect("file uri");

    let hover = hover::provide_hover(
        &uri,
        Position {
            line: line as u32,
            character: 6,
        },
        &state,
    )
    .expect("hover on the mixin column");
    let HoverContents::Markup(MarkupContent { value, .. }) = hover.contents else {
        panic!("hover must be markdown");
    };
    insta::assert_snapshot!("hover_mixin_card", value);
}

#[test]
fn cli_full_reporter_frames_the_offending_source() {
    let out = Command::new(env!("CARGO_BIN_EXE_sqlalchemy-lsp"))
        .arg("check")
        .arg(common::fixture("diag/e301"))
        .args(["--reporter", "full", "--select", "SQLA-E301"])
        .output()
        .expect("run check");
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        text.contains("SQLA-E301: Foreign key references unknown table `user`"),
        "{text}"
    );
    // The squiggle sits on the table half (`user`), not the whole literal.
    assert!(text.contains("--> model.py:17:56"), "{text}");
    assert!(
        text.contains("17 |     author_id: Mapped[int] = mapped_column(ForeignKey(\"user.id\"))"),
        "{text}"
    );
    assert!(
        text.contains(" ^^^^\n") && !text.contains("^^^^^"),
        "{text}"
    );
    assert!(text.contains("Found 1 problem"), "{text}");
    assert!(!out.status.success(), "findings make check exit non-zero");
}
