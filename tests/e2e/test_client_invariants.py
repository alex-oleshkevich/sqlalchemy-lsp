"""Client-observable invariants for every non-completion feature (E17 REQ-TST-03, tag ``req_e2e_04``).

Unit tests assert the server's raw output shape.  An editor does something
with that output: it draws it (tokens, hints, highlights, links, lenses), walks
it (selection chains, type hierarchy, definition targets) or *applies* it
(code actions, fix-all, rename).  These tests play the editor: they sweep every
fixture workspace plus a unicode-heavy model + migration written into
``tmp_path``, in both position encodings, and check what a real client would
observe -- ranges on character boundaries inside the document, the covered text
being the expected name, edits applying cleanly to Python that still compiles
and still gets diagnosed, string <-> expression toggles round-tripping.

Every failing invariant is reported with the document, position and the text
involved so a failure is its own minimal repro.
"""

from __future__ import annotations

import asyncio
import io
import pathlib
import re
import shutil
import tokenize
from dataclasses import dataclass, field
from urllib.parse import unquote, urlparse

import pytest
import pytest_lsp
from lsprotocol import types
from pytest_lsp import ClientServerConfig, LanguageClient

from conftest import (
    _FIXTURES_DIR,
    _SERVER_BIN,
    _capabilities,
    ENC_UTF8,
    ENC_UTF16,
    units,
    wait_for_uri_diagnostics,
)

# ── The extra unicode-heavy workspace (written into tmp_path) ────────────────

UNICODE_MODELS = '''\
"""Modèles de démonstration — 名前 😀."""
from __future__ import annotations

from typing import List, Optional

from sqlalchemy import Column, ForeignKey, Integer, JSON, String, Table
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column, relationship


class Base(DeclarativeBase):
    pass


étiquettes_livres = Table(
    "étiquettes_livres",
    Base.metadata,
    Column("ü_id", Integer, ForeignKey("livres.id"), primary_key=True),
    Column("é_id", Integer, ForeignKey("étiquettes.id"), primary_key=True),
)
ü_é_table = Table("ü_é_table", Base.metadata, Column("é😀", Integer, ForeignKey("livres.id")), Column("ü", Integer, ForeignKey("étiquettes.id")))  # 名前


class Auteur(Base):
    __tablename__ = "auteurs"

    id: Mapped[int] = mapped_column(Integer, primary_key=True)
    nom_é: Mapped[str] = mapped_column(String(50), comment="é😀 nom")
    livres: Mapped[List["Livre"]] = relationship("Livre", back_populates="écrivain", doc="名前 😀")


class Étiquette(Base):
    __tablename__ = "étiquettes"

    id: Mapped[int] = mapped_column(Integer, primary_key=True)
    libellé: Mapped[str] = mapped_column(String(20))
    livres: Mapped[List["Livre"]] = relationship("Livre", secondary="étiquettes_livres", back_populates="étiquettes", doc="é😀")


class Livre(Base):
    __tablename__ = "livres"

    id: Mapped[int] = mapped_column(Integer, primary_key=True)
    ü_id: Mapped[int] = mapped_column(Integer, ForeignKey("auteurs.id"), comment="é😀")
    ré_id: Mapped[Optional[int]] = mapped_column(Integer, ForeignKey("étiquettes.id"), nullable=True)
    écrivain: Mapped["Auteur"] = relationship("Auteur", back_populates="livres", primaryjoin="Auteur.id == Livre.ü_id", foreign_keys="Livre.ü_id", order_by="Auteur.nom_é", doc="é 😀")
    étiquettes: Mapped[List["Étiquette"]] = relationship(Étiquette, secondary=étiquettes_livres, back_populates="livres", doc="名前")


class Défaut(Base):
    __tablename__ = "défauts"

    id: Mapped[int] = mapped_column(Integer, primary_key=True)
    prénom: Mapped[Optional[str]] = mapped_column(nullable=False)
    étiquettes: Mapped[list] = mapped_column(JSON, default=[])
    auteur_id: Mapped[int] = mapped_column(ForeignKey("auteurs.id"), nullable=True, comment="é😀")
    auteur2_id: Mapped[int] = mapped_column(Integer, ForeignKey(Auteur.id), comment="é😀")
    auteur: Mapped["Auteur"] = relationship("Auteur", doc="é😀")
'''

UNICODE_MIGRATION_1 = '''\
"""Création initiale — 名前 😀

Revision ID: r0001
Revises:
"""
from alembic import op
import sqlalchemy as sa

revision = "r0001"
down_revision = None
branch_labels = None
depends_on = None


def upgrade() -> None:
    op.create_table("auteurs", sa.Column("id", sa.Integer, primary_key=True), sa.Column("nom_é", sa.String(50)))  # é😀
    op.create_table(
        "livres",
        sa.Column("id", sa.Integer, primary_key=True),
        sa.Column("ü_id", sa.Integer, sa.ForeignKey("auteurs.id"), nullable=False),
    )
    op.add_column("livres", sa.Column("é😀", sa.Integer, sa.ForeignKey("auteurs.id")))
    op.create_foreign_key("fk_é", "livres", "auteurs", ["ü_id"], ["id"])
    op.create_index("ix_é😀", "livres", ["ü_id"])


def downgrade() -> None:
    op.drop_column("livres", "é😀")
    op.drop_table("livres")
    op.drop_table("auteurs")
'''

UNICODE_MIGRATION_2 = '''\
"""Suite — é 名前."""
from alembic import op
import sqlalchemy as sa

revision = "r0002"
down_revision = "r0001"
branch_labels = None
depends_on = None


def upgrade() -> None:
    op.add_column("auteurs", sa.Column("bio_é", sa.Text, nullable=True))  # 名前 😀
    op.create_table("étiquettes", sa.Column("id", sa.Integer, primary_key=True), sa.Column("libellé", sa.String(20)))


def downgrade() -> None:
    op.drop_table("étiquettes")
    op.drop_column("auteurs", "bio_é")
'''


def _write_unicode_workspace(root: pathlib.Path) -> None:
    (root / "migrations" / "versions").mkdir(parents=True)
    (root / "pyproject.toml").write_text('[project]\nname = "unicode-fixture"\n', encoding="utf-8")
    (root / "models.py").write_text(UNICODE_MODELS, encoding="utf-8")
    (root / "migrations" / "versions" / "0001_init.py").write_text(UNICODE_MIGRATION_1, encoding="utf-8")
    (root / "migrations" / "versions" / "0002_more.py").write_text(UNICODE_MIGRATION_2, encoding="utf-8")


