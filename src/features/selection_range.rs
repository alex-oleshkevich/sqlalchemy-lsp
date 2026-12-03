//! `textDocument/selectionRange` (F24): expand-selection through the names inside SQLAlchemy and
//! Alembic strings, then through the plain tree-sitter ancestor chain. Ranges are byte columns;
//! the server converts each level to the client encoding.

use tower_lsp_server::ls_types::{Position, Range, SelectionRange, Uri};
use tree_sitter::{Node, Point, Tree};

use crate::{
    model::types::Range as ByteRange,
    parsing::python::ts_range,
    query::{RefSite, file_sites},
    state::WorkspaceState,
};

fn lsp_range(r: ByteRange) -> Range {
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

/// Start and end, ordered by (line, column). Columns are bytes.
fn bounds(r: ByteRange) -> ((u32, u32), (u32, u32)) {
    ((r.start_line, r.start_col), (r.end_line, r.end_col))
}

/// End-inclusive containment: a caret directly after a name still counts as on it.
fn at(r: ByteRange, pos: Position) -> bool {
    let p = (pos.line, pos.character);
    let (start, end) = bounds(r);
    start <= p && p <= end
}

/// `outer` contains `inner`, both ends inclusive.
fn contains(outer: ByteRange, inner: ByteRange) -> bool {
    let ((os, oe), (is, ie)) = (bounds(outer), bounds(inner));
    os <= is && ie <= oe
}

/// Build the linked chain from `levels`, innermost first. A level that is not strictly larger
/// than the level inside it is dropped, so every parent strictly contains its child.
fn chain(levels: impl IntoIterator<Item = ByteRange>) -> Option<SelectionRange> {
    let mut kept: Vec<ByteRange> = Vec::new();
    for level in levels {
        let grows = kept
            .last()
            .is_none_or(|inner| level != *inner && contains(level, *inner));
        if grows {
            kept.push(level);
        }
    }
    kept.into_iter().rev().fold(None, |parent, range| {
        Some(SelectionRange {
            range: lsp_range(range),
            parent: parent.map(Box::new),
        })
    })
}

/// `node` and each ancestor up to the module, innermost first.
fn ancestors(node: Node) -> impl Iterator<Item = Node> {
    std::iter::successors(Some(node), |n| n.parent())
}

/// The `string` node enclosing `point`, if any.
fn string_node(root: Node, point: Point) -> Option<Node> {
    let node = root.descendant_for_point_range(point, point)?;
    ancestors(node).find(|n| n.kind() == "string")
}

/// The selection chain at `pos`: string levels when it lies on a string site, else the plain
/// tree-sitter chain.
fn selection_at(pos: Position, root: Node, sites: &[RefSite]) -> Option<SelectionRange> {
    for site in sites {
        let Some(literal) = site.literal else {
            continue;
        };
        if !at(site.range, pos) {
            continue;
        }
        let start = Point {
            row: site.range.start_line as usize,
            column: site.range.start_col as usize,
        };
        if let Some(string) = string_node(root, start) {
            let levels = std::iter::once(site.range)
                .chain(site.chain)
                .chain(std::iter::once(literal))
                .chain(ancestors(string).map(ts_range));
            return chain(levels);
        }
    }
    let point = Point {
        row: pos.line as usize,
        column: pos.character as usize,
    };
    let node = root
        .descendant_for_point_range(point, point)
        .unwrap_or(root);
    chain(ancestors(node).map(ts_range))
}

/// One `SelectionRange` per position, in request order. `None` when the file has no parse tree.
pub fn selection_ranges(
    uri: &Uri,
    positions: &[Position],
    state: &WorkspaceState,
) -> Option<Vec<SelectionRange>> {
    let tree: Tree = state.tree_for(uri)?;
    let root = tree.root_node();
    let sites = file_sites(uri, state);
    positions
        .iter()
        .map(|pos| selection_at(*pos, root, &sites))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parsing::{extractor::extract_classes, facts::extract_file_facts};

    fn index(state: &WorkspaceState, path: &str, src: &str) -> Uri {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .expect("load python grammar");
        let tree = parser.parse(src, None).expect("parse");
        let uri: Uri = path.parse().expect("uri");
        let (models, mixins) = extract_classes(src, &tree, &dashmap::DashMap::new());
        state.file_sources.insert(uri.clone(), src.to_string());
        state.update_file(&uri, models);
        state.update_mixins(&uri, mixins);
        state.update_facts(&uri, extract_file_facts(src, &tree));
        uri
    }

    const POST: &str = "from sqlalchemy import ForeignKey
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column, relationship

class Base(DeclarativeBase):
    pass

class Post(Base):
    __tablename__ = \"posts\"
    id: Mapped[int] = mapped_column(primary_key=True)
    author_id: Mapped[int] = mapped_column(ForeignKey(\"users.id\"))
    comments: Mapped[list[\"Comment\"]] = relationship(cascade=\"all, delete-orphan\")
";

    /// Single-line range of `inner` inside the first occurrence of `outer`, as (line, start, end).
    fn span(src: &str, outer: &str, inner: &str) -> (u32, u32, u32) {
        let o = src.find(outer).expect("outer");
        let off = o + outer.find(inner).expect("inner");
        let line = src[..off].matches('\n').count() as u32;
        let col = off - src[..off].rfind('\n').map_or(0, |i| i + 1);
        (line, col as u32, (col + inner.len()) as u32)
    }

    /// Position of the first byte of `inner` inside the first occurrence of `outer`.
    fn pos_of(src: &str, outer: &str, inner: &str) -> Position {
        let (line, col, _) = span(src, outer, inner);
        Position {
            line,
            character: col,
        }
    }

    fn range_key(r: &Range) -> (u32, u32, u32, u32) {
        (r.start.line, r.start.character, r.end.line, r.end.character)
    }

    /// Every range of the chain from the innermost level outward.
    fn levels(sel: &SelectionRange) -> Vec<(u32, u32, u32, u32)> {
        let mut out = vec![range_key(&sel.range)];
        let mut cur = sel.parent.as_deref();
        while let Some(p) = cur {
            out.push(range_key(&p.range));
            cur = p.parent.as_deref();
        }
        out
    }

    fn line_span(s: (u32, u32, u32)) -> (u32, u32, u32, u32) {
        (s.0, s.1, s.0, s.2)
    }

    fn assert_strictly_nested(sel: &SelectionRange) {
        let mut child = sel;
        while let Some(parent) = child.parent.as_deref() {
            let (c, p) = (range_key(&child.range), range_key(&parent.range));
            assert_ne!(c, p, "equal levels not collapsed");
            assert!(
                (p.0, p.1) <= (c.0, c.1) && (c.2, c.3) <= (p.2, p.3),
                "parent {p:?} does not contain child {c:?}"
            );
            child = parent;
        }
    }

    fn post_state() -> (WorkspaceState, Uri) {
        let state = WorkspaceState::new();
        let uri = index(&state, "file:///p/post.py", POST);
        (state, uri)
    }

    // REQ-SEL-03: name, then the dotted reference (== content, collapsed), then the string with
    // quotes, then the enclosing argument list and calls up to the module.
    #[test]
    fn req_sel_03_fk_half_chain_collapses_equal_levels() {
        let (state, uri) = post_state();
        let sels =
            selection_ranges(&uri, &[pos_of(POST, "\"users.id\"", "users")], &state).expect("tree");
        let chain = levels(&sels[0]);
        assert_eq!(chain[0], line_span(span(POST, "\"users.id\"", "users")));
        assert_eq!(chain[1], line_span(span(POST, "\"users.id\"", "users.id")));
        assert_eq!(
            chain[2],
            line_span(span(POST, "ForeignKey(\"users.id\")", "\"users.id\""))
        );
        assert_eq!(
            chain[3],
            line_span(span(POST, "ForeignKey(\"users.id\"))", "(\"users.id\")"))
        );
        assert_eq!(
            chain[4],
            line_span(span(
                POST,
                "mapped_column(ForeignKey(\"users.id\"))",
                "ForeignKey(\"users.id\")"
            ))
        );
        let module = chain.last().expect("chain");
        assert_eq!((module.0, module.1), (0, 0), "outermost is the module");
        assert_strictly_nested(&sels[0]);
    }

    // REQ-SEL-03: a cascade token is a Keyword site with no chain; its literal is the whole
    // comma-separated string.
    #[test]
    fn req_sel_03_cascade_token_chain() {
        let (state, uri) = post_state();
        let sels = selection_ranges(
            &uri,
            &[pos_of(POST, "\"all, delete-orphan\"", "delete-orphan")],
            &state,
        )
        .expect("tree");
        let chain = levels(&sels[0]);
        assert_eq!(
            chain[0],
            line_span(span(POST, "\"all, delete-orphan\"", "delete-orphan"))
        );
        assert_eq!(
            chain[1],
            line_span(span(POST, "\"all, delete-orphan\"", "all, delete-orphan"))
        );
        assert_eq!(
            chain[2],
            line_span(span(
                POST,
                "cascade=\"all, delete-orphan\"",
                "\"all, delete-orphan\""
            ))
        );
        assert_strictly_nested(&sels[0]);
    }

    // REQ-SEL-04: a plain identifier gets the tree-sitter chain only.
    #[test]
    fn req_sel_04_identifier_gets_plain_chain() {
        let (state, uri) = post_state();
        let sels = selection_ranges(
            &uri,
            &[pos_of(
                POST,
                "mapped_column(primary_key=True)",
                "primary_key",
            )],
            &state,
        )
        .expect("tree");
        let chain = levels(&sels[0]);
        assert_eq!(
            chain[0],
            line_span(span(POST, "mapped_column(primary_key=True)", "primary_key"))
        );
        assert_eq!(
            chain[1],
            line_span(span(
                POST,
                "mapped_column(primary_key=True)",
                "primary_key=True"
            ))
        );
        assert_strictly_nested(&sels[0]);
    }

    // REQ-SEL-04: past the end of the file the chain is the module range alone.
    #[test]
    fn req_sel_04_past_eof_is_module_only() {
        let (state, uri) = post_state();
        let sels = selection_ranges(
            &uri,
            &[Position {
                line: 10_000,
                character: 0,
            }],
            &state,
        )
        .expect("tree");
        assert_eq!(levels(&sels[0]).len(), 1);
        assert!(sels[0].parent.is_none());
    }

    // REQ-SEL-02: one entry per position, in request order.
    #[test]
    fn req_sel_02_two_positions_in_request_order() {
        let (state, uri) = post_state();
        let fk = pos_of(POST, "\"users.id\"", "users");
        let kw = pos_of(POST, "mapped_column(primary_key=True)", "primary_key");
        let sels = selection_ranges(&uri, &[kw, fk], &state).expect("tree");
        assert_eq!(sels.len(), 2);
        assert_eq!(
            levels(&sels[0])[0],
            line_span(span(POST, "mapped_column(primary_key=True)", "primary_key"))
        );
        assert_eq!(
            levels(&sels[1])[0],
            line_span(span(POST, "\"users.id\"", "users"))
        );
    }

    // REQ-SEL-02: an unknown file has no tree, so the answer is `None`.
    #[test]
    fn req_sel_02_unknown_file_yields_none() {
        let state = WorkspaceState::new();
        let uri: Uri = "file:///p/missing.py".parse().expect("uri");
        assert!(selection_ranges(&uri, &[Position::default()], &state).is_none());
    }
}
