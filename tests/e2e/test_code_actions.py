"""Code-action journeys (F11 §12): lazy quick fixes, resolve, fix-all."""

import ast
import pathlib

import pytest
from lsprotocol import types
from pytest_lsp import LanguageClient

from conftest import (
    apply_text_edits,
    edits_for,
    read_fixture,
    wait_until_async,
    wait_for_uri_diagnostics,
    workspace_uri,
)

FIXALL = "source.fixAll.sqlalchemy"
FIXES = {"workspace": "fixes"}
fixes_client = pytest.mark.parametrize("client", [FIXES], indirect=True)


async def _open(client: LanguageClient, tmp_path: pathlib.Path, text=None) -> tuple[str, str]:
    uri = workspace_uri(tmp_path, "model.py")
    text = text if text is not None else read_fixture("fixes", "model.py")
    client.text_document_did_open(
        types.DidOpenTextDocumentParams(
            text_document=types.TextDocumentItem(uri=uri, language_id="python", version=1, text=text)
        )
    )
    await wait_for_uri_diagnostics(client, uri)
    return uri, text


async def _pull(client: LanguageClient, uri: str) -> list:
    report = await client.text_document_diagnostic_async(
        types.DocumentDiagnosticParams(text_document=types.TextDocumentIdentifier(uri=uri))
    )
    return list(report.items)


async def _diag(client, uri, code):
    diags = await wait_until_async(
        lambda: _pull(client, uri), lambda ds: any(d.code == code for d in ds)
    )
    return next(d for d in diags if d.code == code), diags


async def _quickfix(client, uri, diag):
    return await client.text_document_code_action_async(
        types.CodeActionParams(
            text_document=types.TextDocumentIdentifier(uri=uri),
            range=diag.range,
            context=types.CodeActionContext(
                diagnostics=[diag], only=[types.CodeActionKind.QuickFix]
            ),
        )
    )


def _commands(actions) -> list:
    """The Commands behind command-only code actions.

    lsprotocol's converter structures a CodeAction that carries a command as a
    bare ``Command`` whose ``command`` is the stringified dict; unpack it.
    """
    out = []
    for a in actions:
        if isinstance(a, types.CodeAction) and a.command:
            out.append(a.command)
        elif isinstance(a, types.Command):
            inner = ast.literal_eval(a.command)
            out.append(
                types.Command(
                    title=inner["title"],
                    command=inner["command"],
                    arguments=inner.get("arguments"),
                )
            )
    return out


def _whole(text: str) -> types.Range:
    return types.Range(
        start=types.Position(line=0, character=0),
        end=types.Position(line=text.count("\n") + 1, character=0),
    )