WORKSPACES = ["clean_blog", "non_ascii", "fixes", "annotated_alias", "unicode"]
ENCODINGS = {"utf8": ENC_UTF8, "utf16": ENC_UTF16}
CONFIGS = [
    pytest.param((ws, enc), id=f"{ws}-{enc_name}")
    for ws in WORKSPACES
    for enc_name, enc in ENCODINGS.items()
]
sweep = pytest.mark.parametrize("opt_client", CONFIGS, indirect=True)


# ── Documents and position arithmetic in the negotiated encoding ─────────────

class Bad(Exception):
    """An invariant violation; the message is the repro."""


class Doc:
    def __init__(self, uri: str, path: pathlib.Path | None, text: str, enc):
        self.uri, self.path, self.text, self.enc = uri, path, text, enc
        self.lines = text.split("\n")
        self.starts = []
        off = 0
        for line in self.lines:
            self.starts.append(off)
            off += len(line) + 1

    @property
    def name(self) -> str:
        return self.path.name if self.path else self.uri

    def char(self, line: int, col: int) -> int:
        """Character index of (line, col); raises Bad off the line or inside a character."""
        if not 0 <= line < len(self.lines):
            raise Bad(f"line {line} outside document of {len(self.lines)} lines")
        text = self.lines[line]
        if self.enc == ENC_UTF8:
            raw, size, codec = text.encode("utf-8"), 1, "utf-8"
        else:
            raw, size, codec = text.encode("utf-16-le"), 2, "utf-16-le"
        if col < 0 or col * size > len(raw):
            raise Bad(f"{line}:{col} past end of line ({len(raw) // size} units): {text!r}")
        try:
            return len(raw[: col * size].decode(codec))
        except UnicodeDecodeError:
            raise Bad(f"{line}:{col} falls inside a character of {text!r}") from None

    def offset(self, pos) -> int:
        ch = self.char(pos.line, pos.character)  # raises Bad off the document
        return self.starts[pos.line] + ch

    def pos_at(self, off: int) -> types.Position:
        line = max(i for i, s in enumerate(self.starts) if s <= off)
        return types.Position(line=line, character=units(self.lines[line][: off - self.starts[line]], self.enc))

    def whole(self) -> types.Range:
        last = len(self.lines) - 1
        return types.Range(
            start=types.Position(line=0, character=0),
            end=types.Position(line=last, character=units(self.lines[last], self.enc)),
        )

    def slice(self, rng) -> str:
        a, b = self.offset(rng.start), self.offset(rng.end)
        if b < a:
            raise Bad(f"range ends before it starts: {_fmt(rng)}")
        return self.text[a:b]

    def ctx(self, rng) -> str:
        return f"{self.name}:{_fmt(rng)} {self.slice(rng)!r}"


def _fmt(r) -> str:
    return f"{r.start.line}:{r.start.character}-{r.end.line}:{r.end.character}"


def _pt(p) -> tuple[int, int]:
    return (p.line, p.character)


def _contains(outer, inner) -> bool:
    return _pt(outer.start) <= _pt(inner.start) and _pt(inner.end) <= _pt(outer.end)


def _namelike(text: str) -> str | None:
    """Why ``text`` is not a plain name, or None.  Dots may join segments."""
    if not text:
        return "empty"
    if any(c.isspace() for c in text):
        return "contains whitespace"
    if any(c in "'\"" for c in text):
        return "contains a quote"
    if text.startswith(".") or text.endswith("."):
        return "dot at an edge"
    return None


@dataclass
class Session:
    enc: object
    root: pathlib.Path
    docs: dict[str, Doc]
    versions: dict[str, int] = field(default_factory=dict)
    baseline: dict[str, list] = field(default_factory=dict)
    orig: dict[str, Doc] = field(default_factory=dict)
    extra: dict[str, Doc] = field(default_factory=dict)

    def doc_for(self, uri: str) -> Doc:
        if uri in self.docs:
            return self.docs[uri]
        if uri not in self.extra:
            path = pathlib.Path(unquote(urlparse(uri).path))
            if not path.exists():
                raise Bad(f"target file does not exist: {uri}")
            self.extra[uri] = Doc(uri, path, path.read_text(encoding="utf-8"), self.enc)
        return self.extra[uri]


@pytest_lsp.fixture(
    config=ClientServerConfig(server_command=[str(_SERVER_BIN), "lsp"]),
)
async def opt_client(request, lsp_client: LanguageClient, tmp_path: pathlib.Path):
    """A session with the opt-in features on, every workspace .py opened, one encoding."""
    ws, enc = request.param
    workspace = tmp_path / "workspace"
    if ws == "unicode":
        _write_unicode_workspace(workspace)
    else:
        shutil.copytree(_FIXTURES_DIR / ws, workspace)
    root_uri = workspace.as_uri()
    lsp_client.init_result = await lsp_client.initialize_session(
        types.InitializeParams(
            capabilities=_capabilities([enc]),
            root_uri=root_uri,
            workspace_folders=[types.WorkspaceFolder(uri=root_uri, name="workspace")],
            initialization_options={"semanticTokens": True, "typeHierarchy": True},
        )
    )
    negotiated = lsp_client.init_result.capabilities.position_encoding or ENC_UTF16
    assert negotiated == enc, f"offered only {enc}, server chose {negotiated}"
    docs: dict[str, Doc] = {}
    for path in sorted(workspace.rglob("*.py")):
        text = path.read_text(encoding="utf-8")
        compile(text, str(path), "exec")
        uri = path.as_uri()
        docs[uri] = Doc(uri, path.relative_to(workspace), text, enc)
    sess = Session(enc=enc, root=workspace, docs=docs, versions={u: 1 for u in docs}, orig=dict(docs))
    for uri, doc in docs.items():
        lsp_client.text_document_did_open(
            types.DidOpenTextDocumentParams(
                text_document=types.TextDocumentItem(
                    uri=uri, language_id="python", version=1, text=doc.text
                )
            )
        )
        await wait_for_uri_diagnostics(lsp_client, uri)
    await asyncio.sleep(0.5)  # let the debounced cross-file link pass run
    lsp_client.sess = sess
    yield
    await lsp_client.shutdown_session()


# ── Sweep helpers ─────────────────────────────────────────────────────────────

WORD = re.compile(r"\w+")


def sample_positions(doc: Doc, cap_nonascii: int = 260, cap_other: int = 70) -> list[types.Position]:
    """Word starts and ends; every one on a line with non-ASCII text, a stride of the rest."""
    na, other = [], []
    for ln, line in enumerate(doc.lines):
        bucket = other if line.isascii() else na
        seen = set()
        for m in WORD.finditer(line):
            for idx in (m.start(), m.end()):
                if idx not in seen:
                    seen.add(idx)
                    bucket.append(
                        types.Position(line=ln, character=units(line[:idx], doc.enc))
                    )
    if len(other) > cap_other:
        step = len(other) / cap_other
        other = [other[int(i * step)] for i in range(cap_other)]
    return na[:cap_nonascii] + other


