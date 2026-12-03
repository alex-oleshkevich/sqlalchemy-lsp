use tower_lsp_server::ls_types::{DocumentHighlight, DocumentHighlightKind, Position, Range, Uri};

use crate::{query::file_sites, state::WorkspaceState};

// ── Range helpers ─────────────────────────────────────────────────────────────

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

/// End-inclusive containment: a caret directly after a name still counts as on it.
fn pos_in(pos: Position, r: crate::model::types::Range) -> bool {
    let after =
        pos.line > r.start_line || (pos.line == r.start_line && pos.character >= r.start_col);
    let before = pos.line < r.end_line || (pos.line == r.end_line && pos.character <= r.end_col);
    after && before
}

// ── Entry point ───────────────────────────────────────────────────────────────

/// Highlights every site in `uri` that shares the target of the resolving string site under
/// `pos` (REQ-HLT-02/03). Answers `None`, never `[]`, everywhere else, so the Python server keeps
/// answering identifiers and the editor falls through to it.
pub fn document_highlights(
    uri: &Uri,
    pos: Position,
    state: &WorkspaceState,
) -> Option<Vec<DocumentHighlight>> {
    // Only string sites resolve: skip the whole-file site scan when the caret is not in a string.
    let tree = state.tree_for(uri)?;
    let pt = tree_sitter::Point {
        row: pos.line as usize,
        column: pos.character as usize,
    };
    let mut node = tree.root_node().descendant_for_point_range(pt, pt)?;
    while node.kind() != "string" {
        node = node.parent()?;
    }
    let sites = file_sites(uri, state);
    // Sites are sorted and non-overlapping, so on a tie between adjacent sites the earlier wins.
    let caret = sites.iter().find(|s| pos_in(pos, s.range))?;
    caret.literal.as_ref()?;
    let target = caret.target.as_ref()?;
    Some(
        sites
            .iter()
            .filter(|s| s.target.as_ref() == Some(target))
            .map(|s| DocumentHighlight {
                range: lsp_range(s.range),
                kind: Some(if s.declaration {
                    DocumentHighlightKind::WRITE
                } else {
                    DocumentHighlightKind::READ
                }),
            })
            .collect(),
    )
}

// ── Unit tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::types::Range as ModelRange;

    const SRC: &str = r#"from sqlalchemy import ForeignKey
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column


class Base(DeclarativeBase):
    pass


class User(Base):
    __tablename__ = "users"
    id: Mapped[int] = mapped_column(primary_key=True)


class Post(Base):
    __tablename__ = "posts"
    id: Mapped[int] = mapped_column(primary_key=True)
    author_id: Mapped[int] = mapped_column(ForeignKey("users.id"))
    ghost_id: Mapped[int] = mapped_column(ForeignKey("ghosts.id"))


class Comment(Base):
    __tablename__ = "comments"
    id: Mapped[int] = mapped_column(primary_key=True)
    user_id: Mapped[int] = mapped_column(ForeignKey("users.id"))
"#;

    const CASCADE: &str = r#"from sqlalchemy.orm import Mapped, relationship


class User(Base):
    __tablename__ = "users"
    posts: Mapped[list["Post"]] = relationship("Post", cascade="all, delete-orphan")