@fixes_client
async def test_quick_fix_is_lazy_and_resolve_supplies_the_edit(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """F11 REQ-CA-01: codeAction returns metadata only; codeAction/resolve
    computes the WorkspaceEdit.  Safe fixes are preferred."""
    uri, text = await _open(client, tmp_path)
    diag, _ = await _diag(client, uri, "SQLA-W201")
    actions = await _quickfix(client, uri, diag)
    assert len(actions) == 1
    action = actions[0]
    assert action.kind == types.CodeActionKind.QuickFix
    assert action.edit is None and action.data is not None
    assert action.is_preferred is True
    assert action.diagnostics and action.diagnostics[0].code == "SQLA-W201"

    resolved = await client.code_action_resolve_async(action)
    assert resolved.edit is not None
    enc = client.init_result.capabilities.position_encoding
    fixed = apply_text_edits(text, edits_for(resolved.edit, uri), enc)
    assert "user_id: Mapped[Optional[int]] = mapped_column(" in fixed


@fixes_client
async def test_unsafe_fix_is_not_preferred(client: LanguageClient, tmp_path: pathlib.Path):
    """F11 REQ-CA-1A: Unsafe fixes (SQLA-H107) are offered but not preferred."""
    uri, _ = await _open(client, tmp_path)
    diag, _ = await _diag(client, uri, "SQLA-H107")
    actions = await _quickfix(client, uri, diag)
    assert len(actions) == 1
    assert not actions[0].is_preferred


@fixes_client
async def test_applying_a_quick_fix_clears_the_finding(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """Quick fix → didChange with its edit → the finding is gone (stale-squiggle journey)."""
    uri, text = await _open(client, tmp_path)
    diag, _ = await _diag(client, uri, "SQLA-W201")
    action = (await _quickfix(client, uri, diag))[0]
    resolved = await client.code_action_resolve_async(action)
    client.text_document_did_change(
        types.DidChangeTextDocumentParams(
            text_document=types.VersionedTextDocumentIdentifier(uri=uri, version=2),
            content_changes=[
                types.TextDocumentContentChangePartial(range=e.range, text=e.new_text)
                for e in sorted(
                    edits_for(resolved.edit, uri),
                    key=lambda e: (e.range.start.line, e.range.start.character),
                    reverse=True,
                )
            ],
        )
    )
    await wait_until_async(
        lambda: _pull(client, uri), lambda ds: not any(d.code == "SQLA-W201" for d in ds)
    )


@fixes_client
async def test_fix_all_is_offered_only_on_request(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """F11 REQ-CA-21: fix-all appears for `only=[source.fixAll...]` and not otherwise."""
    uri, text = await _open(client, tmp_path)
    _, diags = await _diag(client, uri, "SQLA-W201")
    base = dict(text_document=types.TextDocumentIdentifier(uri=uri), range=_whole(text))
    none_requested = await client.text_document_code_action_async(
        types.CodeActionParams(**base, context=types.CodeActionContext(diagnostics=diags))
    )
    assert not [
        a for a in none_requested or [] if isinstance(a, types.CodeAction) and a.kind == FIXALL
    ]

    asked = await client.text_document_code_action_async(
        types.CodeActionParams(
            **base, context=types.CodeActionContext(diagnostics=diags, only=[types.CodeActionKind.SourceFixAll])
        )
    )
    assert [a.kind for a in asked] == [FIXALL]


@fixes_client
async def test_fix_all_applies_safe_fixes_and_leaves_unsafe_ones(
    client: LanguageClient, tmp_path: pathlib.Path
):
    uri, text = await _open(client, tmp_path)
    _, diags = await _diag(client, uri, "SQLA-W201")
    actions = await client.text_document_code_action_async(
        types.CodeActionParams(
            text_document=types.TextDocumentIdentifier(uri=uri),
            range=_whole(text),
            context=types.CodeActionContext(diagnostics=diags, only=[FIXALL]),
        )
    )
    resolved = await client.code_action_resolve_async(actions[0])
    enc = client.init_result.capabilities.position_encoding
    fixed = apply_text_edits(text, edits_for(resolved.edit, uri), enc)
    assert "import sqlalchemy as sa" in fixed                       # I505 (safe)
    assert "default=list" in fixed                                  # W203 (safe)
    assert "Mapped[Optional[int]]" in fixed                         # W201 (safe)
    assert "prénom: Mapped[Optional[str]] = mapped_column()" in fixed  # H202 drops nullable=False, after é
    assert "naming_convention" not in fixed                         # H107 is Unsafe: untouched
    assert fixed.count("class Base(DeclarativeBase):\n    pass") == 1


@pytest.mark.parametrize("client", [{"workspace": "clean_blog"}], indirect=True)
async def test_fix_all_absent_without_safe_findings(
    client: LanguageClient, tmp_path: pathlib.Path
):
    uri = workspace_uri(tmp_path, "models", "user.py")
    text = read_fixture("clean_blog", "models", "user.py")
    client.text_document_did_open(
        types.DidOpenTextDocumentParams(
            text_document=types.TextDocumentItem(uri=uri, language_id="python", version=1, text=text)
        )
    )
    await wait_for_uri_diagnostics(client, uri)
    actions = await client.text_document_code_action_async(
        types.CodeActionParams(
            text_document=types.TextDocumentIdentifier(uri=uri),
            range=_whole(text),
            context=types.CodeActionContext(diagnostics=[], only=[FIXALL]),
        )
    )
    assert not actions


@fixes_client
async def test_show_schema_is_offered_as_a_command_action(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """F15 §5.2: editors without a command palette reach the schema view via a
    refactor code action; executing its command returns the diagram."""
    uri, text = await _open(client, tmp_path)
    line = next(i for i, l in enumerate(text.split("\n")) if l.startswith("class User"))
    pos = types.Position(line=line, character=6)
    actions = await client.text_document_code_action_async(
        types.CodeActionParams(
            text_document=types.TextDocumentIdentifier(uri=uri),
            range=types.Range(start=pos, end=pos),
            context=types.CodeActionContext(diagnostics=[], only=[types.CodeActionKind.Refactor]),
        )
    )
    cmds = _commands(actions)
    scoped = next(c for c in cmds if c.title == "Show schema for `User`")
    assert scoped.command == "sqlalchemy.showSchema"
    result = await client.workspace_execute_command_async(
        types.ExecuteCommandParams(command=scoped.command, arguments=scoped.arguments)
    )
    assert "erDiagram" in result and "USER" in result
