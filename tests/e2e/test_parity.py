"""CLI ↔ server parity (E17 REQ-TST-05, F14 REQ-CLI-03, F11 REQ-CA-02).

`check` and the language server share one diagnostics engine and one fix
builder.  These tests keep the two front-ends from drifting: the finding sets
must be identical, and `check --fix` must write exactly the bytes the editor's
quick fix / fix-all would produce.
"""

import json
import pathlib
import shutil
import subprocess

import pytest
from lsprotocol import types
from pytest_lsp import LanguageClient

from conftest import (
    _SERVER_BIN,
    ENC_UTF8,
    ENC_UTF16,
    apply_text_edits,
    edits_for,
    wait_until_async,
    wait_for_uri_diagnostics,
    workspace_uri,
)


def _cli(workspace: pathlib.Path, *args: str) -> subprocess.CompletedProcess:
    return subprocess.run(
        [str(_SERVER_BIN), "check", str(workspace), *args],
        capture_output=True,
        text=True,
    )


def _cli_findings(workspace: pathlib.Path) -> set[tuple]:
    findings = json.loads(_cli(workspace, "--reporter", "json").stdout)
    return {
        (
            f["filename"],
            f["code"],
            f["location"]["row"] - 1,
            f["location"]["column"] - 1,
            f["end_location"]["row"] - 1,
            f["end_location"]["column"] - 1,
            f["message"],
        )
        for f in findings
    }


async def _open_all(client: LanguageClient, workspace: pathlib.Path) -> dict[str, str]:
    """Open every .py file; returns relative path → uri."""
    uris = {}
    for path in sorted(workspace.rglob("*.py")):
        rel = path.relative_to(workspace).as_posix()
        uri = path.as_uri()
        client.text_document_did_open(
            types.DidOpenTextDocumentParams(
                text_document=types.TextDocumentItem(
                    uri=uri, language_id="python", version=1, text=path.read_text()
                )
            )
        )
        await wait_for_uri_diagnostics(client, uri)
        uris[rel] = uri
    return uris


async def _server_findings(client: LanguageClient, uris: dict[str, str]) -> set[tuple]:
    out = set()
    for rel, uri in uris.items():
        report = await client.text_document_diagnostic_async(
            types.DocumentDiagnosticParams(text_document=types.TextDocumentIdentifier(uri=uri))
        )
        for d in report.items:
            out.add(
                (
                    rel,
                    d.code,
                    d.range.start.line,
                    d.range.start.character,
                    d.range.end.line,
                    d.range.end.character,
                    d.message,
                )
            )
    return out


PARITY_FIXTURES = [
    "clean_blog",
    "diag/e301",
    "diag/w403",
    "diag/h106",
    "diag/w101",
    "diag/noqa",
    "diag/w701",
    "diag/h703",
    "diag/h412",
]


@pytest.mark.parametrize(
    "client",
    [pytest.param({"workspace": w, "encodings": [ENC_UTF8]}, id=w.replace("/", "-")) for w in PARITY_FIXTURES],
    indirect=True,
)
async def test_req_tst_05_check_and_server_publish_identical_findings(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """code, file, range and message agree between `check --reporter json` and
    the server's pull diagnostics (UTF-8 columns == CLI byte columns)."""
    workspace = tmp_path / "workspace"
    expected = _cli_findings(workspace)
    uris = await _open_all(client, workspace)

    # Cross-file findings settle once the scan's pass 2 has run; wait on state.
    async def fetch():
        return await _server_findings(client, uris)

    got = await wait_until_async(fetch, lambda found: found == expected, timeout=10.0)
    assert got == expected


# ── Fix parity (REQ-CA-02 / REQ-CLI-06) ───────────────────────────────────────

FIXALL = "source.fixAll.sqlalchemy"
FIX_CASES = [
    ("SQLA-H202", "H202"),
    ("SQLA-W203", "W203"),
    ("SQLA-W201", "W201"),
    ("SQLA-I505", "I505"),
    (None, "fixall"),
]


@pytest.mark.parametrize(
    "client",
    [
        pytest.param({"workspace": "fixes", "encodings": [enc]}, id=name)
        for enc, name in ((ENC_UTF16, "utf16"), (ENC_UTF8, "utf8"))
    ],
    indirect=True,
)
@pytest.mark.parametrize("code,case", FIX_CASES, ids=[c for _, c in FIX_CASES])
async def test_req_tst_05_check_fix_matches_editor_quick_fix(
    client: LanguageClient, tmp_path: pathlib.Path, code, case
):
    """`check --fix` writes the same bytes the editor's edit produces — also
    for an edit that follows a multi-byte character (`prénom`) on its line."""
    workspace = tmp_path / "workspace"
    cli_ws = tmp_path / "cli"
    shutil.copytree(workspace, cli_ws)
    args = ["--fix"] + (["--select", code] if code else [])
    _cli(cli_ws, *args)
    cli_text = (cli_ws / "model.py").read_text()

    original = (workspace / "model.py").read_text()
    assert cli_text != original, "`check --fix` changed nothing"
    uri = workspace_uri(tmp_path, "model.py")
    client.text_document_did_open(
        types.DidOpenTextDocumentParams(
            text_document=types.TextDocumentItem(
                uri=uri, language_id="python", version=1, text=original
            )
        )
    )
    await wait_for_uri_diagnostics(client, uri)

    async def pull() -> list:
        report = await client.text_document_diagnostic_async(
            types.DocumentDiagnosticParams(text_document=types.TextDocumentIdentifier(uri=uri))
        )
        return list(report.items)

    diags = await wait_until_async(pull, lambda ds: any(d.code == (code or "SQLA-H202") for d in ds))
    if code:
        diag = next(d for d in diags if d.code == code)
        actions = await client.text_document_code_action_async(
            types.CodeActionParams(
                text_document=types.TextDocumentIdentifier(uri=uri),
                range=diag.range,
                context=types.CodeActionContext(
                    diagnostics=[diag], only=[types.CodeActionKind.QuickFix]
                ),
            )
        )
        assert len(actions) == 1, [a.title for a in actions]
        action = actions[0]
    else:
        lines = original.count("\n") + 1
        actions = await client.text_document_code_action_async(
            types.CodeActionParams(
                text_document=types.TextDocumentIdentifier(uri=uri),
                range=types.Range(
                    start=types.Position(line=0, character=0),
                    end=types.Position(line=lines, character=0),
                ),
                context=types.CodeActionContext(diagnostics=diags, only=[FIXALL]),
            )
        )
        assert len(actions) == 1, [a.title for a in actions]
        action = actions[0]
    resolved = await client.code_action_resolve_async(action)
    assert resolved.edit is not None
    enc = client.init_result.capabilities.position_encoding
    editor_text = apply_text_edits(original, edits_for(resolved.edit, uri), enc)
    assert editor_text == cli_text
