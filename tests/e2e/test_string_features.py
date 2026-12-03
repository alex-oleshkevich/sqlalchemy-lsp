"""E2E journeys for the string-site features F22-F25.

F22 semantic tokens (opt-in), F23 document highlight, F24 selection range and
F25 type hierarchy (opt-in), each driven through the live server.  The tests are
named after the E2E rows of their specs (§12 of each feature spec).  Constructs
the ``clean_blog`` fixture lacks (a cascade string, an unresolved FK, a mixin)
are supplied as in-memory documents opened under the fixture root.
"""

import pathlib
import shutil

import pytest_lsp
from lsprotocol import types
from pytest_lsp import ClientServerConfig, LanguageClient

from conftest import (
    _FIXTURES_DIR,
    _SERVER_BIN,
    _capabilities,
    read_fixture,
    wait_for_uri_diagnostics,
    wait_until_async,
    workspace_uri,
)

# Token legend (F22 REQ-SEM-02): indices into token_types, bits of modifiers.
T_CLASS, T_TYPE, T_PROPERTY, T_VARIABLE, T_ENUM_MEMBER = range(5)
M_DECLARATION, M_READONLY = 1, 2


# ── Fixture: a session with the opt-in features enabled ──────────────────────

@pytest_lsp.fixture(
    config=ClientServerConfig(server_command=[str(_SERVER_BIN), "lsp"]),
)
async def opt_client(lsp_client: LanguageClient, tmp_path: pathlib.Path):
    """Session initialized with ``semanticTokens`` and ``typeHierarchy`` on."""
    workspace = tmp_path / "workspace"
    shutil.copytree(_FIXTURES_DIR / "clean_blog", workspace)
    root_uri = workspace.as_uri()
    lsp_client.init_result = await lsp_client.initialize_session(
        types.InitializeParams(
            capabilities=_capabilities(),
            root_uri=root_uri,
            workspace_folders=[types.WorkspaceFolder(uri=root_uri, name="workspace")],
            initialization_options={"semanticTokens": True, "typeHierarchy": True},
        )
    )
    yield
    await lsp_client.shutdown_session()


# ── Helpers ───────────────────────────────────────────────────────────────────

def _pos(text: str, needle: str, occurrence: int = 1, offset: int = 0) -> types.Position:
    """Position of the nth ``needle`` in ``text``, shifted ``offset`` columns."""
    idx = -1
    for _ in range(occurrence):
        idx = text.find(needle, idx + 1)
        if idx < 0:
            raise ValueError(f"{needle!r} (occurrence {occurrence}) not in text")
    line = text[:idx].count("\n")
    col = idx - text[:idx].rfind("\n") - 1 + offset
    return types.Position(line=line, character=col)


def _rng(text: str, needle: str, occurrence: int = 1, offset: int = 0, length: int | None = None):
    """Range of ``length`` (default: all of ``needle``) at ``needle``'s position."""
    start = _pos(text, needle, occurrence, offset)
    n = len(needle) if length is None else length
    return types.Range(
        start=start, end=types.Position(line=start.line, character=start.character + n)
    )


def _tuple(r: types.Range):
    return (r.start.line, r.start.character, r.end.line, r.end.character)


async def _open(client: LanguageClient, uri: str, text: str) -> None:
    client.text_document_did_open(
        types.DidOpenTextDocumentParams(
            text_document=types.TextDocumentItem(
                uri=uri, language_id="python", version=1, text=text
            )
        )
    )
    await wait_for_uri_diagnostics(client, uri)


def _decode_tokens(data: list[int]) -> list[tuple[int, int, int, int, int]]:
    """Delta-decode into ``(line, start, length, type, modifiers)`` tuples."""
    assert len(data) % 5 == 0
    out, line, col = [], 0, 0
    for i in range(0, len(data), 5):
        d_line, d_start, length, ttype, mods = data[i : i + 5]
        line += d_line
        col = d_start if d_line else col + d_start
        out.append((line, col, length, ttype, mods))
    return out


async def _tokens(client: LanguageClient, uri: str, want: set | None = None):
    """Decoded tokens for ``uri``; polls until ``want`` (a subset) is present."""

    async def fetch():
        res = await client.text_document_semantic_tokens_full_async(
            types.SemanticTokensParams(text_document=types.TextDocumentIdentifier(uri=uri))
        )
        return None if res is None else _decode_tokens(res.data)

    if want is None:
        return await fetch()
    return await wait_until_async(
        fetch, lambda toks: toks is not None and want <= set(toks)
    )


