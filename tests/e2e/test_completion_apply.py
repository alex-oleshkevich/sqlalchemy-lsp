"""Completion items as a real editor applies them (E17 REQ-TST-03, tag ``req_cmp_25``).

Raw completion output can look right and still wreck the buffer: an item with
no ``textEdit`` is inserted over the client's *word* (``[A-Za-z0-9_]``), so
``ForeignKey("tags.cr|")`` completed with the label ``tags.created_at`` ends up
as ``"tags.tags.created_at"``.  These tests simulate the client:

* request completion at a partially typed prefix (auto-closed quotes and
  brackets stay after the cursor, as in an editor);
* pick an item by label and apply it per LSP 3.17 (``textEdit`` /
  ``InsertReplaceEdit.insert`` range, else the word before the cursor; snippet
  placeholders expanded to their defaults; ``additionalTextEdits`` applied);
* report whether the client would have filtered the item out (``filterText``
  or ``label`` must start with the text between the replace-range start and
  the cursor, case-insensitively);
* assert the FINAL LINE equals the intended line.

Every case runs under a UTF-8 and a UTF-16 client, with a non-ASCII character
earlier on the same line wherever the construct allows it (snippet prefixes
must be the first token on their line, so those cannot carry one).
"""

import asyncio
import pathlib
import re

import pytest
from lsprotocol import types
from pytest_lsp import LanguageClient

from conftest import (
    ENC_UTF8,
    ENC_UTF16,
    units,
    wait_for_uri_diagnostics,
    workspace_uri,
)

ENCODINGS = [
    pytest.param({"encodings": [ENC_UTF16]}, id="utf16"),
    pytest.param({"encodings": [ENC_UTF8]}, id="utf8"),
]

# ── Workspace sources ────────────────────────────────────────────────────────

CORE_PY = '''\
from sqlalchemy import Column, Integer, Table

from .base import Base

link = Table("link", Base.metadata, Column("a", Integer), schema="s")
'''

THING_PY = '''\
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column


class Base(DeclarativeBase):
    pass


class Thing(Base):
    __tablename__ = "things"

    id: Mapped[int] = mapped_column(primary_key=True)
'''

CASE_HEADER = '''\
from __future__ import annotations

from typing import Optional

import sqlalchemy as sa
from sqlalchemy import (
    ForeignKey,
    ForeignKeyConstraint,
    Index,
    PrimaryKeyConstraint,
    String,
    UniqueConstraint,
)
from sqlalchemy.ext.associationproxy import association_proxy
from sqlalchemy.orm import Mapped, mapped_column, relationship, validates

from .base import Base
from .user import User

'''

ZED_CLASS = '''\
class Zed(Base):
    __tablename__ = "zeds"

    id: Mapped[int] = mapped_column(primary_key=True)
    ü_id: Mapped[int] = mapped_column()
    owner_id: Mapped[int] = mapped_column(ForeignKey("users.id"))
    owner: Mapped["User"] = relationship(back_populates="posts")
    tags: Mapped[list["Tag"]] = relationship(secondary="post_tags")
'''

MIGRATION_HEADER = '''\
"""zz case"""
from alembic import op
import sqlalchemy as sa

revision = "c3d4e5f6"
down_revision = "b2c3d4e5"


def upgrade() -> None:
'''

VALIDATOR_POST = "    def _v(self, key, value):\n        return value"

EXTRA_FILES = [
    (("models", "core.py"), CORE_PY),
    (("pkgx", "sub", "thing.py"), THING_PY),
]
CLEAN_BLOG_MODELS = ["base.py", "user.py", "post.py", "comment.py", "tag.py"]


def build_document(kind: str, line: str, pre: str = "", post: str = ""):
    """Return (relative path parts, text, cursor line index) for a case."""
    if kind == "migration":
        head = MIGRATION_HEADER + pre
        parts = ("migrations", "versions", "c3d4e5f6_zz.py")
    elif kind == "class":
        head = CASE_HEADER + ZED_CLASS + pre
        parts = ("models", "zz_case.py")
    else:  # module level, after the class
        head = CASE_HEADER + ZED_CLASS + "\n" + pre
        parts = ("models", "zz_case.py")
    text = head + line + "\n" + (post + "\n" if post else "")
    return parts, text, head.count("\n")


