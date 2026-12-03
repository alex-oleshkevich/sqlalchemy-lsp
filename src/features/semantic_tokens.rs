use tower_lsp_server::ls_types::{
    self, SemanticToken, SemanticTokenModifier, SemanticTokenType, SemanticTokensLegend, Uri,
};

use crate::{
    model::types::Range,
    query::{SiteKind, file_sites},
    state::WorkspaceState,
};

const TYPE_CLASS: u32 = 0;
const TYPE_TYPE: u32 = 1;
const TYPE_PROPERTY: u32 = 2;
const TYPE_VARIABLE: u32 = 3;
const TYPE_ENUM_MEMBER: u32 = 4;

const MOD_DECLARATION: u32 = 1;
const MOD_READONLY: u32 = 2;

/// A token in model coordinates (byte columns, single line).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AbsToken {
    pub range: Range,
    pub token_type: u32,
    pub modifiers: u32,
}

pub fn legend() -> SemanticTokensLegend {
    SemanticTokensLegend {
        token_types: vec![
            SemanticTokenType::CLASS,
            SemanticTokenType::TYPE,
            SemanticTokenType::PROPERTY,
            SemanticTokenType::VARIABLE,
            SemanticTokenType::ENUM_MEMBER,
        ],
        token_modifiers: vec![
            SemanticTokenModifier::DECLARATION,
            SemanticTokenModifier::READONLY,
        ],
    }
}

/// Tokens for resolved names inside string literals plus valid keywords; `None` when empty.
pub fn semantic_tokens(uri: &Uri, state: &WorkspaceState) -> Option<Vec<AbsToken>> {
    let tokens: Vec<AbsToken> = file_sites(uri, state)
        .into_iter()
        .filter(|s| {
            s.literal.is_some()
                && (s.target.is_some() || s.kind == SiteKind::Keyword)
                && s.range.start_line == s.range.end_line
        })
        .map(|s| {
            let (token_type, mut modifiers) = match s.kind {
                SiteKind::Model => (TYPE_CLASS, 0),
                SiteKind::Table => (TYPE_TYPE, 0),
                SiteKind::Column | SiteKind::Relationship => (TYPE_PROPERTY, 0),
                SiteKind::Revision => (TYPE_VARIABLE, MOD_READONLY),
                SiteKind::Keyword => (TYPE_ENUM_MEMBER, 0),
            };
            if s.declaration {
                modifiers |= MOD_DECLARATION;
            }
            AbsToken {
                range: s.range,
                token_type,
                modifiers,
            }
        })
        .collect();
    (!tokens.is_empty()).then_some(tokens)
}