def _tok(text: str, needle: str, occurrence: int, offset: int, length: int, ttype: int, mods: int = 0):
    p = _pos(text, needle, occurrence, offset)
    return (p.line, p.character, length, ttype, mods)


async def _highlights(client: LanguageClient, uri: str, pos: types.Position):
    return await client.text_document_document_highlight_async(
        types.DocumentHighlightParams(
            text_document=types.TextDocumentIdentifier(uri=uri), position=pos
        )
    )


async def _selection(client: LanguageClient, uri: str, positions: list[types.Position], ok=None):
    """Selection ranges; polls until non-null (and ``ok(result)``, when given)."""

    async def fetch():
        return await client.text_document_selection_range_async(
            types.SelectionRangeParams(
                text_document=types.TextDocumentIdentifier(uri=uri), positions=positions
            )
        )

    return await wait_until_async(
        fetch, lambda r: r is not None and (ok is None or ok(r))
    )


def _chain(sel: types.SelectionRange) -> list[tuple[int, int, int, int]]:
    """Ranges of a selection chain, innermost first."""
    out = []
    while sel is not None:
        out.append(_tuple(sel.range))
        sel = sel.parent
    return out


def _strictly_contains(outer, inner) -> bool:
    o_start, i_start = outer[:2], inner[:2]
    o_end, i_end = outer[2:], inner[2:]
    return o_start <= i_start and i_end <= o_end and outer != inner


_POST_WITH_CASCADE_REPLACE = (
    'relationship("Comment", back_populates="post")',
    'relationship("Comment", back_populates="post", cascade="all, delete-orphan")',
)

_MIXINS_SRC = '''\
from sqlalchemy import Integer
from sqlalchemy.orm import Mapped, mapped_column


class TimestampMixin:
    created_at: Mapped[int] = mapped_column(Integer)
'''

_NOTE_SRC = '''\
from sqlalchemy import Integer
from sqlalchemy.orm import Mapped, mapped_column

from .base import Base
from .mixins import TimestampMixin


class Note(Base, TimestampMixin):
    __tablename__ = "notes"

    id: Mapped[int] = mapped_column(Integer, primary_key=True)
'''


def _post_with_mixin(text: str) -> str:
    text = text.replace(
        "from .base import Base\n",
        "from .base import Base\nfrom .mixins import TimestampMixin\n",
    )
    assert "class Post(Base):" in text
    return text.replace("class Post(Base):", "class Post(Base, TimestampMixin):")


# ── F22 semantic tokens ───────────────────────────────────────────────────────

async def test_f22_e2e_01_tokens_on_fk_string(opt_client: LanguageClient, tmp_path):
    """F22 E2E-01: `initialize` with `{"semanticTokens": true}`; request tokens
    for `post.py` — FK halves, relationship target, `back_populates`, cascade
    tokens."""
    client = opt_client
    uri = workspace_uri(tmp_path, "models", "post.py")
    old, new = _POST_WITH_CASCADE_REPLACE
    text = read_fixture("clean_blog", "models", "post.py").replace(old, new)
    assert new in text
    await _open(client, uri, text)

    caps = client.init_result.capabilities.semantic_tokens_provider
    assert list(caps.legend.token_types) == [
        "class", "type", "property", "variable", "enumMember",
    ]

    want = {
        # ForeignKey("users.id"): table half `users` -> type, column half `id` -> property
        _tok(text, "users.id", 1, 0, 5, T_TYPE),
        _tok(text, "users.id", 1, 6, 2, T_PROPERTY),
        # relationship("User") target -> class
        _tok(text, 'relationship("User"', 1, len('relationship("'), 4, T_CLASS),
        # back_populates="posts" -> property
        _tok(text, 'back_populates="posts"', 1, len('back_populates="'), 5, T_PROPERTY),
        # cascade="all, delete-orphan" -> enumMember for both keywords
        _tok(text, 'cascade="all', 1, len('cascade="'), 3, T_ENUM_MEMBER),
        _tok(text, "delete-orphan", 1, 0, 13, T_ENUM_MEMBER),
        # Mapped["User"] annotation string -> class
        _tok(text, 'Mapped["User"]', 1, len('Mapped["'), 4, T_CLASS),
    }
    tokens = await _tokens(client, uri, want)
    assert want <= set(tokens)
    # Decoded stream is sorted by position.
    assert tokens == sorted(tokens, key=lambda t: (t[0], t[1]))
    # No token lies outside a string: every one starts after some opening quote.
    lines = text.split("\n")
    for line, col, length, _, _ in tokens:
        assert '"' in lines[line][:col], (line, col, lines[line])