async def run_all(fn, items, size: int = 16) -> list:
    out = []
    for i in range(0, len(items), size):
        out.extend(await asyncio.gather(*(fn(x) for x in items[i : i + size]), return_exceptions=True))
    return out


def verdict(fails: list[str]) -> None:
    uniq = list(dict.fromkeys(fails))
    assert not uniq, f"{len(uniq)} invariant violation(s):\n" + "\n".join(uniq[:40])


def _tid(p) -> types.TextDocumentIdentifier:
    return types.TextDocumentIdentifier(uri=p)


async def _pull(client, uri):
    report = await client.text_document_diagnostic_async(
        types.DocumentDiagnosticParams(text_document=_tid(uri))
    )
    return list(getattr(report, "items", None) or [])


async def _poll(fetch, ok=lambda r: bool(r), timeout: float = 3.0):
    """Last value of ``fetch`` once ``ok`` holds (or after ``timeout``, whatever it is)."""
    loop = asyncio.get_running_loop()
    deadline = loop.time() + timeout
    while True:
        value = await fetch()
        if ok(value) or loop.time() > deadline:
            return value
        await asyncio.sleep(0.1)


def _check_range(doc: Doc, rng, what: str, *, name: bool = True, single_line: bool = True):
    """In-bounds, boundary-aligned, ordered (and by default one non-empty name-like line)."""
    text = doc.slice(rng)
    if single_line and rng.start.line != rng.end.line:
        raise Bad(f"{what} spans lines: {doc.ctx(rng)}")
    if name:
        why = _namelike(text)
        if why:
            raise Bad(f"{what} {why}: {doc.ctx(rng)}")
    return text


def _diag_problems(doc: Doc, diags: list, label: str) -> list[str]:
    out = []
    for d in diags:
        try:
            doc.slice(d.range)
            if not d.message:
                raise Bad("empty message")
            for ri in d.related_information or []:
                if ri.location.uri == doc.uri:
                    doc.slice(ri.location.range)
        except Bad as e:
            out.append(f"{label} diagnostic {d.code} {_fmt(d.range)}: {e}")
    return out


# ═══ 01 diagnostics (what the editor underlines) ═════════════════════════════

@sweep
async def test_req_e2e_04_01_diagnostic_ranges_are_valid_in_the_document(opt_client: LanguageClient):
    sess, fails = opt_client.sess, []
    for doc in sess.docs.values():
        fails += _diag_problems(doc, await _pull(opt_client, doc.uri), doc.name)
    verdict(fails)


# ═══ 02 semantic tokens ══════════════════════════════════════════════════════

T_ENUM_MEMBER = 4


def _decode(data: list[int]):
    assert len(data) % 5 == 0, f"token data length {len(data)} is not a multiple of 5"
    out, line, col = [], 0, 0
    for i in range(0, len(data), 5):
        dl, ds, length, tt, mods = data[i : i + 5]
        line += dl
        col = ds if dl else col + ds
        out.append((line, col, length, tt, mods))
    return out


@sweep
async def test_req_e2e_04_02_semantic_tokens_are_well_formed_names(opt_client: LanguageClient):
    client, sess, fails = opt_client, opt_client.sess, []
    legend = client.init_result.capabilities.semantic_tokens_provider.legend
    full_provider = client.init_result.capabilities.semantic_tokens_provider
    for doc in sess.docs.values():
        async def fetch(doc=doc):
            return await client.text_document_semantic_tokens_full_async(
                types.SemanticTokensParams(text_document=_tid(doc.uri))
            )

        res = await _poll(fetch, ok=lambda r: r is not None and bool(r.data))
        if res is None:
            continue
        try:
            toks = _decode(res.data)
        except AssertionError as e:
            fails.append(f"{doc.name}: {e}")
            continue
        prev_end = (-1, -1)
        for line, col, length, tt, mods in toks:
            tag = f"{doc.name} token@{line}:{col}+{length}"
            try:
                if length <= 0:
                    raise Bad("zero or negative length")
                if tt >= len(legend.token_types) or mods >> len(legend.token_modifiers):
                    raise Bad(f"type {tt}/modifiers {mods} outside the legend")
                rng = types.Range(
                    start=types.Position(line=line, character=col),
                    end=types.Position(line=line, character=col + length),
                )
                text = doc.slice(rng)  # in bounds, on one line, on character boundaries
                if (line, col) < prev_end:
                    raise Bad(f"overlaps or unsorted: starts before previous token end {prev_end}")
                prev_end = (line, col + length)
                if any(c.isspace() or c in "'\"" for c in text) or text[0] in ".-" or text[-1] in ".-":
                    raise Bad(f"not a bare name: {doc.ctx(rng)}")
            except Bad as e:
                fails.append(f"{tag}: {e}")
        if getattr(full_provider, "range", None):
            r = await client.text_document_semantic_tokens_range_async(
                types.SemanticTokensRangeParams(text_document=_tid(doc.uri), range=doc.whole())
            )
            if r is None or r.data != res.data:
                fails.append(f"{doc.name}: whole-document range tokens differ from full tokens")
    verdict(fails)


# ═══ 03 selection ranges ═════════════════════════════════════════════════════

@sweep
async def test_req_e2e_04_03_selection_chains_nest_strictly_and_contain_the_position(
    opt_client: LanguageClient,
):
    client, sess, fails = opt_client, opt_client.sess, []
    for doc in sess.docs.values():
        positions = sample_positions(doc)
        res = await client.text_document_selection_range_async(
            types.SelectionRangeParams(text_document=_tid(doc.uri), positions=positions)
        )
        if res is None:
            continue
        if len(res) != len(positions):
            fails.append(f"{doc.name}: {len(positions)} positions but {len(res)} chains")
            continue
        for pos, sel in zip(positions, res):
            tag = f"{doc.name} @{pos.line}:{pos.character}"
            try:
                if not _contains(sel.range, types.Range(start=pos, end=pos)):
                    raise Bad(f"innermost range {doc.ctx(sel.range)} does not contain the position")
                child = sel
                while child.parent is not None:
                    parent = child.parent
                    doc.slice(parent.range)
                    if not _contains(parent.range, child.range) or parent.range == child.range:
                        raise Bad(
                            f"parent {doc.ctx(parent.range)} does not strictly contain child {doc.ctx(child.range)}"
                        )
                    child = parent
                doc.slice(sel.range)
            except Bad as e:
                fails.append(f"{tag}: {e}")
    verdict(fails)


# ═══ 04 inlay hints ══════════════════════════════════════════════════════════

def _string_spans(doc: Doc) -> list[tuple[tuple[int, int], tuple[int, int]]]:
    """(row, char col) spans of STRING tokens; rows are 0-based like LSP lines."""
    spans = []
    for tok in tokenize.generate_tokens(io.StringIO(doc.text).readline):
        if tok.type == tokenize.STRING:
            spans.append(((tok.start[0] - 1, tok.start[1]), (tok.end[0] - 1, tok.end[1])))
    return spans