# ── Client simulator ─────────────────────────────────────────────────────────

WORD_RE = re.compile(r"[A-Za-z0-9_]*$")
SNIPPET_RE = re.compile(r"\$\{\d+:([^}]*)\}|\$\{\d+\}|\$\d+")


def _idx(line: str, pos_units: int, enc) -> int:
    """Index in ``line`` (characters) of a position given in ``enc`` units."""
    acc = 0
    for i, ch in enumerate(line):
        if acc >= pos_units:
            return i
        acc += units(ch, enc)
    assert acc >= pos_units, f"position {pos_units} past end of line {line!r}"
    return len(line)


def _expand_snippet(text: str) -> str:
    return SNIPPET_RE.sub(lambda m: m.group(1) or "", text)


def apply_completion(line: str, line_no: int, cursor: int, item, enc):
    """Apply ``item`` to ``line`` the way an editor does.

    Returns ``(new_line, visible)``; ``cursor`` is a character index.
    """
    te = item.text_edit
    if te is None:
        start = end = None
        word = WORD_RE.search(line[:cursor]).group(0)
        start, end = cursor - len(word), cursor
        new_text = item.insert_text or item.label
    else:
        rng = te.insert if isinstance(te, types.InsertReplaceEdit) else te.range
        assert rng.start.line == rng.end.line == line_no, "edit leaves the cursor line"
        start = _idx(line, rng.start.character, enc)
        end = _idx(line, rng.end.character, enc)
        new_text = te.new_text
    if item.insert_text_format == types.InsertTextFormat.Snippet:
        new_text = _expand_snippet(new_text)

    typed = line[start:cursor]
    visible = (item.filter_text or item.label).lower().startswith(typed.lower())

    edits = [(start, end, new_text)]
    for extra in item.additional_text_edits or []:
        assert extra.range.start.line == extra.range.end.line == line_no
        edits.append(
            (
                _idx(line, extra.range.start.character, enc),
                _idx(line, extra.range.end.character, enc),
                extra.new_text,
            )
        )
    for s, e, text in sorted(edits, key=lambda x: (x[0], x[1]), reverse=True):
        line = line[:s] + text + line[e:]
    return line, visible


async def _open(client: LanguageClient, uri: str, text: str) -> None:
    client.text_document_did_open(
        types.DidOpenTextDocumentParams(
            text_document=types.TextDocumentItem(
                uri=uri, language_id="python", version=1, text=text
            )
        )
    )
    await wait_for_uri_diagnostics(client, uri)


async def complete_and_apply(
    client: LanguageClient,
    tmp_path: pathlib.Path,
    enc,
    kind: str,
    marked_line: str,
    label: str,
    pre: str = "",
    post: str = "",
):
    """Open the case document, request completion at ``|`` and apply ``label``.

    Returns ``(new_line, visible, labels)``; ``labels`` is the offered list.
    """
    line = marked_line.replace("|", "", 1)
    cursor = marked_line.index("|")
    for name in CLEAN_BLOG_MODELS:
        text = (tmp_path / "workspace" / "models" / name).read_text()
        await _open(client, workspace_uri(tmp_path, "models", name), text)
    for parts, text in EXTRA_FILES:
        path = tmp_path / "workspace" / pathlib.Path(*parts)
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        await _open(client, workspace_uri(tmp_path, *parts), text)

    parts, text, line_no = build_document(kind, line, pre, post)
    uri = workspace_uri(tmp_path, *parts)
    (tmp_path / "workspace" / pathlib.Path(*parts)).parent.mkdir(
        parents=True, exist_ok=True
    )
    await _open(client, uri, text)

    position = types.Position(line=line_no, character=units(line[:cursor], enc))
    labels: list[str] = []
    for _ in range(30):  # the link pass is debounced; retry until the item shows up
        result = await client.text_document_completion_async(
            types.CompletionParams(
                text_document=types.TextDocumentIdentifier(uri=uri), position=position
            )
        )
        items = [] if result is None else (
            result if isinstance(result, list) else result.items
        )
        labels = [i.label for i in items]
        item = next((i for i in items if i.label == label), None)
        if item is not None:
            new_line, visible = apply_completion(line, line_no, cursor, item, enc)
            return new_line, visible, labels
        await asyncio.sleep(0.2)
    return None, False, labels


