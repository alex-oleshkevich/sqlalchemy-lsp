"""Position-encoding journeys over the `non_ascii` fixture (E17, E29 §5, E01 REQ-ARCH-10).

Every test runs twice: once with a client that offers only UTF-16 and once
with a client that offers only UTF-8.  The fixture's identifiers carry
multi-byte characters (``é``, ``è``) and a surrogate pair (``😀``) before
the ranges under test, so a server that mixes up byte columns, UTF-16 code
units and characters lands every range in the wrong place for one of the
two encodings.
"""

import pathlib

import pytest
from lsprotocol import types
from pytest_lsp import LanguageClient

from conftest import (
    ENC_UTF8,
    ENC_UTF16,
    read_fixture,
    units,
    wait_for_uri_diagnostics,
    workspace_uri,
)

ENCODINGS = [
    pytest.param(
        {"workspace": "non_ascii", "encodings": [ENC_UTF16]}, id="utf16", marks=[]
    ),
    pytest.param(
        {"workspace": "non_ascii", "encodings": [ENC_UTF8]}, id="utf8", marks=[]
    ),
]
OFFERED = {"utf16": ENC_UTF16, "utf8": ENC_UTF8}

TEXT = read_fixture("non_ascii", "models.py")
LINES = TEXT.split("\n")


def _line_of(needle: str) -> int:
    for i, line in enumerate(LINES):
        if needle in line:
            return i
    raise ValueError(needle)


def _negotiated(client: LanguageClient):
    enc = client.init_result.capabilities.position_encoding
    assert enc in (ENC_UTF8, ENC_UTF16), enc
    return enc


def _pos(client: LanguageClient, line: int, needle: str, extra_chars: int = 0):
    """Position (in the negotiated encoding) of ``needle`` + ``extra_chars`` characters."""
    enc = _negotiated(client)
    text = LINES[line]
    idx = text.index(needle) + extra_chars
    return types.Position(line=line, character=units(text[:idx], enc))


def _span(client: LanguageClient, line: int, needle: str, start_chars: int = 0, len_chars=None):
    """Range covering ``needle[start_chars:start_chars+len_chars]`` on ``line``."""
    enc = _negotiated(client)
    text = LINES[line]
    start = text.index(needle) + start_chars
    end = start + (len(needle) - start_chars if len_chars is None else len_chars)
    return types.Range(
        start=types.Position(line=line, character=units(text[:start], enc)),
        end=types.Position(line=line, character=units(text[:end], enc)),
    )


async def _open(client: LanguageClient, tmp_path: pathlib.Path) -> str:
    uri = workspace_uri(tmp_path, "models.py")
    client.text_document_did_open(
        types.DidOpenTextDocumentParams(
            text_document=types.TextDocumentItem(
                uri=uri, language_id="python", version=1, text=TEXT
            )
        )
    )
    await wait_for_uri_diagnostics(client, uri)
    return uri


@pytest.mark.parametrize("client", ENCODINGS, indirect=True)
async def test_server_negotiates_the_single_offered_encoding(
    client: LanguageClient, request
):
    """The server picks the one encoding the client offers (REQ-ARCH-10)."""
    want = OFFERED[request.node.callspec.id.split("-")[-1]]
    assert client.init_result.capabilities.position_encoding == want


@pytest.mark.parametrize("client", ENCODINGS, indirect=True)
async def test_diagnostic_ranges_land_on_the_right_characters(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """Diagnostics after multi-byte identifiers and a surrogate pair are
    reported in the negotiated encoding, both pushed and pulled."""
    uri = await _open(client, tmp_path)

    fk_line = _line_of('"inconnue.id"')
    want_fk = _span(client, fk_line, "inconnue")  # E301 marks the table half
    bp_line = _line_of('back_populates="absent"')
    want_bp = _span(client, bp_line, '"absent"')

    pushed = {d.code: d.range for d in client.diagnostics[uri]}
    assert pushed["SQLA-E301"] == want_fk
    assert pushed["SQLA-W403"] == want_bp

    report = await client.text_document_diagnostic_async(
        types.DocumentDiagnosticParams(text_document=types.TextDocumentIdentifier(uri=uri))
    )
    pulled = {d.code: d.range for d in report.items}
    assert pulled == pushed


@pytest.mark.parametrize("client", ENCODINGS, indirect=True)
async def test_hover_range_and_position_decoding(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """Hover on an accented attribute name returns a range of the right width."""
    uri = await _open(client, tmp_path)
    line = _line_of("livres_écrits: Mapped")
    hover = await client.text_document_hover_async(
        types.HoverParams(
            text_document=types.TextDocumentIdentifier(uri=uri),
            position=_pos(client, line, "livres_écrits", 7),  # after the first é
        )
    )
    assert hover is not None
    assert "livres_écrits" in hover.contents.value
    assert hover.range == _span(client, line, "livres_écrits")


@pytest.mark.parametrize("client", ENCODINGS, indirect=True)
async def test_definition_from_back_populates_string(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """Definition from a position after non-ASCII text jumps to the accented
    attribute, with a target range in the negotiated encoding."""
    uri = await _open(client, tmp_path)
    src_line = _line_of('back_populates="écrivain"')
    dst_line = _line_of("écrivain: Mapped[Author]")
    result = await client.text_document_definition_async(
        types.DefinitionParams(
            text_document=types.TextDocumentIdentifier(uri=uri),
            position=_pos(client, src_line, '"écrivain"', 3),
        )
    )
    assert result is not None
    loc = result[0] if isinstance(result, list) else result
    assert loc.uri == uri
    assert loc.range == _span(client, dst_line, "écrivain", 0, len("écrivain"))
    assert LINES[dst_line].startswith("    écrivain")


@pytest.mark.parametrize("client", ENCODINGS, indirect=True)
async def test_definition_in_the_opposite_direction(
    client: LanguageClient, tmp_path: pathlib.Path
):
    uri = await _open(client, tmp_path)
    src_line = _line_of('back_populates="livres_écrits"')
    dst_line = _line_of("livres_écrits: Mapped[list[Book]]")
    result = await client.text_document_definition_async(
        types.DefinitionParams(
            text_document=types.TextDocumentIdentifier(uri=uri),
            position=_pos(client, src_line, '"livres_écrits"', 8),
        )
    )
    assert result is not None
    loc = result[0] if isinstance(result, list) else result
    assert loc.range == _span(client, dst_line, "livres_écrits")


@pytest.mark.parametrize("client", ENCODINGS, indirect=True)
async def test_references_cover_both_sides_with_exact_ranges(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """References to an accented relationship include its declaration and the
    quoted ``back_populates`` literal that follows other multi-byte text."""
    uri = await _open(client, tmp_path)
    decl_line = _line_of("écrivain: Mapped[Author]")
    use_line = _line_of('back_populates="écrivain"')
    refs = await client.text_document_references_async(
        types.ReferenceParams(
            text_document=types.TextDocumentIdentifier(uri=uri),
            position=_pos(client, decl_line, "écrivain", 2),
            context=types.ReferenceContext(include_declaration=True),
        )
    )
    ranges = {(r.range.start.line, r.range.start.character, r.range.end.line, r.range.end.character) for r in refs}

    def tup(r: types.Range):
        return (r.start.line, r.start.character, r.end.line, r.end.character)

    assert tup(_span(client, decl_line, "écrivain")) in ranges
    assert tup(_span(client, use_line, '"écrivain"')) in ranges
    assert all(r.uri == uri for r in refs)