@sweep
async def test_req_e2e_04_04_inlay_hints_sit_on_boundaries_outside_names_and_strings(
    opt_client: LanguageClient,
):
    client, sess, fails = opt_client, opt_client.sess, []
    for doc in sess.docs.values():
        async def fetch(doc=doc):
            return await client.text_document_inlay_hint_async(
                types.InlayHintParams(text_document=_tid(doc.uri), range=doc.whole())
            )

        hints = await _poll(fetch)
        spans = _string_spans(doc)
        for h in hints or []:
            tag = f"{doc.name} hint@{h.position.line}:{h.position.character}"
            try:
                ci = doc.char(h.position.line, h.position.character)
                line = doc.lines[h.position.line]
                label = h.label if isinstance(h.label, str) else "".join(p.value for p in h.label)
                if not label.strip():
                    raise Bad("empty label")
                if 0 < ci < len(line) and (line[ci - 1].isalnum() or line[ci - 1] == "_") and (
                    line[ci].isalnum() or line[ci] == "_"
                ):
                    raise Bad(f"inside identifier {line[max(0, ci - 8) : ci + 8]!r}")
                here = (h.position.line, ci)
                for start, end in spans:
                    if start < here < end:
                        raise Bad(f"inside a string literal {line!r}")
            except Bad as e:
                fails.append(f"{tag}: {e}")
    verdict(fails)


# ═══ 05 document highlight ═══════════════════════════════════════════════════

@sweep
async def test_req_e2e_04_05_document_highlights_cover_names_and_include_the_cursor(
    opt_client: LanguageClient,
):
    client, sess, fails = opt_client, opt_client.sess, []
    for doc in sess.docs.values():
        async def hl(pos, doc=doc):
            return pos, await client.text_document_document_highlight_async(
                types.DocumentHighlightParams(text_document=_tid(doc.uri), position=pos)
            )

        positions = sample_positions(doc)
        results = await run_all(hl, positions)
        rechecked = 0
        for pos, r in zip(positions, results):
            tag = f"{doc.name} @{pos.line}:{pos.character}"
            if isinstance(r, Exception):
                fails.append(f"{tag}: request failed: {r}")
                continue
            _, res = r
            if res is None:
                continue
            try:
                if not res:
                    raise Bad("empty list instead of null (blanks other servers' highlights)")
                here = types.Range(start=pos, end=pos)
                for h in res:
                    _check_range(doc, h.range, "highlight")
                if not any(_contains(h.range, here) for h in res):
                    raise Bad("no highlight contains the cursor: " + ", ".join(doc.ctx(h.range) for h in res))
                # Same symbol from any of its occurrences answers the same set.
                if rechecked < 3:
                    rechecked += 1
                    want = sorted(_fmt(h.range) for h in res)
                    for h in res[:3]:
                        _, again = await hl(h.range.start)
                        if again is None:
                            continue  # identifier site: the Python server's job (REQ-HLT-02)
                        got = sorted(_fmt(x.range) for x in again)
                        if got != want:
                            raise Bad(
                                f"asking at {doc.ctx(h.range)} gives {got}, asking at the cursor gives {want}"
                            )
            except Bad as e:
                fails.append(f"{tag}: {e}")
    verdict(fails)


# ═══ 06 document links ═══════════════════════════════════════════════════════

@sweep
async def test_req_e2e_04_06_document_links_cover_names_and_target_real_files(
    opt_client: LanguageClient,
):
    client, sess, fails = opt_client, opt_client.sess, []
    for doc in sess.docs.values():
        async def fetch(doc=doc):
            return await client.text_document_document_link_async(
                types.DocumentLinkParams(text_document=_tid(doc.uri))
            )

        links = await _poll(fetch)
        prev = None
        for link in sorted(links or [], key=lambda l: _pt(l.range.start)):
            try:
                _check_range(doc, link.range, "link")
                if prev is not None and _pt(link.range.start) < _pt(prev.range.end):
                    raise Bad(f"overlaps {doc.ctx(prev.range)}")
                prev = link
                if link.target:
                    parsed = urlparse(link.target)
                    if parsed.scheme == "file" and not pathlib.Path(unquote(parsed.path)).exists():
                        raise Bad(f"target {link.target} does not exist")
            except Bad as e:
                fails.append(f"{doc.name} link@{_fmt(link.range)}: {e}")
    verdict(fails)


# ═══ 07 definition / 08 references ═══════════════════════════════════════════

def _locs(res) -> list:
    if res is None:
        return []
    return [res] if isinstance(res, (types.Location, types.LocationLink)) else list(res)


@sweep
async def test_req_e2e_04_07_definition_targets_are_names_inside_their_files(
    opt_client: LanguageClient,
):
    client, sess, fails = opt_client, opt_client.sess, []
    for doc in sess.docs.values():
        async def goto(pos, doc=doc):
            return await client.text_document_definition_async(
                types.DefinitionParams(text_document=_tid(doc.uri), position=pos)
            )

        positions = sample_positions(doc)
        for pos, res in zip(positions, await run_all(goto, positions)):
            tag = f"{doc.name} @{pos.line}:{pos.character}"
            if isinstance(res, Exception):
                fails.append(f"{tag}: request failed: {res}")
                continue
            for loc in _locs(res):
                try:
                    if isinstance(loc, types.LocationLink):
                        if loc.origin_selection_range is not None:
                            _check_range(doc, loc.origin_selection_range, "origin range")
                            if not _contains(
                                loc.origin_selection_range, types.Range(start=pos, end=pos)
                            ):
                                raise Bad(
                                    f"origin range {doc.ctx(loc.origin_selection_range)} misses the cursor"
                                )
                        tdoc = sess.doc_for(loc.target_uri)
                        tdoc.slice(loc.target_range)
                        _check_range(tdoc, loc.target_selection_range, "target selection")
                        if not _contains(loc.target_range, loc.target_selection_range):
                            raise Bad("target selection range not inside target range")
                    else:
                        tdoc = sess.doc_for(loc.uri)
                        _check_range(tdoc, loc.range, "definition", single_line=False)
                except Bad as e:
                    fails.append(f"{tag}: {e}")
    verdict(fails)