async def test_f22_e2e_02_no_provider_without_opt_in(client: LanguageClient):
    """F22 E2E-02: `initialize` without options — no `semanticTokensProvider`
    in the result."""
    assert client.init_result.capabilities.semantic_tokens_provider is None


async def test_f22_e2e_03_tokens_for_migration(opt_client: LanguageClient, tmp_path):
    """F22 E2E-03: request tokens for a migration — table, column, and revision
    tokens."""
    client = opt_client
    name = "b2c3d4e5_add_posts.py"
    uri = workspace_uri(tmp_path, "migrations", "versions", name)
    text = read_fixture("clean_blog", "migrations", "versions", name)
    await _open(client, uri, text)

    want = {
        # own revision: variable + readonly + declaration
        _tok(text, 'revision = "b2c3d4e5"', 1, len('revision = "'), 8, T_VARIABLE,
             M_READONLY | M_DECLARATION),
        # down_revision member: variable + readonly
        _tok(text, 'down_revision = "a1b2c3d4"', 1, len('down_revision = "'), 8, T_VARIABLE,
             M_READONLY),
    }
    tokens = await _tokens(client, uri, want)
    assert want <= set(tokens)

    # op.create_table("tags", ...) -> table string is a `type` token
    tags = _pos(text, '"tags"', 1, 1)
    assert any(t[:3] == (tags.line, tags.character, 4) and t[3] == T_TYPE for t in tokens)
    # sa.Column("title", ...) inside create_table("posts") -> column string is a `property`
    title = _pos(text, '"title"', 1, 1)
    assert any(t[:3] == (title.line, title.character, 5) and t[3] == T_PROPERTY for t in tokens)
    # ForeignKey("users.id") in the migration: both halves resolve
    fk = _pos(text, "users.id", 1)
    assert any(t[:3] == (fk.line, fk.character, 5) and t[3] == T_TYPE for t in tokens)
    assert any(t[:3] == (fk.line, fk.character + 6, 2) and t[3] == T_PROPERTY for t in tokens)


async def test_f22_e2e_04_plain_python_file_null(opt_client: LanguageClient, tmp_path):
    """F22 E2E-04: request tokens for a plain Python file — `null`."""
    client = opt_client
    uri = workspace_uri(tmp_path, "models", "plain_helpers.py")
    await _open(client, uri, 'def greet(name):\n    return "hello " + name\n')
    result = await client.text_document_semantic_tokens_full_async(
        types.SemanticTokensParams(text_document=types.TextDocumentIdentifier(uri=uri))
    )
    assert result is None


# ── F23 document highlight ────────────────────────────────────────────────────

async def test_f23_e2e_01_highlight_at_fk_table_half(client: LanguageClient, tmp_path):
    """F23 E2E-01: highlight at `"users"` in `post.py` — FK half and
    `Mapped["User"]` highlighted."""
    uri = workspace_uri(tmp_path, "models", "post.py")
    text = read_fixture("clean_blog", "models", "post.py")
    await _open(client, uri, text)

    caret = _pos(text, "users.id", 1, 1)

    async def fetch():
        return await _highlights(client, uri, caret)

    result = await wait_until_async(fetch, lambda r: r is not None)
    got = [(_tuple(h.range), h.kind) for h in result]
    read = types.DocumentHighlightKind.Read
    fk = _tuple(_rng(text, "users.id", 1, length=5))
    mapped = _tuple(_rng(text, 'Mapped["User"]', 1, offset=len('Mapped["'), length=4))
    rel = _tuple(_rng(text, 'relationship("User"', 1, offset=len('relationship("'), length=4))
    assert (fk, read) in got
    assert (mapped, read) in got
    # REQ-HLT-03: the relationship target has the same Model target.
    assert (rel, read) in got
    assert len(got) == len(set(r for r, _ in got)) == 3
    assert [r for r, _ in got] == sorted(r for r, _ in got)


async def test_f23_e2e_02_highlight_on_plain_identifier_null(
    client: LanguageClient, tmp_path
):
    """F23 E2E-02: highlight at a plain identifier — `null`."""
    uri = workspace_uri(tmp_path, "models", "post.py")
    text = read_fixture("clean_blog", "models", "post.py")
    await _open(client, uri, text)
    # `Mapped` in the import line is plain Python, not a site.
    result = await _highlights(client, uri, _pos(text, "import Mapped", 1, len("import ")))
    assert result is None


