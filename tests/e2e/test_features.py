"""Feature E2E tests — drives the live LSP server for all user-visible features.

Uses pytest-lsp to communicate via JSON-RPC over stdio with the built binary.
Each test opens the relevant fixture files, waits for Pass-1 diagnostics, then
exercises a specific LSP request and asserts the response.
"""

import asyncio
import pathlib
import time

import pytest
from lsprotocol import types
from pytest_lsp import LanguageClient

from conftest import read_fixture, wait_for_uri_diagnostics, workspace_uri


# ── Position helpers ──────────────────────────────────────────────────────────

def _find(text: str, needle: str, occurrence: int = 1) -> types.Position:
    """Return the LSP Position of the nth occurrence of `needle` in `text`."""
    idx = -1
    for _ in range(occurrence):
        idx = text.find(needle, idx + 1)
        if idx < 0:
            raise ValueError(f"{needle!r} (occurrence {occurrence}) not in text")
    line = text[:idx].count("\n")
    col = idx - text[:idx].rfind("\n") - 1
    return types.Position(line=line, character=col)


async def _open_and_wait(client: LanguageClient, uri: str, text: str) -> None:
    client.text_document_did_open(
        types.DidOpenTextDocumentParams(
            text_document=types.TextDocumentItem(
                uri=uri, language_id="python", version=1, text=text
            )
        )
    )
    await wait_for_uri_diagnostics(client, uri)


async def _open_all_models(
    client: LanguageClient, tmp_path: pathlib.Path
) -> dict[str, str]:
    """Open all four model files and wait for their diagnostics.

    Returns a mapping of basename → (uri, text) so callers can compute positions.
    """
    files = ["user.py", "post.py", "comment.py", "tag.py"]
    result: dict[str, tuple[str, str]] = {}
    for name in files:
        uri = workspace_uri(tmp_path, "models", name)
        text = read_fixture("clean_blog", "models", name)
        await _open_and_wait(client, uri, text)
        result[name] = (uri, text)
    return result


# ── Go-to-definition ──────────────────────────────────────────────────────────