@sweep
async def test_req_e2e_04_08_references_are_distinct_names_inside_their_files(
    opt_client: LanguageClient,
):
    client, sess, fails = opt_client, opt_client.sess, []
    for doc in sess.docs.values():
        async def refs(arg, doc=doc):
            pos, decl = arg
            return await client.text_document_references_async(
                types.ReferenceParams(
                    text_document=_tid(doc.uri),
                    position=pos,
                    context=types.ReferenceContext(include_declaration=decl),
                )
            )

        positions = sample_positions(doc, cap_nonascii=120, cap_other=40)
        work = [(p, d) for p in positions for d in (True, False)]
        results = await run_all(refs, work)
        by_pos: dict = {}
        for (pos, decl), res in zip(work, results):
            tag = f"{doc.name} @{pos.line}:{pos.character} decl={decl}"
            if isinstance(res, Exception):
                fails.append(f"{tag}: request failed: {res}")
                continue
            by_pos[(pos.line, pos.character, decl)] = res or []
            seen = set()
            for loc in res or []:
                try:
                    tdoc = sess.doc_for(loc.uri)
                    text = _check_range(tdoc, loc.range, "reference", name=False, single_line=False)
                    if why := _namelike(text.strip("'\"")):
                        raise Bad(f"reference {why}: {tdoc.ctx(loc.range)}")
                    key = (loc.uri, _fmt(loc.range))
                    if key in seen:
                        raise Bad(f"duplicate location {tdoc.ctx(loc.range)}")
                    seen.add(key)
                except Bad as e:
                    fails.append(f"{tag}: {e}")
        for (ln, ch, decl), res in by_pos.items():
            if decl is False and len(res) > len(by_pos.get((ln, ch, True), res)):
                fails.append(
                    f"{doc.name} @{ln}:{ch}: more references without the declaration than with it"
                )
    verdict(fails)


# ═══ 09 code lens ════════════════════════════════════════════════════════════

def _walk_positions(doc_for, node, tag, default_uri=None):
    """Validate every position / range / location nested in command arguments."""
    if isinstance(node, list):
        for x in node:
            _walk_positions(doc_for, x, tag, default_uri)
    elif isinstance(node, dict):
        if "uri" in node and "range" in node:
            d = doc_for(node["uri"])
            r = node["range"]
            d.slice(types.Range(
                start=types.Position(**r["start"]), end=types.Position(**r["end"])))
        elif "line" in node and "character" in node:
            if default_uri is None:
                return
            d = doc_for(default_uri)
            d.char(node["line"], node["character"])
        else:
            for v in node.values():
                _walk_positions(doc_for, v, tag, default_uri)


@sweep
async def test_req_e2e_04_09_code_lenses_sit_on_their_names_and_resolve_inside_files(
    opt_client: LanguageClient,
):
    client, sess, fails = opt_client, opt_client.sess, []
    for doc in sess.docs.values():
        async def fetch(doc=doc):
            return await client.text_document_code_lens_async(
                types.CodeLensParams(text_document=_tid(doc.uri))
            )

        lenses = await _poll(fetch)
        for lens in lenses or []:
            tag = f"{doc.name} lens@{_fmt(lens.range)}"
            try:
                text = _check_range(doc, lens.range, "lens", name=False)
                if why := _namelike(text.strip("'\"")):
                    raise Bad(f"lens text {text!r} {why}")
                name = (lens.data or {}).get("name") if isinstance(lens.data, dict) else None
                if name is not None and text.strip("'\"") != name:
                    raise Bad(f"lens covers {text!r} but is for {name!r}")
                resolved = await client.code_lens_resolve_async(lens)
                if resolved.range != lens.range:
                    raise Bad("resolve moved the lens range")
                if resolved.command is not None:
                    if not resolved.command.title:
                        raise Bad("resolved command has an empty title")
                    args = resolved.command.arguments or []
                    # editor.action.showReferences(uri, position, locations)
                    if len(args) >= 2 and isinstance(args[0], str):
                        _walk_positions(sess.doc_for, args[1:2], tag, default_uri=args[0])
                        _walk_positions(sess.doc_for, args[2:], tag)
                    else:
                        _walk_positions(sess.doc_for, args, tag)
            except Bad as e:
                fails.append(f"{tag}: {e}")
    verdict(fails)


# ═══ 10 type hierarchy ═══════════════════════════════════════════════════════

def _check_th_item(sess: Session, item, what: str) -> Doc:
    d = sess.doc_for(item.uri)
    d.slice(item.range)
    sel = d.slice(item.selection_range)
    if not _contains(item.range, item.selection_range):
        raise Bad(f"{what} selection range {d.ctx(item.selection_range)} not inside range {_fmt(item.range)}")
    if sel != item.name:
        raise Bad(f"{what} selection covers {sel!r} but name is {item.name!r}")
    return d


@sweep
async def test_req_e2e_04_10_type_hierarchy_items_cover_their_class_names(opt_client: LanguageClient):
    client, sess, fails = opt_client, opt_client.sess, []
    for doc in sess.docs.values():
        class_positions = []
        for ln, line in enumerate(doc.lines):
            m = re.match(r"class\s+(\w+)", line)
            if m:
                class_positions.append(
                    types.Position(line=ln, character=units(line[: m.start(1)], doc.enc))
                )
        extra = [p for p in sample_positions(doc, 40, 10)]
        for pos in class_positions + extra:
            tag = f"{doc.name} @{pos.line}:{pos.character}"
            try:
                items = await client.text_document_prepare_type_hierarchy_async(
                    types.TypeHierarchyPrepareParams(text_document=_tid(doc.uri), position=pos)
                )
                for item in items or []:
                    _check_th_item(sess, item, "prepared item")
                    sup = await client.type_hierarchy_supertypes_async(
                        types.TypeHierarchySupertypesParams(item=item)
                    )
                    sub = await client.type_hierarchy_subtypes_async(
                        types.TypeHierarchySubtypesParams(item=item)
                    )
                    for s in sup or []:
                        _check_th_item(sess, s, f"supertype of {item.name}")
                        back = await client.type_hierarchy_subtypes_async(
                            types.TypeHierarchySubtypesParams(item=s)
                        )
                        if not any((b.uri, b.name) == (item.uri, item.name) for b in back or []):
                            raise Bad(f"{s.name} is a supertype of {item.name} but lists no such subtype")
                    for s in sub or []:
                        _check_th_item(sess, s, f"subtype of {item.name}")
            except Bad as e:
                fails.append(f"{tag}: {e}")
            except Exception as e:  # request errors
                fails.append(f"{tag}: request failed: {e}")
    verdict(fails)


# ═══ 11 hover ════════════════════════════════════════════════════════════════

_SEP = re.compile(r"^\s*\|?\s*:?-{3,}:?\s*(\|\s*:?-{3,}:?\s*)*\|?\s*$")


def _cells(line: str) -> int:
    return len(re.split(r"(?<!\\)\|", line.strip().removeprefix("|").removesuffix("|")))


