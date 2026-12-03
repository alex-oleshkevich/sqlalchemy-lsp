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