"#;

    fn uri(s: &str) -> Uri {
        s.parse().unwrap()
    }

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
        state.update_facts(&u, crate::parsing::facts::extract_file_facts(src, &tree));
        u
    }

    /// Single-line range of `word` inside the last occurrence of `ctx` in `src`, the same way
    /// `query.rs` tests locate names. `ctx` must occur once in `src`.
    fn at(src: &str, ctx: &str, word: &str) -> ModelRange {
        let idx = src.find(ctx).expect("ctx in source") + ctx.rfind(word).expect("word in ctx");
        let line = src[..idx].matches('\n').count() as u32;
        let col = (idx - src[..idx].rfind('\n').map_or(0, |n| n + 1)) as u32;
        ModelRange {
            start_line: line,
            start_col: col,
            end_line: line,
            end_col: col + word.len() as u32,
        }
    }

    /// The caret just inside `r`.
    fn caret(r: ModelRange) -> Position {
        Position {
            line: r.start_line,
            character: r.start_col + 1,
        }
    }

    /// `(line, start col, end col, is_write)` for an expected highlight.
    fn mark(r: ModelRange, write: bool) -> (u32, u32, u32, bool) {
        (r.start_line, r.start_col, r.end_col, write)
    }

    /// The same shape as `mark`, for an answer, in result order.
    fn marks(hs: Option<Vec<DocumentHighlight>>) -> Vec<(u32, u32, u32, bool)> {
        hs.unwrap_or_default()
            .iter()
            .map(|h| {
                (
                    h.range.start.line,
                    h.range.start.character,
                    h.range.end.character,
                    h.kind == Some(DocumentHighlightKind::WRITE),
                )
            })
            .collect()
    }

    #[test]
    fn fk_column_half_highlights_shared_target_and_declaration() {
        let state = WorkspaceState::new();
        let u = index_py(&state, "file:///app/models.py", SRC);
        let user_id = at(
            SRC,
            "class User(Base):\n    __tablename__ = \"users\"\n    id",
            "id",
        );
        let post_fk = at(
            SRC,
            "author_id: Mapped[int] = mapped_column(ForeignKey(\"users.id\"))",
            "id",
        );
        let comment_fk = at(
            SRC,
            "user_id: Mapped[int] = mapped_column(ForeignKey(\"users.id\"))",
            "id",
        );
        let hs = document_highlights(&u, caret(post_fk), &state);
        assert_eq!(
            marks(hs),
            vec![
                mark(user_id, true),
                mark(post_fk, false),
                mark(comment_fk, false)
            ]
        );
    }

    #[test]
    fn table_name_declaration_highlights_class_and_every_fk_table_half() {
        let state = WorkspaceState::new();
        let u = index_py(&state, "file:///app/models.py", SRC);
        let class_name = at(SRC, "class User", "User");
        let tablename = at(SRC, "__tablename__ = \"users\"", "users");
        let post_fk = at(
            SRC,
            "author_id: Mapped[int] = mapped_column(ForeignKey(\"users.id\"))",
            "users",
        );
        let comment_fk = at(
            SRC,
            "user_id: Mapped[int] = mapped_column(ForeignKey(\"users.id\"))",
            "users",
        );
        let hs = document_highlights(&u, caret(tablename), &state);
        assert_eq!(
            marks(hs),
            vec![
                mark(class_name, true),
                mark(tablename, true),
                mark(post_fk, false),
                mark(comment_fk, false)
            ]
        );
    }

    #[test]
    fn unresolved_fk_is_none() {
        let state = WorkspaceState::new();
        let u = index_py(&state, "file:///app/models.py", SRC);
        let ghost_tbl = at(
            SRC,
            "ghost_id: Mapped[int] = mapped_column(ForeignKey(\"ghosts.id\"))",
            "ghosts",
        );
        let ghost_col = at(
            SRC,
            "ghost_id: Mapped[int] = mapped_column(ForeignKey(\"ghosts.id\"))",
            "id",
        );
        assert!(document_highlights(&u, caret(ghost_tbl), &state).is_none());
        assert!(document_highlights(&u, caret(ghost_col), &state).is_none());
    }

    #[test]
    fn identifier_and_whitespace_are_none() {
        let state = WorkspaceState::new();
        let u = index_py(&state, "file:///app/models.py", SRC);
        // Identifier sites (class name `User`) belong to the Python server.
        let class_name = at(SRC, "class User", "User");
        assert!(document_highlights(&u, caret(class_name), &state).is_none());
        // Indentation before `pass`: no site touches it.
        let pass = at(SRC, "    pass", "pass");
        assert!(
            document_highlights(
                &u,
                Position {
                    line: pass.start_line,
                    character: 1
                },
                &state
            )
            .is_none()
        );
    }

    #[test]
    fn keyword_site_is_none() {
        let state = WorkspaceState::new();
        let u = index_py(&state, "file:///app/models.py", CASCADE);
        let cascade = at(CASCADE, "delete-orphan", "delete-orphan");
        assert!(document_highlights(&u, caret(cascade), &state).is_none());
    }

    #[test]
    fn unindexed_file_is_none() {
        let state = WorkspaceState::new();
        let pos = Position {
            line: 0,
            character: 0,
        };
        assert!(document_highlights(&uri("file:///nowhere.py"), pos, &state).is_none());
    }
}