def _markdown_problems(md: str) -> list[str]:
    out, in_fence, ticks, table = [], False, 0, []

    def flush():
        if len(table) >= 1:
            if len(table) < 2 or not _SEP.match(table[1]):
                out.append(f"table without a header separator row: {table[:2]!r}")
            else:
                n = _cells(table[0])
                if _cells(table[1]) != n or any(_cells(r) != n for r in table[2:]):
                    out.append(f"table rows with unequal cell counts: {table!r}")
        table.clear()

    for line in md.split("\n"):
        if line.lstrip().startswith("```"):
            flush()
            in_fence = not in_fence
            continue
        if in_fence:
            continue
        ticks += line.count("`")
        if line.lstrip().startswith("|"):
            table.append(line)
        else:
            flush()
    flush()
    if in_fence:
        out.append("unterminated code fence")
    if ticks % 2:
        out.append(f"unbalanced backticks ({ticks})")
    return out


@sweep
async def test_req_e2e_04_11_hover_markdown_is_well_formed_and_anchored(opt_client: LanguageClient):
    client, sess, fails = opt_client, opt_client.sess, []
    for doc in sess.docs.values():
        async def hov(pos, doc=doc):
            return await client.text_document_hover_async(
                types.HoverParams(text_document=_tid(doc.uri), position=pos)
            )

        positions = sample_positions(doc)
        for pos, res in zip(positions, await run_all(hov, positions)):
            tag = f"{doc.name} @{pos.line}:{pos.character}"
            if isinstance(res, Exception):
                fails.append(f"{tag}: request failed: {res}")
                continue
            if res is None:
                continue
            try:
                c = res.contents
                if isinstance(c, types.MarkupContent):
                    body, kind = c.value, c.kind
                elif isinstance(c, str):
                    body, kind = c, "markdown"
                elif isinstance(c, list):
                    body, kind = "\n\n".join(x if isinstance(x, str) else x.value for x in c), "markdown"
                else:
                    body, kind = c.value, "markdown"
                if not body.strip():
                    raise Bad("empty hover")
                if kind == types.MarkupKind.Markdown:
                    for p in _markdown_problems(body):
                        raise Bad(f"{p} in {body!r}")
                if res.range is not None:
                    _check_range(doc, res.range, "hover range", name=False)
                    if not _contains(res.range, types.Range(start=pos, end=pos)):
                        raise Bad(f"hover range {doc.ctx(res.range)} does not contain the cursor")
            except Bad as e:
                fails.append(f"{tag}: {e}")
    verdict(fails)


# ═══ 12-14 applying WorkspaceEdits: code actions, fix-all, rename ════════════

def _edits_by_uri(sess: Session, edit: types.WorkspaceEdit) -> dict[str, list]:
    out: dict[str, list] = {}
    for uri, edits in (edit.changes or {}).items():
        out.setdefault(uri, []).extend(edits)
    for dc in edit.document_changes or []:
        if not isinstance(dc, types.TextDocumentEdit):
            raise Bad(f"unexpected resource operation {type(dc).__name__}")
        d = sess.docs.get(dc.text_document.uri)
        if d is not None and dc.text_document.version not in (None, sess.versions[d.uri]):
            raise Bad(
                f"edit for version {dc.text_document.version} but the document is at {sess.versions[d.uri]}"
            )
        out.setdefault(dc.text_document.uri, []).extend(dc.edits)
    return out


def apply_edit(sess: Session, edit: types.WorkspaceEdit) -> dict[str, tuple[Doc, str, list]]:
    """Apply like a client: bottom-up, overlapping edits are an error.

    Returns ``uri -> (original doc, new text, [(old_start, old_end, new_text)])``.
    """
    result = {}
    for uri, edits in _edits_by_uri(sess, edit).items():
        doc = sess.doc_for(uri)
        spans = [(doc.offset(e.range.start), doc.offset(e.range.end), e.new_text, e.range) for e in edits]
        for s, e, _, r in spans:
            if e < s:
                raise Bad(f"edit range ends before it starts: {_fmt(r)}")
        ordered = sorted(spans, key=lambda s: (s[0], s[1]))
        for (s1, e1, _, r1), (s2, e2, _, r2) in zip(ordered, ordered[1:]):
            if s2 < e1:
                raise Bad(f"overlapping edits {doc.ctx(r1)} and {doc.ctx(r2)}")
        new = doc.text
        for s, e, t, _ in reversed(ordered):
            new = new[:s] + t + new[e:]
        result[uri] = (doc, new, [(s, e, t) for s, e, t, _ in ordered])
    return result


async def _set_text(client, sess: Session, doc: Doc, text: str, baseline: bool = True) -> Doc:
    if baseline and doc.text == sess.orig[doc.uri].text:  # leaving the pristine text: remember its diagnostics
        sess.baseline[doc.uri] = [(d.code, _fmt(d.range)) for d in await _pull(client, doc.uri)]
    sess.versions[doc.uri] += 1
    client.text_document_did_change(
        types.DidChangeTextDocumentParams(
            text_document=types.VersionedTextDocumentIdentifier(uri=doc.uri, version=sess.versions[doc.uri]),
            content_changes=[types.TextDocumentContentChangeWholeDocument(text=text)],
        )
    )
    new = Doc(doc.uri, doc.path, text, doc.enc)
    sess.docs[doc.uri] = new
    return new


async def _restore(client, sess: Session, originals: dict[str, Doc]) -> None:
    """Put the original texts back and wait until the server's diagnostics are the originals' again."""
    restored = [uri for uri, orig in originals.items() if sess.docs[uri].text != orig.text]
    # Every file first: a cross-file edit only re-diagnoses as before once all of it is undone.
    for uri in restored:
        await _set_text(client, sess, sess.docs[uri], originals[uri].text)
        sess.docs[uri] = originals[uri]
    for uri in restored:
        want = sess.baseline[uri]
        await _poll(
            lambda: _pull(client, uri),
            ok=lambda ds: [(d.code, _fmt(d.range)) for d in ds] == want,
            timeout=5.0,
        )


async def _check_applied(client, sess, applied, label, fails) -> dict[str, Doc]:
    """compile() every changed .py, push it to the server and re-pull its diagnostics."""
    originals = {}
    # Baselines before any edit: a file's diagnostics change once another file of the edit lands.
    for uri in applied:
        if uri in sess.docs and sess.docs[uri].text == sess.orig[uri].text:
            sess.baseline[uri] = [(d.code, _fmt(d.range)) for d in await _pull(client, uri)]
    for uri, (doc, new, _) in applied.items():
        if doc.path is not None and doc.path.suffix == ".py":
            try:
                compile(new, str(doc.path), "exec")
            except SyntaxError as e:
                fails.append(f"{label}: result does not compile: {e} (line {e.lineno}: {(e.text or '').rstrip()!r})")
        if uri in sess.docs:
            originals[uri] = sess.docs[uri]
            newdoc = await _set_text(client, sess, doc, new, baseline=False)
            try:
                # Pass 1 is async (see test 16 for the immediate answer): wait for diagnostics of
                # the new text before judging what they say.
                diags = await _poll(
                    lambda: _pull(client, uri),
                    ok=lambda ds: not _diag_problems(newdoc, ds, ""),
                )
                fails += _diag_problems(newdoc, diags, f"{label} -> re-diagnosed")
            except Exception as e:
                fails.append(f"{label}: re-requesting diagnostics on the edited document failed: {e}")
    return originals


