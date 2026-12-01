"""Shared pytest fixtures for sqlalchemy-lsp end-to-end tests.

Each test gets its own server process and a private copy of the fixture
workspace in a temp directory — the isolation guarantee from E29 §4.
"""

import asyncio
import os
import pathlib
import shutil
import subprocess
import sys
import time

import pytest
import pytest_lsp
from lsprotocol import types
from pytest_lsp import ClientServerConfig, LanguageClient

# ── Paths ─────────────────────────────────────────────────────────────────────

_PROJECT_ROOT = pathlib.Path(__file__).parent.parent.parent
_FIXTURES_DIR = pathlib.Path(__file__).parent / "fixtures"
_SERVER_BIN = pathlib.Path(
    os.environ.get("SQLA_LSP_BIN")
    or _PROJECT_ROOT / "target" / "debug" / "sqlalchemy-lsp"
)


# ── Client capabilities ───────────────────────────────────────────────────────

ENC_UTF8 = types.PositionEncodingKind.Utf8
ENC_UTF16 = types.PositionEncodingKind.Utf16


def _capabilities(
    encodings: list | None = None, refresh: bool = False
) -> types.ClientCapabilities:
    """Advertise a rich client so the server can negotiate encoding and refresh.

    ``encodings`` is the exact ``general.positionEncodings`` list the client
    offers (default: UTF-8 and UTF-16). ``refresh`` additionally advertises
    ``window.workDoneProgress`` and the inlayHint / codeLens / diagnostics
    ``refreshSupport`` flags so the server sends the matching requests.
    """
    if encodings is None:
        encodings = [ENC_UTF8, ENC_UTF16]
    workspace = types.WorkspaceClientCapabilities(
        # dynamic_registration=False: the test client has no handler for
        # client/registerCapability.  pytest-lsp promotes safe errors to
        # test failures via pytest_runtest_makereport, so we prevent the
        # server from sending the request entirely.  The server then falls
        # back to its native file watcher.
        did_change_watched_files=types.DidChangeWatchedFilesClientCapabilities(
            dynamic_registration=False,
            relative_pattern_support=False,
        ),
    )
    window = None
    if refresh:
        workspace.inlay_hint = types.InlayHintWorkspaceClientCapabilities(
            refresh_support=True
        )
        workspace.code_lens = types.CodeLensWorkspaceClientCapabilities(
            refresh_support=True
        )
        workspace.diagnostics = types.DiagnosticWorkspaceClientCapabilities(
            refresh_support=True
        )
        window = types.WindowClientCapabilities(work_done_progress=True)
    return types.ClientCapabilities(
        general=types.GeneralClientCapabilities(position_encodings=encodings),
        workspace=workspace,
        window=window,
        text_document=types.TextDocumentClientCapabilities(
            synchronization=types.TextDocumentSyncClientCapabilities(
                dynamic_registration=False,
                will_save=False,
                will_save_wait_until=False,
                did_save=True,
            ),
            publish_diagnostics=types.PublishDiagnosticsClientCapabilities(),
            diagnostic=types.DiagnosticClientCapabilities(
                dynamic_registration=False,
                related_document_support=False,
            ),
        ),
    )


# ── Per-test server + workspace ───────────────────────────────────────────────

@pytest_lsp.fixture(
    config=ClientServerConfig(server_command=[str(_SERVER_BIN), "lsp"]),
)
async def client(request, lsp_client: LanguageClient, tmp_path: pathlib.Path):
    """Start a fresh server with a private copy of a fixture in tmp_path.

    The fixture sends initialize/initialized and shuts down cleanly after the
    test, giving every scenario an isolated, reproducible starting state.

    Tests customise the session with
    ``@pytest.mark.parametrize("client", [{...}], indirect=True)``; the dict
    keys are all optional:

    * ``workspace`` — fixture path under ``fixtures/`` (default ``clean_blog``,
      e.g. ``non_ascii`` or ``diag/w101``).
    * ``encodings`` — the ``positionEncodings`` list the client offers.
    * ``refresh`` — advertise progress + refresh support (and record the
      refresh requests on ``client.inlay_refreshes`` / ``client.lens_refreshes``).
    * ``generate`` — keyword args for ``scripts/gen_large_workspace.py``;
      generates the workspace instead of copying a fixture.

    The InitializeResult is kept on ``client.init_result``.
    """
    opts = getattr(request, "param", None) or {}
    workspace = tmp_path / "workspace"
    if "generate" in opts:
        cmd = [sys.executable, str(_PROJECT_ROOT / "scripts" / "gen_large_workspace.py"),
               "--out", str(workspace)]
        for key, value in opts["generate"].items():
            cmd += [f"--{key}", str(value)]
        subprocess.run(cmd, check=True, capture_output=True)
    else:
        shutil.copytree(_FIXTURES_DIR / opts.get("workspace", "clean_blog"), workspace)
    root_uri = workspace.as_uri()

    lsp_client.inlay_refreshes = 0
    lsp_client.lens_refreshes = 0

    def _inlay_refresh(params=None):
        lsp_client.inlay_refreshes += 1

    def _lens_refresh(params=None):
        lsp_client.lens_refreshes += 1

    lsp_client.feature(types.WORKSPACE_INLAY_HINT_REFRESH)(_inlay_refresh)
    lsp_client.feature(types.WORKSPACE_CODE_LENS_REFRESH)(_lens_refresh)

    lsp_client.init_result = await lsp_client.initialize_session(
        types.InitializeParams(
            capabilities=_capabilities(opts.get("encodings"), opts.get("refresh", False)),
            root_uri=root_uri,
            workspace_folders=[
                types.WorkspaceFolder(uri=root_uri, name="workspace"),
            ],
        )
    )
    lsp_client.initialized_at = time.monotonic()

    yield

    await lsp_client.shutdown_session()