async def test_f23_e2e_03_highlight_on_unresolved_fk_null(
    client: LanguageClient, tmp_path
):
    """F23 E2E-03: highlight at an unresolved FK string — `null`."""
    uri = workspace_uri(tmp_path, "models", "ghost.py")
    text = '''\
from sqlalchemy import ForeignKey, Integer
from sqlalchemy.orm import Mapped, mapped_column

from .base import Base


class Haunting(Base):
    __tablename__ = "hauntings"

    id: Mapped[int] = mapped_column(Integer, primary_key=True)
    ghost_id: Mapped[int] = mapped_column(Integer, ForeignKey("ghosts.id"))
'''
    await _open(client, uri, text)
    # The FK string targets a table no model maps, so it does not resolve.
    result = await _highlights(client, uri, _pos(text, "ghosts.id", 1, 1))
    assert result is None


# ── F24 selection range ───────────────────────────────────────────────────────

async def test_f24_e2e_01_selection_on_fk_column_half(client: LanguageClient, tmp_path):
    """F24 E2E-01: selection range at `id` in `"users.id"` — `id` → `users.id`
    → `"users.id"` → … → module."""
    uri = workspace_uri(tmp_path, "models", "post.py")
    text = read_fixture("clean_blog", "models", "post.py")
    await _open(client, uri, text)

    id_first = _rng(text, "users.id", 1, offset=6, length=2)
    result = await _selection(
        client, uri, [_pos(text, "users.id", 1, 7)], ok=lambda r: r[0].range == id_first
    )
    assert result is not None and len(result) == 1
    chain = _chain(result[0])

    id_r = _tuple(_rng(text, "users.id", 1, offset=6, length=2))
    ref_r = _tuple(_rng(text, "users.id", 1))
    string_r = _tuple(_rng(text, '"users.id"', 1))
    # chain == literal, so `users.id` appears once between `id` and the string node.
    assert chain[:3] == [id_r, ref_r, string_r]
    assert ref_r != string_r  # quotes make the string node strictly larger
    assert len(chain) > 4  # argument_list, call, ... up to module
    for inner, outer in zip(chain, chain[1:]):
        assert _strictly_contains(outer, inner), (inner, outer)
    # Outermost level is the module: starts at the top of the file.
    assert chain[-1][:2] == (0, 0)
    assert chain[-1][2] >= len(text.rstrip("\n").split("\n")) - 1


async def test_f24_e2e_02_selection_on_plain_identifier(client: LanguageClient, tmp_path):
    """F24 E2E-02: selection range at a plain identifier — plain tree-sitter
    chain."""
    uri = workspace_uri(tmp_path, "models", "post.py")
    text = read_fixture("clean_blog", "models", "post.py")
    await _open(client, uri, text)

    result = await _selection(client, uri, [_pos(text, "import Mapped", 1, len("import ") + 2)])
    assert result is not None and len(result) == 1
    chain = _chain(result[0])
    mapped = _tuple(_rng(text, "Mapped", 1))
    assert chain[0] == mapped
    for inner, outer in zip(chain, chain[1:]):
        assert _strictly_contains(outer, inner), (inner, outer)
    # The enclosing import statement is one of the levels.
    stmt_line = mapped[0]
    line_text = text.split("\n")[stmt_line]
    assert (stmt_line, 0, stmt_line, len(line_text)) in chain
    assert chain[-1][:2] == (0, 0)


async def test_f24_e2e_03_two_positions_in_request_order(
    client: LanguageClient, tmp_path
):
    """F24 E2E-03: two positions in one request — two entries, request order."""
    uri = workspace_uri(tmp_path, "models", "post.py")
    text = read_fixture("clean_blog", "models", "post.py")
    await _open(client, uri, text)

    fk_pos = _pos(text, "users.id", 1, 7)
    plain_pos = _pos(text, "import Mapped", 1, len("import ") + 2)

    id_r = _rng(text, "users.id", 1, offset=6, length=2)
    forward = await _selection(
        client, uri, [fk_pos, plain_pos], ok=lambda r: len(r) == 2 and r[0].range == id_r
    )
    assert forward is not None and len(forward) == 2
    assert forward[0].range == _rng(text, "users.id", 1, offset=6, length=2)
    assert forward[1].range == _rng(text, "Mapped", 1)

    backward = await _selection(client, uri, [plain_pos, fk_pos])
    assert backward is not None and len(backward) == 2
    assert backward[0].range == forward[1].range
    assert backward[1].range == forward[0].range