/// LSP delta encoding. Input is in the client's position encoding; a sorted copy is encoded.
pub fn encode(tokens: &[(ls_types::Range, u32, u32)]) -> Vec<SemanticToken> {
    let mut sorted: Vec<&(ls_types::Range, u32, u32)> = tokens.iter().collect();
    sorted.sort_by_key(|t| (t.0.start.line, t.0.start.character));
    let (mut prev_line, mut prev_start) = (0, 0);
    sorted
        .into_iter()
        .map(|(r, token_type, modifiers)| {
            let delta_line = r.start.line - prev_line;
            let delta_start = if delta_line == 0 {
                r.start.character - prev_start
            } else {
                r.start.character
            };
            prev_line = r.start.line;
            prev_start = r.start.character;
            SemanticToken {
                delta_line,
                delta_start,
                length: r.end.character.saturating_sub(r.start.character),
                token_type: *token_type,
                token_modifiers_bitset: *modifiers,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ls_types::Position;

    fn parse(src: &str) -> tree_sitter::Tree {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .unwrap();
        parser.parse(src, None).unwrap()
    }

    fn index_py(state: &WorkspaceState, path: &str, src: &str) -> Uri {
        let tree = parse(src);
        let (models, mixins) =
            crate::parsing::extractor::extract_classes(src, &tree, &dashmap::DashMap::new());
        let u: Uri = path.parse().unwrap();
        state.file_sources.insert(u.clone(), src.to_string());
        state.update_file(&u, models);
        state.update_mixins(&u, mixins);
        state.update_facts(&u, crate::parsing::facts::extract_file_facts(src, &tree));
        u
    }

    fn index_mig(state: &WorkspaceState, path: &str, src: &str) -> Uri {
        let tree = parse(src);
        let mf = crate::alembic::extractor::extract_migration(src, &tree, None).unwrap();
        let u: Uri = path.parse().unwrap();
        state.file_sources.insert(u.clone(), src.to_string());
        state.update_migration(&u, mf);
        u
    }

    /// Range of `word` inside the first occurrence of `ctx` in `src`.
    fn at(src: &str, ctx: &str, word: &str) -> Range {
        let idx = src.find(ctx).expect("ctx in source") + ctx.find(word).expect("word in ctx");
        let line = src[..idx].matches('\n').count() as u32;
        let col = (idx - src[..idx].rfind('\n').map_or(0, |n| n + 1)) as u32;
        Range {
            start_line: line,
            start_col: col,
            end_line: line,
            end_col: col + word.len() as u32,
        }
    }

    fn tok(tokens: &[AbsToken], r: Range) -> Option<(u32, u32)> {
        tokens
            .iter()
            .find(|t| t.range == r)
            .map(|t| (t.token_type, t.modifiers))
    }

    const MODELS: &str = r#"from sqlalchemy import ForeignKey
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column, relationship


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
    author: Mapped[int] = relationship(
        "User",
        cascade="all, delete-orphan",
    )
"#;

    #[test]
    fn req_sem_02_legend_order() {
        let l = legend();
        let types: Vec<&str> = l.token_types.iter().map(|t| t.as_str()).collect();
        assert_eq!(
            types,
            ["class", "type", "property", "variable", "enumMember"]
        );
        let mods: Vec<&str> = l.token_modifiers.iter().map(|t| t.as_str()).collect();
        assert_eq!(mods, ["declaration", "readonly"]);
    }

    #[test]
    fn req_sem_03_fk_string_halves_get_type_and_property_tokens() {
        let state = WorkspaceState::new();
        let u = index_py(&state, "file:///m/models.py", MODELS);
        let tokens = semantic_tokens(&u, &state).unwrap();
        let ctx = "ForeignKey(\"users.id\")";
        assert_eq!(tok(&tokens, at(MODELS, ctx, "users")), Some((1, 0)));
        assert_eq!(tok(&tokens, at(MODELS, ctx, "id")), Some((2, 0)));
    }

    #[test]
    fn req_sem_04_unresolved_fk_gets_no_tokens() {
        let state = WorkspaceState::new();
        let u = index_py(&state, "file:///m/models.py", MODELS);
        let tokens = semantic_tokens(&u, &state).unwrap();
        let ctx = "ForeignKey(\"ghosts.id\")";
        assert_eq!(tok(&tokens, at(MODELS, ctx, "ghosts")), None);
        assert_eq!(tok(&tokens, at(MODELS, ctx, "id")), None);
    }

    #[test]
    fn req_sem_04_cascade_tokens_are_enum_members() {
        let state = WorkspaceState::new();
        let u = index_py(&state, "file:///m/models.py", MODELS);
        let tokens = semantic_tokens(&u, &state).unwrap();
        let ctx = "cascade=\"all, delete-orphan\"";
        assert_eq!(tok(&tokens, at(MODELS, ctx, "all")), Some((4, 0)));
        assert_eq!(tok(&tokens, at(MODELS, ctx, "delete-orphan")), Some((4, 0)));
        assert_eq!(tokens.iter().filter(|t| t.token_type == 4).count(), 2);
    }

    #[test]
    fn req_sem_02_tablename_is_type_declaration() {
        let state = WorkspaceState::new();
        let u = index_py(&state, "file:///m/models.py", MODELS);
        let tokens = semantic_tokens(&u, &state).unwrap();
        let ctx = "__tablename__ = \"users\"";
        assert_eq!(tok(&tokens, at(MODELS, ctx, "users")), Some((1, 1)));
    }

    #[test]
    fn req_sem_03_identifier_sites_get_no_tokens() {
        let state = WorkspaceState::new();
        let u = index_py(&state, "file:///m/models.py", MODELS);
        let tokens = semantic_tokens(&u, &state).unwrap();
        assert_eq!(tok(&tokens, at(MODELS, "class User(", "User")), None);
        assert_eq!(tok(&tokens, at(MODELS, "    author: ", "author")), None);
    }

    #[test]
    fn req_sem_02_migration_revisions_are_readonly_variables() {
        let r0 = "from alembic import op\n\nrevision = \"r0\"\ndown_revision = None\n";
        let r1 = "from alembic import op\n\nrevision = \"r1\"\ndown_revision = \"r0\"\n";
        let state = WorkspaceState::new();
        index_mig(&state, "file:///v/r0.py", r0);
        let u = index_mig(&state, "file:///v/r1.py", r1);
        let tokens = semantic_tokens(&u, &state).unwrap();
        assert_eq!(
            tok(&tokens, at(r1, "down_revision = \"r0\"", "r0")),
            Some((3, 2))
        );
        assert_eq!(
            tok(&tokens, at(r1, "revision = \"r1\"", "r1")),
            Some((3, 3))
        );
    }

    #[test]
    fn req_sem_03_plain_file_yields_none() {
        let state = WorkspaceState::new();
        let u = index_py(&state, "file:///m/plain.py", "x = 1\n");
        assert_eq!(semantic_tokens(&u, &state), None);
    }

    fn lr(l: u32, s: u32, e: u32) -> ls_types::Range {
        ls_types::Range {
            start: Position::new(l, s),
            end: Position::new(l, e),
        }
    }

    #[test]
    fn req_sem_05_encode_deltas_and_sorts() {
        let out = encode(&[
            (lr(3, 4, 6), 2, 0),
            (lr(1, 10, 15), 1, 1),
            (lr(1, 16, 18), 2, 0),
        ]);
        let flat: Vec<(u32, u32, u32, u32, u32)> = out
            .iter()
            .map(|t| {
                (
                    t.delta_line,
                    t.delta_start,
                    t.length,
                    t.token_type,
                    t.token_modifiers_bitset,
                )
            })
            .collect();
        assert_eq!(flat, [(1, 10, 5, 1, 1), (0, 6, 2, 2, 0), (2, 4, 2, 2, 0)]);
    }
}
