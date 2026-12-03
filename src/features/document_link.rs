//! `textDocument/documentLink` (F19): clickable `ForeignKey("t.c")` strings, string relationship
//! targets, and `op.*` table strings. Ranges are byte-column content ranges (no quotes); the
//! server converts them to the client encoding.

use tower_lsp_server::ls_types::{DocumentLink, Position, Range, Uri};

use crate::{
    model::types::{Attributes, ForeignKeyRef, Range as ByteRange},
    parsing::python::content_range,
    query::last_segment,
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

fn link(
    range: ByteRange,
    target_uri: &Uri,
    target_line: u32,
    tooltip: String,
) -> Option<DocumentLink> {
    let target = format!("{}#L{}", target_uri.as_str(), target_line + 1)
        .parse::<Uri>()
        .ok()?;
    Some(DocumentLink {
        range: lsp_range(range),
        target: Some(target),
        tooltip: Some(tooltip),
        data: None,
    })
}

/// Links of one `"table.column"` string: `users` opens the model, `id` the column. A literal
/// that cannot be split links whole to the column, else the model.
fn fk_links(source: &str, fk: &ForeignKeyRef, state: &WorkspaceState, out: &mut Vec<DocumentLink>) {
    let Some(range) = content_range(source, fk.range) else {
        return;
    };
    let Some((model_uri, model, target_col)) = state.resolve_fk_target(fk) else {
        return;
    };
    let model_link = |r| {
        link(
            r,
            &model_uri,
            model.name_range.start_line,
            format!("Open `{}`", model.name),
        )
    };
    let column_link = |r| {
        target_col.as_ref().and_then(|c| {
            link(
                r,
                c.origin.as_ref().unwrap_or(&model_uri),
                c.name_range.start_line,
                format!("Open `{}.{}`", model.name, c.name),
            )
        })
    };
    match fk.halves {
        Some((table, column)) => {
            out.extend(model_link(table));
            out.extend(column_link(column));
        }
        None => out.extend(column_link(range).or_else(|| model_link(range))),
    }
}

/// FK and relationship-string links of one attribute set declared in the file with `source`.
fn attribute_links(
    source: &str,
    attrs: &Attributes,
    state: &WorkspaceState,
    out: &mut Vec<DocumentLink>,
) {
    for fk in attrs
        .columns
        .values()
        .filter_map(|c| c.foreign_key.as_ref())
    {
        fk_links(source, fk, state, out);
    }
    for rel in attrs.relationships.values() {
        let Some(range) = rel.target_range.and_then(|r| content_range(source, r)) else {
            continue;
        };
        let name = rel
            .target_model
            .rsplit('.')
            .next()
            .unwrap_or(&rel.target_model);
        let Some((model_uri, model)) = state.find_model(name) else {
            continue;
        };
        // `"models.user.User"`: only the class segment is a link.
        out.extend(link(
            last_segment(source, range),
            &model_uri,
            model.name_range.start_line,
            format!("Open `{}`", model.name),
        ));
    }
}

/// Document links for `uri`, sorted by position and non-overlapping.
pub fn document_links(uri: &Uri, state: &WorkspaceState) -> Vec<DocumentLink> {
    let Some(source) = state.file_sources.get(uri).map(|s| s.clone()) else {
        return Vec::new();
    };
    let mut out = Vec::new();

    let mut own: Vec<Attributes> = Vec::new();
    // `ForeignKeyConstraint` referred columns and Core `Table(...)` column FKs.
    let mut fks: Vec<ForeignKeyRef> = Vec::new();
    if let Some(models) = state.file_models.get(uri) {
        for m in models.iter() {
            own.push(Attributes {
                columns: m.columns.clone(),
                relationships: m.relationships.clone(),
            });
            fks.extend(
                m.table_args
                    .iter()
                    .flat_map(|ta| ta.referred_columns.iter().cloned()),
            );
        }
    }
    if let Some(facts) = state.file_facts.get(uri) {
        fks.extend(
            facts
                .core_tables
                .iter()
                .flat_map(|t| &t.columns)
                .filter_map(|c| c.foreign_key.clone()),
        );
    }
    let mixins: Vec<Attributes> = state
        .file_mixins
        .get(uri)
        .map(|ms| ms.iter().map(|m| m.attributes.clone()).collect())
        .unwrap_or_default();
    for attrs in own.iter().chain(mixins.iter()) {
        attribute_links(&source, attrs, state, &mut out);
    }
    for fk in &fks {
        fk_links(&source, fk, state, &mut out);
    }

    // `op.*` table strings, including `create_foreign_key`'s referent table.
    let ops: Vec<(String, ByteRange)> = state
        .migration_files
        .get(uri)
        .map(|mf| {
            mf.op_calls
                .iter()
                .flat_map(|op| [&op.table_name, &op.referent_table])
                .flatten()
                .map(|t| (t.name.clone(), t.range))
                .collect()
        })
        .unwrap_or_default();
    for (table, range) in ops {
        let Some(range) = content_range(&source, range) else {
            continue;
        };
        let Some((model_uri, model)) = state.model_for_table(&table) else {
            continue;
        };
        out.extend(link(
            range,
            &model_uri,
            model.name_range.start_line,
            format!("Open model `{}` for table `{}`", model.name, table),
        ));
    }

    out.sort_by_key(|l| (l.range.start.line, l.range.start.character));
    let mut kept: Vec<DocumentLink> = Vec::with_capacity(out.len());
    for l in out {
        let overlaps = kept.last().is_some_and(|p| {
            (l.range.start.line, l.range.start.character)
                < (p.range.end.line, p.range.end.character)
        });
        if !overlaps {
            kept.push(l);
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{alembic::extractor::extract_migration, parsing::extractor::extract_classes};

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
        state.update_facts(&uri, crate::parsing::facts::extract_file_facts(src, &tree));
        if src.contains("alembic") {
            if let Some(mf) = extract_migration(src, &tree, None) {
                state.update_migration(&uri, mf);
            }
        }
        uri
    }

    /// Byte range of `inner` inside the first occurrence of `outer`.
    fn span(src: &str, outer: &str, inner: &str) -> (u32, u32, u32) {
        let o = src.find(outer).expect("outer");
        let off = o + outer.find(inner).expect("inner");
        let line = src[..off].matches('\n').count() as u32;
        let col = off - src[..off].rfind('\n').map_or(0, |i| i + 1);
        (line, col as u32, (col + inner.len()) as u32)
    }

    fn assert_range(l: &DocumentLink, s: (u32, u32, u32)) {
        assert_eq!(
            (
                l.range.start.line,
                l.range.start.character,
                l.range.end.line,
                l.range.end.character
            ),
            (s.0, s.1, s.0, s.2)
        );
    }

    const USER: &str = "from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column

class Base(DeclarativeBase):
    pass

class User(Base):
    __tablename__ = \"users\"
    id: Mapped[int] = mapped_column(primary_key=True)
";

    const POST: &str = "from sqlalchemy import ForeignKey
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column, relationship

class Base(DeclarativeBase):
    pass

class Post(Base):
    __tablename__ = \"posts\"
    id: Mapped[int] = mapped_column(primary_key=True)
    author_id: Mapped[int] = mapped_column(ForeignKey(\"users.id\"))
    ghost_id: Mapped[int] = mapped_column(ForeignKey(\"ghosts.id\"))
    odd_id: Mapped[int] = mapped_column(ForeignKey(\"users.nope\"))
    attr_id: Mapped[int] = mapped_column(ForeignKey(User.id))
    author: Mapped[\"User\"] = relationship(\"User\")
    lost: Mapped[\"Missing\"] = relationship(\"Missing\")
    cls: Mapped[\"User\"] = relationship(User)
";

    const MIGRATION: &str = "from alembic import op
import sqlalchemy as sa

revision = \"r1\"
down_revision = None

def upgrade():
    op.add_column(\"users\", sa.Column(\"name\", sa.String))
    op.create_table(\"brand_new\", sa.Column(\"id\", sa.Integer))
";

    fn blog() -> (WorkspaceState, Uri, Uri) {
        let state = WorkspaceState::new();
        let user = index(&state, "file:///p/user.py", USER);
        let post = index(&state, "file:///p/post.py", POST);
        (state, user, post)
    }

    // REQ-LNK-01 / REQ-LNK-02: FK string halves, relationship string; nothing for unresolved,
    // attribute-form FK, class-symbol relationship.
    #[test]
    fn req_lnk_01_02_fk_and_relationship_links() {
        let (state, _, post) = blog();
        let links = document_links(&post, &state);
        assert_eq!(links.len(), 4, "{links:?}");

        // FK table half → class line, column half → column line; 1-based fragments.
        assert_range(&links[0], span(POST, "\"users.id\"", "users"));
        assert_eq!(
            links[0].target.as_ref().map(|u| u.as_str()),
            Some("file:///p/user.py#L6")
        );
        assert_eq!(links[0].tooltip.as_deref(), Some("Open `User`"));
        assert_range(&links[1], (9, 61, 63));
        assert_eq!(
            links[1].target.as_ref().map(|u| u.as_str()),
            Some("file:///p/user.py#L8")
        );
        assert_eq!(links[1].tooltip.as_deref(), Some("Open `User.id`"));

        // FK with unknown column: the table half links to the class, the column half not at all.
        assert_range(&links[2], span(POST, "\"users.nope\"", "users"));
        assert_eq!(
            links[2].target.as_ref().map(|u| u.as_str()),
            Some("file:///p/user.py#L6")
        );
        assert_eq!(links[2].tooltip.as_deref(), Some("Open `User`"));

        // relationship("User") → class line.
        assert_range(&links[3], span(POST, "relationship(\"User\")", "User"));
        assert_eq!(
            links[3].target.as_ref().map(|u| u.as_str()),
            Some("file:///p/user.py#L6")
        );
        assert_eq!(links[3].tooltip.as_deref(), Some("Open `User`"));
    }

    // REQ-LNK-03: unresolved targets yield nothing; links never overlap.
    #[test]
    fn req_lnk_03_unresolved_yield_no_link_and_no_overlap() {
        let (state, _, post) = blog();
        let links = document_links(&post, &state);
        let ghost = span(POST, "\"ghosts.id\"", "ghosts.id");
        let missing = span(POST, "relationship(\"Missing\")", "Missing");
        assert!(links.iter().all(|l| l.range.start.line != ghost.0));
        assert!(links.iter().all(|l| l.range.start.line != missing.0));
        for w in links.windows(2) {
            assert!(
                (w[0].range.end.line, w[0].range.end.character)
                    <= (w[1].range.start.line, w[1].range.start.character)
            );
        }
        // Without the user model nothing resolves: no link for any site.
        let lonely = WorkspaceState::new();
        let post = index(&lonely, "file:///p/post.py", POST);
        assert!(document_links(&post, &lonely).is_empty());
    }

    // REQ-LNK-03: a self-referential FK links into its own file.
    #[test]
    fn req_lnk_03_same_file_target() {
        let state = WorkspaceState::new();
        let src = "from sqlalchemy import ForeignKey
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column

class Base(DeclarativeBase):
    pass

class Node(Base):
    __tablename__ = \"nodes\"
    id: Mapped[int] = mapped_column(primary_key=True)
    parent_id: Mapped[int] = mapped_column(ForeignKey(\"nodes.id\"))
";
        let uri = index(&state, "file:///p/node.py", src);
        let links = document_links(&uri, &state);
        assert_eq!(links.len(), 2);
        assert_range(&links[0], span(src, "\"nodes.id\"", "nodes"));
        assert_eq!(
            links[0].target.as_ref().map(|u| u.as_str()),
            Some("file:///p/node.py#L7")
        );
        assert_eq!(
            links[1].target.as_ref().map(|u| u.as_str()),
            Some("file:///p/node.py#L9")
        );
    }

    // REQ-LNK-01 site 3: op.* table strings in a migration link to the model's class line.
    #[test]
    fn req_lnk_01_op_table_links() {
        let (state, _, _) = blog();
        let mig = index(&state, "file:///p/versions/r1.py", MIGRATION);
        let links = document_links(&mig, &state);
        assert_eq!(
            links.len(),
            1,
            "create_table of an unknown table has no link"
        );
        assert_range(&links[0], span(MIGRATION, "add_column(\"users\"", "users"));
        assert_eq!(
            links[0].target.as_ref().map(|u| u.as_str()),
            Some("file:///p/user.py#L6")
        );
        assert_eq!(
            links[0].tooltip.as_deref(),
            Some("Open model `User` for table `users`")
        );
    }

    // REQ-LNK-04: lookalikes and `op.` outside a migration produce nothing; links follow edits.
    #[test]
    fn req_lnk_04_context_gating_and_fresh_after_edit() {
        let (state, _, _) = blog();
        let other = index(
            &state,
            "file:///p/other.py",
            "def foreign_key(x):\n    return x\n\nA = foreign_key(\"users.id\")\nop.add_column(\"users\", 1)\n",
        );
        assert!(document_links(&other, &state).is_empty());

        // Re-index the target with a leading blank line: the fragment follows.
        let post = index(&state, "file:///p/post.py", POST);
        index(&state, "file:///p/user.py", &format!("\n{USER}"));
        let links = document_links(&post, &state);
        assert_eq!(
            links[0].target.as_ref().map(|u| u.as_str()),
            Some("file:///p/user.py#L7")
        );
        assert_eq!(
            links[1].target.as_ref().map(|u| u.as_str()),
            Some("file:///p/user.py#L9")
        );
    }

    // REQ-LNK-03: ranges are byte columns (multi-byte identifier before the string).
    #[test]
    fn req_lnk_03_byte_columns_for_non_ascii() {
        let state = WorkspaceState::new();
        index(
            &state,
            "file:///p/cafe.py",
            "from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column

class Base(DeclarativeBase):
    pass

class Café(Base):
    __tablename__ = \"cafes\"
    id: Mapped[int] = mapped_column(primary_key=True)
",
        );
        let user = index(
            &state,
            "file:///p/ref.py",
            "from sqlalchemy import ForeignKey
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column

class Base(DeclarativeBase):
    pass

class Ref(Base):
    __tablename__ = \"refs\"
    id: Mapped[int] = mapped_column(primary_key=True)
    é_id: Mapped[int] = mapped_column(ForeignKey(\"cafes.id\"))
",
        );
        let links = document_links(&user, &state);
        assert_eq!(links.len(), 2);
        let (t, c) = (links[0].range, links[1].range);
        // 4 spaces + `é_id: Mapped[int] = mapped_column(ForeignKey("` = 50 chars, 51 bytes.
        assert_eq!(
            (t.start.line, t.start.character, t.end.character),
            (9, 51, 56)
        );
        assert_eq!(
            (c.start.line, c.start.character, c.end.character),
            (9, 57, 59)
        );
        assert_eq!(
            links[1].target.as_ref().map(|u| u.as_str()),
            Some("file:///p/cafe.py#L8")
        );
    }

    /// `(linked text, target)` of every link in `src`.
    fn sites(src: &str, links: &[DocumentLink]) -> Vec<(String, String)> {
        links
            .iter()
            .map(|l| {
                let line = src.lines().nth(l.range.start.line as usize).expect("line");
                let text = &line[l.range.start.character as usize..l.range.end.character as usize];
                let target = l.target.as_ref().map_or("", |u| u.as_str());
                (
                    text.to_string(),
                    target.rsplit('/').next().unwrap_or("").to_string(),
                )
            })
            .collect()
    }

    // Core `Table` FKs and `ForeignKeyConstraint` referred columns link per half; a dotted
    // relationship target links its class segment only.
    #[test]
    fn core_table_constraint_and_dotted_target_links() {
        let (state, _, _) = blog();
        let src = "from sqlalchemy import Column, ForeignKey, ForeignKeyConstraint, Table
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column, relationship

class Base(DeclarativeBase):
    pass

notes_users = Table(\"notes_users\", Base.metadata, Column(\"user_id\", ForeignKey(\"users.id\")))

class Note(Base):
    __tablename__ = \"notes\"
    __table_args__ = (ForeignKeyConstraint([\"user_id\"], [\"users.nope\"]),)
    id: Mapped[int] = mapped_column(primary_key=True)
    user_id: Mapped[int]
    user: Mapped[\"User\"] = relationship(\"models.user.User\")
";
        let uri = index(&state, "file:///p/note.py", src);
        let got = sites(src, &document_links(&uri, &state));
        let want = [
            ("users", "user.py#L6"),
            ("id", "user.py#L8"),
            ("users", "user.py#L6"),
            ("User", "user.py#L6"),
        ];
        assert_eq!(
            got,
            want.map(|(a, b)| (a.to_string(), b.to_string())),
            "unknown column `nope` has no link"
        );
    }

    // `op.create_foreign_key`: source and referent table strings both link.
    #[test]
    fn create_foreign_key_referent_table_links() {
        let (state, _, _) = blog();
        let src = "from alembic import op

revision = \"r2\"
down_revision = None

def upgrade():
    op.create_foreign_key(\"fk\", \"posts\", \"users\", [\"author_id\"], [\"id\"])
";
        let mig = index(&state, "file:///p/versions/r2.py", src);
        let got = sites(src, &document_links(&mig, &state));
        assert_eq!(
            got,
            [("posts", "post.py#L7"), ("users", "user.py#L6")]
                .map(|(a, b)| (a.to_string(), b.to_string()))
        );
    }
}