# ── Cases ────────────────────────────────────────────────────────────────────
# (id, kind, line with `|` at the cursor, label to pick, expected final line,
#  extra source before / after the cursor line)


def case(cid, kind, marked, label, expected, pre="", post=""):
    return pytest.param(kind, marked, label, expected, pre, post, id=cid)


FK = '    ü_t: Mapped[int] = mapped_column(String(3, collation="é"), ForeignKey({}))'

CASES = [
    # REQ-CMP-05 ForeignKey strings
    case("cmp05-fk-dotted-prefix", "class", FK.format('"tags.na|"'), "tags.name",
         FK.format('"tags.name"')),
    case("cmp05-fk-after-dot-empty", "class", FK.format('"tags.|"'), "tags.id",
         FK.format('"tags.id"')),
    case("cmp05-fk-table-prefix", "class", FK.format('"us|"'), "users.id",
         FK.format('"users.id"')),
    case("cmp05-fk-sa-alias", "class", FK.format('"posts.ti|"').replace("ForeignKey", "sa.ForeignKey"),
         "posts.title", FK.format('"posts.title"').replace("ForeignKey", "sa.ForeignKey")),
    case("cmp05-fk-single-quote", "class", FK.format("'tags.na|'"), "tags.name",
         FK.format("'tags.name'")),
    # REQ-CMP-18 ForeignKeyConstraint
    case("cmp18-fkc-refcolumns", "class",
         '    __table_args__ = (ForeignKeyConstraint(["ü_id"], ["tags.na|"]),)', "tags.name",
         '    __table_args__ = (ForeignKeyConstraint(["ü_id"], ["tags.name"]),)'),
    case("cmp18-fkc-refcolumns-empty-after-dot", "class",
         '    __table_args__ = (ForeignKeyConstraint(["ü_id"], ["tags.|"]),)', "tags.id",
         '    __table_args__ = (ForeignKeyConstraint(["ü_id"], ["tags.id"]),)'),
    case("cmp18-fkc-refcolumns-kw", "class",
         '    __table_args__ = (ForeignKeyConstraint(["ü_id"], refcolumns=["tags.na|"]),)',
         "tags.name",
         '    __table_args__ = (ForeignKeyConstraint(["ü_id"], refcolumns=["tags.name"]),)'),
    case("cmp18-fkc-local-columns", "class",
         '    __table_args__ = (ForeignKeyConstraint(["ü_|"], ["tags.id"]),)', "ü_id",
         '    __table_args__ = (ForeignKeyConstraint(["ü_id"], ["tags.id"]),)'),
    # REQ-CMP-12 Index / UniqueConstraint / PrimaryKeyConstraint
    case("cmp12-index-column", "class", '    __table_args__ = (Index("ix_é", "ü_|"),)', "ü_id",
         '    __table_args__ = (Index("ix_é", "ü_id"),)'),
    case("cmp12-unique-column", "class",
         '    __table_args__ = (UniqueConstraint("ü_id", "owner_|"),)', "owner_id",
         '    __table_args__ = (UniqueConstraint("ü_id", "owner_id"),)'),
    case("cmp12-pk-column", "class",
         '    __table_args__ = (PrimaryKeyConstraint("ü_id", "i|"),)', "id",
         '    __table_args__ = (PrimaryKeyConstraint("ü_id", "id"),)'),
    # REQ-CMP-06 relationship kwargs
    case("cmp06-rel-kwarg-back-populates", "class",
         '    ü_o: Mapped["User"] = relationship("User", doc="é", back_pop|)', "back_populates=",
         '    ü_o: Mapped["User"] = relationship("User", doc="é", back_populates="")'),
    case("cmp06-rel-kwarg-cascade", "class",
         '    ü_o: Mapped["User"] = relationship("User", doc="é", casc|)', "cascade=",
         '    ü_o: Mapped["User"] = relationship("User", doc="é", cascade="")'),
    case("cmp06-rel-kwarg-foreign-keys", "class",
         '    ü_o: Mapped["User"] = relationship("User", doc="é", foreign_k|)', "foreign_keys=",
         '    ü_o: Mapped["User"] = relationship("User", doc="é", foreign_keys=[])'),
    case("cmp06-rel-kwarg-order-by", "class",
         '    ü_o: Mapped["User"] = relationship("User", doc="é", order|)', "order_by=",
         '    ü_o: Mapped["User"] = relationship("User", doc="é", order_by=)'),
    # REQ-CMP-09 back_populates
    case("cmp09-back-populates-no-quote", "class",
         '    ü_o: Mapped["User"] = relationship(doc="é", back_populates=|)', "posts",
         '    ü_o: Mapped["User"] = relationship(doc="é", back_populates="posts")'),
    case("cmp09-back-populates-no-quote-partial", "class",
         '    ü_o: Mapped["User"] = relationship(doc="é", back_populates=po|)', "posts",
         '    ü_o: Mapped["User"] = relationship(doc="é", back_populates="posts")'),
    case("cmp09-back-populates-in-quotes", "class",
         '    ü_o: Mapped["User"] = relationship(doc="é", back_populates="pro|")', "profile",
         '    ü_o: Mapped["User"] = relationship(doc="é", back_populates="profile")'),
    case("cmp09-back-populates-explicit-target", "class",
         '    ü_o: Mapped[int] = relationship("User", doc="é", back_populates="po|")', "posts",
         '    ü_o: Mapped[int] = relationship("User", doc="é", back_populates="posts")'),
    # REQ-CMP-07 lazy
    case("cmp07-lazy-in-quotes", "class",
         '    ü_o: Mapped["User"] = relationship("User", doc="é", lazy="selecti|")', "selectin",
         '    ü_o: Mapped["User"] = relationship("User", doc="é", lazy="selectin")'),
    case("cmp07-lazy-bare-partial", "class",
         '    ü_o: Mapped["User"] = relationship("User", doc="é", lazy=join|)', "joined",
         '    ü_o: Mapped["User"] = relationship("User", doc="é", lazy="joined")'),
    case("cmp07-lazy-bare-empty", "class",
         '    ü_o: Mapped["User"] = relationship("User", doc="é", lazy=|)', "raise_on_sql",
         '    ü_o: Mapped["User"] = relationship("User", doc="é", lazy="raise_on_sql")'),
    case("cmp07-lazy-underscore-token", "class",
         '    ü_o: Mapped["User"] = relationship("User", doc="é", lazy="raise_on|")', "raise_on_sql",
         '    ü_o: Mapped["User"] = relationship("User", doc="é", lazy="raise_on_sql")'),
    # REQ-CMP-08 cascade
    case("cmp08-cascade-second-token-hyphen", "class",
         '    ü_o: Mapped["User"] = relationship("User", doc="é", cascade="all, delete-or|")',
         "delete-orphan",
         '    ü_o: Mapped["User"] = relationship("User", doc="é", cascade="all, delete-orphan")'),
    case("cmp08-cascade-first-token-hyphen", "class",
         '    ü_o: Mapped["User"] = relationship("User", doc="é", cascade="save-u|")', "save-update",
         '    ü_o: Mapped["User"] = relationship("User", doc="é", cascade="save-update")'),
    case("cmp08-cascade-second-token", "class",
         '    ü_o: Mapped["User"] = relationship("User", doc="é", cascade="all, de|")', "delete",
         '    ü_o: Mapped["User"] = relationship("User", doc="é", cascade="all, delete")'),
    case("cmp08-cascade-bare-partial", "class",
         '    ü_o: Mapped["User"] = relationship("User", doc="é", cascade=del|)', "delete",
         '    ü_o: Mapped["User"] = relationship("User", doc="é", cascade="delete")'),
    # REQ-CMP-10 target model names
    case("cmp10-rel-target-model", "class", '    ü_o: Mapped[int] = relationship("Us|")', "User",
         '    ü_o: Mapped[int] = relationship("User")'),
    # REQ-CMP-24 dotted module path targets
    case("cmp24-dotted-module-segment", "class",
         '    ü_t: Mapped[int] = relationship("pkgx.sub.th|")', "thing",
         '    ü_t: Mapped[int] = relationship("pkgx.sub.thing")'),
    case("cmp24-dotted-class-after-module", "class",
         '    ü_t: Mapped[int] = relationship("pkgx.sub.thing.Th|")', "Thing",
         '    ü_t: Mapped[int] = relationship("pkgx.sub.thing.Thing")'),
    case("cmp24-dotted-contiguous-run", "class",
         '    ü_t: Mapped[int] = relationship("sub.th|")', "thing",
         '    ü_t: Mapped[int] = relationship("sub.thing")'),
    case("cmp24-dotted-models-package", "class",
         '    ü_t: Mapped[int] = relationship("models.us|")', "user",
         '    ü_t: Mapped[int] = relationship("models.user")'),
    case("cmp24-dotted-models-class", "class",
         '    ü_t: Mapped[int] = relationship("models.user.Us|")', "User",
         '    ü_t: Mapped[int] = relationship("models.user.User")'),
    # REQ-CMP-17 string-evaluated kwargs
    case("cmp17-secondary-table", "class",
         '    ü_t: Mapped[list["Tag"]] = relationship("Tag", doc="é", secondary="post_|")',
         "post_tags",
         '    ü_t: Mapped[list["Tag"]] = relationship("Tag", doc="é", secondary="post_tags")'),
    case("cmp17-secondary-model-table", "class",
         '    ü_t: Mapped[list["Tag"]] = relationship("Tag", doc="é", secondary="us|")', "users",
         '    ü_t: Mapped[list["Tag"]] = relationship("Tag", doc="é", secondary="users")'),
    case("cmp17-secondary-schema-qualified-core-table", "class",
         '    ü_t: Mapped[list["Tag"]] = relationship("Tag", doc="é", secondary="s.li|")',
         "s.link",
         '    ü_t: Mapped[list["Tag"]] = relationship("Tag", doc="é", secondary="s.link")'),
    case("cmp17-primaryjoin-attr", "class",
         '    ü_t: Mapped[list["Tag"]] = relationship("Tag", doc="é", primaryjoin="Tag.na|")',
         "name",
         '    ü_t: Mapped[list["Tag"]] = relationship("Tag", doc="é", primaryjoin="Tag.name")'),
    case("cmp17-order-by-attr", "class",
         '    ü_t: Mapped[list["Tag"]] = relationship("Tag", doc="é", order_by="Tag.na|")',
         "name",
         '    ü_t: Mapped[list["Tag"]] = relationship("Tag", doc="é", order_by="Tag.name")'),
    case("cmp17-foreign-keys-bracket-attr", "class",
         '    ü_t: Mapped[list["Tag"]] = relationship("Tag", doc="é", foreign_keys="[Tag.na|]")',
         "name",
         '    ü_t: Mapped[list["Tag"]] = relationship("Tag", doc="é", foreign_keys="[Tag.name]")'),
    case("cmp17-remote-side-attr", "class",
         '    ü_t: Mapped[list["Tag"]] = relationship("Tag", doc="é", remote_side="Tag.i|")',
         "id",
         '    ü_t: Mapped[list["Tag"]] = relationship("Tag", doc="é", remote_side="Tag.id")'),
    case("cmp17-secondaryjoin-head-model", "class",
         '    ü_t: Mapped[list["Tag"]] = relationship("Tag", doc="é", secondaryjoin="Ta|")', "Tag",
         '    ü_t: Mapped[list["Tag"]] = relationship("Tag", doc="é", secondaryjoin="Tag")'),
    case("cmp17-order-by-second-head", "class",
         '    ü_t: Mapped[list["Tag"]] = relationship("Tag", doc="é", order_by="Tag.name, Us|")',
         "User",
         '    ü_t: Mapped[list["Tag"]] = relationship("Tag", doc="é", order_by="Tag.name, User")'),
    case("cmp17-primaryjoin-after-eq", "class",
         '    ü_t: Mapped[list["Tag"]] = relationship("Tag", doc="é", primaryjoin="User.id == Tag.na|")',
         "name",
         '    ü_t: Mapped[list["Tag"]] = relationship("Tag", doc="é", primaryjoin="User.id == Tag.name")'),
    # REQ-CMP-11 mapped_column kwargs
    case("cmp11-mapped-column-nullable", "class",
         '    ü_c: Mapped[int] = mapped_column(String(3, collation="é"), nulla|)', "nullable=",
         '    ü_c: Mapped[int] = mapped_column(String(3, collation="é"), nullable=)'),
    case("cmp11-mapped-column-primary-key", "class",
         '    ü_c: Mapped[int] = mapped_column(String(3, collation="é"), prim|)', "primary_key=",
         '    ü_c: Mapped[int] = mapped_column(String(3, collation="é"), primary_key=True)'),
    case("cmp11-mapped-column-server-default", "class",
         '    ü_c: Mapped[int] = mapped_column(String(3, collation="é"), server_d|)',
         "server_default=",
         '    ü_c: Mapped[int] = mapped_column(String(3, collation="é"), server_default=)'),
    case("cmp11-mapped-column-foreignkey-snippet", "class",
         '    ü_c: Mapped[int] = mapped_column(String(3, collation="é"), Fo|)', "ForeignKey",
         '    ü_c: Mapped[int] = mapped_column(String(3, collation="é"), ForeignKey("table.col"))'),
    # REQ-CMP-13 model constructor keywords
    case("cmp13-ctor-column-kwarg", "module", 'x = User(email="é", na|)', "name=",
         'x = User(email="é", name=)'),
    case("cmp13-ctor-relationship-kwarg", "module", 'x = User(name="é", pro|)', "profile=",
         'x = User(name="é", profile=)'),
    case("cmp13-ctor-local-model-kwarg", "module", 'x = Zed(ü_id=1, ta|)', "tags=",
         'x = Zed(ü_id=1, tags=)'),
    # REQ-CMP-14 snippets (the prefix must be the first token, so no earlier non-ASCII)
    case("cmp14-root-snippet", "module", "saor|", "saorm",
         "from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column, relationship"),
    case("cmp14-class-snippet", "class", "    sap|", "sapk",
         "    id: Mapped[int] = mapped_column(primary_key=True)"),
    # REQ-CMP-21 association_proxy
    case("cmp21-proxy-relationship-name", "class", '    ü_n = association_proxy("ta|", "name")',
         "tags", '    ü_n = association_proxy("tags", "name")'),
    case("cmp21-proxy-target-attribute", "class", '    ü_n = association_proxy("tags", "na|")',
         "name", '    ü_n = association_proxy("tags", "name")'),
    case("cmp21-proxy-target-attribute-kw", "class",
         '    ü_n = association_proxy("tags", attr="na|")', "name",
         '    ü_n = association_proxy("tags", attr="name")'),
    # REQ-CMP-22 validates
    case("cmp22-validates-relationship", "class", '    @validates("ü_id", "ta|")', "tags",
         '    @validates("ü_id", "tags")', post=VALIDATOR_POST),
    case("cmp22-validates-column", "class", '    @validates("ü_|")', "ü_id",
         '    @validates("ü_id")', post=VALIDATOR_POST),
    # REQ-CMP-23 Mapped["…"]
    case("cmp23-mapped-direct", "class", '    ü_o: Mapped["Us|"] = relationship()', "User",
         '    ü_o: Mapped["User"] = relationship()'),
    case("cmp23-mapped-list", "class", '    ü_o: Mapped[list["Pos|"]] = relationship()', "Post",
         '    ü_o: Mapped[list["Post"]] = relationship()'),
    case("cmp23-mapped-optional", "class", '    ü_o: Mapped[Optional["Com|"]] = relationship()',
         "Comment", '    ü_o: Mapped[Optional["Comment"]] = relationship()'),
    # REQ-CMP-03 op.
    case("cmp03-op-dot-empty", "migration", '    ü = op.|', "drop_table",
         '    ü = op.drop_table("table")'),
    case("cmp03-op-dot-partial", "migration", '    ü = op.add_|', "add_column",
         '    ü = op.add_column("table", sa.Column("name", sa.String))'),
    case("cmp03-op-dot-partial-one-letter", "migration", '    ü = op.cr|', "create_index",
         '    ü = op.create_index("name", "table", ["column"])'),
    # REQ-CMP-04 op table / column args
    case("cmp04-op-drop-table", "migration", '    é = "é"; op.drop_table("po|")', "posts",
         '    é = "é"; op.drop_table("posts")'),
    case("cmp04-op-add-column-table", "migration",
         '    é = "é"; op.add_column("us|", sa.Column("x", sa.Integer))', "users",
         '    é = "é"; op.add_column("users", sa.Column("x", sa.Integer))'),
    case("cmp04-op-drop-column", "migration", '    é = "é"; op.drop_column("posts", "ti|")', "title",
         '    é = "é"; op.drop_column("posts", "title")'),
    case("cmp04-op-alter-column", "migration",
         '    é = "é"; op.alter_column("posts", "auth|", nullable=True)', "author_id",
         '    é = "é"; op.alter_column("posts", "author_id", nullable=True)'),
    case("cmp04-op-table-name-kw", "migration",
         '    é = "é"; op.drop_index("ix_é", table_name="po|")', "posts",
         '    é = "é"; op.drop_index("ix_é", table_name="posts")'),
    case("cmp04-batch-op-drop-column", "migration", '        batch_op.drop_column("ti|")', "title",
         '        batch_op.drop_column("title")',
         pre='    with op.batch_alter_table("posts") as batch_op:\n        é = "é"\n'),
    # REQ-CMP-18 op.create_table inner constructs
    case("cmp18-op-create-table-unique", "migration",
         '    op.create_table("tags", sa.Column("é", sa.Integer), sa.UniqueConstraint("na|"))',
         "name",
         '    op.create_table("tags", sa.Column("é", sa.Integer), sa.UniqueConstraint("name"))'),
    case("cmp18-op-create-table-pk", "migration",
         '    op.create_table("tags", sa.Column("é", sa.Integer), sa.PrimaryKeyConstraint("i|"))',
         "id",
         '    op.create_table("tags", sa.Column("é", sa.Integer), sa.PrimaryKeyConstraint("id"))'),
    case("cmp18-op-create-table-index", "migration",
         '    op.create_table("tags", sa.Column("é", sa.Integer), sa.Index("ix_é", "na|"))',
         "name",
         '    op.create_table("tags", sa.Column("é", sa.Integer), sa.Index("ix_é", "name"))'),
    case("cmp18-op-create-table-fkc-local", "migration",
         '    op.create_table("posts", sa.Column("é", sa.Integer), sa.ForeignKeyConstraint(["auth|"], ["users.id"]))',
         "author_id",
         '    op.create_table("posts", sa.Column("é", sa.Integer), sa.ForeignKeyConstraint(["author_id"], ["users.id"]))'),
    case("cmp18-op-create-table-fkc-refcolumns", "migration",
         '    op.create_table("posts", sa.Column("é", sa.Integer), sa.ForeignKeyConstraint(["author_id"], ["users.na|"]))',
         "users.name",
         '    op.create_table("posts", sa.Column("é", sa.Integer), sa.ForeignKeyConstraint(["author_id"], ["users.name"]))'),
    # REQ-CMP-19 op.create_foreign_key
    case("cmp19-create-fk-local-cols", "migration",
         '    op.create_foreign_key("fk_é", "posts", "users", ["auth|"], ["id"])', "author_id",
         '    op.create_foreign_key("fk_é", "posts", "users", ["author_id"], ["id"])'),
    case("cmp19-create-fk-remote-cols", "migration",
         '    op.create_foreign_key("fk_é", "posts", "users", ["author_id"], ["na|"])', "name",
         '    op.create_foreign_key("fk_é", "posts", "users", ["author_id"], ["name"])'),
    case("cmp19-create-fk-referent-table", "migration",
         '    op.create_foreign_key("fk_é", "posts", "us|", ["author_id"], ["id"])', "users",
         '    op.create_foreign_key("fk_é", "posts", "users", ["author_id"], ["id"])'),
    case("cmp19-batch-create-fk-local-cols", "migration",
         '        batch_op.create_foreign_key("fk_é", "users", ["auth|"], ["id"])', "author_id",
         '        batch_op.create_foreign_key("fk_é", "users", ["author_id"], ["id"])',
         pre='    with op.batch_alter_table("posts") as batch_op:\n'),
    # REQ-CMP-20 create_index / create_unique_constraint / create_primary_key
    case("cmp20-create-index-columns", "migration",
         '    op.create_index("ix_é", "posts", ["ti|"])', "title",
         '    op.create_index("ix_é", "posts", ["title"])'),
    case("cmp20-create-index-table", "migration",
         '    op.create_index("ix_é", "po|", ["title"])', "posts",
         '    op.create_index("ix_é", "posts", ["title"])'),
    case("cmp20-create-index-columns-kw", "migration",
         '    op.create_index("ix_é", "posts", columns=["ti|"])', "title",
         '    op.create_index("ix_é", "posts", columns=["title"])'),
    case("cmp20-create-unique-constraint-columns", "migration",
         '    op.create_unique_constraint("uq_é", "users", ["em|"])', "email",
         '    op.create_unique_constraint("uq_é", "users", ["email"])'),
    case("cmp20-create-primary-key-columns", "migration",
         '    op.create_primary_key("pk_é", "tags", ["i|"])', "id",
         '    op.create_primary_key("pk_é", "tags", ["id"])'),
    case("cmp20-batch-create-index-columns", "migration",
         '        batch_op.create_index("ix_é", ["ti|"])', "title",
         '        batch_op.create_index("ix_é", ["title"])',
         pre='    with op.batch_alter_table("posts") as batch_op:\n'),
]


@pytest.mark.parametrize("client", ENCODINGS, indirect=True)
@pytest.mark.parametrize("kind,marked,label,expected,pre,post", CASES)
async def test_req_cmp_25_01_applied_item_yields_intended_line(
    client: LanguageClient,
    tmp_path: pathlib.Path,
    kind,
    marked,
    label,
    expected,
    pre,
    post,
):
    """Applying the picked item as an editor would gives exactly ``expected``,
    and the editor's client-side filter keeps the item visible."""
    enc = client.init_result.capabilities.position_encoding
    assert enc in (ENC_UTF8, ENC_UTF16)
    new_line, visible, labels = await complete_and_apply(
        client, tmp_path, enc, kind, marked, label, pre, post
    )
    assert new_line is not None, (
        f"{label!r} not offered at {marked!r}; offered: {labels[:25]}"
    )
    problems = []
    if new_line != expected:
        problems.append(f"line after apply: {new_line!r}\n  expected:        {expected!r}")
    if not visible:
        problems.append("client-side filtering would hide the item")
    assert not problems, f"{marked!r} + {label!r}: " + "; ".join(problems)
