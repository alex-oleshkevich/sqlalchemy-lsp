"""Server lifecycle conduct: progress and refresh requests (E01 REQ-ARCH-12/13),
didClose re-sync and didSave no-op (REQ-ARCH-14), config re-resolution
(E15 REQ-CFG-11)."""

import asyncio
import pathlib

import pytest
from lsprotocol import types
from pytest_lsp import LanguageClient

from conftest import (
    read_fixture,
    wait_for_uri_diagnostics,
    wait_until,
    workspace_uri,
)

REFRESH = {"refresh": True}


def _codes(client: LanguageClient, uri: str) -> list[str]:
    return [d.code for d in client.diagnostics.get(uri, [])]


async def _open(client, uri, text, version=1):
    client.text_document_did_open(
        types.DidOpenTextDocumentParams(
            text_document=types.TextDocumentItem(
                uri=uri, language_id="python", version=version, text=text
            )
        )
    )
    await wait_for_uri_diagnostics(client, uri)


def _progress_kinds(client: LanguageClient) -> list[type]:
    return [type(r) for reports in client.progress_reports.values() for r in reports]


# ── REQ-ARCH-12: work-done progress ───────────────────────────────────────────


@pytest.mark.parametrize("client", [REFRESH], indirect=True)
async def test_scan_reports_work_done_progress_begin_report_end(client: LanguageClient):
    await wait_until(
        lambda: types.WorkDoneProgressEnd in _progress_kinds(client), timeout=15.0
    )
    kinds = _progress_kinds(client)
    assert kinds[0] is types.WorkDoneProgressBegin
    assert kinds[-1] is types.WorkDoneProgressEnd
    assert kinds.count(types.WorkDoneProgressBegin) == 1
    assert kinds.count(types.WorkDoneProgressEnd) == 1


async def test_no_progress_or_refresh_requests_without_client_support(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """A client that does not advertise progress / refresh support receives none."""
    uri = workspace_uri(tmp_path, "models", "user.py")
    await _open(client, uri, read_fixture("clean_blog", "models", "user.py"))
    await asyncio.sleep(1.0)  # let the scan and its relink finish
    assert client.progress_reports == {}
    assert client.inlay_refreshes == 0
    assert client.lens_refreshes == 0
    assert client.diagnostic_refresh_count == 0


# ── REQ-ARCH-13: refresh requests after a relink ─────────────────────────────


@pytest.mark.parametrize("client", [REFRESH], indirect=True)
async def test_relink_sends_inlay_lens_and_diagnostic_refresh(
    client: LanguageClient, tmp_path: pathlib.Path
):
    # The post-scan relink refreshes all three.
    await wait_until(
        lambda: client.inlay_refreshes and client.lens_refreshes and client.diagnostic_refresh_count,
        timeout=15.0,
    )
    before = (client.inlay_refreshes, client.lens_refreshes, client.diagnostic_refresh_count)

    # An edit that changes the workspace index triggers another relink.
    uri = workspace_uri(tmp_path, "models", "user.py")
    text = read_fixture("clean_blog", "models", "user.py")
    await _open(client, uri, text)
    lines = text.split("\n")
    line = next(i for i, l in enumerate(lines) if '__tablename__ = "users"' in l)
    col = lines[line].index('"users"') + 1
    client.text_document_did_change(
        types.DidChangeTextDocumentParams(
            text_document=types.VersionedTextDocumentIdentifier(uri=uri, version=2),
            content_changes=[
                types.TextDocumentContentChangePartial(
                    range=types.Range(
                        start=types.Position(line=line, character=col),
                        end=types.Position(line=line, character=col + 5),
                    ),
                    text="people",
                )
            ],
        )
    )
    await wait_until(
        lambda: client.inlay_refreshes > before[0]
        and client.lens_refreshes > before[1]
        and client.diagnostic_refresh_count > before[2],
        timeout=10.0,
    )


# ── REQ-ARCH-14: didClose re-sync, didSave no-op ─────────────────────────────


async def test_did_close_discards_the_unsaved_buffer_and_resyncs_from_disk(
    client: LanguageClient, tmp_path: pathlib.Path
):
    uri = workspace_uri(tmp_path, "models", "post.py")
    disk = read_fixture("clean_blog", "models", "post.py")
    broken = disk.replace('ForeignKey("users.id")', 'ForeignKey("usrs.id")')
    assert broken != disk
    await _open(client, uri, broken)
    await wait_until(lambda: "SQLA-E301" in _codes(client, uri), timeout=10.0)

    client.text_document_did_close(
        types.DidCloseTextDocumentParams(text_document=types.TextDocumentIdentifier(uri=uri))
    )
    # The overlay is dropped; the index and the squiggles come from disk again.
    await wait_until(lambda: "SQLA-E301" not in _codes(client, uri), timeout=10.0)


async def _result_id(client: LanguageClient, uri: str) -> str:
    report = await client.text_document_diagnostic_async(
        types.DocumentDiagnosticParams(text_document=types.TextDocumentIdentifier(uri=uri))
    )
    return report.result_id


async def test_did_save_without_changes_is_a_no_op(
    client: LanguageClient, tmp_path: pathlib.Path
):
    uri = workspace_uri(tmp_path, "models", "user.py")
    text = read_fixture("clean_blog", "models", "user.py")
    await _open(client, uri, text)
    await asyncio.sleep(0.8)  # settle pass 2
    before = await _result_id(client, uri)

    client.text_document_did_save(
        types.DidSaveTextDocumentParams(text_document=types.TextDocumentIdentifier(uri=uri))
    )
    client.text_document_did_save(
        types.DidSaveTextDocumentParams(
            text_document=types.TextDocumentIdentifier(uri=uri), text=text
        )
    )
    await asyncio.sleep(0.8)
    assert await _result_id(client, uri) == before


# ── E15 REQ-CFG-11: editing the config re-resolves and re-indexes ────────────


@pytest.mark.parametrize("client", [{"workspace": "diag/w101"}], indirect=True)
async def test_editing_pyproject_re_resolves_the_config(
    client: LanguageClient, tmp_path: pathlib.Path
):
    workspace = tmp_path / "workspace"
    uri = (workspace / "model.py").as_uri()
    await wait_until(lambda: "SQLA-W101" in _codes(client, uri), timeout=15.0)

    pyproject = workspace / "pyproject.toml"
    original = pyproject.read_text()
    pyproject.write_text(
        original + '\n[tool.sqlalchemy-lsp.diagnostics]\nignore = ["SQLA-W101"]\n'
    )
    await wait_until(
        lambda: uri in client.diagnostics and "SQLA-W101" not in _codes(client, uri),
        timeout=15.0,
    )
    assert "SQLA-H107" in _codes(client, uri)  # only the ignored code went away

    pyproject.write_text(original)
    await wait_until(lambda: "SQLA-W101" in _codes(client, uri), timeout=15.0)