def _kind_ctx(diags, only=None):
    return types.CodeActionContext(diagnostics=diags, only=only)


async def _actions(client, doc, rng, ctx) -> list:
    res = await client.text_document_code_action_async(
        types.CodeActionParams(text_document=_tid(doc.uri), range=rng, context=ctx)
    )
    return [a for a in (res or []) if isinstance(a, types.CodeAction)]


async def _with_edit(client, a: types.CodeAction):
    if a.edit is None and a.data is not None:
        r = await client.code_action_resolve_async(a)
        if r.edit is None:
            raise Bad(f"{a.title!r}: resolve produced no edit")
        return r
    return a


_CONVERT = re.compile(r"^Convert")


async def _gather_actions(client, sess: Session, doc: Doc) -> dict[str, types.CodeAction]:
    diags = await _pull(client, doc.uri)
    whole = doc.whole()
    jobs = [
        (whole, _kind_ctx(diags)),
        (whole, _kind_ctx(diags, [types.CodeActionKind.QuickFix])),
        (whole, _kind_ctx(diags, [types.CodeActionKind.SourceFixAll])),
        (whole, _kind_ctx([], [types.CodeActionKind.Refactor])),
    ]
    jobs += [(d.range, _kind_ctx([d])) for d in diags]
    jobs += [
        (types.Range(start=p, end=p), _kind_ctx([], [types.CodeActionKind.Refactor]))
        for p in sample_positions(doc, 200, 40)
    ]

    async def one(job):
        return await _actions(client, doc, job[0], job[1])

    found: dict[str, types.CodeAction] = {}
    for res in await run_all(one, jobs):
        if isinstance(res, Exception):
            raise res
        for a in res:
            found.setdefault(repr(a), a)
    return found


def _new_region(doc: Doc, new_doc: Doc, spans) -> types.Range:
    """Range in the edited text covering what the (single-document) edit wrote."""
    delta, lo, hi = 0, None, 0
    for s, e, t in spans:
        start = s + delta
        end = start + len(t)
        lo = start if lo is None else min(lo, start)
        hi = max(hi, end)
        delta += len(t) - (e - s)
    return types.Range(start=new_doc.pos_at(lo), end=new_doc.pos_at(hi))


async def _sweep_actions(
    client, sess: Session, doc: Doc, fails: list[str], want, patient: bool = True, limit: int = 70
) -> int:
    """Apply every distinct action ``want`` accepts; returns how many were exercised."""
    exercised = 0
    found = [a for a in (await _gather_actions(client, sess, doc)).values() if want(a)]
    for a in found[:limit]:
        label = f"{doc.name} action {a.title!r}"
        try:
            a = await _with_edit(client, a)
            if a.edit is None:
                continue  # command-only action: nothing to apply
            applied = apply_edit(sess, a.edit)
            if not applied or all(new == d.text for d, new, _ in applied.values()):
                raise Bad("applying the edit changes nothing")
            exercised += 1
            originals = await _check_applied(client, sess, applied, label, fails)
            try:
                if _CONVERT.match(a.title) and doc.uri in applied and doc.uri in sess.docs:
                    _, new, spans = applied[doc.uri]
                    new_doc = sess.docs[doc.uri]
                    region = _new_region(doc, new_doc, spans)
                    async def offered():
                        return [
                            b
                            for b in await _actions(client, new_doc, region, _kind_ctx([]))
                            if _CONVERT.match(b.title)
                        ]

                    back = await (_poll(offered) if patient else offered())
                    ok = False
                    for b in back[:8]:
                        b = await _with_edit(client, b)
                        if b.edit is None:
                            continue
                        again = apply_edit(sess, b.edit)
                        if doc.uri in again and again[doc.uri][1] == doc.text:
                            ok = True
                            break
                    if not ok:
                        raise Bad(
                            f"no action over {_fmt(region)} {new_doc.slice(region)!r} converts back to the original text"
                            f" (offered: {[b.title for b in back]})"
                        )
            finally:
                await _restore(client, sess, originals)
        except Bad as e:
            fails.append(f"{label}: {e}")
        except Exception as e:
            fails.append(f"{label}: request failed: {e}")
            raise
    return exercised


@sweep
async def test_req_e2e_04_12_applying_any_code_action_yields_diagnosable_python(
    opt_client: LanguageClient,
):
    client, sess, fails = opt_client, opt_client.sess, []
    for doc in list(sess.docs.values()):
        await _sweep_actions(
            client,
            sess,
            doc,
            fails,
            want=lambda a: not str(a.kind).startswith(types.CodeActionKind.SourceFixAll)
            and not _CONVERT.match(a.title),
        )
    verdict(fails)


@sweep
async def test_req_e2e_04_13_string_expression_toggles_convert_back_to_the_original(
    opt_client: LanguageClient,
):
    client, sess, fails = opt_client, opt_client.sess, []
    for doc in list(sess.docs.values()):
        await _sweep_actions(client, sess, doc, fails, want=lambda a: bool(_CONVERT.match(a.title)))
    verdict(fails)


@sweep
async def test_req_e2e_04_14_fix_all_applies_cleanly_and_leaves_no_safe_finding(
    opt_client: LanguageClient,
):
    client, sess, fails = opt_client, opt_client.sess, []
    for doc in list(sess.docs.values()):
        diags = await _pull(client, doc.uri)
        actions = await _actions(
            client, doc, doc.whole(), _kind_ctx(diags, [types.CodeActionKind.SourceFixAll])
        )
        for a in actions:
            label = f"{doc.name} fix-all {a.title!r}"
            try:
                a = await _with_edit(client, a)
                applied = apply_edit(sess, a.edit)
                if all(new == d.text for d, new, _ in applied.values()):
                    raise Bad("fix-all was offered but its edit changes nothing")
                originals = await _check_applied(client, sess, applied, label, fails)
                try:
                    # Idempotence: a second fix-all over the fixed text must not break it either.
                    new_doc = sess.docs[doc.uri]
                    nd = await _pull(client, doc.uri)
                    again = await _actions(
                        client, new_doc, new_doc.whole(), _kind_ctx(nd, [types.CodeActionKind.SourceFixAll])
                    )
                    for b in again:
                        b = await _with_edit(client, b)
                        second = apply_edit(sess, b.edit)
                        for uri, (d2, text2, _) in second.items():
                            if d2.path is not None and d2.path.suffix == ".py":
                                compile(text2, str(d2.path), "exec")
                finally:
                    await _restore(client, sess, originals)
            except Bad as e:
                fails.append(f"{label}: {e}")
            except SyntaxError as e:
                fails.append(f"{label}: second fix-all result does not compile: {e}")
    verdict(fails)