async def test_goto_definition_fk_resolves_per_half(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """FK string 'users.id': `users` navigates to class User, `id` to the User.id column (REQ-DEF-01)."""
    models = await _open_all_models(client, tmp_path)
    user_uri, user_text = models["user.py"]
    post_uri, post_text = models["post.py"]

    # In post.py, author_id has ForeignKey("users.id")
    start = _find(post_text, '"users.id"')

    async def definition_at(offset: int) -> types.Location:
        result = await client.text_document_definition_async(
            types.DefinitionParams(
                text_document=types.TextDocumentIdentifier(uri=post_uri),
                position=types.Position(
                    line=start.line, character=start.character + offset
                ),
            )
        )
        assert result is not None
        return result if isinstance(result, types.Location) else result[0]

    table = await definition_at(1)  # on `users`
    assert table.uri == user_uri
    assert table.range.start == _find(user_text, "User(")

    column = await definition_at(7)  # on `id`
    assert column.uri == user_uri
    # Should land on "id" column definition in User (line 23, 0-indexed)
    assert column.range.start.line == 23


async def test_goto_definition_relationship_target_resolves_to_model(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """String model name in relationship() navigates to the class (REQ-DEF-03)."""
    models = await _open_all_models(client, tmp_path)
    user_uri, user_text = models["user.py"]

    # In user.py Profile.user has relationship("User", ...)
    # We click inside "User" in the relationship call
    pos = _find(user_text, 'relationship("User"')
    # Move to inside the "User" string (after the opening quote)
    pos = types.Position(line=pos.line, character=pos.character + len('relationship("') + 1)

    result = await client.text_document_definition_async(
        types.DefinitionParams(
            text_document=types.TextDocumentIdentifier(uri=user_uri),
            position=pos,
        )
    )

    assert result is not None
    loc = result if isinstance(result, types.Location) else result[0]
    assert loc.uri == user_uri
    # User class is at line 20 (0-indexed) in user.py
    assert loc.range.start.line == 20


async def test_goto_definition_back_populates_resolves_to_relationship(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """back_populates string navigates to the counterpart relationship (REQ-DEF-04)."""
    models = await _open_all_models(client, tmp_path)
    user_uri, user_text = models["user.py"]

    # In user.py Profile.user: back_populates="profile"
    # We click inside "profile" in back_populates="profile"
    # User.profile has back_populates="user" — clicking that should go to Profile.user
    pos = _find(user_text, 'back_populates="user"')
    pos = types.Position(line=pos.line, character=pos.character + len('back_populates="') + 1)

    result = await client.text_document_definition_async(
        types.DefinitionParams(
            text_document=types.TextDocumentIdentifier(uri=user_uri),
            position=pos,
        )
    )

    assert result is not None
    loc = result if isinstance(result, types.Location) else result[0]
    assert loc.uri == user_uri
    # Profile.user relationship is at line 17 (0-indexed) in user.py
    assert loc.range.start.line == 17


async def test_goto_definition_model_name_in_string_type_hint(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """Model name string inside Mapped['User'] navigates to the class."""
    models = await _open_all_models(client, tmp_path)
    user_uri, user_text = models["user.py"]

    # In user.py, Profile.user has type Mapped["User"]
    # Click on "User" inside Mapped["User"]
    pos = _find(user_text, 'Mapped["User"]')
    # Move inside the string: Mapped[" → +8 chars, then +1 for 'U'
    pos = types.Position(line=pos.line, character=pos.character + len('Mapped["') + 1)

    result = await client.text_document_definition_async(
        types.DefinitionParams(
            text_document=types.TextDocumentIdentifier(uri=user_uri),
            position=pos,
        )
    )

    assert result is not None
    loc = result if isinstance(result, types.Location) else result[0]
    assert loc.uri == user_uri
    assert loc.range.start.line == 20  # class User line


async def test_goto_definition_returns_none_for_plain_python(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """Clicking on a non-SA token returns null (REQ-DEF-10)."""
    models = await _open_all_models(client, tmp_path)
    user_uri, _ = models["user.py"]

    # Click on line 0, col 0 — `from` keyword, not an SA construct
    result = await client.text_document_definition_async(
        types.DefinitionParams(
            text_document=types.TextDocumentIdentifier(uri=user_uri),
            position=types.Position(line=0, character=0),
        )
    )

    assert result is None or result == []


# ── Hover ─────────────────────────────────────────────────────────────────────


async def test_hover_over_column_returns_markdown(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """Hovering on a column name returns a non-empty markdown hover card."""
    models = await _open_all_models(client, tmp_path)
    user_uri, user_text = models["user.py"]

    # Hover on User.id (line 23, col 4 — the 'i' of 'id')
    pos = _find(user_text, "    id: Mapped[int] = mapped_column(Integer, primary_key=True)")
    pos = types.Position(line=pos.line, character=4)

    result = await client.text_document_hover_async(
        types.HoverParams(
            text_document=types.TextDocumentIdentifier(uri=user_uri),
            position=pos,
        )
    )

    assert result is not None
    assert result.contents is not None
    content = result.contents
    if isinstance(content, types.MarkupContent):
        assert content.value
        assert "int" in content.value or "id" in content.value
    elif isinstance(content, list):
        assert content
    else:
        assert content.value


async def test_hover_over_relationship_returns_markdown(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """Hovering on a relationship name returns a non-empty hover card."""
    models = await _open_all_models(client, tmp_path)
    user_uri, user_text = models["user.py"]

    # Hover on User.posts (line 27, col 4)
    pos = _find(user_text, "    posts: Mapped")
    pos = types.Position(line=pos.line, character=4)

    result = await client.text_document_hover_async(
        types.HoverParams(
            text_document=types.TextDocumentIdentifier(uri=user_uri),
            position=pos,
        )
    )

    assert result is not None
    content = result.contents
    if isinstance(content, types.MarkupContent):
        assert "Post" in content.value, (
            f"expected target model 'Post' in relationship hover, got: {content.value!r}"
        )
    else:
        assert content


async def test_hover_outside_sa_construct_returns_none(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """Hovering outside any SA construct returns null."""
    models = await _open_all_models(client, tmp_path)
    user_uri, _ = models["user.py"]

    result = await client.text_document_hover_async(
        types.HoverParams(
            text_document=types.TextDocumentIdentifier(uri=user_uri),
            position=types.Position(line=0, character=0),
        )
    )

    assert result is None


# ── Find references ───────────────────────────────────────────────────────────


async def test_references_on_fk_column_finds_usages(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """References on User.id finds FK usages in other models."""
    models = await _open_all_models(client, tmp_path)
    user_uri, user_text = models["user.py"]

    # occurrence=2 skips Profile.id (same text at line 13) and lands on User.id (line 23)
    pos = _find(user_text, "    id: Mapped[int] = mapped_column(Integer, primary_key=True)", occurrence=2)
    pos = types.Position(line=pos.line, character=4)

    result = await client.text_document_references_async(
        types.ReferenceParams(
            text_document=types.TextDocumentIdentifier(uri=user_uri),
            position=pos,
            context=types.ReferenceContext(include_declaration=True),
        )
    )

    assert result is not None
    # Declaration + Profile.user_id → "users.id" + Post.author_id → "users.id"
    assert len(result) >= 2


async def test_references_on_model_class_finds_usages(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """References on the User class name finds FK and relationship usages."""
    models = await _open_all_models(client, tmp_path)
    user_uri, user_text = models["user.py"]

    # References on User class name (line 20, col 6 = 'U' in 'class User')
    pos = _find(user_text, "class User(Base):")
    pos = types.Position(line=pos.line, character=6)

    result = await client.text_document_references_async(
        types.ReferenceParams(
            text_document=types.TextDocumentIdentifier(uri=user_uri),
            position=pos,
            context=types.ReferenceContext(include_declaration=True),
        )
    )

    # User is referenced by 2 FK columns + 2 relationships (Post.author, Profile.user) + declaration
    assert result is not None
    assert len(result) >= 2


# ── Completion ────────────────────────────────────────────────────────────────


async def test_fk_completion_returns_table_column_items(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """Completion inside ForeignKey('us') returns users.* column items."""
    models = await _open_all_models(client, tmp_path)

    # Create a new model file with a partial FK string
    new_uri = workspace_uri(tmp_path, "models", "order.py")
    # Cursor will be at end of "us inside the ForeignKey string
    new_text = (
        "from __future__ import annotations\n"
        "from sqlalchemy import ForeignKey\n"
        "from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column\n"
        "\n"
        "class Base(DeclarativeBase):\n"
        "    pass\n"
        "\n"
        "class Order(Base):\n"
        "    __tablename__ = 'orders'\n"
        '    user_id: Mapped[int] = mapped_column(ForeignKey("us'
    )
    # Line 9 (0-indexed), col = len of the last line
    cursor_line = new_text.count("\n")
    cursor_col = len(new_text.split("\n")[-1])

    await _open_and_wait(client, new_uri, new_text)

    result = await client.text_document_completion_async(
        types.CompletionParams(
            text_document=types.TextDocumentIdentifier(uri=new_uri),
            position=types.Position(line=cursor_line, character=cursor_col),
        )
    )

    assert result is not None
    items = result if isinstance(result, list) else result.items
    assert items
    labels = [item.label for item in items]
    # Should offer users.id, users.name, users.email (from User model)
    assert any("users." in lbl for lbl in labels), f"no users.* in {labels}"


async def test_fk_completion_label_matches_table_column(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """Each FK completion item label is in 'table.column' format."""
    models = await _open_all_models(client, tmp_path)

    new_uri = workspace_uri(tmp_path, "models", "fk_test.py")
    new_text = (
        "from sqlalchemy import ForeignKey\n"
        "from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column\n"
        "\n"
        "class Base(DeclarativeBase):\n"
        "    pass\n"
        "\n"
        "class Ref(Base):\n"
        "    __tablename__ = 'refs'\n"
        '    col: Mapped[int] = mapped_column(ForeignKey("'
    )
    cursor_line = new_text.count("\n")
    cursor_col = len(new_text.split("\n")[-1])

    await _open_and_wait(client, new_uri, new_text)

    result = await client.text_document_completion_async(
        types.CompletionParams(
            text_document=types.TextDocumentIdentifier(uri=new_uri),
            position=types.Position(line=cursor_line, character=cursor_col),
        )
    )

    assert result is not None
    items = result if isinstance(result, list) else result.items
    assert items
    for item in items:
        assert "." in item.label, f"label {item.label!r} not in table.column format"


async def test_completion_after_applying_fk_item(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """After applying a FK completion item the file has the full table.column string.

    This verifies the completion label is the correct insert text so the
    editor inserts exactly what we expect.
    """
    models = await _open_all_models(client, tmp_path)

    new_uri = workspace_uri(tmp_path, "models", "apply_test.py")
    # 'us is the prefix — cursor right after the 's'
    prefix_text = (
        "from sqlalchemy import ForeignKey\n"
        "from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column\n"
        "\n"
        "class Base(DeclarativeBase):\n"
        "    pass\n"
        "\n"
        "class Tbl(Base):\n"
        "    __tablename__ = 'tbl'\n"
        '    fk: Mapped[int] = mapped_column(ForeignKey("us'
    )
    cursor_line = prefix_text.count("\n")
    cursor_col = len(prefix_text.split("\n")[-1])

    await _open_and_wait(client, new_uri, prefix_text)

    result = await client.text_document_completion_async(
        types.CompletionParams(
            text_document=types.TextDocumentIdentifier(uri=new_uri),
            position=types.Position(line=cursor_line, character=cursor_col),
        )
    )

    assert result is not None
    items = result if isinstance(result, list) else result.items
    assert items

    # Pick "users.id" specifically
    users_id = next((item for item in items if item.label == "users.id"), None)
    assert users_id is not None, f"'users.id' not found in {[i.label for i in items]}"

    # Apply it as the client does: the textEdit replaces the typed `us` with `users.id`.
    edit = users_id.text_edit
    assert edit is not None, "FK items must carry a textEdit (REQ-CMP-25)"
    line = prefix_text.split("\n")[-1]
    applied = line[: edit.range.start.character] + edit.new_text + line[edit.range.end.character :]
    assert applied.endswith('ForeignKey("users.id'), applied


# ── Rename ────────────────────────────────────────────────────────────────────


async def test_rename_column_updates_references(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """Renaming a column updates its own name range (REQ-REN-01)."""
    models = await _open_all_models(client, tmp_path)
    user_uri, user_text = models["user.py"]

    # Rename User.name → User.full_name
    pos = _find(user_text, "    name: Mapped[str]")
    pos = types.Position(line=pos.line, character=4)

    result = await client.text_document_rename_async(
        types.RenameParams(
            text_document=types.TextDocumentIdentifier(uri=user_uri),
            position=pos,
            new_name="full_name",
        )
    )

    assert result is not None
    assert result.changes or result.document_changes


async def test_rename_not_applicable_returns_none(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """Rename on a non-SA token returns null."""
    models = await _open_all_models(client, tmp_path)
    user_uri, _ = models["user.py"]

    result = await client.text_document_rename_async(
        types.RenameParams(
            text_document=types.TextDocumentIdentifier(uri=user_uri),
            position=types.Position(line=0, character=0),
            new_name="whatever",
        )
    )

    assert result is None


# ── Inlay hints ───────────────────────────────────────────────────────────────


async def test_inlay_hints_returned_for_model_file(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """Inlay hints are returned for the visible range of a model file."""
    models = await _open_all_models(client, tmp_path)
    user_uri, _ = models["user.py"]

    result = await client.text_document_inlay_hint_async(
        types.InlayHintParams(
            text_document=types.TextDocumentIdentifier(uri=user_uri),
            range=types.Range(
                start=types.Position(line=0, character=0),
                end=types.Position(line=31, character=0),
            ),
        )
    )

    # user.py has FK columns (Profile.user_id) and relationships — must produce hints
    assert result is not None
    assert len(result) > 0, "expected inlay hints for FK columns and relationships in user.py"


# ── Diagnostics (via LSP push) ────────────────────────────────────────────────


async def test_broken_fk_produces_diagnostic(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """Changing a FK to reference an unknown table produces SQLA-E301."""
    user_uri = workspace_uri(tmp_path, "models", "user.py")
    user_text = read_fixture("clean_blog", "models", "user.py")
    await _open_and_wait(client, user_uri, user_text)

    # Create a new model file with a bad FK
    bad_uri = workspace_uri(tmp_path, "models", "bad.py")
    bad_text = (
        "from sqlalchemy import ForeignKey\n"
        "from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column\n"
        "\n"
        "class Base(DeclarativeBase):\n"
        "    pass\n"
        "\n"
        "class BadModel(Base):\n"
        "    __tablename__ = 'bad_models'\n"
        "    fk: Mapped[int] = mapped_column(ForeignKey('ghost_table.id'))\n"
    )
    await _open_and_wait(client, bad_uri, bad_text)

    # E301 is a Pass-2 diagnostic — fires ~300 ms after debounce, not on initial open.
    # Poll every 500 ms for up to 15 s.
    for _ in range(30):
        diags = client.diagnostics.get(bad_uri, [])
        if any(d.code == "SQLA-E301" for d in diags):
            break
        await asyncio.sleep(0.5)
    else:
        diag_codes = [d.code for d in client.diagnostics.get(bad_uri, [])]
        assert False, f"expected SQLA-E301 in {diag_codes} after 15s"


async def test_clean_file_produces_no_diagnostics(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """A well-formed model file produces zero diagnostics."""
    models = await _open_all_models(client, tmp_path)
    for uri, _ in models.values():
        diags = client.diagnostics.get(uri, [])
        assert len(diags) == 0, f"unexpected diagnostics in {uri}: {diags}"


# ── Signature help ────────────────────────────────────────────────────────────


async def test_signature_help_inside_relationship_call(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """Signature help is available inside relationship() calls."""
    models = await _open_all_models(client, tmp_path)

    new_uri = workspace_uri(tmp_path, "models", "sig_test.py")
    new_text = (
        "from sqlalchemy.orm import DeclarativeBase, Mapped, relationship\n"
        "\n"
        "class Base(DeclarativeBase):\n"
        "    pass\n"
        "\n"
        "class M(Base):\n"
        "    __tablename__ = 'm'\n"
        "    rel = relationship("
    )
    cursor_line = new_text.count("\n")
    cursor_col = len(new_text.split("\n")[-1])

    await _open_and_wait(client, new_uri, new_text)

    result = await client.text_document_signature_help_async(
        types.SignatureHelpParams(
            text_document=types.TextDocumentIdentifier(uri=new_uri),
            position=types.Position(line=cursor_line, character=cursor_col),
        )
    )

    assert result is not None, "expected signature help inside relationship() call"
    assert len(result.signatures) > 0
    assert "relationship(" in result.signatures[0].label


# ── Annotated type alias (x6u) ────────────────────────────────────────────────

_ALIAS_MODEL_TEXT = """\
from __future__ import annotations
from typing import Annotated, Optional
from sqlalchemy import String
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column

intpk = Annotated[int, mapped_column(primary_key=True)]
NullableStr = Annotated[Optional[str], mapped_column(String(200), nullable=True)]
RequiredStr = Annotated[str, mapped_column(String(120), nullable=False)]

class Base(DeclarativeBase):
    pass

class Product(Base):
    __tablename__ = "products"
    id: Mapped[intpk]
    name: Mapped[RequiredStr]
    description: Mapped[NullableStr]
"""


async def test_annotated_alias_pk_produces_no_w104(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """Model whose PK comes from an Annotated alias does not fire SQLA-W104."""
    uri = workspace_uri(tmp_path, "models", "alias_product.py")
    await _open_and_wait(client, uri, _ALIAS_MODEL_TEXT)

    diags = client.diagnostics.get(uri, [])
    w104_diags = [d for d in diags if d.code == "SQLA-W104"]
    assert w104_diags == [], f"Unexpected W104: {w104_diags}"


_TYPING_ANNOTATED_ALIAS_TEXT = """\
from __future__ import annotations
import typing
import uuid
import sqlalchemy as sa
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column


UUIDPk = typing.Annotated[uuid.UUID, mapped_column(sa.UUID(), primary_key=True, default=uuid.uuid4)]


class Base(DeclarativeBase):
    pass


class ProjectDocument(Base):
    __tablename__ = "project_documents"
    id: Mapped[UUIDPk]
"""


async def test_typing_annotated_alias_pk_produces_no_w104(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """typing.Annotated[...] alias with primary_key=True must not fire SQLA-W104."""
    uri = workspace_uri(tmp_path, "models", "typing_alias.py")
    await _open_and_wait(client, uri, _TYPING_ANNOTATED_ALIAS_TEXT)

    diags = client.diagnostics.get(uri, [])
    w104_diags = [d for d in diags if d.code == "SQLA-W104"]
    assert w104_diags == [], (
        f"False W104 for typing.Annotated PK alias: {w104_diags}"
    )


async def test_annotated_alias_hover_shows_column_info(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """Hovering on a column typed via Annotated alias returns a hover card."""
    uri = workspace_uri(tmp_path, "models", "alias_product2.py")
    await _open_and_wait(client, uri, _ALIAS_MODEL_TEXT)

    # Hover on 'id' (line 14, col 4 — the 'i' in 'id')
    pos = _find(_ALIAS_MODEL_TEXT, "    id: Mapped[intpk]")
    pos = types.Position(line=pos.line, character=4)

    result = await client.text_document_hover_async(
        types.HoverParams(
            text_document=types.TextDocumentIdentifier(uri=uri),
            position=pos,
        )
    )

    assert result is not None
    content = result.contents
    if isinstance(content, types.MarkupContent):
        text = content.value.lower()
        assert "id" in text and ("pk" in text or "primary" in text), (
            f"expected PK column info in hover for 'id', got: {content.value!r}"
        )
    else:
        assert content


async def test_annotated_alias_nullable_column_hover(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """Hovering on a nullable alias column returns hover with type info."""
    uri = workspace_uri(tmp_path, "models", "alias_product3.py")
    await _open_and_wait(client, uri, _ALIAS_MODEL_TEXT)

    # Hover on 'description' column
    pos = _find(_ALIAS_MODEL_TEXT, "    description: Mapped[NullableStr]")
    pos = types.Position(line=pos.line, character=4)

    result = await client.text_document_hover_async(
        types.HoverParams(
            text_document=types.TextDocumentIdentifier(uri=uri),
            position=pos,
        )
    )

    assert result is not None
    content = result.contents
    if isinstance(content, types.MarkupContent):
        assert "nullable" in content.value or "description" in content.value, (
            f"expected nullable/column info in hover for 'description', got: {content.value!r}"
        )


# ── Hover — FK column ─────────────────────────────────────────────────────────


async def test_hover_on_fk_column_shows_target_info(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """Hovering on a FK column name returns hover card mentioning the target."""
    models = await _open_all_models(client, tmp_path)

    post_uri, post_text = models["post.py"]

    # Hover on 'author_id' column
    pos = _find(post_text, "    author_id")
    pos = types.Position(line=pos.line, character=4)

    result = await client.text_document_hover_async(
        types.HoverParams(
            text_document=types.TextDocumentIdentifier(uri=post_uri),
            position=pos,
        )
    )

    assert result is not None
    content = result.contents
    if isinstance(content, types.MarkupContent):
        assert "users" in content.value.lower(), (
            f"expected FK target 'users' in hover card for author_id, got: {content.value!r}"
        )


async def test_hover_shows_primary_key_label(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """Hover card for a PK column mentions 'primary key' or similar."""
    models = await _open_all_models(client, tmp_path)
    user_uri, user_text = models["user.py"]

    pos = _find(user_text, "    id: Mapped[int] = mapped_column(Integer, primary_key=True)")
    pos = types.Position(line=pos.line, character=4)

    result = await client.text_document_hover_async(
        types.HoverParams(
            text_document=types.TextDocumentIdentifier(uri=user_uri),
            position=pos,
        )
    )

    assert result is not None
    content = result.contents
    if isinstance(content, types.MarkupContent):
        text = content.value.lower()
        assert "primary" in text or "pk" in text, (
            f"Expected PK label in hover card for User.id, got: {content.value!r}"
        )


# ── Hover — multi-model same file ────────────────────────────────────────────


async def test_hover_model_name_in_non_model_file(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """Hovering on a model class name in a router/service file returns the model card.

    The server indexes models from the workspace; when the user hovers over 'User'
    in a file that does not define any models (e.g. a router), the fallback
    identifier lookup should return User's model card.
    """
    # Open model files so they are indexed
    await _open_all_models(client, tmp_path)

    # A simple router file that references User but defines no models
    router_text = (
        "from sqlalchemy.orm import Session\n"
        "from models.user import User\n"
        "\n"
        "def get_user(db: Session, user_id: int) -> User:\n"
        "    return db.query(User).filter_by(id=user_id).first()\n"
    )
    router_uri = workspace_uri(tmp_path, "api", "router.py")
    await _open_and_wait(client, router_uri, router_text)

    # Hover on "User" in the return type annotation (line 3)
    pos = _find(router_text, "-> User")
    user_pos = types.Position(line=pos.line, character=pos.character + 3)

    result = await client.text_document_hover_async(
        types.HoverParams(
            text_document=types.TextDocumentIdentifier(uri=router_uri),
            position=user_pos,
        )
    )
    assert result is not None, "expected hover card for User in router file"
    content = result.contents
    assert isinstance(content, types.MarkupContent), (
        f"expected MarkupContent, got {type(content)}"
    )
    assert "User" in content.value, f"expected User model card, got: {content.value!r}"


async def test_hover_two_models_same_file_returns_distinct_cards(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """Hovering on each class name in a two-model file returns the correct card.

    user.py contains Profile (first) and User (second). Hovering on Profile's
    class name must return Profile's card, not User's; and vice versa.
    """
    models = await _open_all_models(client, tmp_path)
    user_uri, user_text = models["user.py"]

    # Hover on "Profile" class name
    profile_class_pos = _find(user_text, "class Profile")
    profile_name_pos = types.Position(
        line=profile_class_pos.line, character=profile_class_pos.character + 6
    )
    result_profile = await client.text_document_hover_async(
        types.HoverParams(
            text_document=types.TextDocumentIdentifier(uri=user_uri),
            position=profile_name_pos,
        )
    )
    assert result_profile is not None, "expected hover card for Profile class name"
    content_profile = result_profile.contents
    assert isinstance(content_profile, types.MarkupContent), (
        f"expected MarkupContent, got {type(content_profile)}"
    )
    assert "Profile" in content_profile.value, (
        f"expected Profile card, got: {content_profile.value!r}"
    )
    assert "class User" not in content_profile.value, (
        f"Profile hover must not show User's card: {content_profile.value!r}"
    )

    # Hover on "User" class name
    user_class_pos = _find(user_text, "class User")
    user_name_pos = types.Position(
        line=user_class_pos.line, character=user_class_pos.character + 6
    )
    result_user = await client.text_document_hover_async(
        types.HoverParams(
            text_document=types.TextDocumentIdentifier(uri=user_uri),
            position=user_name_pos,
        )
    )
    assert result_user is not None, "expected hover card for User class name"
    content_user = result_user.contents
    assert isinstance(content_user, types.MarkupContent), (
        f"expected MarkupContent, got {type(content_user)}"
    )
    assert "User" in content_user.value, (
        f"expected User card, got: {content_user.value!r}"
    )
    assert "class Profile" not in content_user.value, (
        f"User hover must not show Profile's card: {content_user.value!r}"
    )


# ── Completion — op. prefix ───────────────────────────────────────────────────


async def test_op_completion_after_dot_returns_items(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """Completion after 'op.' in a migration context returns op method items."""
    # revision= is required for the file to be registered in migration_files,
    # which is the gate for op.* completions (see completion.rs REQ-CMP-03)
    migration_text = (
        "from alembic import op\n"
        "revision = '00000001'\n"
        "down_revision = None\n"
        "def upgrade():\n"
        "    op."
    )
    migration_uri = workspace_uri(tmp_path, "migrations", "0001_test.py")
    await _open_and_wait(client, migration_uri, migration_text)

    cursor_line = migration_text.count("\n")
    cursor_col = len(migration_text.split("\n")[-1])

    result = await client.text_document_completion_async(
        types.CompletionParams(
            text_document=types.TextDocumentIdentifier(uri=migration_uri),
            position=types.Position(line=cursor_line, character=cursor_col),
        )
    )

    assert result is not None, "expected op.* completions inside a migration file"
    items = result if isinstance(result, list) else result.items
    assert items, "expected at least one op.* completion item"
    labels = [item.label for item in items]
    assert any(lbl in ("add_column", "create_table", "drop_table") for lbl in labels), (
        f"expected op.* method completions, got: {labels}"
    )


# ── Completion — dotted relationship target (REQ-CMP-24) ──────────────────────


async def test_dotted_relationship_target_completes_module_path(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """`relationship("models.` offers module segments relative to the workspace root."""
    await _open_all_models(client, tmp_path)

    async def complete(name: str, target: str) -> list[str]:
        text = (
            "from sqlalchemy.orm import relationship\n"
            "\n"
            "class Extra:\n"
            f'    author = relationship("{target}'
        )
        uri = workspace_uri(tmp_path, name)
        await _open_and_wait(client, uri, text)
        result = await client.text_document_completion_async(
            types.CompletionParams(
                text_document=types.TextDocumentIdentifier(uri=uri),
                position=types.Position(
                    line=text.count("\n"), character=len(text.split("\n")[-1])
                ),
            )
        )
        if result is None:
            return []
        items = result if isinstance(result, list) else result.items
        return [item.label for item in items]

    labels = await complete("extra1.py", "models.")
    assert {"user", "post", "comment", "tag"} <= set(labels), labels
    assert "User" in await complete("extra2.py", "models.user.")
    # Absolute-path segments (the temp directory) are not module paths.
    assert await complete("extra3.py", "workspace.") == []


# ── noqa suppression (LSP path) ──────────────────────────────────────────────


_NOQA_MODEL_TEXT = """\
from __future__ import annotations
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column

class Base(DeclarativeBase):
    pass

class SuppressedModel(Base):  # noqa: SQLA-W101
    id: Mapped[int] = mapped_column(primary_key=True)

class AlsoSuppressed(Base):  # noqa
    id: Mapped[int] = mapped_column(primary_key=True)

class UnsuppressedModel(Base):
    id: Mapped[int] = mapped_column(primary_key=True)
"""


async def test_noqa_code_suppresses_lsp_diagnostic(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """# noqa: SQLA-W101 on the class line suppresses that diagnostic via the LSP server."""
    uri = workspace_uri(tmp_path, "noqa_model.py")
    await _open_and_wait(client, uri, _NOQA_MODEL_TEXT)

    # SQLA-W101 is a Pass-2 diagnostic — poll until it appears or 10 s elapse.
    for _ in range(20):
        diags = client.diagnostics.get(uri, [])
        codes = [d.code for d in diags]
        if "SQLA-W101" in codes:
            break
        await asyncio.sleep(0.5)

    diags = client.diagnostics.get(uri, [])
    codes = [d.code for d in diags]
    w101 = [d for d in diags if d.code == "SQLA-W101"]

    # Exactly one W101: UnsuppressedModel. SuppressedModel and AlsoSuppressed are silent.
    assert len(w101) == 1, f"expected 1 SQLA-W101 (UnsuppressedModel only), got {codes}"

    # The surviving diagnostic must point at UnsuppressedModel (line 12, 0-based).
    assert w101[0].range.start.line == 12, (
        f"SQLA-W101 should be on line 12 (UnsuppressedModel), "
        f"got line {w101[0].range.start.line}"
    )


async def test_noqa_bare_suppresses_all_lsp_diagnostics_on_line(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """Bare # noqa suppresses every SQLA-* finding on that line."""
    uri = workspace_uri(tmp_path, "noqa_bare.py")
    await _open_and_wait(client, uri, _NOQA_MODEL_TEXT)

    for _ in range(20):
        diags = client.diagnostics.get(uri, [])
        if any(d.code == "SQLA-W101" for d in diags):
            break
        await asyncio.sleep(0.5)

    diags = client.diagnostics.get(uri, [])
    also_suppressed_line = 9  # "class AlsoSuppressed(Base):  # noqa" (0-based)
    on_bare_line = [d for d in diags if d.range.start.line == also_suppressed_line]
    assert on_bare_line == [], (
        f"bare # noqa should suppress all diagnostics on line {also_suppressed_line}, "
        f"got: {on_bare_line}"
    )
