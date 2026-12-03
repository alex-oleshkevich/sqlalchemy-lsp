//! `textDocument/codeLens` + `codeLens/resolve` (F18). `code_lenses` returns unresolved lenses
//! (`data`, no `command`) from the file's own facts; `resolve_code_lens` counts from the live
//! index. Ranges are byte columns; the command arguments carry byte-column positions too, which
//! the server converts to the client encoding.

use serde_json::{Value, json};
use tower_lsp_server::ls_types::{CodeLens, Command, Location, Position, Range, Uri};

use crate::{
    alembic::DownRevision,
    model::types::{ForeignKeyRef, Range as ByteRange},
    state::WorkspaceState,
};

/// De-facto client command that shows a reference list (F18 REQ-LENS-03/04).
pub const SHOW_REFERENCES: &str = "editor.action.showReferences";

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

/// One unresolved lens per model class and per migration `revision` literal in `uri`.
pub fn code_lenses(uri: &Uri, state: &WorkspaceState) -> Vec<CodeLens> {
    let mut out = Vec::new();
    if let Some(models) = state.file_models.get(uri) {
        for m in models.iter() {
            out.push(CodeLens {
                range: lsp_range(m.name_range),
                command: None,
                data: Some(json!({ "kind": "model", "uri": uri.as_str(), "name": m.name })),
            });
        }
    }
    if let Some(mf) = state.migration_files.get(uri) {
        if let (Some(rev), Some(range)) = (&mf.revision, mf.revision_range) {
            out.push(CodeLens {
                range: lsp_range(range),
                command: None,
                data: Some(json!({ "kind": "revision", "uri": uri.as_str(), "name": rev })),
            });
        }
    }
    out
}