@sweep
async def test_req_e2e_04_15_rename_edits_apply_cleanly_and_cover_only_names(
    opt_client: LanguageClient,
):
    client, sess, fails = opt_client, opt_client.sess, []
    for doc in list(sess.docs.values()):
        async def prep(pos, doc=doc):
            return pos, await client.text_document_prepare_rename_async(
                types.PrepareRenameParams(text_document=_tid(doc.uri), position=pos)
            )

        positions = sample_positions(doc, 200, 50)
        tried_names: set[str] = set()
        applied_count = 0
        for r in await run_all(prep, positions):
            if isinstance(r, Exception):
                fails.append(f"{doc.name}: prepareRename failed: {r}")
                continue
            pos, res = r
            if res is None:
                continue
            tag = f"{doc.name} rename@{pos.line}:{pos.character}"
            try:
                rng = res if isinstance(res, types.Range) else getattr(res, "range", None)
                if rng is None:
                    continue  # default-behavior reply
                old = _check_range(doc, rng, "prepareRename range")
                if not _contains(rng, types.Range(start=pos, end=pos)):
                    raise Bad(f"prepareRename range {doc.ctx(rng)} does not contain the cursor")
                placeholder = getattr(res, "placeholder", None)
                if placeholder is not None and placeholder != old:
                    raise Bad(f"placeholder {placeholder!r} differs from the covered text {old!r}")
                if old in tried_names or applied_count >= 14:
                    continue
                tried_names.add(old)
                edit = await client.text_document_rename_async(
                    types.RenameParams(text_document=_tid(doc.uri), position=pos, new_name="nouveau_é")
                )
                if edit is None:
                    raise Bad(f"prepareRename accepted {old!r} but rename returned null")
                applied = apply_edit(sess, edit)
                for uri, (d, _, spans) in applied.items():
                    for s, e, t in spans:
                        covered = d.text[s:e]
                        if why := _namelike(covered.strip("'\"")):
                            raise Bad(f"rename edit in {d.name} replaces {covered!r}: {why}")
                        if covered[:1] in "'\"" and not (t[:1] == covered[:1] and t[-1:] == covered[-1:]):
                            raise Bad(
                                f"rename edit replaces the literal {covered!r} with unquoted {t!r}"
                            )
                applied_count += 1
                originals = await _check_applied(client, sess, applied, tag + f" ({old!r})", fails)
                await _restore(client, sess, originals)
            except Bad as e:
                fails.append(f"{tag}: {e}")
    verdict(fails)


# ═══ 16-17 staleness right after didChange (what an editor does while typing) ═

@sweep
async def test_req_e2e_04_16_diagnostics_pulled_right_after_did_change_describe_the_new_text(
    opt_client: LanguageClient,
):
    client, sess, fails = opt_client, opt_client.sess, []
    for doc in list(sess.docs.values()):
        before = await _pull(client, doc.uri)
        want = sorted((d.code, doc.slice(d.range)) for d in before)
        if not want:
            continue
        header = "# é😀 inserted\n# 名前\n"
        newdoc = await _set_text(client, sess, doc, header + doc.text)
        try:
            after = await _pull(client, doc.uri)  # no waiting: the editor's pull follows its edit
            problems = _diag_problems(newdoc, after, doc.name)
            fails += [f"{p} (pulled immediately after didChange inserting 2 lines)" for p in problems]
            if not problems:
                got = sorted((d.code, newdoc.slice(d.range)) for d in after)
                if got != want:
                    fails.append(
                        f"{doc.name}: diagnostics after inserting 2 header lines differ in code/covered text:"
                        f" before={want} after={got}"
                    )
        finally:
            await _restore(client, sess, {doc.uri: doc})
    verdict(fails)


@sweep
async def test_req_e2e_04_17_toggle_is_offered_back_immediately_after_applying_it(
    opt_client: LanguageClient,
):
    client, sess, fails = opt_client, opt_client.sess, []
    for doc in list(sess.docs.values()):
        await _sweep_actions(
            client, sess, doc, fails, want=lambda a: bool(_CONVERT.match(a.title)), patient=False, limit=6
        )
    verdict(fails)


@sweep
async def test_req_e2e_04_18_hover_highlight_and_rename_right_after_did_change_see_the_new_text(
    opt_client: LanguageClient,
):
    """Same editor moment as 16: type (shift the file), then ask.  The answers' ranges must cover
    the same texts as before the shift, two lines lower."""
    client, sess, fails = opt_client, opt_client.sess, []
    shift = 2

    async def probe(doc: Doc, pos):
        out = {}
        h = await client.text_document_hover_async(
            types.HoverParams(text_document=_tid(doc.uri), position=pos)
        )
        out["hover"] = None if h is None or h.range is None else doc.slice(h.range)
        hl = await client.text_document_document_highlight_async(
            types.DocumentHighlightParams(text_document=_tid(doc.uri), position=pos)
        )
        out["highlight"] = None if hl is None else sorted(doc.slice(x.range) for x in hl)
        pr = await client.text_document_prepare_rename_async(
            types.PrepareRenameParams(text_document=_tid(doc.uri), position=pos)
        )
        rng = pr if isinstance(pr, types.Range) else getattr(pr, "range", None)
        out["prepareRename"] = None if rng is None else doc.slice(rng)
        return out

    for doc in list(sess.docs.values()):
        base = {}
        for pos in sample_positions(doc, 60, 20):
            try:
                got = await probe(doc, pos)
            except Bad as e:
                fails.append(f"{doc.name} @{pos.line}:{pos.character} (before the shift): {e}")
                continue
            if any(v is not None for v in got.values()):
                base[(pos.line, pos.character)] = got
            if len(base) >= 14:
                break
        if not base:
            continue
        newdoc = await _set_text(client, sess, doc, "# é😀 inserted\n# 名前\n" + doc.text)
        try:
            for (ln, ch), want in base.items():
                pos = types.Position(line=ln + shift, character=ch)
                try:
                    got = await probe(newdoc, pos)
                except Bad as e:
                    fails.append(f"{doc.name} @{ln}:{ch}: right after didChange (+{shift} lines): {e}")
                    continue
                for feature in want:
                    if got[feature] != want[feature]:
                        fails.append(
                            f"{doc.name} @{ln}:{ch} {feature}: before the shift {want[feature]!r},"
                            f" right after didChange {got[feature]!r}"
                        )
        finally:
            await _restore(client, sess, {doc.uri: doc})
    verdict(fails)