# ── F25 type hierarchy ────────────────────────────────────────────────────────

async def _hierarchy_workspace(client: LanguageClient, tmp_path):
    """Open mixins.py, note.py and a post.py that uses ``TimestampMixin``."""
    mixins_uri = workspace_uri(tmp_path, "models", "mixins.py")
    note_uri = workspace_uri(tmp_path, "models", "note.py")
    post_uri = workspace_uri(tmp_path, "models", "post.py")
    post_text = _post_with_mixin(read_fixture("clean_blog", "models", "post.py"))
    await _open(client, mixins_uri, _MIXINS_SRC)
    await _open(client, note_uri, _NOTE_SRC)
    await _open(client, post_uri, post_text)
    return mixins_uri, note_uri, post_uri, post_text


async def _prepare(client: LanguageClient, uri: str, pos: types.Position):
    """Prepare items; polls until the index answers with one item."""

    async def fetch():
        return await client.text_document_prepare_type_hierarchy_async(
            types.TypeHierarchyPrepareParams(
                text_document=types.TextDocumentIdentifier(uri=uri), position=pos
            )
        )

    return await wait_until_async(fetch, lambda r: r is not None and len(r) == 1)


async def test_f25_e2e_01_prepare_on_class(opt_client: LanguageClient, tmp_path):
    """F25 E2E-01: `initialize` with `{"typeHierarchy": true}`; prepare on
    `class Post` — one item, `data.name` = `Post`."""
    client = opt_client
    assert client.init_result.capabilities.type_hierarchy_provider is True
    _, _, post_uri, post_text = await _hierarchy_workspace(client, tmp_path)

    items = await _prepare(client, post_uri, _pos(post_text, "class Post", 1, len("class ")))
    assert items is not None and len(items) == 1
    item = items[0]
    assert item.name == "Post"
    assert item.kind == types.SymbolKind.Class
    assert item.detail == "table posts"
    assert item.uri == post_uri
    assert item.data["name"] == "Post"
    assert item.data["uri"] == post_uri
    assert item.selection_range == _rng(post_text, "class Post", 1, offset=len("class "), length=4)


async def test_f25_e2e_02_supertypes(opt_client: LanguageClient, tmp_path):
    """F25 E2E-02: `typeHierarchy/supertypes` on that item — `Base`,
    `TimestampMixin`."""
    client = opt_client
    _, _, post_uri, post_text = await _hierarchy_workspace(client, tmp_path)
    items = await _prepare(client, post_uri, _pos(post_text, "class Post", 1, len("class ")))
    assert items is not None and len(items) == 1

    async def fetch():
        return await client.type_hierarchy_supertypes_async(
            types.TypeHierarchySupertypesParams(item=items[0])
        )

    result = await wait_until_async(fetch, lambda r: r is not None and len(r) == 2)
    # Written order: class Post(Base, TimestampMixin)
    assert [i.name for i in result] == ["Base", "TimestampMixin"]
    assert result[0].detail == "declarative base"
    assert result[0].uri.endswith("/models/base.py")
    assert result[1].detail == "mixin"
    assert result[1].uri.endswith("/models/mixins.py")


async def test_f25_e2e_03_subtypes_of_mixin(opt_client: LanguageClient, tmp_path):
    """F25 E2E-03: `typeHierarchy/subtypes` on `TimestampMixin` — models using
    it, sorted."""
    client = opt_client
    mixins_uri, _, _, _ = await _hierarchy_workspace(client, tmp_path)
    items = await _prepare(
        client, mixins_uri, _pos(_MIXINS_SRC, "class TimestampMixin", 1, len("class "))
    )
    assert items is not None and len(items) == 1
    assert items[0].name == "TimestampMixin"
    assert items[0].detail == "mixin"

    async def fetch():
        return await client.type_hierarchy_subtypes_async(
            types.TypeHierarchySubtypesParams(item=items[0])
        )

    result = await wait_until_async(fetch, lambda r: r is not None and len(r) == 2)
    assert [i.name for i in result] == ["Note", "Post"]
    assert result[0].uri.endswith("/models/note.py")
    assert result[1].uri.endswith("/models/post.py")


async def test_f25_e2e_04_no_provider_without_opt_in(client: LanguageClient):
    """F25 E2E-04: `initialize` without options — no `typeHierarchyProvider`."""
    assert client.init_result.capabilities.type_hierarchy_provider is None