/// Fill the lens command from the live index. A vanished model or revision (or malformed
/// `data`) returns the lens unchanged, without a command. The lens `range` is never touched.
pub fn resolve_code_lens(mut lens: CodeLens, state: &WorkspaceState) -> CodeLens {
    let command = lens.data.as_ref().and_then(|data| {
        let uri = data.get("uri")?.as_str()?.parse::<Uri>().ok()?;
        let name = data.get("name")?.as_str()?;
        match data.get("kind")?.as_str()? {
            "model" => model_command(&uri, name, state),
            "revision" => revision_command(&uri, name, state),
            _ => None,
        }
    });
    if command.is_some() {
        lens.command = command;
    }
    lens
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn sort_dedup(locs: &mut Vec<Location>) {
    locs.sort_by(|a, b| {
        (a.uri.as_str(), a.range.start.line, a.range.start.character).cmp(&(
            b.uri.as_str(),
            b.range.start.line,
            b.range.start.character,
        ))
    });
    locs.dedup();
}

fn show_references(title: String, uri: &Uri, at: ByteRange, locs: Vec<Location>) -> Command {
    let position = Position {
        line: at.start_line,
        character: at.start_col,
    };
    Command {
        title,
        command: SHOW_REFERENCES.to_string(),
        arguments: Some(vec![
            json!(uri.as_str()),
            json!(position),
            Value::Array(locs.iter().map(|l| json!(l)).collect()),
        ]),
    }
}

fn model_command(uri: &Uri, name: &str, state: &WorkspaceState) -> Option<Command> {
    let (table, rel_count, name_range) = {
        let models = state.file_models.get(uri)?;
        let m = models.iter().find(|m| m.name == name)?;
        (m.table_name.clone(), m.relationships.len(), m.name_range)
    };

    // One pass over the workspace; no map guard is held while resolving through `state`.
    let mut fks: Vec<(Uri, ForeignKeyRef)> = Vec::new();
    let mut locs: Vec<Location> = Vec::new();
    for entry in state.file_models.iter() {
        let file = entry.key();
        for m in entry.value() {
            for col in m.all_columns() {
                if let Some(fk) = &col.foreign_key {
                    fks.push((
                        col.origin.clone().unwrap_or_else(|| file.clone()),
                        fk.clone(),
                    ));
                }
            }
            for rel in m
                .relationships
                .values()
                .chain(m.inherited.relationships.values())
            {
                if rel.target_model == name {
                    locs.push(Location {
                        uri: rel.origin.clone().unwrap_or_else(|| file.clone()),
                        range: lsp_range(rel.target_range.unwrap_or(rel.name_range)),
                    });
                }
            }
            if m.bases.iter().any(|b| b == name) {
                locs.push(Location {
                    uri: file.clone(),
                    range: lsp_range(m.name_range),
                });
            }
        }
    }
    let mut fk_locs: Vec<Location> = fks
        .into_iter()
        .filter(|(_, fk)| {
            state
                .resolve_fk_target(fk)
                .is_some_and(|(_, tm, _)| tm.name == name)
        })
        .map(|(u, fk)| Location {
            uri: u,
            range: lsp_range(fk.halves.map_or(fk.range, |(table, _)| table)),
        })
        .collect();
    sort_dedup(&mut fk_locs);
    let fk_in = fk_locs.len();
    locs.extend(fk_locs);

    // Migrations naming the model's table: distinct files, every mention a location.
    let mut migrations = 0usize;
    if let Some(table) = table.as_deref() {
        for entry in state.migration_files.iter() {
            let mut hit = false;
            for t in entry
                .value()
                .op_calls
                .iter()
                .filter_map(|c| c.table_name.as_ref())
            {
                if t.name == table {
                    hit = true;
                    locs.push(Location {
                        uri: entry.key().clone(),
                        range: lsp_range(t.range),
                    });
                }
            }
            migrations += usize::from(hit);
        }
    }
    sort_dedup(&mut locs);

    let mut title = format!(
        "{} in · {}",
        plural(fk_in, "FK", "FKs"),
        plural(rel_count, "relationship", "relationships")
    );
    if !state.migration_files.is_empty() {
        title.push_str(" · ");
        title.push_str(&plural(migrations, "migration", "migrations"));
    }
    Some(show_references(title, uri, name_range, locs))
}

fn revision_command(uri: &Uri, id: &str, state: &WorkspaceState) -> Option<Command> {
    let at = {
        let mf = state.migration_files.get(uri)?;
        if mf.revision.as_deref() != Some(id) {
            return None;
        }
        mf.revision_range?
    };
    let mut children = 0usize;
    let mut locs = Vec::new();
    for entry in state.migration_files.iter() {
        let mf = entry.value();
        let names_id = match &mf.down_revision {
            DownRevision::None => false,
            DownRevision::Single(s) => s == id,
            DownRevision::Multiple(v) => v.iter().any(|s| s == id),
        };
        if !names_id {
            continue;
        }
        children += 1;
        for r in mf.down_revision_refs.iter().filter(|r| r.id == id) {
            locs.push(Location {
                uri: entry.key().clone(),
                range: lsp_range(r.range),
            });
        }
    }
    sort_dedup(&mut locs);
    let title = match children {
        0 => "head".to_string(),
        n => plural(n, "child", "children"),
    };
    Some(show_references(title, uri, at, locs))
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
        if src.contains("alembic") {
            if let Some(mf) = extract_migration(src, &tree, None) {
                state.update_migration(&uri, mf);
            }
        }
        uri
    }

    const USER: &str =
        "from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column, relationship

class Base(DeclarativeBase):
    pass

class User(Base):
    __tablename__ = \"users\"
    id: Mapped[int] = mapped_column(primary_key=True)
    posts: Mapped[list[\"Post\"]] = relationship(\"Post\")

class TimestampMixin:
    created: Mapped[int] = mapped_column()
";

    const POST: &str = "from sqlalchemy import ForeignKey
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column, relationship

class Base(DeclarativeBase):
    pass

class Post(Base):
    __tablename__ = \"posts\"
    id: Mapped[int] = mapped_column(primary_key=True)
    author_id: Mapped[int] = mapped_column(ForeignKey(\"users.id\"))
    author: Mapped[\"User\"] = relationship(\"User\")
";

    fn migration(rev: &str, down: &str, extra: &str, body: &str) -> String {
        format!(
            "from alembic import op
import sqlalchemy as sa

revision = \"{rev}\"
down_revision = {down}
{extra}
def upgrade():
{body}
"
        )
    }

    /// users: m1 (two calls) + m3; posts: m2. r1 has children r2 and r3; r2 is a head even
    /// though r3 lists it in `depends_on`.
    fn blog() -> (WorkspaceState, Uri, Uri, [Uri; 3]) {
        let state = WorkspaceState::new();
        let user = index(&state, "file:///p/user.py", USER);
        let post = index(&state, "file:///p/post.py", POST);
        let m1 = index(
            &state,
            "file:///p/versions/r1.py",
            &migration(
                "r1",
                "None",
                "",
                "    op.add_column(\"users\", sa.Column(\"a\", sa.Integer))\n    op.drop_column(\"users\", \"b\")",
            ),
        );
        let m2 = index(
            &state,
            "file:///p/versions/r2.py",
            &migration(
                "r2",
                "\"r1\"",
                "",
                "    op.add_column(\"posts\", sa.Column(\"a\", sa.Integer))",
            ),
        );
        let m3 = index(
            &state,
            "file:///p/versions/r3.py",
            &migration(
                "r3",
                "\"r1\"",
                "depends_on = \"r2\"\n",
                "    op.drop_table(\"users\")",
            ),
        );
        (state, user, post, [m1, m2, m3])
    }

    fn title(lens: &CodeLens) -> Option<&str> {
        lens.command.as_ref().map(|c| c.title.as_str())
    }

    fn lens_for(state: &WorkspaceState, uri: &Uri, name: &str) -> CodeLens {
        code_lenses(uri, state)
            .into_iter()
            .find(|l| l.data.as_ref().and_then(|d| d["name"].as_str()) == Some(name))
            .expect("lens")
    }

    // REQ-LENS-01: unresolved lenses with data, no command; none for mixins.
    #[test]
    fn req_lens_01_lists_unresolved_lenses() {
        let (state, user, _, [m1, ..]) = blog();
        let lenses = code_lenses(&user, &state);
        assert_eq!(
            lenses.len(),
            1,
            "mixins and the declarative base get no lens"
        );
        let l = &lenses[0];
        assert!(l.command.is_none());
        assert_eq!(
            l.range,
            lsp_range(ByteRange {
                start_line: 5,
                start_col: 6,
                end_line: 5,
                end_col: 10,
            })
        );
        assert_eq!(
            l.data,
            Some(json!({ "kind": "model", "uri": "file:///p/user.py", "name": "User" }))
        );

        let lenses = code_lenses(&m1, &state);
        assert_eq!(lenses.len(), 1);
        assert!(lenses[0].command.is_none());
        // `revision = "r1"` is line 3; the literal spans columns 11..15.
        assert_eq!(
            lenses[0].range.start,
            Position {
                line: 3,
                character: 11
            }
        );
        assert_eq!(
            lenses[0].range.end,
            Position {
                line: 3,
                character: 15
            }
        );
        assert_eq!(
            lenses[0].data,
            Some(json!({ "kind": "revision", "uri": m1.as_str(), "name": "r1" }))
        );

        // A file with neither has no lenses.
        let other = index(&state, "file:///p/plain.py", "x = 1\n");
        assert!(code_lenses(&other, &state).is_empty());
    }

    // REQ-LENS-02: counts, pluralisation, one migration per file.
    #[test]
    fn req_lens_02_model_titles() {
        let (state, user, post, _) = blog();
        let u = resolve_code_lens(lens_for(&state, &user, "User"), &state);
        assert_eq!(title(&u), Some("1 FK in · 1 relationship · 2 migrations"));
        let p = resolve_code_lens(lens_for(&state, &post, "Post"), &state);
        assert_eq!(title(&p), Some("0 FKs in · 1 relationship · 1 migration"));
    }

    #[test]
    fn req_lens_02_plural_relationships_and_no_migrations_segment() {
        let state = WorkspaceState::new();
        let user = index(&state, "file:///p/user.py", USER);
        index(&state, "file:///p/post.py", POST);
        // No migration files: the K segment is omitted.
        let u = resolve_code_lens(lens_for(&state, &user, "User"), &state);
        assert_eq!(title(&u), Some("1 FK in · 1 relationship"));
        // A model with no table shows 0 FKs in and 0 migrations (when migrations exist).
        let (state, _, post, _) = blog();
        if let Some(mut models) = state.file_models.get_mut(&post) {
            models[0].table_name = None;
        }
        let p = resolve_code_lens(lens_for(&state, &post, "Post"), &state);
        assert_eq!(title(&p), Some("0 FKs in · 1 relationship · 0 migrations"));
    }

    // REQ-LENS-03: showReferences with FK + relationship target + op.* locations.
    #[test]
    fn req_lens_03_model_command_locations() {
        let (state, user, _, _) = blog();
        let lens = resolve_code_lens(lens_for(&state, &user, "User"), &state);
        let cmd = lens.command.expect("command");
        assert_eq!(cmd.command, "editor.action.showReferences");
        let args = cmd.arguments.expect("arguments");
        assert_eq!(args[0], json!("file:///p/user.py"));
        assert_eq!(args[1], json!({ "line": 5, "character": 6 }));
        let locs: Vec<Location> = serde_json::from_value(args[2].clone()).expect("locations");
        // 1 FK + 1 relationship target + 3 op.* mentions (r1 x2, r3 x1).
        assert_eq!(locs.len(), 5, "{locs:?}");
        let post_locs: Vec<_> = locs
            .iter()
            .filter(|l| l.uri.as_str() == "file:///p/post.py")
            .collect();
        assert_eq!(post_locs.len(), 2);
        let ops: Vec<_> = locs
            .iter()
            .filter(|l| l.uri.as_str().contains("versions"))
            .collect();
        assert_eq!(ops.len(), 3);

        // All counts zero: command still set with empty locations.
        let lonely = WorkspaceState::new();
        let u = index(
            &lonely,
            "file:///p/solo.py",
            &USER.replace("Post", "Nothing"),
        );
        let lens = resolve_code_lens(lens_for(&lonely, &u, "User"), &lonely);
        let cmd = lens.command.expect("command even for zero counts");
        assert_eq!(cmd.arguments.expect("args")[2], json!([]));
    }

    // REQ-LENS-04: head / child / children; depends_on ignored.
    #[test]
    fn req_lens_04_revision_titles() {
        let (state, _, _, [m1, m2, m3]) = blog();
        let r1 = resolve_code_lens(lens_for(&state, &m1, "r1"), &state);
        assert_eq!(title(&r1), Some("2 children"));
        let args = r1
            .command
            .as_ref()
            .and_then(|c| c.arguments.clone())
            .expect("args");
        let locs: Vec<Location> = serde_json::from_value(args[2].clone()).expect("locations");
        assert_eq!(locs.len(), 2);
        assert_eq!(locs[0].uri, m2);
        assert_eq!(locs[1].uri, m3);
        // `down_revision = "r1"` is line 4; content columns 17..19.
        assert_eq!(
            locs[0].range.start,
            Position {
                line: 4,
                character: 17
            }
        );
        assert_eq!(
            locs[0].range.end,
            Position {
                line: 4,
                character: 19
            }
        );

        // r2 is only named by r3's depends_on → still head, empty locations.
        let r2 = resolve_code_lens(lens_for(&state, &m2, "r2"), &state);
        assert_eq!(title(&r2), Some("head"));
        assert_eq!(
            r2.command.and_then(|c| c.arguments).map(|a| a[2].clone()),
            Some(json!([]))
        );

        // One child.
        state.remove_file(&m3);
        let r1 = resolve_code_lens(lens_for(&state, &m1, "r1"), &state);
        assert_eq!(title(&r1), Some("1 child"));
    }

    // REQ-LENS-05: resolve reads the live index; a vanished target leaves the lens unchanged.
    #[test]
    fn req_lens_05_live_index_and_vanished_target() {
        let (state, user, post, [m1, ..]) = blog();
        let user_lens = lens_for(&state, &user, "User");
        assert_eq!(
            title(&resolve_code_lens(user_lens.clone(), &state)),
            Some("1 FK in · 1 relationship · 2 migrations")
        );
        // Drop the only FK to users: the same lens now resolves lower.
        state.remove_file(&post);
        assert_eq!(
            title(&resolve_code_lens(user_lens.clone(), &state)),
            Some("0 FKs in · 1 relationship · 2 migrations")
        );
        // The model disappears: unchanged lens, no command.
        state.remove_file(&user);
        let gone = resolve_code_lens(user_lens.clone(), &state);
        assert!(gone.command.is_none());
        assert_eq!(gone.range, user_lens.range);
        assert_eq!(gone.data, user_lens.data);

        // A revision that no longer matches the file's revision.
        let mut rev = lens_for(&state, &m1, "r1");
        rev.data = Some(json!({ "kind": "revision", "uri": m1.as_str(), "name": "renamed" }));
        assert!(resolve_code_lens(rev, &state).command.is_none());
        // Malformed data is also left alone.
        let junk = CodeLens {
            range: Range::default(),
            command: None,
            data: Some(json!({ "kind": "nope" })),
        };
        assert!(resolve_code_lens(junk, &state).command.is_none());
    }

    // REQ-LENS-01 + §10: multi-byte class names give byte-column ranges.
    #[test]
    fn req_lens_01_byte_columns_for_non_ascii_names() {
        let state = WorkspaceState::new();
        let uri = index(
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
        let lenses = code_lenses(&uri, &state);
        assert_eq!(lenses.len(), 1);
        assert_eq!(
            lenses[0].range.start,
            Position {
                line: 5,
                character: 6
            }
        );
        // `Café` is 5 bytes.
        assert_eq!(
            lenses[0].range.end,
            Position {
                line: 5,
                character: 11
            }
        );
    }
}