# ── Helpers re-used across test modules ──────────────────────────────────────

def workspace_uri(tmp_path: pathlib.Path, *parts: str) -> str:
    """Return a file:// URI for a path inside the test's workspace copy."""
    return (tmp_path / "workspace" / pathlib.Path(*parts)).as_uri()


def read_fixture(name: str, *parts: str) -> str:
    """Read a file from a fixture workspace (the original, not the temp copy)."""
    return (_FIXTURES_DIR / name / pathlib.Path(*parts)).read_text()


async def wait_for_uri_diagnostics(
    client: LanguageClient, uri: str, timeout: float = 5.0
) -> None:
    """Block until publishDiagnostics is received for ``uri``.

    The background workspace scan may publish diagnostics for OTHER files
    before the file under test is opened.  This helper loops until the target
    URI specifically appears in ``client.diagnostics``.
    """
    deadline = time.monotonic() + timeout
    while uri not in client.diagnostics:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError(
                f"Timed out waiting for publishDiagnostics for {uri!r}. "
                f"Known URIs: {list(client.diagnostics)}"
            )
        future = client.protocol.wait_for_notification_async(
            types.TEXT_DOCUMENT_PUBLISH_DIAGNOSTICS
        )
        try:
            await asyncio.wait_for(future, timeout=min(1.0, remaining))
        except TimeoutError:
            pass


def pytest_configure(config):
    config.addinivalue_line(
        "markers", "slow: large-workspace performance budgets (E01 §8); run with -m slow"
    )


def pytest_collection_modifyitems(config, items):
    """`slow` tests run only when selected explicitly (``-m slow``)."""
    if "slow" in (config.getoption("markexpr") or ""):
        return
    skip = pytest.mark.skip(reason="slow: select with `-m slow`")
    for item in items:
        if "slow" in item.keywords:
            item.add_marker(skip)


async def wait_until(predicate, timeout: float = 10.0, interval: float = 0.05):
    """Poll ``predicate`` until it is truthy; raise TimeoutError otherwise."""
    deadline = time.monotonic() + timeout
    while True:
        value = predicate()
        if value:
            return value
        if time.monotonic() >= deadline:
            raise TimeoutError("condition not met in time")
        await asyncio.sleep(interval)


def units(text: str, encoding) -> int:
    """Length of ``text`` in the units of the negotiated position encoding."""
    if encoding == ENC_UTF8:
        return len(text.encode("utf-8"))
    return len(text.encode("utf-16-le")) // 2


def _offset(text: str, pos: types.Position, encoding) -> int:
    """Character offset in ``text`` of an LSP position in ``encoding``."""
    lines = text.split("\n")
    base = sum(len(line) + 1 for line in lines[: pos.line])
    line = lines[pos.line] if pos.line < len(lines) else ""
    remaining = pos.character
    chars = 0
    for ch in line:
        if remaining <= 0:
            break
        remaining -= len(ch.encode("utf-8")) if encoding == ENC_UTF8 else (
            2 if ord(ch) > 0xFFFF else 1
        )
        chars += 1
    return base + chars


def apply_text_edits(text: str, edits: list, encoding) -> str:
    """Apply LSP TextEdits (all relative to ``text``) in the given encoding."""
    spans = sorted(
        (
            (_offset(text, e.range.start, encoding), _offset(text, e.range.end, encoding), e.new_text)
            for e in edits
        ),
        key=lambda s: (s[0], s[1]),
    )
    out = []
    cursor = 0
    for start, end, new_text in spans:
        assert start >= cursor, "overlapping edits"
        out.append(text[cursor:start])
        out.append(new_text)
        cursor = end
    out.append(text[cursor:])
    return "".join(out)


def edits_for(edit: types.WorkspaceEdit, uri: str) -> list:
    """All TextEdits a WorkspaceEdit makes to ``uri``."""
    found = []
    for change_uri, edits in (edit.changes or {}).items():
        if change_uri == uri:
            found.extend(edits)
    for dc in edit.document_changes or []:
        if isinstance(dc, types.TextDocumentEdit) and dc.text_document.uri == uri:
            found.extend(dc.edits)
    return found


async def wait_until_async(fetch, ok, timeout: float = 10.0):
    deadline = time.monotonic() + timeout
    while True:
        value = await fetch()
        if ok(value):
            return value
        if time.monotonic() > deadline:
            raise TimeoutError(f"state not reached; last={value!r}")
        await asyncio.sleep(0.1)
